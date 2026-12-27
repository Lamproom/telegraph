#!/usr/bin/env python3
"""Prints a sample snapshot for `telegraph-board --shot`: a morning's
notifications, one that needs you, one that waits, a few routine ones and
some already read for the History view. Times are relative to now."""

import json
import sys
import time

now = int(time.time() * 1000)
MIN = 60_000


def note(id, app, summary, body="", ago=1, urgency="normal", actions=(),
         icon=None, state="unread", timeout=-1, resident=False, progress=None,
         desktop_entry=None):
    at = now - ago * MIN
    return {
        "id": id, "app": app, "summary": summary, "body": body,
        "icon": icon, "image": None,
        "actions": [{"key": k, "label": l} for k, l in actions],
        "urgency": urgency, "category": None, "desktop_entry": desktop_entry,
        "timeout": timeout, "resident": resident, "transient": False,
        "progress": progress, "at": at, "updated": at, "state": state,
        "live": True,
    }


unread = [
    note(41, "Switchyard", "Nightly build failed",
         "<b>plos-origins</b> main: 2 tests failed in <i>portal::session</i>",
         ago=2, urgency="critical", actions=[("default", "Open"), ("log", "Show log")]),
    note(40, "discord", "Ada Okafor",
         "Lunch at the usual place? I can book for 12:30.", ago=6,
         icon="discord", timeout=0, actions=[("default", "Open"), ("reply", "Reply")]),
    note(39, "Steam", "Download complete", "Kepler452b playtest build is ready.",
         ago=14, icon="steam", progress=100),
    note(38, "kitty", "Command finished", "lowprio cargo test: 62 passed in 41s",
         ago=21, icon="kitty", actions=[("default", "Focus")]),
    note(37, "discord", "#lamproom", "Mira: the new lockups look great on dark",
         ago=33, icon="discord", actions=[("default", "Open")]),
    note(36, "Thunderbird", "Invoice 2026-118 paid",
         "Hosting for December went through.", ago=58, urgency="low"),
]
read = [
    note(35, "Firefox", "Download finished", "hyprland-0.57.2.tar.gz", ago=95, state="dismissed"),
    note(34, "discord", "Ada Okafor", "Pushed the fix, can you look?", ago=140,
         icon="discord", state="acted"),
    note(33, "Switchyard", "Nightly build passed", "plos-origins main", ago=600, state="closed"),
]

view = sys.argv[1] if len(sys.argv) > 1 else "unread"
notes = unread + (read if view == "history" else [])
snap = {
    "dnd": False,
    "sharing": "--sharing" in sys.argv,
    "level": "red",
    "unread": len(unread),
    "needs_you": 1,
    "waiting": 2,
    "popups": [{"note": n, "until": None, "held": False} for n in unread[:3]],
    "notes": notes,
}
json.dump(snap, sys.stdout, indent=1)
