#!/usr/bin/env bash
set -euo pipefail

# 100% RAM-only (non-persistent) live test script for Fedora 45 + GNOME/KDE/Sway.
# Writes udev rule ONLY to /run/udev/rules.d/ (tmpfs), so a reboot ALWAYS restores stock state.
#
# Usage:
#   sudo ./scripts/test-live-ram.sh start   # Isolates card1 in RAM, starts vmon-presenter, restarts GDM
#   sudo ./scripts/test-live-ram.sh stop    # Stops vmon-presenter, removes RAM udev rule, restarts GDM

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KO_PATH="$REPO_DIR/third_party/Hermes-KMS/kernel/hermes-kms/hermes_kms.ko"
PRESENTER="$REPO_DIR/target/release/vmon-presenter"
CONFIG="$REPO_DIR/config/default.toml"
RAM_RULE="/run/udev/rules.d/99-vmon-seat.rules"
UNIT="vmon-presenter-test.service"

if [[ $EUID -ne 0 ]]; then
    echo "Run as root: sudo $0 [start|stop]" >&2
    exit 1
fi

cmd="${1:-start}"

case "$cmd" in
    start)
        if [[ ! -d /sys/module/hermes_kms && ! -f "$KO_PATH" ]]; then
            if [[ ! -f "$REPO_DIR/third_party/Hermes-KMS/Makefile" ]]; then
                echo "Hermes-KMS not found at $REPO_DIR/third_party/Hermes-KMS." >&2
                echo "Clone it first: git clone https://github.com/Open-Pantheon/Hermes-KMS third_party/Hermes-KMS" >&2
                exit 1
            fi
            make -C "$REPO_DIR/third_party/Hermes-KMS"
        fi
        if [[ ! -x "$PRESENTER" ]]; then
            echo "Build vmon-presenter first: cargo build --release" >&2
            exit 1
        fi

        echo "[1/5] Loading hermes_kms (configfs mode)..."
        if [[ ! -d /sys/module/hermes_kms ]]; then
            insmod "$KO_PATH" devices=0 session_devices=0
        fi
        mountpoint -q /sys/kernel/config || mount -t configfs none /sys/kernel/config

        echo "[2/5] Installing RAM-only udev rule ($RAM_RULE)..."
        DETECTED_CARDS=()
        for d in /sys/class/drm/card[0-9]*; do
            case "$(basename "$d")" in *-*) continue;; esac
            if readlink -f "$d/device/driver" 2>/dev/null | grep -q hermes; then continue; fi
            for st in "$d"/card*-*/status; do
                case "$st" in *-Writeback-*) continue;; esac
                if [[ -f "$st" && "$(cat "$st")" == "connected" ]]; then
                    DETECTED_CARDS+=("$(basename "$d")")
                    break
                fi
            done
        done
        if [[ ${#DETECTED_CARDS[@]} -eq 0 ]]; then
            echo "ERROR: could not auto-detect physical DRM card under /sys/class/drm" >&2
            exit 1
        fi
        mkdir -p /run/udev/rules.d
        {
            grep -E '^(#|$)' "$REPO_DIR/packaging/99-vmon-seat.rules"
            for card in "${DETECTED_CARDS[@]}"; do
                printf 'SUBSYSTEM=="drm", KERNEL=="%s", ENV{DEVTYPE}=="drm_minor", TAG-="seat", TAG-="master-of-seat", ENV{ID_SEAT}="vmon-physical"\n' "$card"
            done
        } > "$RAM_RULE"
        udevadm control --reload-rules
        udevadm trigger --subsystem-match=drm
        udevadm settle

        echo "[3/5] Stopping display-manager to release DRM master on ${DETECTED_CARDS[*]}..."
        systemctl stop display-manager || true
        # Stop any active kmscon consoles holding the physical card
        systemctl stop 'kmsconvt@*.service' || true
        for _ in $(seq 1 50); do
            if ! systemctl is-active --quiet display-manager; then
                break
            fi
            sleep 0.2
        done

        echo "[4/5] Starting $UNIT (with auto-restart on failure)..."
        systemctl stop "$UNIT" 2>/dev/null || true
        systemctl reset-failed "$UNIT" 2>/dev/null || true
        ON_FAILURE_ARGS=()
        if [[ -f /etc/systemd/system/vmon-fallback.service || -f /usr/lib/systemd/system/vmon-fallback.service ]]; then
            ON_FAILURE_ARGS=(-p OnFailure=vmon-fallback.service)
        fi
        systemd-run --unit="$UNIT" --description="vmon-presenter RAM test" \
            -p Type=notify \
            -p TimeoutStartSec=20 \
            -p Restart=on-failure \
            -p RestartSec=1 \
            "${ON_FAILURE_ARGS[@]}" \
            "$PRESENTER" --config "$CONFIG"

        UNIT_ACTIVE=0
        for _ in $(seq 1 100); do
            if systemctl is-active --quiet "$UNIT"; then
                UNIT_ACTIVE=1
                break
            fi
            if systemctl is-failed --quiet "$UNIT"; then
                break
            fi
            sleep 0.2
        done

        if [[ "$UNIT_ACTIVE" -ne 1 ]]; then
            echo "ERROR: $UNIT failed to start! Rolling back automatically..." >&2
            journalctl -u "$UNIT" -n 30 --no-pager >&2 || true
            systemctl stop "$UNIT" 2>/dev/null || true
            for _ in $(seq 1 50); do
                if ! systemctl is-active --quiet "$UNIT"; then
                    break
                fi
                sleep 0.2
            done
            rm -f "$RAM_RULE"
            udevadm control --reload-rules
            udevadm trigger --subsystem-match=drm
            udevadm settle
            systemctl start display-manager
            exit 1
        fi

        echo "[5/5] Starting display-manager on virtual monitors..."
        systemctl start display-manager
        echo "Done! Log in normally; your desktop will see the split virtual monitors."
        echo "To revert cleanly without rebooting: sudo $0 stop"
        ;;

    stop)
        echo "Stopping $UNIT and restoring native physical display..."
        systemctl stop display-manager || true
        systemctl stop "$UNIT" 2>/dev/null || true
        for _ in $(seq 1 50); do
            if ! systemctl is-active --quiet "$UNIT"; then
                break
            fi
            sleep 0.2
        done
        rm -f "$RAM_RULE"
        udevadm control --reload-rules
        udevadm trigger --subsystem-match=drm
        udevadm settle
        systemctl start display-manager
        echo "Restored native display."
        ;;

    *)
        echo "Usage: sudo $0 [start|stop]" >&2
        exit 1
        ;;
esac
