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

[[ -x "$RELEASE/kvm-server" && -x "$RELEASE/hid-agent" && -x "$RELEASE/capture-agent" && -f "$WEB_DIST/index.html" && -f "$NOTICES_DIR/inventory.json" ]] || {
    printf '%s\n' 'build all kvm-server/kvm-agent release binaries, the web console and third-party notices before running this test' >&2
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
shared=("$root/etc/systemd/system" "$root/usr/lib/tmpfiles.d" "$root/usr/lib/sysusers.d")
mkdir -p "${shared[@]}"
chmod 0755 "${shared[@]}"
env ROOT="$root" PREFIX=/usr RELEASE="$RELEASE" WEB_DIST="$WEB_DIST" NOTICES_DIR="$NOTICES_DIR" VERSION=test-first DRY_RUN=0 \
    packaging/scripts/install.sh
[[ $(readlink "$app/current") == "$app/releases/test-first" ]]
cmp "$RELEASE/kvm-server" "$app/current/kvm-server"
cmp "$WEB_DIST/index.html" "$app/current/web/index.html"
[[ -x "$app/configfs-hidg" ]]
python3 - "$app" "$app/releases" "$app/current" "${shared[@]}" <<'PYTHON'
import os, stat, sys
for path in sys.argv[1:]:
    assert stat.S_IMODE(os.stat(path).st_mode) == 0o755, path
PYTHON
[[ -f "$root/etc/ohmykvm/ohmykvm.env.example" ]]
cmp LICENSE "$app/current/LICENSE"
cmp NOTICE "$app/current/NOTICE"
cmp "$NOTICES_DIR/inventory.json" "$app/current/third-party-notices/inventory.json"
cmp "$RELEASE/hid-agent" "$app/current/hid-agent"
cmp "$RELEASE/capture-agent" "$app/current/capture-agent"
cmp packaging/scripts/backup-state.py "$app/current/backup-state.py"
[[ -x "$app/current/backup-state.py" ]]
"$app/current/backup-state.py" --help >/dev/null
for file in ohmykvm.service ohmykvm-hid.service ohmykvm-hid-agent.service ohmykvm-capture-agent.service; do
    [[ -f "$root/etc/systemd/system/$file" ]]
    cmp "packaging/systemd/$file" "$root/etc/systemd/system/$file"
done
python3 - "$root" <<'PYTHON'
from pathlib import Path
import sys
root = Path(sys.argv[1])
import shlex
account = (root / 'usr/lib/sysusers.d/ohmykvm.conf').read_text().splitlines()[0]
assert shlex.split(account)[4:] == ['/var/lib/ohmykvm', '/usr/sbin/nologin']
units = root / 'etc/systemd/system'
capture = (units / 'ohmykvm-capture-agent.service').read_text()
server = (units / 'ohmykvm.service').read_text()
required = {
    'User=ohmykvm', 'Group=ohmykvm', 'SupplementaryGroups=video',
    'RuntimeDirectory=ohmykvm-capture', 'RuntimeDirectoryMode=0700',
    'UMask=0077', 'DevicePolicy=closed', 'CapabilityBoundingSet=',
    'Environment=OHMYKVM_CAPTURE_SOCKET=/run/ohmykvm-capture/video.sock',
    'Environment=OHMYKVM_V4L2_CTL=/usr/bin/v4l2-ctl',
    'ExecStart=/usr/lib/ohmykvm/current/capture-agent',
}
assert required <= set(capture.splitlines())
assert not any(line.startswith('DeviceAllow=') for line in capture.splitlines())
assert not any(line.startswith('SupplementaryGroups=') for line in server.splitlines())
assert 'DevicePolicy=closed' in server.splitlines()
for unit in units.glob('*.service'):
    assert 'LogRateLimitIntervalSec=30s' in unit.read_text().splitlines(), unit
    assert 'LogRateLimitBurst=200' in unit.read_text().splitlines(), unit
environment = (root / 'etc/ohmykvm/ohmykvm.env.example').read_text().splitlines()
assert 'OHMYKVM_DEVICE_MODE=simulator' in environment
assert not any(line.startswith(('OHMYKVM_CAPTURE_', 'OHMYKVM_HID_')) for line in environment)
PYTHON
[[ -f "$root/usr/lib/sysusers.d/ohmykvm.conf" && -f "$root/usr/lib/tmpfiles.d/ohmykvm.conf" ]]
printf '%s\n' 'deployment test configuration' >"$root/etc/ohmykvm/retained.conf"
printf '%s\n' 'deployment test state' >"$root/var/lib/ohmykvm/retained.state"
printf '%s\n' 'deployment test log' >"$root/var/log/ohmykvm/retained.log"
[[ ! -e "$SYSTEMCTL_LOG" ]]

env ROOT="$root" PREFIX=/usr RELEASE="$RELEASE" WEB_DIST="$WEB_DIST" NOTICES_DIR="$NOTICES_DIR" VERSION=test-second DRY_RUN=0 \
    BACKUP=/var/lib/ohmykvm/upgrade-backup packaging/scripts/upgrade.sh
[[ $(readlink "$app/current") == "$app/releases/test-second" ]]
[[ -x "$app/releases/test-first/kvm-server" && -x "$app/releases/test-second/kvm-server" ]]
[[ -x "$app/releases/test-first/capture-agent" && -x "$app/releases/test-second/capture-agent" ]]
cmp "$RELEASE/capture-agent" "$app/current/capture-agent"
cmp packaging/scripts/backup-state.py "$app/current/backup-state.py"
cmp "$root/etc/ohmykvm/retained.conf" "$root/var/lib/ohmykvm/upgrade-backup/config-previous/retained.conf"
cmp "$WEB_DIST/index.html" "$app/current/web/index.html"
[[ ! -e "$SYSTEMCTL_LOG" ]]

env ROOT="$root" PREFIX=/usr packaging/scripts/rollback.sh
[[ $(readlink "$app/current") == "$app/releases/test-first" ]]
[[ $(cat "$SYSTEMCTL_LOG") == 'restart ohmykvm.service' ]]
[[ ! -e "$app/rollback-next" ]]
cmp "$RELEASE/kvm-server" "$app/current/kvm-server"
cmp "$RELEASE/capture-agent" "$app/current/capture-agent"

env ROOT="$root" PREFIX=/usr DRY_RUN=0 packaging/scripts/uninstall.sh
[[ ! -e "$app" ]]
[[ ! -e "$root/etc/systemd/system/ohmykvm-hid-agent.service" ]]
[[ ! -e "$root/etc/systemd/system/ohmykvm-capture-agent.service" ]]
[[ ! -e "$root/etc/systemd/system/ohmykvm.service" && ! -e "$root/etc/systemd/system/ohmykvm-hid.service" ]]
[[ ! -e "$root/usr/lib/sysusers.d/ohmykvm.conf" && ! -e "$root/usr/lib/tmpfiles.d/ohmykvm.conf" ]]
[[ -f "$root/etc/ohmykvm/retained.conf" && -f "$root/var/lib/ohmykvm/retained.state" && -f "$root/var/log/ohmykvm/retained.log" ]]
[[ $(cat "$SYSTEMCTL_LOG") == 'restart ohmykvm.service' ]]
printf '%s\n' 'staged deployment test passed'
