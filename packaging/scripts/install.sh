#!/bin/sh
set -eu
PREFIX=${PREFIX:-/usr}
ROOT=${ROOT:-}
DRY_RUN=${DRY_RUN:-0}
RELEASE=${RELEASE:-.}
VERSION=${VERSION:-development}
APP_DIR="$ROOT$PREFIX/lib/ohmykvm"
RELEASE_DIR="$APP_DIR/releases/$VERSION"
run() { if [ "$DRY_RUN" = 1 ]; then printf '+ '; printf '%s ' "$@"; printf '\n'; else "$@"; fi; }
run install -d -m 0750 "$ROOT/etc/ohmykvm" "$ROOT/var/lib/ohmykvm" "$ROOT/var/log/ohmykvm" \
  "$RELEASE_DIR" "$APP_DIR"
run install -m 0755 "$RELEASE/kvm-server" "$RELEASE_DIR/kvm-server"
run ln -sfn "$RELEASE_DIR" "$APP_DIR/current"
run install -m 0755 packaging/hidg/configfs-hidg.sh "$APP_DIR/configfs-hidg"
run install -m 0644 packaging/systemd/ohmykvm.service "$ROOT/etc/systemd/system/ohmykvm.service"
run install -m 0644 packaging/systemd/ohmykvm-hid.service "$ROOT/etc/systemd/system/ohmykvm-hid.service"
run install -m 0644 packaging/systemd/ohmykvm.tmpfiles "$ROOT/usr/lib/tmpfiles.d/ohmykvm.conf"
run install -m 0644 packaging/systemd/ohmykvm.sysusers "$ROOT/usr/lib/sysusers.d/ohmykvm.conf"
run install -m 0644 packaging/configfs/hid.conf.example "$ROOT/etc/ohmykvm/hid.conf.example"
printf '%s\n' 'Install staged. The service is not enabled automatically.'
