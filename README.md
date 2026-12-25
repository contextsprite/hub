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

## A lost device, or every device lost

Three commands on the box's own machine help a person who has lost a
device. They talk to the running box over a socket in its data folder
(`console.sock`, for the box's account only); none of it is on the network.

```sh
podman exec sprite sprited devices               # the person's devices and their ids
podman exec sprite sprited remove-device <id>    # take a lost one off: it can do nothing more
podman exec sprite sprited join-code             # a code and link that let one new device in
podman exec sprite sprited --version             # which sprited that is; it starts nothing
```

With Docker it is `docker exec <container> sprited join-code`, and so on.
The command runs inside the container: there is no `sprited` on the host.
It runs the release the box runs, also after the box has updated itself.

An image from 0.2.13 or before has no `sprited` on its path, and an update
from the app does not add one: it swaps only the box's own program. The
installed release is `/data/updates/current/sprited`, but it cannot be run
from there: only the box's account may read it and nobody may execute it.
Replacing the image is the lasting fix. Until then, copy the release out and
run the copy in a container of its own, from the same image, as the box's
account, with the box's data and no network:

```sh
podman cp sprite:/data/updates/current/sprited ./sprited-current
chmod 755 ./sprited-current
podman run --rm --network none --user 65532:65532 \
  -v sprite-data:/data -v "$PWD/sprited-current:/sprited-current:ro" \
  --entrypoint /sprited-current <image> join-code
```

With Docker it is the same with `docker cp <container>:...` and `docker run`.
`<image>` is the image the box was started from and `sprite-data` the volume
that holds its data. The copy is stale after the box's next update: copy it
out again then.

A box that has never updated has no such file; there the image's own is
`/usr/lib/sprite/sprited`, which knows these commands from 0.2.12 on. Do
not run one older than that with anything after its name: it does not know
the commands and tries to start a second box.

Outside a container, run `sprited` with the
same `SPRITE_DATA` and as the same account as the box. With several people
on the box, name the one meant by id: `sprited devices <person-id>` (run
it without one to see the ids).

- The list and removal work whether the person's data is open or locked.
- A join code is printed only while that person's data is open, since only
  then does the box have the keys a new device needs. It is good for one
  device and ten minutes. Locked, the command says so and prints nothing.
- So with every device lost, do not restart the box: print a join code
  while it is still open and join a new device with it. Then remove the
  lost ones. Once the data is locked and no device is left, nothing opens it.
- The box runs without these commands, and says so when it starts, if its
  data folder belongs to another account or others can write to it.

Design and reasons: `docs/design/devices.md`, "The box's console".

## Things at home, firewalls and VPNs

A plugin for something in the home, such as Home Assistant, reaches only
the one address the person gives, and only if that address is on a home
network (192.168.x, 10.x, 172.16-31.x, or a unique local IPv6 one). An
address in the range a VPN such as Tailscale gives its devices
(100.64.0.0/10) is taken too, but only when the box is seen to be on a
VPN: it would speak from such an address itself, or the name server it
was handed is the VPN's own (Tailscale's MagicDNS). Some internet
providers use the same range, which is why it is not taken blindly.

If the thing runs on the same machine as the box and that machine has a
firewall, the box's container counts as an incoming caller and is turned
away unless a rule lets it in. The sign is a plugin saying the thing
could not be reached while the machine itself reaches it. With `ufw` and
Docker's default network, for Home Assistant on port 8123:

```sh
sudo ufw allow in on docker0 to any port 8123 proto tcp
```

This opens the port to containers on that machine only. Under Podman or
a network of your own, name that network's interface in place of
`docker0`.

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

## Restarts and updates (slice 2, in progress)

- **Leases.** A phone can unlock the box after a restart without its person.
  When a lease is made, the box locks its copy of the person's keys under a
  lease key that only that phone holds, and keeps the copy for 30 days. After
  a restart the phone sends the lease key, sealed to a key the box made at
  that start, together with the next lease key; the box unlocks and locks its
  copy again under the next one. An old lease key opens nothing, and
  "Lock now" deletes the lease. What is on the box's disk never opens the
  data on its own.
- **Waking the phone.** The box asks a push relay to wake leased devices
  (`SPRITE_PUSH_URL`). The request carries a push token and a kind, nothing
  the box holds. The relay also says which public network it sees the box
  on, which the phone compares with where the box was when the lease was
  made before it answers without asking.
- **Updates that lock nobody.** `sprite-init` keeps the unlocked keys in
  memory and outlives `sprited`. The admin's phone starts an update;
  `sprited` downloads the release (`SPRITE_UPDATE_URL`) and asks for a swap;
  `sprite-init` checks the signature against the release keys in the
  read-only image, runs exactly the bytes it checked, and puts the previous
  version back if the new one does not report ready within 20 seconds or
  keeps stopping. A release must carry a higher counter than what runs, so
  an old signed release cannot be replayed. With no release keys in the
  image, a box installs no updates.
- **Looking for updates.** A box that can update itself asks its update
  address for the newest release two minutes after it starts and every six
  hours after that. A release it has not mentioned before becomes a notice
  for the admin, with a push to their phone. It installs nothing by itself.
- **Releases** are made with `sprite-release` (`keygen`, `sign`, `verify`).
  A release is a version tag: set the version in `Cargo.toml`, tag that
  commit `v<version>` and push the tag. CI tests it, publishes the image
  (`:latest`, `:<version>`), signs the two binaries from that image and
  puts them in a GitHub release on the tag, which is where the image looks
  (`SPRITE_UPDATE_URL`). A push to `main` starts nothing; pull requests
  are tested. The signing job runs only when the repository has the
  secret `SPRITE_RELEASE_KEY`, and a box trusts only the public keys in
  `deploy/release.keys`, which the image carries. An image built as a
  release carries its version and counter (`SPRITE_RELEASE_VERSION`,
  `SPRITE_RELEASE_COUNTER`, build arguments), so a box started from it
  knows what it runs.

Not here yet: the push relay itself and the pass-through relay (they live in
`cloud`), full TUF metadata around releases, the sealed inbox for data that
arrives while locked, agent edits as suggestions, the other core types.
