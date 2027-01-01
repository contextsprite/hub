//! One person's encrypted database (or the household's): notes as Loro
//! documents, the change feed, full-text search and the access log.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, params};
use sprite_notes::{Edit, NewBlock, Note, Place};
use sprite_proto::{AccessEntry, AgentInfo, Change, Grant, NoteSummary, Notice, WfRun, WorkflowInfo, b64, new_id, unb64};

use crate::now;

/// Types a person can always write themselves, with no source connected.
pub const OWN_TYPES: [&str; 6] = ["note", "task", "list_item", "reminder", "chore", "goal"];
/// The notes Sprite keeps for itself and the person can read and correct
/// (see `memory`). Not one of the types above: no assistant is given it.
pub const MEMORY: &str = "memory";
/// Of those, the ones whose coming due, and whose changes, are events
/// a workflow can start from.
pub const OWN_EVENTS: [&str; 4] = ["reminder", "chore", "task", "goal"];

/// Plugins whose items stay on the box, by id. What their sources bring
/// in is given to the person's own app by `source_items` and to nothing
/// else, kind by kind, until the person shares that kind of that source
/// (`source_share`). Every other way of reading items here passes the
/// rest over, whoever asks: so no model, no assistant and no workflow
/// reads it. It is a list in the box and not a word in a manifest, so
/// that no plugin's update can take itself off it.
pub const HOME_ONLY: [&str; 1] = ["health"];

/// For a query over `items` (or anything with a `source` and a `type`):
/// leaves out what the person did not share of those plugins. `of` is the
/// table's name in the query with its dot, or empty.
fn open_only(of: &str) -> String {
    let home = HOME_ONLY.map(|id| format!("'{id}'")).join(", ");
    format!(
        "({of}source NOT IN (SELECT id FROM sources WHERE connector IN ({home}))
          OR {of}source || ':' || {of}type IN (SELECT source || ':' || kind FROM shared_kinds))"
    )
}

/// How many earlier versions of one item are kept, and for how long.
const VERSIONS: i64 = 40;
const VERSIONS_SECS: i64 = 400 * 86_400;
/// Kinds that are remembered when their source drops them. Of any other
/// kind nothing stays: a mail deleted or a place forgotten is gone.
const REMEMBERED: [&str; 3] = ["event", "bill", "parcel"];
/// Kinds of which no earlier version is kept: each is a moment by itself.
const UNVERSIONED: [&str; 1] = ["location"];

/// What an item was before a source changed it or dropped it.
#[derive(Debug, Clone, PartialEq)]
pub struct Earlier {
    pub item: String,
    /// When it happened, as it stood then.
    pub at: u64,
    pub title: String,
    /// The fields that changed, as they were; null for one it did not
    /// have. For an item that was dropped, all its fields.
    pub was: serde_json::Map<String, serde_json::Value>,
    /// When the box learnt that it was no longer so.
    pub until: u64,
    /// The source dropped it, rather than changing it.
    pub gone: bool,
}

/// Something the box told the person of its own accord.
#[derive(Debug, Clone, PartialEq)]
pub struct Told {
    pub at: u64,
    pub title: String,
    /// `useful`, `later`, `less`, or empty.
    pub answer: String,
    /// They wrote back in its thread.
    pub replied: bool,
}

/// The notices whose usefulness the person can judge: what the box or a
/// workflow told them unasked, and not a question that wants an answer.
const JUDGED: &str = "((by LIKE 'chat:%' OR by LIKE 'workflow:%') AND choices = '')";

/// One stored item: `(type, title, occurred_at, source id, payload)`.
pub type ItemRow = (String, String, u64, String, String);

/// One kind of item brought in by sources: `(type, count, latest titles)`.
pub type NewsKind = (String, u64, Vec<String>);

/// Attachments and metadata kept alongside a chat answer.
#[derive(Default)]
pub struct ChatExtras<'a> {
    pub steps: &'a [String],
    pub waits: &'a [sprite_proto::ChatWait],
    pub cards: &'a [sprite_proto::ChatCard],
    pub files: &'a [sprite_proto::ChatFile],
}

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

-- What an item was before its source changed or dropped it: `was` holds
-- the fields that differ, as they were (null: not there).
CREATE TABLE IF NOT EXISTS item_versions (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, item TEXT NOT NULL, source TEXT NOT NULL, type TEXT NOT NULL,
  occurred_at INTEGER NOT NULL, title TEXT NOT NULL, was TEXT NOT NULL,
  known_from INTEGER NOT NULL, known_until INTEGER NOT NULL, gone INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS item_versions_item ON item_versions (item, seq);
CREATE INDEX IF NOT EXISTS item_versions_until ON item_versions (known_until);

-- Of the sources whose items stay on the box: the kinds the person shares.
CREATE TABLE IF NOT EXISTS shared_kinds (source TEXT NOT NULL, kind TEXT NOT NULL, PRIMARY KEY (source, kind));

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

-- Derived: full-text search over connectors' items.
CREATE VIRTUAL TABLE IF NOT EXISTS items_fts USING fts5 (id UNINDEXED, title, body, tokenize = 'unicode61 remove_diacritics 2');
CREATE INDEX IF NOT EXISTS items_type ON items (type, deleted, occurred_at);

-- The sources this person connected. Settings hold the connector's
-- secrets, such as an app password; they never leave this database.
CREATE TABLE IF NOT EXISTS sources (
  id TEXT PRIMARY KEY, connector TEXT NOT NULL, name TEXT NOT NULL, settings TEXT NOT NULL,
  paused INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
  last_ok INTEGER NOT NULL DEFAULT 0, error TEXT NOT NULL DEFAULT '', room TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS source_state (source_id TEXT NOT NULL, k TEXT NOT NULL, v TEXT NOT NULL, PRIMARY KEY (source_id, k));
CREATE TABLE IF NOT EXISTS source_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT, source_id TEXT NOT NULL, at INTEGER NOT NULL, level TEXT NOT NULL, text TEXT NOT NULL
);

-- Things an agent asked to do that wait for the person's answer.
CREATE TABLE IF NOT EXISTS approvals (
  id TEXT PRIMARY KEY, source_id TEXT NOT NULL, action TEXT NOT NULL, input TEXT NOT NULL,
  asked_by TEXT NOT NULL, asked_at INTEGER NOT NULL, state TEXT NOT NULL,
  result TEXT NOT NULL DEFAULT '', answered_at INTEGER NOT NULL DEFAULT 0
);

-- Workflows this person set up, and each run of one. A run's steps and
-- the item that started it are JSON.
CREATE TABLE IF NOT EXISTS workflows (
  id TEXT PRIMARY KEY, def TEXT NOT NULL, enabled INTEGER NOT NULL DEFAULT 1, created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS workflow_runs (
  id TEXT PRIMARY KEY, workflow_id TEXT NOT NULL, started_at INTEGER NOT NULL,
  ended_at INTEGER NOT NULL DEFAULT 0, wake_at INTEGER NOT NULL DEFAULT 0, run TEXT NOT NULL, context TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS workflow_runs_of ON workflow_runs (workflow_id, started_at);

-- What the box told this person.
CREATE TABLE IF NOT EXISTS notices (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, title TEXT NOT NULL, text TEXT NOT NULL, by TEXT NOT NULL
);

-- What workflows show on the dashboard: one card a workflow.
CREATE TABLE IF NOT EXISTS cards (workflow_id TEXT PRIMARY KEY, at INTEGER NOT NULL, until INTEGER NOT NULL, body TEXT NOT NULL);

-- Tables the person asked their box to keep: a kind of record with
-- named columns. `columns` is JSON: [{name, type}].
CREATE TABLE IF NOT EXISTS tables (
  kind TEXT PRIMARY KEY, about TEXT NOT NULL DEFAULT '', columns TEXT NOT NULL DEFAULT '[]',
  created_at INTEGER NOT NULL, by TEXT NOT NULL DEFAULT ''
);

-- The conversation between this person and their box. `extra` is JSON:
-- the tools an answer used and what waits for the person because of it.
CREATE TABLE IF NOT EXISTS chat (
  seq INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, who TEXT NOT NULL, text TEXT NOT NULL,
  state TEXT NOT NULL DEFAULT '', extra TEXT NOT NULL DEFAULT '{}'
);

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

/// How long a picture a plugin took for a notice is kept.
const PASSING_SECS: i64 = 7 * 86_400;
const PASSING_GO: &str = "DELETE FROM files WHERE seq = -2 AND at < ?1";

#[derive(Debug, Clone)]
pub struct SourceRow {
    pub id: String,
    pub connector: String,
    pub name: String,
    /// JSON object of the connector's settings, secrets included.
    pub settings: String,
    pub paused: bool,
    pub created_at: u64,
    pub last_ok: u64,
    pub error: String,
    pub items: u64,
    /// JSON of the room the person allowed it; empty for the usual.
    pub room: String,
}

#[derive(Debug, Clone)]
pub struct ApprovalRow {
    pub id: String,
    pub source_id: String,
    pub action: String,
    pub input: String,
    pub asked_by: String,
    pub asked_at: u64,
    /// waiting, approved (being carried out), done, failed, declined.
    pub state: String,
    pub result: String,
    pub answered_at: u64,
}

/// Who made a workflow that the person did not make themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Made<'a> {
    /// `assistant`, `sprite`, `plugin` or `builtin`.
    pub by: &'a str,
    /// The assistant's name, or the plugin's id.
    pub name: &'a str,
    /// For Sprite's own: why, in one line.
    pub reason: &'a str,
    /// For Sprite's own: the suggestion it came from, and its title.
    pub suggestion: &'a str,
    pub suggestion_title: &'a str,
    /// The box's own model wrote it: one of its own it may rewrite.
    pub own: bool,
    /// The person told Sprite to do just this, once.
    pub ordered: bool,
}

impl<'a> Made<'a> {
    pub fn assistant(name: &'a str) -> Self {
        Made {
            by: "assistant",
            name,
            ..Made::default()
        }
    }
}

/// Who may have made a workflow.
pub const MAKERS: [&str; 5] = ["person", "assistant", "sprite", "plugin", "builtin"];

/// Who made a workflow, in words.
pub fn maker_words(made_by: &str, name: &str) -> String {
    match made_by {
        "assistant" if name.is_empty() => "an assistant".into(),
        "assistant" => format!("the assistant {name}"),
        "sprite" => "Sprite by itself".into(),
        "plugin" => format!("the plugin {name}"),
        "builtin" => "built in".into(),
        _ => "you".into(),
    }
}

/// Something a round suggested it could do for the person.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Suggestion {
    pub id: String,
    pub at: u64,
    pub title: String,
    pub text: String,
    /// The workflow that would do it, as JSON; empty: none.
    pub def: String,
    /// Empty until the person answers; then `yes` or `no`.
    pub answer: String,
    pub answered_at: u64,
}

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

/// The source that records kept by workflows are filed under.
pub const RECORDS: &str = "records";

/// A conversation nothing was said in for this long is archived.
const QUIET_SECS: u64 = 30 * 86_400;

/// The first conversation, which had no row of its own before there were
/// others beside it, is one among them.
const FIRST_THREAD: &str = "INSERT OR IGNORE INTO threads (id, title, created_at, by) VALUES ('', 'Earlier with Sprite', ?1, 'you')";

/// The most rows one question in SQL gets back.
pub const MOST_ROWS: usize = 200;

/// A column of a table the person asked for. `kind` is `text`, `number`
/// or `date`; empty when it was never said.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TableColumn {
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: String,
}

#[derive(Debug, Clone)]
pub struct TableInfo {
    pub kind: String,
    pub about: String,
    pub columns: Vec<TableColumn>,
    pub rows: u64,
}

/// What a question in SQL gave.
#[derive(Debug, Clone)]
pub struct SqlAnswer {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    /// There were more rows than came back.
    pub more: bool,
}

/// An email address as contacts are looked up by it.
fn email_way(email: &str) -> String {
    let email = email.trim().to_lowercase();
    if email.contains('@') { format!("e:{email}") } else { String::new() }
}

/// A phone number as contacts are looked up by it: its last nine digits,
/// so +31 6 1234 5678 and 06 12345678 are the same.
fn phone_way(phone: &str) -> String {
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();
    if digits.len() < 7 {
        return String::new();
    }
    format!("p:{}", &digits[digits.len().saturating_sub(9)..])
}

/// A name that can stand in SQL as it is: a table's or a column's.
pub fn column_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

/// The fields of `old` that are not the same in `new`, as they were.
fn differs(old: &str, new: &str) -> serde_json::Map<String, serde_json::Value> {
    let fields = |raw: &str| serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(raw).unwrap_or_default();
    let (old, new) = (fields(old), fields(new));
    let mut was: serde_json::Map<_, _> = old
        .iter()
        .filter(|(k, v)| new.get(*k) != Some(v))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    was.extend(new.keys().filter(|k| !old.contains_key(*k)).map(|k| (k.clone(), serde_json::Value::Null)));
    was
}

