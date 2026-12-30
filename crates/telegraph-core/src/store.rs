//! The history: every notification, its raw hints and what became of it,
//! in one SQLite file (`~/.local/state/telegraph/history.db`) kept for
//! `history.keep_days`. The daemon writes; the drawer and `telegraph ls`
//! read the same file at the same time (WAL).
//!
//! The schema has a version (`PRAGMA user_version`) and grows by
//! migrations, so later releases can add columns and tables (rules,
//! bundles, snoozes) to a history that is already there.

use crate::model::{Action, Note, State, Urgency};
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params};
use std::path::{Path, PathBuf};

/// The schema, one migration per version.
const MIGRATIONS: &[&str] = &[
    "
CREATE TABLE notes (
  id            INTEGER PRIMARY KEY,
  app           TEXT NOT NULL,
  summary       TEXT NOT NULL,
  body          TEXT NOT NULL,
  text          TEXT NOT NULL,
  icon          TEXT,
  image         TEXT,
  actions       TEXT NOT NULL,
  urgency       INTEGER NOT NULL,
  category      TEXT,
  desktop_entry TEXT,
  timeout       INTEGER NOT NULL,
  resident      INTEGER NOT NULL,
  transient     INTEGER NOT NULL,
  progress      INTEGER,
  at            INTEGER NOT NULL,
  updated       INTEGER NOT NULL,
  state         TEXT NOT NULL,
  hints         TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX notes_updated ON notes(updated);
CREATE INDEX notes_app ON notes(app);
CREATE INDEX notes_state ON notes(state);
",
    "
CREATE TABLE meta (
  key   TEXT PRIMARY KEY,
  value INTEGER NOT NULL
);
",
];

/// Ids set aside at a time. A transient notification has an id but no row,
/// so the ids in use are written down ahead of handing them out.
pub const ID_BLOCK: u32 = 1000;

pub struct Store {
    conn: Connection,
}

/// A notification from the history, with its hints as sent.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub note: Note,
    pub hints: serde_json::Value,
}

/// What `telegraph ls` and the drawer's search ask for. Newest first.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Query {
    /// The app's name or desktop entry, any case.
    pub app: Option<String>,
    /// Changed at or after this, in Unix ms.
    pub since: Option<u64>,
    /// Words that must all appear in the app, summary or body.
    pub text: Option<String>,
    pub state: Option<State>,
    pub limit: usize,
}

const COLUMNS: &str = "id, app, summary, body, icon, image, actions, urgency, category, \
     desktop_entry, timeout, resident, transient, progress, at, updated, state, hints";

/// What the daemon starts from.
pub struct Start {
    pub store: Store,
    pub next_id: u32,
    pub unread: Vec<Note>,
    /// Why the history is not the one there was, as a sentence.
    pub problem: Option<String>,
}

/// Opens the history, drops what last changed before `before` and reads
/// what is still open. A damaged file is moved aside for a new one, and one
/// that cannot be used at all leaves this run without a history: neither
/// may keep notifications from showing.
pub fn start(path: &Path, before: u64) -> Result<Start> {
    let load = |store: Store| -> Result<Start> {
        store.prune(before)?;
        let next_id = store.next_id()?;
        store.reserve_ids(next_id.saturating_add(ID_BLOCK))?;
        Ok(Start {
            next_id,
            unread: store.unread()?,
            store,
            problem: None,
        })
    };
    let err = match Store::open(path).and_then(load) {
        Ok(s) => return Ok(s),
        Err(e) => e,
    };
    // The ids in use went with the file; apps may still hold some. Seconds
    // since 1970 are past any that were counted up from 1.
    let past = (crate::now_ms() / 1000).min(u32::MAX as u64) as u32;
    if damaged(&err)
        && let Ok(aside) = set_aside(path)
        && let Ok(s) = Store::open(path).and_then(load)
    {
        s.store.reserve_ids(past.saturating_add(ID_BLOCK))?;
        return Ok(Start {
            next_id: past,
            problem: Some(format!(
                "The history was damaged ({err:#}), so a new one was started. The old file is {}",
                crate::paths::tilde(&aside)
            )),
            ..s
        });
    }
    Ok(Start {
        next_id: past,
        problem: Some(format!(
            "The history cannot be used, so nothing is being kept: {err:#}"
        )),
        ..Store::in_memory().and_then(load)?
    })
}

