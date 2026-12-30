//! The daemon's state and every change to it: what arrives (Notify, a
//! close, a click, the clock) in, effects (history writes, D-Bus signals,
//! redraws) out. No D-Bus, no threads and no clock of its own, so the whole
//! life of a popup is tested here.
//!
//! One rule keeps popups from being orphaned: the list of popups lives here
//! and nowhere else. A popup is on screen exactly while it is in
//! [`Desk::popups`]; the drawer process draws that list and drops whatever
//! is not in it. Every way off the screen (its time, the cap, do not
//! disturb, a screen share, a dismiss, an action, its app closing it, clear
//! all) goes through this one place, and a test walks random sequences of
//! all of them checking that nothing is left behind.

use crate::config::Config;
use crate::markup;
use crate::model::{Hints, Incoming, Level, Note, Shown, Snapshot, State, Urgency};
use std::collections::BTreeMap;

/// The time of a change, in ms on two clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Now {
    /// Unix time, for what is written down (`at`, `updated`).
    pub wall: u64,
    /// A clock nobody sets, for how long popups stay: a wall clock that
    /// steps back an hour must not keep one up for an hour.
    pub steady: u64,
}

/// Both clocks the same.
impl From<u64> for Now {
    fn from(ms: u64) -> Now {
        Now {
            wall: ms,
            steady: ms,
        }
    }
}

/// Longest body and summary kept, in bytes. A body goes to the board with
/// every snapshot while it is unread.
pub const BODY_MAX: usize = 16 * 1024;
pub const SUMMARY_MAX: usize = 1024;

/// A Notify call with its texts cut to size and cleaned. The daemon makes
/// one before it takes the lock, so a body that is slow to clean holds up
/// nobody else.
#[derive(Debug, Clone)]
pub struct Arrival {
    inc: Incoming,
}

impl From<Incoming> for Arrival {
    fn from(mut inc: Incoming) -> Arrival {
        inc.app = markup::cut(inc.app.trim(), SUMMARY_MAX).into_owned();
        inc.summary = markup::cut(inc.summary.trim(), SUMMARY_MAX).into_owned();
        inc.body = markup::sanitize(&markup::cut(inc.body.trim(), BODY_MAX));
        Arrival { inc }
    }
}

/// `image-data` as saved, else `image-path`: a path, or an icon name.
fn picture(h: &Hints) -> Option<String> {
    h.image_file.clone().or_else(|| {
        let sent = h.image_path.as_deref()?.trim();
        match crate::model::file_path(sent) {
            Some(p) => Some(p.to_string_lossy().into_owned()),
            None => (!sent.is_empty() && !sent.contains('/')).then(|| sent.to_string()),
        }
    })
}

/// How long popups stay, from the config.
#[derive(Debug, Clone, PartialEq)]
pub struct Timing {
    /// Milliseconds by urgency; `None` stays until answered.
    pub low: Option<u64>,
    pub normal: Option<u64>,
    pub critical: Option<u64>,
    /// Honor `expire_timeout` 0.
    pub sticky: bool,
    /// Most popups on screen.
    pub max: usize,
    /// Critical ones pop up while do not disturb is on.
    pub dnd_critical: bool,
    /// Popups are held while the screen is shared.
    pub share_quiet: bool,
    /// Critical ones pop up during a share.
    pub share_critical: bool,
}

impl Timing {
    pub fn from_config(c: &Config) -> Timing {
        let ms = |s: u32| (s > 0).then_some(s as u64 * 1000);
        Timing {
            low: ms(c.popups.timeout_low),
            normal: ms(c.popups.timeout_normal),
            critical: ms(c.popups.timeout_critical),
            sticky: c.popups.sticky,
            max: c.popups.max.max(1),
            dnd_critical: c.dnd.critical,
            share_quiet: c.share.quiet,
            share_critical: c.share.critical,
        }
    }

    fn default_for(&self, u: Urgency) -> Option<u64> {
        match u {
            Urgency::Low => self.low,
            Urgency::Normal => self.normal,
            Urgency::Critical => self.critical,
        }
    }
}

impl Default for Timing {
    fn default() -> Self {
        Timing::from_config(&Config::default())
    }
}

/// Why a notification closed, as NotificationClosed says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Reason {
    Expired = 1,
    Dismissed = 2,
    Closed = 3,
    Undefined = 4,
}

/// What the daemon does because of a change.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Write the note to the history, adding or replacing it. `hints` is
    /// the raw hints when they arrived with it, `None` to keep the stored
    /// ones.
    Store {
        note: Box<Note>,
        hints: Option<serde_json::Value>,
    },
    /// Emit NotificationClosed.
    Closed { id: u32, reason: Reason },
    /// Emit ActivationToken, strictly before ActionInvoked.
    ActivationToken { id: u32, token: String },
    /// Emit ActionInvoked.
    Invoked { id: u32, key: String },
    /// Do not disturb changed: say so on the bus and keep it.
    Dnd(bool),
    /// What the bar and the drawer show changed.
    Changed,
}

/// A popup: which notification, when it leaves, and how much time it had
/// left when the pointer stopped its clock.
#[derive(Debug, Clone, PartialEq)]
struct Popup {
    id: u32,
    /// On the steady clock.
    until: Option<u64>,
    /// What to add to `until` for Unix time.
    wall: i64,
    held: Option<Option<u64>>,
}

/// After the pointer leaves a popup, it stays at least this long.
pub const AFTER_HOVER: u64 = 2000;

#[derive(Debug, Clone)]
pub struct Desk {
    timing: Timing,
    next_id: u32,
    /// Open notifications: unread ones, and transient ones on screen.
    open: BTreeMap<u32, Note>,
    /// On screen, top first.
    popups: Vec<Popup>,
    dnd: bool,
    /// The screen is shared. Unlike `dnd` this is nobody's choice: it is
    /// never kept and never announced on the bus.
    sharing: bool,
    /// Bumped whenever unread notes, counters, DND or a screen share change.
    notes_rev: u64,
}

impl Desk {
    /// A desk that hands out ids from `next_id` and starts with the
    /// notifications left unread when the last daemon stopped. Their apps
    /// no longer hear about them, so their actions are gone.
    pub fn new(timing: Timing, next_id: u32, unread: Vec<Note>, dnd: bool) -> Desk {
        let open = unread
            .into_iter()
            .map(|mut n| {
                n.live = false;
                n.state = State::Unread;
                (n.id, n)
            })
            .collect();
        Desk {
            timing,
            next_id: next_id.max(1),
            open,
            popups: vec![],
            dnd,
            sharing: false,
            notes_rev: 0,
        }
    }

