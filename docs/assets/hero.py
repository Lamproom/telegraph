#!/usr/bin/env python3
"""Writes docs/assets/hero.svg: the README's animated hero.

A 14 second loop on the suite's desk, the same Tuesday afternoon every
Lamproom hero shows, under the real waybar. Telegraph's bell at the front of
the desk pill is frost with 1 unread. A message from Ada slides in at the
top right and waits for a reply: the bell turns amber. A failed nightly
build arrives critical above it: the bell turns red, the only thing that
does. The camera comes down to the bar and a click on the bell opens the
drawer out of it: everything unread, grouped by app, the build first with
its Show log button, Ada's message with Reply. The x on the build dismisses
it and the bell goes back to amber. History shows the last 30 days, read and
acted on ones too. A click outside closes the drawer, and a right-click on
the bell turns do not disturb on: the bell crosses out.

The bar, the drawer's look and the desk come from dot-files' herokit
(docs/bar/herokit, beside this checkout; DOT_FILES=<dir> points elsewhere):
the bar is drawn from the real waybar config, the drawer's sizes and colors
from bar-anchor's look.css and palette.rs and from this repo's
crates/telegraph-board/src/style.css. The drawer and the popups below are
built widget for widget the way crates/telegraph-board/src/drawer.rs and
popups.rs build them, so the hero and the board change together. dot-files'
desktop tour runs the part above the panel mark to show this drawer in its
own hero.

Pure CSS animation inside the SVG, so GitHub plays it in an <img>. With
reduced motion it is a still of the open drawer with the build waiting.

    python3 docs/assets/hero.py
"""

import os
import sys
from dataclasses import dataclass, replace
from pathlib import Path

sys.dont_write_bytecode = True  # leave no __pycache__ in dot-files
if "herokit" not in sys.modules:  # dot-files' build.py has it loaded already
    sys.path[:0] = [p for p in [os.environ.get("HEROKIT") or os.path.expanduser("~/Sites/herokit"), os.path.join(os.environ.get("DOT_FILES", os.path.expanduser("~/Sites/dot-files")), "docs/bar")] if os.path.isdir(p)]
import herokit as kit  # noqa: E402
from herokit.ui import REG, Widget, line_height, svg_text, text_width  # noqa: E402

APP = Path(__file__).resolve().parents[2]

# ---------------------------------------------------------------- the drawer
# crates/telegraph-board, widget for widget. The look is bar-anchor's with
# Telegraph's own stylesheet on top, as the board loads it.

LOOK = kit.Look(app_css=APP / "crates/telegraph-board/src/style.css")
DRAWER_W = 440  # drawer.width, as config.rs ships it
MAX_H = round(0.8 * 1080)  # drawer.max_height of the desk's 1080 px
POPUP_W = 400  # popups.width
BELL, BELL_OFF, CLOSE = "\U000f009a", "\U000f009b", "\U000f0156"  # card.rs


def font_size(ctx, path) -> float:
    return ctx.look.style(*path).font_size


class Search(Widget):
    """A gtk::SearchEntry: the search icon, then the placeholder."""
    node = "entry"

    def __init__(self, placeholder: str, **kw):
        super().__init__("search", **kw)
        self.placeholder = placeholder

    def content_nat(self, ctx, path):
        return 16 + 6 + text_width(self.placeholder, font_size(ctx, path))

    def content_min(self, ctx, path):
        return 16 + 6

    def content_h(self, ctx, path, w):
        return line_height(font_size(ctx, path))

    def draw_content(self, ctx, path, x, y, w, h):
        dim = ctx.look.style(*path, "image").color
        ph = ctx.look.style(*path, "text", "placeholder")
        cx, cy = x + 8, y + h / 2
        ctx.out.append(f'<circle cx="{cx - 1.0:.1f}" cy="{cy - 1.5:.1f}" r="5.2" fill="none" {dim.paint("stroke")} '
                       f'stroke-width="1.8"/><path d="M{cx + 2.9:.1f},{cy + 2.4:.1f} l3.4,3.4" {dim.paint("stroke")} '
                       f'stroke-width="2" stroke-linecap="round"/>')
        size = ph.font_size
        ctx.out.append(svg_text(x + 22, y + (h - line_height(size)) / 2 + REG.ascent * size, self.placeholder, size,
                                ph.color))


