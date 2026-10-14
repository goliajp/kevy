#!/usr/bin/env python3
"""Write kevy-text's Unicode tables from this Python's unicodedata.

    python3 tools/gen_unicode_tables.py [--check]

Three generated files under crates/kevy-text/src/unicode/:

- fold.rs     one-character compatibility folds (the NFKC mappings that
              yield a single character) for the blocks an East Asian text
              carries width and compatibility variants in
- compose.rs  canonical primary composites (NFC pairs), so a decomposed
              kana with its voiced mark, or a Latin letter with its accent,
              indexes as the precomposed character
- class.rs    the characters that are cut into bigrams (Han, kana, hangul,
              bopomofo letters) and the combining marks

The tables carry the Unicode version they were built from, and refuse to
be written from a Python whose unicodedata is older than the last one.
--check compares instead of writing, and fails when a file differs.
"""

import argparse
import pathlib
import subprocess
import sys
import unicodedata

ROOT = pathlib.Path(__file__).resolve().parent.parent
OUT = ROOT / "crates" / "kevy-text" / "src" / "unicode"
MIN_VERSION = (17, 0, 0)

FOLD_BLOCKS = [
    (0x2E80, 0x2EFF),  # CJK radicals supplement
    (0x2F00, 0x2FDF),  # Kangxi radicals
    (0x3130, 0x318F),  # Hangul compatibility jamo
    (0xF900, 0xFAFF),  # CJK compatibility ideographs
    (0xFF00, 0xFFEF),  # halfwidth and fullwidth forms
    (0x2F800, 0x2FA1F),  # CJK compatibility ideographs supplement
]

BIGRAM_PREFIXES = (
    "CJK UNIFIED IDEOGRAPH-",
    "CJK COMPATIBILITY IDEOGRAPH-",
    "HIRAGANA ",
    "KATAKANA ",
    "KATAKANA-HIRAGANA ",
    "HENTAIGANA ",
    "HANGUL SYLLABLE ",
    "HANGUL CHOSEONG ",
    "HANGUL JUNGSEONG ",
    "HANGUL JONGSEONG ",
    "BOPOMOFO ",
)
BIGRAM_EXTRA = {0x3005, 0x3006, 0x3007, 0x303B}  # 々 〆 〇 〻
HANGUL_LO, HANGUL_HI = 0xAC00, 0xD7A3
LETTER_CATS = {"Lo", "Lm", "Nl"}
MARK_CATS = {"Mn", "Mc", "Me"}

HEADER = "// CODEGEN: tools/gen_unicode_tables.py - Unicode {ver} data for kevy-text's analysis\n"


def scalars():
    for cp in range(0x110000):
        if 0xD800 <= cp <= 0xDFFF:
            continue
        yield cp


def fold_pairs():
    out = []
    for lo, hi in FOLD_BLOCKS:
        for cp in range(lo, hi + 1):
            n = unicodedata.normalize("NFKC", chr(cp))
            if len(n) == 1 and ord(n) != cp:
                out.append((cp, ord(n)))
    return out


def compose_triples():
    out = []
    for cp in scalars():
        if HANGUL_LO <= cp <= HANGUL_HI:
            continue  # composed by the Hangul algorithm, not a table
        d = unicodedata.decomposition(chr(cp))
        if not d or d.startswith("<"):
            continue
        parts = [int(x, 16) for x in d.split()]
        if len(parts) != 2:
            continue
        if unicodedata.normalize("NFC", chr(parts[0]) + chr(parts[1])) == chr(cp):
            out.append((parts[0], parts[1], cp))
    out.sort()
    return out


def is_bigram(cp):
    c = chr(cp)
    if unicodedata.category(c) not in LETTER_CATS:
        return False
    if cp in BIGRAM_EXTRA:
        return True
    name = unicodedata.name(c, "")
    return name.startswith(BIGRAM_PREFIXES) and "FILLER" not in name


def ranges(pred):
    out, start, prev = [], None, None
    for cp in scalars():
        if pred(cp):
            if start is None:
                start = cp
            elif cp != prev + 1:
                out.append((start, prev))
                start = cp
            prev = cp
    if start is not None:
        out.append((start, prev))
    return out


def flat(nums, per_line):
    lines = []
    for i in range(0, len(nums), per_line):
        lines.append("    " + " ".join(f"0x{n:X}," for n in nums[i:i + per_line]))
    return "\n".join(lines)


def fold_rs(ver):
    pairs = fold_pairs()
    nums = [n for p in pairs for n in p]
    return (
        HEADER.format(ver=ver)
        + "//! One-character compatibility folds, `(from, to)` ascending by `from`.\n\n"
        + f"pub(super) static FOLD: [(char, char); {len(pairs)}] = super::pairs(&[\n"
        + flat(nums, 12)
        + "\n]);\n"
    )


def compose_rs(ver):
    triples = compose_triples()
    nums = [n for t in triples for n in t]
    seconds = {b for _, b, _ in triples}
    second = ranges(lambda cp: cp in seconds)
    return (
        HEADER.format(ver=ver)
        + "//! Canonical primary composites, `(first, second, composite)` ascending\n"
        + "//! by `(first, second)`.\n\n"
        + f"pub(super) static COMPOSE: [(char, char, char); {len(triples)}] = super::triples(&[\n"
        + flat(nums, 12)
        + "\n]);\n\n"
        + "/// Every character that is the second half of a composite above.\n"
        + f"pub(super) static SECOND: [(char, char); {len(second)}] = super::pairs(&[\n"
        + flat([n for r in second for n in r], 12)
        + "\n]);\n"
    )


def class_rs(ver):
    big = ranges(is_bigram)
    mark = ranges(lambda cp: unicodedata.category(chr(cp)) in MARK_CATS)
    return (
        HEADER.format(ver=ver)
        + "//! Character classes as inclusive ranges, ascending.\n\n"
        + "/// Han, kana, hangul and bopomofo letters: the runs cut into bigrams.\n"
        + f"pub(super) static BIGRAM: [(char, char); {len(big)}] = super::pairs(&[\n"
        + flat([n for r in big for n in r], 12)
        + "\n]);\n\n"
        + "/// Combining marks (Mn, Mc, Me).\n"
        + f"pub(super) static MARK: [(char, char); {len(mark)}] = super::pairs(&[\n"
        + flat([n for r in mark for n in r], 12)
        + "\n]);\n"
    )


def rustfmt(text):
    """The text as `cargo fmt` leaves it, so a format pass never makes the
    check fail."""
    out = subprocess.run(["rustfmt", "--edition", "2024", "--emit", "stdout"], input=text,
                         capture_output=True, text=True, check=True)
    return out.stdout


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--check", action="store_true")
    args = ap.parse_args()
    ver = unicodedata.unidata_version
    if tuple(int(x) for x in ver.split(".")) < MIN_VERSION:
        sys.exit(f"unicodedata is {ver}; the tables were built from {'.'.join(map(str, MIN_VERSION))}")
    files = {
        name: rustfmt(text)
        for name, text in [("fold.rs", fold_rs(ver)), ("compose.rs", compose_rs(ver)), ("class.rs", class_rs(ver))]
    }
    bad = 0
    for name, text in files.items():
        path = OUT / name
        if args.check:
            if not path.exists() or path.read_text() != text:
                print(f"{path.relative_to(ROOT)} differs from the generator", file=sys.stderr)
                bad += 1
        else:
            path.write_text(text)
            print(f"wrote {path.relative_to(ROOT)} ({len(text.splitlines())} lines)")
    sys.exit(1 if bad else 0)


if __name__ == "__main__":
    main()
