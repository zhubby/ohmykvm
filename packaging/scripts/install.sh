#!/bin/sh
set -eu
PREFIX=${PREFIX:-/usr}
ROOT=${ROOT:-}
DRY_RUN=${DRY_RUN:-0}
RELEASE=${RELEASE:-.}
VERSION=${VERSION:-development}
WEB_DIST=${WEB_DIST:-web/dist}
NOTICES_DIR=${NOTICES_DIR:-target/third-party-notices}
APP_DIR="$ROOT$PREFIX/lib/ohmykvm"
RELEASE_DIR="$APP_DIR/releases/$VERSION"
run() { if [ "$DRY_RUN" = 1 ]; then printf '+ '; printf '%s ' "$@"; printf '\n'; else "$@"; fi; }
run install -d -m 0750 "$ROOT/etc/ohmykvm" "$ROOT/var/lib/ohmykvm" "$ROOT/var/log/ohmykvm"
run mkdir -p "$ROOT/etc/systemd/system" "$ROOT/usr/lib/tmpfiles.d" "$ROOT/usr/lib/sysusers.d"
run install -d -m 0755 "$APP_DIR" "$APP_DIR/releases" "$RELEASE_DIR"
run install -m 0755 "$RELEASE/kvm-server" "$RELEASE_DIR/kvm-server"
run install -m 0755 "$RELEASE/hid-agent" "$RELEASE_DIR/hid-agent"
run install -m 0755 "$RELEASE/capture-agent" "$RELEASE_DIR/capture-agent"
run install -m 0755 packaging/scripts/backup-state.py "$RELEASE_DIR/backup-state.py"
run install -m 0644 LICENSE "$RELEASE_DIR/LICENSE"
run install -m 0644 NOTICE "$RELEASE_DIR/NOTICE"
run install -d -m 0755 "$RELEASE_DIR/third-party-notices"
run cp -a "$NOTICES_DIR/." "$RELEASE_DIR/third-party-notices/"
run install -d -m 0755 "$RELEASE_DIR/web"
run cp -a "$WEB_DIST/." "$RELEASE_DIR/web/"
run ln -sfn "$RELEASE_DIR" "$APP_DIR/current"
run install -m 0755 packaging/hidg/configfs-hidg.sh "$APP_DIR/configfs-hidg"
run install -m 0644 packaging/systemd/ohmykvm.service "$ROOT/etc/systemd/system/ohmykvm.service"
run install -m 0644 packaging/systemd/ohmykvm-hid-agent.service "$ROOT/etc/systemd/system/ohmykvm-hid-agent.service"
run install -m 0644 packaging/systemd/ohmykvm-capture-agent.service "$ROOT/etc/systemd/system/ohmykvm-capture-agent.service"
run install -m 0644 packaging/systemd/ohmykvm-hid.service "$ROOT/etc/systemd/system/ohmykvm-hid.service"
run install -m 0644 packaging/systemd/ohmykvm.tmpfiles "$ROOT/usr/lib/tmpfiles.d/ohmykvm.conf"
run install -m 0644 packaging/systemd/ohmykvm.sysusers "$ROOT/usr/lib/sysusers.d/ohmykvm.conf"
run install -m 0644 packaging/ohmykvm.env.example "$ROOT/etc/ohmykvm/ohmykvm.env.example"
run install -m 0644 packaging/configfs/hid.conf.example "$ROOT/etc/ohmykvm/hid.conf.example"
printf '%s\n' 'Install staged. The service is not enabled automatically.'
