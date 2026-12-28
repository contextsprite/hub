//! A Sprite note as a Loro CRDT document.
//!
//! The same code runs in `sprited` and, through `sprite-core`, in the iOS and
//! Android apps, so the hub and the phones can never disagree about a merge.
//!
//! Document layout:
//! - root map `props`: title and other fields, last write wins per field
//! - root map `authors`: Loro peer id -> writer name (`device:…`, `agent:…`)
//! - root movable list `blocks`: one map per block with `id`, `kind`,
//!   `level`, `checked` and a `text` container
//!
//! Block ids are stable, so an agent can say "insert after block b12" and a
//! task's checkbox is a field that never touches the text.

mod markdown;

use loro::cursor::{Cursor, PosType, Side};
use loro::{
    Container, ContainerTrait, ExportMode, Frontiers, LoroDoc, LoroMap, LoroMovableList, LoroText, LoroValue, UpdateOptions, ValueOrContainer, VersionVector,
};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};

pub use markdown::{parse_markdown, render_markdown};

const PROPS: &str = "props";
const AUTHORS: &str = "authors";
const BLOCKS: &str = "blocks";

#[derive(Debug, thiserror::Error)]
pub enum NoteError {
    #[error("no block with id {0}")]
    NoBlock(String),
    #[error("the text {find:?} is not in block {block}")]
    TextNotFound { block: String, find: String },
    #[error("position {offset} is outside block {block}")]
    BadOffset { block: String, offset: usize },
    #[error("unknown version; read the note again and retry")]
    UnknownVersion,
    #[error("the note data is damaged: {0}")]
    Corrupt(String),
    #[error(transparent)]
    Loro(#[from] loro::LoroError),
    #[error(transparent)]
    Encode(#[from] loro::LoroEncodeError),
}

pub type Result<T> = std::result::Result<T, NoteError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockKind {
    Paragraph,
    Heading,
    ListItem,
    Task,
    Quote,
    Code,
}

impl BlockKind {
    pub fn as_str(self) -> &'static str {
        match self {
            BlockKind::Paragraph => "paragraph",
            BlockKind::Heading => "heading",
            BlockKind::ListItem => "list_item",
            BlockKind::Task => "task",
            BlockKind::Quote => "quote",
            BlockKind::Code => "code",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "paragraph" => BlockKind::Paragraph,
            "heading" => BlockKind::Heading,
            "list_item" => BlockKind::ListItem,
            "task" => BlockKind::Task,
            "quote" => BlockKind::Quote,
            "code" => BlockKind::Code,
            _ => return None,
        })
    }
}

/// One block as read from a note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Block {
    pub id: String,
    pub kind: BlockKind,
    /// Heading level (1 to 6) or list indent (0 and up); 0 otherwise.
    pub level: u8,
    /// Only meaningful for tasks.
    pub checked: bool,
    pub text: String,
}

/// A block to insert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewBlock {
    #[serde(default = "default_kind")]
    pub kind: BlockKind,
    #[serde(default)]
    pub level: u8,
    #[serde(default)]
    pub checked: bool,
    #[serde(default)]
    pub text: String,
}

fn default_kind() -> BlockKind {
    BlockKind::Paragraph
}

/// Where a new or moved block goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Place {
    Start,
    End,
    After(String),
    Before(String),
}

/// One small change to a note. Agents send these over MCP, the editors make
/// them from keystrokes, and workflows use them for "append" and "tick".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Edit {
    InsertBlock {
        #[serde(rename = "at")]
        place: Place,
        #[serde(flatten)]
        block: NewBlock,
    },
    /// Replace a block's whole text. Applied as a diff, so unchanged parts
    /// keep their authors and concurrent edits to them survive.
    SetText {
        block: String,
        text: String,
    },
    /// Replace the first occurrence of `find` inside one block.
    ReplaceText {
        block: String,
        find: String,
        replace: String,
    },
    /// Insert at a UTF-16 offset (what `UITextView` and Android report).
    InsertText {
        block: String,
        offset: usize,
        text: String,
    },
    /// Delete `len` UTF-16 units from a UTF-16 offset.
    DeleteText {
        block: String,
        offset: usize,
        len: usize,
    },
    SetChecked {
        block: String,
        checked: bool,
    },
    SetKind {
        block: String,
        kind: BlockKind,
        #[serde(default)]
        level: u8,
    },
    MoveBlock {
        block: String,
        #[serde(rename = "at")]
        place: Place,
    },
    DeleteBlock {
        block: String,
    },
    SetTitle {
        title: String,
    },
    /// Set a typed field such as `status` or `due_at`; last write wins.
    SetField {
        key: String,
        value: String,
    },
}

