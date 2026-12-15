# Offline Local-Room History Encryption Tool (`tuwunel-encrypt-rooms`)

**Date:** 2026-12-11
**Repository:** `mindroom-tuwunel`
**Path:** `tools/encrypt-rooms/` (standalone Cargo package outside root `[workspace].members`)

## Purpose & Scope

Provide a one-time offline migration CLI (`tuwunel-encrypt-rooms`) for operators who control a Tuwunel homeserver and want to convert **explicitly selected local-only (non-federated)** rooms that have already enabled `m.room.encryption` into fully encrypted rooms, eliminating historical plaintext message bodies, unencrypted media, redaction originals, and search tokens from Tuwunel's RocksDB and media store while preserving `!room_id`, `$event_id`, threads, edits, and reactions.

### Explicit Non-Goals & Tradeoffs
- **Never for federated rooms:** Changing a stored PDU's `type` and `content` while retaining its `$event_id` invalidates its Matrix v4+ content hash and server signature. Local Tuwunel client reads do not revalidate local PDU hashes, but remote homeservers will reject mutated events. The tool **fails closed** if any target room has ever had remote servers, remote members, or remote senders, or allows federation (`m.federate != false` is warned/guarded via `--allow-unfederated-history` only when verified 0 remote participants ever existed).
- **Not a replacement for storage/backup rotation:** RocksDB bottommost compaction removes old plaintext SSTs inside the active database directory, but prior ZFS snapshots, disk backups, and external client/bot caches must be rotated separately by the operator.
- **No online mutation:** Runs strictly offline with `tuwunel.service` stopped (after taking a snapshot/backup, testable first on a clone). Opens Tuwunel via `Services::build(server)` **without** calling `Services::start()`, with outbound network access disabled so neither migrations, background workers, nor lazy media fetches can run.

## Architecture & Package Layout

Standalone Cargo package at `tools/encrypt-rooms/` (excluded from root `Cargo.toml` `members = ["src/*", "src/api/*"]` so upstream rebase surface, main `Cargo.lock`, and main `tuwunel` binary remain completely untouched):

```
tools/encrypt-rooms/
  Cargo.toml           # own [workspace] table, path deps on ../../src/{core,database,matrix,service} + vodozemac (insecure-pk-encryption) + aes/ctr/hmac/pbkdf2/sha2/rand/clap/zeroize
  Cargo.lock           # independent lockfile
  README.md            # operator runbook (ZFS clone test -> preflight -> online m.room.encryption -> offline migrate -> verify -> cutover)
  src/
    main.rs            # CLI entry point (preflight | migrate | verify)
    lib.rs             # library entry point for integration tests
    preflight.rs       # fail-closed room validation, local-only history check, member E2EE readiness audit, PDU/media inventory
    crypto.rs          # Megolm session management, Olm PreKey delivery, PkEncryption key backup (m.megolm_backup.v1.curve25519-aes-sha2), AES-256-CTR media encryption, Matrix key-export file format
    media.rs           # recursive MXC discovery (content.url, thumbnail_url, m.new_content, io.mindroom.long_text sidecars), ciphertext upload under new MXC, safe unreferenced-media cleanup
    transform.rs       # PDU transformation, visibility-cohort & sender segmentation, outer envelope (m.relates_to + MindRoom visible metadata), thread-root latest_event rewrite, 65KB size guard
    scrub.rs           # tokenids wipe + zero-row verification, eventid_originalpdu/timeredacted_eventid cleanup, threadrootid_titlecounts cleanup, outlier audit/transform, RocksDB compaction
    verify.rs          # post-migration DB audit + optional end-to-end decryption & media hash verification
  tests/
    common/mod.rs         # shared real Tuwunel Services/RocksDB fixture
    migration_history.rs  # end-to-end history migration, decryption & verification
    migration_delivery.rs # visibility cohorts, key delivery & Python interop
    migration_guards.rs   # fail-closed guards, CLI behavior & idempotency
    migration_media.rs    # media deletion and retained references
    import_nio.py         # matrix-nio room-key export import
```

## Pre-Step (Online)

Before stopping Tuwunel, the operator enables `m.room.encryption` (`{"algorithm": "m.megolm.v1.aes-sha2"}`) on every target room via normal Matrix Client-Server API (e.g. client room settings or bot `/encrypt confirm`). This lets Tuwunel's normal state-resolution and signing path write a valid `m.room.encryption` state event so the offline tool never synthesizes room DAG state.

## Subcommands & Data Flow

