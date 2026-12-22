#!/usr/bin/env bash
# CI helper, run inside an X server (xvfb-run): once the guest is ready,
# types "innkeep" + Enter into Innkeep's window, clicks at (400, 300) and
# saves a screenshot of the screen.
#
#   window-input-test.sh <guest-log> <screenshot.png>
set -u
log="$1"; shot="$2"
for _ in $(seq 1 360); do
    grep -q "ready for vnc input" "$log" 2>/dev/null && break
    sleep 0.5
done
win=""
for _ in $(seq 1 20); do
    win=$(xdotool search --name "Innkeep VM" 2>/dev/null | head -1)
    [ -n "$win" ] && break
    sleep 0.5
done
if [ -z "$win" ]; then
    echo "window-input-test: no Innkeep window found; windows on screen:"
    xdotool search --name "." getwindowname %@ 2>&1 | head
    import -window root "$shot"
    exit 1
fi
echo "window-input-test: window $win, geometry:"; xdotool getwindowgeometry "$win"
timeout 5 xdotool windowfocus --sync "$win" || xdotool windowfocus "$win"
sleep 0.5
xdotool type --delay 80 innkeep
xdotool key Return
sleep 1
xdotool mousemove --window "$win" 400 300
sleep 0.3
xdotool click 1
sleep 1
import -window root "$shot" && echo "window-input-test: saved $shot"
