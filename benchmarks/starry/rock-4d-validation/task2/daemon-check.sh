#!/bin/sh
set -eu
. /root/r4check/humble/ros-env.sh
cd /root/r4check
work=$(mktemp -d)
python3 -V
which ros2
timeout 20 ros2 daemon status >"$work/status"
cat "$work/status"
grep -q 'daemon is not running' "$work/status"
python3 -u -c 'import rclpy
rclpy.init()
n = rclpy.create_node("rock4d_check")
print("READY", n.get_fully_qualified_name(), flush=True)
try:
    rclpy.spin(n)
except (KeyboardInterrupt, rclpy.executors.ExternalShutdownException):
    pass
finally:
    n.destroy_node()
    if rclpy.ok(): rclpy.shutdown()' >"$work/node.log" 2>&1 &
pid=$!
cleanup() {
    kill -INT "$pid" 2>/dev/null || :
    sleep 1
    kill -TERM "$pid" 2>/dev/null || :
    wait "$pid" || :
    rm -f "$work/node.log" "$work/status" "$work/nodes"
    rmdir "$work" || :
}
trap cleanup EXIT
i=0
until grep -q '^READY /rock4d_check' "$work/node.log"; do
    i=$((i+1))
    if [ "$i" -gt 18 ] || ! kill -0 "$pid" 2>/dev/null; then cat "$work/node.log"; exit 1; fi
    sleep 1
done
cat "$work/node.log"
echo "node pid=$pid"
for round in 1 2 3 4; do
    echo "round $round"
    echo "ros2 daemon start"
    timeout 25 ros2 daemon start
    timeout 20 ros2 daemon status >"$work/status"
    cat "$work/status"
    grep -q 'daemon is running' "$work/status"
    echo "ros2 node list"
    i=0
    while :; do
        timeout 20 ros2 node list >"$work/nodes"
        cat "$work/nodes"
        grep -qx '/rock4d_check' "$work/nodes" && break
        i=$((i+1))
        if [ "$i" -gt 4 ]; then timeout 20 ros2 daemon stop; exit 1; fi
        sleep 1
    done
    kill -0 "$pid"
    echo "ros2 daemon stop"
    status=0
    timeout 20 ros2 daemon stop || status=$?
    echo "stop_rc=$status"
    [ "$status" = 0 ] || exit "$status"
    timeout 20 ros2 daemon status >"$work/status"
    cat "$work/status"
    grep -q 'daemon is not running' "$work/status"
done
echo R4_DAEMON_FOUR_ROUNDS_PASSED
