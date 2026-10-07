//! Building a segment: append in key order, page as you go, seal with
//! the footer. The builder owns the only write path this crate has —
//! a sealed segment is never touched again.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

use crate::layout::{self, OVERFLOW_CAP, PAGE, PAGE_BUDGET, PAGE_CRC, PAGE_HDR, TRAILER};
use crate::{SegError, SegMeta};

/// Streaming builder. Records must arrive in strictly ascending key
/// order (the reader's binary search is the reason); a violation is a
/// refusal, not a sort.
/// # Examples
///
/// Keys must arrive sorted; the builder seals pages as it goes and
/// `finish` returns the metadata a directory serves from without
/// opening the file again.
///
/// ```
/// use kevy_seg::{SegBuilder, Seg};
/// let path = std::env::temp_dir().join("kevy-seg-doctest.seg");
/// let _ = std::fs::remove_file(&path);
///
/// let mut b = SegBuilder::create(&path).unwrap();
/// b.push(b"apple", b"1").unwrap();
/// b.push(b"banana", b"2").unwrap();
/// b.push(b"cherry", b"3").unwrap();
/// let meta = b.finish().unwrap();
/// assert_eq!(meta.records, 3);
/// assert_eq!(meta.min_key, b"apple".to_vec());
///
/// let seg = Seg::open(&path).unwrap();
/// assert_eq!(seg.get(b"banana").unwrap(), Some(b"2".to_vec()));
/// assert_eq!(seg.get(b"durian").unwrap(), None);
/// assert_eq!(seg.count_range(b"apple", b"banana").unwrap(), 2);
///
/// std::fs::remove_file(&path).unwrap();
/// ```
#[derive(Debug)]
pub struct SegBuilder {
    w: BufWriter<File>,
    page: Box<[u8; PAGE]>,
    /// Bytes of cells written into the current page (after the header).
    used: usize,
    /// Cell offsets of the current page, appended to the tail at seal.
    slots: Vec<u16>,
    /// Pages written so far (data + overflow, in file order).
    pages_written: u32,
    /// (page_index, first_key) per data page — the fence table.
    fences: Vec<(u32, Vec<u8>)>,
    records: u64,
    min_key: Vec<u8>,
    last_key: Vec<u8>,
    /// The directory holding the file, synced at `finish` so the file's
    /// name survives a power loss along with its bytes.
    dir: std::path::PathBuf,
}

