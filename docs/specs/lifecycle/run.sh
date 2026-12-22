#!/usr/bin/env bash
# Checks the configurations given as arguments, or all of them, JOBS at a time.
set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR" || exit 1

JAR="${TLA2TOOLS:-$HOME/.local/lib/tla2tools.jar}"
if [ ! -f "$JAR" ]; then
    echo "error: tla2tools.jar not found at $JAR (set TLA2TOOLS to override)" >&2
    exit 1
fi

mkdir -p out

# Configurations that should pass come first, the slowest ones before the others. The ones
# named Neg* expect a counterexample.
CFGS=(
    WorkerLiveness.cfg
    WorkerLivenessRetire.cfg
    WorkerLivenessStuck.cfg
    WorkerLivenessNoStopTimer.cfg
    Liveness.cfg
    LivenessNoStopTimer.cfg
    NegNoServeLiveness.cfg
    WorkerTwoWorkers.cfg
    WorkerTwoVcpus.cfg
    WorkerSafety.cfg
    Safety.cfg
    NegSingleReentry.cfg
    NegNoServeInPausing.cfg
    NegTimeoutResume.cfg
    NegTimeoutStop.cfg
    NegAbortDropsWaiters.cfg
    NegPowerOffInBusy.cfg
    NegNoEpoch.cfg
    NegLendInPausing.cfg
    NegIdleIgnoresRevoke.cfg
    NegIdleIgnoresRevokeLiveness.cfg
    NegKeepLateCore.cfg
    NegNoScan.cfg
    NegExitWithoutCore.cfg
    NegPauseIgnoresRetires.cfg
    NegDeadWorkerRevokes.cfg
)
if [ "$#" -gt 0 ]; then
    CFGS=("$@")
fi

JOBS="${JOBS:-6}"
WORKERS=$(($(nproc) / JOBS))
if ((WORKERS < 1)); then
    WORKERS=1
fi

check() {
    local cfg=$1 name log metadir result viol distinct elapsed
    name="${cfg%.cfg}"
    log="out/${name}.log"
    metadir="$(mktemp -d)"

    # -noGenerateSpecTE: do not write *_TTrace_*.tla/.bin files next to the spec.
    # -lncheck final: check temporal properties once, after the state graph is complete.
    java -XX:+UseParallelGC ${TLC_JAVA_OPTS:--Xmx16g} \
        -cp "$JAR" tlc2.TLC \
        -workers "$WORKERS" \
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

    printf '%-34s | %-58s | %-32s | %s\n' "$cfg" "$result" "$distinct" "$elapsed"
}

for cfg in "${CFGS[@]}"; do
    while (($(jobs -rp | wc -l) >= JOBS)); do
        wait -n
    done
    check "$cfg" &
done
wait