class Hints(Widget):
    """`kit::footer_hints`: each key beside what it does, wrapped to the
    width (a WrapBox, 8 px between pairs and 4 between rows)."""
    node = "widget"

    def __init__(self, hints, **kw):
        super().__init__("k-footer-hints", **kw)
        self.pairs = [kit.HBox([kit.Label(k, "key"), kit.Label(what, "k-hint-text")], 4) for k, what in hints]

    def _rows(self, ctx, path, w):
        rows, at = [[]], 0.0
        for p in self.pairs:
            pw = p.nat_w(ctx, path)
            if rows[-1] and at + pw > w + 0.01:
                rows.append([])
                at = 0.0
            rows[-1].append((p, at, pw))
            at += pw + 8
        return rows

    def _row_h(self, ctx, path, row):
        return max(p.height(ctx, path, pw) for p, _, pw in row)

    def content_nat(self, ctx, path):
        return sum(p.nat_w(ctx, path) for p in self.pairs) + 8 * (len(self.pairs) - 1)

    def content_min(self, ctx, path):
        return max(p.min_w(ctx, path) for p in self.pairs)

    def content_h(self, ctx, path, w):
        rows = self._rows(ctx, path, w)
        return sum(self._row_h(ctx, path, r) for r in rows) + 4 * (len(rows) - 1)

    def draw_content(self, ctx, path, x, y, w, h):
        for row in self._rows(ctx, path, w):
            rh = self._row_h(ctx, path, row)
            for p, at, pw in row:
                p.draw(ctx, path, x + at, y, pw, rh)
            y += rh + 4


class Flow(Widget):
    """A gtk::FlowBox (not homogeneous): as many columns as fit, each as
    wide as its widest child, the room left shared out."""
    node = "flowbox"

    def __init__(self, children, row_spacing=5, column_spacing=5, cls=(), **kw):
        super().__init__(cls, **kw)
        self.children, self.rs, self.cs = children, row_spacing, column_spacing

    def _cell(self):
        return "flowboxchild"

    def _cols(self, ctx, path, w):
        nat = [c.nat_w(ctx, path + (self._cell(),)) for c in self.children]
        for n in range(len(nat), 0, -1):
            cols = [max(nat[i::n]) for i in range(n)]
            if sum(cols) + self.cs * (n - 1) <= w + 0.01:
                extra = (w - sum(cols) - self.cs * (n - 1)) / n
                return [c + extra for c in cols]
        return [w]

    def content_nat(self, ctx, path):
        return sum(c.nat_w(ctx, path + (self._cell(),)) for c in self.children) + self.cs * (len(self.children) - 1)

    def content_min(self, ctx, path):
        return max(c.min_w(ctx, path + (self._cell(),)) for c in self.children)

    def _rows(self, ctx, path, w):
        cols = self._cols(ctx, path, w)
        n = len(cols)
        return cols, [self.children[i:i + n] for i in range(0, len(self.children), n)]

    def content_h(self, ctx, path, w):
        cols, rows = self._rows(ctx, path, w)
        hs = [max(c.height(ctx, path + (self._cell(),), cw) for c, cw in zip(r, cols)) for r in rows]
        return sum(hs) + self.rs * (len(hs) - 1)

    def draw_content(self, ctx, path, x, y, w, h):
        cols, rows = self._rows(ctx, path, w)
        p = path + (self._cell(),)
        cy = y
        for r in rows:
            rh = max(c.height(ctx, p, cw) for c, cw in zip(r, cols))
            cx = x
            for c, cw in zip(r, cols):
                c.draw(ctx, p, cx, cy, cw, rh)
                cx += cw + self.cs
            cy += rh + self.rs


@dataclass(frozen=True)
class Note:
    """A notification, as the snapshot carries it."""
    id: int
    app: str
    summary: str
    body: str
    ago: str  # time::ago for Unread, time::stamp for History
    glyph: str  # the app's icon, drawn as a glyph
    color: str
    level: str = ""  # card.rs level_class: "stop" (critical), "caution" (waits)
    buttons: tuple = ()
    progress: float | None = None
    state: str = "unread"


BUILD = Note(41, "Switchyard", "Nightly build failed", "plos-origins main: 2 tests failed in portal::session", "now",
             "\U000f0431", "#bf616a", "stop", ("Show log",))
