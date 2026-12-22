#!/usr/bin/env bash
# Configure the versioned keyboard and relative mouse HID functions.
set -euo pipefail

GADGET_NAME=${OHMYKVM_HID_GADGET-ohmykvm}
CONFIGFS_ROOT=${OHMYKVM_CONFIGFS_ROOT:-/sys/kernel/config/usb_gadget}
GADGET_DIR="$CONFIGFS_ROOT/$GADGET_NAME"
HID_VID=${OHMYKVM_HID_VID:-0x1d6b}
HID_PID=${OHMYKVM_HID_PID:-0x0104}
SERIAL=${OHMYKVM_HID_SERIAL:-ohmykvm-sim}
MANUFACTURER=${OHMYKVM_HID_MANUFACTURER:-ohmykvm (development)}
PRODUCT=${OHMYKVM_HID_PRODUCT:-ohmykvm keyboard and mouse}
DRY_RUN=0

usage() {
    printf 'usage: %s [--dry-run] setup|teardown\n' "$0"
}

run() {
    if ((DRY_RUN)); then
        printf '+ '
        printf '%q ' "$@"
        printf '\n'
    else
        "$@"
    fi
}

write_value() {
    local value=$1 path=$2
    if ((DRY_RUN)); then
        printf '+ printf %q ' "$value"
        printf '> %q\n' "$path"
    else
        printf '%s' "$value" >"$path"
    fi
}

