#!/usr/bin/env bash
set -euo pipefail

# Safe Phase-0 / manual test harness (run from a text TTY, e.g. Ctrl+Alt+F3, with GDM stopped
# OR after switching to a spare VT). Makes ZERO persistent changes to /etc or boot config.

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KO_PATH="$REPO_DIR/third_party/Hermes-KMS/kernel/hermes-kms/hermes_kms.ko"
PRESENTER="$REPO_DIR/target/release/vmon-presenter"
CONFIG="$REPO_DIR/config/default.toml"

if [[ $EUID -ne 0 ]]; then
    echo "Run as root (sudo $0)" >&2
    exit 1
fi

if [[ ! -d /sys/module/hermes_kms && ! -f "$KO_PATH" ]]; then
    if [[ ! -f "$REPO_DIR/third_party/Hermes-KMS/Makefile" ]]; then
        echo "Hermes-KMS not found at $REPO_DIR/third_party/Hermes-KMS." >&2
        echo "Clone it first: git clone https://github.com/Open-Pantheon/Hermes-KMS third_party/Hermes-KMS" >&2
        exit 1
    fi
    echo "Building hermes_kms.ko..."
    make -C "$REPO_DIR/third_party/Hermes-KMS"
fi

if [[ ! -x "$PRESENTER" ]]; then
    echo "Build vmon-presenter first: cargo build --release" >&2
    exit 1
fi

echo "[1/3] Loading hermes_kms (configfs-only mode)..."
if [[ ! -d /sys/module/hermes_kms ]]; then
    insmod "$KO_PATH" devices=0 session_devices=0
fi
mountpoint -q /sys/kernel/config || mount -t configfs none /sys/kernel/config

echo "[2/3] Running dry-run probe..."
"$PRESENTER" --config "$CONFIG" --dry-run

echo "[3/3] Starting vmon-presenter (Ctrl+C to stop and restore physical CRTC cleanly)..."
exec "$PRESENTER" --config "$CONFIG"
