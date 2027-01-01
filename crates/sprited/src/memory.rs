//! What Sprite remembers in words: notes it writes and the person can
//! read and correct. Each matter on its mind has one, and one says how
//! the person likes things. What code acts on (a day to look again, how
//! heavy a matter is) stays beside them as fields; see `mind`.
//!
//! What the person wrote or changed in such a note is theirs: a rewrite
//! goes around it, and what they took out is not written again. To know
//! which is which, the text of every block Sprite wrote is kept: a block
//! that no longer reads so was changed by the person.
//!
//! These notes are of a kind of their own, `memory`. No assistant is
//! given it, and the box's own model changes them only through here.

use serde::{Deserialize, Serialize};
use sprite_notes::{Block, BlockKind, Edit, NewBlock, Place, parse_markdown};

use crate::store::{MEMORY, NoteView, Store};

const BY: &str = "sprite";
/// The most a note of Sprite's may say, so that it stays worth reading.
pub const MOST: usize = 2_500;
/// So many of the blocks the person took out are remembered.
const GONE: usize = 20;

/// What Sprite wrote in one note.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Written {
    /// The note's id; empty: there is none yet.
    pub note: String,
    pub title: String,
    /// The blocks it wrote, by id, as it wrote them.
    pub blocks: Vec<(String, String)>,
    /// What it wrote and the person took out.
    pub gone: Vec<String>,
}

/// A note as it reads now.
#[derive(Clone, Debug, Default)]
pub struct Open {
    pub title: String,
    pub text: String,
    pub blocks: Vec<Block>,
    /// The blocks that are the person's, or that they changed.
    pub theirs: Vec<String>,
    /// When it was last changed, if the person changed it since Sprite wrote.
    pub changed: Option<u64>,
}

fn same(a: &str, b: &str) -> bool {
    a.split_whitespace().eq(b.split_whitespace())
}

fn mine(w: &Written, b: &Block) -> bool {
    w.blocks.iter().any(|(id, text)| *id == b.id && *text == b.text)
}

fn view(store: &Store, w: &Written) -> Result<Option<NoteView>, String> {
    if w.note.is_empty() {
        return Ok(None);
    }
    let view = store.note(&w.note).map_err(|e| e.to_string())?;
    Ok(view.filter(|v| !v.summary.archived && v.summary.kind == MEMORY))
}

pub fn read(store: &Store, w: &Written) -> Result<Option<Open>, String> {
    let Some(view) = view(store, w)? else { return Ok(None) };
    let blocks: Vec<Block> = view.note.blocks().into_iter().filter(|b| !b.text.trim().is_empty()).collect();
    let theirs: Vec<String> = blocks.iter().filter(|b| !mine(w, b)).map(|b| b.id.clone()).collect();
    let took = w.blocks.iter().any(|(id, _)| !blocks.iter().any(|b| b.id == *id));
    let changed = took || !theirs.is_empty() || view.note.title() != w.title;
    Ok(Some(Open {
        title: view.note.display_title(),
        text: view.note.to_markdown().trim().to_string(),
        blocks,
        theirs,
        changed: changed.then_some(view.summary.updated_at),
    }))
}

