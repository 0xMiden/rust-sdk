#!/usr/bin/env bash
#
# Starts a Guardian server against the testing node of start-test-node.sh, for the tests of
# `miden-guarded-client`. The script builds the server from the Guardian source pinned below.
#
# Modes:
#   (no args)        start Guardian and stream its logs; Ctrl+C stops it
#   --background     return once Guardian serves, leaving it running (used by CI)
#   --install-only   build the server binary and exit (used by CI to fill the cache)
#
# Guardian serves gRPC on 127.0.0.1:50061, because the remote prover of the testing node uses the
# default Guardian port. It keeps its state on the filesystem, and starts empty on each run.
#
# Building the server needs `protoc`.

set -euo pipefail

# The Guardian source. Guardian supports the protocol of `next` only in OpenZeppelin/guardian#625
# for now.
GUARDIAN_REPO="https://github.com/OpenZeppelin/guardian.git"
GUARDIAN_REV="4552c146f9142fbe949798bb62355a4b916809dc"

MODE="foreground"
case "${1:-}" in
    --background)   MODE="background" ;;
    --install-only) MODE="install-only" ;;
    "")             ;;
    *) echo "error: unknown argument '$1'" >&2; exit 2 ;;
esac

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
CACHE="$ROOT/target/guardian"
SERVER="$CACHE/install/bin/server"
DATA="$CACHE/data"
LOG="$DATA/server.log"
PID_FILE="$CACHE/pid"

GRPC_PORT=50061
HTTP_PORT=50062
NODE_RPC="http://127.0.0.1:57291"
PROVER="http://127.0.0.1:50051"

if [ -x "$SERVER" ]; then
    echo "==> using the cached Guardian server"
else
    echo "==> installing the Guardian server ($GUARDIAN_REPO @ $GUARDIAN_REV)"
    # A debug build is enough: the remote prover of the testing node proves the transactions.
    cargo install --locked --debug --root "$CACHE/install" --target-dir "$CACHE/build" \
        --git "$GUARDIAN_REPO" --rev "$GUARDIAN_REV" guardian-server --bin server
fi

if [ "$MODE" = "install-only" ]; then
    exit 0
fi

if [ -f "$PID_FILE" ] && kill -0 "$(cat "$PID_FILE")" 2>/dev/null; then
    echo "error: Guardian is already running; run stop-guardian.sh first" >&2
    exit 1
fi

rm -rf "$DATA"
mkdir -p "$DATA/storage" "$DATA/metadata" "$DATA/keystore"

echo "==> starting Guardian (gRPC on 127.0.0.1:$GRPC_PORT)"
GUARDIAN_GRPC_PORT="$GRPC_PORT" \
GUARDIAN_HTTP_PORT="$HTTP_PORT" \
GUARDIAN_NETWORK_TYPE=MidenLocal \
GUARDIAN_MIDEN_RPC_ENDPOINT="$NODE_RPC" \
GUARDIAN_TX_PROVER_URL="$PROVER" \
GUARDIAN_TX_PROVER_TIMEOUT_SECS=300 \
GUARDIAN_STORAGE_PATH="$DATA/storage" \
GUARDIAN_METADATA_PATH="$DATA/metadata" \
GUARDIAN_KEYSTORE_PATH="$DATA/keystore" \
GUARDIAN_RATE_BURST_PER_SEC=200 \
GUARDIAN_RATE_PER_MIN=5000 \
    "$SERVER" > "$LOG" 2>&1 &
echo "$!" > "$PID_FILE"

# `GET /status` answers once Guardian serves.
for _ in $(seq 1 60); do
    if curl -sfo /dev/null "http://127.0.0.1:$HTTP_PORT/status"; then
        echo "==> Guardian is up (gRPC on http://127.0.0.1:$GRPC_PORT); logs in $LOG"
        if [ "$MODE" = "background" ]; then
            exit 0
        fi
        trap '"$ROOT/scripts/stop-guardian.sh"' INT TERM
        tail -f "$LOG"
        exit 0
    fi
    if ! kill -0 "$(cat "$PID_FILE")" 2>/dev/null; then
        echo "error: Guardian exited; see $LOG" >&2
        exit 1
    fi
    sleep 1
done

echo "error: Guardian did not serve within 60s; see $LOG" >&2
exit 1
