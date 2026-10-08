//! A byte string every match must contain, found before matching: the
//! longest run of single bytes in the top-level concatenation. A value
//! without it cannot match, so the full matcher never runs on it. Bytes
//! read under case folding compare folded.

use super::{Kind, Node};

/// The run a match must contain, and whether it compares folded.
pub(crate) struct Must {
    bytes: Vec<u8>,
    folded: bool,
}

impl Must {
    /// The run for `root`, when it has one of at least two bytes (a single
    /// byte rules out too little to pay for the scan).
    pub(super) fn of(root: &Node) -> Option<Must> {
        let mut pieces = Vec::new();
        super::litopt::flatten(root, &mut pieces);
        let (mut best, mut run): (Option<Must>, Must) =
            (None, Must { bytes: Vec::new(), folded: false });
        for p in pieces.iter().copied().chain([&Node::Empty]) {
            match p {
                Node::Set(_, Kind::Byte(b)) => run.bytes.push(*b),
                Node::Set(_, Kind::Pair(b)) => {
                    run.bytes.push(*b);
                    run.folded = true;
                }
                // a zero-width test ends no run
                Node::Assert(_) => {}
                _ => {
                    if run.bytes.len() > best.as_ref().map_or(1, |b| b.bytes.len()) {
                        best = Some(core::mem::replace(
                            &mut run,
                            Must { bytes: Vec::new(), folded: false },
                        ));
                    } else {
                        run = Must { bytes: Vec::new(), folded: false };
                    }
                }
            }
        }
        best
    }

    /// Whether `s` holds the run.
    pub(super) fn in_value(&self, s: &[u8]) -> bool {
        let n = self.bytes.len();
        if self.folded {
            s.windows(n).any(|w| w.eq_ignore_ascii_case(&self.bytes))
        } else {
            s.windows(n).any(|w| w == self.bytes.as_slice())
        }
    }
}
