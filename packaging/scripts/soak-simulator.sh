#!/usr/bin/env bash
# Run a bounded simulator soak without requiring hardware.
set -euo pipefail
export LC_ALL=C

ROOT=$(cd "$(dirname "$0")/../.." && pwd)
SECONDS_TO_RUN=${SOAK_SECONDS:-30}
ADDRESS=${OHMYKVM_SOAK_LISTEN:-127.0.0.1:18878}
KEY=${OHMYKVM_SESSION_KEY:-soak-test-session-key-0123456789}
ROTATE_SECONDS=${OHMYKVM_SOAK_ROTATE_SECONDS:-3600}
SAMPLE_SECONDS=${OHMYKVM_SOAK_SAMPLE_SECONDS:-60}
EXTERNAL_BINARY=''

usage() { printf 'usage: %s [--seconds N] [--binary /absolute/path/to/kvm-server]\n' "$0"; }
while (($#)); do
    case $1 in
        --seconds) (($# >= 2)) || { usage >&2; exit 2; }; SECONDS_TO_RUN=$2; shift 2 ;;
        --binary) (($# >= 2)) || { usage >&2; exit 2; }; EXTERNAL_BINARY=$2; shift 2 ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done
[[ $SECONDS_TO_RUN =~ ^[1-9][0-9]*$ ]] || { printf 'seconds must be a positive integer\n' >&2; exit 2; }
[[ $ROTATE_SECONDS =~ ^[1-9][0-9]*$ ]] && ((ROTATE_SECONDS < 28800)) || {
    printf 'OHMYKVM_SOAK_ROTATE_SECONDS must be a positive integer below the 8-hour session lifetime\n' >&2
    exit 2
}
[[ $SAMPLE_SECONDS =~ ^[1-9][0-9]*$ ]] || { printf 'OHMYKVM_SOAK_SAMPLE_SECONDS must be a positive integer\n' >&2; exit 2; }

stage=$(mktemp -d "${TMPDIR:-/tmp}/ohmykvm-soak.XXXXXX")
log="$stage/server.log"
stream_log="$stage/stream.log"
cookies="$stage/cookies"
server_pid=''
stream_pid=''
control_pid=''
stop_soak_stream() {
    if [[ -n $stream_pid ]]; then
        kill "$stream_pid" 2>/dev/null || true
        wait "$stream_pid" 2>/dev/null || true
        stream_pid=''
    fi
}
cleanup() {
    result=$?
    # Stop the long-lived stream before the server so curl does not report a
    # transfer error when the listener is torn down.
    stop_soak_stream
    if [[ -n $control_pid ]]; then kill "$control_pid" 2>/dev/null || true; wait "$control_pid" 2>/dev/null || true; fi
    if [[ -n $server_pid ]]; then kill "$server_pid" 2>/dev/null || true; wait "$server_pid" 2>/dev/null || true; fi
    if ((result != 0)); then
        [[ ! -f $log ]] || cat "$log" >&2
        [[ ! -f $stream_log ]] || cat "$stream_log" >&2
    fi
    rm -rf "$stage"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

open_soak_session() {
    curl --silent --show-error --fail --connect-timeout 2 --max-time 5 --cookie-jar "$cookies" \
        -H "Host: $ADDRESS" -H "Origin: http://$ADDRESS" \
        -X POST "http://$ADDRESS/api/v1/auth/login" >/dev/null
    # Keep bytes off disk during long runs. Stream failures are checked below.
    curl --silent --show-error --fail --connect-timeout 2 --no-buffer --cookie "$cookies" \
        -H "Host: $ADDRESS" "http://$ADDRESS/video/stream.mjpeg" >/dev/null 2>"$stream_log" &
    stream_pid=$!
}

close_soak_session() {
    stop_soak_stream
    csrf=$(awk 'NF >= 7 && $6 == "ohmykvm_csrf" { print $7 }' "$cookies")
    [[ -n $csrf ]] || { printf 'session has no CSRF cookie\n' >&2; exit 1; }
    curl --silent --show-error --fail --connect-timeout 2 --max-time 5 \
        --cookie "$cookies" --cookie-jar "$cookies" \
        -H "Host: $ADDRESS" -H "Origin: http://$ADDRESS" -H "X-CSRF-Token: $csrf" \
        -X POST "http://$ADDRESS/api/v1/auth/logout" >/dev/null
}

check_soak_processes() {
    kill -0 "$server_pid" 2>/dev/null || { printf 'simulator server ended unexpectedly\n' >&2; exit 1; }
    kill -0 "$stream_pid" 2>/dev/null || { printf 'MJPEG stream ended unexpectedly\n' >&2; exit 1; }
}

sample_soak_metrics() {
    # Both macOS and Linux report pcpu as a percentage and rss in KiB.
    metrics=$(ps -p "$server_pid" -o pcpu= -o rss=)
    read -r cpu rss <<<"$metrics"
    [[ -n $cpu && $rss =~ ^[0-9]+$ ]] || { printf 'cannot read simulator process metrics\n' >&2; exit 1; }
    printf 'soak sample utc=%s elapsed_seconds=%s cpu_percent=%s rss_kib=%s frame=%s viewers=%s rotations=%s\n' \
        "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$((SECONDS - started))" "$cpu" "$rss" "$last_seq" "$viewers" "$rotations"
}

cd "$ROOT"
# Launch the actual binary so CPU/RSS refer to the server rather than Cargo.
if [[ -n $EXTERNAL_BINARY ]]; then
    [[ $EXTERNAL_BINARY == /* && -f $EXTERNAL_BINARY && ! -L $EXTERNAL_BINARY && -x $EXTERNAL_BINARY ]] || {
        printf 'external binary must be an absolute executable regular file without a symlink\n' >&2
        exit 2
    }
    server_binary=$EXTERNAL_BINARY
    binary_source=external
else
cargo build --quiet --locked -p kvm-server --message-format=json >"$stage/build.jsonl"
server_binary=$(python3 - "$stage/build.jsonl" <<'PY'
import json
import sys
executable = None
with open(sys.argv[1], encoding="utf-8") as records:
    for line in records:
        artifact = json.loads(line)
        if artifact.get("reason") == "compiler-artifact" and artifact.get("target", {}).get("name") == "kvm-server":
            executable = artifact.get("executable") or executable
if not executable:
    raise SystemExit("cannot locate the built kvm-server executable")
print(executable)
PY
)
    binary_source=cargo-dev
fi
cp "$server_binary" "$stage/kvm-server"
server_binary="$stage/kvm-server"
printf 'soak binary sha256=%s git_head=%s\n' "$(shasum -a 256 "$server_binary" | cut -d ' ' -f1)" "$(git rev-parse HEAD)"
printf 'soak source_dirty=%s device_mode=simulator platform=%s\n' "$(test -z "$(git status --porcelain)" && printf false || printf true)" "$(uname -sm)"
printf 'soak binary_source=%s\n' "$binary_source"
OHMYKVM_DEVICE_MODE=simulator OHMYKVM_LISTEN="$ADDRESS" OHMYKVM_DEV_MODE=1 OHMYKVM_SESSION_KEY="$KEY" \
    "$server_binary" >"$log" 2>&1 &
server_pid=$!
ready=0
for _ in {1..100}; do
    kill -0 "$server_pid" 2>/dev/null || { printf 'simulator server failed to start\n' >&2; exit 1; }
    # The startup line is emitted only after this process binds its listener.
    # An unrelated server already using this port must not satisfy readiness.
    if grep -Fq "ohmykvm listening on http://$ADDRESS" "$log" &&
        curl --silent --show-error --fail --connect-timeout 1 --max-time 2 "http://$ADDRESS/healthz" >/dev/null 2>&1; then
        ready=1
        break
    fi
    sleep 0.1
done
((ready)) || { printf 'simulator server did not become ready\n' >&2; exit 1; }
open_soak_session
control_seconds=$((SECONDS_TO_RUN < ROTATE_SECONDS ? SECONDS_TO_RUN : ROTATE_SECONDS - 5))
((control_seconds > 0)) || control_seconds=1
node packaging/scripts/soak-control.mjs "$ADDRESS" "$cookies" "$control_seconds" &
control_pid=$!

started=$SECONDS
end=$((started + SECONDS_TO_RUN))
next_rotation=$((started + ROTATE_SECONDS))
next_sample=$started
last_seq=-1
viewers=0
samples=0
rotations=0
while ((SECONDS < end)); do
    check_soak_processes
    if ((SECONDS >= next_rotation)); then
        # Revoke old sessions before replacing them, well before cookie expiry.
        # Coordinate rotation with a completed control probe so cookies cannot
        # change between its WebSocket handshake and lease request.
        wait "$control_pid"
        control_pid=''
        close_soak_session
        open_soak_session
        remaining=$((end - SECONDS))
        control_seconds=$((remaining < ROTATE_SECONDS ? remaining : ROTATE_SECONDS - 5))
        ((control_seconds > 0)) || control_seconds=1
        node packaging/scripts/soak-control.mjs "$ADDRESS" "$cookies" "$control_seconds" &
        control_pid=$!
        rotations=$((rotations + 1))
        next_rotation=$((SECONDS + ROTATE_SECONDS))
        # Encoding may pause briefly between viewers. Resume progress checks
        # after the first frame from the replacement connection.
        last_seq=-1
        sleep 0.2
    fi
    status=$(curl --silent --show-error --fail --connect-timeout 2 --max-time 5 --cookie "$cookies" -H "Host: $ADDRESS" "http://$ADDRESS/api/v1/status")
    capabilities=$(curl --silent --show-error --fail --connect-timeout 2 --max-time 5 --cookie "$cookies" -H "Host: $ADDRESS" "http://$ADDRESS/api/v1/capabilities")
    read -r seq viewers < <(printf '%s' "$status" | python3 -c 'import json,sys; s=json.load(sys.stdin); assert s["protocol_version"] == 1; print(s["video"]["seq"], s["video"]["viewers"])')
    printf '%s' "$capabilities" | python3 -c 'import json,sys; assert json.load(sys.stdin)["protocol_version"] == 1'
    if ((last_seq >= 0 && seq <= last_seq)); then printf 'video sequence did not advance %s -> %s\n' "$last_seq" "$seq" >&2; exit 1; fi
    last_seq=$seq
    samples=$((samples + 1))
    if ((SECONDS >= next_sample)); then
        sample_soak_metrics
        next_sample=$((SECONDS + SAMPLE_SECONDS))
    fi
    sleep 1
done
((samples > 0))
check_soak_processes
sample_soak_metrics
wait "$control_pid"
control_pid=''
close_soak_session
printf 'simulator soak passed seconds=%s samples=%s last_frame=%s rotations=%s\n' "$SECONDS_TO_RUN" "$samples" "$last_seq" "$rotations"
