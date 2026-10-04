use super::*;

/// The fixed-point log2 rounds down and stays within a step of the
/// float one; the entropy floor never passes the true entropy.
#[test]
fn the_entropy_floor_is_a_floor() {
    for x in [1u64, 2, 3, 5, 255, 256, 4095, 4096, 4097, 65_537, 1 << 40, u64::MAX >> 1] {
        let exact = (x as f64).log2() * 65_536.0;
        let got = log2_floor(x) as f64;
        assert!(got <= exact + 1e-6 && exact - got < 2.0, "{x}: {got} vs {exact}");
    }
    let mut seed = 3u64;
    for _ in 0..2000 {
        let mut h = [0u64; 256];
        let n = 1 + (seed % 5000);
        for _ in 0..n {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            h[((seed >> 33) % (1 + (seed >> 50) % 256)) as usize] += 1;
        }
        let exact: f64 =
            h.iter().filter(|&&c| c > 0).map(|&c| c as f64 * (n as f64 / c as f64).log2()).sum();
        let floor = entropy_floor_bits(&h, n) as f64;
        assert!(floor <= exact + 1e-6, "{floor} > {exact}");
        assert!(
            exact - floor <= 2.0 * 256.0 / 65_536.0 * n as f64 + 2.0,
            "too loose: {floor} vs {exact}"
        );
    }
}

/// Whenever the floor turns a block away, the code it would have built
/// would have saved nothing either.
#[test]
fn the_floor_turns_away_only_blocks_the_code_could_not_shrink() {
    let mut seed = 11u64;
    let mut turned = 0;
    for len in [130usize, 200, 400, 1000, 4096] {
        for alphabet in [2u64, 16, 64, 128, 200, 256] {
            for _ in 0..40 {
                let block: Vec<u8> = (0..len)
                    .map(|_| {
                        seed = seed
                            .wrapping_mul(6364136223846793005)
                            .wrapping_add(1442695040888963407);
                        ((seed >> 33) % alphabet) as u8
                    })
                    .collect();
                let mut hist = [0u64; 256];
                for &b in &block {
                    hist[b as usize] += 1;
                }
                if cannot_shrink(&hist, len) {
                    turned += 1;
                    let lens = code_lengths(&hist);
                    let bits = cost_bits(&hist, &lens).unwrap();
                    assert!(HEADER_LEN + bits.div_ceil(8) as usize >= len, "{len} {alphabet}");
                }
            }
        }
    }
    assert!(turned > 100, "only {turned} blocks reached the check");
}

/// The counting form assigns the codes the per-length scan did.
#[test]
fn canonical_codes_match_the_per_length_scan() {
    let scan = |lens: &[u8; 256]| {
        let mut codes = [0u16; 256];
        let mut next: u32 = 0;
        for bits in 1..=MAX_LEN {
            for s in 0..256 {
                if u32::from(lens[s]) == bits {
                    codes[s] = next as u16;
                    next += 1;
                }
            }
            next <<= 1;
        }
        codes
    };
    let mut seed = 5u64;
    for _ in 0..500 {
        let mut h = [0u64; 256];
        for _ in 0..(1 + seed % 3000) {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            h[((seed >> 33) % (1 + (seed >> 52) % 256)) as usize] += 1 + (seed >> 40) % 50;
        }
        let lens = code_lengths(&h);
        assert_eq!(canonical_codes(&lens), scan(&lens));
    }
}

/// The worklist the heap replaced: a full stable sort by descending
/// count on every merge, the last two popped.
fn sorted_worklist_depths(hist: &[u64; 256]) -> [u8; 256] {
    let mut nodes: Vec<(u64, Vec<u8>)> = hist
        .iter()
        .enumerate()
        .filter(|&(_, &c)| c > 0)
        .map(|(s, &c)| (c, vec![s as u8]))
        .collect();
    let mut lens = [0u8; 256];
    if nodes.len() == 1 {
        lens[nodes[0].1[0] as usize] = 1;
        return lens;
    }
    while nodes.len() > 1 {
        nodes.sort_by_key(|(c, _)| core::cmp::Reverse(*c));
        let (ca, a) = nodes.pop().unwrap();
        let (cb, b) = nodes.pop().unwrap();
        for &s in a.iter().chain(&b) {
            lens[s as usize] += 1;
        }
        let mut m = a;
        m.extend_from_slice(&b);
        nodes.push((ca + cb, m));
    }
    lens
}

