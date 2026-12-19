#!/usr/bin/env bash
# Point current at the immediately preceding release and restart the service.
set -euo pipefail
ROOT=${ROOT:-}
PREFIX=${PREFIX:-/usr}
APP_DIR="$ROOT$PREFIX/lib/ohmykvm"
DRY_RUN=0
run() { if ((DRY_RUN)); then printf '+ '; printf '%q ' "$@"; printf '\n'; else "$@"; fi; }
while (($#)); do case $1 in --dry-run) DRY_RUN=1; shift ;; -h|--help) printf 'usage: %s [--dry-run]\n' "$0"; exit 0 ;; *) printf 'unknown option: %s\n' "$1" >&2; exit 2 ;; esac; done
current=$(readlink -f "$APP_DIR/current" 2>/dev/null || true)
previous=''
if [[ -d "$APP_DIR/releases" ]]; then
    previous=$(ls -dt "$APP_DIR"/releases/* 2>/dev/null |
        while IFS= read -r path; do
            [[ -d "$path" ]] || continue
            [[ $(readlink -f "$path" 2>/dev/null || true) == "$current" ]] && continue
            printf '%s\n' "$path"
            break
        done)
fi
if [[ -z $previous ]]; then
    if ((DRY_RUN)); then
        previous="$APP_DIR/releases/<previous-release>"
    else
        printf '%s\n' 'no previous release found' >&2
        exit 1
    fi
fi
run ln -sfn "$previous" "$APP_DIR/rollback-next"
run rm -f "$APP_DIR/current"
run ln -s "$previous" "$APP_DIR/current"
run rm -f "$APP_DIR/rollback-next"
run systemctl restart ohmykvm.service
printf 'rolled back to %s\n' "$previous"