    pub fn notes_rev(&self) -> u64 {
        self.notes_rev
    }

    pub fn has_popups(&self) -> bool {
        !self.popups.is_empty()
    }

    pub fn has_image(&self, path: &str) -> bool {
        self.open.values().any(|n| n.image.as_deref() == Some(path))
    }

    pub fn popups(&self) -> Vec<Shown> {
        self.popups
            .iter()
            .filter_map(|p| {
                Some(Shown {
                    note: self.open.get(&p.id)?.clone(),
                    until: p.until.map(|u| u.saturating_add_signed(p.wall)),
                    held: p.held.is_some(),
                })
            })
            .collect()
    }

    /// Takes a new config. Popups it no longer allows (held by a share or
    /// do not disturb, or over the cap) leave the screen.
    pub fn set_timing(&mut self, timing: Timing, now: impl Into<Now>) -> Vec<Effect> {
        let now = now.into();
        if self.timing == timing {
            return vec![];
        }
        self.timing = timing;
        self.notes_rev = self.notes_rev.wrapping_add(1);
        let mut fx = vec![];
        self.drop_held(now, &mut fx);
        self.trim(now, &mut fx);
        fx.push(Effect::Changed);
        fx
    }

    pub fn dnd(&self) -> bool {
        self.dnd
    }

    /// Whether the screen is shared, whatever the config makes of it.
    pub fn sharing(&self) -> bool {
        self.sharing
    }

    /// A screen share holds popups now.
    fn share_holds(&self) -> bool {
        self.sharing && self.timing.share_quiet
    }

    pub fn note(&self, id: u32) -> Option<&Note> {
        self.open.get(&id)
    }

    fn fresh_id(&mut self) -> u32 {
        loop {
            let id = self.next_id;
            self.next_id = self.next_id.checked_add(1).unwrap_or(1);
            if id != 0 && !self.open.contains_key(&id) {
                return id;
            }
        }
    }

    /// A Notify call. Returns the id the app gets back.
    pub fn notify(&mut self, inc: impl Into<Arrival>, now: impl Into<Now>) -> (u32, Vec<Effect>) {
        let (inc, now) = (inc.into().inc, now.into());
        let mut fx = vec![];
        let h = &inc.hints;
        let urgency = h.urgency.map(Urgency::from_byte).unwrap_or_default();
        let old = self.open.get(&inc.replaces).filter(|_| inc.replaces != 0);
        let old_unread = old.is_some_and(|n| !n.transient);
        let replacing = old.map(|n| n.at);
        // A transient one is never stored, so nothing would end the row of
        // the stored one it takes over.
        if let Some(n) = old.filter(|n| h.transient && !n.transient) {
            fx.push(Effect::Store {
                note: Box::new(Note {
                    state: State::Closed,
                    updated: now.wall,
                    ..n.clone()
                }),
                hints: None,
            });
        }
        let id = match replacing {
            Some(_) => inc.replaces,
            None => self.fresh_id(),
        };
        let note = Note {
            id,
            app: inc.app,
            summary: inc.summary,
            body: inc.body,
            icon: Some(inc.icon.trim().to_string()).filter(|i| !i.is_empty()),
            image: picture(h),
            actions: crate::model::actions(&inc.actions),
            urgency,
            category: h.category.clone().filter(|c| !c.is_empty()),
            desktop_entry: h.desktop_entry.clone().filter(|d| !d.is_empty()),
            timeout: inc.timeout,
            resident: h.resident,
            transient: h.transient,
            progress: h.value.map(|v| v.clamp(0, 100) as u8),
            at: replacing.unwrap_or(now.wall),
            updated: now.wall,
            state: State::Unread,
            live: true,
        };
        if !note.transient {
            fx.push(Effect::Store {
                note: Box::new(note.clone()),
                hints: Some(serde_json::Value::Object(h.raw.clone())),
            });
        }
        let pops = self.may_pop(&note);
        let transient = note.transient;
        if !transient || old_unread {
            self.notes_rev = self.notes_rev.wrapping_add(1);
        }
        self.open.insert(id, note);
        if pops {
            self.pop(id, now, &mut fx);
        } else if transient {
            // Only ever a popup, and it may not pop up now.
            self.finish(id, State::Expired, Reason::Expired, now, &mut fx);
        } else {
            self.popups.retain(|p| p.id != id);
        }
        fx.push(Effect::Changed);
        (id, fx)
    }

    fn may_pop(&self, n: &Note) -> bool {
        let critical = n.urgency == Urgency::Critical;
        (!self.dnd || (critical && self.timing.dnd_critical))
            && (!self.share_holds() || (critical && self.timing.share_critical))
    }

    /// When a popup of `n` shown at `now` (steady) leaves.
    fn until(&self, n: &Note, now: u64) -> Option<u64> {
        let ms = match n.timeout {
            t if t > 0 => Some(t as u64),
            0 if self.timing.sticky => None,
            _ => self.timing.default_for(n.urgency),
        };
        ms.map(|ms| now + ms)
    }

    /// Puts `id` on screen, or starts its clock again where it is.
    fn pop(&mut self, id: u32, now: Now, fx: &mut Vec<Effect>) {
        let Some(n) = self.open.get(&id) else { return };
        let until = self.until(n, now.steady);
        let wall = now.wall as i64 - now.steady as i64;
        match self.popups.iter_mut().find(|p| p.id == id) {
            Some(p) => {
                p.until = until;
                p.wall = wall;
                if p.held.is_some() {
                    p.held = Some(until.map(|u| u - now.steady));
                }
            }
            None => self.popups.insert(
                0,
                Popup {
                    id,
                    until,
                    wall,
                    held: None,
                },
            ),
        }
        self.trim(now, fx);
    }

    /// The oldest popups over the cap leave the screen.
    fn trim(&mut self, now: Now, fx: &mut Vec<Effect>) {
        while self.popups.len() > self.timing.max {
            if let Some(p) = self.popups.pop() {
                self.left_screen(p.id, now, fx);
            }
        }
    }