### 1. `preflight` (Read-Only Audit)
Inputs: `--config <tuwunel.toml>`, `--room <!room_id>...` (and/or `--rooms-file <path>`), optional `--json`.
Checks every target room and fails closed (non-zero exit) if any hard prerequisite fails:
1. **Room exists** and has a `ShortRoomId`.
2. **Encryption enabled:** Reads `m.room.encryption` state event and verifies exact `"algorithm": "m.megolm.v1.aes-sha2"` (does not rely on `is_encrypted_room()` presence-only check).
3. **Strict local-only check:** Verifies zero remote servers in `roomserverids`, AND scans all historical `m.room.member` state events, all PDU senders in `pduid_pdu`, and any outliers in `eventid_outlierpdu` for the room — every user ID and server name must match `config.server_name`.
4. **No pending delayed events:** Checks `delayid_event` for pending delayed events targeting the room (fail closed if any exist).
5. **Event & size inventory:** Counts encryptable timeline events (`m.room.message`, `m.sticker`, custom non-state timeline events like `io.mindroom.*`), already-encrypted events, redacted events, thread roots with plaintext `unsigned.m.relations.m.thread.latest_event`, edits (`m.replace`), stickers, media MXCs, `io.mindroom.long_text` v2 sidecars, `tokenids` rows, `eventid_originalpdu` rows, and flags any event whose Megolm-wrapped PDU would exceed 65,535 bytes.
6. **Per-member E2EE readiness:** For every joined member (human or bot), inspects `keyid_key`, `onetimekeyid4225_otk`, `userdeviceidalgorithm_fallback`, and `backupid_algorithm`:
   - Lists active devices with valid Curve25519 + Ed25519 keys, OTK count, fallback key presence.
   - Reports whether the user has an active `m.megolm_backup.v1.curve25519-aes-sha2` backup version.
   - Checks each historical session's recipients for at least one enabled key-delivery path, accounting for pre-key budgets across synthetic senders. An unreachable recipient fails preflight unless `--export-keys-dir` is supplied.

### 2. `migrate` (Dry-Run by Default; `--apply` to Mutate)
Inputs: same room selection + `--apply`, `--delete-unreferenced-media`, `--export-keys-dir <dir>` + `--export-passphrase-file <path>`, `--compact` (default true on `--apply`), `--no-to-device` / `--no-key-backup` (default both enabled).

Execution per target room:
1. **Run `preflight` checks first** — abort before any write if any room fails validation.
2. **Collect all room PDUs** from `pduid_pdu` scanning **both** 16-byte normal and 24-byte backfilled raw keys (`matrix/pdu/raw_id.rs`), preserving chronological order.
3. **Classify each PDU:**
   - **Skip (leave untouched):** State events (`state_key.is_some()`), `m.room.encrypted`, `m.reaction`, `m.room.redaction`, already-redacted events (`content` empty or `unsigned.redacted_because` present).
   - **Transform:** All remaining timeline events (`m.room.message`, `m.sticker`, custom `io.mindroom.*` timeline events).
   - **Prevalidate edits:** For `m.replace` edits, verify target exists and edit has valid structure before type becomes opaque `m.room.encrypted`.
4. **Segment by `(original_sender, visibility_cohort)`:**
   - For each transformable event, compute the sorted set of joined members for whom `services.state_accessor.try_user_can_see_event(user_id, room_id, event_id)` returns `true`.
   - Maintain one ephemeral `vodozemac::olm::Account` (with synthetic device ID `MIGRATE_<8-hex>`) per `(room_id, original_sender)` and one `vodozemac::megolm::GroupSession` per `(room_id, original_sender, visibility_cohort)`.
   - Capture both `GroupSession::session_key()` (signed `SessionKey` for `m.room_key`) and `GroupSession::to_inbound().export_at_first_known_index()` (`ExportedSessionKey` for Key Backup & room-key export files) **before** encrypting message index 0.
5. **Re-encrypt media & sidecars (when `--apply`; plan-only in dry-run):**
   - Inspect local `mxc://<server_name>/<media_id>` references in:
     - `content.url` -> replace with `content.file` (`v: "v2"`, AES-256-CTR + SHA-256), removing `content.url`
     - `content.info.thumbnail_url` -> replace with `content.info.thumbnail_file`, removing `content.info.thumbnail_url`
     - `m.new_content.url` -> `m.new_content.file`
     - `m.new_content.info.thumbnail_url` -> `m.new_content.info.thumbnail_file`
     - `io.mindroom.long_text` v2 sidecars (`encoding: "matrix_event_content_json"`): reads local sidecar bytes directly from local storage (never triggers lazy remote fetch), recursively re-encrypts any local `url`/`thumbnail_url` inside the sidecar JSON if present, encrypts the sidecar JSON itself with AES-256-CTR + SHA-256, and stores it under a new `mxc://` URI in `file` (removing `url`).
   - Also audit & report (non-silently) any unencrypted inline `mxc://` references in `formatted_body` or custom fields (`io.mindroom.tool_approval`, canvas data) so operators see exact residual media coverage.
   - Store each encrypted blob under a **new** random `mxc://<server_name>/<new_media_id>` with `content_type: "application/octet-stream"` and no plaintext filename in `mediaid_file` metadata.
   - **Stickers (`m.sticker`):** Because `matrix-nio` requires `content.url` on `m.sticker` (`Schemas.sticker`), convert encrypted `m.sticker` inner event type to `m.room.message` with `"msgtype": "m.image"` (preserving `body`, `info`, and encrypted `file`), and report the count.