/// What one import changed, so an editor can redraw only those blocks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Changed {
    /// Blocks whose text, kind or checkbox changed.
    pub blocks: Vec<String>,
    /// Blocks were added, removed or reordered.
    pub structure: bool,
    pub title: bool,
}

impl Changed {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && !self.structure && !self.title
    }
}

/// A position inside a block that stays on the same character while other
/// writers edit around it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Anchor(pub Vec<u8>);

pub struct Note {
    doc: LoroDoc,
    /// Blocks made by this handle, so ids differ inside one commit.
    made: AtomicU64,
}

impl Note {
    fn wrap(doc: LoroDoc) -> Self {
        Note { doc, made: AtomicU64::new(0) }
    }

    /// A new, empty note written by `author` as Loro peer `peer`.
    pub fn new(peer: u64, author: &str) -> Result<Self> {
        let note = Note::wrap(LoroDoc::new());
        note.set_writer(peer, author)?;
        Ok(note)
    }

    /// Open a stored note. `peer` must be an id this writer has only ever
    /// used on this copy of the note.
    pub fn open(snapshot: &[u8], peer: u64, author: &str) -> Result<Self> {
        let note = Note::wrap(LoroDoc::new());
        note.doc.import(snapshot)?;
        note.set_writer(peer, author)?;
        Ok(note)
    }

    /// Open a stored note only to read or merge; it must not be edited.
    pub fn open_read_only(snapshot: &[u8]) -> Result<Self> {
        let note = Note::wrap(LoroDoc::new());
        note.doc.import(snapshot)?;
        Ok(note)
    }

    fn set_writer(&self, peer: u64, author: &str) -> Result<()> {
        self.doc.set_peer_id(peer)?;
        let authors = self.doc.get_map(AUTHORS);
        let key = peer.to_string();
        let known = matches!(authors.get(&key), Some(ValueOrContainer::Value(LoroValue::String(s))) if s.as_str() == author);
        if !known {
            authors.insert(&key, author)?;
            self.doc.commit();
        }
        Ok(())
    }

    fn blocks_list(&self) -> LoroMovableList {
        self.doc.get_movable_list(BLOCKS)
    }

    fn block_map(&self, id: &str) -> Result<(usize, LoroMap)> {
        let list = self.blocks_list();
        for i in 0..list.len() {
            if let Some(ValueOrContainer::Container(Container::Map(m))) = list.get(i)
                && map_str(&m, "id").as_deref() == Some(id)
            {
                return Ok((i, m));
            }
        }
        Err(NoteError::NoBlock(id.to_string()))
    }

    fn block_text(&self, id: &str) -> Result<LoroText> {
        let (_, m) = self.block_map(id)?;
        text_of(&m).ok_or_else(|| NoteError::Corrupt(format!("block {id} has no text")))
    }

    pub fn title(&self) -> String {
        map_str(&self.doc.get_map(PROPS), "title").unwrap_or_default()
    }

    /// Typed fields such as `status` and `due_at`, sorted by name.
    pub fn fields(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        self.doc.get_map(PROPS).for_each(|k, v| {
            if let (Some(key), ValueOrContainer::Value(LoroValue::String(s))) = (k.strip_prefix("f:"), v) {
                out.push((key.to_string(), s.to_string()));
            }
        });
        out.sort();
        out
    }

    /// The title, or the start of the first non-empty block when none is set.
    pub fn display_title(&self) -> String {
        let t = self.title();
        if !t.trim().is_empty() {
            return t;
        }
        self.blocks()
            .into_iter()
            .map(|b| b.text.trim().to_string())
            .find(|t| !t.is_empty())
            .map(|t| t.chars().take(80).collect())
            .unwrap_or_default()
    }

    pub fn blocks(&self) -> Vec<Block> {
        let list = self.blocks_list();
        let mut out = Vec::with_capacity(list.len());
        for i in 0..list.len() {
            if let Some(ValueOrContainer::Container(Container::Map(m))) = list.get(i) {
                let Some(id) = map_str(&m, "id") else { continue };
                out.push(Block {
                    id,
                    kind: map_str(&m, "kind").and_then(|k| BlockKind::parse(&k)).unwrap_or(BlockKind::Paragraph),
                    level: map_i64(&m, "level").unwrap_or(0).clamp(0, 255) as u8,
                    checked: map_bool(&m, "checked").unwrap_or(false),
                    text: text_of(&m).map(|t| t.to_string()).unwrap_or_default(),
                });
            }
        }
        out
    }

