#!/usr/bin/env bash
# Reproducible software gate for stages 0-7. Hardware is intentionally absent.
set -euo pipefail
export PYTHONDONTWRITEBYTECODE=1
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SOAK_SECONDS=${SOAK_SECONDS:-0}
RUN_E2E=${RUN_E2E:-1}
usage() { printf 'usage: %s [--soak-seconds N] [--skip-e2e]\n' "$0"; }
while (($#)); do
    case $1 in
        --soak-seconds) (($# >= 2)) || { usage >&2; exit 2; }; SOAK_SECONDS=$2; shift 2 ;;
        --skip-e2e) RUN_E2E=0; shift ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
[[ $SOAK_SECONDS =~ ^(0|[1-9][0-9]*)$ ]] || { printf 'soak seconds must be a nonnegative integer\n' >&2; exit 2; }
[[ $RUN_E2E == 0 || $RUN_E2E == 1 ]] || { printf 'RUN_E2E must be 0 or 1\n' >&2; exit 2; }
stage=$(mktemp -d "${TMPDIR:-/tmp}/ohmykvm-quality.XXXXXX")
trap 'rm -rf "$stage"' EXIT
cd "$ROOT"
printf '%s\n' '== Rust format =='; cargo fmt --all -- --check
printf '%s\n' '== Rust clippy =='; cargo clippy --workspace --all-targets --locked -- -D warnings
printf '%s\n' '== Rust tests =='; cargo test --workspace --locked
printf '%s\n' '== Web build and type check =='; npm --prefix web run build
if ((RUN_E2E)); then
    printf '%s\n' '== Playwright =='; PLAYWRIGHT_CHANNEL=${PLAYWRIGHT_CHANNEL:-chrome} npm --prefix web test
else
    printf '%s\n' '== Playwright skipped by explicit request =='
fi
printf '%s\n' '== TLS integration =='
packaging/scripts/test-tls.sh
printf '%s\n' '== Process crash and recovery =='
node packaging/scripts/test-runtime.mjs
printf '%s\n' '== TCP streaming backpressure =='
python3 packaging/scripts/test-streaming.py
printf '%s\n' '== Packaging shell syntax =='
for file in packaging/scripts/*.sh packaging/hidg/*.sh; do
    if head -n 1 "$file" | grep -q bash; then bash -n "$file"; else sh -n "$file"; fi
done
python3 packaging/scripts/test-hid-descriptors.py
python3 packaging/scripts/test-third-party-notices.py
python3 packaging/scripts/test-package-release.py
python3 packaging/scripts/test-package-deb.py
printf '%s\n' '== SQLite and configuration backup regression =='
python3 packaging/scripts/test-backup-state.py
python3 packaging/scripts/third-party-notices.py --output "$stage/notices"
export NOTICES_DIR="$stage/notices"
printf '%s\n' '== Packaging dry-run =='
DRY_RUN=1 RELEASE=target/release WEB_DIST=web/dist ROOT="$stage" VERSION=quality packaging/scripts/install.sh >/dev/null
DRY_RUN=1 RELEASE=target/release WEB_DIST=web/dist ROOT="$stage" VERSION=quality-next packaging/scripts/upgrade.sh >/dev/null
ROOT="$stage" packaging/scripts/rollback.sh --dry-run >/dev/null
DRY_RUN=1 ROOT="$stage" packaging/scripts/uninstall.sh >/dev/null
printf '%s\n' '== Release build and staged deployment test =='
cargo build --release --locked -p kvm-server -p kvm-agent --bins
RELEASE=target/release WEB_DIST=web/dist packaging/scripts/test-deployment.sh
printf '%s\n' '== Release archive =='
python3 packaging/scripts/package-release.py --release target/release --web-dist web/dist --notices-dir "$NOTICES_DIR" --version quality --output "$stage/release.tar.gz"
python3 packaging/scripts/package-release.py --release target/release --web-dist web/dist --notices-dir "$NOTICES_DIR" --version quality --output "$stage/release-again.tar.gz"
cmp "$stage/release.tar.gz" "$stage/release-again.tar.gz"
python3 packaging/scripts/verify-release.py "$stage/release.tar.gz"
printf '%s\n' '== Extracted archive deployment =='
mkdir "$stage/extracted"
tar -xzf "$stage/release.tar.gz" -C "$stage/extracted"
archive_root=$(find "$stage/extracted" -mindepth 1 -maxdepth 1 -type d)
(
    cd "$archive_root"
    RELEASE=bin WEB_DIST=web NOTICES_DIR=third-party-notices packaging/scripts/test-deployment.sh
)
if ((SOAK_SECONDS > 0)); then
    printf '== Simulator soak (%s seconds) ==\n' "$SOAK_SECONDS"
    SOAK_SECONDS="$SOAK_SECONDS" packaging/scripts/soak-simulator.sh --seconds "$SOAK_SECONDS"
else
    printf '%s\n' '== Simulator soak skipped. Pass --soak-seconds N to run it =='
fi
printf '%s\n' 'quality gate completed'