    /// Popups that may not pop up now leave the screen.
    fn drop_held(&mut self, now: Now, fx: &mut Vec<Effect>) {
        let off: Vec<u32> = self
            .popups
            .iter()
            .map(|p| p.id)
            .filter(|id| self.open.get(id).is_none_or(|n| !self.may_pop(n)))
            .collect();
        self.popups.retain(|p| !off.contains(&p.id));
        for id in off {
            self.left_screen(id, now, fx);
        }
    }

    /// A popup went away on its own (its time, the cap, do not disturb, a
    /// screen share). An unread one stays in the drawer; a transient one is
    /// over.
    fn left_screen(&mut self, id: u32, now: Now, fx: &mut Vec<Effect>) {
        if self.open.get(&id).is_some_and(|n| n.transient) {
            self.finish(id, State::Expired, Reason::Expired, now, fx);
        }
    }

    /// Takes `id` out of the open set, off the screen, into the history.
    fn finish(&mut self, id: u32, state: State, reason: Reason, now: Now, fx: &mut Vec<Effect>) {
        self.popups.retain(|p| p.id != id);
        let Some(mut n) = self.open.remove(&id) else {
            return;
        };
        n.state = state;
        n.updated = now.wall;
        // The app hears unless it is gone; CloseNotification is its own call,
        // so it always hears that one.
        if n.live || reason == Reason::Closed {
            fx.push(Effect::Closed { id, reason });
        }
        if !n.transient {
            self.notes_rev = self.notes_rev.wrapping_add(1);
            fx.push(Effect::Store {
                note: Box::new(n),
                hints: None,
            });
        }
    }

    /// CloseNotification: its app closed it.
    pub fn close(&mut self, id: u32, now: impl Into<Now>) -> Vec<Effect> {
        let now = now.into();
        let mut fx = vec![];
        if self.open.contains_key(&id) {
            self.finish(id, State::Closed, Reason::Closed, now, &mut fx);
            fx.push(Effect::Changed);
        }
        fx
    }

    /// You closed it.
    pub fn dismiss(&mut self, id: u32, now: impl Into<Now>) -> Vec<Effect> {
        let now = now.into();
        let mut fx = vec![];
        if self.open.contains_key(&id) {
            self.finish(id, State::Dismissed, Reason::Dismissed, now, &mut fx);
            fx.push(Effect::Changed);
        }
        fx
    }

    fn dismiss_where(&mut self, now: impl Into<Now>, pred: impl Fn(&Note) -> bool) -> Vec<Effect> {
        let now = now.into();
        let mut fx = vec![];
        let ids: Vec<u32> = self
            .open
            .iter()
            .filter(|(_, n)| pred(n))
            .map(|(id, _)| *id)
            .collect();
        for id in &ids {
            self.finish(*id, State::Dismissed, Reason::Dismissed, now, &mut fx);
        }
        if !ids.is_empty() {
            fx.push(Effect::Changed);
        }
        fx
    }

    /// Dismisses everything open.
    pub fn clear_all(&mut self, now: impl Into<Now>) -> Vec<Effect> {
        self.dismiss_where(now, |_| true)
    }

    /// Dismisses open routine notifications, leaving critical and waiting ones.
    pub fn clear_routine(&mut self, now: impl Into<Now>) -> Vec<Effect> {
        self.dismiss_where(now, |n| !n.is_waiting())
    }

    /// Dismisses open critical and waiting notifications, leaving routine ones.
    pub fn clear_waiting(&mut self, now: impl Into<Now>) -> Vec<Effect> {
        self.dismiss_where(now, Note::is_waiting)
    }

    /// Dismisses each open notification in `ids`, emitting one `Changed`.
    pub fn dismiss_many(&mut self, ids: &[u32], now: impl Into<Now>) -> Vec<Effect> {
        let now = now.into();
        let mut fx = vec![];
        let mut any = false;
        for &id in ids {
            if self.open.contains_key(&id) {
                self.finish(id, State::Dismissed, Reason::Dismissed, now, &mut fx);
                any = true;
            }
        }
        if any {
            fx.push(Effect::Changed);
        }
        fx
    }

    /// You took action `key`. Its app hears ActivationToken (when given and
    /// non-empty), then ActionInvoked, then (unless it is resident)
    /// NotificationClosed.
    pub fn invoke(
        &mut self,
        id: u32,
        key: &str,
        token: Option<String>,
        now: impl Into<Now>,
    ) -> Result<Vec<Effect>, String> {
        let now = now.into();
        let n = self
            .open
            .get(&id)
            .ok_or_else(|| format!("notification {id} is no longer open"))?;
        if !n.live {
            return Err(format!(
                "{} sent this before Telegraph last started and no longer listens for it",
                n.app_name()
            ));
        }
        if !n.has_action(key) {
            return Err(format!("{} offers no action `{key}`", n.app_name()));
        }
        // A resident one stays open; a transient one exists only on screen.
        let stays = n.resident && !n.transient;
        let mut fx = Vec::with_capacity(4);
        if let Some(token) = token.filter(|t| !t.is_empty()) {
            fx.push(Effect::ActivationToken { id, token });
        }
        fx.push(Effect::Invoked {
            id,
            key: key.to_string(),
        });
        if stays {
            self.popups.retain(|p| p.id != id);
        } else {
            self.finish(id, State::Acted, Reason::Dismissed, now, &mut fx);
        }
        fx.push(Effect::Changed);
        Ok(fx)
    }

    /// The pointer entered (`on`) or left a popup: its clock stops while it
    /// is there, and gives it at least [`AFTER_HOVER`] after.
    pub fn hover(&mut self, id: u32, on: bool, now: impl Into<Now>) {
        let now = now.into();
        let Some(p) = self.popups.iter_mut().find(|p| p.id == id) else {
            return;
        };
        match (on, p.held) {
            (true, None) => p.held = Some(p.until.map(|u| u.saturating_sub(now.steady))),
            (false, Some(left)) => {
                p.held = None;
                p.until = left.map(|l| now.steady + l.max(AFTER_HOVER));
            }
            _ => {}
        }
    }

    /// Lets every popup's clock run again: the drawer that reported the
    /// pointer is gone.
    pub fn release_all(&mut self, now: impl Into<Now>) {
        let now = now.into();
        let ids: Vec<u32> = self
            .popups
            .iter()
            .filter(|p| p.held.is_some())
            .map(|p| p.id)
            .collect();
        for id in ids {
            self.hover(id, false, now);
        }
    }

