use super::*;

const PHONE: u64 = 11;
const HUB: u64 = 22;

fn para(text: &str) -> Edit {
    Edit::InsertBlock {
        place: Place::End,
        block: NewBlock {
            kind: BlockKind::Paragraph,
            level: 0,
            checked: false,
            text: text.into(),
        },
    }
}

/// Send each side what the other lacks, both ways.
fn sync(a: &Note, b: &Note) {
    let to_b = a.updates_since(&b.version_vector()).unwrap();
    let to_a = b.updates_since(&a.version_vector()).unwrap();
    b.merge(&to_b).unwrap();
    a.merge(&to_a).unwrap();
}

fn texts(n: &Note) -> Vec<String> {
    n.blocks().into_iter().map(|b| b.text).collect()
}

#[test]
fn phone_and_agent_edit_one_note_and_converge() {
    // The phone writes a note and syncs it to the hub.
    let phone = Note::new(PHONE, "device:phone").unwrap();
    let ids = phone.apply(&[para("Buy milk"), para("Call the plumber about the boiler")]).unwrap();
    let hub = Note::open(&phone.snapshot().unwrap(), HUB, "hub").unwrap();

    // An agent reads the note on the hub.
    let seen = hub.version();

    // Offline, the phone keeps typing in the first block and adds a third.
    phone
        .apply(&[
            Edit::InsertText {
                block: ids[0].clone(),
                offset: 8,
                text: " and eggs".into(),
            },
            para("Book the dentist"),
        ])
        .unwrap();

    // Meanwhile the agent edits the second block and adds a task, based on
    // what it read.
    hub.apply_at(
        &seen,
        "agent:claude",
        &[
            Edit::ReplaceText {
                block: ids[1].clone(),
                find: "plumber".into(),
                replace: "plumber (020 555 0100)".into(),
            },
            Edit::InsertBlock {
                place: Place::After(ids[1].clone()),
                block: NewBlock {
                    kind: BlockKind::Task,
                    level: 0,
                    checked: false,
                    text: "Ask for a quote".into(),
                },
            },
        ],
    )
    .unwrap();

    sync(&phone, &hub);

    assert_eq!(phone.blocks(), hub.blocks());
    let got = texts(&phone);
    assert_eq!(got[..2], ["Buy milk and eggs", "Call the plumber (020 555 0100) about the boiler"]);
    // Both added a block after the second one at the same time. Either order
    // is a correct merge; what matters is that both copies agree on it.
    let mut tail = got[2..].to_vec();
    tail.sort();
    assert_eq!(tail, ["Ask for a quote", "Book the dentist"]);
    let authors: Vec<String> = hub.authors().into_iter().map(|(_, a)| a).collect();
    assert!(authors.contains(&"agent:claude".to_string()));
    assert!(authors.contains(&"device:phone".to_string()));
}

#[test]
fn both_edit_the_same_block_and_both_survive() {
    let phone = Note::new(PHONE, "device:phone").unwrap();
    let id = phone.apply(&[para("The boiler is leaking")]).unwrap().remove(0);
    let hub = Note::open(&phone.snapshot().unwrap(), HUB, "hub").unwrap();
    let seen = hub.version();

    phone
        .apply(&[Edit::InsertText {
            block: id.clone(),
            offset: 0,
            text: "Urgent: ".into(),
        }])
        .unwrap();
    hub.apply_at(
        &seen,
        "agent:claude",
        &[Edit::ReplaceText {
            block: id.clone(),
            find: "leaking".into(),
            replace: "leaking from the pressure valve".into(),
        }],
    )
    .unwrap();
    sync(&phone, &hub);

    assert_eq!(texts(&phone), ["Urgent: The boiler is leaking from the pressure valve"]);
    assert_eq!(phone.blocks(), hub.blocks());
}