/// Write the note afresh, around what is the person's. Gives back those
/// of their blocks the new text left out or said otherwise: they stand.
pub fn write(store: &Store, w: &mut Written, title: &str, text: &str) -> Result<Vec<String>, String> {
    let fail = |e: anyhow::Error| e.to_string();
    let Some(before) = view(store, w)? else {
        let made = store.note_create(MEMORY, title, text, &[], BY).map_err(fail)?;
        *w = Written {
            note: made.summary.id.clone(),
            title: title.to_string(),
            blocks: made.note.blocks().into_iter().map(|b| (b.id, b.text)).collect(),
            gone: std::mem::take(&mut w.gone),
        };
        return Ok(Vec::new());
    };
    let there = before.note.blocks();
    for (id, text) in &w.blocks {
        if !there.iter().any(|b| b.id == *id) && !w.gone.contains(text) {
            w.gone.push(text.clone());
        }
    }
    let over = w.gone.len().saturating_sub(GONE);
    w.gone.drain(..over);

    // The new text is laid along the blocks that stay: those that read
    // the same, whoever wrote them. What is new goes after the one before it.
    let mut stay: Vec<&Block> = Vec::new();
    let mut runs: Vec<(Place, Vec<NewBlock>)> = vec![(Place::Start, Vec::new())];
    for block in parse_markdown(text).into_iter().filter(|b| !b.text.trim().is_empty()) {
        if w.gone.iter().any(|g| same(g, &block.text)) {
            continue;
        }
        let as_it_is = there.iter().find(|b| same(&b.text, &block.text) && !stay.iter().any(|s| s.id == b.id));
        if let Some(b) = as_it_is {
            stay.push(b);
            runs.push((Place::After(b.id.clone()), Vec::new()));
        } else if let Some((_, run)) = runs.last_mut() {
            run.push(block);
        }
    }
    let mut edits: Vec<Edit> = Vec::new();
    for (place, run) in runs {
        // Each is put right behind the same block: the last one first.
        edits.extend(run.into_iter().rev().map(|block| Edit::InsertBlock { place: place.clone(), block }));
    }
    let left: Vec<&Block> = there.iter().filter(|b| !stay.iter().any(|s| s.id == b.id)).collect();
    edits.extend(left.iter().filter(|b| mine(w, b)).map(|b| Edit::DeleteBlock { block: b.id.clone() }));
    // A title they gave it stays too.
    let named = before.note.title() == w.title;
    if named && title != w.title {
        edits.push(Edit::SetTitle { title: title.to_string() });
        w.title = title.to_string();
    }
    let theirs = left
        .iter()
        .filter(|b| !mine(w, b) && !b.text.trim().is_empty())
        .map(|b| b.text.clone())
        .collect();
    if !edits.is_empty() {
        put(store, w, &before, &edits)?;
    }
    Ok(theirs)
}

/// Make the edits, and keep which blocks are Sprite's after them.
fn put(store: &Store, w: &mut Written, before: &NoteView, edits: &[Edit]) -> Result<(), String> {
    let (after, made) = store.note_edit(&w.note, &before.note.version(), edits, None, BY).map_err(|e| e.to_string())?;
    let blocks = after.note.blocks().into_iter();
    w.blocks = blocks.filter(|b| made.contains(&b.id) || mine(w, b)).map(|b| (b.id, b.text)).collect();
    Ok(())
}

/// One more line at the end, as a list item or a paragraph.
pub fn add(store: &Store, w: &mut Written, line: &str, kind: BlockKind) -> Result<(), String> {
    let before = view(store, w)?.ok_or("the note is gone")?;
    let block = NewBlock {
        kind,
        level: 0,
        checked: false,
        text: line.to_string(),
    };
    put(store, w, &before, &[Edit::InsertBlock { place: Place::End, block }])
}

/// Take one block out, whoever wrote it: only on the person's word.
pub fn take_out(store: &Store, w: &mut Written, block: &str) -> Result<(), String> {
    let before = view(store, w)?.ok_or("the note is gone")?;
    put(store, w, &before, &[Edit::DeleteBlock { block: block.to_string() }])?;
    w.blocks.retain(|(id, _)| id != block);
    Ok(())
}

