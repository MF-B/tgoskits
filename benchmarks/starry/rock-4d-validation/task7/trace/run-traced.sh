#!/bin/sh
# Run on an otherwise idle RK3576 board. Keep incomplete runs for diagnosis.
set -eu
out=$1
seconds=${2:-3600}
case "$seconds" in
    *[!0-9]*|'') echo "Expected soak duration in seconds" >&2; exit 1 ;;
esac
if [ "$seconds" -lt 1 ] || [ "$seconds" -gt 86400 ]; then
    echo "Use a duration from 1 to 86400 seconds" >&2
    exit 1
fi
# Request a small margin so both independently measured frame windows and
# their common intersection can still reach the requested target.
soak_request=$((seconds + 5))
demo=/opt/rk3576-npu-demo
lib=/opt/ros2-loopback/lib
export LD_LIBRARY_PATH=$demo:$lib
mkdir "$out"
# seal rejects symlinks; copy the real model into the trial.
cp -L "$PWD/mobile.rknn" "$out/mobile.rknn"
bin=$PWD
cd "$out"

launch() {
    if [ -x "$lib/ld-linux-aarch64.so.1" ]; then
        "$lib/ld-linux-aarch64.so.1" --library-path "$LD_LIBRARY_PATH" "$@"
    else
        "$@"
    fi
}

bench() {
    launch "$bin/bench" "$@" >"$4.log" 2>&1
}

capture() {
    trace_tag=$1
    shift
    "$bin/capture" start
    workload_status=0
    "$@" || workload_status=$?
    "$bin/capture" dump >"$trace_tag.raw"
    return "$workload_status"
}

pair() {
    bench A 1 "$3" "$1a" "$1b" "$5" &
    left=$!
    bench B "$2" "$4" "$1b" "$1a" "$5" &
    right=$!
    result=0
    wait "$left" || result=1
    wait "$right" || result=1
    return "$result"
}

sha256sum "$demo/tennis-rk3576-heads-fp16.rknn" mobile.rknn \
    "$demo/input.ppm" "$demo/librknnrt.so" "$bin/bench" "$bin/lifetime" >inputs.sha256
bench A 1 1 refa - ref
bench B 2 1 refb - ref
sha256sum A.ref B.ref >>inputs.sha256

bench A 1 40 soloa - run
bench B 1 800 solob1 - run
bench B 2 800 solob2 - run
capture same pair same 1 40 800 run
capture split pair split 2 40 800 run
pair soak 2 "$soak_request" "$soak_request" soak
launch "$bin/lifetime" >lifetime.log 2>&1
capture busy bench A 1 1 busy - close
sha256sum -c inputs.sha256 >checked.log
printf '%s\n' "$seconds" >complete
