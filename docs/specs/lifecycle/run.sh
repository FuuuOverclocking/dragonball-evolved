#!/usr/bin/env bash
set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR" || exit 1

JAR="${TLA2TOOLS:-$HOME/.local/lib/tla2tools.jar}"
if [ ! -f "$JAR" ]; then
    echo "error: tla2tools.jar not found at $JAR (set TLA2TOOLS to override)" >&2
    exit 1
fi

mkdir -p out

# Positive configurations first, then the negative ones (each expects a counterexample).
CFGS=(
    Safety.cfg
    Liveness.cfg
    LivenessNoStopTimer.cfg
    NegSingleReentry.cfg
    NegNoServeInPausing.cfg
    NegTimeoutResume.cfg
    NegTimeoutStop.cfg
    NegAbortDropsWaiters.cfg
    NegPowerOffInBusy.cfg
    NegNoEpoch.cfg
    NegNoServeLiveness.cfg
)
if [ "$#" -gt 0 ]; then
    CFGS=("$@")
fi

for cfg in "${CFGS[@]}"; do
    name="${cfg%.cfg}"
    log="out/${name}.log"
    metadir="$(mktemp -d)"

    # -noGenerateSpecTE: do not write *_TTrace_*.tla/.bin files next to the spec.
    # -lncheck final: check temporal properties once, after the state graph is complete.
    java -XX:+UseParallelGC ${TLC_JAVA_OPTS:-} \
        -cp "$JAR" tlc2.TLC \
        -workers auto \
        -noGenerateSpecTE \
        -lncheck final \
        -metadir "$metadir" \
        -config "$cfg" \
        QuiesceAndStop.tla >"$log" 2>&1
    rm -rf "$metadir"

    if grep -q "Model checking completed. No error has been found." "$log"; then
        result="No error has been found"
    else
        viol="$(grep -m1 -E '^Error: ' "$log" | sed 's/^Error: //')"
        result="${viol:-FAILED (see $log)}"
    fi

    distinct="$(grep -oE '[0-9,]+ distinct states found' "$log" | tail -n 1)"
    distinct="${distinct:-unknown distinct states}"

    elapsed="$(grep -oE 'Finished in .+ at \(' "$log" | sed 's/ at ($//' | tail -n 1)"
    elapsed="${elapsed:-Finished in unknown}"

    printf '%-26s | %-58s | %-30s | %s\n' "$cfg" "$result" "$distinct" "$elapsed"
done
