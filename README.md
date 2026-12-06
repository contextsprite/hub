# ContextSprite hub

The ContextSprite box ("Sprite" for short): a local-first personal data hub that runs as one container
on a computer at home. Phones hold the keys; the box holds encrypted data
and gives agents such as Claude a small set of MCP tools over it.

Part of [ContextSprite](https://github.com/contextsprite): [hub](https://github.com/contextsprite/hub), [apps](https://github.com/contextsprite/apps), [cloud](https://github.com/contextsprite/cloud).

## What is here

| Crate | What it is |
|---|---|
| `crates/sprited` | The native host: encrypted store, keys in memory, the `/v1/` app API and the MCP server. |
| `crates/sprite-init` | Process 1 in the container. Starts `sprited` and restarts it if it dies. |
| `crates/sprite-notes` | Notes as Loro CRDTs: blocks, edits, merge, carets, Markdown. Shared with the apps. |
| `crates/sprite-proto` | The `/v1/` types, claim links and request signing. Shared with the apps. |
| `crates/sprite-mcp` | A small bridge so an agent on your computer (Claude Code, Claude Desktop) reaches the box over stdio. |
| `crates/sprite-testkit` | Test helpers: a box on a temporary folder, a stand-in phone, an MCP agent. |

`wit/` and `components/` are for the WASM components (workflow engine,
connectors, plugins) that arrive from slice 3.

## Try it

```sh
cargo test --workspace          # includes the zero-connector end-to-end run
deploy/smoke.sh podman          # or docker: fresh container, claim, restart, unlock
```

Run a box and claim it with the stand-in phone from `apps`:

```sh
podman run -d --name sprite -p 8443:8443 -e SPRITE_ADDR=<this-host>:8443 -v sprite-data:/data sprite:smoke
podman logs sprite              # claim code, box key, link and QR code
```

`deploy/compose.yaml` and `deploy/sprite.container` (Podman Quadlet) are the
two supported ways to keep it running.

## How it holds together (slice 1)

- **Keys.** The box writes no key to disk. Each person has their own
  SQLCipher database; the key is made when the box is claimed, returned to
  the phone, and sent back by the phone after every restart. Until then the
  API answers `423 {"state":"locked"}` and MCP tools answer one fixed sentence.
- **Pairing.** A fresh box prints an 8-character claim code (24 hours, five
  wrong tries pause claiming for ten minutes) and a link carrying the SHA-256
  of its certificate. The app trusts only that certificate from then on.
- **Devices** sign every request with an Ed25519 key. **Agents** each get
  their own token, with per-type read and write grants, and every tool call
  lands in the access log.
- **Notes** are Loro documents. An agent's `update` is applied at the version
  it read and merged, so a person typing at the same time loses nothing and
  their caret stays where it was.
- **MCP tools so far:** `schema`, `search`, `get`, `save`, `update`.
- **Assistants in the cloud** (Claude or ChatGPT on the web or a phone) sign
  in with OAuth as the MCP authorization spec describes: discovery metadata,
  dynamic client registration, PKCE, and access tokens that are refreshed.
  There is no password. The person taps "Connect an assistant" in the app,
  which opens a ten-minute window; an assistant that asks inside it appears
  in the app with the site it returns to and a four-character code that is
  also on the sign-in page, and gets in only on an answer signed by a paired
  device. This is off unless the box has a public address:

  ```
  SPRITE_PUBLIC_URL=https://sprite.example.net   # what assistants are given, plus /mcp
  SPRITE_PUBLIC_LISTEN=0.0.0.0:8080              # plain HTTP for a TLS front on the same machine
  ```

  The public listener serves sign-in and `/mcp` only, never the app API.

Not in slice 1, by design: device-wrapped keys and 30-day leases, key holding
and update swap in `sprite-init`, agent edits as suggestions, the other core
types, the relay.