ADA = Note(40, "discord", "Ada Okafor", "Lunch at the usual place? I can book for 12:30.", "1m", "\U000f066f", "#5865f2",
           "caution", ("Reply",))
KITTY = Note(38, "kitty", "Command finished", "lowprio cargo test: 62 passed in 41s", "14m", "\uf489", "#a3be8c")
HISTORY = (
    replace(BUILD, ago="Today 14:02", state="dismissed", level=""), replace(ADA, ago="Today 14:01"),
    Note(34, "discord", "Ada Okafor", "Pushed the fix, can you look?", "Today 11:42", "\U000f066f", "#5865f2",
         state="acted"),
    replace(KITTY, ago="Today 13:48"),
)


@dataclass(frozen=True)
class Desk:
    """What the drawer shows: the header, the tab, the notes."""
    level: str  # header tone: "stop", "caution", "frost", "idle"
    chip: str
    sub: str
    tab: str
    notes: tuple
    unread: int
    waiting: int
    alert: bool


OPEN = Desk("stop", "needs you", "3 unread \u00b7 1 need you", "Unread", (BUILD, ADA, KITTY), 3, 2, True)
CLEARED = Desk("caution", "waiting", "2 unread", "Unread", (ADA, KITTY), 2, 1, False)
PAST = replace(CLEARED, tab="History", notes=HISTORY)


def groups(notes):
    """drawer.rs groups(): by app, in the order the newest of each came."""
    out = []
    for n in notes:
        for g in out:
            if g[0] == n.app:
                g[1].append(n)
                break
        else:
            out.append((n.app, [n]))
    return out


def pic(n: Note, size: int):
    p = kit.Label([(n.glyph, n.color)], ["pic", "glyph"], xalign=0.5, valign="start", size=(size, size))
    return p


def tile(n: Note, history: bool, k: int):
    """drawer.rs tile()."""
    head = [kit.Label(n.summary, ["summary", "name"], ellipsize=True, hexpand=True)]
    if history and n.state != "unread":
        head.append(kit.badge(n.state))
    head.append(kit.Label(n.ago, ["sub", "time"], valign="start"))
    text = kit.VBox([kit.HBox(head, 6), kit.Label(n.body, ["body", "sub"], wrap=True, lines=3)], 2, hexpand=True)
    top = [pic(n, 28), text]
    if n.state == "unread":
        top.append(kit.Button(kit.Label(CLOSE), "close", valign="start", spot=f"x:{n.id}"))
    rows = [kit.HBox(top, 10)]
    if n.progress is not None:
        rows.append(kit.Meter(n.progress, status="frost"))
    if n.state == "unread" and n.buttons:
        rows.append(kit.actions([kit.Button(kit.Label(b, xalign=0.5), hexpand=True, spot=f"act:{n.id}")
                                 for b in n.buttons]))
    cls = ["tile", "note"] + ([n.level] if n.level and n.state == "unread" else [])
    cls += ["read"] if n.state != "unread" else []
    return kit.Box("v", rows, 6, cls, spot=f"note:{k}")