#[test]
fn a_remote_edit_does_not_move_the_caret() {
    let phone = Note::new(PHONE, "device:phone").unwrap();
    let ids = phone.apply(&[para("Shopping"), para("milk, eggs")]).unwrap();
    let hub = Note::open(&phone.snapshot().unwrap(), HUB, "hub").unwrap();

    // The caret sits after "milk" (UTF-16 offset 4) in the second block.
    let caret = phone.anchor(&ids[1], 4).unwrap();
    let end = phone.anchor(&ids[1], 10).unwrap();

    // Remote: text before the caret in the same block, a new block above,
    // and text appended at the very end.
    hub.apply_at(
        &hub.version(),
        "agent:claude",
        &[
            Edit::InsertText {
                block: ids[1].clone(),
                offset: 0,
                text: "oat ".into(),
            },
            Edit::InsertBlock {
                place: Place::Start,
                block: NewBlock {
                    kind: BlockKind::Heading,
                    level: 1,
                    checked: false,
                    text: "Saturday 🛒".into(),
                },
            },
            Edit::InsertText {
                block: ids[1].clone(),
                offset: 14,
                text: ", bread".into(),
            },
        ],
    )
    .unwrap();
    let changed = phone.merge(&hub.updates_since(&phone.version_vector()).unwrap()).unwrap();

    assert!(changed.structure);
    assert!(changed.blocks.contains(&ids[1]));
    assert_eq!(phone.block(&ids[1]).unwrap().text, "oat milk, eggs, bread");
    // Still after "milk", now at offset 8, in the same block.
    assert_eq!(phone.resolve(&caret), Some((ids[1].clone(), 8)));
    // The end-of-text caret stays after "eggs" rather than jumping past the
    // agent's appended text.
    assert_eq!(phone.resolve(&end), Some((ids[1].clone(), 14)));
}

#[test]
fn utf16_offsets_match_what_the_text_views_report() {
    let phone = Note::new(PHONE, "device:phone").unwrap();
    // "🛒" is two UTF-16 units.
    let id = phone.apply(&[para("🛒 list")]).unwrap().remove(0);
    phone
        .apply(&[Edit::InsertText {
            block: id.clone(),
            offset: 3,
            text: "my ".into(),
        }])
        .unwrap();
    assert_eq!(phone.block(&id).unwrap().text, "🛒 my list");
    phone
        .apply(&[Edit::DeleteText {
            block: id.clone(),
            offset: 0,
            len: 3,
        }])
        .unwrap();
    assert_eq!(phone.block(&id).unwrap().text, "my list");
    assert!(
        phone
            .apply(&[Edit::InsertText {
                block: id.clone(),
                offset: 99,
                text: "x".into()
            }])
            .is_err()
    );
}

#[test]
fn an_agent_may_write_twice_from_an_old_version() {
    // Each agent write is a fresh peer, so a second write based on a version
    // from before its first write can't clash with it.
    let hub = Note::new(HUB, "hub").unwrap();
    let id = hub.apply(&[para("one")]).unwrap().remove(0);
    let old = hub.version();
    hub.apply_at(
        &old,
        "agent:claude",
        &[Edit::InsertText {
            block: id.clone(),
            offset: 3,
            text: " two".into(),
        }],
    )
    .unwrap();
    hub.apply_at(&old, "agent:claude", &[para("three")]).unwrap();
    hub.apply_at(
        &old,
        "agent:claude",
        &[Edit::SetChecked {
            block: id.clone(),
            checked: true,
        }],
    )
    .unwrap();
    assert_eq!(texts(&hub), ["one two", "three"]);

    let copy = Note::open_read_only(&hub.snapshot().unwrap()).unwrap();
    assert_eq!(copy.blocks(), hub.blocks());
}

