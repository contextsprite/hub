# One person's Sprite on all their devices

Status: agreed on 2026-12-24, with every recommendation below taken as written
except question 2's default (see below). The box's side (cards 1 to 3 and 6) is
built: join code, enrolment by code and by the person key, keys handed over once,
list, rename and remove, and "Ask me on another device first" (question 2; see
"Joining through the person key"). The box's console (question 8, card 11) is
built too: see "The box's console".

Changed after review of the built code (2026-12-24):
- "Ask me on another device first" is **on by default** for every person,
  existing and new. This is the owner's decision (2026-12-24), against
  question 2's recommendation of "off by default". An explicit off stays off.
  The rule is not weakened for a person with only one device: if that device
  is lost, joining through iCloud waits for it rather than silently letting
  the new device in. The way out is the box's console (question 8, card 11):
  take the lost device off there and join the new one with a console join
  code, while the data is still open. See "The box's console".
- The branch that first had the setting stored it as off and was never
  released or installed, so no box holds a real explicit off from it: every
  stored value from before `ask_first_set` existed is read as never set, and
  so as on (coordinator's decision, 2026-12-24).
- Wrong join-code proofs are not counted. A proof does not say which code it
  was for, so "five wrong tries end it" could only be charged to every live
  code, and anyone on the network could then end them all. 60 bits and ten
  minutes make guessing hopeless without a count.
- Bad person-key signatures are refused and not counted: a signature cannot
  be guessed, and a pause only lets someone who knows a person's id lock
  that person out.
- A repeated enrolment request gets the same device but no keys. A device
  gets the keys at most twice, counted in `box.db`: in the answer that made
  it, and once by its own signed `GET /v1/keys`.
Written 2026-12-24 against hub `5e9d731` and apps `fade241`.

The ask: iCloud carries a person's Sprite to every device they own, so a new
phone, tablet or Mac is ready without pairing again; any one device unlocks
the box; the desktop app works the same way, with or without iCloud.

## The proposal in short

- A person gets a **person key**: a signing key whose only power is to ask
  the box to enrol one more device for that person. It is carried in iCloud
  Keychain. It opens no data.
- Every device still makes **its own device key and its own lease**, kept on
  that device only, exactly as now. Neither is ever synced.
- The data key is handed to a new device **by the box**, once, and only
  while that person's data is open. It is never in iCloud.
- A device without iCloud (Linux, Windows, Android) joins with a **join
  code** shown on a device that is already enrolled. The box ends up with
  the same device row either way.
- After a restart every leased device is woken; the first to answer unlocks,
  the rest find the box open and only renew.

## Open questions, each with a recommendation

1. **Does iCloud carry only the right to enrol, or the data key too?**
   Recommend: only the right to enrol. With the data key in iCloud, a stolen
   Apple account plus a stolen box is everything. Without it, a stolen Apple
   account still needs to reach a running, unlocked box, and what it does
   there is seen and can be undone. The cost: if a person loses every device
   *and* the box restarts before a new one joins, iCloud alone does not open
   it (see 8).

2. **Is enrolment through iCloud silent, or confirmed on another device?**
   Recommend: silent, with a notice on every other device of that person
   ("A Mac was added through iCloud. Remove it?"). That is what "ready
   without pairing again" asks for. Add a switch, off by default, "Ask me on
   another device first", for people who want the stricter rule.
   *Owner's decision (2026-12-24):* **"Ask me on another device first" is on
   by default** for every person (existing and new). An explicit off stays
   off.

3. **iCloud Keychain or CloudKit?** Recommend: one synced Keychain item and
   no CloudKit. See "What iCloud carries" for what Apple can read in each.

4. **How does a device without iCloud join?** Recommend: a one-time join
   code of 12 characters made by an enrolled device, good for ten minutes.
   A device with a camera scans it as a QR code; a desktop has it typed in
   with the box's address. The code proves both sides to each other, so a
   typed code is as safe as a scanned one (see "Joining with a code").

5. **Does every device hold a lease?** Recommend: every device *can*, each
   its own, rotating as now. On by default on phones and tablets. Off by
   default on desktops, with a switch: a desktop usually sits in the same
   home as the box and is taken with it, and its key store is weaker than a
   phone's.

6. **What does "make unlocking from one device easier" mean?** This document
   reads it as: any one of a person's devices unlocks that person's data and
   the others need do nothing. It does *not* propose one person's device
   unlocking another person's data; that would hand one person the others'
   keys. Please confirm the reading.

7. **Is the data key changed when a device is removed?** Recommend: no. A
   removed device can no longer sign requests, so it cannot send the key it
   remembers; the key is of use only with the box's disk as well. Changing
   it (a rekey of the person's database, and new leases on every device) can
   be a later card if wanted.

8. **What if every device is lost?** Today a lost phone means lost data;
   there is no recovery path in the code. With this design a new Apple
   device recovers by itself as long as the box is still open. For the rest
   (no iCloud, or the box has restarted) recommend a later card: a command
   at the box's console that prints a join code while the data is open.
   It adds nothing an attacker with the console of an open box lacks.

9. **Which app-only things move to the box?** Recommend: chat drafts and
   dashboard pins. Leave what describes one device (its calendar feed, its
   location feed, its notification switch) on that device. See "What stays
   in step".

10. **A second person in the household.** The box cannot add one today:
    only the claim makes a person. The join code is the natural way to
    invite one, but that is its own card and not part of this work.

11. **Which app is the Mac app?** The apps repo already has a Mac build
    setting for the SwiftUI app, and the decision on record is Tauri for
    desktop. Either can read a synced Keychain item if it is signed by the
    same team with the same keychain group. Recommend a one-day proof on
    the Tauri side before committing (card 8).

## Where things stand

Checked in the code, not taken from the brief.

- **One box, one person, one device.** The only place a row is put into
  `devices` or `people` is `Hub::claim` (`crates/sprited/src/hub.rs`). After
  the claim, `/v1/claim` answers "already claimed". There is no route to add
  a device, list devices or remove one; `devices.revoked` exists and
  `authed` honours it, but nothing sets it. So this work adds enrolment; it
  does not change an existing one.
- **Secrets on the phone.** Device key, data key, household key and lease
  are Keychain items with `kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly`
  in a group shared with the notification extension
  (apps `ios/Sprite/KeychainSecrets.swift`). Nothing is synchronizable. The
  Mac entitlements file has no keychain group yet.
- **Leases are already per device.** The `leases` table is keyed by
  `device_id`; the wrapped copy is bound to the box and the device
  (`lease_context`); unlocking is by person. The phone keeps up to four keys
  and names the next one before the box hears of it (apps
  `core/src/lease.rs`). "Lock now" drops every lease of the person.
- **Wake-ups.** After a start the box wakes every leased device of every
  person still locked, at 0, 60 and 600 seconds (`push.rs`).
- **The data key leaves the box once**, in the answer to the claim, over the
  pinned connection.
- **Desktop.** Not built. Android has the core packaged but no shell.

## What iCloud carries, and what it does not

Carried, as one synced Keychain item per box:

| Field | Why |
|---|---|
| box id, address, certificate hash | so a new device finds the box and trusts only it |
| person id | whom to enrol as |
| person key (secret half) | signs the request to enrol |

Not carried, staying "this device only":

| Secret | Why it stays |
|---|---|
| device key | the box tells devices apart by it and removes them one by one |
| lease keys | they change at each use so that a copy opens nothing; a synced copy would be exactly such a copy, and two devices rotating one key would lock each other out |
| data key, household key | they open the data; see question 1 |

**How the synced secret and the lease fit.** The lease answers "may this
device open the box after a restart"; the person key answers "may one more
device be let in". The second never touches the first. A copy of the person
key opens nothing by itself: it gets a new device row on a box that is
running and reachable, the box tells every other device, and the row can be
removed. A new device gets a lease only by making its own, while the data is
open, like any other device.

The honest difference: a lease key from an old backup is dead after one use;
the person key lives until it is replaced. That is the price of "no pairing
again", and why enrolment is loud and the key can be replaced or switched
off from any enrolled device.

### iCloud Keychain or CloudKit private data

From Apple's platform security documents as understood at the time of
writing; no lookup was made for this document, so confirm before building.

| | iCloud Keychain (synced item) | CloudKit private database |
|---|---|---|
| Who holds the keys | The person's devices only, in every protection setting | Apple, unless the person has turned on Advanced Data Protection |
| What Apple can read | Not the item. It can see that the account syncs a keychain, and sizes and times | Record types, times and plain fields always; fields marked encrypted and assets too, unless Advanced Data Protection is on |
| How a new device gets in | Approved from another device, or by the passcode of one, with few tries | Signing in to the account is enough |
| Fit | Small secrets | Larger data, shared documents |
| Needs | Two-factor sign-in and iCloud Keychain turned on | iCloud Drive turned on, a CloudKit container |

The Keychain is the only one of the two where the answer to "can Apple read
it" does not depend on a setting most people leave off. The item is small
(under 2 KB with the certificate hash in place of the certificate), so there
is no need for CloudKit at all. Nothing else is put in iCloud: not the
address in a plain key-value store, since a home address of a box is nobody
else's business.

If iCloud Keychain is off on a device, the item stays local and that device
joins with a code like a Linux desktop. The app says so in one line.

## How a new Apple device joins

What the person sees: they install the app on a device signed in to the same
Apple account and open it. Instead of the scanner it says "Found your Sprite"
and, a moment later, shows their things. Every other device shows a notice
naming the new one. If the box is locked at that moment, the new device says
"Waiting for one of your other devices to open Sprite" and the box wakes
them as after a restart.

What happens:

1. The app finds the synced item, makes a new device key, and sends
   `POST /v1/enrol` to the pinned box: person id, device public key, device
   name and kind, the time, and a signature by the person key over all of
   it and the box id.
2. The box checks, in this order: the person exists and has a person key;
   the signature; the time is within the usual skew; the device key is not
   already known (the same request twice gives the same answer); the person
   has fewer than 12 live devices; enrolment is not paused. Five bad
   signatures pause enrolment for ten minutes, like the claim code.
3. The box adds the device row and its name, writes a notice for the
   person's other devices and sends them a `news` push.
4. If the person's data is open, the answer carries the data key and the
   household key, as the claim's answer does today. If not, the answer says
   `locked`, and the device fetches the keys once with `GET /v1/keys` after
   the box is open. The box hands them to a device one time only.
5. The device makes its own lease.

With "Ask me on another device first" on, step 3 leaves the row waiting and
the notice carries Allow and Refuse. As built:

- The switch is per person and **on by default** for every person, existing
  and new (owner's decision on 2026-12-24, against question 2's "off by
  default"): `GET` and `PUT /v1/person/ask` with `{"ask_first": false}` (or
  `true`), signed as any request. An explicit off stays off. `GET /v1/status`
  says `ask_first`.
- The rule is not weakened for a person with only one device: if that device
  is lost, a new device joining through iCloud waits and is dropped after ten
  minutes. The way out is the box's console: `sprited remove-device` takes
  the lost device off (and the waiting one, if wanted), `sprited join-code`
  prints a code that lets the new device in with the keys. The setting stays
  on. It works only while that person's data is open on the box; locked, with
  the only device lost, the data is lost as in question 7.
- The answer to `POST /v1/enrol` then says `waiting: true` and carries no
  keys. Every signed request from the device is answered 403 with
  `{"state": "waiting"}`, which is not the 401 a removed device gets; the
  device shows "waiting for your other device" and asks `GET /v1/keys` until
  it is given them (or 423 while the data is locked, or 401 once it is gone).
- The person's other devices get the notice "Allow a new device?" naming it.
  Its `run` is `device:<device id>` and its choices are `allow` and `refuse`;
  the answer goes to `POST /v1/devices/{id}/allow` or `.../refuse`, signed
  by a device that is in. Allow makes it a device like any other and writes
  the usual "was added" notice; refuse takes it off like a removal, so its
  key is not let back in.
- A waiting device counts toward the 12, is listed by `GET /v1/devices`
  with `waiting: true`, and is dropped after ten minutes without an answer;
  the same device may then ask again. It outlives a restart of the box,
  and the ten minutes run on from when it asked.
- The question lives in the person's data, the waiting device in `box.db`.
  Each time the data is opened the two are made to fit: a question whose
  device was answered or dropped meanwhile is closed, and a device that
  still waits without one is asked about (as "A new device" if its name
  was only in memory when the box stopped).
- A setting that cannot be read lets nobody in: the enrolment fails.
- A join code is a yes from a device that is in: joining with one is never
  made to wait, also for a device that was waiting.

**Where the person key comes from.** A new claim sends its public half with
the claim. An existing phone makes one after the update and registers it
with `PUT /v1/person/key`, signed as any request. A device that finds the
box has a person key but its own Keychain has none does not make another: it
waits for the sync, or says iCloud Keychain is off. `DELETE /v1/person/key`
switches iCloud enrolment off; "Carry my Sprite in iCloud" in settings is
that switch.

### Removing a device

Settings gets a "Devices" list: name, kind, when added and how (claim,
iCloud, code), last seen, whether it holds a lease. Any device removes any
other device of the same person; removing the one in hand is "Sign out".

Removal revokes, at once:

- the device's requests (its row is marked revoked, so `authed` refuses),
- its lease and its push target,
- any browser session bound to it and any join code it made.

Removal does not revoke:

- the data key the device remembers (question 7),
- the person key, if the device is still signed in to the Apple account. It
  would enrol itself again the next time the app is opened.

So removal asks one question: "I no longer use it" or "It is lost or
stolen". The second also switches iCloud enrolment off and tells the person
to remove the device from their Apple account; they turn it back on, with a
new person key, once that is done.

### The box's console

Built 2026-12-24, on the owner's decision of that day: question 8's join
code, and with it a way to take a lost device off when no device is left
to do it from.

Three commands, run on the box's own machine as the box's account while
the box runs (`crates/sprited/src/console.rs`):

- `sprited devices [PERSON]` lists a person's devices: id, name, how and
  when each came in, when it was last used, whether it holds a lease, and
  whether it still waits to be allowed.
- `sprited remove-device ID` takes one off as lost. The effect is that of
  `DELETE /v1/devices/{id}?lost=1`: its requests, lease, push target and
  join codes stop, and joining through iCloud is switched off. A waiting
  device can be removed the same way.
- `sprited join-code [PERSON]` prints a join code and its `sprite://join`
  link. The rules are those of any join code: one device, ten minutes, and
  it replaces the person's live code. The person's remaining devices get
  the usual "was added with a join code" notice.

PERSON is a person's id, or their name while their data is open (the name
is in their data). It may be left out when the box has one person.

How it is reached. The running box listens on a Unix socket,
`console.sock` in the data folder, mode 0600. The commands are the same
`sprited` binary, which sends one line to that socket and prints the
answer. A box that stops removes the socket. The box does not listen when the data folder belongs to another
account or can be written to by group or others, and it answers only a
caller that runs as its own account or as root (asked of the kernel, not
of the caller). Nothing of it is on the HTTPS API or the public listener.

What works when:

- The list and removal read and write `box.db` only, so they work while
  the data is locked. Names are in the person's data: locked, the list
  shows ids without names and says so.
- A join code is made only while that person's data is open, because the
  keys a new device needs are then in memory and nowhere else on the box.
  Locked, the command says so and prints nothing. Locking ends a code the
  console made, and so does a restart, as for every join code.
- Only a console code lets a device in for a person with no device left.
  A code made by a device still needs that device to be in, as before.
- Removing a person's last device is allowed, and the answer says what it
  means: the data can then only be opened by a device that joins with a
  console code while the box stays open. If the data is locked at that
  moment, the answer says nothing on the box can open it any more.

Names are not trusted with the terminal. A device chooses its own name,
a waiting one too, so the console writes every control character, line
break and text-direction mark in a device's or a person's name as
`\u{..}` and doubles a backslash. Each device stays on its one line, and
a name cannot hide "waiting" or draw a row that is not a device.

What it adds for an attacker: nothing. Whoever can run these already has
the box's account on its machine, so the data folder (they could mark a
device revoked in `box.db` by hand) and, while data is open, the process
that holds its keys.