    pub fn block(&self, id: &str) -> Result<Block> {
        self.blocks().into_iter().find(|b| b.id == id).ok_or_else(|| NoteError::NoBlock(id.to_string()))
    }

    pub fn to_markdown(&self) -> String {
        render_markdown(&self.blocks())
    }

    /// Who wrote as each Loro peer: `(peer, name)`.
    pub fn authors(&self) -> Vec<(u64, String)> {
        let mut out = Vec::new();
        self.doc.get_map(AUTHORS).for_each(|k, v| {
            if let (Ok(peer), ValueOrContainer::Value(LoroValue::String(s))) = (k.parse(), v) {
                out.push((peer, s.to_string()));
            }
        });
        out.sort();
        out
    }

    /// Apply edits as this note's writer. Returns the ids of new blocks, in
    /// order. All edits land in one commit; on an error none of them do.
    pub fn apply(&self, edits: &[Edit]) -> Result<Vec<String>> {
        // Check on a throwaway copy first, so a bad edit halfway through a
        // batch leaves this note untouched.
        if edits.len() > 1 {
            let trial = Note::wrap(self.doc.fork());
            trial.apply_unchecked(edits)?;
        }
        self.apply_unchecked(edits)
    }

    fn apply_unchecked(&self, edits: &[Edit]) -> Result<Vec<String>> {
        let mut created = Vec::new();
        for edit in edits {
            self.apply_one(edit, &mut created)?;
        }
        self.doc.commit();
        Ok(created)
    }

    fn place_index(&self, place: &Place) -> Result<usize> {
        Ok(match place {
            Place::Start => 0,
            Place::End => self.blocks_list().len(),
            Place::After(id) => self.block_map(id)?.0 + 1,
            Place::Before(id) => self.block_map(id)?.0,
        })
    }

    fn apply_one(&self, edit: &Edit, created: &mut Vec<String>) -> Result<()> {
        match edit {
            Edit::InsertBlock { place, block } => {
                let at = self.place_index(place)?;
                let id = self.new_block_id();
                let m = self.blocks_list().insert_container(at, LoroMap::new())?;
                m.insert("id", id.as_str())?;
                m.insert("kind", block.kind.as_str())?;
                m.insert("level", block.level as i64)?;
                m.insert("checked", block.checked)?;
                let t = m.insert_container("text", LoroText::new())?;
                if !block.text.is_empty() {
                    t.insert(0, &block.text)?;
                }
                created.push(id);
            }
            Edit::SetText { block, text } => {
                let t = self.block_text(block)?;
                if t.update(text, UpdateOptions::default()).is_err() {
                    // The diff ran out of time; replace the text instead.
                    let len = t.len_unicode();
                    t.splice(0, len, text)?;
                }
            }
            Edit::ReplaceText { block, find, replace } => {
                let t = self.block_text(block)?;
                let s = t.to_string();
                let Some(byte) = s.find(find.as_str()).filter(|_| !find.is_empty()) else {
                    return Err(NoteError::TextNotFound {
                        block: block.clone(),
                        find: find.clone(),
                    });
                };
                let pos = s[..byte].chars().count();
                t.splice(pos, find.chars().count(), replace)?;
            }
            Edit::InsertText { block, offset, text } => {
                let t = self.block_text(block)?;
                if *offset > t.len_utf16() {
                    return Err(NoteError::BadOffset {
                        block: block.clone(),
                        offset: *offset,
                    });
                }
                t.insert_utf16(*offset, text)?;
            }
            Edit::DeleteText { block, offset, len } => {
                let t = self.block_text(block)?;
                if offset + len > t.len_utf16() {
                    return Err(NoteError::BadOffset {
                        block: block.clone(),
                        offset: *offset,
                    });
                }
                t.delete_utf16(*offset, *len)?;
            }
            Edit::SetChecked { block, checked } => {
                self.block_map(block)?.1.insert("checked", *checked)?;
            }
            Edit::SetKind { block, kind, level } => {
                let (_, m) = self.block_map(block)?;
                m.insert("kind", kind.as_str())?;
                m.insert("level", *level as i64)?;
            }
            Edit::MoveBlock { block, place } => {
                let (from, _) = self.block_map(block)?;
                let mut to = self.place_index(place)?;
                if to > from {
                    to -= 1;
                }
                if to != from {
                    self.blocks_list().mov(from, to)?;
                }
            }
            Edit::DeleteBlock { block } => {
                let (i, _) = self.block_map(block)?;
                self.blocks_list().delete(i, 1)?;
            }
            Edit::SetTitle { title } => {
                self.doc.get_map(PROPS).insert("title", title.as_str())?;
            }
            Edit::SetField { key, value } => {
                self.doc.get_map(PROPS).insert(&format!("f:{key}"), value.as_str())?;
            }
        }
        Ok(())
    }