#[test]
fn a_bad_edit_in_a_batch_changes_nothing() {
    let hub = Note::new(HUB, "hub").unwrap();
    hub.apply(&[para("keep")]).unwrap();
    let before = hub.version();
    let err = hub.apply_at(
        &before,
        "agent:claude",
        &[
            para("new"),
            Edit::SetChecked {
                block: "nope".into(),
                checked: true,
            },
        ],
    );
    assert!(matches!(err, Err(NoteError::NoBlock(_))));
    assert_eq!(texts(&hub), ["keep"]);
    assert!(hub.apply(&[para("new"), Edit::DeleteBlock { block: "nope".into() }]).is_err());
    assert_eq!(texts(&hub), ["keep"]);
    assert!(matches!(hub.apply_at(b"junk", "agent:claude", &[para("x")]), Err(NoteError::UnknownVersion)));
    assert!(matches!(hub.apply_at(&[0, 0, 0], "agent:claude", &[para("x")]), Err(NoteError::UnknownVersion)));
    assert!(matches!(hub.apply_at(&[], "agent:claude", &[para("x")]), Err(NoteError::UnknownVersion)));
    // A version from another note is unknown here too.
    let other = Note::new(77, "x").unwrap();
    other.apply(&[para("elsewhere")]).unwrap();
    assert!(matches!(
        hub.apply_at(&other.version(), "agent:claude", &[para("x")]),
        Err(NoteError::UnknownVersion)
    ));
    assert_eq!(texts(&hub), ["keep"]);
}

#[test]
fn tasks_tick_without_touching_text_and_blocks_move() {
    let phone = Note::new(PHONE, "device:phone").unwrap();
    let ids = phone
        .apply(&[
            Edit::InsertBlock {
                place: Place::End,
                block: NewBlock {
                    kind: BlockKind::Task,
                    level: 0,
                    checked: false,
                    text: "bins".into(),
                },
            },
            para("second"),
            para("third"),
        ])
        .unwrap();
    assert_eq!(ids.iter().collect::<std::collections::HashSet<_>>().len(), 3, "ids differ inside one commit");
    let hub = Note::open(&phone.snapshot().unwrap(), HUB, "hub").unwrap();
    let seen = hub.version();

    phone
        .apply(&[Edit::InsertText {
            block: ids[0].clone(),
            offset: 0,
            text: "put out the ".into(),
        }])
        .unwrap();
    hub.apply_at(
        &seen,
        "workflow:chores",
        &[
            Edit::SetChecked {
                block: ids[0].clone(),
                checked: true,
            },
            Edit::MoveBlock {
                block: ids[2].clone(),
                place: Place::Start,
            },
        ],
    )
    .unwrap();
    sync(&phone, &hub);

    let blocks = phone.blocks();
    assert_eq!(
        blocks.iter().map(|b| b.text.as_str()).collect::<Vec<_>>(),
        ["third", "put out the bins", "second"]
    );
    assert!(blocks[1].checked);
    assert_eq!(phone.blocks(), hub.blocks());
}

#[test]
fn sync_is_idempotent_and_survives_a_restart() {
    let phone = Note::new(PHONE, "device:phone").unwrap();
    phone.apply(&[para("a"), Edit::SetTitle { title: "T".into() }]).unwrap();
    let stored = phone.snapshot().unwrap();
    let hub = Note::open(&stored, HUB, "hub").unwrap();

    // The same bytes again change nothing.
    assert!(hub.merge(&stored).unwrap().is_empty());
    assert!(phone.is_covered_by(&hub.version_vector()));

    phone.apply(&[para("b")]).unwrap();
    assert!(!phone.is_covered_by(&hub.version_vector()));
    let up = phone.updates_since(&hub.version_vector()).unwrap();
    assert!(!hub.merge(&up).unwrap().is_empty());
    assert!(hub.merge(&up).unwrap().is_empty());

    // Reopen from disk as the same writer and keep editing.
    let reopened = Note::open(&hub.snapshot().unwrap(), HUB, "hub").unwrap();
    reopened.apply(&[para("c")]).unwrap();
    assert_eq!(texts(&reopened), ["a", "b", "c"]);
    assert_eq!(reopened.title(), "T");
    reopened
        .apply(&[Edit::SetField {
            key: "status".into(),
            value: "done".into(),
        }])
        .unwrap();
    assert_eq!(reopened.fields(), [("status".to_string(), "done".to_string())]);
    assert_eq!(reopened.authors().len(), 2);
}

