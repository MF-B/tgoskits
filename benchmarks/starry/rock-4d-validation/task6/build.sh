#!/usr/bin/env bash
set -eu
srcdir=$(cd "$(dirname "$0")" && pwd)
out=$(realpath -m "${OUT:-"$srcdir/reopen-arm64"}")
UV=${UV:-$(echo "$HOME"/.cargo/registry/src/*/norm-uvc-src-0.3.0-nc)}
US=${US:-$(echo "$HOME"/.cargo/registry/src/*/libusb1-sys-0.7.0)}
jpeg=${JPEG_DIR:-"$srcdir/../../orangepi-5-plus-uvc-rknn/rknn-yolov8-image/3rdparty/jpeg_turbo"}
cc=${AARCH64_CC:-aarch64-linux-gnu-gcc}
flags=(-static -I"$jpeg/include")
lib=("$jpeg/Linux/aarch64/libturbojpeg.a")
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd "$work"
mkdir -p libuvc
usb="$US/libusb/libusb"
uvc="$UV/source"
cp "$uvc/include/utlist.h" libuvc/
sed -e 's/@libuvc_VERSION_MAJOR@/0/g' -e 's/@libuvc_VERSION_MINOR@/0/g' -e 's/@libuvc_VERSION_PATCH@/6/g' -e 's/@libuvc_VERSION@/0.0.6/g' -e '/^#cmakedefine/d' "$uvc/include/libuvc/libuvc_config.h.in" > libuvc/libuvc_config.h
cat >config.h <<'EOF'
#define PRINTF_FORMAT(a,b) __attribute__((format(printf,a,b)))
#define ENABLE_LOGGING 1
#define OS_LINUX 1
#define HAVE_ASM_TYPES_H 1
#define HAVE_TIMERFD 1
#define HAVE_EVENTFD 1
#define HAVE_SYS_TIME_H 1
#define HAVE_NFDS_T 1
#define PLATFORM_POSIX 1
#define HAVE_CLOCK_GETTIME 1
#define DEFAULT_VISIBILITY __attribute__((visibility("default")))
EOF
common=("${flags[@]}" -std=gnu11 -Os -D_GNU_SOURCE -I. -I"$usb" -I"$uvc/include" -I"$uvc/include/libuvc" -pthread -ffunction-sections -fdata-sections)
"$cc" "${common[@]}" -c "$usb"/{core,descriptor,hotplug,io,strerror,sync}.c "$usb"/os/{linux_netlink,linux_usbfs,events_posix,threads_posix}.c "$uvc"/src/{ctrl,ctrl-gen,device,diag,frame,init,stream,misc}.c
"$cc" "${common[@]}" -Wall -Wextra -Werror -Wl,--gc-sections -o "$out" -s "$srcdir/reopen.c" ./*.o "${lib[@]}" -lm
readelf -h "$out" | grep Machine
sha256sum "$out"
