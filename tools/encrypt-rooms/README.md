# Offline Tuwunel room history encryption

`tuwunel-encrypt-rooms` migrates **explicitly selected, local-only rooms** whose
current `m.room.encryption` state already enables `m.megolm.v1.aes-sha2`. It keeps
room and event IDs, threads, edit targets and reactions. It does **not** rewrite
the room DAG or re-sign events. Changing event content invalidates the stored
content hashes and signatures: never federate a room after this migration.

Build in the repository's `.#dynamic` Nix development shell:

```sh
cd tools/encrypt-rooms
cargo build --release --locked
```

## Runbook

1. While Tuwunel is running, enable encryption with a Matrix client in every
   selected room. Confirm members have usable devices or active Megolm backup
   versions, or arrange private delivery of per-user export files.
2. Stop Tuwunel and anything sharing the database or media store. Snapshot the
   database **and each local media provider**. First run the entire procedure on
   a writable ZFS clone (or an equivalent copy) of that snapshot, with a config
   that points exclusively at the clone. Run the offline tool with outbound
   networking disabled; it opens RocksDB without starting any Tuwunel workers.
3. Audit the room list, warnings and recipient readiness. Run the dry-run and
   review its output before applying. `--room` can repeat; `--rooms-file` adds
   one room ID per line (blank lines and `#` comments are ignored).

   ```sh
   tuwunel-encrypt-rooms --config clone.toml --room '!room:example.com' preflight
   tuwunel-encrypt-rooms --config clone.toml --room '!room:example.com' migrate --dry-run
   ```

   An unset or true `m.federate` is refused by default. Only use
   `--allow-unfederated-history` if adequate external records establish the
   room never federated and you can ensure it will never federate. It never
   bypasses checks for remote senders, members, outliers or servers. Missing
   historical state snapshots are also refused: current membership is not an
   adequate substitute when distributing historical keys.

   Pending delayed events in selected rooms must be sent or cancelled first.
   If a `delayid_finalised` record still contains content that would need
   encryption, let Tuwunel expire it before migrating (finalised records are
   normally kept for about a week). RocksDB normally removes TTL-expired rows
   during compaction, so scans can still see them until compaction runs. The
   tool leaves delayed-event outcomes intact.
4. Apply using the same selection. Add export options to preflight/dry-run too
   if any recipient of historical keys needs exports. Use a nonempty ASCII
   passphrase so exports work with matrix-nio's standard string-passphrase
   import. Trailing line endings are removed. Protect the passphrase file
   separately from the exports.

   ```sh
   tuwunel-encrypt-rooms --config clone.toml --room '!room:example.com' migrate \
     --apply --export-keys-dir room-keys --export-passphrase-file passphrase.txt
   ```

   The apply builds its complete plan before writing. It durably stores keys
   and new media, then scrubs and syncs the search and thread-title indexes
   in bounded batches before atomically committing the PDU, redaction-original
   and expiry changes. Files, key delivery and index scrubbing are not part
   of the PDU transaction. If apply is interrupted or fails,
   **restore the database and media from the same snapshot**, set aside any
   generated exports, and retry from the restored copy. Do not attempt to
   resume a failed run on production. Plan memory scales with selected
   history keys and metadata, media descriptors, and the bytes of retained
   writes and newly generated sidecars. Preflight and dry runs without media
   deletion do not retain PDU write bytes. Existing blobs and sidecars are
   processed one at a time; apply re-reads them and checks the resulting
   ciphertext hash against the plan before writing. The number of search
   keys does not grow the scrub batch beyond its fixed byte budget. Allow
   additional memory for RocksDB; tune `rocksdb.cache_capacity_mb` and
   `cache.capacity_modifier` in the offline configuration if needed.
5. Audit the resulting clone and verify decryption with an export for a user
   authorized to see all the selected messages (shown here for
   `@alice:example.com`). Export filenames are base64url of the full Matrix
   user ID, without padding, plus `.megolm`. Files are created with mode `0600`
   and are not overwritten. Deliver each file only to its intended user,
   with the passphrase over a separate trusted channel.

   ```sh
   tuwunel-encrypt-rooms --config clone.toml --room '!room:example.com' verify
   tuwunel-encrypt-rooms --config clone.toml --room '!room:example.com' verify \
     --decrypt-with-export room-keys/QGFsaWNlOmV4YW1wbGUuY29t.megolm \
     --passphrase-file passphrase.txt
   ```

   Decryption verification is strict. A partial cohort export, or pre-existing
   encrypted messages whose keys aren't in the supplied file, won't pass. Use
   the ordinary storage audit for those cases. Test importing the key files
   and reading messages and attachments with the actual clients on the clone.
