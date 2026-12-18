#!/bin/sh
# One process per CDC open. Only run when the ESP32 reports a stopped chassis.
set -eu
test ! -e wrap.log
i=0
./probe dual
while [ "$i" -lt 260 ]; do
    i=$((i+1))
    echo "OPEN $i" >>wrap.log
    ./esp_status --get-status >>wrap.log
done
./probe dual
sha256sum wrap.log
echo "WRAP_DONE $i"
