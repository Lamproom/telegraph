# Telegraph

`docs/design.md` is the spec; the README is the tour. Read the spec section
for whatever you change.

## Crates

- `bar-anchor` is the shared [bar-anchor](https://github.com/Lamproom/bar-anchor)
  crate, pinned by tag in the root `Cargo.toml`. Change it there and move
  the tag; its `Anchor` JSON must stay identical across the apps.
- `telegraph-core`: the model (`model.rs`), the desk (`desk.rs`: every
  change to open notifications and popups, events in, effects out), the
  history (`store.rs`), what the compositor's cast events mean
  (`share.rs`), body markup (`markup.rs`), `image-data` decoding
  (`image.rs`), the bar line, config, paths and the socket protocol. No
  D-Bus, no UI. A new rule about what pops up or how a notification ends
  belongs in `desk.rs` with a test.
- `telegraph`: the daemon (`daemon.rs`: threads and the socket around the
  desk), the screen-share watch (`share.rs`: PipeWire, Logbook and the
  compositor into one answer), the D-Bus server (`dbus.rs`: zbus glue and
  hint parsing only), the
  CLI and the waybar module (one binary, `telegraph`).
- `telegraph-board`: the Linux GTK4 layer-shell popups (`popups.rs`) and
  drawer (`drawer.rs`), sharing card pieces (`card.rs`). The drawer window,
  its placement next to the bar and the click outside are
  `bar_anchor::drawer`'s.

## Build and test

Run cargo under `lowprio` on this desktop, one build at a time:
`lowprio cargo build --workspace --locked`,
`lowprio cargo test --workspace --locked`,
`lowprio cargo clippy --workspace --all-targets -- -D warnings` and
`tools/e2e.sh` (the real daemon and CLI against `notify-send` and `gdbus`
on a private session bus; it needs `dbus-run-session`, `notify-send` and
`gdbus`). `crates/telegraph/tests/dbus.rs` starts a private `dbus-daemon`
per test, so the tests never touch the desktop's notifications. CI runs all
of them plus `cargo deny check` (`deny.toml`). Releases go through
bar-anchor's shared release workflow: a `build: X.Y.Z` commit (the
workspace version and the lock) with notes in `docs/releases/X.Y.Z.md`,
written for users, then the tag `vX.Y.Z`.
`.githooks/pre-push` is a verbatim copy of bar-anchor's `tools/pre-push`:
change it there and copy it back. Turn it on once per clone with
`git config core.hooksPath .githooks`.

To look at the drawer or popups without a daemon:
`telegraph-board --shot out.png snapshot.json [unread|waiting|history|popups]`
draws them into plain windows and saves a PNG (`tools/sample.py` writes a
snapshot). The windows have the app id `io.github.nathanielinman.Telegraph`:
on Nate's desktop put them on workspace 10 with a Hyprland window rule
first, and turn the rule off afterward.

## Isolation

The machine you work on runs an installed Telegraph or another notification
daemon. Never run a dev daemon on the session bus. Point everything at a
private bus (`dbus-run-session`, as `tools/e2e.sh` does) and private
directories with `TELEGRAPH_CONFIG_DIR`, `TELEGRAPH_STATE_DIR`,
`TELEGRAPH_CACHE_DIR` and `TELEGRAPH_RUNTIME_DIR`. `TELEGRAPH_NO_BOARD=1`
keeps the daemon from starting `telegraph-board` (and drawing popups on
the real screen).

## Rules

- The desk's popup list is the only truth about what is on screen. The
  board draws a snapshot and never decides on its own that a popup stays.
  Any new way off the screen goes through `Desk` and into the random
  sequence test.
- A popup that times out is not read. Only you, an action or the app end a
  notification (see the lifecycle table).
- Everything in a `Notify` is untrusted: bodies go through
  `markup::sanitize`, pictures through `image.rs`'s checks, and summaries
  and bodies never reach the bar or a tooltip.
- Nothing may stall the bus. D-Bus methods answer from the desk under its
  lock and never wait on the board, the store's disk or another process.
- Never take the notification name from a running daemon unless the user
  passed `--replace`.
- No polling. The bar and the board get lines when something changes; the
  clock thread sleeps until the next popup is due.

## When behavior changes

Update in the same commit:

- `docs/design.md` for a new config key, hint, protocol message, signal or
  rule.
- The README for anything a new user meets (CLI, keys, install, config).
- `packaging/man/telegraph.1` and the three files in `packaging/completions`
  for a new command or flag.
- `docs/assets/hero.py` when the drawer, the popups or the bar module look
  different, then rewrite `hero.svg` with
  `DOT_FILES=~/Sites/dot-files BAR_APPS=~/Sites python3 docs/assets/hero.py`
  (it draws with the dot-files tour's herokit; never edit the SVG by hand).

Commits are conventional, scoped by area: `core`, `desk`, `store`, `dbus`,
`daemon`, `cli`, `board`, `packaging`, `docs`, `ci`.

## Platforms

Linux only (`platforms` in `docs/assets/suite.toml`). A notification daemon
is a freedesktop thing; there is no port planned.

## The installed copy

This desk runs the released package, `lamproom-telegraph-bin` from
[Lamproom/pkgbuilds](https://github.com/Lamproom/pkgbuilds), in `/usr/bin`. After a
release is published:

```sh
gh workflow run update.yml -R Lamproom/pkgbuilds   # or wait up to two hours
paru -Sy --pkgbuilds && paru -S lamproom-telegraph-bin
```

Never copy a build into `~/.local/bin`: a shell would find that one and the
bar the other. Test a build from `target/`, isolated as above.