6. Repeat on the stopped production database after taking a fresh snapshot.
   Keep the service stopped until verification succeeds. Coordinate client,
   backup and snapshot retention separately before retiring old copies.

## Scope and options

- `migrate` is read-only without `--apply`. Preflight and verify also open
  RocksDB read-only. Configuration comes from the explicit `--config` file,
  without environment overrides. `--json` produces machine-readable reports.
- `--no-to-device` and `--no-key-backup` disable individual delivery methods.
  Reachability is checked for each historical session recipient with the
  enabled methods, including whether the pre-key inventory is sufficient
  across distinct synthetic senders. Olm to-device messages originate from
  ephemeral `MIGRATE_*` device IDs. Server Key Backup and room-key export files
  work across clients regardless of trust in that device. Clients configured
  to drop keys from unknown devices rely on Key Backup or export files.
- Only filesystem-backed media is supported. Local attachments and long-text
  JSON sidecars at recognized locations receive fresh encrypted MXCs. External
  or inline MXCs in custom fields are reported, not fetched or rewritten.
  Existing encrypted file descriptors are preserved, including copies under
  `info`; their local MXCs are protected from media deletion.
- `--delete-unreferenced-media` is opt-in. The tool checks retained events,
  originals, pending and finalised delayed events, and local plaintext and
  encrypted long-text sidecars before removing old local media and its variants.
  An unreadable retained local sidecar blocks cleanup. The tool also preserves
  media referenced outside PDUs by user avatars and profiles, room account
  data, URL previews, the space hierarchy, and cached membership state
  (`userroomid_invitestate`, `userroomid_knockedstate`, and
  `userroomid_leftstate`). It cannot see references inside already encrypted
  events, remote caches, or arbitrary files. Review warnings and shared
  references first. If Tuwunel's legacy `media.compat_file_link` option was ever
  enabled, dangling compatibility symlinks may retain filename metadata and
  should be audited separately.

  Existing incremental-sync clients may keep cached plaintext events and old
  MXCs. Coordinate a cache clear and full resync before deleting old media,
  or after the server restarts if deletion runs during the offline migration.
- Apply requests exhaustive compaction of touched RocksDB columns by default.
  Use `--compact=false` to skip that operation. Compaction isn't a guarantee of
  secure erasure: RocksDB WALs, snapshots, filesystem free space, backups,
  cache copies and clients need separate handling.
- The tool encrypts `m.room.message`, stickers (as `m.image`), `io.mindroom.*`,
  `com.mindroom.*`, and `org.matrix.msc4075.rtc.notification` in the plaintext
  timeline. State, reactions, redactions and already encrypted events are not
  converted. Unsupported plaintext timeline types fail closed.
- Edits with a timeline target must match its sender and type (an already
  encrypted target has no visible original type), and must target a non-state
  event. A valid edit whose target is missing is still encrypted and counted
  as an orphan edit. If a plaintext target survives only as a non-timeline
  outlier, the dependency on that outlier still blocks migration. Plaintext
  non-state outliers with no known dependency are scrubbed without removing
  their rows; state outlier content is never altered.
- The tool sizes Megolm events before advancing the ratchet. For oversized
  text edits it first shortens only the outer fallback. If an `m.text`,
  `m.notice`, or `m.emote` still exceeds the PDU limit, it writes the complete
  content (including the edit wrapper, if any) into an encrypted
  `io.mindroom.long_text` v2 JSON sidecar. An edit's preview carries the sidecar
  reference inside `m.new_content`. Existing v2 previews can be shortened
  without wrapping the existing sidecar again. Oversized ordinary media
  messages and unsupported sidecar formats that would need shrinking fail
  preflight; attachment files are never replaced with JSON previews.
- The 65,535-byte PDU budget excludes Tuwunel's derived `unsigned.m.relations`
  bundle. Bundled copies, including a thread's latest reply, are still
  encrypted and checked against the larger served-PDU limit.
