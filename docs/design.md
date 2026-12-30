# Telegraph design

The spec. The README is the tour; this is what the code promises. Change it
in the same commit as the behavior.

## Pieces

- `telegraph daemon` owns `org.freedesktop.Notifications` on the session
  bus, the history and the one list of popups. It also serves a Unix socket,
  `$XDG_RUNTIME_DIR/telegraph/telegraph.sock`, to everything else.
- `telegraph-board` is one GTK4 layer-shell process holding two kinds of
  window: the popups (top right, namespace `telegraph-popups`, no keyboard)
  and the drawer (namespace `telegraph`, anchored at the bar icon you
  clicked by `bar_anchor::drawer`). The daemon starts it and starts it again
  when it has popups to show and no board is listening. It starts it in the
  Wayland session of the last click, or, when that one's socket is gone or
  there never was one (the bus can start the daemon before the compositor),
  in the session `systemctl --user show-environment` names now.
- `telegraph bar` is the waybar module: it subscribes to the socket and
  prints the daemon's lines. It starts the daemon if none is running.
- When `telegraph.service` is enabled or active, everything that starts or
  restarts the daemon asks systemd for the unit. A daemon started from the
  bar would live in the bar's cgroup, die with it and keep the unit from
  starting. `telegraph restart` moves one that runs outside the unit back
  under it. A development daemon (`TELEGRAPH_RUNTIME_DIR` is set) never
  touches the unit.
- SIGTERM and SIGINT, like `quit`, end the daemon only once the history has
  everything that waited to be written (3 seconds at most).
- The CLI talks to the socket, except `telegraph ls`, which reads the
  history read-only and works with no daemon.

`telegraph-core` has the model, the desk (the state machine), the store,
the bar line, config, markup cleaning, picture decoding and the socket
protocol. It has no D-Bus and no GTK, so every rule below has a test there.

## D-Bus

`org.freedesktop.Notifications` at `/org/freedesktop/Notifications`,
spec 1.2:

- `GetServerInformation`: `Telegraph`, `Lamproom`, the crate version, `1.2`.
- `GetCapabilities`: `actions`, `body`, `body-hyperlinks`, `body-markup`,
  `icon-static`, `persistence`.
- `Notify`, `CloseNotification`, and the signals `NotificationClosed`,
  `ActivationToken` and `ActionInvoked`. When the board supplies an
  activation token, `ActivationToken(id, token)` is emitted immediately before
  `ActionInvoked`.

An image or icon is an absolute path, a `file://` URI (percent-encoded or
not) or an icon name; `image-path` may be a name too. Of the names, the
first the icon theme has is shown: the image's, the app's icon, the desktop
entry. Pictures over 512x512 pixels or 256 KB are decoded off the GTK
thread.

Hints read: `urgency`, `category`, `desktop-entry`, `image-data` (and the
old `image_data`, `icon_data`), `image-path` (and `image_path`), `resident`,
`transient`, `value`. Every hint, read or not, is kept raw in the history as
JSON (byte arrays as their length) for rules to use later.

`io.github.nathanielinman.Telegraph` on the same path has one property,
`DoNotDisturb` (boolean, read and write), with `PropertiesChanged` when it
flips. Tannoy and other readers follow it there, and setting it does what
`telegraph dnd` does.

The daemon asks for the name with `DO_NOT_QUEUE` and never sets
`ALLOW_REPLACEMENT`. If someone else owns it, the daemon says who might
(swaync, dunst or mako) and exits; `--replace` adds `REPLACE_EXISTING`, which
works against daemons that allow it. When the bus takes the name away
(`NameLost`) the daemon exits cleanly. A second Telegraph daemon finds the
lock (`daemon.lock`, flock) held and exits 75, which the systemd unit treats
as success.

## Lifecycle

A notification is **open** from its `Notify` until one of these ends it:

| Ends it | State in history | `NotificationClosed` reason |
| --- | --- | --- |
| You dismiss it (x, middle click, `x` key, Clear routine, Clear waiting, `telegraph clear`) | `dismissed` | 2 |
| You take an action, and it is not resident | `acted` | 2, after `ActionInvoked` (`ActivationToken` first when available) |
| Its app calls `CloseNotification` | `closed` | 3 |
| A transient one's popup leaves the screen | never stored | 1 |