fn damaged(e: &anyhow::Error) -> bool {
    use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
    e.downcast_ref::<rusqlite::Error>()
        .and_then(|e| e.sqlite_error_code())
        .is_some_and(|c| matches!(c, DatabaseCorrupt | NotADatabase))
}

/// Moves the history and its WAL to `history.db.damaged-<time>`.
fn set_aside(path: &Path) -> std::io::Result<PathBuf> {
    let with = |p: &Path, suffix: &str| {
        let mut s = p.as_os_str().to_owned();
        s.push(suffix);
        PathBuf::from(s)
    };
    let aside = with(path, &format!(".damaged-{}", crate::now_ms() / 1000));
    std::fs::rename(path, &aside)?;
    for part in ["-wal", "-shm"] {
        let _ = std::fs::rename(with(path, part), with(&aside, part));
    }
    Ok(aside)
}

impl Store {
    fn in_memory() -> Result<Store> {
        let store = Store {
            conn: Connection::open_in_memory()?,
        };
        store.migrate()?;
        Ok(store)
    }

    /// Opens (or makes) the history for writing.
    pub fn open(path: &Path) -> Result<Store> {
        if let Some(dir) = path.parent() {
            crate::paths::private_dir(dir)?;
        }
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(3))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let store = Store { conn };
        store.migrate()?;
        Ok(store)
    }

    /// Opens the history to read, or `None` when there is none yet.
    pub fn open_read(path: &Path) -> Result<Option<Store>> {
        if !path.exists() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(3))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version == 0 {
            return Ok(None);
        }
        Ok(Some(Store { conn }))
    }

    fn migrate(&self) -> Result<()> {
        let version: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(version.max(0) as usize) {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", i as i64 + 1)?;
            tx.commit()?;
        }
        Ok(())
    }

    /// Adds a notification or replaces the one with its id. `hints` as
    /// sent, or `None` to keep the ones stored.
    pub fn put(&self, n: &Note, hints: Option<&serde_json::Value>) -> Result<()> {
        let actions: Vec<[&str; 2]> = n
            .actions
            .iter()
            .map(|a| [a.key.as_str(), a.label.as_str()])
            .collect();
        let hints = hints.map(|h| h.to_string());
        self.conn
            .prepare_cached(
                "INSERT INTO notes (id, app, summary, body, text, icon, image, actions, urgency,
                   category, desktop_entry, timeout, resident, transient, progress, at, updated,
                   state, hints)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                   ?17, ?18, COALESCE(?19, '{}'))
                 ON CONFLICT(id) DO UPDATE SET
                   app = excluded.app, summary = excluded.summary, body = excluded.body,
                   text = excluded.text, icon = excluded.icon, image = excluded.image,
                   actions = excluded.actions, urgency = excluded.urgency,
                   category = excluded.category, desktop_entry = excluded.desktop_entry,
                   timeout = excluded.timeout, resident = excluded.resident,
                   transient = excluded.transient, progress = excluded.progress,
                   at = excluded.at, updated = excluded.updated, state = excluded.state,
                   hints = CASE WHEN ?19 IS NULL THEN notes.hints ELSE excluded.hints END",
            )?
            .execute(params![
                n.id,
                n.app,
                n.summary,
                n.body,
                n.text(),
                n.icon,
                n.image,
                serde_json::to_string(&actions)?,
                n.urgency.as_byte(),
                n.category,
                n.desktop_entry,
                n.timeout,
                n.resident,
                n.transient,
                n.progress,
                n.at as i64,
                n.updated as i64,
                n.state.as_str(),
                hints,
            ])?;
        Ok(())
    }

    /// Notifications nobody has dealt with yet, oldest first.
    pub fn unread(&self) -> Result<Vec<Note>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {COLUMNS} FROM notes WHERE state = 'unread' ORDER BY updated"
        ))?;
        let rows = st.query_map([], |r| record(r).map(|r| r.note))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The first id no notification has had, stored or transient, in this
    /// run or an earlier one.
    pub fn next_id(&self) -> Result<u32> {
        let id: Option<i64> = self.conn.query_row(
            "SELECT MAX(n) FROM (SELECT MAX(id) AS n FROM notes
               UNION ALL SELECT value FROM meta WHERE key = 'ids')",
            [],
            |r| r.get(0),
        )?;
        Ok((id.unwrap_or(0).clamp(0, u32::MAX as i64) as u32).saturating_add(1))
    }

    /// Notes that ids up to `upto` may be in use from now on.
    pub fn reserve_ids(&self, upto: u32) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES ('ids', ?1)
             ON CONFLICT(key) DO UPDATE SET value = MAX(value, excluded.value)",
            [upto],
        )?;
        Ok(())
    }

    /// Forgets notifications that last changed before `before` (Unix ms).
    pub fn prune(&self, before: u64) -> Result<usize> {
        Ok(self
            .conn
            .execute("DELETE FROM notes WHERE updated < ?1", [before as i64])?)
    }

    pub fn get(&self, id: u32) -> Result<Option<Record>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM notes WHERE id = ?1"),
                [id],
                record,
            )
            .optional()?)
    }

    pub fn query(&self, q: &Query) -> Result<Vec<Record>> {
        let mut sql = format!("SELECT {COLUMNS} FROM notes WHERE transient = 0");
        let mut args: Vec<rusqlite::types::Value> = vec![];
        if let Some(app) = q.app.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
            sql += " AND (lower(app) = lower(?) OR lower(desktop_entry) = lower(?))";
            args.push(app.to_string().into());
            args.push(app.to_string().into());
        }
        if let Some(since) = q.since {
            sql += " AND updated >= ?";
            args.push((since as i64).into());
        }
        if let Some(state) = q.state {
            sql += " AND state = ?";
            args.push(state.as_str().to_string().into());
        }
        for word in q.text.as_deref().unwrap_or("").split_whitespace() {
            sql += " AND (app || ' ' || summary || ' ' || text) LIKE ? ESCAPE '\\'";
            args.push(format!("%{}%", like_escape(word)).into());
        }
        sql += " ORDER BY updated DESC, id DESC LIMIT ?";
        args.push((q.limit.max(1) as i64).into());
        let mut st = self.conn.prepare(&sql)?;
        let rows = st.query_map(rusqlite::params_from_iter(args), record)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn like_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn record(r: &Row) -> rusqlite::Result<Record> {
    let actions: String = r.get(6)?;
    let actions: Vec<[String; 2]> = serde_json::from_str(&actions).unwrap_or_default();
    let hints: String = r.get(17)?;
    let state: String = r.get(16)?;
    let urgency: u8 = r.get(7)?;
    Ok(Record {
        note: Note {
            id: r.get(0)?,
            app: r.get(1)?,
            summary: r.get(2)?,
            body: r.get(3)?,
            icon: r.get(4)?,
            image: r.get(5)?,
            actions: actions
                .into_iter()
                .map(|[key, label]| Action { key, label })
                .collect(),
            urgency: Urgency::from_byte(urgency),
            category: r.get(8)?,
            desktop_entry: r.get(9)?,
            timeout: r.get(10)?,
            resident: r.get(11)?,
            transient: r.get(12)?,
            progress: r.get(13)?,
            at: r.get::<_, i64>(14)?.max(0) as u64,
            updated: r.get::<_, i64>(15)?.max(0) as u64,
            state: State::parse(&state),
            live: false,
        },
        hints: serde_json::from_str(&hints).unwrap_or(serde_json::Value::Null),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("telegraph-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("history.db")
    }

    fn note(id: u32, app: &str, summary: &str, updated: u64) -> Note {
        Note {
            id,
            app: app.into(),
            summary: summary.into(),
            body: "<b>deploy</b> &amp; more".into(),
            icon: Some("slack".into()),
            image: None,
            actions: vec![Action {
                key: "default".into(),
                label: "".into(),
            }],
            urgency: Urgency::Critical,
            category: Some("im.received".into()),
            desktop_entry: Some("slack".into()),
            timeout: -1,
            resident: false,
            transient: false,
            progress: Some(40),
            at: updated,
            updated,
            state: State::Unread,
            live: true,
        }
    }

    #[test]
    fn keeps_notes_and_their_hints() {
        let path = temp("keep");
        let s = Store::open(&path).unwrap();
        assert_eq!(s.next_id().unwrap(), 1);
        let hints = serde_json::json!({"urgency": 2, "sender-pid": 4242});
        s.put(&note(7, "Slack", "hi", 100), Some(&hints)).unwrap();
        let back = s.get(7).unwrap().unwrap();
        assert_eq!(back.hints, hints);
        assert_eq!(back.note.summary, "hi");
        assert_eq!(back.note.progress, Some(40));
        assert!(!back.note.live, "nothing read back can still act");
        // A state change keeps the hints.
        let mut n = note(7, "Slack", "hi", 200);
        n.state = State::Dismissed;
        s.put(&n, None).unwrap();
        let back = s.get(7).unwrap().unwrap();
        assert_eq!(back.hints, hints);
        assert_eq!(back.note.state, State::Dismissed);
        assert_eq!(s.next_id().unwrap(), 8);
        assert!(s.unread().unwrap().is_empty());
        // Reopening migrates nothing twice.
        drop(s);
        let s = Store::open(&path).unwrap();
        assert_eq!(s.get(7).unwrap().unwrap().note.state, State::Dismissed);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn queries() {
        let path = temp("query");
        let s = Store::open(&path).unwrap();
        s.put(&note(1, "Slack", "lunch?", 1000), None).unwrap();
        s.put(
            &note(2, "Switchyard", "plos-origins deploy finished", 2000),
            None,
        )
        .unwrap();
        s.put(&note(3, "Switchyard", "kepler sim failed", 3000), None)
            .unwrap();
        let mut t = note(4, "Switchyard", "transient", 4000);
        t.transient = true;
        s.put(&t, None).unwrap();
        let q = |q: Query| {
            s.query(&Query { limit: 50, ..q })
                .unwrap()
                .iter()
                .map(|r| r.note.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(q(Query::default()), vec![3, 2, 1]);
        assert_eq!(
            q(Query {
                app: Some("switchyard".into()),
                ..Default::default()
            }),
            vec![3, 2]
        );
        assert_eq!(
            q(Query {
                since: Some(2000),
                ..Default::default()
            }),
            vec![3, 2]
        );
        assert_eq!(
            q(Query {
                text: Some("DEPLOY origins".into()),
                ..Default::default()
            }),
            vec![2]
        );
        // Every body says deploy; the summary narrows it.
        assert_eq!(
            q(Query {
                text: Some("deploy lunch".into()),
                ..Default::default()
            }),
            vec![1]
        );
        assert_eq!(
            q(Query {
                text: Some("100%_".into()),
                ..Default::default()
            }),
            Vec::<u32>::new()
        );
        assert_eq!(s.prune(2500).unwrap(), 2);
        assert_eq!(q(Query::default()), vec![3]);
        let r = Store::open_read(&path).unwrap().unwrap();
        assert_eq!(
            r.query(&Query {
                limit: 1,
                ..Default::default()
            })
            .unwrap()
            .len(),
            1
        );
        assert!(r.put(&note(9, "x", "y", 1), None).is_err(), "read only");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ids_are_not_handed_out_twice() {
        let path = temp("ids");
        let first = start(&path, 0).unwrap();
        assert_eq!(first.next_id, 1);
        drop(first);
        // Ids 1 and up may have gone to transient ones, which left no row.
        assert!(start(&path, 0).unwrap().next_id > ID_BLOCK);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_damaged_history_is_set_aside() {
        let path = temp("damaged");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not a database, not even close to one".repeat(50)).unwrap();
        let s = start(&path, 0).unwrap();
        assert!(s.problem.unwrap().contains("damaged"));
        s.store.put(&note(1, "a", "b", 1), None).unwrap();
        drop(s.store);
        let s = start(&path, 0).unwrap();
        assert!(s.problem.is_none());
        assert_eq!(s.unread.len(), 1);
        let kept = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter(|f| {
                let name = f.as_ref().unwrap().file_name();
                name.to_string_lossy().contains("damaged")
            })
            .count();
        assert_eq!(kept, 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The place for it is a file: nothing to move aside, and still a start.
    #[test]
    fn an_unusable_history_does_not_stop_the_daemon() {
        let dir = temp("unusable");
        std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
        std::fs::write(&dir, "x").unwrap();
        let s = start(&dir.join("history.db"), 0).unwrap();
        assert!(s.problem.unwrap().contains("nothing is being kept"));
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn no_history_yet() {
        let path = temp("none");
        assert!(Store::open_read(&path).unwrap().is_none());
    }
}