Not done here: the console does not open locked data, add a person, or
change the data key. A person who lost every device while the data was
locked, or whose box restarted without a lease to answer, has still lost
that data (question 7 and "What is lost or risked").

## Unlock with several devices

- **Each device has its own lease**, its own rotating key and its own
  wrapped copy on the box. Nothing changes in `lease.rs` for this: the table
  and the wrapping are already per device. Rotation stays a matter between
  one device and the box, so two devices never disagree about a key.
- **After a restart** the box wakes all leased devices of each locked
  person, as now. The first answer unlocks. The others find `ready`, renew
  their lease with a new key and are done. Two answers at the same moment
  both succeed; unlocking twice is harmless.
- **Opening the app** on any device sends the data key if the box is locked,
  as the phone does today. That is the manual path and needs no lease.
- **A device that is somewhere else** still answers: the home check is about
  where the box is, not where the device is.
- **A desktop** has no push on Linux or Windows. It answers its lease when
  the app is running or starts, if its switch is on. On macOS it can be
  woken like a phone.
- **"Lock now"** already drops all of the person's leases; with several
  devices that is what it should mean.
- A lease is made only on a device that received the keys, so a device
  waiting in step 4 above has none.

Which device is woken first, and which one shows a notice, belongs to the
presence and notification card. The only thing this design needs from it is
that restart wake-ups keep going to every leased device.

