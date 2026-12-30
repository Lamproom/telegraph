<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/telegraph-dark.svg">
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/telegraph-light.svg">
    <img alt="Telegraph" src="https://raw.githubusercontent.com/Lamproom/brand/main/lockups/telegraph-dark.svg" height="64">
  </picture>
</p>

<p align="center">
  <img src="docs/assets/hero.svg" width="100%" alt="A dark desktop under a floating Gantry bar of frosted pills, with nothing playing. Telegraph's bell at the front of the desk pill is frost with 1 unread. A Discord message from Ada slides in at the top right with a Reply button, and the bell turns amber with 2: it waits on an answer. A failed nightly build from Switchyard slides in above it with a red edge and a Show log button, and the bell turns red with 3, the only thing that turns it red. The camera comes down to the bar and a click on the bell opens the Telegraph drawer out of it: 3 unread and 1 that needs you, tabs for Unread, Waiting and History, a search over 30 days, a chip per app, and the notifications grouped by app, the build first with its red border, then Ada's message with its amber border and a finished kitty command. A click on the build's x dismisses it, and the header and the bell go back to amber. A click on History shows the last 30 days, the dismissed build and an earlier message from Ada that was answered among them. A click outside closes the drawer, and a right-click on the bell turns do not disturb on: the bell crosses out.">
</p>

<!-- docs -->
<p align="center"><a href="https://lamproom.github.io/telegraph/"><b>Docs</b></a>: setup, every command and every config key, on one page.</p>
<!-- /docs -->

<p align="center">
  <b>Your notifications in one bell, red only when something needs you.</b><br>
  A notification daemon for waybar: popups that never get stuck,<br>
  a drawer that opens out of the bell, and 30 days of history you can search.
</p>

<p align="center">
  <a href="https://github.com/Lamproom/telegraph/releases/latest"><img src="https://img.shields.io/github/v/release/Lamproom/telegraph?color=88c0d0&amp;label=release" alt="Latest release"></a>
  <img src="https://img.shields.io/badge/status-early-ebcb8b" alt="Early">
  <img src="https://img.shields.io/badge/Arch%20first-Linux%20%C2%B7%20Wayland-a3be8c" alt="Arch first; Linux with Wayland">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-b48ead" alt="MIT license"></a>
</p>

