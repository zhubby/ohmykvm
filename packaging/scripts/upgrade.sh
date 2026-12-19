#!/bin/sh
set -eu
ROOT=${ROOT:-}
DRY_RUN=${DRY_RUN:-0}
BACKUP=${BACKUP:-/var/lib/ohmykvm/upgrade-backup}
RELEASE=${RELEASE:-.}
VERSION=${VERSION:-$(date -u +%Y%m%d%H%M%S)}
WEB_DIST=${WEB_DIST:-web/dist}
run() { if [ "$DRY_RUN" = 1 ]; then printf '+ '; printf '%s ' "$@"; printf '\n'; else "$@"; fi; }
run install -d -m 0750 "$ROOT$BACKUP"
run cp -a "$ROOT/etc/ohmykvm" "$ROOT$BACKUP/config-previous"
run env ROOT="$ROOT" PREFIX="${PREFIX:-/usr}" RELEASE="$RELEASE" VERSION="$VERSION" WEB_DIST="$WEB_DIST" DRY_RUN="$DRY_RUN" sh packaging/scripts/install.sh
printf '%s\n' 'Upgrade staged. Restart only after healthz and configuration checks pass.'