## Desktop

| | How it joins | Where its secrets are | Lease |
|---|---|---|---|
| macOS | iCloud, as the phone; or a code | Keychain: device key and lease this device only, person key synced | yes, woken by push |
| Linux | join code | Secret Service (GNOME Keyring, KWallet) | opt in, while the app runs |
| Windows | join code | Credential Manager | opt in, while the app runs |

All three use `sprite-apps/core` and its `SecretStore`; the store gains one
synced slot that only Apple platforms fill. A Linux machine with no keyring
running keeps nothing and joins again at each start of the app; it is told
so rather than writing keys to a plain file.

### Joining with a code

On an enrolled device: Settings, Devices, "Add a device". The box makes a
code (`POST /v1/devices/join`, signed by that device): 12 characters, about
60 bits, one use, ten minutes, one live code per person, five wrong tries
end it. The device shows it as a QR link (address, certificate hash, code)
and as text.

On the new device: scan it, or type the box's address and the code.

A typed code brings no certificate hash, so the code itself must prove the
box. Both sides send a keyed hash made with the code:

- the new device sends its device key and `HMAC(code, "device" ‖ the
  certificate it sees ‖ its device key)`;
- the box checks it against its real certificate, enrols the device, and
  answers with `HMAC(code, "box" ‖ certificate ‖ device key)`;
