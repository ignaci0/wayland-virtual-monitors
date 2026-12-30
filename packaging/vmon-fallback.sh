#!/usr/bin/env bash
set -euo pipefail

# Emergency recovery: if vmon-presenter fails to start, remove the seat isolation
# rule and re-trigger udev so GDM/GNOME/KDE/Sway immediately regains native access
# to the physical ultrawide display.
CHANGED=0
for RULE in /etc/udev/rules.d/99-vmon-seat.rules /run/udev/rules.d/99-vmon-seat.rules; do
    if [[ -f "$RULE" ]]; then
        mv "$RULE" "${RULE}.disabled"
        CHANGED=1
    fi
done
if [[ "$CHANGED" -eq 1 ]]; then
    udevadm control --reload-rules || true
    udevadm trigger --subsystem-match=drm || true
fi
