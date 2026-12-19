#!/usr/bin/env bash
# Exercise package lifecycle in a private root without invoking real systemd.
set -euo pipefail

REPO_ROOT=$(cd "$(dirname "$0")/../.." && pwd)
RELEASE=${RELEASE:-target/release}
WEB_DIST=${WEB_DIST:-web/dist}
NOTICES_DIR=${NOTICES_DIR:-target/third-party-notices}
stage=$(mktemp -d "${TMPDIR:-/tmp}/ohmykvm-deployment.XXXXXX")
trap 'rm -rf "$stage"' EXIT
cd "$REPO_ROOT"

[[ -x "$RELEASE/kvm-server" && -x "$RELEASE/hid-agent" && -f "$WEB_DIST/index.html" && -f "$NOTICES_DIR/inventory.json" ]] || {
    printf '%s\n' 'build kvm-server in release mode and the web console before running this test' >&2
    exit 1
}

mkdir -p "$stage/bin"
export SYSTEMCTL_LOG="$stage/systemctl.log"
cat >"$stage/bin/systemctl" <<'SH'
#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = restart ] && [ "$2" = ohmykvm.service ]
printf '%s\n' "$*" >>"$SYSTEMCTL_LOG"
SH
chmod 0755 "$stage/bin/systemctl"
export PATH="$stage/bin:$PATH"

root="$stage/root"
app="$root/usr/lib/ohmykvm"
env ROOT="$root" PREFIX=/usr RELEASE="$RELEASE" WEB_DIST="$WEB_DIST" VERSION=test-first DRY_RUN=0 \
    packaging/scripts/install.sh
[[ $(readlink "$app/current") == "$app/releases/test-first" ]]
cmp "$RELEASE/kvm-server" "$app/current/kvm-server"
cmp "$WEB_DIST/index.html" "$app/current/web/index.html"
[[ -x "$app/configfs-hidg" ]]
python3 - "$app" "$app/releases" "$app/current" <<'PYTHON'
import os, stat, sys
for path in sys.argv[1:]:
    assert stat.S_IMODE(os.stat(path).st_mode) == 0o755, path
PYTHON
[[ -f "$root/etc/ohmykvm/ohmykvm.env.example" ]]
cmp LICENSE "$app/current/LICENSE"
cmp NOTICE "$app/current/NOTICE"
cmp "$NOTICES_DIR/inventory.json" "$app/current/third-party-notices/inventory.json"
cmp "$RELEASE/hid-agent" "$app/current/hid-agent"
for file in ohmykvm.service ohmykvm-hid.service ohmykvm-hid-agent.service; do
    [[ -f "$root/etc/systemd/system/$file" ]]
done
[[ -f "$root/usr/lib/sysusers.d/ohmykvm.conf" && -f "$root/usr/lib/tmpfiles.d/ohmykvm.conf" ]]
printf '%s\n' 'deployment test configuration' >"$root/etc/ohmykvm/retained.conf"
printf '%s\n' 'deployment test state' >"$root/var/lib/ohmykvm/retained.state"
printf '%s\n' 'deployment test log' >"$root/var/log/ohmykvm/retained.log"
[[ ! -e "$SYSTEMCTL_LOG" ]]

env ROOT="$root" PREFIX=/usr RELEASE="$RELEASE" WEB_DIST="$WEB_DIST" VERSION=test-second DRY_RUN=0 \
    BACKUP=/var/lib/ohmykvm/upgrade-backup packaging/scripts/upgrade.sh
[[ $(readlink "$app/current") == "$app/releases/test-second" ]]
[[ -x "$app/releases/test-first/kvm-server" && -x "$app/releases/test-second/kvm-server" ]]
cmp "$root/etc/ohmykvm/retained.conf" "$root/var/lib/ohmykvm/upgrade-backup/config-previous/retained.conf"
cmp "$WEB_DIST/index.html" "$app/current/web/index.html"
[[ ! -e "$SYSTEMCTL_LOG" ]]

env ROOT="$root" PREFIX=/usr packaging/scripts/rollback.sh
[[ $(readlink "$app/current") == "$app/releases/test-first" ]]
[[ $(cat "$SYSTEMCTL_LOG") == 'restart ohmykvm.service' ]]
[[ ! -e "$app/rollback-next" ]]
cmp "$RELEASE/kvm-server" "$app/current/kvm-server"

env ROOT="$root" PREFIX=/usr DRY_RUN=0 packaging/scripts/uninstall.sh
[[ ! -e "$app" ]]
[[ ! -e "$root/etc/systemd/system/ohmykvm-hid-agent.service" ]]
[[ ! -e "$root/etc/systemd/system/ohmykvm.service" && ! -e "$root/etc/systemd/system/ohmykvm-hid.service" ]]
[[ ! -e "$root/usr/lib/sysusers.d/ohmykvm.conf" && ! -e "$root/usr/lib/tmpfiles.d/ohmykvm.conf" ]]
[[ -f "$root/etc/ohmykvm/retained.conf" && -f "$root/var/lib/ohmykvm/retained.state" && -f "$root/var/log/ohmykvm/retained.log" ]]
[[ $(cat "$SYSTEMCTL_LOG") == 'restart ohmykvm.service' ]]
printf '%s\n' 'staged deployment test passed'