- the new device checks that and pins the certificate.

Someone in the middle shows a different certificate, so the first hash
fails at the box, and they cannot make the second. Guessing the code from a
captured hash means trying 2^60 codes within ten minutes. This needs one small
crate (`hmac`, beside the `sha2` and `hkdf` that `sprite-proto` already
uses) and no new kind of cryptography. It should be reviewed by a second
pair of eyes before card 2 is built. An 8-character code
like the claim code would be too short for this use.

The answer and the rest (keys handed over once, notice to other devices,
own lease) are the same as for iCloud. In the box the only difference is a
column saying how the device came in.

## What stays in step beyond keys

| Thing | Where it lives today | With several devices |
|---|---|---|
| Chat messages and threads | box (`chat`, `threads`) | in step already; other devices learn through `/v1/changes` |
| Read marks on threads | box (`threads.seen`), per person | in step already |
| Notices and their dismissal | box | in step already |
| Notes | box, plus a Loro copy per device | merge already; made for this |
| Approvals, workflows, sources, contacts, views, goals | box | in step already |
| Model choice, rounds, browser sites, experiments, assistants | box | in step already |
| Chat draft and files attached but not sent | app memory only; gone when the app closes | move to the box, one draft per thread (card 10) |
| Dashboard pins | app (`dashboard.pins.v1`) | move to the box (card 10) |
| Calendar feed: on, which calendars, what was sent | app | stays; it describes that device's calendars |
| Location feed: places, queue, source | app | stays, but only one device should feed; presence card |
| Takes notices, background unlock | app | stays; a choice per device |
| In-app browser: its cookies and sign-ins | app, bound to a device | stays; a session is already tied to one device |
| Device name | box | shown in the Devices list |

