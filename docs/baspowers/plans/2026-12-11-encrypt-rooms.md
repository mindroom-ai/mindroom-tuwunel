# Offline Local-Room History Encryption Tool Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: implement this plan task-by-task with the skill named in **Execution**. Steps use checkbox (`- [ ]`) syntax.

**Execution:** `baspowers:subagent-driven-development` (via MindRoom's `implement_and_review` workflow on `sol@xhigh` with staged cross-family review) — multi-module Rust crypto + RocksDB migration tool where correctness mistakes risk irreversible data loss.

**Goal:** Build and test a standalone offline Rust CLI crate at `tools/encrypt-rooms/` (`tuwunel-encrypt-rooms`) in `mindroom-tuwunel` that converts explicitly selected local-only rooms (already carrying `m.room.encryption`) into fully encrypted rooms with zero plaintext bodies, media, redaction originals, or search tokens left in Tuwunel's RocksDB/media store, while delivering Megolm keys to all authorized devices, server-side key backups, and optional Matrix room-key export files.

**Architecture:** Standalone Cargo workspace under `tools/encrypt-rooms/` (outside root `Cargo.toml` `members`) depending on `../../src/{core,database,matrix,service}` by path plus `vodozemac` (`insecure-pk-encryption`), `aes`/`ctr`/`hmac`/`pbkdf2`/`sha2`, `clap`, and `zeroize`. Opens Tuwunel via `Services::build(server)` without calling `Services::start()` (no background workers/migrations/network). Splits cleanly into `preflight`, `crypto`, `media`, `transform`, `scrub`, `verify`, and `main`.

**Tech Stack:** Rust 2024 edition (matching workspace `rust-version = "1.95.0"`), `tuwunel_service`, `tuwunel_database`, `tuwunel_core`, `tuwunel_matrix`, `ruma`, `vodozemac` (`insecure-pk-encryption`), `aes`, `ctr`, `hmac`, `pbkdf2`, `sha2`, `base64`, `clap`, `zeroize`, `serde_json`.

**Spec:** `docs/baspowers/specs/2026-12-11-encrypt-rooms-design.md`

## Global Constraints

- **Zero upstream diff:** Do NOT modify any file under root `src/`, root `Cargo.toml`, or root `Cargo.lock` unless a strictly necessary `pub` visibility tweak is proven unavoidable by `rustc` (if any is needed, keep it ≤5 lines).
- **Public repo hygiene:** Use only generic `example.com`, `@alice:example.com`, `@bob:example.com` in code, docs, tests, and comments — zero personal/private domains, usernames, or hostnames.
- **Remote Linux build host:** Run all `cargo build` / `cargo clippy` / `cargo test` inside the repository's `.#dynamic` Nix development shell on a Linux build host.
- **Fail closed everywhere:** Refusal on missing/wrong `m.room.encryption` algorithm, any remote/federated server or historical remote member/sender, pending delayed events, PDU > 65,535 bytes after encryption, or unreachable historical session recipient without `--export-keys-dir`.
- **Dry-run by default:** `migrate` performs zero mutations unless `--apply` is explicitly passed.
- **Olm sender binding:** Create one ephemeral `vodozemac::olm::Account` (synthetic `device_id = "MIGRATE_<8-hex>"`) per `(room_id, original_sender)` so `m.room_key` to-device events use `sender = original_sender` (avoiding `MismatchedSender` shields in `matrix-sdk-crypto` and never colliding with verified devices in `matrix-nio`).

## Review Focus

- **Backfilled PDUs (24-byte raw keys) vs normal PDUs (16-byte raw keys):** Scanning `pduid_pdu` must process both key lengths without skipping or corrupting keys.
- **Thread root embedded plaintext (`unsigned.m.relations.m.thread.latest_event`):** Even if a thread root itself is skipped (or transformed before its latest reply), its stored `unsigned.m.relations.m.thread.latest_event` plaintext copy must be replaced with the encrypted representation.
- **Shared media across rooms:** Encrypting media under a new `mxc://` URI and scanning all non-migrated rooms before `--delete-unreferenced-media` must never break unconverted rooms that share the same original `mxc://`.
- **Fallback-key & multi-session Olm delivery:** A device with 0 OTKs and 1 fallback key must still receive all Megolm sessions over a single reused Olm outbound session without exhausting keys or failing.
- **Matrix room-key export wire compatibility:** Exported `-----BEGIN MEGOLM SESSION DATA-----` files must decrypt byte-for-byte with `matrix-nio`'s `import_keys()` (version byte `0x01`, 16-byte salt, 16-byte IV with bit 63 cleared, 4-byte big-endian PBKDF2 rounds, PBKDF2-HMAC-SHA-512 64-byte derived key split into 32-byte AES-256-CTR key + 32-byte HMAC-SHA-256 key, 32-byte trailing HMAC).

---

### Task 1: Crate Scaffold & Cryptographic Primitives (`crypto.rs`)

**Files:**
- Create: `tools/encrypt-rooms/Cargo.toml`
- Create: `tools/encrypt-rooms/src/lib.rs`
- Create: `tools/encrypt-rooms/src/crypto.rs`

**Interfaces:**
- Produces:
  - `EncryptedAttachment { v: String, url: String, key: JwkKey, iv: String, hashes: BTreeMap<String, String> }`
  - `encrypt_media_bytes(plaintext: &[u8], new_mxc: &str) -> Result<(Vec<u8>, EncryptedAttachment)>`
  - `decrypt_media_bytes(ciphertext: &[u8], file: &EncryptedAttachment) -> Result<Vec<u8>>`
  - `MigrationIdentity { account: vodozemac::olm::Account, device_id: OwnedDeviceId }`
  - `MigrationSession { room_id: OwnedRoomId, sender: OwnedUserId, device_id: OwnedDeviceId, sender_key: String, ed25519_key: String, session_id: String, session_key: String, exported_session_key: String, outbound: vodozemac::megolm::GroupSession }`
  - `encrypt_backup_session(backup_pub_key_b64: &str, session: &MigrationSession) -> Result<serde_json::Value>` (exact `KeyBackupData` JSON using `vodozemac::pk_encryption::PkEncryption`)
  - `encrypt_room_key_export(sessions: &[ExportedKeyEntry], passphrase: &str, rounds: u32) -> Result<String>` (Matrix `BEGIN MEGOLM SESSION DATA` format)
  - `decrypt_room_key_export(armored: &str, passphrase: &str) -> Result<Vec<ExportedKeyEntry>>`
  - `encrypt_olm_room_key(olm_session: &mut vodozemac::olm::Session, sender: &UserId, sender_ed25519: &str, recipient: &UserId, recipient_ed25519: &str, recipient_curve25519: &str, session: &MigrationSession) -> Result<serde_json::Value>`

- [ ] **Step 1:** Create `tools/encrypt-rooms/Cargo.toml` with standalone `[workspace]` table, path dependencies on `../../src/{core,database,matrix,service}`, `vodozemac` (with `insecure-pk-encryption` feature), `aes`, `ctr`, `hmac`, `pbkdf2`, `sha2`, `base64`, `rand`, `clap`, `serde`, `serde_json`, `zeroize`, `ruma`, `tokio`, `futures`, `tempfile` (dev-dependency).
- [ ] **Step 2:** Write unit tests in `tools/encrypt-rooms/src/crypto.rs` covering:
  - `test_media_encrypt_decrypt_roundtrip_and_tamper_detection` (verifies unpadded base64url JWK `k`, unpadded base64 `iv` with counter half zeroed, unpadded base64 `hashes.sha256`, `v == "v2"`, and hash mismatch error on tampered ciphertext).
  - `test_pk_backup_roundtrip` (encrypts `MigrationSession` via `encrypt_backup_session`, decrypts with `vodozemac::pk_encryption::PkDecryption`, parses `ExportedSessionKey` into `InboundGroupSession`, decrypts a Megolm message).
  - `test_room_key_export_roundtrip_and_wrong_passphrase` (encrypts + decrypts `BEGIN MEGOLM SESSION DATA` and rejects tampered HMAC or wrong passphrase).
  - `test_olm_room_key_delivery_roundtrip` (creates recipient `vodozemac::olm::Account`, claims OTK, encrypts 2 Megolm sessions over 1 reused Olm session, recipient decrypts both PreKey/normal messages and imports both `InboundGroupSession`s).
- [ ] **Step 3:** Implement `crypto.rs` and run `cargo test --lib` on remote build host; verify all 4 unit tests pass.
- [ ] **Step 4:** Commit Task 1.

---

### Task 2: Media & Long-Text Sidecar Re-encryption (`media.rs`)

**Files:**
- Create: `tools/encrypt-rooms/src/media.rs`

**Interfaces:**
- Consumes: `crypto::{EncryptedAttachment, encrypt_media_bytes}`
- Produces:
  - `MediaMigrationState { replaced_mxcs: BTreeMap<String, EncryptedAttachment>, skipped_external_mxcs: Vec<String>, inline_mxc_warnings: Vec<String> }`
  - `rewrite_content_media(services: &Services, content: &mut serde_json::Value, uploader: &UserId, dry_run: bool, state: &mut MediaMigrationState) -> Result<()>`
  - `delete_unreferenced_media(services: &Services, migrated_rooms: &BTreeSet<OwnedRoomId>, old_mxcs: &BTreeSet<String>) -> Result<MediaDeleteReport>`

- [ ] **Step 1:** Write unit tests covering `url` -> `file`, `info.thumbnail_url` -> `info.thumbnail_file`, `m.new_content.url` -> `m.new_content.file`, `m.new_content.info.thumbnail_url` -> `m.new_content.info.thumbnail_file`, `io.mindroom.long_text` v2 sidecar JSON rewriting, and inline `formatted_body` MXC warning reporting.
- [ ] **Step 2:** Implement `media.rs` reading local media bytes directly from Tuwunel's local storage provider (never triggering lazy remote HTTP fetches), writing ciphertext blobs via `services.media` under fresh random `mxc://<server_name>/<new_id>` with `content_type: "application/octet-stream"` and no plaintext filename, and scanning non-migrated rooms (`pduid_pdu` + `eventid_originalpdu`) before deleting unreferenced old MXCs and all their thumbnail variants (`mediaid_file`, `mediaid_user`, storage provider files).
- [ ] **Step 3:** Run unit tests on remote build host; verify PASS.
- [ ] **Step 4:** Commit Task 2.

---

### Task 3: Preflight Audit & PDU Transformation (`preflight.rs`, `transform.rs`)

**Files:**
- Create: `tools/encrypt-rooms/src/preflight.rs`
- Create: `tools/encrypt-rooms/src/transform.rs`

**Interfaces:**
- Consumes: `crypto::*`, `media::*`
- Produces:
  - `RoomPreflightReport`, `MemberReadiness`, `PreflightSummary`
  - `run_preflight(services: &Services, room_ids: &[OwnedRoomId], require_online_delivery: bool) -> Result<PreflightSummary>`
  - `RoomMigrationResult { room_id, encrypted_events, skipped_events, stickers_converted, thread_roots_rewritten, sessions: Vec<CohortSession>, replaced_old_mxcs: BTreeSet<String>, inline_mxc_warnings: Vec<String> }`
  - `transform_room(services: &Services, room_id: &RoomId, dry_run: bool) -> Result<RoomMigrationResult>`

- [ ] **Step 1:** Write unit tests in `transform.rs` for:
  - Event classification (state, `m.room.encrypted`, `m.reaction`, `m.room.redaction`, redacted empty content -> skipped; `m.room.message`, `m.sticker`, `io.mindroom.*` timeline -> transformed).
  - Outer envelope: `m.relates_to` preserved, `m.new_content` kept strictly inside ciphertext, MindRoom `encryption_visible_metadata` allowlist (`io.mindroom.stream_status`, `io.mindroom.silent_schedule`, `io.mindroom.suppress_push`, `io.mindroom.visible_router_echo`, `io.mindroom.config_confirmation_reaction_id`) copied with exact type checks, `device_id` present.
  - `m.sticker` converted to inner `m.room.message` (`msgtype: "m.image"`).
  - 65,535-byte PDU size check failing closed when exceeded.
- [ ] **Step 2:** Implement `preflight.rs`:
  - Verify `m.room.encryption` exists with exact `"algorithm": "m.megolm.v1.aes-sha2"`.
  - Verify strict local-only history: `roomserverids`, all `m.room.member` state events, all PDU senders in `pduid_pdu` (16-byte + 24-byte keys), and all room outliers in `eventid_outlierpdu` belong to `server_name`. Warn if `m.federate` is not `false`.
  - Verify 0 pending `delayid_event` rows for the room.
  - Audit every joined member's `keyid_key` devices, `onetimekeyid4225_otk` counts, `userdeviceidalgorithm_fallback`, and `backupid_algorithm`.
- [ ] **Step 3:** Implement `transform.rs`:
  - Scan all `pduid_pdu` rows for the room (both 16-byte and 24-byte raw keys).
  - Compute visibility cohort per event via `services.state_accessor.try_user_can_see_event(...)`.
  - Encrypt per `(room_id, original_sender, visibility_cohort)`, write transformed PDUs to `pduid_pdu` (canonical JSON preserving unknown fields), and rewrite `unsigned.m.relations.m.thread.latest_event` on all thread roots + strip `io.mindroom.title` / `io.mindroom.latest_reply`.
- [ ] **Step 4:** Run unit tests on remote build host; verify PASS.
- [ ] **Step 5:** Commit Task 3.

---

### Task 4: Scrubbing, Key Delivery, Verification & CLI (`scrub.rs`, `verify.rs`, `main.rs`, `README.md`)

**Files:**
- Create: `tools/encrypt-rooms/src/scrub.rs`
- Create: `tools/encrypt-rooms/src/verify.rs`
- Create: `tools/encrypt-rooms/src/main.rs`
- Create: `tools/encrypt-rooms/README.md`

**Interfaces:**
- Consumes: `preflight::*`, `transform::*`, `media::*`, `crypto::*`
- Produces:
  - `scrub_room(services: &Services, room_id: &RoomId, shortroomid: ShortRoomId, transformed_event_ids: &BTreeSet<OwnedEventId>, dry_run: bool) -> Result<ScrubReport>`
  - `deliver_keys(services: &Services, sessions: &[CohortSession], opts: &DeliveryOptions) -> Result<DeliveryReport>`
  - `verify_rooms(services: &Services, room_ids: &[OwnedRoomId], decrypt_export: Option<(&Path, &str)>) -> Result<VerifyReport>`
  - CLI binary `tuwunel-encrypt-rooms` with subcommands `preflight`, `migrate`, `verify`.

- [ ] **Step 1:** Implement `scrub.rs`:
  - Wipe all `tokenids` entries with `shortroomid` prefix and verify 0 rows remain by re-scanning.
  - Delete `eventid_originalpdu` and paired `timeredacted_eventid` rows for events belonging to the room (collecting any referenced MXCs).
  - Delete `threadrootid_titlecounts` entries for the room.
  - Inspect `eventid_outlierpdu` for the room: leave state outliers intact, scrub/transform eligible non-state timeline outliers, fail closed on unexpected state dependencies.
  - Trigger `services.db.compact()` when `--compact` is enabled.
- [ ] **Step 2:** Implement key delivery (`deliver_keys`):
  - Olm `m.room_key` via `users.add_to_device_event()` reusing 1 Olm session per `(migration_identity, user, device)` using `take_one_time_key` with fallback to `userdeviceidalgorithm_fallback`.
  - Server-side Key Backup via `services.key_backups.add_keys()` using `PkEncryption`.
  - Optional per-user Matrix room-key export files (`--export-keys-dir`, `--export-passphrase-file`) with `0600` permissions.
  - Zeroize all secret material on drop.
- [ ] **Step 3:** Implement `verify.rs`, `main.rs` (`clap` CLI), and `README.md` (generic operator runbook: snapshot/clone -> online `m.room.encryption` -> `preflight` -> `migrate --dry-run` -> `migrate --apply` -> `verify --decrypt-with-export` -> cutover).
- [ ] **Step 4:** Build + run `cargo clippy --all-targets -- -D warnings` on remote build host; verify clean build.
- [ ] **Step 5:** Commit Task 4.

---

### Task 5: End-to-End Integration Tests & `matrix-nio` Interop Test

**Files:**
- Create: `tools/encrypt-rooms/tests/{common/mod.rs,migration_history.rs,migration_media.rs,migration_delivery.rs,migration_guards.rs,import_nio.py}`

- [ ] **Step 1:** Write comprehensive integration tests against a real temporary Tuwunel `Services::build()` RocksDB:
  1. `test_full_room_migration_and_verify`: plaintext messages, `m.replace` edits, thread root + reply (asserting `unsigned.m.relations.m.thread.latest_event` on root has no plaintext!), `m.reaction` untouched, state events untouched, redacted event + `eventid_originalpdu` wiped, `tokenids` wiped to 0, `threadrootid_titlecounts` wiped to 0, `m.sticker` converted to `m.image`, image + thumbnail + `io.mindroom.long_text` v2 sidecar re-encrypted under new MXCs, shared MXC in an unconverted room preserved while unreferenced MXC deleted, `verify --decrypt-with-export` passes and decrypts every message and media blob with verified SHA-256.
  2. `test_visibility_cohort_segmentation`: `history_visibility: joined` room where `@bob:example.com` joins midway; verifies `@bob` receives ONLY the post-join Megolm session via to-device, backup, and export file, while `@alice` receives both.
  3. `test_olm_otk_fallback_and_key_backup_delivery`: tests 1 device with OTKs + 1 device with 0 OTKs & 1 fallback key + active `m.megolm_backup.v1.curve25519-aes-sha2` backup; verifies recipient `vodozemac::olm::Account` decrypts all queued `todeviceid_events` (single Olm session reused across multiple Megolm sessions), and `PkDecryption` decrypts all `backupkeyid_backup` rows with `backupid_etag` incremented.
  4. `test_fail_closed_guards_and_idempotency`: verifies refusal on missing `m.room.encryption`, wrong algorithm, remote historical member/sender, pending delayed event, PDU exceeding 65,535 bytes, unreachable member without `--export-keys-dir`; verifies `--dry-run` mutates nothing; verifies second `--apply` on already-migrated room is a clean idempotent no-op.
- [ ] **Step 2:** Run full test suite + `cargo fmt --check` + `cargo clippy --all-targets -- -D warnings` on remote build host; verify 100% pass and 0 warnings.
- [ ] **Step 3:** Run a quick Python `matrix-nio` (`vodozemac` / `nio.crypto.Olm.import_keys`) interop verification against an exported key file produced by `tuwunel-encrypt-rooms` to prove byte-for-byte compatibility with MindRoom bots.
- [ ] **Step 4:** Commit Task 5.
