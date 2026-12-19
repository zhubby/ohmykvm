#!/bin/sh
set -eu
ROOT=${ROOT:-}
PREFIX=${PREFIX:-/usr}
DRY_RUN=${DRY_RUN:-0}
run() { if [ "$DRY_RUN" = 1 ]; then printf '+ '; printf '%s ' "$@"; printf '\n'; else "$@"; fi; }
run rm -f "$ROOT/etc/systemd/system/ohmykvm-capture-agent.service" "$ROOT/etc/systemd/system/ohmykvm-hid-agent.service" "$ROOT/etc/systemd/system/ohmykvm.service" "$ROOT/etc/systemd/system/ohmykvm-hid.service" \
  "$ROOT/usr/lib/tmpfiles.d/ohmykvm.conf" "$ROOT/usr/lib/sysusers.d/ohmykvm.conf"
run rm -rf "$ROOT$PREFIX/lib/ohmykvm"
printf '%s\n' 'Package files removed. State and logs are retained for review.'