A telegraph is how the station heard what was coming down the line.
[Switchyard](https://github.com/Lamproom/switchyard) dispatches your work,
[Tannoy](https://github.com/Lamproom/tannoy) says what is playing, and
Telegraph holds every message the desktop sends you until you have read it.

## Why

I ran swaync for two years and kept two scripts beside it. One was a
watchdog timer that went looking for popups swaync had forgotten to close
and closed them by hand, because a popup that outlives its notification sits
on top of your editor until you notice it has no x. The other copied every
notification into a log file, because swaync's history is gone the moment
you clear it. The bell in my bar was the same grey whether a chat message
or a failed nightly build was waiting. Telegraph replaces all three.

- **Popups that can't get stuck.** The daemon owns the one list of what is
  on screen, and the popup window draws exactly that list. Every way a popup
  leaves (its time, the cap, do not disturb, a dismiss, an action, its app
  closing it) goes through one place, and a test runs 200 random sequences
  of 120 of them checking that nothing is left behind. If the drawer
  process dies, its popups go with it, and the next change starts a new one
  that draws the same list.
- **A bell that means something.** Frost when you have unread
  notifications, amber when one of them is **waiting** on you (it asked to
  stay until answered and has a button to answer with), red only for a
  critical one. Nothing else turns it red, so red is worth looking at.
- **A popup that times out is still unread.** It leaves the screen and
  waits in the drawer until you dismiss it, act on it or its app takes it
  back. Notifications the app marked transient (a volume change) are the
  exception: they only ever pop up and never reach the history.
- **History that stays.** Every notification goes into SQLite as it
  arrives, with its raw hints, and stays for 30 days (`history.keep_days`) whether you dismissed
  it, clicked it or never saw it. `telegraph ls` and the drawer's search
  read it.
- **Do not disturb you can read.** Popups wait in the drawer while it is
  on, critical ones still pop up, and it survives a restart. It is a D-Bus
  property, so Tannoy and anything else can follow it without asking a
  daemon-specific CLI.
- **Nothing pops up in a screen share.** While the screen is shared or
  recorded every popup waits in the drawer, critical ones too, and the ones
  on screen leave it at once. The bell sleeps and its tooltip says why. It
  ends with the share and never touches do not disturb.

## What's in the drawer

A click on the bell opens the drawer out of it, on whichever monitor you
clicked, with the same look and keys as every other drawer in the suite.
**Unread** holds everything you have not dealt with, waiting and critical
alerts pinned at the top, grouped by app, newest first; **Waiting** holds
only the ones that need an answer; **History** is the last 30 days (`history.keep_days`), with a
badge saying how each one ended. Above the list are a search box, a chip
per app to filter by, do not disturb and Clear. Clear is two-tier: it
sweeps routine notifications first (**Clear routine**) so waiting and
critical alerts stay put, then switches to **Clear waiting** (requiring a
second click to confirm) once only alerts remain or when you are on the
**Waiting** tab. An active app chip or search narrows Clear to what is
shown, and Clear is hidden on **History**. Each notification shows its icon
or picture, its summary, body (bold, italic and links, nothing else), a
progress bar if it sent one and its action buttons.

<kbd>j</kbd>/<kbd>k</kbd> or the arrows move, <kbd>Enter</kbd> starts a
[T3 Code](https://t3.codes) thread about the selected notification,
<kbd>o</kbd> opens it in its app (its default action), <kbd>x</kbd> or
<kbd>Delete</kbd> dismisses it, <kbd>d</kbd> toggles do not disturb,
<kbd>c</kbd> twice clears the current tier (routine first, then waiting),
<kbd>/</kbd> searches, <kbd>Tab</kbd> or <kbd>1</kbd>-<kbd>3</kbd> switch
tabs and <kbd>Esc</kbd> backs out of a search, then closes the drawer.

The thread is a draft with no project and the message in a code block, so
you can add your question; nothing runs until you send it. It works from
History too, and the notification stays unread until you deal with it.
Without T3 Code installed, <kbd>Enter</kbd> does what <kbd>o</kbd> does.

A popup answers the mouse the way swaync's did: a click runs its default
action or dismisses it, the x and a middle click dismiss it, and its clock
stops while the pointer is on it.

## Commands

```
telegraph toggle [--center]       open or close the drawer from the clicked bell
telegraph show [--center] | hide  open or close the drawer
telegraph dnd [on|off|toggle]     do not disturb (no argument: whether it is on)
telegraph ls [--app NAME] [--since SPAN] [--unread] [--limit N] [--json]
telegraph clear [--all]           dismiss routine unread notifications (--all includes waiting/critical)
telegraph status [--json]         unread counts and do not disturb
telegraph doctor [--json]         check config, daemon, popups, history and screen-share watch
telegraph bar                     the waybar module (prints JSON lines)
telegraph daemon [--replace]      run the daemon in the foreground
telegraph restart                 restart the daemon and the drawer
```

`telegraph ls --since 2h --app Discord` is the one I use most: what did I
miss while I was out. SPAN is `45s`, `30m`, `2h`, `1d` or `2w`.

## Install

**On Arch**, add [Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds#install) to your paru config once, then:

```sh
paru -Sy --pkgbuilds && paru -S lamproom-telegraph-bin
```

Then hand it your notifications, [below](#coming-from-swaync): with the package, skip the two
`sed` commands, since the unit and the D-Bus file are already in place.

Telegraph runs on Linux with Wayland; the drawer and popups
need a compositor with layer shell (niri, Hyprland, sway). Elsewhere, grab a tarball from the
[releases](https://github.com/Lamproom/telegraph/releases) (each one also
carries the man page, shell completions, the systemd unit, the D-Bus service
file and example configs) or build from source:

```sh
# Arch: the drawer's libraries, and PipeWire to see screen shares (its
# bindings are generated with clang)
sudo pacman -S --needed gtk4 gtk4-layer-shell pipewire clang

git clone https://github.com/Lamproom/telegraph
cd telegraph
cargo build --release
install -Dm755 target/release/telegraph target/release/telegraph-board -t ~/.local/bin/
```

Only one program can own `org.freedesktop.Notifications`, so the one you
run now has to go first. Telegraph will not take the name from it unless you
ask (`telegraph daemon --replace`), and it says who it thinks is in the way.

### Coming from swaync

swaync is usually started by D-Bus the first time something sends a
notification, so stopping it is not enough: the next `notify-send` starts
it again. Mask it, then give the name to Telegraph:

```sh
# the user unit and the D-Bus service file, pointed at ~/.local/bin
mkdir -p ~/.config/systemd/user ~/.local/share/dbus-1/services
sed 's|^ExecStart=.*|ExecStart=%h/.local/bin/telegraph daemon|' \
  packaging/systemd/telegraph.service > ~/.config/systemd/user/telegraph.service
sed "s|^Exec=.*|Exec=$HOME/.local/bin/telegraph daemon|" \
  packaging/dbus/org.freedesktop.Notifications.service \
  > ~/.local/share/dbus-1/services/org.freedesktop.Notifications.service

systemctl --user mask swaync.service
systemctl --user stop swaync.service
systemctl --user daemon-reload
systemctl --user reload dbus-broker.service   # or dbus.service
systemctl --user enable --now telegraph.service
notify-send Telegraph 'It works'
```

The session bus reads `~/.local/share/dbus-1/services` before
`/usr/share`, where swaync keeps its file. With the D-Bus service file in place
the bus starts Telegraph on the first notification even before the unit is
enabled, through the unit, so there is always one daemon. Then swap swaync's
module in waybar for Telegraph's (below), point any `swaync-client`
keybinding at `telegraph toggle`, and drop swaync's layer rules for
`telegraph` and `telegraph-popups`.

Things that work differently: a click on the bell opens the drawer and a
right-click toggles do not disturb, like every other lamp in the suite (my
swaync bell toggled do not disturb on a click). Telegraph has no widgets in its drawer (no volume,
no MPRIS: Tannoy has the player), and no per-app rules yet.

To go back: `systemctl --user disable --now telegraph.service`, delete the
D-Bus service file from `~/.local/share/dbus-1/services/`,
`systemctl --user unmask swaync.service` and reload the bus as above.

## Put it in your bar

```jsonc
"modules-right": ["custom/telegraph", "..."],

"custom/telegraph": {
  "exec": "~/.local/bin/telegraph bar",
  "return-type": "json",
  "restart-interval": 5,
  "on-click": "~/.local/bin/telegraph toggle",
  "on-click-right": "~/.local/bin/telegraph dnd toggle",
  "on-click-middle": "~/.local/bin/telegraph clear",
  "tooltip": true
}
```

The module prints a bell and the unread count, and a new line only when
something changes. Its class is `quiet`, `frost`, `amber` or `red`, plus
`muted` while do not disturb is on and `sharing` while a screen share holds
popups, so you color it in waybar's `style.css`.
[`packaging/examples/waybar-style.css`](packaging/examples/waybar-style.css)
has the colors from the hero. The tooltip shows counts and app names, never
what a notification says, since tooltips end up in screenshots.

## Config

`~/.config/telegraph/config.toml`, and every key is optional.
[`packaging/examples/config.toml`](packaging/examples/config.toml) lists
them with their defaults: how long popups stay by urgency, how many fit on
screen, their width and margins, whether critical ones break through do not
disturb or a screen share, whether a share holds popups at all, how many
days the history keeps and the drawer's size. The drawer
and popups pick up a change at once; `telegraph restart` applies the
daemon's half (timeouts, screen shares, history).

Restyle every drawer in the suite in `~/.config/bar-anchor/style.css`, or
only Telegraph's drawer and popups in `~/.config/telegraph/style.css`. A
popup's left edge takes the `low`, `caution` and `stop` classes by its
level.

Where things live: the history in `~/.local/state/telegraph/history.db`, do
not disturb in `~/.local/state/telegraph/state.json`, pictures apps send as
pixels in `~/.cache/telegraph/images` (pruned with the history), and the
logs beside the history.

[docs/design.md](docs/design.md) is the full spec: the D-Bus surface, the
lifecycle rules, the store and what may come later.

## License

MIT.
