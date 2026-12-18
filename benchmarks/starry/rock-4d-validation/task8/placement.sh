#!/bin/sh
# Run after compare.sh and cycle.sh. Reuse their binaries, inputs and references.
set -eu
bin=$PWD
lib=/opt/ros2-loopback/lib
export LD_LIBRARY_PATH=/opt/rk3576-npu-demo:$lib
cd "$1"
sha256sum -c inputs.sha256
mkdir placement
cd placement
for file in A.ref B.ref mobile.rknn inputs.sha256; do
    ln -s "../$file" "$file"
done

launch() {
    if [ -x "$lib/ld-linux-aarch64.so.1" ]; then
        "$lib/ld-linux-aarch64.so.1" --library-path "$LD_LIBRARY_PATH" "$@"
    else
        "$@"
    fi
}

readback() {
    launch "$bin/opp" get >"$1.opp" || return 1
    cat "$1.opp"
    grep -q "ret=0 after=$2$" "$1.opp"
}

# Same model, frame, mask and rendezvous arguments as task7/run.sh.
pair() {
    readback "$1-before" 700000000,775000
    launch "$bin/bench" A 1 40 "$1a" "$1b" run >"$1a.log" 2>&1 &
    left=$!
    launch "$bin/bench" B "$2" 800 "$1b" "$1a" run >"$1b.log" 2>&1 &
    right=$!
    result=0
    sleep 1
    readback "$1-active" 800000000,800000 || result=1
    wait "$left" || result=1
    wait "$right" || result=1
    sleep 1
    readback "$1-after" 700000000,775000 || result=1
    return "$result"
}

pair same 1
pair split 2
sha256sum -c inputs.sha256
echo "completed same and split workloads" >complete
