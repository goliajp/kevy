#!/bin/bash
# v2.7 text-kind gate — RFC D5 clamps against a real server:
#
#   1. IDX.QUERY MATCH p95 < 20ms @ 1M docs (~100 bytes mixed-script
#      text each), median-connection protocol.
#   2. Text memory formula (RFC D4): IDX.VERIFY bytes vs
#      Σ_token(len+48) + postings×24 + docs×32, within ±30%
#      (the formula IS the measured stats shape — this clamp guards
#      the ratio of formula-to-RSS-delta instead: formula must
#      explain ≥ half and ≤ 1.5× of the real growth).
#
# POSITIONS=1 runs the step-5 variant: the index is created WITH
# POSITIONS and clamp 1 measures phrase-query p95 (its own threshold,
# adjacency is heavier than a term walk) while clamp 2's formula now
# includes the positional side-channel's bytes — the memory/latency half
# of the positions step, re-baselined here rather than after the fact.
#
# Usage: bash bench/textgate.sh <kevy-binary>          # term baseline
#        POSITIONS=1 bash bench/textgate.sh <kevy-binary>  # phrase / positions
#        FIELDS=1    bash bench/textgate.sh <kevy-binary>  # multi-field / IN
#        VALUES=1    bash bench/textgate.sh <kevy-binary>  # stored values / FILTER
#        ORDER=1     bash bench/textgate.sh <kevy-binary>  # SORT / DISTINCT
#        TYPO=1      bash bench/textgate.sh <kevy-binary>  # edit-distance expansion
set -u
BIN=${1:?usage: textgate.sh <kevy-binary>}
PORT=7052
DIR=$(mktemp -d /tmp/kevy-textgate-XXXXXX)
# The rule the repo already has: a gate script
# traps its own cleanup. Without this an interrupted run leaks both the
# server and $DIR.
trap 'kill $SRV 2>/dev/null; wait $SRV 2>/dev/null; rm -rf "$DIR"' EXIT INT TERM

PIN=""
command -v taskset >/dev/null 2>&1 && PIN="taskset -c 0-7"
CLIENT_PIN=""
command -v taskset >/dev/null 2>&1 && CLIENT_PIN="taskset -c 8-15"
# The port is fixed, so back-to-back runs race: the previous server can
# still hold it when the next one starts, and the new server dies on bind
# while the client talks to a corpse. Seen as a run that reports no p95 at
# all. Wait for the port to come free instead of assuming it is.
for _ in $(seq 1 60); do
    # A successful connect means someone still holds it; the subshell drops
    # the descriptor either way.
    (exec 3<>/dev/tcp/127.0.0.1/$PORT) 2>/dev/null || break
    sleep 0.5
done
env KEVY_BIND=127.0.0.1 $PIN "$BIN" --threads 8 --port $PORT --dir "$DIR" --no-aof >/dev/null 2>&1 &
SRV=$!
sleep 1.2

$CLIENT_PIN python3 - "$PORT" "$SRV" "${POSITIONS:-0}" "${PREFIX:-0}" "${FIELDS:-0}" "${VALUES:-0}" "${ORDER:-0}" "${TYPO:-0}" <<'PYEOF'
import socket, sys, time

port = int(sys.argv[1])
srv_pid = int(sys.argv[2])
# POSITIONS=1 creates the index WITH POSITIONS and measures phrase-query
# p95 instead of term p95 — the positional side-channel's memory (its
# term in the IDX.VERIFY formula) and phrase latency are step 5's lx64
# half. PREFIX=1 measures `word*` prefix-query p95 over the ordered term
# dictionary. FIELDS=1 indexes a title beside the body and runs `IN title`
# — the per-field lists' memory term and the scoped walk's latency.
# VALUES=1 stores a price per document and runs `FILTER price RANGE …` —
# the stored column's memory term and the filtered walk's
# latency (step 8). ORDER=1 reuses that corpus for `SORT price ASC` and
# `DISTINCT price`: both select by a stored value rather than by score, so
# neither can use the impact buckets' ordering, and the cost of that is
# measured rather than assumed. The default is the pre-positions gate,
# byte-unchanged.
with_pos = len(sys.argv) > 3 and sys.argv[3] == "1"
with_prefix = len(sys.argv) > 4 and sys.argv[4] == "1"
with_fields = len(sys.argv) > 5 and sys.argv[5] == "1"
with_values = len(sys.argv) > 6 and sys.argv[6] == "1"
with_order = len(sys.argv) > 7 and sys.argv[7] == "1"
with_typo = len(sys.argv) > 8 and sys.argv[8] == "1"

def connect():
    s = socket.create_connection(("127.0.0.1", port))
    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    return s

def enc(*parts):
    buf = b"*%d\r\n" % len(parts)
    for p in parts:
        if isinstance(p, str):
            p = p.encode()
        buf += b"$%d\r\n%s\r\n" % (len(p), p)
    return buf