/// Off the lists; what it says is kept.
pub fn archive(store: &Store, w: &Written) -> Result<(), String> {
    if let Some(v) = view(store, w)? {
        store.note_edit(&w.note, &v.note.version(), &[], Some(true), BY).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Bring back a note that was archived.
pub fn bring_back(store: &Store, w: &Written) -> Result<(), String> {
    // An archived note is not one to read, so it is asked for as it is.
    if let Some(v) = store.note(&w.note).map_err(|e| e.to_string())? {
        store.note_edit(&w.note, &v.note.version(), &[], Some(false), BY).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(store: &Store, w: &Written) -> String {
        read(store, w).unwrap().unwrap().text
    }

    fn edit(store: &Store, w: &Written, edits: &[Edit]) {
        let v = store.note(&w.note).unwrap().unwrap();
        store.note_edit(&w.note, &v.note.version(), edits, None, "device:phone").unwrap();
    }

    #[test]
    fn a_rewrite_goes_around_what_the_person_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("p.db"), &[7; 32], true).unwrap();
        let mut w = Written::default();
        write(&store, &mut w, "The lamp", "You sent it back.\n\nThe shop is slow.\n\nIt was a gift.").unwrap();
        assert!(read(&store, &w).unwrap().unwrap().changed.is_none());

        let ids: Vec<String> = w.blocks.iter().map(|(id, _)| id.clone()).collect();
        edit(
            &store,
            &w,
            &[
                Edit::SetText {
                    block: ids[1].clone(),
                    text: "The shop is closed until May.".into(),
                },
                Edit::DeleteBlock { block: ids[2].clone() },
                Edit::InsertBlock {
                    place: Place::Start,
                    block: NewBlock {
                        kind: BlockKind::Paragraph,
                        level: 0,
                        checked: false,
                        text: "I want a voucher, not money.".into(),
                    },
                },
            ],
        );
        let open = read(&store, &w).unwrap().unwrap();
        assert!(open.changed.is_some() && open.theirs.len() == 2, "{open:?}");

        // It leaves one of theirs out, contradicts another and brings back
        // what they took out.
        let kept = write(
            &store,
            &mut w,
            "The lamp",
            "I want a voucher, not money.\n\nThey wrote back today.\n\nThe shop is slow.\n\nIt was a gift.",
        )
        .unwrap();
        assert_eq!(kept, ["The shop is closed until May."]);
        let now = text(&store, &w);
        assert!(
            now.starts_with("I want a voucher, not money.\n\nThey wrote back today.\n\nThe shop is slow."),
            "{now}"
        );
        assert!(
            now.contains("The shop is closed until May.") && !now.contains("gift") && !now.contains("sent it back"),
            "{now}"
        );

        // The same text again changes nothing, and what is its own still goes.
        let version = store.note(&w.note).unwrap().unwrap().note.version();
        write(&store, &mut w, "The lamp", &now).unwrap();
        assert_eq!(store.note(&w.note).unwrap().unwrap().note.version(), version);
        write(&store, &mut w, "The lamp is settled", "Done.").unwrap();
        let open = read(&store, &w).unwrap().unwrap();
        assert_eq!((open.title.as_str(), open.blocks.len()), ("The lamp is settled", 3), "{}", open.text);
    }

    #[test]
    fn what_they_changed_out_of_reach_is_not_lost_to_a_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("p.db"), &[7; 32], true).unwrap();
        let mut w = Written::default();
        write(&store, &mut w, "The lamp", "You sent it back.\n\nThe shop is slow.").unwrap();
        let (block, other) = (w.blocks[0].0.clone(), w.blocks[1].0.clone());
        // The phone has it, and is out of reach when they write in it.
        let there = store.note(&w.note).unwrap().unwrap().note;
        let phone = sprite_notes::Note::open(&there.snapshot().unwrap(), 42, "device:phone").unwrap();
        let had = there.version_vector();
        phone
            .apply(&[Edit::SetText {
                block,
                text: "I sent it back on the third.".into(),
            }])
            .unwrap();
        write(&store, &mut w, "The lamp", "Nothing came yet.").unwrap();
        let sync = |have: &sprite_notes::Note, since: &[u8]| {
            store
                .note_sync(&w.note, MEMORY, &have.version_vector(), &have.updates_since(since).unwrap(), "device:phone")
                .unwrap()
        };
        let (back, _) = sync(&phone, &had);
        phone.merge(&back).unwrap();
        let now = text(&store, &w);
        assert!(
            now.contains("Nothing came yet.") && now.contains("I sent it back on the third.") && !now.contains("slow"),
            "{now}"
        );
        assert_eq!(phone.to_markdown().trim(), now);
        // Once: a second sync brings back nothing more.
        sync(&phone, &phone.version_vector());
        assert_eq!(text(&store, &w), now);
        assert!(!phone.blocks().iter().any(|b| b.id == other));
    }
}
