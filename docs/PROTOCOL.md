# Sona Protocol

The concrete wire protocol as implemented. Reflects the code in `crates/` and `clients/`.

## Identifiers

* **Username** — a chosen handle (≤64 chars). The account id.
* **Identity hash** — `SHA-256(username)`, hex (64 chars). The *only* way the server
  addresses a user. The server never learns the username.
* **Identity key** — Curve25519 public key (base64). The user's long-term Olm identity;
  what peers encrypt to and what Key Transparency binds the username to.
* **Signing key** — Ed25519 public key (base64). Signs KT entries and login challenges.

All base64 is standard alphabet, **no padding** (matches vodozemac).

## Cryptographic building blocks

| Purpose | Primitive |
|---|---|
| Vault at rest | Argon2id (m=64MiB, t=3, p=1) → XChaCha20-Poly1305 |
| Messaging | Olm Double Ratchet (vodozemac) — triple-DH handshake, forward secrecy, PCS |
| Identity / signatures | Curve25519 (identity), Ed25519 (signing) |
| Key Transparency log | SHA-256 RFC 6962 Merkle tree (ct-merkle); Ed25519-signed tree heads |

## Signing domains

One Ed25519 identity key signs many different things, so **every signed payload carries a
distinct byte prefix**. The property that has to hold is *prefix-freeness*: no context's
message may ever be a valid message in another context, or a signature harvested in one
place is a forgery in another. That is not a style rule — it is what stops a hostile relay
from turning any signing surface into an oracle for the rest (see the WebSocket section).

| Prefix | Signs |
|---|---|
| `sona-register-v1\|` | registration: hash + identity key + signing key |
| `sona-kt-entry-v1` | `KtEntry` — a username↔key binding, and its rotation chain |
| `sona-kt-roster-v1` | `KtRosterEntry` — an account's device roster epoch |
| `sona-kt-device-v1` | `DeviceRecord` proof-of-possession |
| `sona-kt-sth-v1` | signed tree heads (the relay's KT key, not an account's) |
| `sona-kt-leaves-v1\|` | owner-gated leaf enumeration: hash + nonce |
| `sona-ws-auth-v1\|` | WebSocket/mailbox login: mailbox hash + nonce |
| `sona-otk-upload-v1\|` | one-time-key upload: hash + keys |
| `sona-push-register-v1\|` / `sona-push-unregister-v1\|` | push endpoint (de)registration |
| `sona-account-delete-v1\|` | account deletion: hash + alias hashes + nonce |
| `sona-call-key-publish-v1\|` | publishing a device's call-control key binding |
| `sona-call-key-v1` | `CallKeyBinding` — the binding itself, by the device's roster key |
| `sona-call-capsule-v1` | `CallCapsule` — offer/terminal, by the call-control key |
| `sona-group-epoch-v1` | `GroupEpoch` — membership, by the admin key |
| `sona-kt-leaf-roster-v1\|` | not a signature — the **Merkle leaf** prefix for roster leaves, so a roster leaf can never be read as a binding leaf in the tree |

`crates/crypto-core/tests/signing_domain_separation.rs` holds the registry and proves
pairwise disjointness. **A new signing context must be added there**, or the proof
silently stops covering the tree — the failure mode is that nobody notices until a
collision is found by someone else.

## REST endpoints (`/v1`)

| Method | Path | Body / Query | Purpose |
|---|---|---|---|
| POST | `/register` | `{ entry: KtEntry, one_time_keys: [b64], fallback_key: b64 }` | Publish a KT binding + seed one-time keys + a reusable fallback key |
| GET | `/bundle/{hash}` | — | Fetch + consume one of a peer's one-time keys → `PreKeyBundle`. Rate-limited per client, and per **recipient mailbox** once that mailbox's stock is low: over that floor the reusable fallback key is served instead of consuming a fresh one, so a drain spread over many addresses cannot empty a stock |
| POST | `/onetimekeys` | `{ identity_hash, one_time_keys, signature }` | Replenish your own one-time keys (signed by your identity key) |
| GET | `/keys/count/{hash}` | — | Whether an identity still has fresh one-time keys, as a coarse bucket (`{ level: plenty\|low\|none, low_watermark }`) — **never an exact count**, which would be a first-contact activity oracle |
| POST | `/messages` | `Envelope` | Relay an opaque message (sealed sender) |
| GET | `/challenge?hash=` | — | Get a single-use login nonce |
| POST | `/account/delete` | `{ hash, alias_hashes, nonce, signature }` | Delete the account from the relay: directory records, device mailboxes, queued messages, push subscriptions; live sockets get a terminal `revoked` frame. Alias (former-username) mailboxes are honored only if their record carries the **same signing key** — the signature can never widen deletion to someone else's mailbox. The KT log is deliberately untouched (append-only, public); the client unbinds the username separately with a signed release entry |
| POST | `/push/register` | signed registration | Register a content-free push endpoint for a mailbox (HTTPS webhook / UnifiedPush, or `fcm:<token>`); challenge-signed so nobody can subscribe to another user's message timing. See `NOTIFICATIONS.md` |
| POST | `/push/unregister` | signed request | Remove a push registration |
| POST | `/blobs` | raw ciphertext bytes | Store an opaque attachment blob → `{ blob_id }` (≤10 MiB) |
| GET | `/blobs/{id}` | — | Fetch an attachment blob (opaque ciphertext) |
| GET | `/kt/pubkey` | — | Bootstrap: the log's Ed25519 pin (confirm out-of-band!) |
| GET | `/kt/sth` | — | Current `SignedTreeHead` |
| GET | `/kt/proof/{hash}` | — | `{ entry, index, proof_b64, sth }` — latest binding + inclusion proof |
| GET | `/kt/consistency?from=` | — | `{ proof_b64, sth }` — append-only proof from an earlier size |
| POST | `/kt/leaves` | `{ hash, nonce, signature }` | **Owner-gated**: every leaf published under one username — bindings *and* device rosters — each with an inclusion proof against one head. Challenge-signed with the account's own key, deliberately not public: "all leaves for this username" served to anyone would be an activity-enumeration oracle (who registered, when, how often they rotate, how many devices). Feeds `Client::audit_own_leaves` — see `KEY_TRANSPARENCY.md` |
| GET | `/capabilities` | — | Optional surfaces this relay supports (`multi-device-v1`, `history-sync-v1`, `push-webhook-v1`, plus `gif-search-v1` / `push-fcm-v1` / `invite-register-v1` when configured); old relays 404 |
| GET | `/gif/search?q=&pos=` | — | GIF search via the relay privacy proxy (`GIPHY_API_KEY` set): `{ results: [{url, preview, width, height}], next }`. The provider sees only the relay, never the client |
| GET | `/gif/trending?pos=` | — | Trending GIFs through the same proxy (relay-side cached) |
| GET | `/gif/proxy?url=` | — | Fetch GIF bytes through the relay (strict `*.giphy.com` https allowlist, ≤10 MiB). The client re-sends the GIF as a normal E2E attachment, so the recipient never contacts the provider |
| POST | `/callkey` | signed publication | Publish this device's **call-control key** (§ Locked call delivery): challenge-signed by the same device key the directory holds for that mailbox, refuses a future-dated or non-superseding binding, and gives the device's call-control mailbox its own directory record |
| GET | `/callkey/{mailbox}` | — | Fetch a device's published call-control key binding — public and self-authenticating, like a prekey bundle |
| POST | `/kt/roster` | `KtRosterEntry` | Append a device-roster epoch to the KT log (account-signed, validated fail-closed; see `MULTI_DEVICE.md`) |
| GET | `/kt/roster/{hash}` | — | `{ roster, index, proof_b64, sth }` — latest device roster + inclusion proof; 404 = single-device account |
| POST | `/sync` | raw ciphertext bytes | Store an opaque history-sync blob (≤32 MiB, 7-day TTL) → `{ sync_id }` (capability id; see `MULTI_DEVICE.md`) |
| PUT | `/sync/{id}` | raw ciphertext bytes | Store a provisioning/history blob at a caller-chosen 32-hex id (device linking); first-writer-wins |
| GET | `/sync/{id}` | — | Fetch a history-sync/provisioning blob (opaque ciphertext) |

Request bodies are capped at 64 KiB. `/messages` is rate-limited fail-closed, per client
address (envelopes and envelope bytes per minute; the KT reads have a budget of their own).
Every rate refusal is `429` with `Retry-After` (seconds until the window opens); a client
posts the same envelope again then — the relay treats a repeated `msg_id` as delivered.

Every route sits behind the **access gate** (`ACCESS_MODE`: `open` / `token` / `stealth`,
plus an optional IP allowlist) as the *outermost* layer — in token/stealth mode a request
without the shared token is rejected before routing, body parsing, or any handler runs.
Access tokens are shared per relay, never per user (per-user credentials would break
sealed sender by re-identifying senders). See `DEPLOYMENT.md`.

## WebSocket (`/v1/ws`)