    fn new_block_id(&self) -> String {
        // Unique without coordination: this writer's peer id, how many
        // operations it has made, and how many blocks this handle has made.
        let peer = self.doc.peer_id();
        let counter = self.doc.oplog_vv().get(&peer).copied().unwrap_or(0) as u64;
        let made = self.made.fetch_add(1, Ordering::Relaxed);
        format!("b{}", base32(mix(mix(peer) ^ mix(counter.wrapping_add(made << 32) + 1))))
    }

    /// Apply edits from a writer who read the note at `version`, then merge
    /// them with everything written since. This is how an agent's `update`
    /// lands: the agent never sends a whole note, and nobody's change is lost.
    ///
    /// Each call writes as a fresh Loro peer recorded under `author`.
    pub fn apply_at(&self, version: &[u8], author: &str, edits: &[Edit]) -> Result<Vec<String>> {
        let frontiers = Frontiers::decode(version).map_err(|_| NoteError::UnknownVersion)?;
        // An empty version would mean "before the note existed", and bytes
        // that don't re-encode to themselves were never handed out by us.
        if frontiers.is_empty() || frontiers.encode() != version {
            return Err(NoteError::UnknownVersion);
        }
        let base = self.doc.frontiers_to_vv(&frontiers).ok_or(NoteError::UnknownVersion)?;
        let fork = Note::wrap(self.doc.fork_at(&frontiers).map_err(|_| NoteError::UnknownVersion)?);
        let peer = fork.doc.peer_id();
        fork.set_writer(peer, author)?;
        let created = fork.apply(edits)?;
        let updates = fork.doc.export(ExportMode::updates(&base))?;
        self.doc.import(&updates)?;
        Ok(created)
    }

    /// The exact version of this note, to hand to a reader who may edit later.
    pub fn version(&self) -> Vec<u8> {
        self.doc.oplog_frontiers().encode()
    }

    /// What this copy has seen, for asking another copy what it is missing.
    pub fn version_vector(&self) -> Vec<u8> {
        self.doc.oplog_vv().encode()
    }

    pub fn snapshot(&self) -> Result<Vec<u8>> {
        Ok(self.doc.export(ExportMode::snapshot())?)
    }

    /// Everything this copy has that a copy at `their_vv` lacks. An empty
    /// `their_vv` means everything.
    pub fn updates_since(&self, their_vv: &[u8]) -> Result<Vec<u8>> {
        let vv = if their_vv.is_empty() {
            VersionVector::default()
        } else {
            VersionVector::decode(their_vv).map_err(|_| NoteError::UnknownVersion)?
        };
        Ok(self.doc.export(ExportMode::updates(&vv))?)
    }

    /// True when a copy at `their_vv` already has everything this copy has.
    pub fn is_covered_by(&self, their_vv: &[u8]) -> bool {
        match VersionVector::decode(their_vv) {
            Ok(theirs) => {
                let ours = self.doc.oplog_vv();
                ours.iter().all(|(peer, n)| theirs.get(peer).copied().unwrap_or(0) >= *n)
            }
            Err(_) => false,
        }
    }

    /// The blocks a copy at `their_vv` had changed that this note, at
    /// `our_vv` before it took those changes in, has since deleted, as they
    /// read there. A deletion wins a merge; these are what it cost.
    pub fn lost(&self, our_vv: &[u8], their_vv: &[u8]) -> Result<Vec<Block>> {
        let decode = |vv: &[u8]| VersionVector::decode(vv).map_err(|_| NoteError::UnknownVersion);
        let (ours, theirs) = (decode(our_vv)?, decode(their_vv)?);
        let mut both = VersionVector::default();
        for (peer, n) in ours.iter() {
            let n = (*n).min(theirs.get(peer).copied().unwrap_or(0));
            if n > 0 {
                both.insert(*peer, n);
            }
        }
        let at = |vv: &VersionVector| -> Result<Vec<Block>> { Ok(Note::wrap(self.doc.fork_at(&self.doc.vv_to_frontiers(vv))?).blocks()) };
        let (before, now) = (at(&both)?, self.blocks());
        Ok(at(&theirs)?
            .into_iter()
            .filter(|b| !now.iter().any(|n| n.id == b.id) && before.iter().any(|a| a.id == b.id && a != b))
            .collect())
    }

