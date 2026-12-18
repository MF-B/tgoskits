#!/usr/bin/env bash
# Usage: JPEG_DIR=... bash board-q/build.sh "$D" after sections 2.1 and 2.2.
set -euo pipefail
: "${JPEG_DIR:?set JPEG_DIR as in the parent README}"
root=$(realpath "$1")
src=$(cd "$(dirname "$0")" && pwd)
out="$root/q"
mkdir "$out"
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
uv=${UV:-$(echo "$HOME"/.cargo/registry/src/*/norm-uvc-src-0.3.0-nc)}
us=${US:-$(echo "$HOME"/.cargo/registry/src/*/libusb1-sys-0.7.0)}
cp -r "$uv/source" "$work/"
cp "$root/task6/frame.h" "$src"/{strict.c,transport.h,order.h} "$work/"
us=$(realpath "$us")
python3 -B "$src/configure.py" "$us" "$work" "$root/task6"
OUT="$out/strict-cam" UV="$work" US="$us" bash "$work/build-local.sh"
aarch64-linux-gnu-gcc -Os -static -s -Wall -Wextra -Werror "$src/probe.c" -o "$out/probe"
cp "$root/esp_status" "$src/run.sh" "$src/wrap.sh" "$out/"
cd "$out"
sha256sum strict-cam esp_status probe >manifest.sha256
cat manifest.sha256
