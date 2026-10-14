# kevy-text

Dictionary-free full-text search core for kevy: a script-aware
tokenizer over Unicode-normalized text (width, compatibility and
composition variants fold together; lowercased word tokens for Latin,
adjacent bigrams for Chinese, Japanese and Korean, with each character
also findable alone — no dictionary), per-shard inverted segments maintained synchronously
with writes, and BM25 ranking with shard-local statistics. Pure logic:
no I/O, no runtime.
