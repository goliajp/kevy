#!/usr/bin/env bash
# embedgate — the embedded store's latency cells against their bars in
# bench/EMBEDDED-SLA.json, measured by crates/kevy-embedded/examples/embedded_sla.rs
# on a real disk.
#
#   bash bench/embedgate.sh            measure and judge
#   bash bench/embedgate.sh --raw N    print N runs' cells, for deriving bars
#
# A bar is three times the cell's P95 over ten runs on the box. Widening one
# means measuring again and saying why in the commit.
set -uo pipefail
cd "$(dirname "$0")/.."
SLA=bench/EMBEDDED-SLA.json
WORK=$(mktemp -d "${TMPDIR:-/tmp}/embedgate-XXXXXX")
trap 'rm -rf "$WORK"' EXIT
# writes to RAM cost nothing, so a tmpfs work dir would measure nothing
fstype=$(df --output=fstype "$WORK" 2>/dev/null | tail -1 | tr -d ' ')
if [ "${fstype:-}" = "tmpfs" ]; then
    echo "embedgate: REFUSED — the work dir is on tmpfs ($WORK); point TMPDIR at a real disk"
    exit 2
fi
cargo build -q --release -p kevy-embedded --example embedded_sla || {
    echo "embedgate: REFUSED — examples/embedded_sla did not build"
    exit 2
}
BIN=target/release/examples/embedded_sla

# instantaneous idle%, not loadavg, which measures the past
box_idle() {
    local u1 n1 s1 i1 u2 n2 s2 i2 _x
    read -r _x u1 n1 s1 i1 _ < /proc/stat; sleep 1
    read -r _x u2 n2 s2 i2 _ < /proc/stat
    echo $(( (i2 - i1) * 100 / ( (u2-u1) + (n2-n1) + (s2-s1) + (i2-i1) ) ))
}
if [ -r /proc/stat ]; then
    idle=$(box_idle)
    for _ in $(seq 60); do [ "$idle" -ge 80 ] && break; idle=$(box_idle); done
    [ "$idle" -ge 80 ] || { echo "embedgate: REFUSED — box busy (idle ${idle}% < 80%)"; exit 2; }
    echo "embedgate: box idle ${idle}% at start"
fi

if [ "${1:-}" = "--raw" ]; then
    for i in $(seq "${2:-10}"); do "$BIN" "$WORK/run$i" 2>/dev/null | sed "s/^/run$i /"; done
    exit 0
fi

"$BIN" "$WORK/run" 2>/dev/null > "$WORK/cells"
rc=$?
[ $rc -eq 0 ] || { echo "embedgate: FAIL — the measurement exited $rc"; exit 1; }
python3 - "$SLA" "$WORK/cells" <<'EOF'
import json, sys
bars = json.load(open(sys.argv[1]))["cells"]
seen = {}
for line in open(sys.argv[2]):
    _, name, size, ns = line.split()
    seen[f"{name}/{size}"] = int(ns)
# a cell measured without a bar, or a bar left unmeasured, is a gate that
# answers for less than it claims
if set(seen) != set(bars):
    print(f"embedgate: FAIL — cells {sorted(set(seen) ^ set(bars))} are measured or barred, not both")
    sys.exit(1)
over = 0
for k in sorted(bars):
    bar = bars[k]["bar_ns"]
    mark = "OVER" if seen[k] > bar else "ok"
    over += seen[k] > bar
    print(f"  {k:22} {seen[k]:>10} ns  bar {bar:>10}  {mark}")
print(f"embedgate: {'FAIL' if over else 'PASS'} ({len(bars)} cells, {over} over the bar)")
sys.exit(1 if over else 0)
EOF