The box already holds nearly everything. A chat answer in progress reaches
other devices as it is written to the store, not letter by letter; whether
that is enough is a question for the chat, not for this design.

## What is lost or risked

**A stolen Apple account.** To use the person key a thief needs the account
password, the second factor, and then a passcode of one of the person's
devices or an approval from one, since the Keychain does not open on sign-in
alone. Then they must reach the box (home network, VPN, or a public address
if the person set one up) while that person's data is open. If all of that
holds, they get what a device gets: the API and the data key. Every other
device shows the notice. The answer is "It is lost or stolen" on the new
row, which removes it and switches iCloud enrolment off. Compared with
today this is a new way in; it is the cost of the feature, and question 2's
switch is for those who will not pay it.

**A family sharing one Apple account.** Then they share the Keychain, and
any of them can enrol as the person whose key is in it. Sprite cannot tell
them apart. The setup screen should say that iCloud carrying is for an
account one person uses.

**A device restored from a backup.** On the same hardware, the old device
key and lease come back; if the lease keys are older than the box's copy
the silent unlock fails, the person opens the app, and a new lease is made.
On new hardware, "this device only" items do not come back: the app finds
the synced item and joins as a new device. The old row stays until removed;
the Devices list marks devices not seen for 90 days.

**A removed device that kept the data key.** Useful only together with the
box's disk. See question 7.