def panel(d: Desk) -> kit.Drawn:
    history = d.tab == "History"
    lamp = kit.Label(BELL, ["lamp", d.level], valign="center")
    who = kit.VBox([kit.Label("TELEGRAPH", "brand"), kit.Label(d.sub, "sub", ellipsize=True)], 0, hexpand=True,
                   valign="center")
    header = kit.HBox([lamp, who, kit.Label(d.chip, ["chip", d.level], valign="center")], 10, "header")
    tabs = kit.tabs([("Unread", d.unread, False), ("Waiting", d.waiting, d.alert), "History"], d.tab)
    apps = groups(d.notes)
    chips = [kit.Button(kit.Label(f"All {len(d.notes)}"), ["chip", "active"])]
    chips += [kit.Button(kit.Label(f"{a} {len(ns)}"), "chip") for a, ns in apps]
    n_apps = len(apps)
    count = kit.Label(f"{len(d.notes)} notifications from {n_apps} apps", ["dim", "count"], ellipsize=True,
                      hexpand=True)
    buttons = [kit.Button(kit.Label(f"{BELL_OFF}  Do not disturb"))]
    if d.tab != "History":
        routine = d.unread - d.waiting
        if d.tab == "Unread" and routine > 0:
            buttons.append(kit.Button(kit.Label(f"Clear routine ({routine})"), "clear-routine"))
        elif d.waiting > 0:
            buttons.append(kit.Button(kit.Label(f"Clear waiting ({d.waiting})"), "clear-waiting"))
    line = kit.HBox([count, kit.actions(buttons)], 8)
    rows, k = [], 0
    for app, notes in apps:
        head = [kit.Label(app.upper(), "section", hexpand=True, ellipsize=True)]
        open_n = sum(1 for n in notes if n.state == "unread")
        if not history and open_n > 1:
            head.append(kit.Button(kit.Label(f"Dismiss {open_n}"), "flat-chip"))
        rows.append(kit.HBox(head, 6, "group"))
        for n in notes:
            rows.append(tile(n, history, k))
            k += 1
    foot = kit.VBox([Hints([("Enter", "open"), ("j/k", "move"), ("x", "dismiss"), ("c c", "clear"), ("/", "search"),
                            ("d", "do not disturb"), ("Esc", "close")])], 0, "footer")
    body = [header, tabs, Search("Search 30 days of notifications"), Flow(chips, cls="chips"), line,
            kit.VBox(rows, 6, "notes"), foot]
    return kit.Panel(LOOK, "telegraph", DRAWER_W, body, spacing=10, max_h=MAX_H).draw()


def popup(n: Note):
    """popups.rs card(): the picture, the app over the summary and body, the
    x, then the action buttons."""
    head = kit.HBox([kit.Label(n.app.upper(), "app", ellipsize=True, hexpand=True),
                     kit.Button(kit.Label(CLOSE), "close")], 6)
    text = kit.VBox([head, kit.Label(n.summary, "summary", wrap=True, lines=2),
                     kit.Label(n.body, "body", wrap=True, lines=5)], 2, hexpand=True)
    rows = [kit.HBox([pic(n, 48), text], 10)]
    if n.buttons:
        rows.append(kit.actions([kit.Button(kit.Label(b, xalign=0.5), hexpand=True) for b in n.buttons]))
    return kit.Box("v", rows, 8, ["popup"] + ([n.level] if n.level else []))


def popups(notes) -> kit.Drawn:
    """The popups window: newest first in `.stack`."""
    return kit.Panel(LOOK, "telegraph", POPUP_W + 28, [popup(n) for n in notes], spacing=8, cls=("stack",)).draw()


# Each look by name, for `preview.py --panel telegraph open` in dot-files.
PANELS = {"open": lambda: panel(OPEN), "cleared": lambda: panel(CLEARED), "history": lambda: panel(PAST)}


def draw_drawer(d: Desk):
    """One state of the drawer, for dot-files' tour: (svg, height, spots),
    spots as (x, y, w, h) in the drawer's own coordinates: note:<i> (the
    tiles, top down), x:<id> (their x), act:<id> (their first button),
    tab:unread, tab:waiting and tab:history."""
    p = panel(d)
    return p.svg, p.h, p.spots


def center(spot):
    x, y, w, h = spot
    return x + w / 2, y + h / 2


# ---- end of the panel ----
# dot-files' bar hero (docs/bar/apps.py) runs everything above this line
# to draw the panel in its own tour, so keep the panel's code above it and
# the story below it.

from svgkit import CUT, Svg  # noqa: E402

T = 14.0  # loop seconds
ADA_IN = 0.8  # Ada's message pops up
BUILD_IN = 2.2  # the nightly build fails
DOWN = 3.6  # the camera comes down to the bar
CLICK_BELL, OPEN_AT = 4.6, 4.68
CLICK_X = 6.6
CLICK_HISTORY = 8.2
CLICK_OUT = 10.4
CLICK_DND = 11.6
RESET = 13.4  # the desk goes back to how the loop starts
STILL = 5.8  # reduced motion: the drawer open, the build waiting