def read_reply(sock, buf):
    def line():
        while b"\r\n" not in buf[0]:
            _chunk = sock.recv(1 << 20)
            if not _chunk:
                raise AssertionError('server closed the connection mid-reply')
            buf[0] += _chunk
        l, _, rest = buf[0].partition(b"\r\n")
        buf[0] = rest
        return l
    l = line()
    t, body = l[:1], l[1:]
    if t in (b"+", b"-", b":"):
        return l
    if t == b"$":
        n = int(body)
        if n < 0:
            return None
        while len(buf[0]) < n + 2:
            _chunk = sock.recv(1 << 20)
            if not _chunk:
                raise AssertionError('server closed the connection mid-reply')
            buf[0] += _chunk
        out, buf[0] = buf[0][:n], buf[0][n + 2:]
        return out
    if t == b"*":
        return [read_reply(sock, buf) for _ in range(int(body))]
    raise RuntimeError(l)

def cmd(sock, buf, *parts):
    sock.sendall(enc(*parts))
    return read_reply(sock, buf)

def rss_kb():
    with open(f"/proc/{srv_pid}/status") as f:
        for ln in f:
            if ln.startswith("VmRSS:"):
                return int(ln.split()[1])
    return 0

# Zipfian-ish vocabulary (rank r keyword appears with frequency ~1/r):
# a 14-word corpus is degenerate — every term hits ~40% of docs and NO
# ranking engine can prune a uniform corpus. Real text is Zipfian.
import random
random.seed(7)
VOCAB = [f"w{r}" for r in range(10_000)]
def pick():
    # inverse-CDF Zipf-ish sample over ranks
    u = random.random()
    return VOCAB[min(int(10_000 ** u) - 1, 9_999)]
# CJK likewise Zipfian: 2000 synthetic two-char words over a char
# pool (a uniform rotating window is the same degenerate shape —
# every bigram ~11% df with equal upper bounds, unprunable).
POOL = [chr(c) for c in range(0x4E00, 0x4E00 + 900)]
CJK_VOCAB = ["".join((POOL[(i * 37) % 900], POOL[(i * 61 + 13) % 900])) for i in range(2000)]
def pick_cjk():
    u = random.random()
    return CJK_VOCAB[min(int(2000 ** u) - 1, 1999)]
N = 1_000_000
s = connect(); buf = [b""]
t0 = time.time()
batch = []
for i in range(N):
    w = " ".join(pick() for _ in range(10))
    cj = "".join(pick_cjk() for _ in range(3))
    body = f"{w} {cj} doc{i}"
    if with_fields:
        # A short title beside the body: the shape `IN` exists for, and
        # the one that makes a field-scoped length normalisation differ
        # from a whole-document one.
        batch.append(enc("HSET", f"a:{i}", "title", f"{pick()} doc{i}", "body", body))
    elif with_values or with_order:
        # A price per document, so the stored column has a full corpus in
        # it and a filter has a spread to select from.
        batch.append(enc("HSET", f"a:{i}", "body", body, "price", str(i % 1000)))
    else:
        batch.append(enc("HSET", f"a:{i}", "body", body))
    if len(batch) == 2000:
        s.sendall(b"".join(batch))
        for _ in range(len(batch)):
            read_reply(s, buf)
        batch = []
if batch:
    s.sendall(b"".join(batch))
    for _ in range(len(batch)):
        read_reply(s, buf)
print(f"textgate: loaded {N} docs in {time.time()-t0:.1f}s")

rss_before = rss_kb()
if with_fields:
    create_args = ["IDX.CREATE", "a_body", "ON", "PREFIX", "a:", "FIELDS", "title", "body",
                   "TYPE", "str", "KIND", "text"]
elif with_values or with_order:
    create_args = ["IDX.CREATE", "a_body", "ON", "PREFIX", "a:", "FIELD", "body",
                   "TYPE", "str", "KIND", "text", "VALUES", "price", "TYPES", "i64"]
else:
    create_args = ["IDX.CREATE", "a_body", "ON", "PREFIX", "a:", "FIELD", "body", "TYPE", "str", "KIND", "text"]
if with_pos:
    create_args += ["WITH", "POSITIONS"]
r = cmd(s, buf, *create_args)
assert r == b"+OK", r
t0 = time.time()
while True:
    r = cmd(s, buf, "IDX.QUERY", "a_body", "MATCH", "rust", "LIMIT", "1")
    if isinstance(r, list):
        break
    if time.time() - t0 > 600:
        print("textgate: FAIL — build timeout"); sys.exit(1)
    time.sleep(0.5)
print(f"textgate: text index built in {time.time()-t0:.1f}s")

# ---- clamp 1: MATCH p95 median-conn ----
# term mode: head (w0/w1 ~ in most docs), mid, tail, CJK.
# positions mode: quoted phrases instead — a phrase anchors on its rarest
# token's candidate set, then verifies adjacency, so a head+tail phrase
# ("w0 w9000") is the light case and a head+head one ("w0 w1") the heavy
# one. Phrase latency is inherently above term latency (adjacency walk),
# so it carries its own threshold.
#
# Each threshold is three times the slowest median-connection p95 of five
# runs per mode on the box (2026-10-04, with the ordered term dictionary
# and the per-field impact lists): term 4.03ms, phrase 22.16, prefix 39.26,
# scoped 8.59, filtered 25.69, ordered 31.61, typo 10.58. Every run passed
# the memory clamp (formula/RSS 0.62-0.87). Widening one means measuring
# again and saying why in the commit.
if with_order:
    # SORT and DISTINCT both walk every candidate: the impact buckets are
    # ordered by score, which is not what either selects by.
    queries = [("w0 w1",), ("w512",), ("w3 w800",), ("w9000",), ("w0 w9000",)]
    p95_limit = 95.0