/// Keep what an item was. Nothing of a `HOME_ONLY` source is kept twice.
#[allow(clippy::too_many_arguments)]
fn version_keep(
    db: &Connection,
    id: &str,
    source: &str,
    kind: &str,
    at: i64,
    title: &str,
    was: &serde_json::Map<String, serde_json::Value>,
    since: i64,
    now: i64,
    gone: bool,
) -> Result<()> {
    let kept = db.execute(
        "INSERT INTO item_versions (item, source, type, occurred_at, title, was, known_from, known_until, gone)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9
         WHERE NOT EXISTS (SELECT 1 FROM sources WHERE id = ?2 AND connector IN (SELECT value FROM json_each(?10)))",
        params![
            id,
            source,
            kind,
            at,
            title,
            serde_json::to_string(was)?,
            since,
            now,
            gone,
            serde_json::to_string(&HOME_ONLY)?
        ],
    )?;
    if kept > 0 {
        db.execute(
            "DELETE FROM item_versions WHERE item = ?1 AND seq NOT IN (SELECT seq FROM item_versions WHERE item = ?1 ORDER BY seq DESC LIMIT ?2)",
            params![id, VERSIONS],
        )?;
        db.execute("DELETE FROM item_versions WHERE known_until < ?1", [now - VERSIONS_SECS])?;
    }
    Ok(())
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
        crate::browser::migrate(&conn)?;
        // Stores made before items had a title.
        if conn.prepare("SELECT title FROM items LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE items ADD COLUMN title TEXT NOT NULL DEFAULT ''")?;
        }
        // Stores made before a plugin could ask for more room.
        if conn.prepare("SELECT map FROM notices LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE notices ADD COLUMN map TEXT NOT NULL DEFAULT '';")?;
        }
        // Stores made before a notice could carry a picture.
        if conn.prepare("SELECT picture FROM notices LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE notices ADD COLUMN picture TEXT NOT NULL DEFAULT '';")?;
        }
        // Stores made before a notice could be done with.
        if conn.prepare("SELECT done FROM notices LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE notices ADD COLUMN done INTEGER NOT NULL DEFAULT 0;")?;
        }
        // Stores made before a notice could be answered with how useful it was.
        if conn.prepare("SELECT answer FROM notices LIMIT 0").is_err() {
            conn.execute_batch(
                "ALTER TABLE notices ADD COLUMN answer TEXT NOT NULL DEFAULT '';
                 ALTER TABLE notices ADD COLUMN back_at INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        if conn.prepare("SELECT room FROM sources LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE sources ADD COLUMN room TEXT NOT NULL DEFAULT ''")?;
        }
        // Stores made before assistants could write workflows.
        if conn.prepare("SELECT waiting FROM workflows LIMIT 0").is_err() {
            conn.execute_batch(
                "ALTER TABLE workflows ADD COLUMN written_by TEXT NOT NULL DEFAULT '';
                 ALTER TABLE workflows ADD COLUMN waiting INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE workflows ADD COLUMN replaces TEXT NOT NULL DEFAULT '';",
            )?;
        }
        // Stores made before a workflow said who made it. The rule for
        // the workflows already there: one with no assistant's name was
        // made by the person; one with a name by that assistant. The box
        // never installed one of its own, so none is built in. None is
        // marked reviewed: what an assistant made shows once for review.
        if conn.prepare("SELECT made_by FROM workflows LIMIT 0").is_err() {
            conn.execute_batch(
                "ALTER TABLE workflows ADD COLUMN made_by TEXT NOT NULL DEFAULT '';
                 ALTER TABLE workflows ADD COLUMN reason TEXT NOT NULL DEFAULT '';
                 ALTER TABLE workflows ADD COLUMN suggestion TEXT NOT NULL DEFAULT '';
                 ALTER TABLE workflows ADD COLUMN suggestion_title TEXT NOT NULL DEFAULT '';
                 ALTER TABLE workflows ADD COLUMN by_itself INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE workflows ADD COLUMN reviewed_at INTEGER NOT NULL DEFAULT 0;
                 UPDATE workflows SET made_by = CASE WHEN written_by = '' THEN 'person' ELSE 'assistant' END;",
            )?;
        }
        // Stores made before the log kept what was sent.
        if conn.prepare("SELECT sent FROM access_log LIMIT 0").is_err() {
            conn.execute_batch(
                "ALTER TABLE access_log ADD COLUMN gave TEXT NOT NULL DEFAULT '[]';
                 ALTER TABLE access_log ADD COLUMN bytes INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE access_log ADD COLUMN sent TEXT NOT NULL DEFAULT '';",
            )?;
        }
        // Stores made before workflows were statecharts: those workflows
        // cannot be read any more, and their runs go with them.
        if conn.prepare("SELECT version FROM workflows LIMIT 0").is_err() {
            conn.execute_batch(
                "DELETE FROM workflow_runs; DELETE FROM workflows;
                 ALTER TABLE workflows ADD COLUMN version INTEGER NOT NULL DEFAULT 1;
                 ALTER TABLE notices ADD COLUMN run TEXT NOT NULL DEFAULT '';
                 ALTER TABLE notices ADD COLUMN choices TEXT NOT NULL DEFAULT '';
                 CREATE TABLE IF NOT EXISTS workflow_versions (
                   id TEXT NOT NULL, version INTEGER NOT NULL, def TEXT NOT NULL, PRIMARY KEY (id, version));",
            )?;
        }
        // Stores made before a question could be about several things.
        if conn.prepare("SELECT picks FROM notices LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE notices ADD COLUMN picks TEXT NOT NULL DEFAULT '';")?;
        }
        // Stores made before conversations had threads.
        if conn.prepare("SELECT thread FROM chat LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE chat ADD COLUMN thread TEXT NOT NULL DEFAULT '';")?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS chat_thread ON chat(thread, seq);
             CREATE TABLE IF NOT EXISTS threads (
               id TEXT PRIMARY KEY, title TEXT NOT NULL, created_at INTEGER NOT NULL,
               by TEXT NOT NULL, seen INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS chat_notes (
               thread TEXT PRIMARY KEY, upto INTEGER NOT NULL, words TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS answered (
               id TEXT PRIMARY KEY, at INTEGER NOT NULL, line TEXT NOT NULL, word TEXT NOT NULL,
               said TEXT NOT NULL, undo INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS files (
               id TEXT PRIMARY KEY, at INTEGER NOT NULL, name TEXT NOT NULL, kind TEXT NOT NULL,
               size INTEGER NOT NULL, body BLOB NOT NULL, text TEXT NOT NULL, about TEXT NOT NULL,
               seq INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS decisions (
               id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, why TEXT NOT NULL,
               found TEXT NOT NULL, said TEXT NOT NULL, steps TEXT NOT NULL, thread TEXT NOT NULL,
               state TEXT NOT NULL, tokens INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS suggestions (
               id TEXT PRIMARY KEY, at INTEGER NOT NULL, title TEXT NOT NULL, text TEXT NOT NULL,
               def TEXT NOT NULL, answer TEXT NOT NULL DEFAULT '', answered_at INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS mind (
               id TEXT PRIMARY KEY, kind TEXT NOT NULL, at INTEGER NOT NULL, touched INTEGER NOT NULL,
               state TEXT NOT NULL DEFAULT '', kept TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS model_calls (
               id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, task TEXT NOT NULL, step TEXT NOT NULL,
               run TEXT NOT NULL, model TEXT NOT NULL, maker TEXT NOT NULL, tokens_in INTEGER NOT NULL,
               tokens_out INTEGER NOT NULL, cached INTEGER NOT NULL, took_ms INTEGER NOT NULL, stop TEXT NOT NULL,
               ok INTEGER NOT NULL, error TEXT NOT NULL, tools TEXT NOT NULL, again INTEGER NOT NULL,
               sent_chars INTEGER NOT NULL, answer TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS model_calls_task ON model_calls(task, id);
             CREATE TABLE IF NOT EXISTS model_use (
               day TEXT NOT NULL, task TEXT NOT NULL, step TEXT NOT NULL, model TEXT NOT NULL,
               calls INTEGER NOT NULL, failed INTEGER NOT NULL, tokens_in INTEGER NOT NULL,
               tokens_out INTEGER NOT NULL, cached INTEGER NOT NULL, took_ms INTEGER NOT NULL,
               PRIMARY KEY (day, task, step, model));
             CREATE TABLE IF NOT EXISTS problems (
               id INTEGER PRIMARY KEY AUTOINCREMENT, at INTEGER NOT NULL, place TEXT NOT NULL, about TEXT NOT NULL,
               experiments TEXT NOT NULL, kind TEXT NOT NULL, said TEXT NOT NULL, seen INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS graph_entity (
               id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, name TEXT NOT NULL, key TEXT NOT NULL UNIQUE);
             CREATE TABLE IF NOT EXISTS graph_link (
               entity INTEGER NOT NULL, item TEXT NOT NULL, kind TEXT NOT NULL, role TEXT NOT NULL, at INTEGER NOT NULL,
               PRIMARY KEY (entity, item, role));
             CREATE INDEX IF NOT EXISTS graph_link_item ON graph_link(item);
             CREATE TABLE IF NOT EXISTS graph_fact (
               id INTEGER PRIMARY KEY AUTOINCREMENT, subject INTEGER NOT NULL, relation TEXT NOT NULL, value TEXT NOT NULL, at INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS graph_note (subject INTEGER PRIMARY KEY, written TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS contacts (
               id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, org TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS contact_ways (way TEXT NOT NULL, contact INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS contact_way ON contact_ways(way);
             CREATE TABLE IF NOT EXISTS views (
               id TEXT PRIMARY KEY, title TEXT NOT NULL, about TEXT NOT NULL, queries TEXT NOT NULL,
               html TEXT NOT NULL, by TEXT NOT NULL, updated_at INTEGER NOT NULL);",
        )?;
        // Stores made before conversations could be archived.
        if conn.prepare("SELECT archived FROM threads LIMIT 0").is_err() {
            conn.execute_batch(
                "ALTER TABLE threads ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE threads ADD COLUMN back INTEGER NOT NULL DEFAULT 0;
                 ALTER TABLE threads ADD COLUMN card TEXT NOT NULL DEFAULT '';",
            )?;
            if conn.prepare("SELECT 1 FROM chat WHERE thread = '' LIMIT 1")?.exists([])? {
                conn.execute(FIRST_THREAD, [crate::now() as i64])?;
                // It was read where it was.
                conn.execute("UPDATE threads SET seen = (SELECT max(seq) FROM chat WHERE thread = '') WHERE id = ''", [])?;
            }
        }
        // And before they were given a name of their own.
        if conn.prepare("SELECT named FROM threads LIMIT 0").is_err() {
            conn.execute_batch("ALTER TABLE threads ADD COLUMN named INTEGER NOT NULL DEFAULT 0;")?;
        }
        for column in ["request TEXT", "images INTEGER", "truncated INTEGER", "counts TEXT", "lookup TEXT"] {
            let name = column.split_whitespace().next().unwrap();
            if !conn.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('model_calls') WHERE name=?)", [name], |r| {
                r.get::<_, bool>(0)
            })? {
                conn.execute(&format!("ALTER TABLE model_calls ADD COLUMN {column}"), [])?;
            }
        }
        // An answer the box was working on when it stopped will never come.
        conn.execute(
            "UPDATE chat SET state = 'failed', text = 'I was stopped before I could answer. Say it again?' WHERE state = 'thinking'",
            [],
        )?;
        conn.execute("INSERT OR IGNORE INTO meta (k, v) VALUES ('schema_version', ?1)", [SCHEMA_VERSION])?;
        Ok(Store { conn: Mutex::new(conn) })
    }

    pub(crate) fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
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

    pub fn device_names(&self) -> Result<std::collections::HashMap<String, String>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT device_id, name FROM devices_info")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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

    /// What the person keeps of one kind, not archived, newest first:
    /// id, title, text and its fields as JSON.
    pub fn notes_of(&self, kind: &str) -> Result<Vec<(String, String, String, String)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT id, title, body, fields FROM notes WHERE kind = ?1 AND archived = 0 ORDER BY updated_at DESC, id LIMIT 500")?;
        let rows = stmt.query_map([kind], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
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
        if !OWN_TYPES.contains(&kind) && kind != MEMORY {
            bail!("unknown type {kind}");
        }
        let mut db = self.db();
        let tx = db.transaction()?;
        let existing = Self::load(&tx, id)?;
        let (note, summary) = match existing {
            Some(view) => {
                let ours = view.note.version_vector();
                let changed = view.note.merge(updates)?;
                // Sprite rewrites its own notes: what the person changed in
                // one meanwhile, away from the box, is put back.
                if view.summary.kind == MEMORY && !updates.is_empty() && !have.is_empty() {
                    let lost = view.note.lost(&ours, have)?;
                    let edits: Vec<Edit> = lost
                        .into_iter()
                        .map(|b| Edit::InsertBlock {
                            place: Place::End,
                            block: NewBlock {
                                kind: b.kind,
                                level: b.level,
                                checked: b.checked,
                                text: b.text,
                            },
                        })
                        .collect();
                    if !edits.is_empty() {
                        view.note.apply_at(&view.note.version(), by, &edits)?;
                    }
                }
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
        if !OWN_TYPES.contains(&kind) && kind != MEMORY {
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

    // ---- connectors' items ----

    /// Write one item from a source. Writing the same content again changes
    /// nothing. Returns the item's id when it was new or different.
    #[allow(clippy::too_many_arguments)]
    pub fn item_put(
        &self,
        source: &str,
        account: &str,
        kind: &str,
        external_id: &str,
        at: u64,
        title: &str,
        text: &str,
        payload: &str,
    ) -> Result<Option<String>> {
        use sha2::Digest;
        let id = format!("{kind}_{}", &hex::encode(sha2::Sha256::digest(format!("{source}\n{external_id}")))[..20]);
        let hash = hex::encode(sha2::Sha256::digest(format!("{at}\n{title}\n{text}\n{payload}")));
        let mut db = self.db();
        let tx = db.transaction()?;
        let old: Option<(String, i64, String, String, i64)> = tx
            .query_row(
                "SELECT hash, coalesce(occurred_at, 0), title, payload, ingested_at FROM items WHERE id = ?1 AND deleted = 0",
                [&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        if old.as_ref().is_some_and(|(was, ..)| *was == hash) {
            return Ok(None);
        }
        let now = crate::now() as i64;
        if let Some((_, old_at, old_title, old_payload, since)) = &old
            && !UNVERSIONED.contains(&kind)
        {
            let was = differs(old_payload, payload);
            // What only a search sees changed: there is nothing to look back on.
            if *old_at != at as i64 || old_title != title || !was.is_empty() {
                version_keep(&tx, &id, source, kind, *old_at, old_title, &was, *since, now, false)?;
            }
        }
        tx.execute(
            "INSERT INTO items (id, source, account, external_id, type, occurred_at, payload, schema_version, ingested_at, hash, title, deleted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?9, ?10, 0)
             ON CONFLICT (id) DO UPDATE SET occurred_at = ?6, payload = ?7, ingested_at = ?8, hash = ?9, title = ?10, deleted = 0",
            rusqlite::params![id, source, account, external_id, kind, at as i64, payload, now, hash, title],
        )?;
        tx.execute("DELETE FROM items_fts WHERE id = ?1", [&id])?;
        tx.execute("INSERT INTO items_fts (id, title, body) VALUES (?1, ?2, ?3)", [&id, title, text])?;
        tx.execute(
            "INSERT INTO changes (type, id, op, at, by) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![kind, id, if old.is_some() { "update" } else { "create" }, now, format!("source:{source}")],
        )?;
        tx.commit()?;
        Ok(Some(id))
    }

    /// Search connectors' items, newest first. All words must match.
    /// A source's items of one type, latest first: (external id, when, title, fields).
    pub fn source_items(&self, source: &str, kind: &str, limit: usize) -> Result<Vec<(String, u64, String, String)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT external_id, occurred_at, title, payload FROM items WHERE source = ?1 AND type = ?2 AND deleted = 0 ORDER BY occurred_at DESC, ingested_at DESC LIMIT ?3")?;
        let rows = stmt.query_map(rusqlite::params![source, kind, limit as i64], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get(2)?, r.get(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Drop a source's items of one type whose external ids are not listed.
    pub fn items_keep(&self, source: &str, kind: &str, ids: &[String]) -> Result<usize> {
        let keep: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut db = self.db();
        let tx = db.transaction()?;
        let gone: Vec<String> = {
            let mut stmt = tx.prepare("SELECT id, external_id FROM items WHERE source = ?1 AND type = ?2 AND deleted = 0")?;
            let rows = stmt.query_map([source, kind], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            rows.filter_map(|r| r.ok())
                .filter(|(_, ext)| !keep.contains(ext.as_str()))
                .map(|(id, _)| id)
                .collect()
        };
        let now = crate::now() as i64;
        for id in &gone {
            if REMEMBERED.contains(&kind) {
                let (at, title, payload, since): (i64, String, String, i64) = tx.query_row(
                    "SELECT coalesce(occurred_at, 0), title, payload, ingested_at FROM items WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?;
                let was = serde_json::from_str(&payload).unwrap_or_default();
                version_keep(&tx, id, source, kind, at, &title, &was, since, now, true)?;
            } else {
                tx.execute("DELETE FROM item_versions WHERE item = ?1", [id])?;
            }
            tx.execute(
                "INSERT INTO changes (type, id, op, at, by) VALUES (?1, ?2, 'delete', ?3, 'source')",
                rusqlite::params![kind, id, now],
            )?;
            tx.execute("DELETE FROM items_fts WHERE id = ?1", [id])?;
            tx.execute("DELETE FROM items WHERE id = ?1", [id])?;
        }
        tx.commit()?;
        Ok(gone.len())
    }

    /// Which kinds of a source of `HOME_ONLY` the person shares.
    pub fn source_shared(&self, id: &str) -> Result<Vec<String>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT kind FROM shared_kinds WHERE source = ?1 ORDER BY kind")?;
        let rows = stmt.query_map([id], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The person chooses what of such a source may be read by their
    /// models, and by the assistants and workflows they let: these kinds
    /// and no others, from now on.
    pub fn source_share(&self, id: &str, kinds: &[String]) -> Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM shared_kinds WHERE source = ?1", [id])?;
        for kind in kinds {
            tx.execute("INSERT OR IGNORE INTO shared_kinds (source, kind) VALUES (?1, ?2)", [id, kind.as_str()])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The sources a kind is not to be read from: those named, and those
    /// of `HOME_ONLY` that do not share it. For a query that cannot ask
    /// `sources` itself; to be called before the database is taken.
    fn closed(&self, kind: &str, without: &[String]) -> Result<Vec<String>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id FROM sources WHERE connector IN (SELECT value FROM json_each(?1))
             AND id NOT IN (SELECT source FROM shared_kinds WHERE kind = ?2)",
        )?;
        let rows = stmt.query_map(rusqlite::params![serde_json::to_string(&HOME_ONLY)?, kind], |r| r.get::<_, String>(0))?;
        let mut all: Vec<String> = rows.collect::<rusqlite::Result<_>>()?;
        all.extend(without.iter().cloned());
        Ok(all)
    }

    /// What an item was before, the latest first.
    pub fn item_earlier(&self, id: &str, limit: usize) -> Result<Vec<Earlier>> {
        self.earlier("item = ?1", id, limit, &[])
    }

    /// What items of a kind were before a source changed or dropped them,
    /// for what the box learnt after a moment; the latest first.
    pub fn earlier_since(&self, kind: &str, after: u64, limit: usize, without: &[String]) -> Result<Vec<Earlier>> {
        let kind = kind.replace('\'', "''");
        self.earlier(
            &format!("type = '{kind}' AND known_until > CAST(?1 AS INTEGER)"),
            &after.to_string(),
            limit,
            without,
        )
    }

    fn earlier(&self, of: &str, value: &str, limit: usize, without: &[String]) -> Result<Vec<Earlier>> {
        let open = open_only("");
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT item, occurred_at, title, was, known_until, gone FROM item_versions
             WHERE {of} AND source NOT IN (SELECT value FROM json_each(?2)) AND {open} ORDER BY seq DESC LIMIT ?3"
        ))?;
        let rows = stmt.query_map(rusqlite::params![value, serde_json::to_string(without)?, limit as i64], |r| {
            Ok(Earlier {
                item: r.get(0)?,
                at: r.get::<_, i64>(1)? as u64,
                title: r.get(2)?,
                was: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(),
                until: r.get::<_, i64>(4)? as u64,
                gone: r.get::<_, i64>(5)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Items dated from `since` up to, not including, `until` (0: no end).
    /// With an end the soonest come first; without, the latest.
    pub fn items_search(&self, query: &str, kinds: &[String], since: u64, until: u64, limit: usize) -> Result<Vec<SearchHit>> {
        self.items_search_without(query, kinds, since, until, limit, &[])
    }

    /// The same, without what the sources in `without` brought in.
    pub fn items_search_without(&self, query: &str, kinds: &[String], since: u64, until: u64, limit: usize, without: &[String]) -> Result<Vec<SearchHit>> {
        let open = open_only("i.");
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let db = self.db();
        let terms: Vec<String> = query.split_whitespace().map(|t| format!("\"{}\"*", t.replace('"', "\"\""))).collect();
        let marks = vec!["?"; kinds.len()].join(", ");
        let order = if until > 0 { "ASC" } else { "DESC" };
        let until = if until > 0 { until as i64 } else { i64::MAX };
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        let sql = if terms.is_empty() {
            format!(
                "SELECT i.id, i.type, i.title, substr(json_extract(i.payload, '$.text'), 1, 200), i.occurred_at FROM items i
                 WHERE i.deleted = 0 AND i.occurred_at >= ? AND i.occurred_at < ? AND i.type IN ({marks})
                 AND i.source NOT IN (SELECT value FROM json_each(?)) AND {open} ORDER BY i.occurred_at {order} LIMIT ?"
            )
        } else {
            values.push(Box::new(terms.join(" ")));
            format!(
                "SELECT i.id, i.type, i.title, snippet(items_fts, 2, '', '', ' … ', 30), i.occurred_at
                 FROM items_fts JOIN items i ON i.id = items_fts.id
                 WHERE items_fts MATCH ? AND i.deleted = 0 AND i.occurred_at >= ? AND i.occurred_at < ? AND i.type IN ({marks})
                 AND i.source NOT IN (SELECT value FROM json_each(?)) AND {open} ORDER BY i.occurred_at {order} LIMIT ?"
            )
        };
        values.push(Box::new(since as i64));
        values.push(Box::new(until));
        for kind in kinds {
            values.push(Box::new(kind.clone()));
        }
        values.push(Box::new(serde_json::to_string(without)?));
        values.push(Box::new(limit as i64));
        let mut stmt = db.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values.iter().map(|v| v.as_ref())), |r| {
            Ok(SearchHit {
                id: r.get(0)?,
                kind: r.get(1)?,
                title: r.get(2)?,
                snippet: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
                updated_at: r.get::<_, i64>(4)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Keep a record a workflow writes: an item of its own kind, known by
    /// its key. Writing the same key again adds to it: fields given
    /// replace what was there, the others stay. `at` and `title` are kept
    /// as they were when not given. True if the record is new; with
    /// `only_add`, a record that is not there yet is not made.
    pub fn record_put(
        &self,
        kind: &str,
        key: &str,
        at: Option<u64>,
        title: &str,
        fields: &serde_json::Map<String, serde_json::Value>,
        only_add: bool,
    ) -> Result<bool> {
        use sha2::Digest;
        let id = format!("{kind}_{}", &hex::encode(sha2::Sha256::digest(format!("{RECORDS}\n{key}")))[..20]);
        let old = self.item(&id)?;
        if only_add && old.is_none() {
            bail!("there is no such record to add to");
        }
        let (mut all, old_title, old_at) = match &old {
            Some((_, title, at, _, payload)) => (serde_json::from_str(payload).unwrap_or_default(), title.clone(), *at),
            None => (serde_json::Map::new(), String::new(), 0),
        };
        all.extend(fields.clone());
        all.insert("key".into(), key.into());
        let title = match (title.is_empty(), old_title.is_empty()) {
            (false, _) => title.to_string(),
            (true, false) => old_title,
            (true, true) => key.to_string(),
        };
        let text = all.values().filter_map(|v| v.as_str()).collect::<Vec<_>>().join(" ");
        self.item_put(
            RECORDS,
            "",
            kind,
            key,
            at.unwrap_or(old_at),
            &title,
            &text,
            &serde_json::Value::Object(all).to_string(),
        )?;
        Ok(old.is_none())
    }

    /// Take records of one kind out, by their keys: for rows that now
    /// come from a source of their own. Returns how many went.
    pub fn records_drop(&self, kind: &str, keys: &[String]) -> Result<usize> {
        use sha2::Digest;
        let mut db = self.db();
        let tx = db.transaction()?;
        let now = crate::now() as i64;
        let mut gone = 0;
        for key in keys {
            let id = format!("{kind}_{}", &hex::encode(sha2::Sha256::digest(format!("{RECORDS}\n{key}")))[..20]);
            if tx.execute("DELETE FROM items WHERE id = ?1 AND source = ?2", [&id, RECORDS])? > 0 {
                tx.execute("DELETE FROM items_fts WHERE id = ?1", [&id])?;
                tx.execute("DELETE FROM item_versions WHERE item = ?1", [&id])?;
                tx.execute(
                    "INSERT INTO changes (type, id, op, at, by) VALUES (?1, ?2, 'delete', ?3, 'source')",
                    rusqlite::params![kind, id, now],
                )?;
                gone += 1;
            }
        }
        tx.commit()?;
        Ok(gone)
    }

    /// The titles of the items of a kind whose own time lies between two moments.
    pub fn titles_between(&self, kind: &str, from: u64, to: u64) -> Result<Vec<String>> {
        let open = open_only("");
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT title FROM items WHERE type = ?1 AND deleted = 0 AND occurred_at >= ?2 AND occurred_at <= ?3 AND {open} LIMIT 200"
        ))?;
        let rows = stmt.query_map(rusqlite::params![kind, from as i64, to as i64], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The items of a kind whose own time lies in a window, the earliest
    /// first: title, time, fields.
    pub fn items_between(&self, kind: &str, from: u64, to: u64, limit: usize) -> Result<Vec<(String, u64, String)>> {
        self.items_between_without(kind, from, to, limit, &[])
    }

    /// The same, without what the sources in `without` brought in.
    pub fn items_between_without(&self, kind: &str, from: u64, to: u64, limit: usize, without: &[String]) -> Result<Vec<(String, u64, String)>> {
        let open = open_only("");
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT title, occurred_at, payload FROM items WHERE type = ?1 AND deleted = 0 AND occurred_at >= ?2 AND occurred_at < ?3
             AND source NOT IN (SELECT value FROM json_each(?5)) AND {open}
             ORDER BY occurred_at, ingested_at LIMIT ?4"
        ))?;
        let rows = stmt.query_map(
            rusqlite::params![
                kind,
                from.min(i64::MAX as u64) as i64,
                to.min(i64::MAX as u64) as i64,
                limit as i64,
                serde_json::to_string(without)?
            ],
            |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get(2)?)),
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The kinds of record kept, with how many of each.
    pub fn record_counts(&self) -> Result<Vec<(String, u64)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT type, COUNT(*) FROM items WHERE source = ?1 AND deleted = 0 GROUP BY type ORDER BY type")?;
        let rows = stmt.query_map([RECORDS], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One item: (type, title, when, source id, payload).
    pub fn item(&self, id: &str) -> Result<Option<ItemRow>> {
        let open = open_only("");
        Ok(self
            .db()
            .query_row(
                &format!("SELECT type, title, occurred_at, source, payload FROM items WHERE id = ?1 AND deleted = 0 AND {open}"),
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? as u64, r.get(3)?, r.get(4)?)),
            )
            .optional()?)
    }

    /// How many items of each type the sources brought in.
    pub fn item_counts(&self) -> Result<Vec<(String, u64)>> {
        self.item_counts_without(&[])
    }

    /// The same, without what the sources in `without` brought in.
    pub fn item_counts_without(&self, without: &[String]) -> Result<Vec<(String, u64)>> {
        let open = open_only("");
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT type, count(*) FROM items WHERE deleted = 0 AND source NOT IN (SELECT value FROM json_each(?1)) AND {open} GROUP BY type"
        ))?;
        let rows = stmt.query_map([serde_json::to_string(without)?], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- sources ----

    pub fn source_add(&self, id: &str, connector: &str, name: &str, settings: &str, room: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO sources (id, connector, name, settings, created_at, room) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![id, connector, name, settings, crate::now() as i64, room],
        )?;
        Ok(())
    }

    /// Set the room the person allows a source.
    pub fn source_room(&self, id: &str, room: &str) -> Result<bool> {
        Ok(self.db().execute("UPDATE sources SET room = ?2 WHERE id = ?1", [id, room])? > 0)
    }

    pub fn sources(&self) -> Result<Vec<SourceRow>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT s.id, s.connector, s.name, s.settings, s.paused, s.created_at, s.last_ok, s.error,
                    (SELECT count(*) FROM items i WHERE i.source = s.id AND i.deleted = 0), s.room
             FROM sources s ORDER BY s.created_at",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(SourceRow {
                id: r.get(0)?,
                connector: r.get(1)?,
                name: r.get(2)?,
                settings: r.get(3)?,
                paused: r.get::<_, i64>(4)? != 0,
                created_at: r.get::<_, i64>(5)? as u64,
                last_ok: r.get::<_, i64>(6)? as u64,
                error: r.get(7)?,
                items: r.get::<_, i64>(8)? as u64,
                room: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn source(&self, id: &str) -> Result<Option<SourceRow>> {
        Ok(self.sources()?.into_iter().find(|s| s.id == id))
    }

    pub fn source_pause(&self, id: &str, paused: bool) -> Result<bool> {
        Ok(self
            .db()
            .execute("UPDATE sources SET paused = ?2 WHERE id = ?1", rusqlite::params![id, paused as i64])?
            > 0)
    }

    /// Record that a source just worked, or what went wrong.
    pub fn source_status(&self, id: &str, error: &str) -> Result<()> {
        if error.is_empty() {
            self.db().execute(
                "UPDATE sources SET last_ok = ?2, error = '' WHERE id = ?1",
                rusqlite::params![id, crate::now() as i64],
            )?;
        } else {
            self.db().execute("UPDATE sources SET error = ?2 WHERE id = ?1", [id, error])?;
        }
        Ok(())
    }

    /// Remove a source and everything it brought in. Nothing else changes.
    pub fn source_remove(&self, id: &str) -> Result<bool> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let now = crate::now() as i64;
        tx.execute(
            "INSERT INTO changes (type, id, op, at, by) SELECT type, id, 'delete', ?2, 'person' FROM items WHERE source = ?1 AND deleted = 0",
            rusqlite::params![id, now],
        )?;
        tx.execute("DELETE FROM items_fts WHERE id IN (SELECT id FROM items WHERE source = ?1)", [id])?;
        tx.execute("DELETE FROM items WHERE source = ?1", [id])?;
        tx.execute("DELETE FROM item_versions WHERE source = ?1", [id])?;
        tx.execute("DELETE FROM shared_kinds WHERE source = ?1", [id])?;
        tx.execute("DELETE FROM source_state WHERE source_id = ?1", [id])?;
        tx.execute("DELETE FROM source_log WHERE source_id = ?1", [id])?;
        tx.execute("DELETE FROM approvals WHERE source_id = ?1 AND state = 'waiting'", [id])?;
        let removed = tx.execute("DELETE FROM sources WHERE id = ?1", [id])? > 0;
        tx.commit()?;
        Ok(removed)
    }

    pub fn source_state_get(&self, id: &str, key: &str) -> Option<String> {
        self.db()
            .query_row("SELECT v FROM source_state WHERE source_id = ?1 AND k = ?2", [id, key], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// The bytes a source keeps, leaving out what it keeps under `key`.
    pub fn source_state_size(&self, id: &str, but: &str) -> u64 {
        self.db()
            .query_row(
                "SELECT coalesce(sum(length(k) + length(CAST(v AS BLOB))), 0) FROM source_state WHERE source_id = ?1 AND k != ?2",
                [id, but],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64
    }

    pub fn source_state_set(&self, id: &str, key: &str, value: &str) {
        let _ = self.db().execute(
            "INSERT INTO source_state (source_id, k, v) VALUES (?1, ?2, ?3) ON CONFLICT (source_id, k) DO UPDATE SET v = ?3",
            [id, key, value],
        );
    }

    pub fn source_log(&self, id: &str, level: &str, text: &str) {
        let db = self.db();
        let _ = db.execute(
            "INSERT INTO source_log (source_id, at, level, text) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id, crate::now() as i64, level, text],
        );
        // Keep the last 200 lines per source.
        let _ = db.execute(
            "DELETE FROM source_log WHERE source_id = ?1 AND id <= (SELECT id FROM source_log WHERE source_id = ?1 ORDER BY id DESC LIMIT 1 OFFSET 200)",
            [id],
        );
    }

    /// The newest log lines of a source: (when, level, text).
    pub fn source_log_tail(&self, id: &str, limit: usize) -> Result<Vec<(u64, String, String)>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT at, level, text FROM source_log WHERE source_id = ?1 ORDER BY id DESC LIMIT ?2")?;
        let rows = stmt.query_map(rusqlite::params![id, limit as i64], |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- approvals ----

    pub fn approval_add(&self, id: &str, source_id: &str, action: &str, input: &str, asked_by: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO approvals (id, source_id, action, input, asked_by, asked_at, state) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'waiting')",
            rusqlite::params![id, source_id, action, input, asked_by, crate::now() as i64],
        )?;
        self.approval_changed(id, "create");
        Ok(())
    }

    /// Waiting first, then the most recently answered.
    pub fn approvals(&self, limit: usize) -> Result<Vec<ApprovalRow>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id, source_id, action, input, asked_by, asked_at, state, result, answered_at FROM approvals
             ORDER BY state = 'waiting' DESC, asked_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(ApprovalRow {
                id: r.get(0)?,
                source_id: r.get(1)?,
                action: r.get(2)?,
                input: r.get(3)?,
                asked_by: r.get(4)?,
                asked_at: r.get::<_, i64>(5)? as u64,
                state: r.get(6)?,
                result: r.get(7)?,
                answered_at: r.get::<_, i64>(8)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Put an approval on the change feed, so an open app hears of it at once.
    fn approval_changed(&self, id: &str, op: &str) {
        let _ = self.db().execute(
            "INSERT INTO changes (type, id, op, at, by) VALUES ('approval', ?1, ?2, ?3, 'box')",
            rusqlite::params![id, op, crate::now() as i64],
        );
    }

    pub fn approval(&self, id: &str) -> Result<Option<ApprovalRow>> {
        Ok(self.approvals(10_000)?.into_iter().find(|a| a.id == id))
    }

    /// Move an approval from one state to the next. False when it was not
    /// in `from`, so an answer is taken only once.
    pub fn approval_move(&self, id: &str, from: &str, to: &str, result: &str) -> Result<bool> {
        let n = self.db().execute(
            "UPDATE approvals SET state = ?3, result = ?4, answered_at = ?5 WHERE id = ?1 AND state = ?2",
            rusqlite::params![id, from, to, result, crate::now() as i64],
        )?;
        if n > 0 {
            self.approval_changed(id, "update");
        }
        Ok(n > 0)
    }

    // ---- tables and questions in SQL ----

    /// Keep a table's description, or add to it: columns named again
    /// take the new type, the others stay.
    pub fn table_define(&self, kind: &str, about: &str, columns: &[TableColumn], by: &str) -> Result<TableInfo> {
        let mut all = self.table(kind)?.map(|t| t.columns).unwrap_or_default();
        for column in columns {
            match all.iter_mut().find(|c| c.name == column.name) {
                Some(old) => old.kind = column.kind.clone(),
                None => all.push(column.clone()),
            }
        }
        self.db().execute(
            "INSERT INTO tables (kind, about, columns, created_at, by) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (kind) DO UPDATE SET columns = ?3, about = CASE WHEN ?2 = '' THEN about ELSE ?2 END",
            rusqlite::params![kind, about, serde_json::to_string(&all)?, crate::now() as i64, by],
        )?;
        self.changed("table", kind, "update");
        self.table(kind)?.ok_or_else(|| anyhow!("the table was not kept"))
    }

    pub fn table(&self, kind: &str) -> Result<Option<TableInfo>> {
        Ok(self.tables()?.into_iter().find(|t| t.kind == kind))
    }

    /// The tables the person asked for, with how many rows each has.
    pub fn tables(&self) -> Result<Vec<TableInfo>> {
        let db = self.db();
        let mut stmt =
            db.prepare("SELECT kind, about, columns, (SELECT count(*) FROM items WHERE type = tables.kind AND deleted = 0) FROM tables ORDER BY kind")?;
        let rows = stmt.query_map([], |r| {
            Ok(TableInfo {
                kind: r.get(0)?,
                about: r.get(1)?,
                columns: serde_json::from_str(&r.get::<_, String>(2)?).unwrap_or_default(),
                rows: r.get::<_, i64>(3)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The columns a kind of item can be asked about in SQL, besides
    /// `id`, `title` and `at`: those its table names, and the fields its
    /// latest items carry.
    pub fn kind_columns(&self, kind: &str) -> Result<Vec<TableColumn>> {
        self.kind_columns_without(kind, &[])
    }

    /// The same, without what the sources in `without` brought in.
    pub fn kind_columns_without(&self, kind: &str, without: &[String]) -> Result<Vec<TableColumn>> {
        let open = open_only("");
        let mut all = self.table(kind)?.map(|t| t.columns).unwrap_or_default();
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT DISTINCT f.key FROM (SELECT payload FROM items WHERE type = ?1 AND deleted = 0 AND source NOT IN (SELECT value FROM json_each(?2)) AND {open} ORDER BY ingested_at DESC LIMIT 200) i,
             json_each(i.payload) f WHERE f.type NOT IN ('object', 'array') ORDER BY f.key"
        ))?;
        let found = stmt.query_map(rusqlite::params![kind, serde_json::to_string(without)?], |r| r.get::<_, String>(0))?;
        for name in found.flatten().filter(|n| column_name(n) && !["id", "title", "at"].contains(&n.as_str())) {
            if !all.iter().any(|c| c.name == name) {
                all.push(TableColumn { name, kind: String::new() });
            }
        }
        Ok(all)
    }

    /// Answer a question asked in SQL. Each of `kinds` (kinds of item
    /// from sources and records) and `own` (kinds the person writes) is
    /// a table for the length of the question; nothing else in the store
    /// can be read, nothing can be written, and a question that takes
    /// too long is stopped. At most `MOST_ROWS` rows come back.
    pub fn ask_sql(&self, sql: &str, kinds: &[String], own: &[String]) -> Result<SqlAnswer> {
        self.ask_sql_without(sql, kinds, own, &[])
    }

    /// The same, where the rows the sources in `without` brought in are
    /// not there to be read.
    pub fn ask_sql_without(&self, sql: &str, kinds: &[String], own: &[String], without: &[String]) -> Result<SqlAnswer> {
        let mut views: Vec<(String, String)> = Vec::new();
        for kind in kinds.iter().filter(|k| column_name(k)) {
            // Written out, for the view may read no table but `items`.
            let closed = self.closed(kind, without)?;
            let not: String = closed.iter().map(|id| format!(" AND source <> '{}'", id.replace('\'', "''"))).collect();
            let mut select = "SELECT id, title, CASE WHEN occurred_at > 0 THEN datetime(occurred_at, 'unixepoch') END AS at".to_string();
            for column in self.kind_columns_without(kind, without)? {
                let field = format!("json_extract(payload, '$.\"{}\"')", column.name);
                select.push_str(&match column.kind.as_str() {
                    "number" => format!(", CAST({field} AS REAL) AS \"{}\"", column.name),
                    _ => format!(", {field} AS \"{}\"", column.name),
                });
            }
            views.push((kind.clone(), format!("{select} FROM items WHERE type = '{kind}' AND deleted = 0{not}")));
        }
        for kind in own.iter().filter(|k| column_name(k)) {
            views.push((
                kind.clone(),
                format!(
                    "SELECT id, title, body AS text, json_extract(fields, '$.status') AS status, json_extract(fields, '$.due_at') AS due_at, \
                     json_extract(fields, '$.list') AS list, datetime(created_at, 'unixepoch') AS created, datetime(updated_at, 'unixepoch') AS updated \
                     FROM notes WHERE kind = '{kind}' AND archived = 0"
                ),
            ));
        }
        let mut db = self.db();
        // A table of the store's own by that name would be hidden behind
        // the view for as long as it is there: such a kind gets none.
        let taken: Vec<String> = {
            let mut stmt = db.prepare("SELECT name FROM main.sqlite_master")?;
            stmt.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?
        };
        views.retain(|(name, _)| !taken.contains(name));
        let names: Vec<String> = views.iter().map(|(name, _)| name.clone()).collect();
        for (name, select) in &views {
            db.execute_batch(&format!("DROP VIEW IF EXISTS temp.\"{name}\"; CREATE TEMP VIEW \"{name}\" AS {select};"))?;
        }
        let allowed = names.clone();
        let real = taken;
        db.authorizer(Some(move |ctx: rusqlite::hooks::AuthContext<'_>| {
            use rusqlite::hooks::{AuthAction, Authorization};
            match ctx.action {
                AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
                AuthAction::Function { function_name } if !["load_extension", "sqlcipher_export", "fts3_tokenizer"].contains(&function_name) => {
                    Authorization::Allow
                }
                AuthAction::Read { table_name, .. } => {
                    let view = |name: &str| allowed.iter().any(|v| v == name);
                    // The store's own tables are read only through a view.
                    // A name that is no table of the store is one the
                    // question made for itself, such as a WITH.
                    let own = real.iter().any(|t| t == table_name) || table_name.starts_with("sqlite_") || table_name == "dbstat";
                    if view(table_name) || !own || (["items", "notes"].contains(&table_name) && ctx.accessor.is_some_and(view)) {
                        Authorization::Allow
                    } else {
                        Authorization::Deny
                    }
                }
                _ => Authorization::Deny,
            }
        }))?;
        let started = std::time::Instant::now();
        db.progress_handler(1000, Some(move || started.elapsed() > std::time::Duration::from_secs(3)))?;
        let answer = (|| -> Result<SqlAnswer> {
            let mut stmt = db.prepare(sql)?;
            if !stmt.readonly() {
                bail!("only a SELECT can be asked");
            }
            let columns: Vec<String> = stmt.column_names().map(|c| c.to_string()).collect();
            let mut rows = stmt.query([])?;
            let mut out = Vec::new();
            let mut more = false;
            while let Some(row) = rows.next()? {
                if out.len() == MOST_ROWS {
                    more = true;
                    break;
                }
                let mut cells = Vec::with_capacity(columns.len());
                for i in 0..columns.len() {
                    cells.push(match row.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => serde_json::Value::Null,
                        rusqlite::types::ValueRef::Integer(n) => n.into(),
                        rusqlite::types::ValueRef::Real(n) => serde_json::json!(n),
                        rusqlite::types::ValueRef::Text(t) => String::from_utf8_lossy(t).chars().take(500).collect::<String>().into(),
                        rusqlite::types::ValueRef::Blob(_) => "(not text)".into(),
                    });
                }
                out.push(cells);
            }
            Ok(SqlAnswer { columns, rows: out, more })
        })();
        let none: Option<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization> = None;
        db.authorizer(none)?;
        db.progress_handler(0, None::<fn() -> bool>)?;
        for name in &names {
            let _ = db.execute_batch(&format!("DROP VIEW IF EXISTS temp.\"{name}\";"));
        }
        answer.map_err(|e| match e.downcast_ref::<rusqlite::Error>() {
            Some(rusqlite::Error::SqliteFailure(code, _)) if code.code == rusqlite::ErrorCode::OperationInterrupted => {
                anyhow!("that took too long; ask for less at a time")
            }
            Some(rusqlite::Error::SqliteFailure(code, said)) if code.code == rusqlite::ErrorCode::AuthorizationForStatementDenied => {
                anyhow!(
                    "{}. Only SELECT over these tables can be asked: {}",
                    said.clone().unwrap_or_default(),
                    names.join(", ")
                )
            }
            _ => e,
        })
    }

    // ---- the conversation ----

    fn chat_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<sprite_proto::ChatMessage> {
        let extra: serde_json::Value = serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default();
        Ok(sprite_proto::ChatMessage {
            seq: r.get::<_, i64>(0)? as u64,
            at: r.get::<_, i64>(1)? as u64,
            from: r.get(2)?,
            text: r.get(3)?,
            state: r.get(4)?,
            steps: serde_json::from_value(extra["steps"].clone()).unwrap_or_default(),
            doing: extra["doing"].as_str().unwrap_or("").to_string(),
            waits: serde_json::from_value(extra["waits"].clone()).unwrap_or_default(),
            thread: r.get(6)?,
            files: serde_json::from_value(extra["files"].clone()).unwrap_or_default(),
            cards: serde_json::from_value(extra["cards"].clone()).unwrap_or_default(),
        })
    }

    /// Keep what the person said, in a thread ("" is the main
    /// conversation), with the files they handed over with it.
    pub fn chat_say(&self, thread: &str, text: &str, files: &[sprite_proto::ChatFile]) -> Result<sprite_proto::ChatMessage> {
        let said = self.chat_put(thread, "you", text, "")?;
        if files.is_empty() {
            return Ok(said);
        }
        {
            let db = self.db();
            db.execute(
                "UPDATE chat SET extra = ?2 WHERE seq = ?1",
                rusqlite::params![said.seq as i64, serde_json::json!({ "files": files }).to_string()],
            )?;
            for file in files {
                db.execute("UPDATE files SET seq = ?2 WHERE id = ?1", rusqlite::params![file.id, said.seq as i64])?;
            }
        }
        self.chat_one(said.seq)
    }

    // ---- files handed over in a conversation ----

    /// Keep a file: its bytes, the text the box read out of it (for a
    /// voice note, what the phone heard in it), and what the box made of
    /// it. Files that were sent but never said anything with go after a day.
    pub fn file_add(&self, name: &str, kind: &str, body: &[u8], text: &str, about: &str) -> Result<sprite_proto::ChatFile> {
        let id = sprite_proto::new_id("file");
        let now = crate::now() as i64;
        let db = self.db();
        db.execute("DELETE FROM files WHERE seq = 0 AND at < ?1", [now - 86_400])?;
        db.execute(PASSING_GO, [now - PASSING_SECS])?;
        db.execute(
            "INSERT INTO files (id, at, name, kind, size, body, text, about) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![id, now, name, kind, body.len() as i64, body, text, about],
        )?;
        Ok(sprite_proto::ChatFile {
            id,
            name: name.into(),
            kind: kind.into(),
            size: body.len() as u64,
            about: about.into(),
            heard: if kind == crate::files::VOICE { text.into() } else { String::new() },
        })
    }

    /// Keep a file that came with no message, such as one the browser
    /// downloaded: it is not cleared away after a day.
    pub fn file_keep(&self, id: &str) -> Result<()> {
        self.db().execute("UPDATE files SET seq = -1 WHERE id = ?1 AND seq = 0", [id])?;
        Ok(())
    }

    /// Keep a picture a plugin took for a notice, such as who rang: a
    /// week, and no longer.
    pub fn file_keep_a_week(&self, id: &str) -> Result<()> {
        self.db().execute("UPDATE files SET seq = -2 WHERE id = ?1 AND seq = 0", [id])?;
        Ok(())
    }

    pub fn file(&self, id: &str) -> Result<Option<sprite_proto::ChatFile>> {
        Ok(self
            .db()
            .query_row(
                "SELECT id, name, kind, size, about, CASE WHEN kind = ?2 THEN text ELSE '' END FROM files WHERE id = ?1",
                [id, crate::files::VOICE],
                |r| {
                    Ok(sprite_proto::ChatFile {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        kind: r.get(2)?,
                        size: r.get::<_, i64>(3)? as u64,
                        about: r.get(4)?,
                        heard: r.get(5)?,
                    })
                },
            )
            .optional()?)
    }

    /// The text the box read out of a file.
    pub fn file_text(&self, id: &str) -> Result<Option<String>> {
        Ok(self.db().query_row("SELECT text FROM files WHERE id = ?1", [id], |r| r.get(0)).optional()?)
    }

    /// A file's name, what it is and its bytes, as they were handed over.
    pub fn file_body(&self, id: &str) -> Result<Option<(String, String, Vec<u8>)>> {
        Ok(self
            .db()
            .query_row("SELECT name, kind, body FROM files WHERE id = ?1", [id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?)
    }

    /// Something the box says by itself, not in answer.
    pub fn chat_tell(&self, thread: &str, text: &str) -> Result<sprite_proto::ChatMessage> {
        self.chat_put(thread, "sprite", text, "")
    }

    fn chat_put(&self, thread: &str, who: &str, text: &str, state: &str) -> Result<sprite_proto::ChatMessage> {
        let seq = {
            let db = self.db();
            if thread.is_empty() {
                db.execute(FIRST_THREAD, [crate::now() as i64])?;
            }
            if who == "you" {
                db.execute("UPDATE threads SET archived = 0 WHERE id = ?1 AND archived = 1", [thread])?;
            }
            db.execute(
                "INSERT INTO chat (at, who, text, state, thread) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![crate::now() as i64, who, text, state, thread],
            )?;
            db.last_insert_rowid() as u64
        };
        self.changed("chat", &seq.to_string(), "create");
        self.chat_one(seq)
    }

    /// Start an answer in a thread, if the person said something there
    /// that has none yet and none is being worked on there: the place
    /// where the answer will go.
    pub fn chat_begin(&self, thread: &str) -> Result<Option<sprite_proto::ChatMessage>> {
        {
            let db = self.db();
            let last: Option<String> = db
                .query_row("SELECT who FROM chat WHERE thread = ?1 ORDER BY seq DESC LIMIT 1", [thread], |r| r.get(0))
                .optional()?;
            let thinking: i64 = db.query_row("SELECT count(*) FROM chat WHERE state = 'thinking' AND thread = ?1", [thread], |r| r.get(0))?;
            if thinking > 0 || last.is_none_or(|who| who != "you") {
                return Ok(None);
            }
        }
        Ok(Some(self.chat_put(thread, "sprite", "", "thinking")?))
    }

    /// The answer, or why there is none.
    pub fn chat_answer(&self, seq: u64, text: &str, state: &str, extras: &ChatExtras<'_>) -> Result<()> {
        let extra = serde_json::json!({
            "steps": extras.steps,
            "waits": extras.waits,
            "cards": extras.cards,
            "files": extras.files,
        })
        .to_string();
        let db = self.db();
        // One the person stopped meanwhile stays stopped.
        db.execute(
            "UPDATE chat SET text = ?2, state = ?3, extra = ?4, at = ?5 WHERE seq = ?1 AND state = 'thinking'",
            rusqlite::params![seq as i64, text, state, extra, crate::now() as i64],
        )?;
        // A file the answer brought goes with it, and goes when its conversation does.
        for file in extras.files {
            db.execute("UPDATE files SET seq = ?2 WHERE id = ?1", rusqlite::params![file.id, seq as i64])?;
        }
        drop(db);
        self.changed("chat", &seq.to_string(), "update");
        Ok(())
    }

    /// The person stops the answer being worked on in a conversation.
    /// Whether there was one.
    pub fn chat_stop(&self, thread: &str) -> Result<bool> {
        let stopped = self.db().execute(
            "UPDATE chat SET state = 'stopped', text = '', at = ?2 WHERE thread = ?1 AND state = 'thinking'",
            rusqlite::params![thread, crate::now() as i64],
        )?;
        if stopped > 0 {
            self.changed("chat", thread, "update");
        }
        Ok(stopped > 0)
    }

    /// Whether an answer is still being worked on.
    pub fn chat_thinking(&self, seq: u64) -> bool {
        self.db()
            .query_row("SELECT state = 'thinking' FROM chat WHERE seq = ?1", [seq as i64], |r| r.get(0))
            .unwrap_or(false)
    }

    /// Which tools the answer being worked on has used so far, and what
    /// the model says it is doing now.
    pub fn chat_steps(&self, seq: u64, steps: &[String], doing: &str) -> Result<()> {
        let extra = serde_json::json!({ "steps": steps, "waits": [], "doing": doing }).to_string();
        self.db().execute(
            "UPDATE chat SET extra = ?2 WHERE seq = ?1 AND state = 'thinking'",
            rusqlite::params![seq as i64, extra],
        )?;
        self.changed("chat", &seq.to_string(), "update");
        Ok(())
    }

    pub fn chat_one(&self, seq: u64) -> Result<sprite_proto::ChatMessage> {
        Ok(self.db().query_row(
            "SELECT seq, at, who, text, state, extra, thread FROM chat WHERE seq = ?1",
            [seq as i64],
            Self::chat_row,
        )?)
    }

    /// The latest messages of a thread before `before` (0: the very
    /// latest), oldest first.
    pub fn chat(&self, thread: &str, before: u64, limit: usize) -> Result<Vec<sprite_proto::ChatMessage>> {
        let db = self.db();
        let mut stmt =
            db.prepare("SELECT seq, at, who, text, state, extra, thread FROM chat WHERE thread = ?3 AND (?1 = 0 OR seq < ?1) ORDER BY seq DESC LIMIT ?2")?;
        let rows = stmt.query_map(rusqlite::params![before as i64, limit as i64, thread], Self::chat_row)?;
        let mut all: Vec<_> = rows.collect::<rusqlite::Result<_>>()?;
        all.reverse();
        Ok(all)
    }

    /// What was said in a thread after one message and before another
    /// (0: to the end), oldest first: all of it.
    pub fn chat_between(&self, thread: &str, after: u64, before: u64) -> Result<Vec<sprite_proto::ChatMessage>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT seq, at, who, text, state, extra, thread FROM chat
             WHERE thread = ?1 AND seq > ?2 AND (?3 = 0 OR seq < ?3) ORDER BY seq",
        )?;
        let rows = stmt.query_map(rusqlite::params![thread, after as i64, before as i64], Self::chat_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The notes the model keeps of the older part of a long thread, and
    /// the last message they cover (0: there are none).
    pub fn chat_notes(&self, thread: &str) -> Result<(u64, String)> {
        Ok(self
            .db()
            .query_row("SELECT upto, words FROM chat_notes WHERE thread = ?1", [thread], |r| {
                Ok((r.get::<_, i64>(0)? as u64, r.get(1)?))
            })
            .optional()?
            .unwrap_or_default())
    }

    /// Keep new notes of a thread, made from those that covered `was`.
    /// Whether they were kept: not when others were made meanwhile, or
    /// the thread is gone.
    pub fn chat_notes_put(&self, thread: &str, was: u64, upto: u64, words: &str) -> Result<bool> {
        let db = self.db();
        let now: Option<i64> = db
            .query_row("SELECT upto FROM chat_notes WHERE thread = ?1", [thread], |r| r.get(0))
            .optional()?;
        if now.unwrap_or(0) as u64 != was {
            return Ok(false);
        }
        let n = db.execute(
            "INSERT OR REPLACE INTO chat_notes (thread, upto, words)
             SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM chat WHERE seq = ?2 AND thread = ?1)",
            rusqlite::params![thread, upto as i64, words],
        )?;
        Ok(n > 0)
    }

    /// Forget a thread's conversation; a thread other than the main one
    /// goes with it.
    pub fn chat_clear(&self, thread: &str) -> Result<()> {
        {
            let db = self.db();
            db.execute("DELETE FROM files WHERE seq IN (SELECT seq FROM chat WHERE thread = ?1)", [thread])?;
            db.execute("DELETE FROM chat WHERE thread = ?1", [thread])?;
            db.execute("DELETE FROM chat_notes WHERE thread = ?1", [thread])?;
            db.execute("DELETE FROM threads WHERE id = ?1", [thread])?;
        }
        self.changed("chat", "", "delete");
        Ok(())
    }

    /// Open a thread of its own, started by the person (`you`) or by the
    /// box (`sprite`).
    pub fn thread_add(&self, title: &str, by: &str) -> Result<String> {
        let id = sprite_proto::new_id("thr");
        let title: String = title.trim().chars().take(80).collect();
        self.db().execute(
            "INSERT INTO threads (id, title, created_at, by) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![id, title, crate::now() as i64, by],
        )?;
        self.changed("chat", "", "create");
        Ok(id)
    }

    /// Open a thread that goes on on the card of one thing.
    pub fn thread_add_on(&self, title: &str, card: &str) -> Result<String> {
        let id = self.thread_add(title, "sprite")?;
        self.db().execute("UPDATE threads SET card = ?2 WHERE id = ?1", [&id, card])?;
        Ok(id)
    }

    /// The card a thread goes on on; empty: it is a conversation.
    pub fn thread_card(&self, id: &str) -> Result<String> {
        let card = self.db().query_row("SELECT card FROM threads WHERE id = ?1", [id], |r| r.get(0)).optional()?;
        Ok(card.unwrap_or_default())
    }

    /// Archive a thread or bring it back, or take it off its card.
    /// Whether there is such a thread.
    pub fn thread_set(&self, set: &sprite_proto::ThreadSet) -> Result<bool> {
        let n = self.db().execute(
            "UPDATE threads SET archived = coalesce(?2, archived), card = CASE WHEN ?3 THEN '' ELSE card END,
                    back = CASE WHEN ?2 = 0 THEN ?4 ELSE back END WHERE id = ?1",
            rusqlite::params![set.id, set.archived, set.conversation, crate::now() as i64],
        )?;
        if n > 0 {
            self.changed("chat", "", "update");
        }
        Ok(n > 0)
    }

    /// What goes on on the card of one thing.
    pub fn card_talk(&self, card: &str) -> Result<sprite_proto::CardTalk> {
        let last = self
            .db()
            .query_row(
                "SELECT t.id, c.who, c.text, c.state, c.at FROM threads t JOIN chat c ON c.thread = t.id
                 WHERE t.card = ?1 AND t.card <> '' ORDER BY t.rowid DESC, c.seq DESC LIMIT 1",
                [card],
                |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?)),
            )
            .optional()?;
        let Some((thread, who, text, state, at)) = last else {
            return Ok(Default::default());
        };
        let state = match (who.as_str(), state.as_str()) {
            ("you", _) | (_, "thinking") => "working",
            (_, "") => "answered",
            _ => "failed",
        };
        Ok(sprite_proto::CardTalk {
            thread,
            state: state.into(),
            text: if state == "working" { String::new() } else { text },
            at: at as u64,
        })
    }

    // ---- what the person answered ----

    /// Keep what the person answered or put away, the latest word on
    /// each thing, for a month.
    pub fn answered_add(&self, id: &str, line: &str, word: &str, said: &str, undo: bool) -> Result<()> {
        let now = crate::now() as i64;
        let db = self.db();
        db.execute("DELETE FROM answered WHERE at < ?1", [now - 30 * 86_400])?;
        db.execute(
            "INSERT OR REPLACE INTO answered (id, at, line, word, said, undo) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![id, now, line, word, said, undo],
        )?;
        Ok(())
    }

    /// What the person answered since a moment, the latest first.
    pub fn answered(&self, since: u64) -> Result<Vec<sprite_proto::DoneThing>> {
        let all: Vec<sprite_proto::DoneThing> = {
            let db = self.db();
            let mut stmt = db.prepare("SELECT id, at, line, word, said, undo FROM answered WHERE at >= ?1 ORDER BY at DESC, rowid DESC")?;
            let rows = stmt.query_map([since as i64], |r| {
                Ok(sprite_proto::DoneThing {
                    id: r.get(0)?,
                    at: r.get::<_, i64>(1)? as u64,
                    line: r.get(2)?,
                    word: r.get(3)?,
                    said: r.get(4)?,
                    undo: r.get(5)?,
                    talk: Default::default(),
                })
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        all.into_iter()
            .map(|mut one| {
                one.talk = self.card_talk(&one.id)?;
                Ok(one)
            })
            .collect()
    }

    pub fn answered_remove(&self, id: &str) -> Result<()> {
        self.db().execute("DELETE FROM answered WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Take back the no to a suggestion. Whether there was one.
    pub fn suggestion_undo(&self, id: &str) -> Result<bool> {
        let n = self
            .db()
            .execute("UPDATE suggestions SET answer = '', answered_at = 0 WHERE id = ?1 AND answer = 'no'", [id])?;
        if n > 0 {
            self.changed("card", &format!("suggestion:{id}"), "create");
        }
        Ok(n > 0)
    }

    pub fn thread_exists(&self, id: &str) -> bool {
        id.is_empty() || self.db().query_row("SELECT 1 FROM threads WHERE id = ?1", [id], |_| Ok(())).is_ok()
    }

    /// A thread with no title yet takes its first words as one.
    pub fn thread_title(&self, id: &str, title: &str) -> Result<()> {
        let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(60).collect();
        self.db()
            .execute("UPDATE threads SET title = ?2 WHERE id = ?1 AND title = ''", rusqlite::params![id, title])?;
        Ok(())
    }

    /// The conversations whose name can be better than it is, `thread`
    /// first and then the latest others, each with how often it was named.
    /// One is named when it was answered, and once more when the person
    /// said a third thing, which may be what it is about.
    pub fn threads_to_name(&self, thread: &str, most: usize) -> Result<Vec<(String, u32)>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT t.id, t.named FROM threads t WHERE t.id <> '' AND t.archived = 0 AND t.card = ''
               AND EXISTS (SELECT 1 FROM chat c WHERE c.thread = t.id AND c.who = 'sprite' AND c.state = '')
               AND (t.named = 0 OR (t.named = 1 AND (SELECT count(*) FROM chat c WHERE c.thread = t.id AND c.who = 'you') >= 3))
             ORDER BY t.id = ?1 DESC, (SELECT max(seq) FROM chat c WHERE c.thread = t.id) DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(rusqlite::params![thread, most as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Name a conversation that was named `was` times before; an empty
    /// name leaves the one it has.
    pub fn thread_name(&self, id: &str, was: u32, name: &str) -> Result<()> {
        // With three things said already, this is the name it keeps.
        let n = self.db().execute(
            "UPDATE threads SET title = CASE WHEN ?3 = '' THEN title ELSE ?3 END,
                    named = CASE WHEN (SELECT count(*) FROM chat c WHERE c.thread = ?1 AND c.who = 'you') >= 3 THEN 2 ELSE 1 END
             WHERE id = ?1 AND named = ?2",
            rusqlite::params![id, was, name],
        )?;
        if n > 0 {
            self.changed("chat", "", "update");
        }
        Ok(())
    }

    /// The person has read a thread up to here.
    pub fn thread_seen(&self, id: &str) -> Result<()> {
        let n = self.db().execute(
            "UPDATE threads SET seen = (SELECT coalesce(max(seq), 0) FROM chat WHERE thread = ?1) WHERE id = ?1
             AND seen < (SELECT coalesce(max(seq), 0) FROM chat WHERE thread = ?1)",
            [id],
        )?;
        if n > 0 {
            self.changed("chat", "", "update");
        }
        Ok(())
    }

    /// The threads beside the first conversation that the person did not
    /// archive, as apps from before the archive know them.
    pub fn threads(&self) -> Result<Vec<sprite_proto::ChatThread>> {
        self.threads_where("t.id <> '' AND t.archived = 0", "")
    }

    /// Every conversation something was said in, archived ones and those
    /// on a card too; with `find`, those where that was said.
    pub fn conversations(&self, find: &str) -> Result<Vec<sprite_proto::ChatThread>> {
        self.threads_where("EXISTS (SELECT 1 FROM chat c WHERE c.thread = t.id)", find.trim())
    }

    fn threads_where(&self, which: &str, find: &str) -> Result<Vec<sprite_proto::ChatThread>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT t.id, t.title, t.by, t.created_at, t.seen,
                    coalesce((SELECT max(seq) FROM chat c WHERE c.thread = t.id), 0),
                    coalesce((SELECT at FROM chat c WHERE c.thread = t.id ORDER BY seq DESC LIMIT 1), t.created_at),
                    coalesce((SELECT text FROM chat c WHERE c.thread = t.id AND c.state = '' ORDER BY seq DESC LIMIT 1), ''),
                    coalesce((SELECT max(seq) FROM chat c WHERE c.thread = t.id AND c.who = 'sprite' AND c.state = ''), 0),
                    t.archived, t.back, t.card
             FROM threads t WHERE {which} AND (?1 = '' OR instr(lower(t.title), lower(?1)) > 0
                    OR EXISTS (SELECT 1 FROM chat c WHERE c.thread = t.id AND instr(lower(c.text), lower(?1)) > 0))
             ORDER BY 7 DESC, t.rowid DESC",
        ))?;
        let quiet = crate::now().saturating_sub(QUIET_SECS) as i64;
        let rows = stmt.query_map([find], |r| {
            let seen: i64 = r.get(4)?;
            let said: i64 = r.get(8)?;
            let at: i64 = r.get(6)?;
            Ok(sprite_proto::ChatThread {
                id: r.get(0)?,
                title: r.get(1)?,
                by: r.get(2)?,
                at: at as u64,
                last: r.get::<_, String>(7)?.chars().take(140).collect(),
                unread: said > seen,
                archived: r.get(9)? || at.max(r.get(10)?) < quiet,
                card: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One thing the person keeps, not archived: its kind, title, text
    /// and fields as JSON.
    pub fn own(&self, id: &str) -> Result<Option<(String, String, String, String)>> {
        let kind: Option<String> = self
            .db()
            .query_row("SELECT kind FROM notes WHERE id = ?1 AND archived = 0", [id], |r| r.get(0))
            .optional()?;
        let Some(kind) = kind else { return Ok(None) };
        Ok(self
            .notes_of(&kind)?
            .into_iter()
            .find(|(found, ..)| found == id)
            .map(|(_, title, text, fields)| (kind, title, text, fields)))
    }

    /// Set fields of one thing the person keeps, as someone other than them.
    pub fn own_set(&self, id: &str, fields: &[(&str, String)], by: &str) -> Result<()> {
        let version = self.note(id)?.ok_or_else(|| anyhow!("no item with id {id}"))?.note.version();
        let edits: Vec<Edit> = fields
            .iter()
            .map(|(key, value)| Edit::SetField {
                key: key.to_string(),
                value: value.clone(),
            })
            .collect();
        self.note_edit(id, &version, &edits, None, by)?;
        Ok(())
    }

    /// Every item of a kind, whoever brought it in: its external id and
    /// its fields as JSON, the latest first.
    pub fn items_of(&self, kind: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let open = open_only("");
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT external_id, payload FROM items WHERE type = ?1 AND deleted = 0 AND {open} ORDER BY occurred_at DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(rusqlite::params![kind, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The external ids of the items of a kind that sources brought in
    /// between two change numbers.
    pub fn news_ids(&self, kind: &str, after: u64, upto: u64, without: &[String]) -> Result<Vec<String>> {
        let open = open_only("i.");
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT i.external_id FROM changes c JOIN items i ON i.id = c.id
             WHERE c.seq > ?2 AND c.seq <= ?3 AND c.type = ?1 AND c.op = 'create' AND c.by LIKE 'source:%' AND i.deleted = 0
             AND i.source NOT IN (SELECT value FROM json_each(?4)) AND {open}"
        ))?;
        let rows = stmt.query_map(rusqlite::params![kind, after as i64, upto as i64, serde_json::to_string(without)?], |r| {
            r.get(0)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- contacts ----

    /// The person's address book, whole, in place of what was held. It
    /// is no type an assistant reads: only `contact_by` looks into it.
    pub fn contacts_set(&self, contacts: &[sprite_proto::Contact]) -> Result<u64> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute_batch("DELETE FROM contacts; DELETE FROM contact_ways;")?;
        let mut kept = 0;
        for contact in contacts.iter().filter(|c| !c.name.trim().is_empty() || !c.org.trim().is_empty()) {
            tx.execute("INSERT INTO contacts (name, org) VALUES (?1, ?2)", [contact.name.trim(), contact.org.trim()])?;
            let id = tx.last_insert_rowid();
            let ways = contact.emails.iter().map(|e| email_way(e)).chain(contact.phones.iter().map(|p| phone_way(p)));
            for way in ways.filter(|w| w.len() > 4) {
                tx.execute("INSERT INTO contact_ways (way, contact) VALUES (?1, ?2)", rusqlite::params![way, id])?;
            }
            kept += 1;
        }
        tx.execute(
            "INSERT INTO meta (k, v) VALUES ('contacts_at', ?1) ON CONFLICT (k) DO UPDATE SET v = ?1",
            [crate::now().to_string()],
        )?;
        tx.commit()?;
        Ok(kept)
    }

    pub fn contacts_info(&self) -> Result<sprite_proto::ContactsInfo> {
        let count: i64 = self.db().query_row("SELECT count(*) FROM contacts", [], |r| r.get(0))?;
        Ok(sprite_proto::ContactsInfo {
            count: count as u64,
            updated_at: self.meta("contacts_at")?.and_then(|t| t.parse().ok()).unwrap_or(0),
        })
    }

    /// Who an address or a number belongs to, if they are in the
    /// person's contacts: their name and organisation.
    pub fn contact_by(&self, email: &str, phone: &str) -> Result<Option<(String, String)>> {
        let db = self.db();
        for way in [email_way(email), phone_way(phone)].into_iter().filter(|w| w.len() > 4) {
            let found = db
                .query_row(
                    "SELECT c.name, c.org FROM contact_ways w JOIN contacts c ON c.id = w.contact WHERE w.way = ?1 LIMIT 1",
                    [&way],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// Whether a name is one in the person's contacts, compared whole
    /// and without regard to case: how many carry it.
    pub fn contacts_named(&self, name: &str) -> Result<u64> {
        let n: i64 = self
            .db()
            .query_row("SELECT count(*) FROM contacts WHERE name = ?1 COLLATE NOCASE", [name.trim()], |r| r.get(0))?;
        Ok(n as u64)
    }

    // ---- views ----

    pub fn view_put(&self, id: &str, title: &str, about: &str, queries: &str, html: &str, by: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO views (id, title, about, queries, html, by, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (id) DO UPDATE SET title = ?2, about = ?3, queries = ?4, html = ?5, by = ?6, updated_at = ?7",
            rusqlite::params![id, title, about, queries, html, by, crate::now() as i64],
        )?;
        self.changed("view", id, "update");
        Ok(())
    }

    fn view_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<sprite_proto::ViewInfo> {
        Ok(sprite_proto::ViewInfo {
            id: r.get(0)?,
            title: r.get(1)?,
            about: r.get(2)?,
            by: r.get(3)?,
            updated_at: r.get::<_, i64>(4)? as u64,
        })
    }

    /// The views, by title.
    pub fn views(&self) -> Result<Vec<sprite_proto::ViewInfo>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT id, title, about, by, updated_at FROM views ORDER BY title COLLATE NOCASE")?;
        let rows = stmt.query_map([], Self::view_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// One view: what it is, its queries as JSON, and its template.
    pub fn view(&self, id: &str) -> Result<Option<(sprite_proto::ViewInfo, String, String)>> {
        Ok(self
            .db()
            .query_row("SELECT id, title, about, by, updated_at, queries, html FROM views WHERE id = ?1", [id], |r| {
                Ok((Self::view_row(r)?, r.get(5)?, r.get(6)?))
            })
            .optional()?)
    }

    pub fn view_remove(&self, id: &str) -> Result<bool> {
        let n = self.db().execute("DELETE FROM views WHERE id = ?1", [id])?;
        if n > 0 {
            self.changed("view", id, "delete");
        }
        Ok(n > 0)
    }

    // ---- what the model was asked ----

    /// Keep one request to a model with its answer, and add it to the
    /// day's use. The latest 5000 requests are kept; the days' use stays.
    pub(crate) fn model_call_add(&self, call: &sprite_proto::ModelCall, answer: &str, capture: Option<crate::measurement::Capture>) -> Result<()> {
        let kept: String = answer.chars().take(50_000).collect();
        let db = self.db();
        db.execute(
            "INSERT INTO model_calls (at, task, step, run, model, maker, tokens_in, tokens_out, cached, took_ms, stop, ok, error, tools, again, sent_chars, answer, request,images,truncated,counts)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,?18,?19,?20,?21)",
            params![
                call.at as i64,
                call.task,
                call.step,
                call.run,
                call.model,
                call.maker,
                call.tokens_in as i64,
                call.tokens_out as i64,
                call.cached as i64,
                call.took_ms as i64,
                call.stop,
                call.ok as i64,
                call.error,
                serde_json::to_string(&call.tools)?,
                call.again as i64,
                call.sent_chars as i64,
                kept,
                capture.as_ref().map(|c|&c.text),
                capture.as_ref().map(|c|c.images),
                capture.as_ref().map(|c|c.truncated),
                capture.as_ref().map(|c|&c.counts)
            ],
        )?;
        db.execute("DELETE FROM model_calls WHERE id <= ?1", [db.last_insert_rowid() - 5000])?;
        let day = chrono::DateTime::from_timestamp(call.at as i64, 0)
            .unwrap_or_default()
            .format("%Y-%m-%d")
            .to_string();
        db.execute(
            "INSERT INTO model_use (day, task, step, model, calls, failed, tokens_in, tokens_out, cached, took_ms)
             VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT (day, task, step, model) DO UPDATE SET calls = calls + 1, failed = failed + excluded.failed,
               tokens_in = tokens_in + excluded.tokens_in, tokens_out = tokens_out + excluded.tokens_out,
               cached = cached + excluded.cached, took_ms = took_ms + excluded.took_ms",
            params![
                day,
                call.task,
                call.step,
                call.model,
                !call.ok as i64,
                call.tokens_in as i64,
                call.tokens_out as i64,
                call.cached as i64,
                call.took_ms as i64
            ],
        )?;
        Ok(())
    }

    /// The latest requests to a model, newest first; of one kind of work
    /// when `task` is given.
    pub fn model_calls(&self, limit: usize, task: Option<&str>) -> Result<Vec<sprite_proto::ModelCall>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT {MODEL_CALL} FROM model_calls WHERE ?2 = '' OR task = ?2 ORDER BY id DESC LIMIT ?1"
        ))?;
        let rows = stmt.query_map(params![limit as i64, task.unwrap_or("")], model_call)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The number of the latest request to a model; 0 before the first.
    pub fn model_call_latest(&self) -> u64 {
        self.db()
            .query_row("SELECT COALESCE(MAX(id), 0) FROM model_calls", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0) as u64
    }

    /// The tokens, in and out, of one kind of work's requests after a
    /// request's number.
    pub fn model_tokens_after(&self, task: &str, after: u64) -> u64 {
        self.db()
            .query_row(
                "SELECT COALESCE(SUM(tokens_in + tokens_out), 0) FROM model_calls WHERE task = ?1 AND id > ?2",
                params![task, after as i64],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64
    }

    /// The tokens a task's requests took from a moment on.
    pub fn model_tokens_since(&self, task: &str, at: u64) -> u64 {
        self.db()
            .query_row(
                "SELECT COALESCE(SUM(tokens_in + tokens_out), 0) FROM model_calls WHERE task = ?1 AND at >= ?2",
                params![task, at as i64],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64
    }

    /// The newest items of a kind, whatever source brought them: title,
    /// when, and fields.
    pub fn items_latest(&self, kind: &str, limit: usize) -> Result<Vec<(String, u64, String)>> {
        self.items_latest_without(kind, limit, &[])
    }

    /// The same, without what the sources in `without` brought in.
    pub fn items_latest_without(&self, kind: &str, limit: usize, without: &[String]) -> Result<Vec<(String, u64, String)>> {
        let open = open_only("");
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT title, occurred_at, payload FROM items WHERE type = ?1 AND deleted = 0 AND source NOT IN (SELECT value FROM json_each(?3)) AND {open}
             ORDER BY occurred_at DESC, ingested_at DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(rusqlite::params![kind, limit as i64, serde_json::to_string(without)?], |r| {
            Ok((r.get(0)?, r.get::<_, i64>(1)? as u64, r.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn model_call(&self, id: u64) -> Result<Option<sprite_proto::ModelCallFull>> {
        use rusqlite::OptionalExtension;
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {MODEL_CALL}, answer, request,images,truncated,counts,lookup FROM model_calls WHERE id = ?1"),
                [id as i64],
                |r| {
                    Ok(sprite_proto::ModelCallFull {
                        call: model_call(r)?,
                        answer: r.get(17)?,
                        request: match r.get(18)? {
                            Some(text) => Some(crate::measurement::detail(text, r.get(19)?, r.get(20)?, r.get(21)?, r.get(22)?)),
                            None => None,
                        },
                    })
                },
            )
            .optional()?)
    }

    /// What the model was used for, day by day, from a day on (`2026-12-01`), newest first.
    pub fn model_use(&self, from_day: &str) -> Result<Vec<sprite_proto::ModelUse>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT day, task, step, model, calls, failed, tokens_in, tokens_out, cached, took_ms FROM model_use
             WHERE day >= ?1 ORDER BY day DESC, tokens_in + tokens_out DESC",
        )?;
        let rows = stmt.query_map([from_day], |r| {
            Ok(sprite_proto::ModelUse {
                day: r.get(0)?,
                task: r.get(1)?,
                step: r.get(2)?,
                model: r.get(3)?,
                calls: r.get::<_, i64>(4)? as u64,
                failed: r.get::<_, i64>(5)? as u64,
                tokens_in: r.get::<_, i64>(6)? as u64,
                tokens_out: r.get::<_, i64>(7)? as u64,
                cached: r.get::<_, i64>(8)? as u64,
                took_ms: r.get::<_, i64>(9)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---- what a person said went wrong ----

    /// Keep a report, with the experiments that are on now.
    pub fn problem_add(&self, new: &sprite_proto::ProblemNew, experiments: &[String]) -> Result<sprite_proto::ProblemReport> {
        let at = crate::now();
        let db = self.db();
        db.execute(
            "INSERT INTO problems (at, place, about, experiments, kind, said) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                at as i64,
                new.place,
                new.about,
                serde_json::to_string(experiments)?,
                problem_kind(new.kind),
                new.said
            ],
        )?;
        Ok(sprite_proto::ProblemReport {
            id: db.last_insert_rowid() as u64,
            at,
            place: new.place.clone(),
            about: new.about.clone(),
            experiments: experiments.to_vec(),
            kind: new.kind,
            said: new.said.clone(),
            seen: false,
        })
    }

    /// The latest reports, newest first.
    pub fn problems(&self, limit: usize) -> Result<Vec<sprite_proto::ProblemReport>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT id, at, place, about, experiments, kind, said, seen FROM problems ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(sprite_proto::ProblemReport {
                id: r.get::<_, i64>(0)? as u64,
                at: r.get::<_, i64>(1)? as u64,
                place: r.get(2)?,
                about: r.get(3)?,
                experiments: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
                kind: serde_json::from_value(serde_json::Value::String(r.get(5)?)).unwrap_or_default(),
                said: r.get(6)?,
                seen: r.get::<_, i64>(7)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Somebody looked at a report. False when there is none with this number.
    pub fn problem_seen(&self, id: u64) -> Result<bool> {
        Ok(self.db().execute("UPDATE problems SET seen = 1 WHERE id = ?1", [id as i64])? > 0)
    }

    // ---- what the box did by itself ----

    /// Keep what a round by the box itself came to.
    #[allow(clippy::too_many_arguments)]
    pub fn decision_add(&self, why: &str, found: &str, said: &str, steps: &[String], thread: &str, state: &str, tokens: u64) -> Result<u64> {
        let db = self.db();
        db.execute(
            "INSERT INTO decisions (at, why, found, said, steps, thread, state, tokens) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                crate::now() as i64,
                why,
                found,
                said,
                serde_json::to_string(steps).unwrap_or_default(),
                thread,
                state,
                tokens as i64
            ],
        )?;
        let id = db.last_insert_rowid();
        db.execute("DELETE FROM decisions WHERE id <= ?1", [id - 1000])?;
        Ok(id as u64)
    }

    /// The latest rounds, newest first.
    pub fn decisions(&self, limit: usize) -> Result<Vec<sprite_proto::Decision>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT id, at, why, found, said, steps, thread, state, tokens FROM decisions ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(sprite_proto::Decision {
                id: r.get::<_, i64>(0)? as u64,
                at: r.get::<_, i64>(1)? as u64,
                why: r.get(2)?,
                found: r.get(3)?,
                said: r.get(4)?,
                steps: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                thread: r.get(6)?,
                state: r.get(7)?,
                tokens: r.get::<_, i64>(8)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// How many rounds the box began since a moment.
    pub fn decisions_since(&self, at: u64) -> u64 {
        self.db()
            .query_row(
                "SELECT count(*) FROM decisions WHERE at >= ?1 AND why NOT IN ('answer', 'switched_on', 'review')",
                [at as i64],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0) as u64
    }

    // ---- what a round suggested ----

    /// Keep a suggestion a round made; it waits for the person's yes or no.
    pub fn suggestion_add(&self, id: &str, title: &str, text: &str, def: &str) -> Result<()> {
        self.db().execute(
            "INSERT INTO suggestions (id, at, title, text, def) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![id, crate::now() as i64, title, text, def],
        )?;
        self.changed("card", &format!("suggestion:{id}"), "update");
        Ok(())
    }

    /// The suggestions made, oldest first: those still unanswered, and
    /// those answered since a moment (`u64::MAX`: only the unanswered).
    pub fn suggestions(&self, answered_since: u64) -> Result<Vec<Suggestion>> {
        let db = self.db();
        let mut stmt =
            db.prepare("SELECT id, at, title, text, def, answer, answered_at FROM suggestions WHERE answer = '' OR answered_at >= ?1 ORDER BY at, id")?;
        let rows = stmt.query_map([answered_since.min(i64::MAX as u64) as i64], |r| {
            Ok(Suggestion {
                id: r.get(0)?,
                at: r.get::<_, i64>(1)? as u64,
                title: r.get(2)?,
                text: r.get(3)?,
                def: r.get(4)?,
                answer: r.get(5)?,
                answered_at: r.get::<_, i64>(6)? as u64,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The person's answer to a suggestion: `yes` or `no`. False: it was
    /// answered already, or there is none.
    pub fn suggestion_answer(&self, id: &str, answer: &str) -> Result<bool> {
        let n = self.db().execute(
            "UPDATE suggestions SET answer = ?2, answered_at = ?3 WHERE id = ?1 AND answer = ''",
            rusqlite::params![id, answer, crate::now() as i64],
        )?;
        if n > 0 {
            self.changed("card", &format!("suggestion:{id}"), "delete");
            // What was answered long ago is not kept for ever.
            self.db().execute(
                "DELETE FROM suggestions WHERE answer != '' AND answered_at < ?1",
                [crate::now().saturating_sub(90 * 86_400) as i64],
            )?;
        }
        Ok(n > 0)
    }

    // ---- what is on its mind ----

    /// Everything of one kind, `matter`, `guess` or `told`, oldest first.
    pub fn mind_rows(&self, kind: &str) -> Result<Vec<crate::mind::Row>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT id, kind, at, touched, state, kept FROM mind WHERE kind = ?1 ORDER BY at, rowid")?;
        let rows = stmt.query_map([kind], |r| {
            Ok(crate::mind::Row {
                id: r.get(0)?,
                kind: r.get(1)?,
                at: r.get::<_, i64>(2)? as u64,
                touched: r.get::<_, i64>(3)? as u64,
                state: r.get(4)?,
                kept: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Keep one, or change what is kept of it.
    pub fn mind_put(&self, id: &str, kind: &str, kept: &crate::mind::Kept) -> Result<()> {
        self.db().execute(
            "INSERT INTO mind (id, kind, at, touched, kept) VALUES (?1, ?2, ?3, ?3, ?4)
             ON CONFLICT (id) DO UPDATE SET touched = ?3, kept = ?4",
            rusqlite::params![id, kind, crate::now() as i64, serde_json::to_string(kept)?],
        )?;
        // What was put away or left untouched for half a year is gone.
        self.db().execute(
            "DELETE FROM mind WHERE kind = 'matter' AND touched < ?1",
            [crate::now().saturating_sub(180 * 86_400) as i64],
        )?;
        self.changed("mind", id, "update");
        Ok(())
    }

    /// The person's word on one: `yes` or `no`.
    pub fn mind_state(&self, id: &str, state: &str) -> Result<()> {
        self.db().execute(
            "UPDATE mind SET state = ?2, touched = ?3 WHERE id = ?1",
            rusqlite::params![id, state, crate::now() as i64],
        )?;
        self.changed("mind", id, "update");
        Ok(())
    }

    pub fn mind_remove(&self, id: &str) -> Result<()> {
        self.db().execute("DELETE FROM mind WHERE id = ?1", [id])?;
        self.changed("mind", id, "delete");
        Ok(())
    }

    /// What sources brought in after a change number, by kind: how many
    /// and the titles of the latest few. Returns the number to look from
    /// next time.
    pub fn news_since(&self, seq: u64, titles: usize, without: &[String]) -> Result<(Vec<NewsKind>, u64)> {
        let open = open_only("i.");
        let db = self.db();
        let last = last_seq(&db)?;
        let mut stmt = db.prepare(&format!(
            "SELECT c.type, i.title FROM changes c JOIN items i ON i.id = c.id
             WHERE c.seq > ?1 AND c.seq <= ?2 AND c.op = 'create' AND c.by LIKE 'source:%' AND i.deleted = 0
             AND i.source NOT IN (SELECT value FROM json_each(?3)) AND {open}
             ORDER BY c.seq DESC LIMIT 2000"
        ))?;
        let rows = stmt.query_map(rusqlite::params![seq as i64, last as i64, serde_json::to_string(without)?], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out: Vec<(String, u64, Vec<String>)> = Vec::new();
        for row in rows {
            let (kind, title) = row?;
            let at = match out.iter().position(|(k, ..)| *k == kind) {
                Some(at) => at,
                None => {
                    out.push((kind, 0, Vec::new()));
                    out.len() - 1
                }
            };
            out[at].1 += 1;
            if out[at].2.len() < titles {
                out[at].2.push(title);
            }
        }
        Ok((out, last))
    }

    // ---- workflows ----

    fn changed(&self, kind: &str, id: &str, op: &str) {
        let _ = self.db().execute(
            "INSERT INTO changes (type, id, op, at, by) VALUES (?1, ?2, ?3, ?4, 'box')",
            rusqlite::params![kind, id, op, crate::now() as i64],
        );
    }

    /// Keep a workflow the person made, or a new version of any
    /// workflow. Returns its version. This and `workflow_propose` are the
    /// only two places a workflow is written, and both say who made it.
    pub fn workflow_put(&self, id: &str, def: &str) -> Result<u32> {
        let db = self.db();
        db.execute(
            "INSERT INTO workflows (id, def, created_at, made_by) VALUES (?1, ?2, ?3, 'person')
             ON CONFLICT (id) DO UPDATE SET def = ?2, version = version + 1",
            rusqlite::params![id, def, crate::now() as i64],
        )?;
        let version: u32 = db.query_row("SELECT version FROM workflows WHERE id = ?1", [id], |r| r.get(0))?;
        db.execute(
            "INSERT OR REPLACE INTO workflow_versions (id, version, def) VALUES (?1, ?2, ?3)",
            rusqlite::params![id, version, def],
        )?;
        // The last 20 versions, and any a run still follows.
        db.execute(
            "DELETE FROM workflow_versions WHERE id = ?1 AND version <= ?2
               AND NOT EXISTS (SELECT 1 FROM workflow_runs r WHERE r.workflow_id = ?1 AND r.ended_at = 0)",
            rusqlite::params![id, version as i64 - 20],
        )?;
        drop(db);
        self.changed("workflow", id, "put");
        Ok(version)
    }

    /// Keep a workflow somebody other than the person made: an
    /// assistant, Sprite, a plugin, or the box as built. It is off, and
    /// waits for the person's yes.
    pub fn workflow_propose(&self, id: &str, def: &str, made: &Made, replaces: &str) -> Result<()> {
        if made.by == "person" || !MAKERS.contains(&made.by) {
            anyhow::bail!("a workflow says who made it: an assistant, Sprite, a plugin, or built in");
        }
        let db = self.db();
        db.execute(
            "INSERT INTO workflows (id, def, enabled, created_at, written_by, waiting, replaces, made_by, reason, suggestion, suggestion_title)
             VALUES (?1, ?2, 0, ?3, ?4, 1, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                id,
                def,
                crate::now() as i64,
                made.name,
                replaces,
                made.by,
                made.reason,
                made.suggestion,
                made.suggestion_title
            ],
        )?;
        db.execute(
            "INSERT INTO workflow_versions (id, version, def) VALUES (?1, 1, ?2)",
            rusqlite::params![id, def],
        )?;
        drop(db);
        self.changed("workflow", id, "put");
        Ok(())
    }

    /// A workflow as it was at a version.
    pub fn workflow_version(&self, id: &str, version: u32) -> Result<Option<String>> {
        use rusqlite::OptionalExtension;
        Ok(self
            .db()
            .query_row(
                "SELECT def FROM workflow_versions WHERE id = ?1 AND version = ?2",
                rusqlite::params![id, version],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn workflow_enable(&self, id: &str, enabled: bool) -> Result<bool> {
        let n = self.db().execute(
            "UPDATE workflows SET enabled = ?2, waiting = 0, replaces = '' WHERE id = ?1",
            rusqlite::params![id, enabled as i64],
        )?;
        self.changed("workflow", id, "put");
        Ok(n > 0)
    }

    /// The box switched a workflow on without the person's yes.
    pub fn workflow_by_itself(&self, id: &str) -> Result<bool> {
        let n = self.db().execute(
            "UPDATE workflows SET enabled = 1, waiting = 0, replaces = '', by_itself = 1 WHERE id = ?1",
            [id],
        )?;
        self.changed("workflow", id, "put");
        Ok(n > 0)
    }

    /// The person has looked at a workflow somebody else made. False:
    /// there is no such workflow, or it was reviewed already.
    pub fn workflow_reviewed(&self, id: &str) -> Result<bool> {
        let n = self.db().execute(
            "UPDATE workflows SET reviewed_at = ?2 WHERE id = ?1 AND reviewed_at = 0",
            rusqlite::params![id, crate::now() as i64],
        )?;
        if n > 0 {
            self.changed("workflow", id, "put");
        }
        Ok(n > 0)
    }

    pub fn workflow_remove(&self, id: &str) -> Result<bool> {
        let db = self.db();
        db.execute("DELETE FROM workflow_runs WHERE workflow_id = ?1", [id])?;
        db.execute("DELETE FROM workflow_versions WHERE id = ?1", [id])?;
        db.execute("DELETE FROM cards WHERE workflow_id = ?1", [id])?;
        let n = db.execute("DELETE FROM workflows WHERE id = ?1", [id])?;
        drop(db);
        self.changed("workflow", id, "delete");
        Ok(n > 0)
    }

    /// Show a workflow's card, in place of the one it showed before.
    pub fn card_put(&self, card: &sprite_proto::Card) -> Result<()> {
        self.db().execute(
            "INSERT INTO cards (workflow_id, at, until, body) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (workflow_id) DO UPDATE SET at = ?2, until = ?3, body = ?4",
            rusqlite::params![card.workflow_id, card.at as i64, card.until as i64, serde_json::to_string(card)?],
        )?;
        self.changed("card", &card.workflow_id, "update");
        Ok(())
    }

    pub fn card_remove(&self, workflow_id: &str) -> Result<bool> {
        let n = self.db().execute("DELETE FROM cards WHERE workflow_id = ?1", [workflow_id])?;
        if n > 0 {
            self.changed("card", workflow_id, "delete");
        }
        Ok(n > 0)
    }

    /// The cards to show now: those that need the person first, then the
    /// newest. A card can be answered only while its run still waits.
    pub fn cards(&self) -> Result<Vec<sprite_proto::Card>> {
        let db = self.db();
        let now = crate::now() as i64;
        db.execute("DELETE FROM cards WHERE until > 0 AND until <= ?1", [now])?;
        let mut stmt = db.prepare(
            "SELECT c.body, EXISTS (SELECT 1 FROM workflow_runs r WHERE r.id = json_extract(c.body, '$.run') AND r.ended_at = 0),
                    coalesce((SELECT enabled FROM workflows w WHERE w.id = c.workflow_id), 0)
             FROM cards c ORDER BY c.at DESC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0, r.get::<_, i64>(2)? != 0)))?;
        let mut out = Vec::new();
        for row in rows {
            let (body, waits, on) = row?;
            let Ok(mut card) = serde_json::from_str::<sprite_proto::Card>(&body) else {
                continue;
            };
            // A workflow that was switched off shows nothing.
            if !on {
                continue;
            }
            if !waits {
                card.choices.clear();
            }
            out.push(card);
        }
        out.sort_by_key(|c| !c.urgent);
        Ok(out)
    }

    /// Every workflow, oldest first, with how many runs it had and has under way.
    pub fn workflows(&self) -> Result<Vec<WorkflowInfo>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT w.id, w.def, w.enabled, w.created_at,
                    (SELECT count(*) FROM workflow_runs r WHERE r.workflow_id = w.id),
                    (SELECT count(*) FROM workflow_runs r WHERE r.workflow_id = w.id AND r.ended_at = 0),
                    w.written_by, w.waiting, w.replaces, w.version,
                    w.made_by, w.reason, w.suggestion, w.suggestion_title, w.by_itself, w.reviewed_at
             FROM workflows w ORDER BY w.created_at, w.id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, u32>(9)?,
                (
                    r.get::<_, String>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, String>(13)?,
                    r.get::<_, i64>(14)?,
                    r.get::<_, i64>(15)?,
                ),
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, def, enabled, created_at, runs, active, written_by, waiting, replaces, version, made) = row?;
            let (made_by, reason, suggestion, suggestion_title, by_itself, reviewed_at) = made;
            // A row that says nothing was written before workflows said
            // who made them, by the person.
            let made_by = if made_by.is_empty() { "person".to_string() } else { made_by };
            let def: serde_json::Value = serde_json::from_str(&def)?;
            out.push(WorkflowInfo {
                id,
                name: def["name"].as_str().unwrap_or_default().to_string(),
                def,
                version,
                enabled: enabled != 0,
                created_at: created_at as u64,
                runs: runs as u64,
                active: active as u64,
                maker: maker_words(&made_by, &written_by),
                made_by,
                reason,
                suggestion,
                suggestion_title,
                by_itself: by_itself != 0,
                reviewed_at: reviewed_at as u64,
                written_by,
                waiting: waiting != 0,
                replaces,
                ..Default::default()
            });
        }
        Ok(out)
    }

    /// Write a run as it now is. `context` is what the engine keeps for it.
    pub fn run_save(&self, run: &WfRun, context: &str) -> Result<()> {
        let db = self.db();
        // Once a run waits for no answer, what it asked can no longer be answered.
        if run.choices.is_empty() {
            db.execute("UPDATE notices SET choices = '' WHERE run = ?1 AND choices <> ''", [&run.id])?;
        }
        db.execute(
            "INSERT INTO workflow_runs (id, workflow_id, started_at, ended_at, wake_at, run, context) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT (id) DO UPDATE SET ended_at = ?4, wake_at = ?5, run = ?6, context = ?7",
            rusqlite::params![
                run.id,
                run.workflow_id,
                run.started_at as i64,
                run.ended_at as i64,
                run.wake_at as i64,
                serde_json::to_string(run)?,
                context
            ],
        )?;
        drop(db);
        self.changed("workflow", &run.workflow_id, "run");
        Ok(())
    }

    fn runs_where(&self, clause: &str, arg: &str, limit: usize) -> Result<Vec<(WfRun, String)>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT run, context FROM workflow_runs WHERE {clause} ORDER BY started_at DESC, rowid DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(rusqlite::params![arg, limit as i64], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (run, context) = row?;
            out.push((serde_json::from_str(&run)?, context));
        }
        Ok(out)
    }

    /// One run, with what the engine keeps for it.
    pub fn run(&self, id: &str) -> Result<Option<(WfRun, String)>> {
        Ok(self.runs_where("id = ?1", id, 1)?.pop())
    }

    /// Runs that have not ended, each with what the engine keeps for it.
    pub fn runs_active(&self) -> Result<Vec<(WfRun, String)>> {
        self.runs_where("ended_at = 0 AND ?1 = ''", "", 10_000)
    }

    /// A workflow's latest runs, newest first.
    pub fn runs_of(&self, workflow_id: &str, limit: usize) -> Result<Vec<WfRun>> {
        Ok(self
            .runs_where("workflow_id = ?1", workflow_id, limit)?
            .into_iter()
            .map(|(run, _)| run)
            .collect())
    }

    /// Keep a workflow's last 200 runs.
    pub fn runs_trim(&self, workflow_id: &str) {
        let _ = self.db().execute(
            "DELETE FROM workflow_runs WHERE workflow_id = ?1 AND ended_at > 0 AND rowid NOT IN
               (SELECT rowid FROM workflow_runs WHERE workflow_id = ?1 ORDER BY started_at DESC, rowid DESC LIMIT 200)",
            [workflow_id],
        );
    }

    // ---- notices ----

    pub fn notice_add(&self, title: &str, text: &str, by: &str) -> Result<u64> {
        self.notice_ask(title, text, by, "", &[], None, "", &[])
    }

    /// A notice the person can answer: it names the run and the words.
    /// `picture` is a photo kept on the box to show with it, or empty.
    #[allow(clippy::too_many_arguments)]
    pub fn notice_ask(
        &self,
        title: &str,
        text: &str,
        by: &str,
        run: &str,
        choices: &[String],
        map: Option<&sprite_proto::CardMap>,
        picture: &str,
        picks: &[sprite_proto::Pick],
    ) -> Result<u64> {
        let db = self.db();
        // Only a photo that is there is shown.
        let photo: Option<i64> = db
            .query_row("SELECT 1 FROM files WHERE id = ?1 AND kind = ?2", [picture, crate::files::PHOTO], |r| r.get(0))
            .optional()?;
        let picture = if photo.is_some() { picture } else { "" };
        db.execute(
            "INSERT INTO notices (at, title, text, by, run, choices, map, picture, picks) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            rusqlite::params![
                crate::now() as i64,
                title,
                text,
                by,
                run,
                choices.join(" "),
                map.map(|m| serde_json::to_string(m).unwrap_or_default()).unwrap_or_default(),
                picture,
                if picks.is_empty() { String::new() } else { serde_json::to_string(picks)? }
            ],
        )?;
        let seq = db.last_insert_rowid() as u64;
        // Keep the last 500.
        db.execute("DELETE FROM notices WHERE seq <= ?1", [seq as i64 - 500])?;
        db.execute(PASSING_GO, [crate::now() as i64 - PASSING_SECS])?;
        drop(db);
        self.changed("notice", &seq.to_string(), "create");
        Ok(seq)
    }

    /// What a run said and still waits on comes back at this time.
    pub fn notices_later(&self, run: &str, back_at: u64) -> Result<()> {
        self.db().execute(
            "UPDATE notices SET answer = 'later', back_at = ?2 WHERE run = ?1 AND done = 0",
            rusqlite::params![run, back_at as i64],
        )?;
        self.changed("notice", run, "update");
        Ok(())
    }

    /// The person is done with a notice: it leaves their dashboard.
    pub fn notice_done(&self, seq: u64) -> Result<bool> {
        let n = self.db().execute("UPDATE notices SET done = 1 WHERE seq = ?1 AND done = 0", [seq as i64])?;
        if n > 0 {
            self.changed("notice", &seq.to_string(), "update");
        }
        Ok(n > 0)
    }

    /// The person says how useful a notice was. `useful` is remembered and
    /// it stays; `later` takes it away until `back_at`; `less` is
    /// remembered and it goes. False when there is no such notice, or it
    /// is not one that can be judged.
    pub fn notice_judge(&self, seq: u64, answer: &str, back_at: u64) -> Result<bool> {
        let back_at = if answer == "later" { back_at as i64 } else { 0 };
        let n = self.db().execute(
            &format!("UPDATE notices SET answer = ?2, back_at = ?3, done = CASE WHEN ?2 = 'less' THEN 1 ELSE done END WHERE seq = ?1 AND {JUDGED}"),
            rusqlite::params![seq as i64, answer, back_at],
        )?;
        if n > 0 {
            self.changed("notice", &seq.to_string(), "update");
        }
        Ok(n > 0)
    }

    /// What the box told them by itself in its looks since a moment, the
    /// latest first: titles, and what they made of it.
    pub fn told_since(&self, since: u64, limit: usize) -> Result<Vec<Told>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT d.at, coalesce(n.title, t.title, ''), coalesce(n.answer, ''),
                    EXISTS (SELECT 1 FROM chat c WHERE c.thread = d.thread AND c.who = 'you')
             FROM decisions d LEFT JOIN threads t ON t.id = d.thread
             LEFT JOIN notices n ON n.seq = (SELECT min(seq) FROM notices WHERE by = 'chat:' || d.thread)
             WHERE d.thread <> '' AND d.why IN ('time', 'news', 'asked') AND d.at >= ?1 ORDER BY d.id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map([since as i64, limit as i64], |r| {
            Ok(Told {
                at: r.get::<_, i64>(0)? as u64,
                title: r.get(1)?,
                answer: r.get(2)?,
                replied: r.get(3)?,
            })
        })?;
        let all: Vec<Told> = rows.collect::<rusqlite::Result<_>>()?;
        Ok(all.into_iter().filter(|t| !t.title.is_empty()).collect())
    }

    /// The workflows whose messages the person asked for less of since a
    /// moment, by id, the latest first.
    pub fn less_of(&self, since: u64) -> Result<Vec<String>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT substr(by, 10) FROM notices WHERE by LIKE 'workflow:%' AND answer = 'less' AND at >= ?1 GROUP BY by ORDER BY max(seq) DESC LIMIT 5",
        )?;
        let rows = stmt.query_map([since as i64], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What was asked under this name is answered or over: its notices
    /// are done with and offer no answers any more.
    pub fn notices_close(&self, run: &str) -> Result<()> {
        self.notices_done_for(run, false, &[])?;
        self.db().execute("UPDATE notices SET choices = '' WHERE run = ?1", [run])?;
        Ok(())
    }

    /// The names, each once, under which a question that starts with
    /// `prefix` is still before the person.
    pub fn notices_asking(&self, prefix: &str) -> Result<Vec<String>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT DISTINCT run FROM notices WHERE done = 0 AND choices != '' AND substr(run, 1, ?2) = ?1")?;
        let rows = stmt.query_map(rusqlite::params![prefix, prefix.len() as i64], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The person answered a run, or it ended: what it said before is
    /// done with, all of it or only what asked for an answer. `keep`
    /// are the notices it has only just sent.
    pub fn notices_done_for(&self, run: &str, only_asking: bool, keep: &[u64]) -> Result<()> {
        let seqs: Vec<i64> = {
            let db = self.db();
            let mut stmt = db.prepare("SELECT seq, choices FROM notices WHERE run = ?1 AND done = 0")?;
            let rows = stmt.query_map([run], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
            let all: Vec<(i64, String)> = rows.collect::<rusqlite::Result<_>>()?;
            all.into_iter()
                .filter(|(_, choices)| !only_asking || !choices.is_empty())
                .map(|(seq, _)| seq)
                .collect()
        };
        for seq in seqs.into_iter().filter(|s| !keep.contains(&(*s as u64))) {
            self.notice_done(seq as u64)?;
        }
        Ok(())
    }

    /// What the person still has before them: notices they are not done
    /// with, of the last day, newest first. One put off for later is
    /// away until then, and there for a day after.
    pub fn notices(&self, limit: usize) -> Result<Vec<Notice>> {
        Ok(self
            .notices_all(500)?
            .into_iter()
            .filter(|(n, done)| !done && n.at.max(n.back_at) + 86_400 > crate::now() && n.back_at <= crate::now())
            .map(|(n, _)| n)
            .take(limit)
            .collect())
    }

    /// The latest notices, newest first, each with whether the person is
    /// done with it.
    pub fn notices_all(&self, limit: usize) -> Result<Vec<(Notice, bool)>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT seq, at, title, text, by, run,
                    CASE WHEN notices.run LIKE 'device:%' OR EXISTS (SELECT 1 FROM workflow_runs r WHERE r.id = notices.run AND r.ended_at = 0)
                         THEN choices ELSE '' END, map, done,
                    CASE WHEN answer = 'later' AND back_at <= ?2 THEN '' ELSE answer END, back_at, {JUDGED}, picture, picks
             FROM notices ORDER BY seq DESC LIMIT ?1"
        ))?;
        let rows = stmt.query_map([limit as i64, crate::now() as i64], |r| {
            Ok((
                Notice {
                    seq: r.get::<_, i64>(0)? as u64,
                    at: r.get::<_, i64>(1)? as u64,
                    title: r.get(2)?,
                    text: r.get(3)?,
                    by: r.get(4)?,
                    run: r.get(5)?,
                    choices: r.get::<_, String>(6)?.split_whitespace().map(str::to_string).collect(),
                    map: serde_json::from_str(&r.get::<_, String>(7)?).ok(),
                    picture: r.get(12)?,
                    picks: serde_json::from_str(&r.get::<_, String>(13)?).unwrap_or_default(),
                    answer: r.get(9)?,
                    back_at: r.get::<_, i64>(10)? as u64,
                    judged: r.get(11)?,
                },
                r.get::<_, i64>(8)? != 0,
            ))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn last_seq(&self) -> Result<u64> {
        last_seq(&self.db())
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

    pub fn agent_grants_set(&self, agent_id: &str, grants: &[Grant]) -> Result<bool> {
        let n = self.db().execute(
            "UPDATE agents_info SET grants = ?2 WHERE agent_id = ?1 AND revoked = 0",
            params![agent_id, serde_json::to_string(grants)?],
        )?;
        Ok(n > 0)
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

    /// Keep what an assistant asked for and, word for word, what it was
    /// sent. It is kept inside the person's encrypted database, next to
    /// the data it describes: the last 5000 calls.
    pub fn log_access(&self, agent_id: &str, agent: &str, tool: &str, detail: &str, ok: bool, sent: &str) -> Result<()> {
        let kept: String = sent.chars().take(200_000).collect();
        let db = self.db();
        db.execute(
            "INSERT INTO access_log (at, agent_id, agent, tool, detail, ok, gave, bytes, sent) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                now() as i64,
                agent_id,
                agent,
                tool,
                detail,
                ok as i64,
                serde_json::to_string(&gave(sent))?,
                sent.len() as i64,
                kept
            ],
        )?;
        db.execute("DELETE FROM access_log WHERE id <= ?1", [db.last_insert_rowid() - 5000])?;
        Ok(())
    }

    pub fn access_log(&self, limit: usize) -> Result<Vec<AccessEntry>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT at, agent, tool, detail, ok, id, gave, bytes FROM access_log ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map([limit as i64], access_entry)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// What the box's own model used its tools for, the latest first:
    /// those from `from` until `until` that have every one of `words` in
    /// what was asked or in what came back.
    pub fn own_steps(&self, words: &[String], from: u64, until: u64, limit: usize) -> Result<Vec<sprite_proto::AccessSent>> {
        let db = self.db();
        // What the model itself was sent has no colon in its name; the pages it was shown are steps.
        let mut stmt = db.prepare(
            "SELECT at, agent, tool, detail, ok, id, gave, bytes, sent FROM access_log
             WHERE agent_id = 'model' AND (tool LIKE '%:%' OR tool = 'browse') AND tool NOT LIKE '%:what_i_did' AND at >= ?1 AND at < ?2 ORDER BY id DESC",
        )?;
        let rows = stmt.query_map([from as i64, until.min(i64::MAX as u64) as i64], |r| {
            Ok(sprite_proto::AccessSent {
                entry: access_entry(r)?,
                sent: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let step = row?;
            let all = format!("{} {} {}", step.entry.tool, step.entry.detail, step.sent).to_lowercase();
            if words.iter().all(|w| all.contains(&w.to_lowercase())) {
                out.push(step);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    /// One call, with everything that was sent.
    pub fn access_sent(&self, id: u64) -> Result<Option<sprite_proto::AccessSent>> {
        use rusqlite::OptionalExtension;
        Ok(self
            .db()
            .query_row(
                "SELECT at, agent, tool, detail, ok, id, gave, bytes, sent FROM access_log WHERE id = ?1",
                [id as i64],
                |r| {
                    Ok(sprite_proto::AccessSent {
                        entry: access_entry(r)?,
                        sent: r.get(8)?,
                    })
                },
            )
            .optional()?)
    }
}

/// A kind of problem as it is written in a row: the word the API uses.
fn problem_kind(kind: sprite_proto::ProblemKind) -> String {
    serde_json::to_value(kind).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

const MODEL_CALL: &str = "id, at, task, step, run, model, maker, tokens_in, tokens_out, cached, took_ms, stop, ok, error, tools, again, sent_chars";

fn model_call(r: &rusqlite::Row) -> rusqlite::Result<sprite_proto::ModelCall> {
    Ok(sprite_proto::ModelCall {
        id: r.get::<_, i64>(0)? as u64,
        at: r.get::<_, i64>(1)? as u64,
        task: r.get(2)?,
        step: r.get(3)?,
        run: r.get(4)?,
        model: r.get(5)?,
        maker: r.get(6)?,
        tokens_in: r.get::<_, i64>(7)? as u64,
        tokens_out: r.get::<_, i64>(8)? as u64,
        cached: r.get::<_, i64>(9)? as u64,
        took_ms: r.get::<_, i64>(10)? as u64,
        stop: r.get(11)?,
        ok: r.get::<_, i64>(12)? != 0,
        error: r.get(13)?,
        tools: serde_json::from_str(&r.get::<_, String>(14)?).unwrap_or_default(),
        again: r.get::<_, i64>(15)? != 0,
        sent_chars: r.get::<_, i64>(16)? as u64,
    })
}

fn access_entry(r: &rusqlite::Row) -> rusqlite::Result<AccessEntry> {
    Ok(AccessEntry {
        at: r.get::<_, i64>(0)? as u64,
        agent: r.get(1)?,
        tool: r.get(2)?,
        detail: r.get(3)?,
        ok: r.get::<_, i64>(4)? != 0,
        id: r.get::<_, i64>(5)? as u64,
        gave: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default(),
        bytes: r.get::<_, i64>(7)? as u64,
    })
}

/// What an answer to an assistant held, by title: every thing in it that
/// has one, at most 30.
fn gave(sent: &str) -> Vec<String> {
    fn walk(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::Array(list) => list.iter().for_each(|x| walk(x, out)),
            serde_json::Value::Object(map) => {
                let word = |k: &str| map.get(k).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
                if let Some(title) = word("title").or(word("name")).filter(|_| map.contains_key("id")) {
                    let line = match word("type").or(word("kind")) {
                        Some(kind) => format!("{kind}: {title}"),
                        None => title.to_string(),
                    };
                    if out.len() < 30 && !out.contains(&line) {
                        out.push(line);
                    }
                }
                map.values().for_each(|x| walk(x, out));
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    if let Ok(v) = serde_json::from_str(sent) {
        walk(&v, &mut out);
    }
    out
}

fn view_vv(view: &NoteView) -> Result<Vec<u8>> {
    unb64(&view.summary.vv).map_err(|e| anyhow!(e))
}

fn last_seq(db: &Connection) -> Result<u64> {
    Ok(db.query_row("SELECT coalesce(max(seq), 0) FROM changes", [], |r| r.get::<_, i64>(0))? as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(dir: &Path) -> Store {
        Store::open(&dir.join("p.db"), &[7; 32], true).unwrap()
    }

    #[test]
    fn a_conversation_quiet_for_a_month_is_archived() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let id = store.thread_add("The garden", "you").unwrap();
        store.chat_say(&id, "Hello", &[]).unwrap();
        let archived = || store.conversations("").unwrap()[0].archived;
        let said = |days: u64| {
            let at = (crate::now() - days * 86_400) as i64;
            store.db().execute("UPDATE chat SET at = ?1", [at]).unwrap();
        };
        said(29);
        assert!(!archived());
        said(31);
        assert!(archived());
        // Apps that have no archive to look in still list it.
        assert_eq!(store.threads().unwrap().len(), 1);
        // Brought back, it has another month.
        let back = sprite_proto::ThreadSet {
            id,
            archived: Some(false),
            conversation: false,
        };
        assert!(store.thread_set(&back).unwrap() && !archived());
    }

    #[test]
    fn a_store_from_before_the_archive_keeps_its_conversations() {
        let dir = tempfile::tempdir().unwrap();
        {
            let store = store(dir.path());
            store.chat_say("", "Hello", &[]).unwrap();
            store.chat_tell("", "Good morning").unwrap();
            let id = store.thread_add("The garden", "you").unwrap();
            store.chat_say(&id, "About the hedge", &[]).unwrap();
            store
                .db()
                .execute_batch(
                    "DELETE FROM threads WHERE id = ''; DROP TABLE chat_notes; DROP TABLE answered;
                     ALTER TABLE threads DROP COLUMN archived; ALTER TABLE threads DROP COLUMN back; ALTER TABLE threads DROP COLUMN card;",
                )
                .unwrap();
        }
        for _ in 0..2 {
            let store = store(dir.path());
            let mut all = store.conversations("").unwrap();
            all.sort_by(|a, b| a.id.cmp(&b.id));
            let titles: Vec<&str> = all.iter().map(|t| t.title.as_str()).collect();
            assert_eq!(titles, ["Earlier with Sprite", "The garden"]);
            assert!(all.iter().all(|t| !t.unread && !t.archived && t.card.is_empty()), "{all:?}");
            assert_eq!(store.chat("", 0, 10).unwrap().len(), 2);
        }
    }

    #[test]
    fn what_an_item_was_is_kept_when_it_changes_or_goes() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let put = |kind: &str, at: u64, title: &str, fields: &str| store.item_put("src_a", "", kind, "1", at, title, "words", fields).unwrap();
        let id = put("event", 1000, "Dentist", r#"{"place":"Elm Street","room":2}"#).unwrap();
        assert!(store.item_earlier(&id, 10).unwrap().is_empty());
        // The same again is no change; another time and place are.
        assert!(put("event", 1000, "Dentist", r#"{"place":"Elm Street","room":2}"#).is_none());
        put("event", 5000, "Dentist", r#"{"place":"Oak Lane","room":2,"note":"early"}"#).unwrap();
        let was = store.item_earlier(&id, 10).unwrap();
        assert_eq!((was.len(), was[0].at, was[0].title.as_str(), was[0].gone), (1, 1000, "Dentist", false));
        assert_eq!(
            serde_json::Value::Object(was[0].was.clone()),
            serde_json::json!({ "place": "Elm Street", "note": null })
        );
        assert_eq!(store.earlier_since("event", 0, 10, &[]).unwrap(), was);
        assert!(store.earlier_since("event", 0, 10, &["src_a".into()]).unwrap().is_empty());
        assert!(store.earlier_since("bill", 0, 10, &[]).unwrap().is_empty());

        // An event its source drops is remembered; a mail is not, nor what it was before.
        store.items_keep("src_a", "event", &[]).unwrap();
        let was = store.item_earlier(&id, 10).unwrap();
        assert_eq!(
            (was.len(), was[0].at, was[0].gone, was[0].was["place"].as_str()),
            (2, 5000, true, Some("Oak Lane"))
        );
        assert!(store.item(&id).unwrap().is_none());
        let mail = put("email", 1, "Hello", r#"{"text":"private","unread":true}"#).unwrap();
        put("email", 1, "Hello", r#"{"text":"private","unread":false}"#).unwrap();
        assert_eq!(store.item_earlier(&mail, 10).unwrap()[0].was.len(), 1, "only what changed is kept");
        store.items_keep("src_a", "email", &[]).unwrap();
        assert!(store.item_earlier(&mail, 10).unwrap().is_empty());

        // One that changes all day keeps the latest few; a source removed takes all of it along.
        let id = put("reading", 1, "Barrel", r#"{"n":0}"#).unwrap();
        for n in 1..60 {
            put("reading", 1, "Barrel", &format!(r#"{{"n":{n}}}"#)).unwrap();
        }
        let was = store.item_earlier(&id, 100).unwrap();
        assert_eq!((was.len() as i64, was[0].was["n"].as_i64()), (VERSIONS, Some(58)));
        store.source_remove("src_a").unwrap();
        let left: i64 = store.db().query_row("SELECT count(*) FROM item_versions", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 0);
    }

    /// Every way of reading items but the person's own app passes health
    /// over, but for the kinds they share.
    #[test]
    fn what_stays_on_the_box_is_read_only_where_the_person_shares_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        store.source_add("src_h", "health", "Health", "{}", "").unwrap();
        store.source_add("src_o", "other", "Other", "{}", "").unwrap();
        let put = |source: &str, kind: &str, n: u64| {
            let fields = format!(r#"{{"n":{n},"by_{source}":1}}"#);
            store.item_put(source, "", kind, kind, 1000, source, "walking", &fields).unwrap().unwrap()
        };
        put("src_h", "sleep", 1);
        let sleep = put("src_h", "sleep", 2);
        let heart = put("src_h", "health_heart", 4);
        let other = put("src_o", "sleep", 8);
        put("src_o", "health_heart", 16);
        // What each way of reading finds of a kind: how many, and from health.
        let sees = |kind: &str| {
            let kinds = [kind.to_string()];
            let mut found = vec![
                store.items_search("", &kinds, 0, 0, 10).unwrap().len(),
                store.items_search("walking", &kinds, 0, 0, 10).unwrap().len(),
                store.items_between(kind, 0, 9999, 10).unwrap().len(),
                store.items_latest(kind, 10).unwrap().len(),
                store.items_of(kind, 10).unwrap().len(),
                store.titles_between(kind, 0, 9999).unwrap().len(),
                store.item_counts().unwrap().iter().find(|(k, _)| k == kind).map_or(0, |(_, n)| *n as usize),
                store
                    .news_since(0, 10, &[])
                    .unwrap()
                    .0
                    .iter()
                    .find(|(k, ..)| k == kind)
                    .map_or(0, |(_, n, _)| *n as usize),
                store.news_ids(kind, 0, 9999, &[]).unwrap().len(),
                store.ask_sql(&format!("SELECT n FROM {kind}"), &kinds, &[]).unwrap().rows.len(),
                1 + store.kind_columns(kind).unwrap().iter().filter(|c| c.name == "by_src_h").count(),
            ];
            found.dedup();
            found
        };
        // Nothing is shared at first.
        assert_eq!((sees("sleep"), sees("health_heart")), (vec![1], vec![1]));
        assert!(store.item(&sleep).unwrap().is_none() && store.item(&other).unwrap().is_some());
        assert_eq!(store.source_items("src_h", "sleep", 10).unwrap().len(), 1);

        // Sleep is shared: that, and not the heart rate beside it.
        store.source_share("src_h", &["sleep".into()]).unwrap();
        assert_eq!((sees("sleep"), sees("health_heart")), (vec![2], vec![1]));
        assert!(store.item(&sleep).unwrap().is_some() && store.item(&heart).unwrap().is_none());
        let left_out = ["src_h".to_string()];
        assert_eq!(store.items_latest_without("sleep", 10, &left_out).unwrap().len(), 1);
        assert_eq!(
            store
                .ask_sql_without("SELECT n FROM sleep", &["sleep".into()], &[], &left_out)
                .unwrap()
                .rows
                .len(),
            1
        );

        // Taken back, it is closed again; and it was never kept twice.
        store.source_share("src_h", &[]).unwrap();
        assert_eq!(sees("sleep"), [1]);
        let kept: i64 = store.db().query_row("SELECT count(*) FROM item_versions", [], |r| r.get(0)).unwrap();
        assert_eq!(kept, 0);
        store.source_share("src_h", &["sleep".into()]).unwrap();
        store.source_remove("src_h").unwrap();
        assert!(store.source_shared("src_h").unwrap().is_empty());
    }

    #[test]
    fn a_notice_is_judged_put_off_or_wanted_less() {
        let dir = tempfile::tempdir().unwrap();
        let store = store(dir.path());
        let told = store.notice_add("The bin goes out", "", "workflow:wf_1").unwrap();
        let update = store.notice_add("An update is ready", "", "update").unwrap();
        let asks = store
            .notice_ask("Pay it?", "", "workflow:wf_1", "run_1", &["yes".into()], None, "", &[])
            .unwrap();
        let shown = || store.notices(10).unwrap().into_iter().map(|n| (n.seq, n.judged, n.answer)).collect::<Vec<_>>();
        assert_eq!(
            shown().iter().map(|n| (n.0, n.1)).collect::<Vec<_>>(),
            [(asks, false), (update, false), (told, true)]
        );
        assert!(!store.notice_judge(update, "less", 0).unwrap() && !store.notice_judge(asks, "less", 0).unwrap());

        assert!(store.notice_judge(told, "useful", 0).unwrap());
        assert_eq!(shown().last().unwrap(), &(told, true, "useful".to_string()));
        // Later: away, then back and open to another answer, also past its first day.
        assert!(store.notice_judge(told, "later", crate::now() + 60).unwrap());
        assert_eq!(shown().len(), 2);
        store
            .db()
            .execute("UPDATE notices SET at = at - 100000, back_at = back_at - 61 WHERE seq = ?1", [told as i64])
            .unwrap();
        assert_eq!(shown().last().unwrap(), &(told, true, String::new()));
        assert!(store.less_of(0).unwrap().is_empty());
        assert!(store.notice_judge(told, "less", 0).unwrap());
        assert_eq!((shown().len(), store.less_of(0).unwrap()), (2, vec!["wf_1".to_string()]));
    }
}
