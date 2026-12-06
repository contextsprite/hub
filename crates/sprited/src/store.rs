//! One person's encrypted database (or the household's): notes as Loro
//! documents, the change feed, full-text search and the access log.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, params};
use sprite_notes::{Edit, Note};
use sprite_proto::{AccessEntry, AgentInfo, Change, Grant, NoteSummary, b64, new_id, unb64};

use crate::now;

/// Types a person can always write themselves, with no source connected.
pub const OWN_TYPES: [&str; 3] = ["note", "task", "list_item"];

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL);

-- Layer 1: every connector's raw items. Empty until a source is connected.
CREATE TABLE IF NOT EXISTS items (
  id TEXT PRIMARY KEY, source TEXT NOT NULL, account TEXT NOT NULL, external_id TEXT NOT NULL,
  type TEXT NOT NULL, occurred_at INTEGER, tz TEXT, payload TEXT NOT NULL,
  schema_version INTEGER NOT NULL, ingested_at INTEGER NOT NULL, hash TEXT NOT NULL,
  deleted INTEGER NOT NULL DEFAULT 0,
  UNIQUE (source, external_id)
);

-- Layer 2, the types a person writes themselves: note, task, list_item.
-- Each is a Loro document; title and body are rendered from it for search.
CREATE TABLE IF NOT EXISTS notes (
  id TEXT PRIMARY KEY, kind TEXT NOT NULL, space TEXT NOT NULL DEFAULT 'private',
  title TEXT NOT NULL DEFAULT '', body TEXT NOT NULL DEFAULT '', fields TEXT NOT NULL DEFAULT '{}',
  snapshot BLOB NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  archived INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS notes_kind ON notes (kind, archived, updated_at);

-- Layer 3: the change feed that app sync, agents and workflows follow.
CREATE TABLE IF NOT EXISTS changes (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, type TEXT NOT NULL, id TEXT NOT NULL,
  op TEXT NOT NULL, at INTEGER NOT NULL, by TEXT NOT NULL
);

-- Layer 4, derived: full-text search. Rebuilt from notes at any time.
CREATE VIRTUAL TABLE IF NOT EXISTS notes_fts USING fts5 (id UNINDEXED, title, body, tokenize = 'unicode61 remove_diacritics 2');

CREATE TABLE IF NOT EXISTS devices_info (device_id TEXT PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS agents_info (
  agent_id TEXT PRIMARY KEY, name TEXT NOT NULL, grants TEXT NOT NULL,
  created_at INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS access_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, agent_id TEXT NOT NULL,
  agent TEXT NOT NULL, tool TEXT NOT NULL, detail TEXT NOT NULL, ok INTEGER NOT NULL
);
"#;

const SCHEMA_VERSION: &str = "1";

pub struct Store {
    conn: Mutex<Connection>,
}

/// A note as an agent reads it.
pub struct NoteView {
    pub summary: NoteSummary,
    pub note: Note,
}

pub struct SearchHit {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub snippet: String,
    pub updated_at: u64,
}

impl Store {
    /// Open (or create) an encrypted database with a 32-byte key. Fails when
    /// the key is wrong.
    pub fn open(path: &Path, key: &[u8], create: bool) -> Result<Self> {
        if key.len() != 32 {
            bail!("a data key is 32 bytes");
        }
        if !create && !path.exists() {
            bail!("no database at {}", path.display());
        }
        let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
        // A wrong key is an ordinary event here, not something to log.
        let _ = conn.pragma_update(None, "cipher_log_level", "NONE");
        conn.pragma_update(None, "key", format!("x'{}'", hex::encode(key)))?;
        // The first read proves the key.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
            .map_err(|_| anyhow!("wrong key"))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA)?;
        conn.execute("INSERT OR IGNORE INTO meta (k, v) VALUES ('schema_version', ?1)", [SCHEMA_VERSION])?;
        Ok(Store { conn: Mutex::new(conn) })
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self.db().query_row("SELECT v FROM meta WHERE k = ?1", [key], |r| r.get(0)).optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db()
            .execute("INSERT INTO meta (k, v) VALUES (?1, ?2) ON CONFLICT (k) DO UPDATE SET v = ?2", [key, value])?;
        Ok(())
    }

    pub fn set_device_name(&self, device_id: &str, name: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO devices_info (device_id, name) VALUES (?1, ?2) ON CONFLICT (device_id) DO UPDATE SET name = ?2",
            [device_id, name],
        )?;
        Ok(())
    }

    // ---- notes ----

    fn summary_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(NoteSummary, Vec<u8>)> {
        Ok((
            NoteSummary {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                updated_at: r.get::<_, i64>(3)? as u64,
                archived: r.get::<_, i64>(4)? != 0,
                vv: String::new(),
            },
            r.get(5)?,
        ))
    }

    pub fn note_list(&self) -> Result<(Vec<NoteSummary>, u64)> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT id, kind, title, updated_at, archived, snapshot FROM notes ORDER BY updated_at DESC, id")?;
        let mut out = Vec::new();
        for row in stmt.query_map([], Self::summary_row)? {
            let (mut summary, snapshot) = row?;
            summary.vv = b64(&Note::open_read_only(&snapshot)?.version_vector());
            out.push(summary);
        }
        Ok((out, last_seq(&db)?))
    }

    pub fn note(&self, id: &str) -> Result<Option<NoteView>> {
        let db = self.db();
        Self::load(&db, id)
    }

    fn load(db: &Connection, id: &str) -> Result<Option<NoteView>> {
        let row = db
            .query_row(
                "SELECT id, kind, title, updated_at, archived, snapshot FROM notes WHERE id = ?1",
                [id],
                Self::summary_row,
            )
            .optional()?;
        let Some((mut summary, snapshot)) = row else { return Ok(None) };
        let note = Note::open_read_only(&snapshot)?;
        summary.vv = b64(&note.version_vector());
        Ok(Some(NoteView { summary, note }))
    }

    /// Write a note's current state, refresh search, and announce it.
    fn persist(db: &Connection, id: &str, kind: &str, note: &Note, archived: Option<bool>, op: &str, by: &str) -> Result<NoteSummary> {
        let at = now();
        let title = note.display_title();
        let body = note.to_markdown();
        let fields = serde_json::to_string(&note.fields().into_iter().collect::<std::collections::BTreeMap<_, _>>())?;
        db.execute(
            "INSERT INTO notes (id, kind, title, body, fields, snapshot, created_at, updated_at, archived)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, coalesce(?8, 0))
             ON CONFLICT (id) DO UPDATE SET title = ?3, body = ?4, fields = ?5, snapshot = ?6, updated_at = ?7,
               archived = coalesce(?8, archived)",
            params![id, kind, title, body, fields, note.snapshot()?, at as i64, archived.map(|a| a as i64)],
        )?;
        db.execute("DELETE FROM notes_fts WHERE id = ?1", [id])?;
        db.execute("INSERT INTO notes_fts (id, title, body) VALUES (?1, ?2, ?3)", [id, &title, &body])?;
        db.execute(
            "INSERT INTO changes (type, id, op, at, by) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![kind, id, op, at as i64, by],
        )?;
        let (kind, archived): (String, i64) = db.query_row("SELECT kind, archived FROM notes WHERE id = ?1", [id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(NoteSummary {
            id: id.to_string(),
            kind,
            title,
            updated_at: at,
            archived: archived != 0,
            vv: b64(&note.version_vector()),
        })
    }

    /// Merge a device's updates and return what the device lacks. Creates the
    /// note when the box has never seen it. Safe to repeat.
    pub fn note_sync(&self, id: &str, kind: &str, have: &[u8], updates: &[u8], by: &str) -> Result<(Vec<u8>, NoteSummary)> {
        if !OWN_TYPES.contains(&kind) {
            bail!("unknown type {kind}");
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        let existing = Self::load(&tx, id)?;
        let (note, summary) = match existing {
            Some(view) => {
                let changed = view.note.merge(updates)?;
                let summary = if changed.is_empty() && view.note.is_covered_by(&view_vv(&view)?) {
                    view.summary
                } else {
                    Self::persist(&tx, id, &view.summary.kind, &view.note, None, "put", by)?
                };
                (view.note, summary)
            }
            None => {
                if updates.is_empty() {
                    bail!("no such note");
                }
                let note = Note::open_read_only(updates)?;
                let summary = Self::persist(&tx, id, kind, &note, None, "put", by)?;
                (note, summary)
            }
        };
        let back = if note.is_covered_by(have) { Vec::new() } else { note.updates_since(have)? };
        tx.commit()?;
        Ok((back, summary))
    }

    /// A new note written by an agent from Markdown.
    pub fn note_create(&self, kind: &str, title: &str, markdown: &str, fields: &[(String, String)], by: &str) -> Result<NoteView> {
        if !OWN_TYPES.contains(&kind) {
            bail!("unknown type {kind}");
        }
        let peer = u64::from_le_bytes(sprite_proto::random_bytes::<8>());
        let note = Note::from_markdown(peer, by, title, markdown)?;
        if !fields.is_empty() {
            let edits: Vec<Edit> = fields
                .iter()
                .map(|(k, v)| Edit::SetField {
                    key: k.clone(),
                    value: v.clone(),
                })
                .collect();
            note.apply(&edits)?;
        }
        let id = new_id("n");
        let mut db = self.db();
        let tx = db.transaction()?;
        let summary = Self::persist(&tx, &id, kind, &note, None, "put", by)?;
        tx.commit()?;
        Ok(NoteView { summary, note })
    }

    /// Apply an agent's edits as of the version it read, merged with
    /// everything written since.
    pub fn note_edit(&self, id: &str, version: &[u8], edits: &[Edit], archive: Option<bool>, by: &str) -> Result<(NoteView, Vec<String>)> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let view = Self::load(&tx, id)?.ok_or_else(|| anyhow!("no item with id {id}"))?;
        let created = if edits.is_empty() {
            Vec::new()
        } else {
            view.note.apply_at(version, by, edits)?
        };
        let op = if archive == Some(true) { "archive" } else { "put" };
        let summary = Self::persist(&tx, id, &view.summary.kind, &view.note, archive, op, by)?;
        tx.commit()?;
        Ok((NoteView { summary, note: view.note }, created))
    }

    pub fn search(&self, query: &str, kinds: &[String], limit: usize) -> Result<Vec<SearchHit>> {
        let db = self.db();
        let terms: Vec<String> = query.split_whitespace().map(|t| format!("\"{}\"*", t.replace('"', "\"\""))).collect();
        let mut out = Vec::new();
        let mut push = |r: &rusqlite::Row<'_>| -> rusqlite::Result<()> {
            let hit = SearchHit {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                snippet: r.get(3)?,
                updated_at: r.get::<_, i64>(4)? as u64,
            };
            if kinds.is_empty() || kinds.contains(&hit.kind) {
                out.push(hit);
            }
            Ok(())
        };
        if terms.is_empty() {
            let mut stmt =
                db.prepare("SELECT id, kind, title, substr(body, 1, 160), updated_at FROM notes WHERE archived = 0 ORDER BY updated_at DESC LIMIT 200")?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                push(r)?;
            }
        } else {
            let mut stmt = db.prepare(
                "SELECT n.id, n.kind, n.title, snippet(notes_fts, 2, '', '', ' … ', 24), n.updated_at
                 FROM notes_fts JOIN notes n ON n.id = notes_fts.id
                 WHERE notes_fts MATCH ?1 AND n.archived = 0 ORDER BY rank LIMIT 200",
            )?;
            let mut rows = stmt.query([terms.join(" ")])?;
            while let Some(r) = rows.next()? {
                push(r)?;
            }
        }
        out.truncate(limit);
        Ok(out)
    }

    pub fn counts(&self) -> Result<Vec<(String, u64)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT kind, count(*) FROM notes WHERE archived = 0 GROUP BY kind")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- change feed ----

    pub fn changes_since(&self, seq: u64) -> Result<(Vec<Change>, u64)> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT seq, type, id, op, at, by FROM changes WHERE seq > ?1 ORDER BY seq LIMIT 500")?;
        let rows = stmt.query_map([seq as i64], |r| {
            Ok(Change {
                seq: r.get::<_, i64>(0)? as u64,
                kind: r.get(1)?,
                id: r.get(2)?,
                op: r.get(3)?,
                at: r.get::<_, i64>(4)? as u64,
                by: r.get(5)?,
            })
        })?;
        let changes: Vec<Change> = rows.collect::<rusqlite::Result<_>>()?;
        let seq = changes.last().map(|c| c.seq).unwrap_or(last_seq(&db)?.max(seq));
        Ok((changes, seq))
    }

    // ---- agents and the access log ----

    pub fn agent_add(&self, agent_id: &str, name: &str, grants: &[Grant]) -> Result<()> {
        self.db().execute(
            "INSERT INTO agents_info (agent_id, name, grants, created_at) VALUES (?1, ?2, ?3, ?4)",
            params![agent_id, name, serde_json::to_string(grants)?, now() as i64],
        )?;
        Ok(())
    }

    pub fn agent(&self, agent_id: &str) -> Result<Option<AgentInfo>> {
        Ok(self.agents()?.into_iter().find(|a| a.agent_id == agent_id))
    }

    pub fn agents(&self) -> Result<Vec<AgentInfo>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT agent_id, name, grants, created_at, revoked FROM agents_info ORDER BY created_at")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (agent_id, name, grants, created_at, revoked) = row?;
            out.push(AgentInfo {
                agent_id,
                name,
                grants: serde_json::from_str(&grants)?,
                created_at: created_at as u64,
                revoked: revoked != 0,
            });
        }
        Ok(out)
    }

    pub fn agent_revoke(&self, agent_id: &str) -> Result<bool> {
        Ok(self.db().execute("UPDATE agents_info SET revoked = 1 WHERE agent_id = ?1", [agent_id])? > 0)
    }

    pub fn log_access(&self, agent_id: &str, agent: &str, tool: &str, detail: &str, ok: bool) -> Result<()> {
        self.db().execute(
            "INSERT INTO access_log (at, agent_id, agent, tool, detail, ok) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![now() as i64, agent_id, agent, tool, detail, ok as i64],
        )?;
        Ok(())
    }

    pub fn access_log(&self, limit: usize) -> Result<Vec<AccessEntry>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT at, agent, tool, detail, ok FROM access_log ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(AccessEntry {
                at: r.get::<_, i64>(0)? as u64,
                agent: r.get(1)?,
                tool: r.get(2)?,
                detail: r.get(3)?,
                ok: r.get::<_, i64>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

fn view_vv(view: &NoteView) -> Result<Vec<u8>> {
    unb64(&view.summary.vv).map_err(|e| anyhow!(e))
}

fn last_seq(db: &Connection) -> Result<u64> {
    Ok(db.query_row("SELECT coalesce(max(seq), 0) FROM changes", [], |r| r.get::<_, i64>(0))? as u64)
}
