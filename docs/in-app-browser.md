# In-app browser transport

The phone owns a persistent WebKit browser. The box requests bounded actions
through `browser::step`; the phone returns observations. This change adds no
model tools and does not change `mcp.rs` or `chat.rs`.

## Calling the seam

`BrowserStep` names the request (`id`), task (`session`), executor (`in_app`),
optional target device (empty means the only listening device), model name,
short explanation, confirmation requirement, and a tagged `BrowserOp`.
The caller supplies model attribution explicitly. The supplied Store must be
the exact open Store for the person, or the call is refused.

One session owns a person's browser at a time; it stays bound to its device
and executor. New sessions require a currently open poll. Multiple available
devices require an explicit device ID. Subsequent steps stay on the selected
device and time out if it stops answering. Sessions idle for ten minutes end.
Only one step can be outstanding; concurrent submissions are refused.

Actions are open, read, tap, type, select, scroll, back, wait, and close.
Targets use a document token and numeric reference returned by read. Type
replaces supported text-field contents, without synthetic Return. Select's
`value` is an exact visible option label; duplicate labels are unsupported.
Scroll uses CSS pixels (default three quarters of viewport, maximum 4096).
Wait is a delay of at most ten seconds, not a network-idle promise.

## Device API

All routes use the existing device signatures and unlocked per-person store.

- `GET /v1/browser/next?executor=in_app&wait=55`: JSON delivery or null.
- `POST /v1/browser/done`: `BrowserSeen`; repeat identical submissions safely.
- `POST /v1/browser/session`: `{session,executor,state}` where state is
  `paused`, `active`, or `ended`. End is idempotent for the owning device.
- `GET /v1/browser/sites`, `PUT /v1/browser/sites`: arrays of exact hosts.
- `GET /v1/browser/steps?session=&limit=100`: newest first; maximum 500.
- `GET /v1/browser/steps/{id}/shot`: authenticated 404. Pictures are disabled.

Only `in_app` is accepted now. A Safari executor needs its own lifecycle and
permissions, but does not need to be confused with the phone's embedded browser.
There is intentionally no HTTP endpoint for enqueueing model commands.

## Failure and delivery contract

Queueing is durable before dispatch. A delivery expires after 60 seconds, or
180 seconds when confirmation is required. The phone must not execute it after
expiry. Delivery is at least once; it is not permission to repeat the action.
The phone writes a local journal marker before executing, then a completed
result before posting it. Duplicate deliveries return that recorded outcome.

A successful result means the browser operation completed, not that a remote
business transaction succeeded. `execution` distinguishes `not_executed`,
`executed`, and `unknown`. A lost acknowledgement after dispatch is unknown.
Timeout, process/store restart, takeover, and close settle pending work without
replaying it. A restarted box ends sessions; start a new session and inspect
the page before deciding whether an action is needed again.

Results must match person, device, session and delivery. A conflicting or late
result cannot overwrite the terminal record. A reused ID with different input
is refused while its receipt is retained. Ended session IDs cannot reopen.
Sessions are capped at 500 steps, with close always available, so retention
never removes an active session's deduplication receipt.

## Persistence and data

Tables are added through Store initialization, with browser SQL isolated in
`browser.rs` to keep the shared store changes small. Browser results and access
log entries are finalized in one transaction. Raw pending command text is
removed when the step ends. History and browser access-log entries each keep
at most 500 entries. Session tombstones remain, so ended tasks cannot reopen.
Screenshots consume no storage in this version. Other tools' log retention is
unchanged.

Limits: 100 hosts, 20,000 outline characters, 128 KB result request, 8,000 bytes
of typed text, 1,000 bytes for a select label. URL query strings and fragments
are stripped from returned/logged URLs. The app excludes field values, blocks
password/payment/OTP fields and does not capture during manual takeover.
These are bounded protections: an arbitrary website can render secrets in
ordinary text, titles or paths. No universal secret-redaction claim is made.

Only HTTPS on the standard port is accepted, with exact host grants and no URL
credentials. Redirects and new-window requests are checked by the app. Allowed
pages can still load unrestricted subresources; this is a navigation permission,
not network isolation. Authentication hosts may require separate grants. Some
providers reject embedded sign-in entirely.

## Verification

Passed locally on Linux:

- `cargo check -p sprited --offline`.
- `cargo test -p sprited --lib browser::tests --offline`: timeout states,
  restart, ambiguous device selection, and retention.
- `cargo test -p sprited --test browser --test chat --test zero_connector --offline`:
  authenticated delivery/results, duplicate/conflicting requests, session
  exclusion, ownership, takeover, sites, payload limits, logs, plus existing
  chat and fixed-tool-list regressions.
- The companion app core's full tests against real TLS boxes, including a
  browser round trip and an operation while the browser poll is waiting.
- The bundled executor's Chromium fixtures: login, payment, same/cross-origin
  frames, long content, shadow DOM, typing, select, and stale references.
- Swift bindings generated from the compiled Rust core.

Clippy reports existing warnings in unrelated code; new browser Rust code has
no new warnings. Swift, the native WebKit tests, iOS and Catalyst compilation,
actual website sign-in, and interaction on a device have not run here. The app
CI configuration builds iOS and Catalyst and adds native WebKit tests. No CI,
TestFlight, deployment, or push was triggered by this implementation.
