//! How many terminal columns text takes, and where it leaves the cursor.
//!
//! Wide characters are the East Asian Wide and Fullwidth blocks; combining
//! marks, variation selectors and zero-width characters take no column. A
//! byte that is not valid UTF-8 takes one column, as the replacement mark a
//! terminal shows for it does.

/// Columns `c` takes on a terminal.
pub(crate) fn char_cols(c: char) -> usize {
    if is_zero_width(c) {
        0
    } else if is_wide(c) {
        2
    } else {
        1
    }
}

fn is_zero_width(c: char) -> bool {
    matches!(c,
        '\0'..='\u{1F}' | '\u{7F}'..='\u{9F}'
        | '\u{300}'..='\u{36F}'     // combining diacritical marks
        | '\u{483}'..='\u{489}'
        | '\u{591}'..='\u{5BD}'
        | '\u{1AB0}'..='\u{1AFF}'
        | '\u{1DC0}'..='\u{1DFF}'
        | '\u{200B}'..='\u{200F}'   // zero-width space, joiners, marks
        | '\u{2028}'..='\u{202E}'
        | '\u{2060}'..='\u{2064}'
        | '\u{20D0}'..='\u{20FF}'
        | '\u{FE00}'..='\u{FE0F}'   // variation selectors
        | '\u{FE20}'..='\u{FE2F}'
        | '\u{FEFF}'
        | '\u{E0100}'..='\u{E01EF}'
    )
}

fn is_wide(c: char) -> bool {
    matches!(c,
        '\u{1100}'..='\u{115F}'     // hangul jamo
        | '\u{231A}'..='\u{231B}'
        | '\u{2329}'..='\u{232A}'
        | '\u{23E9}'..='\u{23EC}'
        | '\u{25FD}'..='\u{25FE}'
        | '\u{2614}'..='\u{2615}'
        | '\u{2E80}'..='\u{303E}'   // CJK radicals, punctuation
        | '\u{3041}'..='\u{33FF}'   // kana, CJK compatibility
        | '\u{3400}'..='\u{4DBF}'
        | '\u{4E00}'..='\u{9FFF}'
        | '\u{A000}'..='\u{A4CF}'
        | '\u{A960}'..='\u{A97F}'
        | '\u{AC00}'..='\u{D7A3}'   // hangul syllables
        | '\u{F900}'..='\u{FAFF}'
        | '\u{FE10}'..='\u{FE19}'
        | '\u{FE30}'..='\u{FE6F}'
        | '\u{FF00}'..='\u{FF60}'   // fullwidth forms
        | '\u{FFE0}'..='\u{FFE6}'
        | '\u{16FE0}'..='\u{16FE4}'
        | '\u{17000}'..='\u{18CFF}'
        | '\u{1B000}'..='\u{1B2FF}'
        | '\u{1F004}' | '\u{1F0CF}' | '\u{1F18E}'
        | '\u{1F191}'..='\u{1F19A}'
        | '\u{1F200}'..='\u{1F64F}' // enclosed ideographs, emoji
        | '\u{1F680}'..='\u{1F6FF}'
        | '\u{1F900}'..='\u{1F9FF}'
        | '\u{1FA70}'..='\u{1FAFF}'
        | '\u{20000}'..='\u{2FFFD}'
        | '\u{30000}'..='\u{3FFFD}'
    )
}

/// The cells written so far on a terminal `cols` wide, counted from the
/// first column of the first row. A wide character that would straddle a
/// row's end starts the next row, leaving the last cell empty.
#[derive(Clone)]
pub(crate) struct Pen {
    cols: usize,
    pub(crate) at: usize,
}

impl Pen {
    pub(crate) fn new(cols: usize) -> Pen {
        Pen { cols, at: 0 }
    }

    pub(crate) fn write(&mut self, text: &[u8]) {
        for chunk in text.utf8_chunks() {
            chunk.valid().chars().for_each(|c| self.step(char_cols(c)));
            (0..chunk.invalid().len()).for_each(|_| self.step(1));
        }
    }

    /// `n` narrow cells (masked input).
    pub(crate) fn blank(&mut self, n: usize) {
        self.at += n;
    }

    fn step(&mut self, w: usize) {
        if w == 2 && self.cols > 1 && self.at % self.cols == self.cols - 1 {
            self.at += 1;
        }
        self.at += w;
    }
}

/// Where the UTF-8 character before `pos` starts (`pos - 1` for a byte that
/// is not part of one).
pub(crate) fn prev_boundary(buf: &[u8], pos: usize) -> usize {
    let mut i = pos.saturating_sub(1);
    while i > 0 && pos - i < 4 && is_continuation(buf[i]) {
        i -= 1;
    }
    if std::str::from_utf8(&buf[i..pos]).is_ok() { i } else { pos.saturating_sub(1) }
}

/// Where the UTF-8 character at `pos` ends (`pos + 1` for a byte that is
/// not part of one).
pub(crate) fn next_boundary(buf: &[u8], pos: usize) -> usize {
    let end = (pos + 4).min(buf.len());
    (pos + 1..=end)
        .find(|&e| std::str::from_utf8(&buf[pos..e]).is_ok())
        .unwrap_or((pos + 1).min(buf.len()))
}

/// Columns `text` takes on one unbounded row.
pub(crate) fn columns(text: &[u8]) -> usize {
    let mut pen = Pen::new(usize::MAX);
    pen.write(text);
    pen.at
}

/// Characters in `text`, a byte that is not UTF-8 counting as one.
pub(crate) fn chars(text: &[u8]) -> usize {
    text.utf8_chunks().map(|c| c.valid().chars().count() + c.invalid().len()).sum()
}

fn is_continuation(b: u8) -> bool {
    b & 0xC0 == 0x80
}

#[cfg(test)]
mod tests {
    use super::{Pen, char_cols, next_boundary, prev_boundary};

    #[test]
    fn columns_of_characters() {
        let cols: Vec<usize> = "aé日\u{301}😀\u{200B}".chars().map(char_cols).collect();
        assert_eq!(cols, [1, 1, 2, 0, 2, 0]);
    }

    #[test]
    fn a_wide_character_does_not_straddle_a_row() {
        let mut p = Pen::new(5);
        p.write("abcd日".as_bytes());
        assert_eq!(p.at, 7, "the fifth cell is left empty");
        let mut p = Pen::new(5);
        p.write(&[b'a', 0xFF, 0xE6, 0x97]);
        assert_eq!(p.at, 4, "each byte that is not UTF-8 takes a cell");
    }

    #[test]
    fn boundaries_step_over_whole_characters() {
        let s = "a日é".as_bytes();
        assert_eq!((next_boundary(s, 0), next_boundary(s, 1), next_boundary(s, 4)), (1, 4, 6));
        assert_eq!((prev_boundary(s, 6), prev_boundary(s, 4), prev_boundary(s, 1)), (4, 1, 0));
        let broken = [b'a', 0x97, b'b'];
        assert_eq!((prev_boundary(&broken, 2), next_boundary(&broken, 1)), (1, 2));
    }
}