impl SegBuilder {
    /// Start a segment at `path` (truncating any leftover — a partial
    /// build is garbage by contract; the manifest above this crate is
    /// what makes a segment real).
    ///
    /// # Errors
    ///
    /// Returns [`SegError::Io`] when the file at `path` cannot be created.
    ///
    /// # Examples
    ///
    /// ```
    /// use kevy_seg::{SegBuilder, Seg};
    /// # let dir = std::env::temp_dir().join(format!("kevy-seg-doc-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir).unwrap();
    /// let path = dir.join("create.seg");
    /// let mut b = SegBuilder::create(&path).unwrap();
    /// b.push(b"a", b"1").unwrap();
    /// let meta = b.finish().unwrap();
    /// assert_eq!(meta.records, 1);
    /// # std::fs::remove_dir_all(&dir).ok();
    /// ```
    pub fn create(path: impl AsRef<Path>) -> Result<Self, SegError> {
        let path = path.as_ref();
        let f = File::create(path)?;
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => std::path::PathBuf::from("."),
        };
        Ok(Self {
            w: BufWriter::with_capacity(1 << 20, f),
            page: Box::new([0u8; PAGE]),
            used: 0,
            slots: Vec::new(),
            pages_written: 0,
            fences: Vec::new(),
            records: 0,
            min_key: Vec::new(),
            last_key: Vec::new(),
            dir,
        })
    }

    /// Append one record. Keys strictly ascend; equal keys are refused
    /// (a segment is a map, not a multimap — the caller disambiguates
    /// with its own key suffix when it needs duplicates).
    ///
    /// # Errors
    ///
    /// Returns [`SegError::Invalid`] when `payload` is 4 GiB or longer or when
    /// `key` is too large to fit a page in either cell form,
    /// [`SegError::Unsorted`] when `key` is not strictly greater than the
    /// previous key, and [`SegError::Io`] when writing a filled page fails.
    ///
    /// # Examples
    ///
    /// ```
    /// use kevy_seg::{SegBuilder, Seg};
    /// # let dir = std::env::temp_dir().join(format!("kevy-seg-doc-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir).unwrap();
    /// let path = dir.join("push.seg");
    /// let mut b = SegBuilder::create(&path).unwrap();
    /// // Keys must arrive in ascending order — the segment is built for
    /// // a binary search, so an out-of-order key is refused rather than
    /// // silently producing a file that cannot be searched.
    /// b.push(b"a", b"1").unwrap();
    /// b.push(b"b", b"2").unwrap();
    /// assert!(b.push(b"a", b"3").is_err(), "out of order");
    /// # std::fs::remove_dir_all(&dir).ok();
    /// ```
    pub fn push(&mut self, key: &[u8], payload: &[u8]) -> Result<(), SegError> {
        if u32::try_from(payload.len()).is_err() {
            return Err(SegError::Invalid("record past the 4 GiB a length field holds"));
        }
        if self.records > 0 && key <= self.last_key.as_slice() {
            return Err(SegError::Unsorted);
        }
        let inline = layout::inline_cell_len(key.len(), payload.len());
        // The key is stored in the page whichever cell kind is chosen, so
        // a key that fits neither form cannot be stored at all. Refused
        // here, before anything measures or writes: the measurement is
        // itself a write into a page-sized buffer, so an oversized key
        // panicked inside it rather than being reported.
        //
        // Measured before this, pushing one key with a 7-byte payload:
        // 4070 bytes fine; 4074 accepted by `push` and `finish`, opened
        // cleanly, and unreadable — the slot directory lands on the tail
        // of the cell and the page CRC is taken afterwards, so the page
        // is internally consistent and wrong; 4075 and up panicked.
        //
        // Both are reachable from user data: an indexed document with a
        // long run of non-separator bytes becomes one token and then one
        // key, and `seg_key` concatenates two unbounded user strings.
        if inline + 2 > PAGE_BUDGET && layout::overflow_cell_len(key.len()) + 2 > PAGE_BUDGET {
            return Err(SegError::Invalid("key too large for a page"));
        }
        // A cell must fit a page together with its slot entry.
        if inline + 2 <= PAGE_BUDGET {
            self.push_cell(key, |page, off| layout::write_inline_cell(page, off, key, payload))?;
        } else {
            self.push_overflow(key, payload)?;
        }
        if self.records == 0 {
            self.min_key = key.to_vec();
        }
        self.last_key.clear();
        self.last_key.extend_from_slice(key);
        self.records += 1;
        Ok(())
    }

    /// Seal: flush the open page, write the footer and trailer, fsync.
    ///
    /// # Errors
    ///
    /// Returns [`SegError::Invalid`] when no record was pushed, and
    /// [`SegError::Io`] when writing the last page, the footer or the
    /// trailer, or syncing the file or its directory, fails.
    ///
    /// # Examples
    ///
    /// ```
    /// use kevy_seg::{SegBuilder, Seg};
    /// # let dir = std::env::temp_dir().join(format!("kevy-seg-doc-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir).unwrap();
    /// let path = dir.join("finish.seg");
    /// let mut b = SegBuilder::create(&path).unwrap();
    /// for k in [b"a", b"b", b"c"] { b.push(k, b"v").unwrap(); }
    /// let meta = b.finish().unwrap();
    /// assert_eq!(meta.records, 3);
    /// // Only after `finish` is the file a readable segment.
    /// assert_eq!(Seg::open(&path).unwrap().meta().records, 3);
    /// # std::fs::remove_dir_all(&dir).ok();
    /// ```
    pub fn finish(mut self) -> Result<SegMeta, SegError> {
        if self.slots.is_empty() && self.records == 0 {
            return Err(SegError::Invalid("empty segment refused"));
        }
        self.seal_current_page()?;
        let footer = layout::encode_footer(
            self.records,
            self.pages_written,
            &self.min_key,
            &self.last_key,
            &self.fences,
        );
        let footer_off = u64::from(self.pages_written) * PAGE as u64;
        self.w.write_all(&footer)?;
        let mut trailer = [0u8; TRAILER];
        trailer[0..8].copy_from_slice(&footer_off.to_le_bytes());
        trailer[8..12].copy_from_slice(&(footer.len() as u32).to_le_bytes());
        trailer[12..16].copy_from_slice(&layout::MAGIC.to_le_bytes());
        self.w.write_all(&trailer)?;
        self.w.flush()?;
        self.w.get_ref().sync_all()?;
        File::open(&self.dir)?.sync_all()?;
        Ok(SegMeta {
            records: self.records,
            data_pages: self.fences.len() as u32,
            min_key: self.min_key,
            max_key: self.last_key,
        })
    }

    /// Place one cell of `len(page,off)->written` into the current
    /// page, sealing and rolling to a fresh page when it cannot fit.
    fn push_cell(
        &mut self,
        key: &[u8],
        write: impl Fn(&mut [u8], usize) -> usize,
    ) -> Result<(), SegError> {
        let projected = |cell: usize, slots: usize| PAGE_HDR + cell + 2 * (slots + 1);
        // Probe the cell size against a scratch bound: writers report
        // their exact length, so write into the page only when it fits.
        let cell_len = {
            // Worst case both cell kinds: recompute exactly.
            let mut probe = [0u8; PAGE];
            write(&mut probe, 0)
        };
        if self.used + projected(cell_len, self.slots.len()) > PAGE_BUDGET + PAGE_HDR {
            self.seal_current_page()?;
        }
        // No second fit-check here. `push` refuses a key that fits
        // neither cell form before anything is measured, so by the time
        // a cell reaches this function an empty page can always hold it.
        // A check here as well was a branch nothing could reach.
        if self.slots.is_empty() {
            self.fences.push((self.pages_written, key.to_vec()));
        }
        let off = PAGE_HDR + self.used;
        let written = write(&mut self.page[..], off);
        self.slots.push(off as u16);
        self.used += written;
        Ok(())
    }

    /// Spill `payload` into overflow pages, then place the pointer cell.
    fn push_overflow(&mut self, key: &[u8], payload: &[u8]) -> Result<(), SegError> {
        // The pointer cell must itself fit; give it a fresh page if not.
        let cell = layout::overflow_cell_len(key.len());
        if PAGE_HDR + self.used + cell + 2 * (self.slots.len() + 1) > PAGE_BUDGET + PAGE_HDR {
            self.seal_current_page()?;
        }
        // Overflow pages follow the CURRENT data page in file order —
        // seal it first so page indices stay sequential.
        self.seal_current_page()?;
        let first_page = self.pages_written;
        let n_pages = payload.len().div_ceil(OVERFLOW_CAP) as u32;
        for chunk in payload.chunks(OVERFLOW_CAP) {
            let mut p = [0u8; PAGE];
            p[..chunk.len()].copy_from_slice(chunk);
            let crc = kevy_sys::checksum::crc32c(&p[..PAGE - PAGE_CRC]);
            p[PAGE - PAGE_CRC..].copy_from_slice(&crc.to_le_bytes());
            self.w.write_all(&p)?;
            self.pages_written += 1;
        }
        let total = payload.len() as u32;
        self.push_cell(key, move |page, off| {
            layout::write_overflow_cell(page, off, key, total, first_page, n_pages)
        })
    }

    /// Seal and emit the current page, if it holds anything.
    fn seal_current_page(&mut self) -> Result<(), SegError> {
        if self.slots.is_empty() {
            return Ok(());
        }
        // Slot directory packs backward from the CRC.
        for (i, s) in self.slots.iter().enumerate() {
            let pos = PAGE - PAGE_CRC - 2 * (i + 1);
            self.page[pos..pos + 2].copy_from_slice(&s.to_le_bytes());
        }
        layout::seal_page(&mut self.page, self.slots.len() as u16);
        self.w.write_all(&self.page[..])?;
        self.pages_written += 1;
        self.page.fill(0);
        self.used = 0;
        self.slots.clear();
        Ok(())
    }
}