6. **Build outer `m.room.encrypted` PDU:**
   - Inner Megolm plaintext JSON: `{"room_id": ..., "type": <inner_type>, "content": <transformed_inner_content>}`.
   - Outer `type`: `"m.room.encrypted"`.
   - Outer `content`:
     - `"algorithm": "m.megolm.v1.aes-sha2"`
     - `"ciphertext"`: Megolm base64 ciphertext
     - `"session_id"`: Megolm session ID
     - `"sender_key"`: ephemeral account Curve25519 key
     - `"device_id"`: synthetic `MIGRATE_<8-hex>` (required by `matrix-nio`)
     - `"m.relates_to"`: copied from original `content["m.relates_to"]` if present (never copying `m.new_content` outside!)
     - MindRoom outer metadata allowlist copied verbatim if present with matching types:
       - `io.mindroom.stream_status` (`str`)
       - `com.mindroom.config_confirmation_reaction` (`str`)
       - `io.mindroom.silent_scheduled` (`true`)
       - `io.mindroom.suppress_push` (`true`)
       - `com.mindroom.visible_router_voice_echo` (`true`)
   - Preserve original PDU fields (`event_id`, `room_id`, `sender`, `prev_events`, `auth_events`, `origin_server_ts`, `depth`, `hashes`, `origin`, `unsigned`, `msc4354_sticky`) using canonical JSON modification so unknown fields are not silently dropped.
   - Assert serialized PDU size <= 65,535 bytes (fail closed if exceeded).
7. **Rewrite thread root embedded `latest_event`:**
   - Scan every PDU in the room; if `unsigned.m.relations.m.thread.latest_event` exists and references a transformed event (or contains plaintext), replace it with the transformed encrypted client-event representation (or strip plaintext fields) and remove any stored `io.mindroom.title` / `io.mindroom.latest_reply` fields from `unsigned.m.relations.m.thread`.
8. **Scrub auxiliary plaintext maps:**
   - Delete all `tokenids` keys with the room's `ShortRoomId` prefix; independently iterate the prefix afterwards and assert 0 rows remain.
   - Delete `eventid_originalpdu` and paired `timeredacted_eventid` rows for events belonging to the room (recording any media MXCs they referenced).
   - Delete `threadrootid_titlecounts` rows for the room.
   - Audit `eventid_outlierpdu` for the room: never delete state outliers; transform or scrub eligible non-state timeline outliers and fail closed on ambiguous dependencies.
   - If `--delete-unreferenced-media` is set: scan all non-migrated rooms' `pduid_pdu` + `eventid_originalpdu` for any occurrence of replaced plaintext `mxc://` IDs; delete each old plaintext `mxc://` (and all its thumbnail/variant rows in `mediaid_file`, `mediaid_user`, and local `<db>/media/<sha256>`) only when unreferenced by any non-migrated room, logging any skipped shared media and warning about opaque already-encrypted rooms.
9. **Deliver Megolm session keys to authorized recipients:**
   - For each `(room_id, original_sender, visibility_cohort)` session and each authorized user in `visibility_cohort`:
     - **Direct Olm to-device (`todeviceid_events`):** For each of the user's devices in `keyid_key` with valid Curve25519 + Ed25519 keys, reuse **one** outbound Olm session per `(migration_account, recipient_user, recipient_device)` (consuming at most 1 OTK via `users.take_one_time_key`, falling back to `userdeviceidalgorithm_fallback` when OTKs are empty), encrypt an `m.room_key` Olm payload (`sender`, `recipient`, `recipient_keys.ed25519`, `keys.ed25519`, `type: "m.room_key"`, `content: {algorithm, room_id, session_id, session_key}`), and enqueue via `users.add_to_device_event()` (advancing `globals.next_count()`).
     - **Server-side Key Backup (`backupkeyid_backup` + `backupid_etag`):** If the user has an active `m.megolm_backup.v1.curve25519-aes-sha2` backup in `backupid_algorithm`, encrypt the Matrix backup JSON (`{algorithm, sender_key, session_key: exported_session_key, sender_claimed_keys: {ed25519}, forwarding_curve25519_key_chain: []}`) using `vodozemac::pk_encryption::PkEncryption::from_key(backup_public_key)` and write `KeyBackupData { first_message_index: 0, forwarded_count: 0, is_verified: false, session_data }` via `services.key_backups.add_keys(...)` (which enforces the latest version and bumps `backupid_etag`).
     - **Optional Matrix Room Key Export files (`--export-keys-dir`):** Write one standard encrypted Matrix room-key export file (`-----BEGIN MEGOLM SESSION DATA-----`, AES-256-CTR + HMAC-SHA-256 + PBKDF2-HMAC-SHA-512) per authorized user containing only the sessions in cohorts that user can see, usable with `matrix-nio` `import_keys()` or client manual import.
