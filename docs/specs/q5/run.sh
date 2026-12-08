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

CFGS=(
    NoBarrier.cfg
    QSBR.cfg
    QSBRWithLongLived.cfg
    QSBRLease.cfg
    Liveness.cfg
    SplitEarly.cfg
    SplitOrdered.cfg
    LivenessOrdered.cfg
)

for cfg in "${CFGS[@]}"; do
    name="${cfg%.cfg}"
    log="out/${name}.log"
    metadir="$(mktemp -d)"

    java -XX:+UseParallelGC \
        -cp "$JAR" tlc2.TLC \
        -workers auto \
        -metadir "$metadir" \
        -config "$cfg" \
        Q5Retire.tla >"$log" 2>&1
    rm -rf "$metadir"

    if grep -q "Model checking completed. No error has been found." "$log"; then
        result="No error has been found"
    else
        viol="$(grep -m1 -E 'Error: (Invariant|Temporal properties|Action property|Property).*is violated|Error: .*' "$log" | sed 's/^Error: //')"
        result="${viol:-FAILED (see $log)}"
    fi

    distinct="$(grep -oE '[0-9]+ distinct states found' "$log" | tail -n 1)"
    distinct="${distinct:-unknown distinct states}"

    elapsed="$(grep -oE 'Finished in [^ ]+ at' "$log" | sed 's/ at$//' | tail -n 1)"
    elapsed="${elapsed:-Finished in unknown}"

    printf '%-22s | %-52s | %-28s | %s\n' "$cfg" "$result" "$distinct" "$elapsed"
done