    /// Time passed: popups whose time is up leave the screen.
    pub fn tick(&mut self, now: impl Into<Now>) -> Vec<Effect> {
        let now = now.into();
        let mut fx = vec![];
        let due: Vec<u32> = self
            .popups
            .iter()
            .filter(|p| p.held.is_none() && p.until.is_some_and(|u| u <= now.steady))
            .map(|p| p.id)
            .collect();
        if due.is_empty() {
            return fx;
        }
        self.popups.retain(|p| !due.contains(&p.id));
        for id in due {
            self.left_screen(id, now, &mut fx);
        }
        fx.push(Effect::Changed);
        fx
    }

    /// When [`tick`](Desk::tick) next has something to do, on the steady
    /// clock.
    pub fn next_deadline(&self) -> Option<u64> {
        self.popups
            .iter()
            .filter(|p| p.held.is_none())
            .filter_map(|p| p.until)
            .min()
    }

    /// Lets go of open notifications that last changed before `before`
    /// (Unix ms) and are not on screen: the history no longer keeps them.
    pub fn forget(&mut self, before: u64) -> Vec<Effect> {
        let old: Vec<u32> = self
            .open
            .values()
            .filter(|n| n.updated < before && !self.popups.iter().any(|p| p.id == n.id))
            .map(|n| n.id)
            .collect();
        for id in &old {
            self.open.remove(id);
        }
        if old.is_empty() {
            vec![]
        } else {
            self.notes_rev = self.notes_rev.wrapping_add(1);
            vec![Effect::Changed]
        }
    }

    pub fn set_dnd(&mut self, on: bool, now: impl Into<Now>) -> Vec<Effect> {
        let now = now.into();
        if self.dnd == on {
            return vec![];
        }
        self.dnd = on;
        self.notes_rev = self.notes_rev.wrapping_add(1);
        let mut fx = vec![Effect::Dnd(on)];
        self.drop_held(now, &mut fx);
        fx.push(Effect::Changed);
        fx
    }

    /// A screen share began or ended. Popups it holds leave the screen at
    /// once; when it ends, what arrived meanwhile stays in the drawer. Do not
    /// disturb is not involved.
    pub fn set_sharing(&mut self, on: bool, now: impl Into<Now>) -> Vec<Effect> {
        let now = now.into();
        if self.sharing == on {
            return vec![];
        }
        self.sharing = on;
        self.notes_rev = self.notes_rev.wrapping_add(1);
        let mut fx = vec![];
        self.drop_held(now, &mut fx);
        fx.push(Effect::Changed);
        fx
    }

    /// Unread notifications: open ones that are not transient.
    fn unread(&self) -> impl Iterator<Item = &Note> {
        self.open.values().filter(|n| !n.transient)
    }

    pub fn level(&self) -> Level {
        self.unread().map(Note::level).max().unwrap_or_default()
    }

    pub fn snapshot(&self) -> Snapshot {
        let mut notes: Vec<&Note> = self.unread().collect();
        notes.sort_by(|a, b| {
            b.is_waiting()
                .cmp(&a.is_waiting())
                .then(b.level().cmp(&a.level()))
                .then(b.updated.cmp(&a.updated))
                .then(b.id.cmp(&a.id))
        });
        Snapshot {
            dnd: self.dnd,
            sharing: self.share_holds(),
            level: self.level(),
            unread: notes.len() as u32,
            needs_you: notes.iter().filter(|n| n.level() == Level::Red).count() as u32,
            waiting: notes.iter().filter(|n| n.is_waiting()).count() as u32,
            popups: self.popups(),
            notes: notes
                .into_iter()
                .take(crate::model::SNAPSHOT_NOTES)
                .cloned()
                .collect(),
            problems: vec![],
        }
    }

