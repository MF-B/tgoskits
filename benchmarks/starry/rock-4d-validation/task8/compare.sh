#!/bin/sh
# Run once after boot, before the first SetFreq on an otherwise idle board.
set -eu
out=$1
bin=$PWD
demo=/opt/rk3576-npu-demo
lib=/opt/ros2-loopback/lib
export LD_LIBRARY_PATH=$demo:$lib
mkdir "$out"
ln -s "$bin/mobile.rknn" "$out/mobile.rknn"
cd "$out"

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

pair() {
    launch "$bin/bench" A 1 60 "$1a" "$1b" soak >"$1a.log" 2>&1 &
    left=$!
    launch "$bin/bench" B 2 60 "$1b" "$1a" soak >"$1b.log" 2>&1 &
    right=$!
    result=0
    for sample in 1 2 3; do
        sleep 10
        readback "$1-$sample" 800000000,800000 || result=1
    done
    wait "$left" || result=1
    wait "$right" || result=1
    return "$result"
}

sha256sum "$demo/tennis-rk3576-heads-fp16.rknn" mobile.rknn "$demo/input.ppm" \
    "$demo/librknnrt.so" "$bin/bench" >inputs.sha256
launch "$bin/bench" A 1 1 refa - ref >refa.log 2>&1
launch "$bin/bench" B 2 1 refb - ref >refb.log 2>&1
sha256sum A.ref B.ref >>inputs.sha256
readback fixed-before 800000000,800000
pair fixed
readback fixed-after 800000000,800000
launch "$bin/opp" start >start.opp
cat start.opp
sleep 1
readback dynamic-before 700000000,775000
pair dynamic
sleep 1
readback dynamic-after 700000000,775000
launch "$bin/opp" invalid >invalid.opp
cat invalid.opp
launch "$bin/guard" >guard.log
cat guard.log
# Check that the rejected requests did not poison the next submission.
launch "$bin/bench" A 1 30 recovery - run >recovery.log 2>&1
sleep 1
readback recovery-after 700000000,775000
sha256sum -c inputs.sha256
echo "completed fixed and dynamic workloads" >complete
