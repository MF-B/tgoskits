#!/bin/sh
# Run from the board program directory. Start no other UVC/CDC clients.
set -eu
name=${1:-}
fps=${2:-30}
case "$name" in ''|*[!a-zA-Z0-9_-]*) echo 'bad name' >&2; exit 2;; esac
case "$fps" in 30|15|10) ;; *) echo 'expected fps 30 15 or 10' >&2; exit 2;; esac
case "$name" in [a-zA-Z0-9]*) ;; *) echo 'name must start with a letter or digit' >&2; exit 2;; esac
[ ! -e "$name.tgz" ] || exit 2
mkdir "$name"
chmod +x strict-cam esp_status probe
sha256sum strict-cam esp_status probe >"$name/tools.sha256"
if ! sha256sum -c manifest.sha256 >"$name/integrity.txt" 2>&1; then echo 'tool digest mismatch' >&2; exit 2; fi
result=0
for mode in solo cdc; do
    mkdir "$name/$mode"
    cd "$name/$mode"
    if ! ../../probe dual >before.txt 2>&1; then
        cat before.txt
        printf '2\n' >exit.code
        result=2
        cd ../..
        break
    fi
    echo "TEST_BEGIN $name $mode $fps"
    code=0
    ../../strict-cam "$mode" "$fps" >events.txt 2>errors.txt || code=$?
    printf '%s\n' "$code" >exit.code
    echo "TEST_END $name $mode $code"
    tail -n 3 events.txt
    if ! ../../probe dual >after.txt 2>&1; then
        cat after.txt
        result=2
        cd ../..
        break
    fi
    cd ../..
    if [ "$code" != 0 ]; then result="$code"; fi
    # A malformed frame invalidates solo but the independent CDC trial must
    # still run. Only skip the second trial when no mode or topology exists.
    if [ "$code" = 77 ]; then break; fi
    if [ "$mode" = solo ]; then sleep 2; fi
done
echo "$result" >"$name/result.code"
tar -czf "$name.tgz" "$name"
sha256sum "$name.tgz"
echo "STRICT_DONE $name $result"
exit "$result"
