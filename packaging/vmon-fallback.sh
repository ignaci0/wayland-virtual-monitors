#!/usr/bin/env bash
set -euo pipefail

# Emergency recovery: if vmon-presenter fails to start, remove the seat isolation
# rule and re-trigger udev so GDM/GNOME/KDE/Sway immediately regains native access
# to the physical ultrawide display.
RULE="/etc/udev/rules.d/99-vmon-seat.rules"
if [[ -f "$RULE" ]]; then
    mv "$RULE" "${RULE}.disabled"
    udevadm control --reload-rules
    udevadm trigger --subsystem-match=drm
fi