Open notifications are the unread ones. A popup is only a view of an open
notification, and these rules hold:

1. The desk's popup list is the only truth. The board draws exactly the
   popups in the last snapshot, in order, newest on top, and drops any
   window not in it. A board that loses the socket clears its popups.
2. A popup leaves the screen when its time runs out, when the cap
   (`popups.max`) pushes it off the bottom, when do not disturb comes on,
   when a screen share begins, or when its notification ends. Leaving the
   screen does not end the notification, except a transient one.
3. A replace (`replaces_id` of an open notification) keeps the id and the
   first arrival time, updates everything else and pops it up again with a
   fresh clock.
4. The clock: `expire_timeout` above 0 is used as given; 0 means stay until
   answered when `popups.sticky` is on; -1 takes the urgency's timeout from
   the config, where 0 also means stay. The pointer on a popup stops its
   clock, and leaving gives it at least 2 seconds. Popups run on a clock
   that only goes forward, so setting the system's time neither keeps nor
   drops one.
5. An action on a resident notification emits `ActivationToken` (when the
   board supplies one) and `ActionInvoked`, takes its popup away and leaves
   it open. For a `default` card action (click or drawer `o` / fallback
   Enter), if the board gets no token or the compositor does not focus a
   window on activation, it focuses the window that matches `desktop_entry`
   through the compositor's own socket (Hyprland, sway, niri).
6. If no board is connected (it crashed), the daemon lets every held clock
   run again, so nothing waits on a pointer that is gone.
7. Do not disturb: new notifications go straight to the drawer, except
   critical ones while `dnd.critical` is on. Turning it on takes every popup
   that may not pop off the screen. Turning it off shows nothing new: what
   arrived meanwhile is in the drawer.
8. A screen share holds popups the same way while `share.quiet` is on:
   every popup leaves the screen when it begins and new notifications go
   straight to the drawer, critical ones too unless `share.critical` is on.
   With do not disturb on as well, a popup has to pass both. It is separate
   from do not disturb: it is not kept, changes no `DoNotDisturb` and sends
   no signal for it.

9. A transient notification that replaces a stored one ends the stored one
   (`closed`): it is no longer in the history as unread, and does not come
   back after a restart.

A test in `desk.rs` runs 200 random sequences of 120 calls (notify,
replace, close, dismiss, dismiss many, invoke, hover, the clock, do not
disturb, a screen share, a new config, clear routine, clear waiting, clear
all), each round with its own cap and timing, and checks after every call
that every popup belongs to an open notification and may be up, and that the
history has exactly the open ones as unread. At the end of a round the pointer leaves, a day passes,
and only popups that wait for an answer may still be up.

In the drawer, **Unread** pins waiting and critical notifications (`red`
before `amber`) above routine (`frost`) ones, keeping waiting and routine
items from the same app in separate groups so a group's `Dismiss N` chip
only dismisses routine items. Clearing is two-tier: whenever routine
notifications exist in the current scope, Clear (and `c` twice) dismisses
only routine ones and leaves waiting and critical alerts untouched. Once
only waiting or critical notifications remain (or on the **Waiting** tab),
Clear switches to **Clear waiting** and requires confirmation (two clicks
or `c` twice). What is confirmed is those notifications: one that arrives
between the two presses asks again. On **History**, Clear is hidden. When an app chip or search
query is active, Clear scopes to the matching visible notifications.
`telegraph clear` dismisses routine notifications by default; pass `--all`
to dismiss waiting and critical ones as well.

The drawer builds 40 rows at a time, with **Load more** under them. The
snapshot has the newest 200 unread; past those the drawer says "200 of N"
and that the older ones are in History. History reaches back
`history.keep_days`, and shows an open notification the way Unread does,
with its buttons.

On restart the daemon loads the unread notifications from the history and
keeps numbering after every id it has handed out, transient ones too: ids
are set aside 1000 at a time in the history (`meta`, `next_id`), ahead of
their use. They come back with
`live = false`: their app no longer hears about them, so their buttons are
gone and dismissing them sends no signal. Do not disturb is kept in
`state.json` beside the history.

## Screen shares

The daemon takes the screen as shared while any of these says so:

- PipeWire's graph has a running or watched screen source, not a camera
  (`bar_anchor::screencast`): a call or recorder through the portal.
- Logbook records the screen.
- The compositor reports casts, for recorders the first two do not see
  (wlr-screencopy): Hyprland's `screencast` events and niri's `Casts`. sway
  reports none.

Hyprland's events are read with care (`telegraph_core::share`). A screenshot
is a start and a stop too, so copying counts once it has gone on for 1
second. A screen that stands still looks stopped, so the share lasts 10
seconds past the last stop. PipeWire, Logbook and niri say outright whether
the screen is shared, so they count at once and end at once. A share through
Hyprland's portal is in its events too, so quiet ends up to 10 seconds after
that share does. When niri fails to say, the daemon reconnects after 1
second and takes the last answer as still true until then.

PipeWire not answering is never taken for an idle screen: the daemon logs it,
reconnects, the bell's tooltip and the drawer say so until it is back, and
`telegraph doctor` fails its `screen share` check. With
`share.quiet` off nothing is watched. A compositor that does not answer for
about 2 minutes is given up on until the daemon restarts.

## The lamp

The bar shows one level, the highest any unread notification asks for:

- `red`: a critical notification. Nothing else turns it red.
- `amber`: one is **waiting**: it is live, it asked to stay until answered
  (`expire_timeout` 0 or resident) and has a button.
- `frost`: anything else unread.
- `quiet`: nothing unread.

The line is `{"text", "alt", "class", "tooltip"}`. The text is a bell glyph
(crossed out under do not disturb, asleep while a screen share holds popups,
ringing when anything is unread) and, when `[bar] show_count = true` (the
default), the unread count. `class` is `[level]`, plus `"muted"` under do not
disturb and `"sharing"`. `alt` is the level, or `dnd-<level>`. Color belongs
to the level alone, in the bar and in the drawer: do not disturb is a choice,
not something to look into, so it changes the glyph and never the color. The
tooltip has counts, app names and what keeps Telegraph from its job
(`problems`) only: tooltips end up in screenshots, and the drawer is where
text belongs. The daemon sends a line
only when it changed.

## Socket protocol