    /// What must always hold; the tests call it after every step.
    pub fn check(&self) -> Result<(), String> {
        let mut seen = std::collections::HashSet::new();
        for p in &self.popups {
            if !seen.insert(p.id) {
                return Err(format!("popup {} is on screen twice", p.id));
            }
            let Some(n) = self.open.get(&p.id) else {
                return Err(format!("popup {} has no open notification", p.id));
            };
            if !self.may_pop(n) {
                return Err(format!(
                    "popup {} shows through do not disturb or a screen share",
                    p.id
                ));
            }
        }
        if self.popups.len() > self.timing.max {
            return Err(format!(
                "{} popups, more than {}",
                self.popups.len(),
                self.timing.max
            ));
        }
        if let Some(n) = self.open.values().find(|n| n.state != State::Unread) {
            return Err(format!("{} is open but {}", n.id, n.state.as_str()));
        }
        if let Some(n) = self
            .open
            .values()
            .find(|n| n.transient && !self.popups.iter().any(|p| p.id == n.id))
        {
            return Err(format!("transient {} is open but not on screen", n.id));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Hints;

    const T0: u64 = 1_797_000_000_000;

    fn inc(summary: &str) -> Incoming {
        Incoming {
            app: "Slack".into(),
            summary: summary.into(),
            body: "body".into(),
            timeout: -1,
            ..Default::default()
        }
    }

    fn with(mut i: Incoming, f: impl FnOnce(&mut Incoming)) -> Incoming {
        f(&mut i);
        i
    }

    fn on_screen(d: &Desk) -> Vec<u32> {
        d.snapshot().popups.iter().map(|s| s.note.id).collect()
    }

    fn closed(fx: &[Effect]) -> Vec<(u32, Reason)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Closed { id, reason } => Some((*id, *reason)),
                _ => None,
            })
            .collect()
    }

    fn stored(fx: &[Effect]) -> Vec<State> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Store { note, .. } => Some(note.state),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_popup_times_out_into_the_drawer() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, fx) = d.notify(inc("hi"), T0);
        assert_eq!(id, 1);
        assert_eq!(stored(&fx), vec![State::Unread]);
        assert_eq!(on_screen(&d), vec![1]);
        assert_eq!(d.next_deadline(), Some(T0 + 10_000));
        assert!(d.tick(T0 + 9_999).is_empty());
        let fx = d.tick(T0 + 10_000);
        // Off the screen, still unread, and the app is not told it closed.
        assert!(closed(&fx).is_empty());
        assert!(on_screen(&d).is_empty());
        assert_eq!(d.snapshot().unread, 1);
        assert_eq!(d.level(), Level::Frost);
        d.check().unwrap();
    }

    #[test]
    fn a_wall_clock_that_steps_back_keeps_no_popup() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let at = |wall, steady| Now { wall, steady };
        d.notify(inc("hi"), at(T0, 5_000));
        assert_eq!(d.popups()[0].until, Some(T0 + 10_000));
        let back = T0 - 3_600_000;
        assert!(d.tick(at(back, 14_999)).is_empty());
        d.tick(at(back + 1, 15_000));
        assert!(on_screen(&d).is_empty());
    }

    #[test]
    fn a_transient_one_ends_the_stored_one_it_replaces() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, _) = d.notify(inc("stored"), T0);
        let osd = with(inc("osd"), |i| {
            i.replaces = id;
            i.hints.transient = true;
        });
        let (again, fx) = d.notify(osd, T0 + 1);
        assert_eq!(again, id);
        assert_eq!(stored(&fx), vec![State::Closed]);
        assert!(closed(&fx).is_empty(), "the id lives on");
        assert_eq!(d.snapshot().unread, 0);
    }

    #[test]
    fn long_texts_are_cut() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, _) = d.notify(
            with(inc(&"s".repeat(100_000)), |i| {
                i.body = "b".repeat(1_000_000)
            }),
            T0,
        );
        let n = d.note(id).unwrap();
        assert!(n.summary.len() < SUMMARY_MAX + 8 && n.body.len() < BODY_MAX + 8);
    }

    #[test]
    fn timeouts_by_urgency_and_from_the_app() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let low = with(inc("low"), |i| i.hints.urgency = Some(0));
        let crit = with(inc("crit"), |i| i.hints.urgency = Some(2));
        let own = with(inc("own"), |i| i.timeout = 1500);
        let sticky = with(inc("sticky"), |i| i.timeout = 0);
        for i in [low, crit, own, sticky] {
            d.notify(i, T0);
        }
        let until: Vec<Option<u64>> = d.snapshot().popups.iter().map(|s| s.until).collect();
        assert_eq!(
            until,
            vec![None, Some(T0 + 1500), Some(T0 + 20_000), Some(T0 + 5_000)]
        );
        d.tick(T0 + 3_600_000);
        assert_eq!(on_screen(&d).len(), 1, "only the sticky one stays");
        let t = Timing {
            sticky: false,
            ..Timing::default()
        };
        let mut d = Desk::new(t, 1, vec![], false);
        d.notify(with(inc("s"), |i| i.timeout = 0), T0);
        assert_eq!(d.next_deadline(), Some(T0 + 10_000));
    }

    #[test]
    fn replacing_keeps_the_id_and_the_card() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, _) = d.notify(inc("50%"), T0);
        let (again, fx) = d.notify(with(inc("75%"), |i| i.replaces = id), T0 + 4_000);
        assert_eq!(again, id);
        assert_eq!(stored(&fx), vec![State::Unread]);
        let s = d.snapshot();
        assert_eq!(s.popups.len(), 1);
        assert_eq!(s.popups[0].note.summary, "75%");
        assert_eq!(s.popups[0].note.at, T0, "first arrival is kept");
        assert_eq!(
            s.popups[0].until,
            Some(T0 + 14_000),
            "the clock starts again"
        );
        assert_eq!(s.unread, 1);
        // An id that is not open gets a new one.
        let (new, _) = d.notify(with(inc("x"), |i| i.replaces = 999), T0);
        assert_ne!(new, 999);
        d.check().unwrap();
    }

    #[test]
    fn a_replace_after_it_timed_out_pops_up_again() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, _) = d.notify(inc("a"), T0);
        d.tick(T0 + 60_000);
        assert!(on_screen(&d).is_empty());
        d.notify(with(inc("b"), |i| i.replaces = id), T0 + 61_000);
        assert_eq!(on_screen(&d), vec![id]);
    }

    #[test]
    fn closing_dismissing_and_acting() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (a, _) = d.notify(inc("a"), T0);
        let (b, _) = d.notify(inc("b"), T0);
        let actions = vec!["default".into(), "".into(), "join".into(), "Join".into()];
        let (c, _) = d.notify(with(inc("c"), |i| i.actions = actions.clone()), T0);

        let fx = d.close(a, T0 + 1);
        assert_eq!(closed(&fx), vec![(a, Reason::Closed)]);
        assert_eq!(stored(&fx), vec![State::Closed]);
        assert!(d.close(a, T0 + 2).is_empty(), "closing twice does nothing");

        let fx = d.dismiss(b, T0 + 3);
        assert_eq!(closed(&fx), vec![(b, Reason::Dismissed)]);
        assert_eq!(stored(&fx), vec![State::Dismissed]);

        assert!(d.invoke(c, "nope", Some("tok".into()), T0).is_err());
        let fx = d.invoke(c, "join", None, T0 + 4).unwrap();
        assert_eq!(
            fx[0],
            Effect::Invoked {
                id: c,
                key: "join".into()
            }
        );
        assert_eq!(closed(&fx), vec![(c, Reason::Dismissed)]);
        assert_eq!(stored(&fx), vec![State::Acted]);
        assert!(on_screen(&d).is_empty());
        assert_eq!(d.level(), Level::Quiet);
        assert!(
            d.invoke(c, "join", Some("tok".into()), T0).is_err(),
            "gone after acting"
        );
        d.check().unwrap();
    }

    #[test]
    fn invoke_emits_activation_token_before_action_invoked() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let actions = vec!["default".into(), "Show".into()];
        let (a, _) = d.notify(with(inc("a"), |i| i.actions = actions.clone()), T0);
        let fx = d
            .invoke(a, "default", Some("xdg-1".into()), T0 + 1)
            .unwrap();
        assert_eq!(
            fx[0],
            Effect::ActivationToken {
                id: a,
                token: "xdg-1".into()
            }
        );
        assert_eq!(
            fx[1],
            Effect::Invoked {
                id: a,
                key: "default".into()
            }
        );
        assert_eq!(closed(&fx), vec![(a, Reason::Dismissed)]);

        // Empty token is omitted.
        let (b, _) = d.notify(with(inc("b"), |i| i.actions = actions), T0 + 2);
        let fx = d.invoke(b, "default", Some(String::new()), T0 + 3).unwrap();
        assert_eq!(
            fx[0],
            Effect::Invoked {
                id: b,
                key: "default".into()
            }
        );
        d.check().unwrap();
    }

    #[test]
    fn a_resident_one_stays_open_after_an_action() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let i = with(inc("r"), |i| {
            i.actions = vec!["open".into(), "Open".into()];
            i.hints.resident = true;
        });
        let (id, _) = d.notify(i, T0);
        let fx = d.invoke(id, "open", None, T0).unwrap();
        assert!(closed(&fx).is_empty());
        assert!(on_screen(&d).is_empty(), "off the screen");
        assert_eq!(d.snapshot().unread, 1, "but still open");
        d.check().unwrap();
    }

    #[test]
    fn transient_ones_never_reach_history() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, fx) = d.notify(with(inc("t"), |i| i.hints.transient = true), T0);
        assert!(stored(&fx).is_empty());
        assert_eq!(d.snapshot().unread, 0);
        let fx = d.tick(T0 + 10_000);
        assert_eq!(closed(&fx), vec![(id, Reason::Expired)]);
        assert!(stored(&fx).is_empty());
        assert!(d.note(id).is_none());
        // While do not disturb holds popups, a transient one is over at once.
        d.set_dnd(true, T0);
        let (id, fx) = d.notify(with(inc("t2"), |i| i.hints.transient = true), T0);
        assert_eq!(closed(&fx), vec![(id, Reason::Expired)]);
        d.check().unwrap();
    }

    #[test]
    fn the_pointer_stops_the_clock() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, _) = d.notify(inc("a"), T0);
        d.hover(id, true, T0 + 8_000);
        assert_eq!(d.next_deadline(), None);
        assert!(d.tick(T0 + 600_000).is_empty());
        d.hover(id, false, T0 + 600_000);
        assert_eq!(d.next_deadline(), Some(T0 + 600_000 + AFTER_HOVER));
        d.hover(id, true, T0 + 600_500);
        d.release_all(T0 + 700_000);
        assert_eq!(d.next_deadline(), Some(T0 + 700_000 + AFTER_HOVER));
        d.tick(T0 + 800_000);
        assert!(on_screen(&d).is_empty());
    }

    #[test]
    fn too_many_popups_leave_for_the_drawer() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        for n in 0..7 {
            d.notify(inc(&format!("{n}")), T0 + n);
        }
        assert_eq!(on_screen(&d), vec![7, 6, 5, 4, 3]);
        assert_eq!(d.snapshot().unread, 7);
        d.check().unwrap();
    }

    #[test]
    fn do_not_disturb_holds_all_but_critical() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        d.notify(inc("before"), T0);
        let fx = d.set_dnd(true, T0);
        assert_eq!(fx[0], Effect::Dnd(true));
        assert!(on_screen(&d).is_empty(), "it took the popup off");
        assert!(d.set_dnd(true, T0).is_empty());
        d.notify(inc("held"), T0);
        assert!(on_screen(&d).is_empty());
        let (c, _) = d.notify(with(inc("crit"), |i| i.hints.urgency = Some(2)), T0);
        assert_eq!(on_screen(&d), vec![c]);
        assert_eq!(d.snapshot().unread, 3);
        assert_eq!(d.level(), Level::Red);
        let t = Timing {
            dnd_critical: false,
            ..Timing::default()
        };
        let mut d = Desk::new(t, 1, vec![], true);
        d.notify(with(inc("crit"), |i| i.hints.urgency = Some(2)), T0);
        assert!(on_screen(&d).is_empty());
        d.check().unwrap();
    }

    fn critical(summary: &str) -> Incoming {
        with(inc(summary), |i| i.hints.urgency = Some(2))
    }

    #[test]
    fn a_screen_share_holds_everything() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        d.notify(inc("before"), T0);
        d.notify(critical("crit before"), T0);
        let (osd, _) = d.notify(with(inc("osd"), |i| i.hints.transient = true), T0);
        assert_eq!(on_screen(&d).len(), 3);
        let rev = d.notes_rev();

        let fx = d.set_sharing(true, T0 + 1);
        assert!(on_screen(&d).is_empty(), "critical ones too");
        assert_eq!(
            fx,
            vec![
                Effect::Closed {
                    id: osd,
                    reason: Reason::Expired
                },
                Effect::Changed
            ],
            "only the transient one is over, and do not disturb is not touched"
        );
        assert_ne!(d.notes_rev(), rev);
        assert!(d.sharing() && !d.dnd());
        let s = d.snapshot();
        assert!(s.sharing && !s.dnd);
        assert_eq!(s.unread, 2);
        d.check().unwrap();
        assert!(d.set_sharing(true, T0 + 2).is_empty());

        // New ones go straight to the drawer.
        let (id, fx) = d.notify(critical("crit"), T0 + 3);
        assert_eq!(stored(&fx), vec![State::Unread]);
        assert!(on_screen(&d).is_empty());
        assert!(d.snapshot().notes.iter().any(|n| n.id == id));
        assert_eq!(d.level(), Level::Red);
        d.check().unwrap();

        // The end shows nothing old, and new ones pop up again.
        assert_eq!(d.set_sharing(false, T0 + 4), vec![Effect::Changed]);
        assert!(on_screen(&d).is_empty() && !d.snapshot().sharing);
        let (id, _) = d.notify(inc("after"), T0 + 5);
        assert_eq!(on_screen(&d), vec![id]);
        d.check().unwrap();
    }

    #[test]
    fn a_screen_share_and_do_not_disturb_are_apart() {
        let mut d = Desk::new(Timing::default(), 1, vec![], true);
        d.set_sharing(true, T0);
        d.notify(critical("both"), T0);
        assert!(on_screen(&d).is_empty(), "the share holds what dnd lets by");
        assert_eq!(d.set_dnd(false, T0)[0], Effect::Dnd(false));
        d.notify(critical("share"), T0);
        assert!(on_screen(&d).is_empty() && d.sharing());
        d.set_dnd(true, T0);
        d.set_sharing(false, T0);
        assert!(d.dnd(), "a share's end leaves do not disturb on");

        // Critical ones may pass a share, but not do not disturb as well.
        let t = Timing {
            share_critical: true,
            dnd_critical: false,
            ..Timing::default()
        };
        let mut d = Desk::new(t, 1, vec![], false);
        d.set_sharing(true, T0);
        d.notify(inc("routine"), T0);
        let (c, _) = d.notify(critical("crit"), T0);
        assert_eq!(on_screen(&d), vec![c]);
        d.set_dnd(true, T0);
        d.notify(critical("crit"), T0);
        assert!(on_screen(&d).is_empty());
        d.check().unwrap();
    }

    #[test]
    fn a_new_config_during_a_share_counts_at_once() {
        let off = Timing {
            share_quiet: false,
            ..Timing::default()
        };
        let mut d = Desk::new(off.clone(), 1, vec![], false);
        d.set_sharing(true, T0);
        let (id, _) = d.notify(inc("a"), T0);
        assert_eq!(on_screen(&d), vec![id], "automatic quiet is off");
        assert!(d.sharing() && !d.snapshot().sharing);
        assert_eq!(
            d.set_timing(Timing::default(), T0 + 1),
            vec![Effect::Changed]
        );
        assert!(on_screen(&d).is_empty() && d.snapshot().sharing);
        assert!(d.set_timing(Timing::default(), T0 + 1).is_empty());
        d.check().unwrap();
    }

    #[test]
    fn after_a_restart_old_ones_have_no_actions() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, fx) = d.notify(
            with(inc("x"), |i| i.actions = vec!["a".into(), "A".into()]),
            T0,
        );
        let Effect::Store { note, .. } = &fx[0] else {
            panic!()
        };
        let mut d = Desk::new(Timing::default(), id + 1, vec![(**note).clone()], false);
        assert!(d.invoke(id, "a", Some("tok".into()), T0).is_err());
        let fx = d.dismiss(id, T0);
        assert!(closed(&fx).is_empty(), "nobody to tell");
        assert_eq!(stored(&fx), vec![State::Dismissed]);
        // Ids go on from where they were.
        assert_eq!(d.notify(inc("y"), T0).0, id + 1);
    }

    #[test]
    fn old_ones_are_forgotten() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        d.notify(inc("old"), T0);
        d.tick(T0 + 60_000);
        let (new, _) = d.notify(inc("new"), T0 + 90_000);
        assert_eq!(d.forget(T0 + 80_000), vec![Effect::Changed]);
        assert_eq!(d.snapshot().unread, 1);
        assert!(d.note(new).is_some());
        assert!(d.forget(T0 + 80_000).is_empty());
    }

    #[test]
    fn clear_all() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        d.notify(inc("a"), T0);
        d.notify(inc("b"), T0);
        let fx = d.clear_all(T0);
        assert_eq!(closed(&fx).len(), 2);
        assert_eq!(d.level(), Level::Quiet);
        assert!(on_screen(&d).is_empty());
        assert!(d.clear_all(T0).is_empty());
    }

    #[test]
    fn clear_routine_keeps_waiting_and_critical() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (routine, _) = d.notify(inc("routine"), T0);
        let (trans, _) = d.notify(with(inc("vol"), |i| i.hints.transient = true), T0 + 1);
        let (wait, _) = d.notify(
            with(inc("wait"), |i| {
                i.timeout = 0;
                i.actions = vec!["reply".into(), "Reply".into()];
            }),
            T0 + 2,
        );
        let (crit, _) = d.notify(with(inc("crit"), |i| i.hints.urgency = Some(2)), T0 + 3);
        let fx = d.clear_routine(T0 + 10);
        let mut got: Vec<u32> = closed(&fx).into_iter().map(|(id, _)| id).collect();
        got.sort();
        assert_eq!(got, vec![routine, trans]);
        let s = d.snapshot();
        assert_eq!(s.unread, 2);
        assert_eq!(s.waiting, 2);
        assert_eq!(s.needs_you, 1);
        assert_eq!(s.level, Level::Red);
        assert_eq!(on_screen(&d), vec![crit, wait]);
        assert!(d.clear_routine(T0 + 11).is_empty());
        d.check().unwrap();
    }

    #[test]
    fn clear_waiting_keeps_routine() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (routine, _) = d.notify(inc("routine"), T0);
        let (wait, _) = d.notify(
            with(inc("wait"), |i| {
                i.timeout = 0;
                i.actions = vec!["reply".into(), "Reply".into()];
            }),
            T0 + 1,
        );
        let (crit, _) = d.notify(with(inc("crit"), |i| i.hints.urgency = Some(2)), T0 + 2);
        let fx = d.clear_waiting(T0 + 10);
        let mut got: Vec<u32> = closed(&fx).into_iter().map(|(id, _)| id).collect();
        got.sort();
        assert_eq!(got, vec![wait, crit]);
        let s = d.snapshot();
        assert_eq!(s.unread, 1);
        assert_eq!(s.waiting, 0);
        assert_eq!(s.needs_you, 0);
        assert_eq!(s.level, Level::Frost);
        assert_eq!(on_screen(&d), vec![routine]);
        assert!(d.clear_waiting(T0 + 11).is_empty());
        d.check().unwrap();
    }

    #[test]
    fn dismiss_many_deduplicates_and_emits_one_change() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (a, _) = d.notify(inc("a"), T0);
        let (b, _) = d.notify(inc("b"), T0 + 1);
        let (c, _) = d.notify(inc("c"), T0 + 2);
        d.close(b, T0 + 3);
        let fx = d.dismiss_many(&[a, a, b, 999], T0 + 4);
        assert_eq!(closed(&fx), vec![(a, Reason::Dismissed)]);
        assert_eq!(
            fx.iter().filter(|e| **e == Effect::Changed).count(),
            1,
            "one Changed event per dismiss_many"
        );
        assert_eq!(d.snapshot().unread, 1);
        assert!(d.note(c).is_some());
        assert!(d.dismiss_many(&[a, b, 999], T0 + 5).is_empty());
        d.check().unwrap();
    }

    #[test]
    fn snapshot_pins_alerts_before_routine_and_counts_waiting() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (wait, _) = d.notify(
            with(inc("wait"), |i| {
                i.timeout = 0;
                i.actions = vec!["reply".into(), "Reply".into()];
            }),
            T0,
        );
        let (crit, _) = d.notify(with(inc("crit"), |i| i.hints.urgency = Some(2)), T0 + 1);
        let (newer, _) = d.notify(inc("newer"), T0 + 100);
        let s = d.snapshot();
        assert_eq!(s.unread, 3);
        assert_eq!(s.waiting, 2);
        assert_eq!(s.needs_you, 1);
        assert_eq!(
            s.notes.iter().map(|n| n.id).collect::<Vec<_>>(),
            vec![crit, wait, newer]
        );
    }

    #[test]
    fn markup_is_cleaned_on_the_way_in() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let (id, _) = d.notify(with(inc("m"), |i| i.body = "a & <b>b".into()), T0);
        assert_eq!(d.note(id).unwrap().body, "a &amp; <b>b</b>");
    }

    #[test]
    fn images_from_data_or_a_path() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let h = Hints {
            image_path: Some("file:///tmp/a.png".into()),
            ..Default::default()
        };
        let (id, _) = d.notify(with(inc("p"), |i| i.hints = h.clone()), T0);
        assert_eq!(d.note(id).unwrap().image.as_deref(), Some("/tmp/a.png"));
        let h = Hints {
            image_file: Some("/c/x.png".into()),
            ..h
        };
        let (id, _) = d.notify(with(inc("p"), |i| i.hints = h), T0);
        assert_eq!(d.note(id).unwrap().image.as_deref(), Some("/c/x.png"));
    }

    #[test]
    fn notes_rev_tracks_unread_and_dnd_only() {
        let mut d = Desk::new(Timing::default(), 1, vec![], false);
        let r0 = d.notes_rev();
        let (id, _) = d.notify(inc("unread"), T0);
        let r1 = d.notes_rev();
        assert_ne!(r1, r0);
        // Popup timeout leaves unread notes unchanged.
        d.tick(T0 + 10_000);
        assert_eq!(d.notes_rev(), r1);
        // Transient popup and its expiry leave unread notes unchanged.
        d.notify(with(inc("osd"), |i| i.hints.transient = true), T0 + 11_000);
        assert_eq!(d.notes_rev(), r1);
        d.tick(T0 + 21_000);
        assert_eq!(d.notes_rev(), r1);
        // Replacing an unread note with a transient one removes the unread note.
        d.notify(
            with(inc("swap"), |i| {
                i.replaces = id;
                i.hints.transient = true;
            }),
            T0 + 22_000,
        );
        let r2 = d.notes_rev();
        assert_ne!(r2, r1);
        d.tick(T0 + 32_000);
        assert_eq!(d.notes_rev(), r2);
        // DND bumps notes_rev.
        d.set_dnd(true, T0 + 33_000);
        assert_ne!(d.notes_rev(), r2);
    }

    /// Random sequences of everything that can happen to popups: after each
    /// step nothing is on screen that should not be, and in the end every
    /// popup that can leave has left.
    #[test]
    fn no_popup_is_ever_orphaned() {
        let mut seed: u64 = 0x5eed_7e1e_9a9b;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..200 {
            let timing = |next: &mut dyn FnMut(u64) -> u64| Timing {
                max: 1 + next(5) as usize,
                sticky: next(2) == 0,
                dnd_critical: next(2) == 0,
                share_quiet: next(4) != 0,
                share_critical: next(2) == 0,
                ..Timing::default()
            };
            let mut d = Desk::new(timing(&mut next), 1, vec![], false);
            let mut now = T0;
            let mut ids: Vec<u32> = vec![];
            // What the history would bring back after a restart.
            let mut stored = std::collections::BTreeSet::new();
            for _ in 0..120 {
                let mut out: Vec<Effect> = vec![];
                now += next(4000);
                let pick = |ids: &[u32], r: u64| ids.get(r as usize % ids.len().max(1)).copied();
                match next(11) {
                    0..=3 => {
                        let i = with(inc("n"), |i| {
                            i.hints.urgency = Some(next(3) as u8);
                            i.hints.transient = next(6) == 0;
                            i.hints.resident = next(6) == 0;
                            i.timeout = [-1, -1, 0, 1500, 30_000][next(5) as usize];
                            i.actions = vec!["default".into(), "".into(), "a".into(), "A".into()];
                            if next(3) == 0 {
                                i.replaces = pick(&ids, next(100)).unwrap_or(0);
                            }
                        });
                        let (id, fx) = d.notify(i, now);
                        out.extend(fx);
                        ids.push(id);
                    }
                    4 => {
                        if let Some(id) = pick(&ids, next(100)) {
                            out.extend(d.dismiss(id, now));
                        }
                    }
                    5 => {
                        if let Some(id) = pick(&ids, next(100)) {
                            out.extend(d.close(id, now));
                        }
                    }
                    6 => {
                        if let Some(id) = pick(&ids, next(100)) {
                            out.extend(d.invoke(id, "a", None, now).unwrap_or_default());
                        }
                    }
                    7 => {
                        if let Some(id) = pick(&ids, next(100)) {
                            d.hover(id, next(2) == 0, now);
                        }
                    }
                    8 => {
                        out.extend(d.set_dnd(next(2) == 0, now));
                    }
                    9 => {
                        let (on, dnd) = (next(2) == 0, d.dnd());
                        let fx = d.set_sharing(on, now);
                        assert_eq!((d.sharing(), d.dnd()), (on, dnd));
                        assert!(!fx.iter().any(|e| matches!(e, Effect::Dnd(_))));
                        out.extend(fx);
                    }
                    _ => match next(20) {
                        0 => {
                            out.extend(d.clear_all(now));
                        }
                        1 => {
                            out.extend(d.clear_routine(now));
                        }
                        2 => {
                            out.extend(d.clear_waiting(now));
                        }
                        3 => {
                            let mut subset = vec![];
                            for _ in 0..3 {
                                if let Some(id) = pick(&ids, next(100)) {
                                    subset.push(id);
                                }
                            }
                            out.extend(d.dismiss_many(&subset, now));
                        }
                        4 | 5 => {
                            out.extend(d.set_timing(timing(&mut next), now));
                        }
                        _ => {
                            out.extend(d.tick(now));
                        }
                    },
                }
                d.check().unwrap_or_else(|e| panic!("round {round}: {e}"));
                for e in out {
                    if let Effect::Store { note, .. } = e {
                        if note.state == State::Unread {
                            stored.insert(note.id);
                        } else {
                            stored.remove(&note.id);
                        }
                    }
                }
                let open = d.snapshot().notes.iter().map(|n| n.id).collect();
                assert_eq!(stored, open, "round {round}: history and desk disagree");
            }
            // The pointer leaves, and time passes: only popups that wait for
            // an answer may still be up.
            d.release_all(now);
            d.tick(now + 24 * 3_600_000);
            d.check().unwrap();
            for s in d.snapshot().popups {
                assert!(s.until.is_none(), "round {round}: {} stayed", s.note.id);
            }
        }
    }
}