1. Client connects.
2. **First frame must be auth**: `{ "type":"auth", "hash", "nonce", "signature" }` where
   `signature` is Ed25519, by the hash's signing key, over the **domain-separated**
   message — never over the raw nonce:

   ```
   "sona-ws-auth-v1|" || mailbox_hash || "|" || nonce_b64
   ```

   The decoded nonce must be exactly 32 bytes (`WS_AUTH_NONCE_LEN`); both sides reject
   any other length. The server consumes the nonce (single-use) and verifies against the
   registered key. On a bad nonce/signature it sends `{ "type":"auth_failed" }`
   (retryable — get a fresh nonce) and closes. If the nonce was live but the hash has
   **no directory record** — the device was revoked from its account's roster, or the
   account is gone — it sends `{ "type":"revoked" }` and closes: **terminal**, the client
   must unlink locally (lock the UI, offer relink) and never retry.

   > **Why the prefix is not optional.** The relay chooses the challenge bytes, and the
   > key signing them is the account's long-term identity key — the same key that signs
   > KT bindings, device rosters, device proofs-of-possession, group epochs, and every
   > `*_signing_message` below. Signing the *raw* nonce made the login a blind signing
   > oracle: a hostile relay could serve another context's signing payload as the "nonce"
   > and harvest a genuine signature over it, one per reconnect. Binding the mailbox hash
   > in matters too — with `prefix || nonce` alone, one victim's signature would
   > authenticate a different mailbox. The same message covers the call-key socket, which
   > signs with the device's call-control key.
3. On success the server flushes queued messages as `{ "type":"message", "envelope": … }`,
   then `{ "type":"ready" }`, then streams live messages as they arrive.