Newline-delimited JSON, one request a line, one reply a line:
`{"cmd":"toggle","anchor":{...}}` answered by `{"ok":true}` or
`{"ok":false,"error":"..."}`. Commands: `ping`, `snapshot`, `subscribe`
(`kind` `board` or `bar`), `toggle` and `show` (with the bar anchor and the
caller's Wayland session), `hide`, `dismiss {id}`, `invoke {id, action, token?}`,
`hover {id, on}`, `dismiss_many {ids}`, `clear_routine`, `clear_waiting`,
`clear_all`, `dnd {on}` (null flips), `hide_for_capture {ms}`, `quit`.

`hide_for_capture` is Lineside's clean capture: the popups leave the
screen for `ms` milliseconds (400 when left out, at most 2000) and come
back with whatever is still open, so a screenshot taken in between has
none. The daemon answers once it has told the board, with `hidden` false when
no popup was up; notifications keep
their clocks meanwhile.

A `bar` subscriber gets waybar lines. A `board` subscriber gets events:
`{"event":"snapshot","snapshot":{...}}` when unread notifications,
counters, do not disturb or a screen share change,
`{"event":"popups","popups":[...]}`
for popup-only updates (timeouts, transient OSDs, resident actions),
`{"event":"history"}` when the history on disk changed, so an open History
tab reads it after the write and not before,
`show`, `toggle`, `hide`, `hide_for_capture {ms}` and `quit`. A snapshot
has `dnd`, `sharing` (a screen share holds popups), `level`, `unread`,
`needs_you` (critical count), `waiting`
(critical and waiting count), `popups` (top first) and the newest 200
open notifications sorted with waiting and critical ones first (`red`
before `amber`, then newest), and `problems`: sentences about what does not
work (no history, screen shares unseen), shown at the top of the drawer. The
drawer reads anything older and the
History tab from the database itself, read-only, off the main thread.

The reply to `snapshot` also has `share`, for `telegraph doctor`: `enabled`,
`pipewire` (it answers), `error` (why not), `compositor` (what is followed
there) and `sources` (who shares the screen now).

A `ping` reply carries `stale: true` when the daemon's binary was replaced
by an upgrade; the CLI then restarts it. It also has the daemon's `pid`,
`board_error` (why popups cannot show) and `history_error`, which
`telegraph doctor` turns into its `systemd`, `popups` and `history` checks.

## Store

SQLite in WAL mode at `~/.local/state/telegraph/history.db`, versioned by
`PRAGMA user_version` with migrations applied in order. One small table,
`meta`, has the ids set aside. The other is `notes`:
id, app, summary, body (cleaned markup), text (summary and body as plain
text, for search), icon, image (a file path), actions (JSON pairs),
urgency, category, desktop_entry, timeout, resident, transient, progress,
at, updated (Unix ms), state, hints (raw JSON). Indexes on updated, app and
state. A row is written when a notification arrives, on every replace and
when it ends; transient ones are never written. While only `progress` moves, a
row is written at most once a second; its last value always is.

A damaged file is moved to `history.db.damaged-<unix seconds>` and a new one
started. A history that cannot be opened or written at all leaves that run
without one. Notifications show either way, and `problems` says what
happened.

Rows older than `history.keep_days` (30) by `updated` are deleted every 6 hours,
along with pictures in `~/.cache/telegraph/images` nobody has sent for
that long.
`image-data` pixels are written there as PNG named by content hash, so an
app's avatar sent a hundred times is one file. Pictures over 4096 pixels on
a side, or whose fields disagree with their data, are dropped.

## Untrusted input

Everything in a `Notify` comes from any process on the bus. Bodies keep
`<b>`, `<i>`, `<u>` and `<a href>` with http, https and mailto links, and
lose every other tag; entities are normalized so the GTK label never fails
to parse. A summary is cut at 1 KB and a body at 16 KB, before the desk's
lock is taken, and cleaning costs time in proportion to the length. A card
lays out at most the first 2 KB of a body. Icons and image paths are only read, never run. Summaries and
bodies never reach the bar or a tooltip.

## Enter in the drawer

Enter (also from the search) opens
`t3code://new?prompt=<text>` for the selected notification, or the first one:
a T3 Code draft with no project. The text is the summary and the body without
markup, in a code block whose fence is longer than any run of backticks in
it, cut to the 8,000 UTF-16 units T3 Code takes from a link. Nothing runs
until you send the draft, so a notification cannot start an agent. It needs
only the text, so it works on History and on notifications from before a
restart, and it ends nothing: the notification stays as it was.

The board opens the link with `gio open` in a systemd scope of its own, so a
T3 Code it starts outlives a `telegraph restart`. The scope has a fixed
description, since the default one would put the message in the journal.

When nothing handles `t3code` links, Enter takes the default action. `o` and
a click on the notification always do.

## Config

`~/.config/telegraph/config.toml`; `packaging/examples/config.toml` lists
every key with its default. A bad file keeps the defaults and shows the
error at the top of the drawer. The board reloads it on change; the daemon
reads it at start (`telegraph restart`).

- `[popups]`: `timeout_low` 5, `timeout_normal` 10, `timeout_critical` 20
  (seconds, 0 stays), `sticky` true, `max` 5, `width` 400, `margin_top` 10,
  `margin_right` 10, `icon_size` 48.
- `[dnd]`: `critical` true.
- `[share]`: `quiet` true, `critical` false.
- `[history]`: `keep_days` 30.
- `[bar]`: `namespace` "waybar", `show_count` true.
- `[drawer]`: `width` 440, `max_height` 0.8, `gap` 8.
- `[theme]`: `font`.

Styles: bar-anchor's shared look, then `~/.config/bar-anchor/style.css`,
then `~/.config/telegraph/style.css`. The suite's scale
(`~/.config/bar-anchor/config.toml`) sizes the popups as it does the drawer:
their width by its factor, their text by the classes `scale-comfort` and
`scale-large` on `window.popups`.

## Later

Not built yet: per-app rules (mute, hold, raise, by app, category and
text), bundles that fold a burst from one app into one popup, a lane for
agents and long-running jobs keyed on the `category` hint, snooze, automatic
quiet under full-screen windows, and a weekly noise report. The pieces they
need are already here: raw hints and the category in every row, one place (`Desk::notify`) that decides whether a
notification pops up, and a schema that migrates.