/// The heap pairs exactly as the sorted worklist did, ties included,
/// so every frame the high level writes is the one it wrote before.
#[test]
fn the_heap_builds_the_worklists_lengths() {
    let mut seed = 7u64;
    let mut rnd = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        seed >> 33
    };
    let mut cases: Vec<[u64; 256]> = Vec::new();
    for spread in [2u64, 4, 16, 1000, 1 << 20] {
        for _ in 0..200 {
            let mut h = [0u64; 256];
            let used = 1 + (rnd() % 256) as usize;
            for _ in 0..used {
                h[(rnd() % 256) as usize] += 1 + rnd() % spread;
            }
            cases.push(h);
        }
    }
    cases.push([5u64; 256]);
    let mut fib = [0u64; 256];
    let (mut a, mut b) = (1u64, 1u64);
    for c in fib.iter_mut().take(60) {
        *c = a;
        (a, b) = (b, a + b);
    }
    cases.push(fib);
    let mut one = [0u64; 256];
    one[42] = 9;
    cases.push(one);
    for h in &cases {
        assert_eq!(huffman_depths(h), sorted_worklist_depths(h), "{h:?}");
    }
    assert!(cases.len() > 1000);
}
use alloc::format;

/// The prebuilt-table reader refuses rather than inventing symbols:
/// a stream with fewer bits than the next code needs, and a code the
/// table does not hold. Only `Dict` reaches this reader, so this
/// branch had never been executed by anything — the table version
/// was added beside a covered one and inherited its reputation.
#[test]
fn a_prebuilt_table_refuses_a_stream_that_cannot_answer() {
    let mut lens = [0u8; 256];
    // Two symbols, one bit each: a complete tree over {0, 1}, so
    // every table entry is filled and only the length check can fire.
    lens[0] = 1;
    lens[1] = 1;
    let full = DecodeTable::new(&lens);
    assert!(read_bits_with(&[], &full, 1).is_err(), "no bits, yet a symbol was produced");

    // An under-full tree leaves holes: one symbol at length 2 fills a
    // quarter of the table and the rest reads back as length 0.
    let mut sparse = [0u8; 256];
    sparse[7] = 2;
    let holed = DecodeTable::new(&sparse);
    let mut hit_hole = false;
    for byte in 0u8..=255 {
        if read_bits_with(&[byte, byte], &holed, 1).is_err() {
            hit_hole = true;
            break;
        }
    }
    assert!(hit_hole, "no byte landed in a hole, so the refusal never ran");
    // the same through the path that reads four codes per refill
    assert!(read_bits_with(&[0xff; 16], &holed, 8).is_err());
    assert_eq!(read_bits_with(&[0; 16], &holed, 8).unwrap().0, [7; 8]);
}

/// Fibonacci counts make the tree as deep as it can be, so the length
/// limit leaves codes of exactly MAX_LEN, which the table must index.
#[test]
fn codes_of_the_longest_length_roundtrip() {
    let (mut input, mut a, mut b) = (Vec::new(), 1usize, 1usize);
    for s in 0..20u8 {
        input.extend(core::iter::repeat_n(s, a));
        (a, b) = (b, a + b);
    }
    let mut hist = [0u64; 256];
    for &c in &input {
        hist[usize::from(c)] += 1;
    }
    assert_eq!(code_lengths(&hist).iter().max(), Some(&(MAX_LEN as u8)));
    let coded = encode(&input).expect("skewed input shrinks");
    assert_eq!(decode(&coded, input.len()).unwrap().0, input);
}

#[test]
fn roundtrips_and_shrinks_text() {
    let mut text = Vec::new();
    for i in 0..300 {
        text.extend_from_slice(format!("record {i}: the quick brown fox\n").as_bytes());
    }
    let coded = encode(&text).expect("text must shrink");
    assert!(coded.len() < text.len());
    let (back, used) = decode(&coded, text.len()).unwrap();
    assert_eq!(back, text);
    assert_eq!(used, coded.len());
}

#[test]
fn single_symbol_and_skewed_inputs_roundtrip() {
    for input in [vec![7u8; 500], (0..=255u8).cycle().take(3000).collect::<Vec<_>>()] {
        if let Some(coded) = encode(&input) {
            let (back, _) = decode(&coded, input.len()).unwrap();
            assert_eq!(back, input);
        }
    }
}

#[test]
fn corrupt_headers_reject() {
    let text = b"aaaaabbbbbcccccdddddaaaaabbbbb".repeat(20);
    let mut coded = encode(&text).unwrap();
    // Over-full Kraft sum: every symbol claims a 1-bit code.
    for b in coded.iter_mut().take(HEADER_LEN) {
        *b = 0x11;
    }
    assert!(decode(&coded, text.len()).is_err());
    assert!(decode(&[0u8; 10], 5).is_err(), "short header must reject");
}