4. Client acks delivery with `{ "type":"ack", "msg_id": … }`; the server then drops it.
   It keeps the **id** (never the message) in memory for up to an hour (at most the
   message's own expiry, at most 512 per mailbox): a copy of the same message posted again
   meanwhile — a sender's attempt on a connection that died, transmitted when the network
   came back — is answered as the duplicate it is (success, nothing stored), instead of
   reaching the recipient a second time as a message that can no longer be opened.
5. When a roster removal revokes a device that is **currently connected**, the server
   pushes `{ "type":"revoked" }` on its socket and closes it — the zombie device is
   kicked immediately, not at its next reconnect.

No password or bearer token is ever sent — auth is a signature over a fresh nonce, so a
captured frame cannot be replayed.

## Core types

```jsonc
// Envelope — the unit the relay stores/forwards. Sealed sender: no sender field.
{ "to": "<identity_hash>", "ciphertext": "<json CiphertextMessage>",
  "kind": "message", "msg_id": "<hex>", "expires_at": null }

// CiphertextMessage — rides (JSON-encoded) inside Envelope.ciphertext.
{ "message_type": 0, "body": "<base64 Olm message>" }   // 0 = pre-key, 1 = normal

// PreKeyBundle — what a sender fetches to start a session.
{ "identity_key": "<b64>", "signing_key": "<b64>", "one_time_key": "<b64>" }

// ChatPayload — the plaintext INSIDE the ratchet ciphertext (server never sees it).
// A conversation carries messages and control messages over the same E2E channel.
{ "t": "text",  "body": "hello", "ts": 1735689600, "from": "alice",
  "reply": null, "expire_secs": null, "fwd": false }     // a chat message
{ "t": "timer", "secs": 3600 }                          // disappearing-msgs timer (null = off)
{ "t": "file",  "attachment": { "blob_id": "...", "key": "<b64>", "filename": "cat.png",
                                "size": 1234, "content_hash": "<b64 sha256(ciphertext)>",
                                "ts": 1735689600 },
  "from": "alice" }                                      // attachment reference
{ "t": "edit",  "msg_id": "...", "body": "fixed typo" }  // edit own earlier message
{ "t": "delete_msg", "msg_id": "..." }                    // delete own message everywhere
{ "t": "delete_chat" }                                    // wipe the whole chat on both sides
{ "t": "knock", "from": "alice" }                         // explicit chat request, no content
{ "t": "receipt", "ids": ["..."], "seen": true }          // delivered/read receipts (E2E)
{ "t": "reaction", "target_msg_id": "...", "emoji": "👍",
  "add": true, "ts": 1735689600 }                          // toggle an emoji reaction
{ "t": "pin_msg", "msg_id": "...", "pin": true }          // pin/unpin
{ "t": "typing", "typing": true }                         // typing indicator (E2E)
{ "t": "rename", "new_username": "..." }                  // sender changed username
{ "t": "profile", "avatar": "data:image/..." }            // E2E profile picture (null clears)
{ "t": "gossip", "head": { ...SignedTreeHead... } }      // KT head shared for gossip
// Groups — membership travels as a SIGNED epoch (see GROUPS.md); content is fanned out
// pairwise. Each 1:1 arm has a group twin: group_text / group_file / group_edit /
// group_delete_msg / group_timer / group_reaction / group_pin_msg / group_typing /
// group_rename / group_avatar / group_leave.
{ "t": "group_roster", "epoch": { ...GroupEpoch... }, "name": "trip",
  "disappearing_secs": null, "avatar": null }             // signed membership epoch
{ "t": "group_text", "group_id": "...", "body": "hi all", "ts": 1735689600 }  // group msg
// Multi-device self-sync (a copy sent to the sender's OWN other devices; honored only from
// a verified own device — see MULTI_DEVICE.md). msg_id is shared with the recipient copies.
// The family mirrors the content arms: self_text / self_file / self_seen / self_reaction /
// self_timer / self_profile / self_pin_msg / self_call_handled.
{ "t": "self_text", "peer_key": "<b64>", "peer_username": "bob", "msg_id": "...",
  "body": "hi", "ts": 1735689600 }                        // record as outgoing on my other device
{ "t": "self_seen", "peer_key": "<b64>", "ids": ["..."] } // read marker self-sync
// Primary→linked forwarding of a legacy sender's message (recorded as incoming from from_key)
{ "t": "forward_incoming", "from_key": "<b64>", "from_username": "bob", "msg_id": "...",
  "body": "hi", "ts": 1735689600, "attachment": null }
// Primary transfer: hand the primary role to another linked device (see MULTI_DEVICE.md)
{ "t": "primary_transfer", ... }
// History re-export request: a linked device whose synced blob expired asks its primary to
// re-seal history. Carries a fresh capability id + link secret (E2E, so the relay never
// sees the link secret). Honored only from a verified own device.
{ "t": "sync_request", "provisioning_id": "<32hex>", "link_secret_b64": "<b64>" }

// KtEntry — one signed username→key binding (see KEY_TRANSPARENCY.md).
{ "seq": 0, "username_hash": "<hex>", "identity_key": "<b64>", "signing_key": "<b64>",
  "prev_signing_key": null, "timestamp": 0, "signature": "<b64>" }

// SignedTreeHead — the server's signed commitment to the whole log.
{ "tree_size": 0, "root_b64": "<b64>", "timestamp": 0, "signature_b64": "<b64>" }
```

## Message flow (1:1)

1. Both parties `register` (append KT entry, upload one-time keys).
2. **Sender → discover:** `GET /bundle/{hash}` + `GET /kt/proof/{hash}`, then verify the
   bundle's `identity_key` equals the KT-proven key (else abort). Establish an outbound
   Olm session.
3. **Sender → send:** ratchet-encrypt → `CiphertextMessage` → wrap in `Envelope` → `POST /messages`.
4. **Recipient → receive:** authenticate over WS, receive the `Envelope`, parse the
   `CiphertextMessage`, and decrypt *unattributed*: a pre-key message reveals the sender's
   identity key (Olm), a normal message is attributed by trial over known sessions. Ack.

## Storage at rest

The relay persists to SQLite (env `DB_PATH`; in-memory if unset). Message envelopes, push
endpoints, directory records and call-key bindings are stored as AEAD blobs
(XChaCha20-Poly1305) keyed by `STORAGE_KEY` — kept **off the data disk**.

Mailbox hashes are never stored as such. The relay has to *look up* by hash on every
route, so those columns hold a **keyed blind index** instead — `HMAC-SHA256(index_key,
table_tag | hash)`, `index_key` derived from the same `STORAGE_KEY`. Equality queries work
unchanged; the mapping is a PRF to anyone without the key. `messages.msg_id` is keyed
jointly with the target hash for the same reason: it is chosen by the *sender*, so a
plaintext copy would let anyone who ever messaged a user find that user's row and
re-identify every other row they own. `expires_at` stays in the clear (the pruner needs
it).

This matters because `target_hash` is an *unsalted* `SHA-256(username)` and is deliberately
sender-computable, so it is **not** secret against an offline dictionary. The blind index
does not hide who has an account — the KT log does that for the attacker — it makes the
stored rows unattributable to one. See the disk-theft section of `THREAT_MODEL.md` for
exactly what that does and does not buy.

The **KT log stays plaintext** (`kt_entries`): an independent auditor must be able to read
it, and that identity leak is inherent to Key Transparency. Attachment and history-sync
blobs are opaque client ciphertext under random capability ids, addressed by no mailbox.

On boot, the KT log is rebuilt by replaying entries in append order (re-validated), and
the message queue + directory are reloaded. The KT signing key persists via
`KT_SIGNING_KEY` so the pinned public key is stable across restarts. A database written
before the blind index is migrated in place on first open (one transaction, then a
`VACUUM` so the freed pages stop holding the old plaintext).

## Local history & disappearing messages

Message history lives **only on the client**, encrypted at rest with the account's
`data_key` (a stable 32-byte key sealed in the vault) via XChaCha20-Poly1305. The server
never stores content.

**Attachments** are encrypted client-side with a fresh random key (XChaCha20-Poly1305);
only the ciphertext is uploaded to `/v1/blobs` (opaque to the server), and the key +
reference travel inside the ratchet. The recipient downloads the blob, checks its SHA-256
against the reference, then decrypts. The server never sees the file or the key.

**Edits/deletes are sender-scoped:** a recipient applies `edit` / `delete_msg` /
`delete_chat` only to messages *from that authenticated sender* — no one can edit or
delete your copy of your own messages. `text` may carry `reply: {msg_id, preview}` for
quoted replies (the preview travels along so the quote renders even if the original is
gone). All cooperative: both ends hold plaintext, so deletion is hygiene, not security.

**Sender naming (`from`):** `text` and `file` carry the sender's username *inside* the
ciphertext (sealed sender keeps it from the server). The ratchet authenticates the sending
*key*; the claimed `from` is display/reply routing only and is KT re-checked on first reply.

**Length padding:** before encryption, every `ChatPayload` is padded to a size bucket
(starts at 256 bytes, grows ~1.25×) with its real length prefixed. So all short messages
are identical on the wire and longer ones reveal only a coarse bucket — the ciphertext
length no longer leaks the message length. Attachment blobs are padded the same way.

**Disappearing messages** are per-conversation and end-to-end synced. Turning the timer
on/changing it sends a `{"t":"timer","secs":N}` control message inside the ratchet; the
peer's client adopts it, so both sides share the same duration — and the server never
learns the timer exists or its value. Each stored message gets `delete_at = ts + timer`
(the sender's `ts` travels in the payload, so both sides compute the same instant), and a
reaper deletes expired messages on both devices together. `secs: null` turns it off.

**Groups** are pairwise fan-out: a group message is encrypted separately to each member
over the existing KT-verified 1:1 Double Ratchet sessions and sent as N envelopes — no
shared group key. Membership is an **admin-signed, append-only epoch chain** carried in
`group_roster` payloads; recipients validate every epoch against their pinned chain
before adopting a change, and content from non-members is quarantined (held, never
rendered) until an epoch admits the sender. The server sees only individual opaque
envelopes. Full design: [`GROUPS.md`](GROUPS.md).

**Message requests:** a first message (or an explicit `knock`) from a stranger lands as a
pending request on the recipient — content is held behind the gate until the user
accepts, and receipts/typing/timer changes from a pending requester are not honored (no
read-state leak, no settings tampering before acceptance). Replying or accepting clears
the request everywhere (self-synced across the recipient's devices). Turning the request
gate off accepts all pending requests — open mode never leaves invisible held content.

## Sealed sender

The `Envelope` carries no sender. The server routes only by recipient hash, so it cannot
build a social graph. The recipient recovers the sender cryptographically from the
decrypted ratchet message — never from anything the server can read.

## Voice calls (`/v1/call/{id}`)

Signaling is a family of `ChatPayload` variants inside the normal ratchet channel — the
relay never sees them. There is **no v1 compatibility branch**; the old
`CallOffer`/`CallAnswer`/`CallEnd`/`SelfCallHandled` names are deleted and explicitly
rejected.

Four identifiers, none of which may double as another's capability:

| Id | Names | Lifetime |
|---|---|---|
| `call_instance_id` | one logical call, across every recipient device and retry | the call |
| `offer_id` | one encrypted offer (a group ring uses its `ring_id` instead) | the offer |
| `claim_nonce` | one device's answer attempt | the attempt |
| `call_id` | the relay media room — a capability, never a correlation id | one room |

* `CallOfferV2 { call_instance_id, offer_id, call_id, key_b64, created_at,
  ring_expires_at, expires_at, from, caller_device_id, reply_to_mailbox, caps,
  resume_of }` — `call_id` is 128 random bits (hex), the capability to join the relay
  room; `key_b64` is a random 32-byte call key. `reply_to_mailbox` is the caller's exact
  device mailbox, validated against the sender's KT-verified roster entry, so replies go
  to the device that rang rather than to the account.
* `CallAnswerClaimV2 { …, claim_nonce, answering_device_id, reply_to_mailbox, caps }` —
  an *attempt*, not an answer. Sending it starts no media.
* `CallWinnerV2 { …, claim_nonce, winner_device_id }` — the caller is the authority: the
  first valid claim wins, and only the named device+nonce may join the room. Every other
  device gets a terminal control instead.
* `CallBusyV2 { …, device_id }` — one occupied device, reported without cancelling its
  siblings' rings.
* `CallTerminalV2 { …, reason, from, actor_device_id }` — the final outcome, named:
  `answered_here`, `answered_elsewhere`, `declined_here`, `declined_elsewhere`,
  `caller_cancelled`, `expired`, `busy`, `transport_error`.

**Ordering is not assumed.** A terminal control that arrives *before* the offer it ends
writes a bounded tombstone; the late offer is then acknowledged and never rings. State is
monotonic and every transition idempotent, so duplicates, retries and reordering
converge instead of producing a second ring or extending a deadline.

**Expiry is explicit at every layer.** Offers, claims, winners and terminals all carry an
absolute deadline, and the envelope carries a call-scale TTL rather than the relay's
generic 30-day default (45 s ring, 60 s signal TTL, one shared constant). A duplicate
never extends the original deadline, and a peer cannot ring longer by claiming a
far-future one. The 45 s run from the offer's `created_at`, not from when a device starts
ringing (a phone woken late rings for what is left), and the caller keeps to the same
window: it waits in its room until `ring_expires_at` plus 3 s (an answer given at the last
moment still has to reach it), takes any claim that arrives by then, and otherwise ends the
call with an `expired` terminal to every device it rang — a device still ringing stops, as a
missed call. A winner has 20 s from being named to come into the room. A media session that
ends before its peer ever joined the room (the room gone with the network or the relay), and
a caller whose winner did not come in time, tell the peer `transport_error`, so neither end
is left ringing at, or waiting for, a call that cannot connect.

**Deadlines cross the wire in the relay's time.** They are absolute, so they are only as
good as the clocks they are compared on, and three machines are involved: the sender
that stamps one, the relay that expires the envelope against it, and the recipient that
judges it. Devices do not agree on the time — a desktop that syncs weekly drifts by
seconds, a dual-boot machine can be hours out — and compared raw, one slow clock was
enough to break calls in a way that looked like a platform bug: the slow device refused
every offer as "created in the future" (it never rang), and refused the *answer* to its
own calls as expiring too far ahead (the callee sat on "connecting" while the caller
rang out). So each device measures how far its clock is from the relay's — from the
timestamp of a signed tree head, verified under the pinned log key like any other — and
converts at the edge: a call deadline is shifted into relay time as the signal is sealed
and back into local time as one is opened. Everything in between, and every comparison
the call state machine makes, stays on the local clock; only the wire changed. The
envelope's expiry is taken from the converted payload, so the relay is handed a deadline
on its own clock. A device within a second or so of the relay converts nothing and puts
exactly the same bytes on the wire as before; a device with no reading of the relay's
clock compares raw, with a 15 s allowance (`CALL_CLOCK_SKEW_SECS`) that otherwise only
has to cover the measurement. Capsules follow the same rule: minted in relay time,
judged on the relay's clock, read back in local time. Only call deadlines are converted —
message timestamps and disappearing-message timers keep the clock they always used.

**Wake classes.** Fresh offers are a ring wake; winners, cancellations and every terminal
control are an **urgent silent** wake — a sleeping phone must wake to *stop* ringing, not
only to start. Resume offers and stale controls never ring.

**Silent resume after a drop.** `CallOfferV2` carries `resume_of` (empty = normal ring).
A connected call whose media leg dies without a terminal (a deliberate hangup's terminal
lands within a 2 s grace) is a network drop: the pair's owner (lexicographically smaller
identity key) mints a **fresh** room + key — a call key is never reused — and sends the
offer with `resume_of` naming the dropped call. The peer's in-call device resumes
silently; every other recipient ignores it (a reconnect never rings and is never
declined, so it leaks nothing).

*When a drop is noticed.* A dead path is often silent — a network that drops everything,
a relay that is gone — so each end watches for it: a session that has heard the peer's
voice and then hears nothing at all for 8 s ends (voice goes out every 20 ms whether the
user is talking, silent or muted, so a quiet call never goes that quiet); a QUIC leg asks
for a 10 s idle timeout (QUIC takes the smaller of the two ends', so the relay also lets
go of a dead member that soon and sends its peer `peer_left`); a WebSocket leg pings the
relay after 2 s with nothing received and gives up after 10 s with nothing at all; and a
QUIC leg whose packets have gone 8 s without being acknowledged has a dead uplink, even
while it still hears the peer. Both ends of a call notice within about a second of each
other — except when only the *downlink* of one end's QUIC path dies: that end notices at
8 s, but its leave cannot get out (quinn holds a close behind a congestion window no
acknowledgement will reopen), so the far end notices by its own silence, 8 s after the
last of the other's voice reached it — 13–15 s measured.

*The resume window* is 120 s from that moment, on both ends, when both advertise the
`resume2` capability in their offer/answer caps (0.1.69 and later); with a peer that does
not, 40 s, which covers the last moment such a peer can still take or send a resume (it
notices a drop up to 30 s late on QUIC and then waits 15 s). Inside the window nothing is
final: the owner posts its offer until one is through (1, 2, then every 3 s) and then
posts a fresh copy — same room, key and `offer_id`, new times — every 10 s while the peer
has not joined, since an offer is good for a minute and the peer may be on a network that
is still down; a resume whose room could not be joined, or whose session ended before
the peer's voice was heard, goes back to waiting. The owner then offers a *fresh* room (a
room that was joined is never offered again: a session in it may have sealed frames under
its key), and an end waiting in an older resume room of the same drop moves to the newer
offer. While a resume is pending each end's delivery socket
proves itself every few seconds and reconnects every 2 s at most, because that is where
the offer arrives. When the window closes, both ends end the call ("connection lost") and
each sends the other a `transport_error` terminal naming the dropped call's offer — the
one both know — which settles it at once if the network is back by then.

A resume brings back the call as the user left it, not only its sound: the resumed media
session starts with the user's own switches — mute, camera, screen share, share audio
and the chosen share source — as they were at the drop, or as they were pressed while it
reconnected. A user who had muted comes back muted; one who was sharing comes back
sharing, with nobody pressing anything. That is why a resume is authenticated more
narrowly than a ring. It is acted on only when all of these hold:

* it arrived inside the ratchet, from a sender whose device route checks out against
  the KT-verified roster, like any offer;
* this device holds a dropped call under the same `call_instance_id`, and `resume_of`
  names one of the rooms that call has been in (after a resumed session that broke with
  voice reaching one end only, the two ends resume different drops of the same call and
  each names its own);
* the room offered is not one this device has ever run a session in: a session derives
  the room's keys afresh and starts its frame counters at zero, so a call key is used
  once per device, whatever copies of an offer arrive;
* the sender is the exact device that was in that call — not merely a device of the
  same account (only the in-call device ever sends one; the pair's owner is decided
  between the two device keys);
* the call registry accepts it as a resume: the call is still live, the offer has not
  expired, and its `offer_id` is not one already superseded.

Every resume carries a freshly minted room and key. From the drop until the resumed
session is up, the call is still the device's one call: a hang-up (the button, or the
system's — a headset, a watch, a car), a hold by another call, or the vault locking at
any moment applies to it, and a resume that was hung up while it joined is never
brought up.

Ending the call here while it is being resumed — often while one of the networks is
still down — stops the owner's offers at once; one already on its way may still land, and
a terminal for the call is final whichever of the two arrives first (an offer after it
finds no dropped call to resume, and the registry holds the call ended). The terminal is
posted until the relay has it: an attempt is bounded at 8 s, a fresh one goes every 3 s
while none has answered, and one at once when the network is back; and since a terminal
lives a minute and the peer's window two, it is sealed afresh every 45 s while the last
has not got out, until the window closes. Only a relay's *answer* counts toward a call
control's attempts (a refusal backs off, 1→16 s, and gives up after six); not getting
through is bounded by the control's own expiry.

Media: each side opens `GET /v1/call/{call_id}` (WebSocket, **no authentication** — the
random id is the capability, so the relay cannot link the room to identities). The room
holds at most two members; the relay forwards opaque binary frames between them, stores
nothing, and dissolves the room when either leaves (`{"type":"peer_joined"}` /
`{"type":"peer_left"}` / `{"type":"joined","peers":N}` are the only control frames).

Frame format (constant size, constant 20 ms cadence, both directions, silence included):

```
wire  = seq(8, BE) || XChaCha20-Poly1305(key = HKDF(call_key, direction-label),
                                         nonce = 0^16 || seq, aad = seq,
                                         plaintext = len(2, BE) || opus || zero-pad)
```

`plaintext` is padded to 256 bytes (Opus is CBR 32 kbps, so ~80 bytes of codec output —
the padding is what the wire sees, so the codec bitrate is free to move inside it).
Opus **in-band FEC** is on: each packet carries a low-bitrate copy of the previous frame,
and a receiver that sees exactly one sequence number missing rebuilds it from the packet
that follows. Frame size and cadence are unchanged by any of this, so it costs nothing in
metadata.
Each `seq` is accepted **at most once**, enforced by a sliding 64-frame replay window
rather than by demanding arrival in order — voice rides QUIC unreliable datagrams, where
reordering is the network working normally. (It *was* "must strictly increase", which on
a datagram transport does not merely tolerate reordering badly, it amplifies it: one
frame arriving early advances the mark and every frame still in flight behind it is then
refused as a replay, so a reorder of depth five discards 100 ms of speech at once.)
Forgery and out-of-window frames are dropped.
Direction labels: `sona-call-v1 caller->callee` / `callee->caller`. Keys exist only in
call memory; a new call mints a new id and key.

**Clocking.** The cadence above is a claim about the wire, so it has to be true of the
sender's clock and not merely of its intent. Frames are paced off **absolute deadlines**
advanced by exactly one period, with catch-up bounded to 160 ms and a resync past that:
a stall is worked off frame by frame rather than subtracted from the rate, and a
suspended device wakes to one gap instead of a flood. (An interval timer that re-bases on
the late tick — the obvious implementation, and the one shipped through v0.1.54 — loses
that time permanently, so a single hitch leaves the sender a hair under 50 fps for the
rest of the call. That is a leak of local scheduling into an otherwise content-free
stream, as well as the reason calls chopped.) Receivers hold an **adaptive jitter
buffer**, 60 ms deep on a clean link and up to 200 ms on one that keeps running dry, and
fill genuine gaps with libopus' concealment rather than silence. Neither depth is
observable on the wire: the cadence, the frame size and the padding are the same whatever
the buffer is doing.

A deadline only keeps time if something is there to notice it fall due. The desktop and
Android engines run every call task on one tokio runtime of four workers, and tokio fires
timers (and reads sockets) only from a worker that has parked with nothing to do: a task
whose poll holds its worker for milliseconds holds every timer on the runtime with it,
idle workers or not, and a task it wakes waits behind it in that worker's own slot. So
**no codec work runs on the runtime's workers**: encoders are opened and run on one
thread per call, decoders and the hand-off of decoded frames to the shell on another,
and the tasks that own them await the result (`media::offload`). Measured with a
1280×720 share at thirty frames a second: the tick more than 5 ms late on 19–23 % of
ticks with the encode in the task, on none with it on its own thread.

## Locked call delivery (the call-control layer)

A phone whose Sona vault is locked cannot decrypt a `CallOfferV2` — the ratchet lives in
the vault — so on Android an incoming call is delivered on **two concurrent layers**. The
encrypted offer above carries the media capability and is the only layer that can produce
an answerable ring. Beside it rides a minimal **capsule**, and it exists so a locked or
sleeping phone can ring, stop ringing, and decline.

* **Call-control identity.** Each device mints an X25519 half (opens capsules) and an
  Ed25519 half (signs the relay's mailbox challenge, so a locked device can authenticate
  a subscription at all). The secret is sealed under a key derived from the **device
  key** — not the vault seal key — which is exactly what lets it open while the vault is
  shut, and it is useless off-device (the device key is OS-keyring/Keystore-held). It is
  not a ratchet identity and signs nothing else.
* **Binding.** `CallKeyBinding` is signed by the device's own roster Ed25519 key over
  (username hash, device id, call key, created_at) and verified against the KT-verified
  roster, so no new authority exists and revocation is free: a device off the roster has
  no verifiable binding. `supersedes` makes publication monotonic.
* **Mailbox.** `call_mailbox_hash(username_hash, device_id)` is deliberately distinct
  from every message mailbox, **including the primary's** — the mailbox a call-only key
  can drain must never be the one carrying chat ciphertext.
* **Capsule.** `PayloadKind::CallCapsule`, sealed to that key (ephemeral-sender X25519 +
  HKDF + XChaCha20-Poly1305, sender-anonymous on the wire). It carries version and kind
  (offer/terminal), the `call_instance_id`, the id its ring is keyed under (`offer_id`,
  or a group's `ring_id`), a random single-use `ring_handle`, the caller's verification
  material, the destination device id, audio/video/group flags, absolute
  created/ring/expiry values, the exact reply mailbox, a terminal reason, an anti-replay
  nonce, and the caller device's signature over every one of those fields.
  It carries **no** room id, media key, message content, or reusable capability — a
  capsule cannot answer a call, only present or cancel one.
* **Screening.** While locked, signing keys come from a keyed-hash approved-caller index
  (HKDF over the call-only store key) rather than from the vault. Absent = refused, so a
  blocked or unknown caller cannot ring a locked phone; it still rings normally after
  unlock, which is the safe direction.
* **Convergence.** Both layers name the same registry record, so a device that receives
  both rings **once** — the encrypted offer adopts the capsule's presentation handle. A
  terminal capsule writes the tombstone that stops a late offer from ringing.

## Group calls (mesh of pair rooms)

A group call is a **full mesh of the 1:1 rooms above** — nothing new exists on the
relay, which cannot distinguish a group-call leg from an ordinary voice call while
nobody on it shares a screen. Voice, plus screen shares between members whose clients
support them ("Screen sharing in group calls" below); no camera. A mesh participant
uploads one constant-rate voice stream per other member; clients cap groups at 8 for
calls.

Signaling, inside each pair's ratchet session:

* `GroupCallOfferV2 { group_id, call_instance_id, ring_id, offer_id, call_id, key_b64,
  created_at, ring_expires_at, expires_at, from, caller_device_id, coordinator_*,
  resume, caps? }` — one **pair leg's** ticket. `call_instance_id` names the call across
  all participants; `ring_id` names one logical *ring* (every participant's offer for the
  same ring carries it, which is what makes one ring out of many offers);
  `call_id`/`key_b64` are a fresh 1:1-style room capability + key for this pair only.
  Receiving any offer for an instance also means *the sender is in that call*.
  `caps` is what the sending device can do in the call: `gshare1` = screen sharing in
  group calls. Absent or empty means voice only, and is left off the wire, so an offer
  from a device that advertises nothing is byte for byte what clients through v0.1.69
  send (they ignore the field and send none).
* `GroupCallAnswerClaimV2` / `GroupCallWinnerV2` — the same arbitration as 1:1, with the
  **originating device as the stable coordinator**: each recipient account's devices
  claim, the coordinator names one winner per account, and only that device may emit or
  join pair legs. An answer on one phone therefore cannot leave a sibling in the mesh.
* `GroupCallTerminalV2 { …, reason, actor_device_id, coordinator_* }` — decline / leave /
  cancel. A **coordinator** terminal — from the coordinator's device, with reason
  `caller_cancelled`, `expired` or `transport_error` — ends the logical call for everyone;
  anyone else's, and the coordinator's own `declined_here`, removes only that member's
  pair legs. The starter (the coordinator) sends the coordinator terminal only while
  nobody else is in the call — nobody has joined yet, or everyone who did has left: then
  every ringing device stops. Leaving a call others are in, it sends `declined_here` like
  any member; the others go on, and the call ends when its last member leaves. Members
  still ringing then go on ringing, and their answer claims still go to the starter's
  device, which keeps naming winners until its ring expires. (Through v0.1.69 every
  hang-up of the starter's was the coordinator terminal; v0.1.69 members read the
  starter's `declined_here` as that member leaving.) A starter that never had a pair of
  its own up gives up when the ring's signal expires, as a member does — with
  `declined_here` while others are in the call, `expired` while nobody is.
  Every leave goes to every member, ringing or not, and withdraws the sender's offer from
  a ring. From v0.1.71 a device whose ring (or unanswered claim) holds no offer any more —
  everyone it knew in the call has left — stops ringing by itself after a 5 s grace for an
  offer still on its way, as a missed call (a waiting claim also tells the coordinator it
  is not coming); and a claim that gets no winner within 6 s — 3 s once the starter's leave
  has withdrawn her offer — is given up: the device tells its own other devices the call
  was answered here (`answered_elsewhere`) and gets in as a returning member does (below),
  with the tickets its ring collected. A winner that arrives after that is ignored. Neither
  sends anything a v0.1.69 or v0.1.70 member does not already handle; those devices keep
  ringing to the ring's end.

Deadlines, tombstones, idempotency, wake classes and TTLs are the 1:1 rules verbatim —
initial offers from every participant reuse the starter's absolute deadline, so a slow
member cannot extend the ring, and a `resume` offer for an already-active member is an
urgent silent control that never rings.

Joining (starter and accepter run the same procedure): mint one fresh ticket per other
roster member and send each member their offer (multi-device: fan copies of the same
ticket to every device in the member's verified roster — one of them answers the pair
room, as in a 1:1 ring-all). **Glare rule:** for each pair, the room minted by the
lexicographically smaller identity key wins; both sides compute this locally, the loser's
ticket is ignored and its lonely room is reaped by the relay GC (§ voice calls). So every
pair converges on exactly one two-member room with zero extra round trips.

An accepter's join takes seconds (rosters warmed, its offers posted, audio started), and
other members commonly answer the same ring within that time and offer *it* their legs.
Its won claim therefore stays the account's call until the call is up: every offer for the
call that arrives meanwhile is collected with the tickets received while ringing — never
taken as a new ring — and joined (or ignored, by the glare rule) once the call is up; the
account stays busy to any other call; and a hang-up, a decline/leave from that member, the
coordinator's terminal, or locking the vault in that window ends the join there, the
device then telling every member it is not coming if its offers had already gone out.
(Clients through v0.1.68 left the device with no call state in that window: the offer rang
it again, its ticket was lost with that ring, and the ring's expiry later wrote a terminal
onto the live call.) The starter is in the same position until its own call is up: an
answer claim that beats it is held and decided once it is, and a start that does not come up
ends the call for everyone it rang with the coordinator's terminal. A member is named by the
account its leg's device belongs to — a
contact's key or a device of their verified roster — so one who answered on a linked
device is that member, not an unknown key.

Security is the 1:1 call's, inherited per pair: per-direction HKDF keys, AEAD-bound
per-leg replay windows, constant-size CBR frames. There is **no shared
group key** — a member removed from (or declining) a call simply never receives new pair
tickets, and each leg's keys die with the call. Recipients honor a `GroupCallOfferV2` only
from a ratchet-authenticated sender on the (locally stored) group roster; anyone else's
offer is discarded unanswered. Latency is one relay hop, identical to a 1:1 call; audio
is Opus-encoded once per 20 ms and sealed per leg; inbound legs are decoded per sender
and mixed client-side (i32 sum, saturating).

**Key hygiene / drop recovery.** A pair-room key is used **once, ever**: clients track
every joined room id per call and refuse to re-derive a consumed key (re-deriving would
restart the seal counter — nonce reuse — and a malicious relay could trigger it by
replaying an old offer). A leg that dies *without* a `GroupCallTerminalV2` is a network
drop, not a leave: after a short grace period (2 s, so a genuine leave's terminal can
land) the pair's **owner** offers a fresh room (`resume`-flagged `GroupCallOfferV2`) and
waits in it, posting it again — freshly stamped — until the pair is heard: an offer that
does not reach the relay is retried within seconds (and at once when the network is back),
one that does every 10 s. The other side waits for that room; when none has brought the
pair back after 10 s it sends the owner its own `resume`-flagged offer, which the owner
takes as presence. Each side stops after 3 offers that reached the relay without the pair
coming back — reset when the leg connects, and the owner's also when the member asks (so
the member's asks bound both); offers that never got out are not counted, so a member
offline for any length of time comes back while the call lasts. Nor is an owner's offer
of a room it could not get into itself (its own join failed): that room is offered and
joined again on the same cadence. (Through v0.1.69 those counted, and an owner whose
joins kept failing while its offers got out spent its budget, and the member's asks,
within about a minute; the pair then stayed apart until one of them left the call.)
The non-owner takes the
owner's newest room by the owner's stamp (`created_at`): at once while the peer was never
heard on its current room, otherwise when that leg ends; never an older one.
Deliberate leavers are never re-offered; a leaver's own fresh offer marks a rejoin.

**Getting (back) into a running call.** A member that is not in a call it knows is
running — it left it, was rung and did not join, or its app restarted mid-call — gets in
with nothing but the drop-recovery messages above (its group's call button does this
instead of starting a second call). It sends every other member a `resume`-flagged
`GroupCallOfferV2` for that call (its `call_instance_id`, `ring_id` and coordinator; fresh
stamps; a fresh ticket per pair), which never rings; a member not in that call joins
nothing and only notes that the sender is in it. A member in the call takes it as
presence and no longer counts the sender as departed: for a pair it owns it offers a fresh room, exactly as for a dropped leg; for a
pair the returning member owns, the ticket is the returning member's room and it joins it.
The returning member sits in the rooms it offered for pairs it owns; for pairs it does not
own it says it is there again 2.5 s later (an owner still holding the unused room it
offered with the ring joins that room at the first word and offers it again at the
second), then on the recovery cadence; and it joins any owner's room that reached it while
it was out, until that offer expires. Clients from v0.1.70 also answer a returning member
whose room they took with a `resume` offer of their own after 2.5 s unless the pair is
heard by then (the returning member may not know which of their devices to sit in a room
for). No pair heard and no member's offer within 8 s — unless a member's offer said the
call was running within the last minute — means the call has ended unseen: the returning
member sends every member its leave (`GroupCallTerminalV2`, `declined_here`; never the
coordinator's terminal, even from the coordinator's own device) and starts a fresh call;
members there but no pair up within 20 s: it sends the same leave and stops. What a device
believes is running comes only from what was sent to it: its own leave, the offers of a
ring it did not join (none, when every one of them was withdrawn while it rang), any offer
for a call it is not in (each means the sender is in that
call), minus members' leaves (the starter's leave included); the coordinator's terminal
ends the call, and so does its own leave when everyone it had in the call has left. The
starter gets back in this way too, and its ring's answer claims are decided in the call
again. It is held in
memory only and not acted on once nothing has refreshed it for 12 hours. Members on
v0.1.69 take a returning member in exactly this way (their offer handling is the same);
they only do not answer with their own offer.

**A ring of a device that knows nothing of the running call.** A device that knows nothing
of the call (restarted more than about a minute before, or offline throughout) rings the
group as for a new call. From v0.1.71 a member in the running call of that group — one
that has a pair heard in it — answers the ring's initial offer from its coordinator `busy`
as before, and also brings the ringer into the running call with the drop-recovery
messages above: as the pair's owner, a fresh room offered `resume` (for the running call's
instance, ring and coordinator) and sat in; otherwise its "I am here" `resume` offer. The
ringer reads those as any device outside a call does (each says its sender is in that
call). A ringer on v0.1.71 that is still ringing, as its coordinator, a call of that group
nobody else is in yet (no member heard, no leg or offer of a member held, no pair being
recovered) cancels it with the coordinator's terminal — every device it rang stops
ringing, and a member that had answered is ended as by any cancel — and gets into the
running call exactly as by "Join call". Only the ring's own coordinator is shown in, and
only a ring nobody is in moves: two members ringing at the same moment with no call
running ring as before, and a ring someone already joined stays. Members on v0.1.70 or
older answer `busy` only; a ringer on v0.1.70 does not move, but is left knowing the call
runs ("Join call" once its own ring is over).

**One account on two devices in a call.** The device that gets in last has the call. Each
device of an account that gets into a group call — by answering its ring, or by "Join call"
— sends the account's other devices the self-sync terminal a ring's winner already sends,
`answered_elsewhere` under the call's instance and ring id. A device of that account that
is in that very call (instance and ring), on receiving it from a device of its own verified
roster naming itself as the actor, leaves the call without a word to the members: its legs
close (a screen share it shows is switched off first), its page says the call moved, and it
keeps the call as one it can join. If it started the call, it goes on deciding the answer
claims of members still ringing until the ring expires. A message stamped (by the relay's
clock) more than 2 s before this device got into the call is a late copy and is ignored;
two devices that both got in within 2 s of each other keep the one with the smaller device
id. A member in the call treats a device's leg that ends while another device of the same
account is heard in the call as nothing: no drop shown, no recovery (when the old device
leaves first, as it does when the new one knows it answered — the new one waits 0.8 s
before its legs come up — the member is shown reconnecting for that moment). Nor does it
take back in, on that device's own word, a device the call moved away from — whose legs
ended within 30 s of another device of its account coming up, or that was down when it came
— while that one is heard: an old device coming back from a long outage, past the lifetime
of the message that told it to go, would otherwise put the member in twice. (A device that
sent a leave, or whose leg merely blipped long after the other came, is taken back as any
member.) A device that gets the message while it is itself on its way into the call keeps it
for a minute and weighs it once it is in; a device that keeps the call against the message
(the same moment and the smaller id, or a late copy) sends its own again, once. A device on
v0.1.70
reads the message as it always did (it closes its ring's record and leaves the call
silently at its next leg event), so until then the member is heard twice.

**Screen sharing in group calls (`gshare1`).**
Group share is on by default. The `SONA_GROUP_SHARE` environment variable switches it (`0` off, `1` on; on Android the system property `debug.sona.gshare`). A device with
it off advertises no caps and runs the voice-only engine; its offers and legs carry
exactly v0.1.69's bytes.

*Capabilities are per device* — only the device that won its account's answer joins
legs, and a member's devices may run different versions. A device learns another's from
every offer of it that it accepts for the call, whichever side of glare its ticket falls
on (an owner re-offering a dropped leg never hears from the other side again), except a
stale one: stamped earlier than an offer already learnt from that device, or naming a
room this call has already used. A later offer from the same device replaces what it
said; a member who leaves starts afresh. A control cell from the peer that authenticates
on the leg proves the capability too (a client without it has no control track in a
group call). Unknown is voice only.

*A leg carries nothing new until somebody on it shares.* A leg whose peer has not shown
`gshare1` carries v1 voice frames only — what the voice-only engine sends, so it is
indistinguishable from a voice leg; no control, video or screen-audio cell is ever sealed
for it, and an older member's other pairs are untouched. A leg to a capable peer is the
same while neither side shares: the capability is never announced on the media path.
Anything beyond voice also needs the relay's media level ≥ 2, as in a 1:1 call.

*Two layers on one track.* Each share is encoded once and a copy is sealed per pair with
that pair's own Screen-track key, on track `2`, at one of two layers per pair, switching
at a keyframe: the **full stream** (the 1:1 ladder) to members who ask for it, and a
**thumbnail** to every other capable member — 480 px on its longer side, about one frame
a second, every frame a keyframe that decodes alone (a slow viewer simply gets fewer; a
new one has a picture from its first), without the capture-time SEI. Which layer a viewer
gets is `want`/`serving` (below). The share's sound (track `3`) goes only with the full
stream: the sharer turns it on and off per pair with `track_on`/`track_off` as the layer
changes, and sheds it per pair by the 1:1 rule. Each pair's link is measured, paced and
gated exactly as a 1:1 call's ("Keeping video inside the link" below); one encoder means
one size for all, so the full stream runs at the least of what its viewers' links carry,
a trial of the next step pads every copy together, and a viewer whose own link holds the
rest down is moved to the thumbnail (its `serving` says so) and retried later; when the
sharer's own uplink cannot carry the smallest step to all of them, every one is held on
the thumbnail until a viewer leaves, or for up to eight minutes. Several
members may share at once; each share is a Screen track in its own direction of each
pair, as with two shares in a 1:1 call.

*On every leg (re)start* — a first leg, or one recovered after a drop — the per-leg
control sequences start again and each side says its state again, edge-triggered as a
1:1 call does: the sharer its `track_on` (screen, and screen audio if that viewer is
sent it) and its `serving`; the viewer, once it sees the `track_on`, its current `want`.
What the sharer decided about a viewer's link (moved to the thumbnail, a retry pending)
is kept 30 s across a drop; the link itself is learned afresh, as a resumed 1:1 call's
is.

## Video calls & screen share (media v2)

Camera video, screen sharing, and screen audio multiplex extra **tracks** over the same
blind call room — no second room, no new endpoints, and voice keeps the exact v1 wire
format above.

**Negotiation (three-way, degrade-to-voice):**
* `CallOfferV2`/`CallAnswerClaimV2` carry `caps: ["media2", …]`.
* The relay's `joined` message carries a media level. `"media": 2`: it forwards
  video-sized frames (older relays close connections on them), so clients enable video
  tracks only when **both** the peer's caps and the relay's level say v2 — anything
  less runs a plain voice call. `"media": 3`: it also keeps reliable groups in order
  (see "Reliable groups, and their order" below).

**Track wire format.** A v1 voice frame's first byte is the high byte of a 64-bit
sequence counter — zero for any realistic call — so v2 cells are distinguished by a
nonzero first byte, with no handshake on the media socket:

```
cell  = track(1) || seq(8, BE) || XChaCha20-Poly1305(
            key   = HKDF(call_key, "sona-call-v2 <direction> track <id>"),
            nonce = track || 0^15 || seq, aad = track || seq,
            plaintext = more(1) || chunk_len(4, BE) || chunk || zero-pad)
```

Tracks: `1` camera video, `2` screen video, `3` screen audio, `15` control. Each
track×direction has its own HKDF-derived key and its own sequence, and each sequence is
accepted **at most once**. For video and screen audio that is enforced as
strictly-increasing (regression ⇒ drop): video cells are fragments of a frame and mean
nothing out of order. The **control** track instead runs the same 64-wide sliding replay
window as voice — its cells are whole messages, each travels as its own reliable group,
and a relay that forwards two groups out of order must not cost the one that arrived
second. (What must still be ordered is ordered by the receiver: a `track_on`/`track_off`
is applied only if its control sequence is above the last one applied for that track.) Video cells pad to a 1 KiB grid, cap at 16 KiB plaintext, and fragment larger
encoded frames (`more = 1` on all but the last cell; reassembly is bounded at 256 KiB).
The cell size *below* that cap is the sender's choice and the receiver reassembles
whatever arrives. Control and screen-audio cells are constant-size (128 B / 256 B
plaintext).

**Both ends may share at once.** In a 1:1 call the caller and the callee may each send a
Screen track (and its screen audio) at the same time. That needed no change on the wire:
the key and the sequence are per track *and per direction*, so the caller's Screen track
and the callee's are two unrelated streams that happen to share a track number and a
room, each with its own key, its own sequence, and (in the client) its own encoder and
decoder. The one-share-at-a-time rule clients through v0.1.66 enforced was a client
rule, never a wire one, and it is gone. Each end steers only its own uplink, from the
reports the other end sends about what it receives (below); with both sharing, those
reports travel the reverse direction beside the other share, and take their bytes out
of that link like anything else on it. Group calls carry screen shares (never a
camera) on the same tracks, per pair: "Screen sharing in group calls" above.

**Codecs.** Video is H.264 (OpenH264, built from source) in realtime mode, zero frame
lag, no B-frames, ordinary bitrate rate control for the screen as for the camera — every
frame is sent, coarser while things move and refined back to sharp when they stop. (The
encoder's "screen content" mode holds a fixed quantiser and meets its bitrate only by
skipping frames, which made a ladder of bitrates meaningless and moving content a
slideshow at any of them.) There are **no periodic keyframes**: the transport is
reliable, the receiver asks when its decoder needs one, and a track whose peer does not
report (below) is sent one every 15 s by the session. Screen audio is Opus stereo
64 kb/s CBR at the same 20 ms cadence as voice. Control cells carry `track_on` /
`track_off` / `keyframe_req` (a decoder that lost sync asks the sender to force an IDR,
rate-limited to 1/s/track), plus the three below. A client drops any control message it
does not recognise, which is what lets new ones be added without a version handshake.

Group calls add two (capability `gshare1`, "Screen sharing in group calls" above), sent
only on a leg whose peer has shown `gshare1` — in its group-call offer, or by a control
cell of its own on the leg — so 1:1 calls and legs to older members never carry them:
`want {k, l}` (viewer → sharer: send me layer `l` of track `k`) and
`serving {k, l, r?}` (sharer → viewer: this is what you get; `r: true`, left out when
false: the thumbnail although you asked for the full stream — the sharer's uplink or your
link cannot carry it now). `l`: `0` nothing, `1` the thumbnail, `2` the full stream; a
number a client does not know makes the message unreadable to it and it is dropped, as an
older client drops `want` itself. Each is applied only if its control sequence is above
the last one of its kind applied for that track on the leg; the sequences start again on
a new leg. A viewer that has said nothing is sent the thumbnail. A viewer asks for the
full stream once the share has been on its stage 0.5 s without a break and lets it go
20 s after it left the stage (back within that, nothing is sent); at most one `want` per
share every 0.5 s, and the current one again on every new leg. The sharer sends `serving`
on every change and on every new leg. Like every control cell, both are padded to the
same 128 bytes.

**Keeping video inside the link (`probe` / `probe_ack` / `va`).** Video rides a reliable
transport, so a link too small for it never *fails* — every byte it cannot carry is
accepted by a buffer (the kernel's TCP send buffer, QUIC's send window, the relay's
forwarding queue) and delivered late. An encoder aimed at a fixed bitrate therefore
falls further behind for as long as it runs; measured through an 800 kbit/s uplink the
picture was nine seconds old within fifteen seconds, and the voice — which shares that
bottleneck whatever the transport — went with it. The sender cannot fix what it cannot
see, so the receiver tells it:

* `probe {n}` → `probe_ack {n}` — "do you report on video?" Sent when a local video
  track starts (three attempts, a second apart), never before: a call that carries no
  video carries no control cells. No answer means an older client, whose track runs
  unsteered exactly as before. The first frame of a track waits up to 1.2 s for the
  answer. Answers are rate-limited (one per 250 ms), so a flood of probes is not a flood
  of replies.
* `va {k, s?, h?, v, l?, g?, q?}` — the report, sent every 100 ms while the peer has a
  video track on, and at once (≥ 40 ms apart) when a frame arrives whole or the voice
  goes missing. Only ever sent to a peer that has itself sent or answered a `probe`.
  `k` track; `s` highest cell sequence of that track opened so far; `h` ms since it was
  opened; `v` voice frames opened so far; `l` the least *arrival − nominal send time*
  among voice frames since the last report (ms, receiver clock; the sender uses only
  differences); `g` ms since a voice frame last arrived; `q` bytes waiting for the
  decoder.

The voice is the measuring instrument. It is a numbered frame every 20 ms through the
same bottleneck as the video, so how late it arrives *is* the queue — and is also the
harm to be prevented. (How long a video frame takes to be acknowledged cannot serve: a
keyframe through a slow link takes seconds with nothing queued at all.) From the
reports the sender keeps one picture of the path per call, shared by both of its own
video tracks (camera and screen):

* *A verified rate*: the highest rate at which a large enough stretch of video has been
  seen to arrive while the voice stayed on time. Raised only on that evidence.
* *What a stretch of video says about the link.* So many bytes crossed in so long — but
  that is the link's capacity only if there was a queue in front of them the whole
  time, and the voice is what says so: late when the sample was taken *and still late at
  the next report*. On time at either, the bytes crossed as fast as they were sent, and
  the figure is only a lower bound. Nothing is timed across a report that showed the
  voice *missing* with no video arriving either (the path had stopped; what crossed it
  was timed by the stop), nor across a report that was itself held up on its way back.
  Frames acknowledged by one report are timed together, as one stretch; with camera
  and screen both on, a stretch is of everything that crossed in it, both tracks'. And
  it takes two such figures that agree before the link counts as *measured*: on a path
  whose latency jumps about, a stretch that spans a jump is timed by the jump.
* *Pacing.* All video leaves through one pacer at a small multiple of the verified rate,
  in cells the link takes about one voice interval to carry, so what the link cannot
  take waits in the sending process — where voice never queues behind it — instead of
  in a buffer on the path. On QUIC as on WebSocket: datagrams do not queue behind
  streams in the sender, but they queue behind them in every router after it.
* *The gate.* No new frame is encoded while the pacer holds more than ~120 ms of video,
  while a queue is draining, or while no report has arrived (one frame every 2 s still
  goes, so a far end that fell silent because it saw nothing sees something).
* *The rung and the width.* The verified rate picks a step on a ladder of bitrate and
  frame rate (screen: 3 Mb/s·20 fps down to 170 kb/s·6 fps). The next step up is
  *tried* when the voice has been on time for a while — in all, not in one unbroken
  stretch — kept if it stays on time for the whole of the trial, and tried less often
  each time it does not. What is on trial is allowed to leave (the pace follows it), and
  under the bottom of the ladder a step is 1.4× the rate itself: there is no rate from
  which the next step cannot be taken. A trial is of the link carrying the rung, so the
  rung is *sent*: while one runs, each frame is brought up to what the rung would send
  with an H.264 filler-data NAL unit (type 12, discarded by every decoder) — otherwise a
  screen that is not moving, which sends next to nothing at any rung, could never be
  tried for more and would keep whatever size it opened at or was last cut to. (Each
  frame is padded over the time it stands for — the rung's interval, or up to four of
  them from a source that hands frames over more slowly, so a capture capped at 10 fps
  carries a 20 fps rung all the same. A trial that ends with the rung still not sent
  is not begun again for 4 s, doubling to 2 min.) What
  passes a trial is the *least* the voice was late by over its second half: a queue is
  in front of every frame and lifts that; a path's own jitter does not. A step that is
  refused is left alone for 10 s, doubling to 40 each time the same step is refused
  again — to 320 if the rungs under it were not in use (a still screen, tried on
  padding alone: nothing on it is waiting for the step, and each refusal is a late
  moment for the voice); a cut made with no measurement behind it is tried against
  once, at once, and forgotten if the voice stays on time above it. Resolution follows reluctantly — a change costs a
  keyframe — and a share opens at the smallest size and steps up as the link shows
  what it carries (under a second on a link with room).
* *Hold first; cut on evidence.* Late voice means a queue, but not whose, nor for how
  long — and a path that merely *stopped* for a moment (a Wi-Fi scan, the far end's own
  loop held up) looks the same when first seen. So the first answer is always the same
  and costs nothing that lasts: nothing new is started. What follows tells them apart.
  Back on time within a listening window (300 ms): a stall, and the rate is untouched.
  Still late after one, with video of ours out there to account for it — or the link
  *measured*, through the queue, to carry less than is being asked of it: the rate is
  cut, once, to a little under what was measured (one step, if nothing was). Still late
  once nothing of ours has been on the path for a while: the path is late by itself
  (jitter, a route that just got longer) — any cut is undone and that much lateness is
  tolerated from then on. Lateness that keeps *growing* with nothing of ours in the way
  is a link that cannot carry the voice; video stays out of it.
* *Abandoning.* If the link collapses under a frame already half sent, the rest of it
  is dropped rather than finished at the new rate. The cells that did leave are
  followed by a gap in the track's sequence, on which a receiver discards the frame it
  was assembling; the next frame is a keyframe.
* *Shedding.* While the verified rate is under ~180 kb/s the share's own audio track is
  switched off (`track_off`), and comes back above ~420 kb/s: it costs as much as the
  voice and is the first thing to go. It is also silent for the length of a listen —
  it is the one other thing of ours on the path — and if the voice comes back only
  then, and is late again as soon as the sound returns, it rests (8 s, doubling to
  32): under a screen that hardly moves the sound, not the picture, is the weight.
  (Only holds that began with the voice *arriving* late count toward that; a path that
  merely stops for a moment now and then has room for the sound.)

A peer that has reported once is never treated as one that cannot; if its reports stop,
the sender holds rather than reverting to an unsteered full-rate stream. Outbound video
always adapts: there is no user switch for it. The engine keeps an internal toggle
that governs only how *this* end sends (off, its own video goes out unsteered, as from
a client before any of this, while it goes on answering probes and reporting what it
receives); the shipped clients leave it on.

What the relay sees of this: a control cell at the start of each video track, and the
receiver's report cadence while video flows — constant-size cells, on a call it could
already see was carrying video. Everything measured is inside the seal.

What the relay sees of a call's tracks, and of two shares at once: a cell's track byte
comes before the seal (it is authenticated as part of the AAD, not encrypted), so the
relay can tell a Screen track from a Camera track, and screen audio from voice, in each
direction, and can see each one start and stop. With both people sharing it sees
video-class bandwidth and report cadence in both directions, and that both directions
are Screen tracks: that both are sharing, and when each started and stopped — never
what. Two cameras at once already showed it that shape; what is new is only that both
directions can say "screen". Hiding it would take the cover traffic the threat model
already declines ([THREAT_MODEL.md](THREAT_MODEL.md), "Video calls & screen share").
In a group call it sees the same per pair room, and from the two layers' bandwidth also
whether the receiving member has that share on their stage ([THREAT_MODEL.md](THREAT_MODEL.md),
"Group calls & group screen share").

**Capture time, in-band.** Each encoded access unit is prefixed with an H.264 SEI
(user-data-unregistered) carrying the capture time in milliseconds since the sender's
media session began; the receiver holds decoded frames in a small de-jitter buffer
(80 ms on a clean link, up to 250 ms on one that has shown it needs it, never more than
48 MB of pictures) and shows them at the pace they were captured, skipping to the
newest when several come due at once. Decoders ignore an SEI they do not recognise, so
a client without this support decodes a stamped stream unchanged, and an unstamped
stream is shown frame-by-frame on arrival as before. A group share's thumbnails are
unstamped: each is shown as it decodes, and the full stream that replaces one starts a
timeline of its own.

**Reliable groups, and their order.** On QUIC a reliable group is one unidirectional
stream. A relay announcing `media >= 3` in `joined` forwards groups to every member in
the order their sender sent them, and a client may then send each cell of a frame as a
group of its own — the far end sees a large frame arrive piece by piece, and the
sender's pacing is visible end to end. To a relay announcing `2` a frame is sent as one
group (one stream, written into as its cells are released), because that relay may
reorder groups. A receiver gives up on a group only after 2 s *without a byte*, not
2 s in all: a slow downlink must still be able to receive a large frame. The relay
holds at most 8 MiB toward any one member and drops what arrives for it beyond that.

**Hardware encoding (desktop, optional, invisible on the wire).** A full-resolution
software encode can cost more per frame than the frame interval it is aiming for, and
the casualty is not the video — it is the 20 ms voice tick, which then has to fight the
encoder for a core. Where the machine has a GPU encoder the shell supplies one:
**Media Foundation** on Windows (one path for NVIDIA/AMD/Intel — `MFTEnumEx` returns
whatever the driver registered) and **NVENC** on Linux/NVIDIA. Both are loaded at
runtime and never linked, so a machine without them starts and runs exactly as before.

Three properties keep this from being a risk:
* *It changes nothing above the encoder.* The trait hands back an Annex-B access unit
  and everything downstream — sealing, cells, padding, the wire — is byte-identical to
  the software path. A peer cannot tell which encoded a frame, and old clients need no
  changes.
* *It has to prove itself.* Before a call depends on it, a backend encodes a synthetic
  frame and must hand back something **our own decoder** accepts as a keyframe of the
  right size. One failure and hardware encode is off for the life of the process.
  The fallback is not a degraded mode — it is the software encoder that was always there.
* *It never sees a key.* Encoding happens **before** sealing: the encoder turns pixels
  into an access unit and the media layer seals that with the per-call, per-track key.
  No key, no plaintext frame and no ciphertext ever reaches a driver.

Transient failures are separated from permanent ones: NVENC caps concurrent sessions per
driver and other applications spend from the same budget, so one track failing to get a
session falls back for that track alone and leaves a track that is encoding happily
untouched.

**Relay changes.** The per-frame cap rises to the largest v2 cell (16 409 bytes +
headers) and each member gets a token-bucket byte budget (1 MiB/s sustained, 4 MiB
burst) so the blind relay cannot be repurposed as a bulk pipe. The relay still stores
nothing and still cannot read or forge any frame.

## QUIC media path (`/v1/call/quic` + UDP)

WebSocket media rides TCP: one lost packet stalls every frame behind it. Calls prefer
a QUIC mapping when both the relay and the network allow it; the fallback to
WebSocket is silent and per-leg (the relay bridges transports inside one room, so a
QUIC caller and a WS callee interoperate).

**Discovery.** `GET /v1/call/quic` → `{"enabled":bool,"port":u16,"cert_sha256":b64}`.
The relay mints a fresh self-signed certificate at every boot; the client pins the
exact DER hash it fetched over the HTTPS channel it already trusts (no certificate
management for operators, no CA involved). ALPN `sona-media-v1`. The QUIC TLS layer
is transport armor only — media above it is end-to-end encrypted regardless.

**Mapping.**
* *Join*: the client opens one bidirectional stream and writes the 32-hex call id;
  the server answers with the same newline-framed JSON lines the WebSocket path uses
  (`joined` / `peer_joined` / `peer_left`) for the life of the call. A room dissolved
  by hangup may instead arrive as the connection-close reason `peer_left` (close
  frames deliver their reason atomically; a control line could still be unflushed).
* *Loss-tolerant frames* — voice (first wire byte `0`) and screen-audio cells (first
  byte `3`) — ride **unreliable datagrams**: a lost frame plays as 20 ms of silence
  and never stalls the stream. The datagram send queue is held to eight frames
  (~160 ms): QUIC congestion-controls datagrams like everything else, and quinn's 1 MiB
  default is seventy-four seconds of voice on a 14 kB/s stream — a path whose window has
  collapsed then buffers a minute of speech and dribbles it out, which the far end hears
  as long silences followed by bursts of the past. Voice is worthless late, so the
  transport drops it while it is still recent. Receivers tolerate gaps *and* reordering: voice runs a
  sliding replay window, so a datagram that overtakes its neighbours costs nothing and
  the ones behind it still open. (Screen-audio cells still use a high-water mark and do
  drop reordered cells — same class of fault, a separate fix.)
* *Loss-intolerant cells* — video (`1`/`2`) and control (`15`) — travel in groups on
  **one short unidirectional stream per encoded frame**, each cell prefixed
  `u16 BE len`. Reliable within a frame, independent between frames: a retransmit
  delays only its own frame and the H.264 reference chain never breaks.
* *Bridging*: toward a WS member each cell becomes its own binary frame; toward a
  QUIC member the relay applies the same datagram/stream policy by first wire byte.
  Reliable groups are forwarded to a QUIC member **in arrival order by a single writer**:
  the client reads streams in the order they were opened, and a group that overtakes
  its predecessor is, to the receiver, a sequence regression.
* *Demotion*: a leg measuring **≥15 % packet loss for two consecutive 5 s windows**
  marks this network UDP-hostile and the next quarter-hour of calls skip QUIC entirely.
  Measured 2026-08-02: one client's connection lost 160 of every 340 packets it sent for
  a whole call, while the same machine minutes earlier on the WebSocket path delivered
  251 frames of 251. quinn had transmitted every datagram — the network ate them. A
  transport whose only advantage is latency is worth nothing on a link that is not
  delivering, so the always-works path takes over.
* *Pinning the fallback*: `SONA_CALL_TRANSPORT=ws` skips the QUIC attempt entirely. An
  escape hatch for UDP-hostile networks, and the controlled comparison that says whether
  a bad call is bad **because** of the transport — no log can answer that from one leg.

**Isolation is part of the mapping, not an implementation detail.** Splitting the two
classes across datagrams and streams buys nothing unless every party — sender, relay,
receiver — also *drains* them independently. A reliable group is only complete when its
last byte lands, which on a lossy or congested link is a retransmit away; any place that
waits for that in the same task as voice has re-created head-of-line blocking above the
transport that was chosen to avoid it. Both ends had exactly that bug, and the symptom was
not "video is slow" but "the whole call breaks up while someone shares": voice stopped
being captured, sent, forwarded and decoded for as long as one video frame took to arrive.
Two rules follow, and both are load-bearing (a third, that no codec work holds a runtime
worker, is under "Clocking" above):

* **Never await a reliable send or read on the voice path.** Outbound video belongs to its
  own task; a relay must read datagrams in a task that no stream read can park.
* **Drain stream groups in order, one at a time.** Frames must reach a decoder in encode
  order — a small P-frame overtaking a large keyframe breaks the reference chain, and the
  recovery (another keyframe) is larger still. Order costs nothing here, because a stream
  read can only ever delay *later video*, never voice.

Abuse bounds match the WS leg: same per-frame cap, same per-connection byte budget,
join must arrive within 5 s, stream groups are capped at 300 KiB.

**What v2 deliberately does *not* hide** (unlike voice): video bitrate varies with
motion and keyframes, and turning a track on/off is visible to the relay as a bandwidth
change. Cells are padded to coarse buckets and the encoder is bitrate-capped, but the
honest claim is: the relay learns *"this call has video-class bandwidth"*, never
content, identities, or IPs. Voice frames keep their perfectly constant size + cadence
even during a video call.