ALT = (
    "A dark desktop under a floating Gantry bar of frosted pills, with nothing playing. Telegraph's bell at the front of the desk pill is "
    "frost with 1 unread. A Discord message from Ada slides in at the top right with a Reply button, and the bell "
    "turns amber with 2: it waits on an answer. A failed nightly build from Switchyard slides in above it with a "
    "red edge and a Show log button, and the bell turns red with 3, the only thing that turns it red. The camera "
    "comes down to the bar and a click on the bell opens the Telegraph drawer out of it: 3 unread and 1 that "
    "needs you, tabs for Unread, Waiting and History, a search over 30 days, a chip per app, and the notifications "
    "grouped by app, the build first with its red border, then Ada's message with its amber border and a finished "
    "kitty command. A click on the build's x dismisses it, and the header "
    "and the bell go back to amber. A click on History shows the last 30 days, the dismissed build and an earlier "
    "message from Ada that was answered among them. A click outside closes the drawer, and a right-click on the bell turns do not disturb on: "
    "the bell crosses out."
)

hero = kit.Hero(T, STILL, ALT, changes={
    # Nothing is playing, so Tannoy's pill is away and the camera can take
    # the whole right half of the bar.
    "custom/tannoy": [(0.0, "stopped")],
    "custom/telegraph": [(0.0, "frost"), (ADA_IN + 0.1, "amber"), (BUILD_IN + 0.1, "red"),
                         (CLICK_X + 0.1, "amber"), (CLICK_DND + 0.1, "dnd"),
                         (RESET, "frost")],
})
W, H = 1920, 1080
# The camera: the top right where the popups land, then down to the bar.
top = kit.View(W - 1200, 0, 1200)
bottom = kit.View(W - 1200, H - 1200 * kit.CANVAS_H / kit.CANVAS_W, 1200)
hero.view(top)
hero.view(bottom, DOWN)
hero.view(top, T - 0.7)  # back where the loop starts
svg: Svg = hero.svg

# The popups: Ada's alone, then the build above it; both leave the screen
# for the drawer once it opens (they stay unread there).
ada_only = popups([ADA])
both = popups([BUILD, ADA])
PX = W - 10 - (POPUP_W + 28)  # margin_right, and the stack's padding
PY = 10  # margin_top
gone = OPEN_AT


def show(d: kit.Drawn, start: float, end: float, slide: bool, leave: float):
    """A stack of popups from `start` to `end`: the first slides and fades in;
    one that takes over from another cuts in as that one cuts out, since two
    half-faded stacks would print their cards over each other."""
    move = svg.keyframes("transform", [
        (0.0, "translateX(40px)"), (start, "translateX(40px)" if slide else "translateX(0px)"),
        (start + 0.25, "translateX(0px)"), (end, "translateX(0px)"), (end + 0.3, "translateX(0px)"),
    ])
    vis = svg.keyframes("opacity", [
        (0.0, "0"), (start, "0"), (start + (0.15 if slide else CUT), "1"), (end, "1"), (end + leave, "0")])
    on = 1 if start <= STILL < end else 0
    svg.add(f'<g class="a" style="animation-name:{move},{vis}" opacity="{on}">'
            f'<g transform="translate({PX:.1f},{PY:.1f})">{d.svg}</g></g>')


show(ada_only, ADA_IN, BUILD_IN, True, CUT)
show(both, BUILD_IN, gone, False, 0.15)

# The drawer: open with the build, then after its x, then History.
opened, cleared, past = panel(OPEN), panel(CLEARED), panel(PAST)
drawer = hero.panel("custom/telegraph", [(0.0, opened), (CLICK_X + 0.1, cleared), (CLICK_HISTORY + 0.1, past)],
                    OPEN_AT, CLICK_OUT + 0.05)
hero.click(CLICK_BELL, "custom/telegraph")
hero.click(CLICK_X, drawer.point(f"x:{BUILD.id}", CLICK_X))
hero.press(drawer, f"x:{BUILD.id}", CLICK_X)
hero.click(CLICK_HISTORY, drawer.point("tab:history", CLICK_HISTORY))
hero.press(drawer, "tab:history", CLICK_HISTORY)
hero.click(CLICK_OUT, (W - 900, H - 300))
hero.click(CLICK_DND, "custom/telegraph")
hero.rest = hero.to_canvas((W - 700, H - 200), 0)

out = hero.render()
Path(__file__).with_name("hero.svg").write_text(out, encoding="utf-8")
print(f"wrote hero.svg ({len(out) // 1024} KB); drawer {DRAWER_W}x{opened.h:.0f} at ({drawer.x:.0f}, "
      f"{drawer.bottom - opened.h:.0f})")
