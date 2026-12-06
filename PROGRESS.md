# Sprite hub: progress

Friends beta, Dec 6 – Mar 7. Milestones and issues are on GitHub: slices
1, 2, 3, 6, 8, 9, 10 in `sprite-hub`; slices 4, 5, 7 in `sprite-apps`.

## Resume here

Slice 1 (note on phone → Claude edits via MCP → merge, no connectors) works
end to end on Linux with the real app core standing in for the phone. What
is left of slice 1 needs a Mac and a phone:

1. Give `sprite-apps` CI read access to the shared crates (decision open:
   deploy key on `sprite-hub`, or a `sprite-common` repo).
2. Get the `ios` and `android` CI jobs green. Neither the XCFramework, the
   app, nor the AAR has been built anywhere yet.
3. Run the app on a phone against a box and do the caret check below by hand.
4. S2 (WASM IMAP IDLE spike, issue #13) has not been started.

## Spike S1: Loro in the shared core — 2026-12-06

**Question.** Can notes be Loro documents in one Rust core, bound to Swift
and Kotlin, such that a phone and an agent edit the same note and converge,
and a remote edit never moves the caret in a `UITextView`? Fallback: Automerge.

**Verdict so far: pass on everything that can be checked without Apple or
Android toolchains. Stay on Loro; the fallback is not needed.** Three of the
pass criteria are still unverified and are listed as such.

| Criterion | Result | How it was checked |
|---|---|---|
| Phone and agent converge | **Pass** | `sprite-notes` tests; `sprited/tests/zero_connector.rs`; `sprite-apps/core/tests/slice1.rs` (real core, real box, agent over MCP, same Markdown on both sides) |
| A remote edit doesn't move the caret | **Pass in the core; not yet seen on a device** | Carets are Loro cursors (`anchor` / `resolve`). Tests cover edits before, after and around the caret, deletion of the text it sits in, and UTF-16 offsets with emoji. The `UITextView` wiring exists (`ios/Sprite/NoteView.swift`) but has never been compiled or run |
| Core binds to Swift and Kotlin | **Pass for generation only** | UniFFI 0.33 generates both from the Linux build (`scripts/gen-bindings.sh`). Neither binding has been compiled |
| Core builds as an XCFramework | **Not verified** | `scripts/build-ios.sh` and the `ios` CI job are written, never run |
| Core builds as an AAR | **Not verified** | `scripts/build-android.sh`, `android/core` and the `android` CI job are written, never run |

**What we learned.**

- Agent writes need their own Loro peer. An agent edits "at the version it
  read", so each `update` forks the note at that version with a fresh peer
  id, applies the edits, and merges. Reusing one peer id for writes from two
  old versions would corrupt the history. Cost: one peer per agent write in
  the version vector; fine for notes, worth watching on very busy ones.
- Versions handed to agents are Loro frontiers, base64. Empty or malformed
  ones are refused rather than read as "the beginning".
- Offsets are UTF-16 everywhere, which is what `UITextView` and Android's
  `EditText` report, so the shells do no conversion.
- A cursor at the end of a block needs care: Loro anchors it to the last
  character's right side, and resolving has to add one. Covered by a test.
- A plain text view only reports its whole text, and can be a moment behind
  the note when an agent's edit merges between keystrokes. Overwriting the
  block with the view's text would silently undo the agent. `apply_lines` in
  the core diffs against what the view was showing and carries the change
  over to the note as it is now; tested for that race.
- Concurrent inserts at the same position land in either order, but the same
  order on every copy. Tests assert agreement, not an order.

**To finish the spike (needs a Mac and an iPhone).** Open a note with the
keyboard up and the caret mid-word; from Claude, change text before the
caret, after it, and in another block; then select a range and repeat. Pass
is: text updates, caret and selection stay on the same characters, and
nothing typed is lost, including while composing with a Pinyin or Kana keyboard.

## Slice 1 status

| Row | Status |
|---|---|
| 1.0 Spike S1 | Core passes; device checks open (above) |
| 1.1 Workspace + CI | Hub: Linux x86-64 and ARM64 green. Apps: written, blocked on repo access; XCFramework and AAR never built |
| 1.2 Container image | `sprite-init` is process 1, non-root, read-only root. Fresh box claimed, restarted and unlocked on Podman locally and on Docker in CI |
| 1.3 Store | SQLCipher, one database per person plus the household file; notes are Loro documents; survive restart; no plaintext on disk (tested) |
| 1.4 MCP | `schema`, `search`, `get`, `save`, `update`; per-agent tokens with grants; access log; stdio bridge `sprite-mcp` |
| 1.5 Core client + pairing + notes list | Core and terminal phone work. Pairing is by link or typed code; the app relies on the system camera opening the `sprite://` link, there is no in-app scanner yet. iOS screens written, not built |
| 1.6 Zero-connector CI run | In `cargo test` on every push |

## Deliberately not in slice 1

- Device-wrapped keys and the 30-day lease: for now the box makes the data
  key at claim, hands it to the phone, and the phone sends it back to unlock.
- `sprite-init` holding keys across a `sprited` swap, updates and rollback.
- Agent edits as suggestions, undo, notes in the household space.
- The other core types and the other 14 MCP tools.