#[test]
fn markdown_round_trip() {
    let md = "# Boiler\n\nPressure drops overnight.\nStill warm.\n\n- [ ] call plumber\n- [x] bleed radiators\n  - upstairs only\n\n> he said\n> next week\n\n```\nbar 1.2\n```";
    let note = Note::from_markdown(HUB, "agent:claude", "Boiler notes", md).unwrap();
    let blocks = note.blocks();
    assert_eq!(
        blocks.iter().map(|b| (b.kind, b.level, b.checked)).collect::<Vec<_>>(),
        [
            (BlockKind::Heading, 1, false),
            (BlockKind::Paragraph, 0, false),
            (BlockKind::Task, 0, false),
            (BlockKind::Task, 0, true),
            (BlockKind::ListItem, 1, false),
            (BlockKind::Quote, 0, false),
            (BlockKind::Code, 0, false),
        ]
    );
    assert_eq!(note.to_markdown(), md);
    assert_eq!(note.title(), "Boiler notes");
    assert_eq!(Note::new(1, "x").unwrap().display_title(), "");
}

#[test]
fn edits_read_as_json() {
    let edits: Vec<Edit> = serde_json::from_str(
        r#"[
          {"op":"insert_block","at":{"after":"b1"},"kind":"task","text":"Ask for a quote"},
          {"op":"insert_block","at":"end","text":"plain"},
          {"op":"replace_text","block":"b1","find":"a","replace":"b"},
          {"op":"set_checked","block":"b2","checked":true},
          {"op":"set_title","title":"New"}
        ]"#,
    )
    .unwrap();
    assert_eq!(edits.len(), 5);
    assert!(matches!(&edits[0], Edit::InsertBlock { place: Place::After(id), block } if id == "b1" && block.kind == BlockKind::Task));
}

#[test]
fn a_caret_survives_deletion_of_the_text_around_it() {
    let phone = Note::new(PHONE, "device:phone").unwrap();
    let id = phone.apply(&[para("milk, eggs")]).unwrap().remove(0);
    let hub = Note::open(&phone.snapshot().unwrap(), HUB, "hub").unwrap();
    let mid = phone.anchor(&id, 7).unwrap(); // between "e" and "ggs"
    let end = phone.anchor(&id, 10).unwrap();

    // Remote deletes ", eggs", which holds both carets.
    hub.apply_at(
        &hub.version(),
        "agent:claude",
        &[Edit::DeleteText {
            block: id.clone(),
            offset: 4,
            len: 6,
        }],
    )
    .unwrap();
    phone.merge(&hub.updates_since(&phone.version_vector()).unwrap()).unwrap();
    assert_eq!(phone.block(&id).unwrap().text, "milk");
    assert_eq!(phone.resolve(&mid), Some((id.clone(), 4)));
    assert_eq!(phone.resolve(&end), Some((id.clone(), 4)));

    // Remote deletes the whole block: the caret has nowhere to be.
    hub.apply_at(&hub.version(), "agent:claude", &[Edit::DeleteBlock { block: id.clone() }])
        .unwrap();
    phone.merge(&hub.updates_since(&phone.version_vector()).unwrap()).unwrap();
    assert_eq!(phone.resolve(&mid), None);

    // An empty block can hold a caret too.
    let empty = phone.apply(&[para("")]).unwrap().remove(0);
    let a = phone.anchor(&empty, 0).unwrap();
    phone
        .apply(&[Edit::InsertText {
            block: empty.clone(),
            offset: 0,
            text: "hi".into(),
        }])
        .unwrap();
    assert!(matches!(phone.resolve(&a), Some((b, _)) if b == empty));
}
