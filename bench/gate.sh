#!/usr/bin/env bash
# Statistical regression gate (ADR-010): benchmarks two checkouts alternately on this machine
# and compares them with `hafen bench compare`.
#
#   bench/gate.sh <base-checkout> <head-checkout> <out-dir>
#
# Runs `cargo xtask bench-vm` in rounds: base, head, head, base, base, head, … so slow drift
# (thermal state, background activity) hits both sides equally. Each round measures
# HAFEN_GATE_ITERATIONS iterations after HAFEN_GATE_WARMUP warm-up ones per scenario; the
# rounds of a side are pooled by `hafen bench compare`. Defaults: 3 rounds × 10 = 30 samples per
# side, the minimum of ADR-010.
#
# Writes <out-dir>/{base,head}-<round>.json, gate.json and gate.md, and exits with the exit code
# of `hafen bench compare` (0 no regression, 1 regression, 3 invalid results); any other
# failure (build, a scenario failed) exits non-zero before comparing.
#
# Needs macOS on Apple Silicon with Virtualization.framework (not a GitHub-hosted runner: they
# have no nested virtualization) and the tools of `cargo xtask bench-vm`. The guest kernel comes
# from $HAFEN_TEST_KERNEL for both sides if set, otherwise each checkout builds its own with
# `cargo xtask kernel` (needs Docker), so kernel changes are measured too.
# Methodology: bench/methodology.md, section "Regression gate".
set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo "usage: $0 <base-checkout> <head-checkout> <out-dir>" >&2
    exit 2
fi

rounds=${HAFEN_GATE_ROUNDS:-3}
iterations=${HAFEN_GATE_ITERATIONS:-10}
warmup=${HAFEN_GATE_WARMUP:-3}
base=$(cd "$1" && pwd)
head=$(cd "$2" && pwd)
mkdir -p "$3"
out=$(cd "$3" && pwd)

checkout() {
    case $1 in
        base) echo "$base" ;;
        head) echo "$head" ;;
    esac
}

# Untimed preparation: kernel (unless given) and a throwaway run that builds and signs
# everything, so build work and its heat do not fall into the first measured round.
for side in base head; do
    dir=$(checkout "$side")
    echo "== $side: $(git -C "$dir" rev-parse HEAD)"
    if [[ -z ${HAFEN_TEST_KERNEL:-} && ! -f "$dir/target/kernel/Image" ]]; then
        (cd "$dir" && cargo xtask kernel)
    fi
    (cd "$dir" && cargo xtask bench-vm -n 1 --warmup 0 -o "$out/prepare-$side.json" >/dev/null)
    rm -f "$out/prepare-$side.json"
done

# ABBA order: base first in odd rounds, head first in even rounds.
for ((round = 1; round <= rounds; round++)); do
    if ((round % 2 == 1)); then order="base head"; else order="head base"; fi
    for side in $order; do
        echo "== round $round/$rounds: $side"
        (cd "$(checkout "$side")" &&
            cargo xtask bench-vm -n "$iterations" --warmup "$warmup" \
                -o "$out/$side-$round.json")
    done
done

# Compare with the head's CLI: the base may predate `hafen bench compare`.
base_files=()
head_files=()
for ((round = 1; round <= rounds; round++)); do
    base_files+=("$out/base-$round.json")
    head_files+=("$out/head-$round.json")
done
compare() {
    (cd "$head" && cargo run --quiet --locked -p hafen-cli -- "$@" bench compare \
        --base "${base_files[@]}" --head "${head_files[@]}")
}
status=0
compare --json >"$out/gate.json" || status=$?
compare >"$out/gate.md" || true
cat "$out/gate.md"
exit "$status"
