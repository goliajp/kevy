use alloc::vec::Vec;

use super::*;
use crate::huff::code_lengths;

/// Literals drawn from a skewed alphabet; `spread` widens the tail, which
/// lengthens the longest code.
fn skewed(n: usize, spread: u32, seed: u64) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            ((x >> 40).trailing_zeros().min(spread) as u8)
                .wrapping_mul(7)
                .wrapping_add((x >> 61) as u8)
        })
        .collect()
}

fn lens_for(lits: &[u8]) -> [u8; 256] {
    let mut hist = [0u64; 256];
    for &b in lits {
        hist[usize::from(b)] += 1;
    }
    code_lengths(&hist)
}

fn encoded(lits: &[u8], lens: &[u8; 256]) -> Vec<u8> {
    let mut out = Vec::new();
    write_streams(lits, lens, &mut out);
    out
}

#[test]
fn every_length_and_width_reads_back_what_was_written() {
    for spread in [3, 8, 40] {
        for n in [1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 63, 64, 65, 255, 256, 257, 1000, 1001, 4097] {
            let lits = skewed(n, spread, n as u64 + u64::from(spread));
            let lens = lens_for(&lits);
            let t = QuadTable::from_lens(&lens);
            let mut block = encoded(&lits, &lens);
            let used = block.len();
            block.extend_from_slice(b"next section");
            assert_eq!(read(&block, &t, n), Ok((lits.clone(), used)), "n {n} spread {spread}");
            let mut hist = [0u64; 256];
            lits.iter().for_each(|&b| hist[usize::from(b)] += 1);
            assert_eq!(streams_len(&hist, &lits, &lens), Some(used), "n {n}");
            // the same block behind its own header
            let mut inline = header(&lens);
            let h = inline.len();
            inline.extend_from_slice(&block);
            assert_eq!(decode_inline(&inline, n), Ok((lits, h + used)));
        }
    }
}

#[test]
fn both_load_widths_are_exercised() {
    let narrow = lens_for(&skewed(2000, 3, 1));
    let wide = lens_for(&skewed(20_000, 40, 2));
    assert!(QuadTable::from_lens(&narrow).width <= 11);
    assert_eq!(QuadTable::from_lens(&wide).width, 12, "a 12-bit code takes the four-per-load path");
}

#[test]
fn a_header_table_is_the_table_of_its_lengths() {
    let lens = lens_for(&skewed(3000, 20, 5));
    let mut t = QuadTable { entries: [0; TABLE_MAX], width: 0, complete: false };
    let h = header(&lens);
    assert_eq!(t.fill(&h), Ok(h.len()));
    let codes = canonical_codes(&lens);
    for (s, &l) in lens.iter().enumerate().filter(|(_, l)| **l > 0) {
        let at = usize::from(codes[s]) << (t.width - u32::from(l));
        assert_eq!(t.entries[at], s as u16 | u16::from(l) << 8, "symbol {s}");
    }
}

#[test]
fn a_damaged_block_is_refused_without_a_panic() {
    let lits = skewed(1500, 10, 9);
    let lens = lens_for(&lits);
    let t = QuadTable::from_lens(&lens);
    let block = encoded(&lits, &lens);
    for cut in 0..block.len() {
        assert!(read(&block[..cut], &t, lits.len()).is_err(), "cut at {cut}");
    }
    // a stream length that does not match the codes in it
    for i in 0..3 {
        let mut b = block.clone();
        b[i] ^= 1;
        assert!(read(&b, &t, lits.len()).is_err(), "length byte {i}");
    }
    // trailing bytes past the last stream belong to the next section
    let mut longer = block.clone();
    longer.push(0);
    assert_eq!(read(&longer, &t, lits.len()).map(|r| r.1), Ok(block.len()));
    // more symbols claimed than the bits can hold
    assert!(read(&block, &t, block.len() * 8 + 1000).is_err());
}

#[test]
fn a_damaged_header_is_refused() {
    let mut t = QuadTable { entries: [0; TABLE_MAX], width: 0, complete: false };
    assert!(t.fill(&[]).is_err());
    assert!(t.fill(&[0]).is_err(), "width 0");
    assert!(t.fill(&[13, 0]).is_err(), "width past the limit");
    assert!(t.fill(&[1, 3, b'a', b'b', b'c']).is_err(), "three 1-bit codes overfill the space");
    assert!(t.fill(&[1, 0]).is_err(), "no code at all");
    assert!(t.fill(&[2, 0, 2, b'a']).is_err(), "fewer symbols than counted");
    let mut big = alloc::vec![9u8, 0, 0, 0, 0, 0, 0, 0, 0];
    crate::push_varint(&mut big, 257);
    big.extend(core::iter::repeat_n(1u8, 257));
    assert!(t.fill(&big).is_err(), "more than 256 symbols");
    assert_eq!(t.fill(&[1, 2, b'a', b'b']), Ok(4));
}

/// Runs of 12-bit codes: five of them need 60 bits, more than one load
/// surely holds, so a 12-bit table must take four per load.
#[test]
fn runs_of_the_longest_codes_read_back() {
    let mut lens = [12u8; 256];
    lens[0] = 1;
    let t = QuadTable::from_lens(&lens);
    assert_eq!(t.width, 12);
    for n in [20, 257, 4096] {
        // a 1-bit code every seventh symbol moves where the next load
        // starts within its byte, through every offset
        let lits: Vec<u8> =
            (0..n).map(|i| if i % 7 == 0 { 0 } else { 1 + (i * 37 % 255) as u8 }).collect();
        let block = encoded(&lits, &lens);
        assert_eq!(read(&block, &t, n).map(|r| r.0), Ok(lits), "n {n}");
    }
}

/// Bits no code starts with, as the last code of a stream: the stream's
/// length still checks out, so only the missing-code check refuses it.
#[test]
fn a_bit_pattern_no_code_starts_with_is_refused() {
    let mut lens = [0u8; 256];
    lens[usize::from(b'a')] = 2; // 00
    lens[usize::from(b'b')] = 2; // 01; 1x is no code
    let t = QuadTable::from_lens(&lens);
    // four streams of 20 two-bit codes, five bytes each; stream 0 ends
    // in 10, which takes no bits, so its length still reads as 5
    let mut block = alloc::vec![5, 5, 5];
    block.extend_from_slice(&[0, 0, 0, 0, 0b0000_0010]);
    block.extend_from_slice(&[0; 15]);
    let mut good = block.clone();
    good[7] = 0;
    good.extend_from_slice(&[0; 32]);
    block.extend_from_slice(&[0; 32]);
    assert_eq!(read(&good, &t, 80).map(|r| r.1), Ok(23));
    assert!(read(&block, &t, 80).is_err());
}
