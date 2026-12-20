<div align="center">

<img src="assets/sona-icon.png" alt="Sona" width="140" height="140" />

# Sona

### The messenger where the guards are locked outside.

*End-to-end encrypted. Anonymous. Self-hosted. Built so the server **can't** betray you —
not because it promises not to, but because it has no way in.*

</div>

---

## The name

In *Prison Break*, **Sona** is the prison the government gave up on. They pulled every
guard out, sealed the walls, and let the inmates run everything inside. The guards still
ringed the perimeter — but they had **no eyes, no reach, no power** within.

That's the architecture. **The server is the guard outside the wall.** It moves opaque
ciphertext across the perimeter and nothing more: it can't read what crosses, can't see
who's talking to whom, and can't forge its way in without leaving public, provable
evidence. Its ignorance isn't a policy you have to trust. It's the structure.

**Security by inability, not by good faith.**

## What the guard cannot do

| The server **cannot…** | …because |
|---|---|
| read messages | E2E encryption (audited Olm Double Ratchet); it only ever holds ciphertext |
| learn who talks to whom | **sealed sender** — envelopes name only a one-way hash of the recipient |
| hand out a fake key | **Key Transparency** — every key lives in a public, append-only, signed Merkle log; forgery is loud and provable |
| see who's in a group — or that a group exists | groups are pairwise fan-out with admin-**signed** membership epochs, indistinguishable from 1:1 traffic |
| identify you | anonymous accounts — username + password; no phone number, no email |
| betray you under subpoena or breach | nothing readable to give: no plaintext, no social graph, no passwords. Everything but the public transparency log is encrypted under an off-disk key, and even the mailbox columns are a **keyed blind index** — a stolen database can't be linked back to the usernames it's addressed by |
| learn your IP, if you choose | built-in SOCKS5 routing through Tor/Orbot |

The honest floor — what a store-and-forward relay irreducibly learns — is stated
plainly in the [threat model](docs/THREAT_MODEL.md). We don't pretend otherwise.

## Built against Chat Control

<img src="assets/sona-chat-control.png" alt="Sona standing over a smashed surveillance camera and an EU Chat Control plaque" width="200" align="right" />

The EU's **CSA Regulation** — "Chat Control" — would oblige messengers to scan private
messages for unlawful material. End-to-end encryption leaves a server with nothing to
scan, so in practice such a mandate lands on the **client**: the scanner has to sit on
your device, next to the plaintext, before anything is encrypted. That is a wiretap with
better manners, and once the mechanism exists, what it looks for is a configuration
change.

Sona's answer isn't a legal argument. It's the same structure as everything above:

- **No operator to compel.** You run the relay. There is no company holding your
  messages and no counterparty to serve an order to.
- **Nothing to hand over.** The relay stores ciphertext, one-way recipient hashes and
  padded cells. A scanning order against it has nothing to scan.
- **A scanner can't be added quietly.** Every crate is GPL-3.0-or-later and the whole
  source is here. [Reproducible builds](docs/REPRODUCIBLE_BUILDS.md) let anyone check
  that the binary they run is the source they read — so a build with a scanner in it is
  a *different* build, and provably so.

The honest limit, stated as plainly as the rest: no messenger can defend you against
your own operating system. If the device itself is compelled to inspect the screen or
the keyboard, that is below the application and outside what any app can reach. Sona
defends every layer it actually controls — and hands the guards nothing at the door.

## What's inside the walls

Everything a modern messenger does, all end-to-end encrypted, on **Windows, Linux, and
Android** from one Rust codebase:

**Chats** — groups with cryptographic admin control, disappearing messages, message
requests (strangers knock first), edits, reactions, pins, replies, @mentions,
forwarding, voice notes, media galleries, GIFs via a privacy proxy, global search.
**Calls** — voice, video, and screen share (with system audio) over blind relay rooms
(WebSocket + QUIC); in a 1:1 call both people can share their screens at once, and every
stream is a tile you click to watch, with the rest as thumbnails; a Signal-style call
screen that collapses into a bubble, and on the desktop pops out into a window of its own
(resize it, move it to another screen, go truly fullscreen) while you keep chatting in the
main one; hardware H.264 encoding where the GPU has it and
can prove it works; video that follows what
the link can carry — steered by how late the *voice* arrives, so a slow or hiccuping
connection gets a smaller picture rather than a late one or broken speech; group calls
of up to 8 as a mesh the relay can't tell from 1:1 calls while nobody shares, with
screen sharing — several shares at once, each sent in full only to whoever has it on
their stage and as a small thumbnail to the rest, and "Join call" to get back into one
that is running. A **locked** Android phone still rings, answers and
declines — through a call-control layer with its own scoped identity, so a device can
screen a call without ever opening the vault.
**Multi-device** — Signal-style linking with QR + hardware attestation, KT-published
device rosters, primary transfer, encrypted history sync.
**Delivery** — headless engine, native call ring, content-free push (UnifiedPush or
FCM) that wakes the device without telling Google anything but timing; you pick the mode
per device — live connection, push-only, or connection with push fallback — and the app
tells you honestly when a mode isn't actually available.
**Hardening** — StrongBox keystore, ARM MTE, screen-capture blocking, reproducible
builds, fuzzed parsers, relay access tiers up to a stealth mode that plays dead
without a token.

Group share is on by default. The `SONA_GROUP_SHARE` environment variable switches it (`0` off, `1` on; on Android the system property `debug.sona.gshare`) (see
[GROUPS.md](docs/GROUPS.md#screen-sharing-in-group-calls)).

## Built on things already broken by experts

Sona writes almost no crypto — it glues **audited, published** components and verifies
the seams: [vodozemac](https://github.com/matrix-org/vodozemac) (Matrix's audited Olm
Double Ratchet), [ct-merkle](https://github.com/rozbb/ct-merkle) (RFC 6962, the
construction behind Certificate Transparency), Argon2id + XChaCha20-Poly1305, Ed25519.
One Rust crypto core, compiled directly into every client.

**544 tests green** (244 backend + 210 client SDK + 90 app shell), clippy-clean,
fmt-gated, fuzzed, security-audited with every finding remediated and a regression test
holding each one shut. A further 11 are `#[ignore]`d because they need real hardware — a
GPU encoder, a microphone, a screen.

## The docs

| Doc | What it covers |
|---|---|
| [ARCHITECTURE.md](ARCHITECTURE.md) | the design contract — every locked decision and why |
| [PROTOCOL.md](docs/PROTOCOL.md) | the wire, as implemented: endpoints, payloads, calls, padding |
| [KEY_TRANSPARENCY.md](docs/KEY_TRANSPARENCY.md) | how a lying server gets caught: the Merkle log, proofs, safety numbers |
| [THREAT_MODEL.md](docs/THREAT_MODEL.md) | adversaries, defenses, and the honest limits |
| [GROUPS.md](docs/GROUPS.md) | invisible groups: signed membership epochs + content quarantine |
| [MULTI_DEVICE.md](docs/MULTI_DEVICE.md) | linking, device rosters in KT, revocation, history sync |
| [NOTIFICATIONS.md](docs/NOTIFICATIONS.md) | the delivery engine, native ring, and content-free push |
| [CALL_AUDIO.md](docs/CALL_AUDIO.md) | the voice/screen-share audio path, echo cancellation, and how to measure it locally |
| [NOTIFICATIONS_TESTING.md](docs/NOTIFICATIONS_TESTING.md) | the on-device Doze/OEM-killer test protocol |
| [DEPLOYMENT.md](docs/DEPLOYMENT.md) | self-hosting: Docker/systemd, the three secrets, access tiers, auditing |
| [ANDROID_HARDENING.md](docs/ANDROID_HARDENING.md) | the mobile attack surface and what's done about it |
| [REPRODUCIBLE_BUILDS.md](docs/REPRODUCIBLE_BUILDS.md) | proving the binary matches the source |
| [clients/README.md](clients/README.md) | building the desktop and Android apps |

## Quickstart

```sh
# Run the relay (prints the Key-Transparency key to pin + the storage seed to persist)
DB_PATH=sona.sqlite cargo run -p server

# Run the whole test suite
cargo test                       # backend
cd clients && cargo test         # client SDK (spins the real relay up in-process)
```

Self-hosting for real: [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md).
Building the apps: [clients/README.md](clients/README.md).

## Versus Signal

**More private** — no phone number, self-hosted, Key Transparency from day one, groups
the server can't even see, optional Tor routing. **At parity** — Double Ratchet,
sealed sender, safety numbers, multi-device, disappearing messages, calls, audited.
**Behind only in reach** — adoption, not architecture.

---

<div align="center">

**The guards are outside. You're inside. Welcome to Sona.**

</div>
