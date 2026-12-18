"""Configure a private diagnostic build without changing either source cache."""
from pathlib import Path
import sys

here = Path(sys.argv[2])
inputs = Path(sys.argv[3])

def edit(text, old, new):
    if text.count(old) != 1:
        raise ValueError('unexpected dependency source: ' + old)
    return text.replace(old, new)


# Only the temporary copy prepared by build.sh is modified.
stream = here / 'source/src/stream.c'
code = edit(stream.read_text(), 'packets_per_transfer > 32', 'packets_per_transfer > 128')
stream.write_text(edit(code, 'packets_per_transfer = 32;', 'packets_per_transfer = 128;'))

src = (Path(sys.argv[1]) / "libusb/libusb/os/linux_usbfs.c").read_text()
marker = 'struct usbfs_iso_packet_desc *urb_desc = &urb->iso_frame_desc[i];'
src = edit(src, marker, marker + """
        extern void raw_iso_observer(int, int, int, unsigned, unsigned, int);
        if (!i || urb_desc->status)
            raw_iso_observer(i, urb->number_of_packets, (int)urb_desc->status,
                             urb_desc->actual_length, urb_desc->length, urb->status);""")
(here / 'linux_usbfs_observed.c').write_text(src)
build = (inputs / 'build.sh').read_text()
build = edit(build, 'flags=(-static',
             'flags=(-DLIBUVC_NUM_TRANSFER_BUFS=8 -static "-fmacro-prefix-map=$srcdir=board-q"')
build = edit(build, 'linux_netlink,linux_usbfs,events_posix,threads_posix}.c',
             'linux_netlink,events_posix,threads_posix}.c -I"$usb/os" "$srcdir/linux_usbfs_observed.c"')
build = edit(build, '"$srcdir/reopen.c"', '"$srcdir/strict.c"')
build = edit(build, '-Wl,--gc-sections',
             '-Wshadow -Wl,--gc-sections,--wrap=libusb_control_transfer,'
             '--wrap=libusb_set_interface_alt_setting,--wrap=libusb_submit_transfer')
(here / 'build-local.sh').write_text(build)