10. **Compact RocksDB** (`db.compact()`) when `--compact` is enabled.

### 3. `verify` (Read-Only Post-Migration Audit)
Inputs: `--config <tuwunel.toml>`, `--room <!room_id>...`, optional `--decrypt-with-export <file>` + `--passphrase-file <path>`.
Asserts:
- 0 remaining plaintext non-state/non-reaction/non-redaction/non-redacted events in `pduid_pdu`.
- 0 plaintext `unsigned.m.relations.m.thread.latest_event` copies on thread roots.
- 0 rows in `tokenids` for the room's `ShortRoomId`.
- 0 rows in `eventid_originalpdu` for the room's events.
- 0 rows in `threadrootid_titlecounts` for the room.
- When `--decrypt-with-export` is supplied: decrypts the export file, imports every `ExportedSessionKey` into `vodozemac::megolm::InboundGroupSession`, decrypts every `m.room.encrypted` event in the room, asserts valid JSON inner `{room_id, type, content}`, and for every `file` / `thumbnail_file` object verifies the ciphertext exists in Tuwunel's local media store, matches `hashes.sha256`, and decrypts cleanly via AES-256-CTR.

## Security & Privacy Requirements
- Zeroize ephemeral Olm/Megolm secret material and passphrases in memory after use (`zeroize`).
- Never print session keys, passphrases, or message bodies in logs/stdout.
- Zero private/deployment-specific names or domains anywhere in code, docs, tests, or CLI defaults.

## Testing Strategy
1. **Unit tests** inside `tools/encrypt-rooms/src/`:
   - AES-256-CTR media encrypt/decrypt round-trip + SHA-256 hash verification + unpadded base64 JWK (`kty: "oct"`, `alg: "A256CTR"`, `key_ops: ["encrypt", "decrypt"]`, `ext: true`).
   - `PkEncryption` backup payload round-trip against `vodozemac::pk_encryption::PkDecryption`.
   - Matrix room-key export (`BEGIN MEGOLM SESSION DATA`) encrypt/decrypt round-trip (PBKDF2-HMAC-SHA-512 + AES-256-CTR + HMAC-SHA-256) matching `matrix-nio`'s exact `import_keys()` binary layout.
   - Outer `m.room.encrypted` envelope construction (`m.relates_to`, `encryption_visible_metadata`, `m.new_content` kept inside ciphertext, `m.sticker` -> `m.image`).
2. **End-to-end integration tests** (`tools/encrypt-rooms/tests/migration_*.rs`) using a real temporary Tuwunel RocksDB + `Services::build()`:
   - Full room migration: plaintext messages, edits (`m.replace`), threads (verifying root `unsigned.m.relations.m.thread.latest_event` is rewritten!), reactions (untouched), state events (untouched), redacted events + `eventid_originalpdu` scrubbed, `tokenids` wiped to 0, `m.sticker` converted, media + thumbnails + `io.mindroom.long_text` v2 sidecars re-encrypted under new MXCs, shared media in another unconverted room preserved while unreferenced media deleted.
   - Visibility cohort segmentation (`history_visibility: joined`): member joining later only receives Megolm keys for events after join, verified via `try_user_can_see_event`.
   - Key delivery verification:
     - Decrypts queued `todeviceid_events` using a real recipient `vodozemac::olm::Account` (testing BOTH OTK path and fallback-key path with 0 OTKs, and verifying 1 Olm session reused across multiple Megolm sessions).
     - Decrypts `backupkeyid_backup` entries using a real `vodozemac::pk_encryption::PkDecryption` and verifies `backupid_etag` incremented.
     - Decrypts exported key file and runs `verify --decrypt-with-export` end-to-end.
   - Fail-closed negative tests: missing `m.room.encryption`, wrong encryption algorithm, federated/remote member in room history, pending delayed event, event exceeding 65,535 bytes after Megolm wrapping, idempotent re-run on already-migrated room.
3. **Interoperability verification (live/clone gate before prod):**
   - Test `matrix-nio`'s `import_keys()` directly against a generated export file in Python to prove byte-for-byte compatibility with MindRoom bots.
   - Test on a real ZFS clone of the server database before touching production.