    /// Merge updates or a snapshot from another copy.
    pub fn merge(&self, bytes: &[u8]) -> Result<Changed> {
        if bytes.is_empty() {
            return Ok(Changed::default());
        }
        let before = self.blocks();
        let title = self.title();
        self.doc.import(bytes)?;
        let after = self.blocks();
        let mut changed = Changed {
            title: title != self.title(),
            structure: before.len() != after.len() || before.iter().zip(&after).any(|(a, b)| a.id != b.id),
            blocks: Vec::new(),
        };
        for b in &after {
            match before.iter().find(|a| a.id == b.id) {
                Some(a) if a == b => {}
                _ => changed.blocks.push(b.id.clone()),
            }
        }
        Ok(changed)
    }

    /// Remember a UTF-16 position in a block (a caret or one end of a
    /// selection) before merging remote edits.
    pub fn anchor(&self, block: &str, utf16_offset: usize) -> Result<Anchor> {
        let t = self.block_text(block)?;
        let bad = || NoteError::BadOffset {
            block: block.to_string(),
            offset: utf16_offset,
        };
        let pos = t.convert_pos(utf16_offset, PosType::Utf16, PosType::Unicode).ok_or_else(bad)?;
        // An anchor at the end of the text sticks to the character before it,
        // so text another writer appends doesn't drag the caret along.
        let len = t.len_unicode();
        let cursor = if len > 0 && pos == len {
            t.get_cursor(pos - 1, Side::Right)
        } else {
            t.get_cursor(pos, Side::Left)
        };
        Ok(Anchor(cursor.ok_or_else(bad)?.encode()))
    }

    /// Where an anchor is now: `(block id, UTF-16 offset)`. `None` when its
    /// block was deleted.
    pub fn resolve(&self, anchor: &Anchor) -> Option<(String, usize)> {
        let cursor = Cursor::decode(&anchor.0).ok()?;
        let found = self.doc.get_cursor_pos(&cursor).ok()?.current;
        // A right-side anchor reports its character's own position.
        let pos = found.pos + usize::from(cursor.side == Side::Right && found.side == Side::Right);
        let list = self.blocks_list();
        for i in 0..list.len() {
            if let Some(ValueOrContainer::Container(Container::Map(m))) = list.get(i)
                && let Some(t) = text_of(&m)
                && t.id() == cursor.container
            {
                let offset = t.convert_pos(pos, PosType::Unicode, PosType::Utf16)?;
                return Some((map_str(&m, "id")?, offset));
            }
        }
        None
    }

    /// A new note from Markdown text.
    pub fn from_markdown(peer: u64, author: &str, title: &str, markdown: &str) -> Result<Self> {
        let note = Note::new(peer, author)?;
        let mut edits: Vec<Edit> = parse_markdown(markdown)
            .into_iter()
            .map(|block| Edit::InsertBlock { place: Place::End, block })
            .collect();
        if !title.is_empty() {
            edits.push(Edit::SetTitle { title: title.to_string() });
        }
        note.apply_unchecked(&edits)?;
        Ok(note)
    }
}

fn map_str(m: &LoroMap, key: &str) -> Option<String> {
    match m.get(key)? {
        ValueOrContainer::Value(LoroValue::String(s)) => Some(s.to_string()),
        _ => None,
    }
}

fn map_i64(m: &LoroMap, key: &str) -> Option<i64> {
    match m.get(key)? {
        ValueOrContainer::Value(LoroValue::I64(n)) => Some(n),
        _ => None,
    }
}

fn map_bool(m: &LoroMap, key: &str) -> Option<bool> {
    match m.get(key)? {
        ValueOrContainer::Value(LoroValue::Bool(b)) => Some(b),
        _ => None,
    }
}

fn text_of(m: &LoroMap) -> Option<LoroText> {
    match m.get("text")? {
        ValueOrContainer::Container(Container::Text(t)) => Some(t),
        _ => None,
    }
}

/// splitmix64 finaliser.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn base32(mut n: u64) -> String {
    const ALPHABET: &[u8] = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut out = Vec::with_capacity(13);
    for _ in 0..13 {
        out.push(ALPHABET[(n & 31) as usize]);
        n >>= 5;
    }
    String::from_utf8(out).expect("ascii")
}

#[cfg(test)]
mod tests;
