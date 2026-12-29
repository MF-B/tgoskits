#!/bin/sh
# Short functional checks only. For soak and repetition counts use robot-bench directly.
set -eu
here=$(CDPATH='' cd "$(dirname "$0")" && pwd)
usage() {
    echo 'Usage: ./smoke.sh [--stress] [new-result-directory]'
    echo 'The default suite uses up to 5 workers. --stress adds mixed UDP and 10/20-worker runs.'
    echo 'Only split20 opts into --starry-fast-exit (StarryOS 20-participant teardown workaround).'
    echo 'Warning: the stress cases have caused loss of serial access on ROCK 4D.'
}
stress=0
case ${1:-} in
    --help|-h) usage; exit 0 ;;
    --stress) stress=1; shift ;;
esac
root=${1:-smoke-$$}
if [ "$#" -gt 1 ] || [ "${root#-}" != "$root" ]; then
    usage >&2
    exit 2
fi
mkdir "$root"
fail=0
run_case() {
    name=$1
    shift
    echo "RUN $name"
    if "$here/robot-bench" --output "$root/$name" --duration 3 "$@" >"$root/$name.txt" 2>&1 &&
        "$here/robot-bench" verify "$root/$name"; then
        echo "PASS $name"
    else
        tail -n 4 "$root/$name.txt" >&2
        echo "FAIL $name log=$root/$name.txt" >&2
        fail=1
    fi
}
run_case udp --mode ipc --size 1M --rate 10
run_case shm --mode ipc --size 1M --rate 10 --transport shm
run_case many --mode ipc --size 1K --rate 100 --subscribers 3 --qos best_effort
run_case split --mode concurrent --processes 5
run_case composed --mode concurrent --layout composed --executor multi
run_case mixed-shm --mode concurrent --workload mixed --processes 5 --transport shm
run_case restart --mode restart --processes 5 --cycles 2
run_case recovery --mode recovery --processes 5 --target feedback --cycles 2
run_case soak --mode soak --processes 5 --interval 1
if [ "$stress" -eq 1 ]; then
    echo 'Starting stress cases. Keep a serial log and be prepared to reset the board.' >&2
    run_case mixed-udp --mode concurrent --workload mixed --processes 5
    run_case soak10 --mode soak --processes 10 --interval 1 --stop-timeout 60
    run_case recovery10 --mode recovery --processes 10 --target feedback --cycles 2
    # The 20-participant stress case is the only run that skips StarryOS teardown;
    # every other case (including other Starry runs) exits gracefully and lets
    # Fast DDS unlink its own SHM objects.
    run_case split20 --mode concurrent --processes 20 --depth 32 --stagger-ms 1000 --ready-timeout 180 --stop-timeout 60 --starry-fast-exit
fi
echo "Results in $root"
exit "$fail"