write_descriptor() {
    local path=$1
    shift
    if ((DRY_RUN)); then
        printf '+ write HID descriptor to %q (%s bytes)\n' "$path" "$#"
    else
        # Arguments are hexadecimal bytes such as 05 or 0x05.
        local byte encoded=''
        for byte in "$@"; do
            encoded+=\\x${byte#0x}
        done
        printf '%b' "$encoded" >"$path"
    fi
}

verify_node() {
    local function_dir=$1 node=$2 expected
    expected=$(<"$function_dir/dev")
    if [[ ! -c $node || -L $node || ! $expected =~ ^[0-9]+:[0-9]+$ ||
          $(stat -c '%Hr:%Lr' "$node") != "$expected" ]]; then
        printf 'HID device mismatch: %s does not belong to %s\n' "$node" "$function_dir" >&2
        return 1
    fi
}

setup() {
    if [[ $EUID -ne 0 && $DRY_RUN -eq 0 ]]; then
        printf '%s\n' 'setup requires root (use --dry-run to inspect operations)' >&2
        exit 1
    fi
    # Only clean up a gadget created by this invocation.
    run mkdir "$GADGET_DIR"
    if ((!DRY_RUN)); then
        trap teardown EXIT
    fi
    run mkdir -p "$GADGET_DIR/strings/0x409" "$GADGET_DIR/configs/c.1/strings/0x409"
    write_value "$HID_VID" "$GADGET_DIR/idVendor"
    write_value "$HID_PID" "$GADGET_DIR/idProduct"
    write_value "$SERIAL" "$GADGET_DIR/strings/0x409/serialnumber"
    write_value "$MANUFACTURER" "$GADGET_DIR/strings/0x409/manufacturer"
    write_value "$PRODUCT" "$GADGET_DIR/strings/0x409/product"
    write_value 'ohmykvm' "$GADGET_DIR/configs/c.1/strings/0x409/configuration"
    write_value '250' "$GADGET_DIR/configs/c.1/MaxPower"

    run mkdir -p "$GADGET_DIR/functions/hid.keyboard" "$GADGET_DIR/functions/hid.mouse"
    write_value '1' "$GADGET_DIR/functions/hid.keyboard/protocol"
    write_value '1' "$GADGET_DIR/functions/hid.keyboard/subclass"
    write_value '8' "$GADGET_DIR/functions/hid.keyboard/report_length"
    write_descriptor "$GADGET_DIR/functions/hid.keyboard/report_desc" \
        05 01 09 06 a1 01 05 07 19 e0 29 e7 15 00 25 01 \
        75 01 95 08 81 02 95 01 75 08 81 03 95 05 75 01 \
        05 08 19 01 29 05 91 02 95 01 75 03 91 03 95 06 \
        75 08 15 00 26 dd 00 05 07 19 00 29 dd 81 00 c0

    write_value '2' "$GADGET_DIR/functions/hid.mouse/protocol"
    write_value '1' "$GADGET_DIR/functions/hid.mouse/subclass"
    write_value '4' "$GADGET_DIR/functions/hid.mouse/report_length"
    write_descriptor "$GADGET_DIR/functions/hid.mouse/report_desc" \
        05 01 09 02 a1 01 09 01 a1 00 05 09 19 01 29 03 \
        15 00 25 01 95 03 75 01 81 02 95 01 75 05 81 03 \
        05 01 09 30 09 31 09 38 15 81 25 7f 75 08 95 03 \
        81 06 c0 c0

    run ln -sfn "$GADGET_DIR/functions/hid.keyboard" "$GADGET_DIR/configs/c.1/hid.keyboard"
    run ln -sfn "$GADGET_DIR/functions/hid.mouse" "$GADGET_DIR/configs/c.1/hid.mouse"
    if ((DRY_RUN)); then
        printf '+ echo <first UDC> > %q/UDC\n' "$GADGET_DIR"
    else
        local udc
        udc=$(find /sys/class/udc -mindepth 1 -maxdepth 1 -printf '%f\n' | sort | head -n 1)
        if [[ -z $udc ]]; then
            printf '%s\n' 'no USB device controller found under /sys/class/udc' >&2
            exit 1
        fi
        write_value "$udc" "$GADGET_DIR/UDC"
        # Let udev finish its own permissions before granting the service access.
        udevadm settle --timeout=5
        verify_node "$GADGET_DIR/functions/hid.keyboard" /dev/hidg0
        verify_node "$GADGET_DIR/functions/hid.mouse" /dev/hidg1
    fi
    run chgrp ohmykvm /dev/hidg0 /dev/hidg1
    run chmod 0660 /dev/hidg0 /dev/hidg1
    trap - EXIT
}

unbind_udc() {
    # ConfigFS ignores a zero-byte write. An empty line unbinds an active UDC.
    if ((DRY_RUN)) || [[ -e $GADGET_DIR/UDC && -n $(<"$GADGET_DIR/UDC") ]]; then
        write_value $'\n' "$GADGET_DIR/UDC"
    fi
}

teardown() {
    if [[ $EUID -ne 0 && $DRY_RUN -eq 0 ]]; then
        printf '%s\n' 'teardown requires root (use --dry-run to inspect operations)' >&2
        exit 1
    fi
    if ((!DRY_RUN)) && [[ ! -d $GADGET_DIR ]]; then
        return
    fi
    unbind_udc
    run rm -f "$GADGET_DIR/configs/c.1/hid.keyboard" "$GADGET_DIR/configs/c.1/hid.mouse"
    local directory
    # ConfigFS owns attribute files and the default groups. Removing each
    # user-created directory lets the kernel remove its virtual attributes.
    for directory in \
        "$GADGET_DIR/functions/hid.keyboard" "$GADGET_DIR/functions/hid.mouse" \
        "$GADGET_DIR/configs/c.1/strings/0x409" "$GADGET_DIR/configs/c.1" \
        "$GADGET_DIR/strings/0x409" "$GADGET_DIR"; do
        if ((DRY_RUN)) || [[ -d $directory ]]; then
            run rmdir "$directory"
        fi
    done
}

while (($#)); do
    case $1 in
        --dry-run) DRY_RUN=1; shift ;;
        setup|teardown) ACTION=$1; shift; (($# == 0)) || { usage >&2; exit 2; }; break ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
: "${ACTION:?missing setup or teardown action}"
if [[ ! $GADGET_NAME =~ ^[a-zA-Z0-9][a-zA-Z0-9_.-]*$ ]]; then
    printf '%s\n' 'invalid gadget name (use letters, digits, dots, underscores or hyphens, starting with a letter or digit)' >&2
    exit 2
fi
case $ACTION in
    setup) setup ;;
    teardown) teardown ;;
esac