elif with_values:
    # A filtered query gives up MaxScore pruning by design (the buckets
    # are ordered by an unfiltered score), so it walks every candidate.
    # That is the cost being measured, and it carries its own threshold.
    queries = [("w0 w1",), ("w512",), ("w3 w800",), ("w9000",), ("w0 w9000",)]
    p95_limit = 77.0
elif with_fields:
    # Scoped queries walk the per-field impact lists with the same
    # MaxScore stop an unscoped query has.
    queries = [("w0 w1",), ("w512",), ("w3 w800",), ("w9000",), ("w0 w9000",)]
    p95_limit = 26.0
elif with_typo:
    # TYPO expands each bare term by edit distance over the ordered term
    # dictionary, skipping every prefix already over budget. Measured on
    # the same 1M-term dictionary: the doc-marker tokens make it large on
    # purpose.
    queries = [("w123",), ("w4567",), ("w89",), ("w2345",), ("w678",)]
    p95_limit = 32.0
elif with_prefix:
    # `word*` prefixes of varying breadth, read as a range of the ordered
    # term dictionary; the doc-marker tokens make it a ~1M-term dictionary,
    # and `w1*` alone matches over 100k of them.
    queries = [("w1*",), ("w50*",), ("w9*",), ("w123*",), ("w7*",)]
    p95_limit = 118.0
elif with_pos:
    queries = [('"w0 w1"',), ('"w2 w300"',), ('"w0 w9000"',),
               ('"w100 w4000"',), ('"w5 w50"',)]
    p95_limit = 67.0
else:
    queries = [("w0 w1 w512",), (CJK_VOCAB[0] + CJK_VOCAB[70],), ("w3 w800 w4000",),
               (CJK_VOCAB[2] + " " + CJK_VOCAB[900],), ("w0 w9000",)]
    p95_limit = 12.0
p95s = []
for _ in range(6):
    c = connect(); cb = [b""]
    lat = []
    for i in range(100):
        q = queries[i % len(queries)][0]
        t = time.time()
        args = ["IDX.QUERY", "a_body", "MATCH", q, "LIMIT", "10"]
        if with_values:
            # Half the corpus qualifies: selective enough to exercise the
            # predicate, broad enough that the page still fills.
            args += ["FILTER", "price", "RANGE", "0", "499"]
        if with_order:
            # Alternate the two clauses so one run covers both walks.
            args += ["SORT", "price", "ASC"] if i % 2 == 0 else ["DISTINCT", "price"]
        if with_typo:
            args += ["TYPO", "1"]
        if with_fields:
            # Scoped to the title: the per-field walk.
            args += ["IN", "title"]
        r = cmd(c, cb, *args)
        lat.append(time.time() - t)
        # A phrase may legitimately match no document (adjacency is rare
        # in a shuffled corpus); a term query must return hits.
        assert isinstance(r, list) and (with_pos or len(r) > 0), r
    lat.sort()
    p95s.append(lat[94] * 1000)
    c.close()
p95s.sort()
kind = "typo" if with_typo else ("phrase" if with_pos else (
    "scoped MATCH"
    if with_fields
    else ("ordered MATCH" if with_order else ("filtered MATCH" if with_values else "MATCH"))
))
print(f"textgate: {kind} p95 per-conn median={p95s[3]:.2f}ms worst={p95s[5]:.2f}ms")
if p95s[3] >= p95_limit:
    print(f"textgate: FAIL — {kind} median-conn p95 {p95s[3]:.2f}ms >= {p95_limit}ms"); sys.exit(1)

# ---- clamp 2: memory formula vs RSS growth ----
r = cmd(s, buf, "IDX.VERIFY", "a_body")
kv = {r[i].decode(): r[i+1].decode() for i in range(0, len(r), 2)}
formula = int(kv["bytes"])
# Per-kind VERIFY vocabulary (docs/indexes.md): a text index answers
# docs/bytes/postings/tokens. This read "entries" — the scalar kinds'
# word — from before the vocabularies split, and the gate had not run
# against a live server since.
docs = int(kv["docs"])
assert docs == N, kv
rss_after = rss_kb()
growth = (rss_after - rss_before) * 1024
ratio = formula / growth if growth > 0 else 0
print(f"textgate: formula={formula/2**20:.0f}MiB rss-growth={growth/2**20:.0f}MiB ratio={ratio:.2f}")
if not (0.5 <= ratio <= 1.5):
    print(f"textgate: FAIL — formula explains {ratio:.2f}x of RSS growth (want 0.5-1.5)"); sys.exit(1)
print("textgate: PASS")
PYEOF
RC=$?
# Teardown is the trap's job now, including the `wait` that keeps the next
# run from racing this server for the port.
exit $RC
