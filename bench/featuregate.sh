#!/usr/bin/env bash
# featuregate — kevy-embedded compiles with the feature sets its users pick.
#
# A default build turns every feature on, so code that reaches for an item
# another feature declares compiles there and nowhere else. `replicate`
# and `tier` are checked neither, each and both: the feed reads the
# tiering budget, and that broke every build with `replicate` alone.
#
# CI's iot job (through iotcheck.sh) and the precommit tier run this file.
set -uo pipefail
cd "$(dirname "$0")/.."

SETS=(
  core
  core,replicate
  core,tier
  core,replicate,tier
  core,persist
  core,index
  core,index,text,vector
  core,listener
)

fail=0
for f in "${SETS[@]}"; do
  echo "== kevy-embedded features: $f =="
  cargo check -q -p kevy-embedded --no-default-features --features "$f" || fail=1
done
[ $fail -eq 0 ] || { echo "featuregate: FAIL — a feature set above does not compile"; exit 1; }
echo "featuregate: PASS — ${#SETS[@]} feature sets compile"
