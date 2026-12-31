#!/bin/bash
# End to end on a private session bus: real notify-send and gdbus calls
# against a real `telegraph daemon`, then the CLI. Touches nothing of the
# desktop's: its own bus (with no services to activate, so swaync can never
# start on it), its own directories, no popups process.
#
#   tools/e2e.sh [path/to/telegraph]
set -euo pipefail

if [ -z "${TELEGRAPH_E2E_INNER:-}" ]; then
    root=$(mktemp -d "${TMPDIR:-/tmp}/telegraph-e2e.XXXXXX")
    trap 'rm -rf "$root"' EXIT
    cat > "$root/bus.conf" <<CONF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:dir=$root</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
CONF
    TELEGRAPH_E2E_INNER="$root" exec dbus-run-session --config-file="$root/bus.conf" -- "$0" "$@"
fi

root=$TELEGRAPH_E2E_INNER
bin=${1:-$(dirname "$0")/../target/debug/telegraph}
export TELEGRAPH_CONFIG_DIR=$root/config TELEGRAPH_STATE_DIR=$root/state
export TELEGRAPH_CACHE_DIR=$root/cache TELEGRAPH_RUNTIME_DIR=$root/run
export TELEGRAPH_NO_BOARD=1
# No PipeWire, compositor or Logbook of the desktop's: a screen share on it
# must not hold popups here.
export XDG_RUNTIME_DIR=$root/xdg LOGBOOK_RUNTIME_DIR=$root/logbook
unset PIPEWIRE_REMOTE PIPEWIRE_RUNTIME_DIR
unset WAYLAND_DISPLAY HYPRLAND_INSTANCE_SIGNATURE SWAYSOCK NIRI_SOCKET ROADBED_SOCKET ROADBED_SHELL_SOCKET

fail() { echo "e2e: $*" >&2; exit 1; }
check() { printf '  %-52s' "$1"; }
ok() { echo ok; }

"$bin" daemon >"$root/daemon.log" 2>&1 &
daemon=$!
trap 'kill $daemon 2>/dev/null || true' EXIT
for _ in $(seq 50); do
    "$bin" status >/dev/null 2>&1 && break
    sleep 0.1
done
"$bin" status >/dev/null || fail "the daemon did not start: $(cat "$root/daemon.log")"

check "GetServerInformation names Telegraph"
gdbus call --session -d org.freedesktop.Notifications -o /org/freedesktop/Notifications \
    -m org.freedesktop.Notifications.GetServerInformation | grep -q "'Telegraph'" || fail "server information"
ok

check "notify-send returns an id"
id=$(notify-send -p -a e2e "First" "hello <b>world</b>")
[ "$id" -gt 0 ] || fail "id $id"
ok

check "replacing keeps the id"
again=$(notify-send -p -r "$id" -a e2e "First, again" "still one")
[ "$again" = "$id" ] || fail "$again != $id"
ok

check "a critical one turns the lamp red"
notify-send -u critical -a pager "Disk full" "/ is at 99%"
"$bin" status --json | grep -q '"level": "red"' || fail "$("$bin" status --json)"
ok

check "telegraph ls finds them, with hints"
for _ in $(seq 20); do
    "$bin" ls --json | grep -q pager && break
    sleep 0.1
done
"$bin" ls --app pager --json | grep -q '"urgency": "critical"' || fail "$("$bin" ls --json)"
"$bin" ls --since 1h | grep -q "First, again" || fail "$("$bin" ls)"
ok

check "CloseNotification takes it away"
gdbus call --session -d org.freedesktop.Notifications -o /org/freedesktop/Notifications \
    -m org.freedesktop.Notifications.CloseNotification "$id" >/dev/null
"$bin" status --json | grep -q '"unread": 1' || fail "$("$bin" status --json)"
ok

check "do not disturb, on and off"
"$bin" dnd on >/dev/null
gdbus call --session -d org.freedesktop.Notifications -o /org/freedesktop/Notifications \
    -m org.freedesktop.DBus.Properties.Get io.github.nathanielinman.Telegraph DoNotDisturb |
    grep -q true || fail "property"
"$bin" dnd toggle >/dev/null
"$bin" status --json | grep -q '"dnd": false' || fail "toggle"
ok

check "telegraph bar prints a line"
line=$(timeout 2 "$bin" bar | head -n 1 || true)
echo "$line" | grep -q '"class":\["red"\]' || fail "$line"
ok

check "telegraph clear dismisses routine and keeps critical"
notify-send -a e2e "Routine" "noise"
"$bin" status --json | grep -q '"unread": 2' || fail "$("$bin" status --json)"
"$bin" clear
"$bin" status --json | grep -q '"unread": 1' || fail "$("$bin" status --json)"
"$bin" status --json | grep -q '"level": "red"' || fail "$("$bin" status --json)"
ok

check "telegraph clear --all dismisses everything"
"$bin" clear --all
"$bin" status --json | grep -q '"unread": 0' || fail "$("$bin" status --json)"
ok

echo "e2e: all passed"
