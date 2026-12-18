#!/bin/sh
# Run after the fixed-versus-dynamic measurement with the same reference files.
set -eu
bin=$PWD
cd "$1/eight"
lib=/opt/ros2-loopback/lib
demo=/opt/rk3576-npu-demo
run() {
    timeout 70 "$lib/ld-linux-aarch64.so.1" --library-path "$demo:$lib" "$bin/$@"
}
readpoint() {
    run opp get >"$1.opp"
    cat "$1.opp"
    grep -q "ret=0 after=$2$" "$1.opp"
}
sha256sum -c inputs.sha256
for i in 1 2 3; do
    echo "CYCLE $i"
    sleep 1
    readpoint "idle$i" 700000000,775000
    run bench A 1 60 "single$i" - run >"single$i.log" 2>&1 &
    worker=$!
    sleep 2
    readpoint "active$i" 800000000,800000
    wait "$worker"
    tail -n 1 "single$i.log"
    sleep 1
    readpoint "final$i" 700000000,775000
done
sha256sum -c inputs.sha256
tar -czf "$bin/$1-repeat.tar.gz" idle*.opp active*.opp final*.opp single*.log inputs.sha256
sha256sum "$bin/$1-repeat.tar.gz"