**A household box with several people.** Each person has their own person
key in their own Apple account and their own leases; one person's devices
never open another's data. Two things widen: the household key is on every
device of every person, and every device of the admin is an admin device,
so the admin's Apple account is worth more than the others'. The cap of 12
devices per person bounds the first. Today only one person can exist, so
this matters from the invitation card on.

**The desktop key store.** Secret Service and Credential Manager protect
against other users, not against software running as the person. Hence the
lease is opt in there.

**Losing everything.** See question 8 and "The box's console".

## Cards, in order

Hub is this repo; apps is `sprite-apps`. Each is one worker.

1. **hub: list, rename and remove devices.** `GET /v1/devices`,
   `PUT` and `DELETE /v1/devices/{id}`; removal drops the lease, push target
   and browser session. Proto types. Tests with a second device from the
   testkit.
2. **hub: join code and enrolment.** `POST /v1/devices/join`,
   `POST /v1/enrol` with the code proof both ways, `GET /v1/keys` once,
   the cap, the pause, the notice to other devices, how-it-came-in column.
3. **hub: leases with several devices, tests only.** Two devices of one
   person: either unlocks, the other renews, both at once, lock now, removal.
   Fix what the tests find.
4. **apps core: join and devices.** Client side of 1 and 2 in
   `core`: join by link or by address and code, pin after the box's proof,
   fetch keys once, list and remove.
5. **apps iOS: Devices screen and "Join my Sprite".** List, add (QR and
   text), remove with the two reasons, sign out; onboarding offers joining
   beside claiming.
6. **hub: person key.** `PUT` and `DELETE /v1/person/key`, the claim takes
   one, `POST /v1/enrol` takes the person proof, the "ask first" switch with
   Allow and Refuse.
7. **apps core and iOS: the synced item.** A synced slot in `SecretStore`,
   the Keychain item (synchronizable, in the shared group), making the key
   on claim and on update, enrolling on first open, the settings switch,
   the keychain group for the Mac build.
8. **apps: proof that a Tauri Mac app reads the synced item.** One day.
   Decides question 11. Can run beside 1 to 7.
9. **apps desktop: secrets and joining in the Tauri shell.** Secret
   Service and Credential Manager behind `SecretStore`, join by code, lease
   switch, answer the lease on start. Depends on the desktop shell card.
10. **hub and apps: drafts and dashboard pins on the box.** One draft per
    thread, pins per person, both through `/v1/changes`.
11. **hub: the box's console.** Question 8: list, remove as lost, join
    code, over a socket in the data folder. Built; see "The box's console".
12. **apps Android: join by code.** When the Compose shell exists.

Not here: inviting a second person (question 10), changing the data key on
removal (question 7), and presence and notification routing, which touches
this at the wake order, the single location feeder and where a notice shows.

## Proof

None was built. The one claim that could be tested cheaply, that leases
already work per device, is read from the code (`leases` keyed by device,
unlock by person) and not run, because the box has no way yet to add a
second device; card 3 is that test.
