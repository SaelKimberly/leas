# Plan: Binary config storage, canonical identity v5, and prepared ingest

- **Goal:** store `ProtocolConfig` as a compact binary blob, normalize every
  wire-sensitive field to canonical bytes before the UID is computed, collapse
  semantic duplicates into one protocol row, and replace literal-inlined bulk
  inserts with bounded cached prepared statements.
- **Status:** implemented and accepted. S0 `dea01ca2`, S1 `af5544f1`, S2 `2d185e94`, T0.5 `6b251c1c`; ADR 0020.
- **Plan basis:** `docs/research/2026-11-30-binary-config-storage.md`
  (§1–§7.13) plus the user's decisions in the 2026-11-30 session. This is not a
  formal spec; the research document is the evidence and the decisions it
  records are the approved requirements for this plan.
- **Baseline refs:** `AGENTS.md` (identity, migrations, raw SQL, allocator);
  `docs/reference/database.md`; `docs/reference/database-manual-sql.md`;
  `crates/leas-proto/src/proto_spec/identity.rs`;
  `crates/leas-db/src/schema/rekey.rs`; `crates/leas-db/src/driver/mod.rs`;
  ADR 0012 (owned driver/migrations), ADR 0001 (the old bind-cost reading).
- **Tech stack:** Rust 2024 workspace; toasty 0.11 + the vendored Turso driver;
  `rmp-serde` for the blob; `serde` custom impls for human-readable vs binary.
- **Architecture:** canonical typed wrapper → canonical identity bytes → one
  codec blob → `Protocol.config`; ingestion goes `BulkSink` → bounded prepared
  statement cache → driver; one marker-gated pass canonicalizes, re-encodes,
  and rekeys; all readers have one decoder for legacy JSON and binary.

**Compatibility boundary**

- No `SCHEMA_VERSION` cursor bump: the config column type is a model change, not
  DDL. Fresh files get `BLOB` from `push_schema`; existing `TEXT`-affinity files
  keep storing blobs unchanged (verified with tursodb).
- `IDENTITY_VERSION` 4 → **5** is a deliberate global re-key: every stored uid
  changes once; `rekey_once` rebuilds and merges same-uid collision groups.
- `app_meta.identity_version` remains the single DATA marker; it now gates the
  combined canonicalize + rekey + binary-encode pass. No separate
  `config_codec` marker.
- Wire formats do not change: canonical strings for share-link/JSON export,
  canonical bytes for identity and the DB blob. The `config` column stops being
  human-readable in the database; export remains canonical text.
- Old JSON configs remain readable through a migration-only `Value::String`
  arm. It is not a runtime fallback for freshly written rows.

**TDD Route:** auto → **strict**. Authority: repository test conventions plus
the change's signals — persistence, migration, identity contract, producer and
consumer paths. Every behavior task starts with a failing test; mechanical
column/reader re-pointing is gated by existing parity tests and the new
round-trip tests.

**Change Necessity:** storage alone leaves every consumer re-parsing the same
config; typed storage alone leaves UID aliases; prepared ingest alone leaves
the JSON text and hex cost. All three are required for the user-visible result:
one row per semantic config, one decode per use, and a smaller/faster import.

**Ripple Signal Triage — fires on all relevant signals**

1. **Persistence + migration:** `Protocol.config`, `protocols` raw readers,
   `rekey`, `export`, and the two marker-gated data steps.
2. **Contract:** `ProtocolConfig` field types are consumed by
   `leas-db`, `leas-native`, `leas-config`, `leas`, and the oracles.
3. **Producer and consumer:** ingestion writes the config; identity,
   capability, dial, purge, export, and the page read it.
4. **Retirement:** literal-inlined blob writes, `String` UUID fields on
   VLESS/TUIC, the non-canonical REALITY/TLS fields, and the
   `uuid_bytes`-per-dial parse are retired, not duplicated.
5. **Driver boundary:** prepared reuse needs a new bounded cache path in the
   vendored driver; it must not reintroduce turso's unbounded text-keyed cache.

**Canonical owners (no new owner beyond the typed wrappers and the sink):**
`leas-proto/src/proto_spec/canonical.rs` (typed field wrappers),
`identity.rs` (identity bytes), `common.rs` (security writes),
`vless.rs`/`vmess.rs`/`tuic.rs`/`wireguard.rs` (per-kind parsers),
`leas-db/src/codec.rs` (blob codec), `models_toasty.rs` (field),
`driver/mod.rs` (bounded prepared cache), `schema/rekey.rs` (rekey/dedup),
`database.rs` (writers/readers).

**Plan Pressure Test:** one owner per fact (canonical field → identity → blob →
writer); no second persistence path; no fallback owner. The prepared cache is
bounded and opt-in, preserving the fork's reason for existing. The plan is
executable inline; migration and identity tasks are sequential.

---

## Slice S0 — canonical fields (identity code, not activated)

**Commit contract:** each S0 task lands as reviewed code+tests in the single
integration branch. S0 makes no release, DB-open, or migration claim; the
identity bump and activation exist only in S1/T1.3.

### T0.1 — RED: canonical wrapper contract

New: `crates/leas-proto/src/proto_spec/canonical.rs`.

Types and behavior to test:

- `RealityPbk([u8; 32])`: base64url no-pad, accepts padded/unpadded input,
  rejects wrong length; human-readable serializes the canonical string,
  binary serializes 32 bytes.
- `ShortId([u8; 8])`: hex, case-insensitive, even length, ≤16 chars; right-pads
  zeros; `is_zero()`; human-readable emits the minimal lower-case prefix;
  binary emits 8 bytes. Odd length and >16 reject.
- `SpkiPin([u8; 32])`: base64 standard (accept URL-safe), 32 bytes; canonical
  base64.
- `Mldsa65Verify(Box<[u8; 1952]>)`: base64 any of the four alphabets; canonical
  one.
- `Canonical<T> { Valid(T), Invalid(TinyText) }`: a malformed legacy value
  round-trips as `Invalid` without making `Deserialize` fail.

RED tests in `canonical.rs` + `common.rs`:

- JSON round-trip of each accepted spelling; binary round-trip via
  `rmp_serde::to_vec_named`/`from_slice` with `serialize_bytes` in the binary
  arm (assert the encoded blob length, not just equality).
- uppercase/lowercase hex, padded/unpadded base64, `"01"`/`"0100"`, empty/all-
  zero `sid`; every alias pair maps to the same canonical value.
- odd-length `sid`, >16 hex, wrong `pbk`/pin length, invalid base64: `Invalid`
  arm, no panic.
- `Debug` of the typed public fields is unchanged; no redaction needed for
  public keys.

### T0.2 — integrate canonical fields into the security structs

Files: `common.rs`, `vless.rs`, `vmess.rs`, `tuic.rs`, `wireguard.rs`,
`hysteria2.rs`, `ssh.rs`/`ss.rs` only if a fixed-binary field is found.

- Replace `RealityOpts.pbk/sid/mldsa65_verify`, `TlsOpts.pin_sha256`, and
  `WireguardConfig.private_key/public_key/preshared_key` with the wrappers.
- `Hysteria2Config.pin_sha256` mirrors `security.tls.pin_sha256`: keep the
  field for export but set both from one canonical value at parse/normalize and
  validate equality; do not let two owners disagree.
- Add `normalize_security()` (or extend the existing per-kind normalize hook)
  so parser and stored-config rekey produce the same canonical value. Ingestion
  rejects `Invalid`; stored rows keep it for `is_undialable_shape`.
- Update all builders/exporters to read the wrapper's canonical string. Native
  decoders (`security/reality.rs`, `security/fingerprint.rs`, `pin.rs`) take the
  typed bytes, not re-decoded strings; keep their error classification.
  WireGuard key consumers in `protocol/wireguard/core` and `stack` take the
  typed bytes/base64 where their wire needs it; no second decoder.

Verification: `cargo nextest run -p leas-proto -p leas-native`; the pinned
reference vectors for `pbk`/`sid`/pin/mldsa65 remain byte-equal.

### T0.3 — UUID normalization: VLESS, TUIC, VMess

Files: `vless.rs`, `vmess.rs`, `tuic.rs`, `protocol/vless/header.rs`,
`protocol/vmess/mod.rs`, `capability.rs`.

- VLESS: `uuid: Uuid`; keep `uuid_origin` for non-UUID userinfo. Canonical UUID
  input lowercases with no origin; non-UUID derives `Uuid::new_v5(nil, raw)` and
  keeps the raw origin.
- TUIC: `uuid: Uuid` (parser already validates).
- VMess: `uuid: Uuid` + `uuid_origin: Option<TinyText>`. Parse policy: UUID
  forms parse; non-empty strings hashed to UUIDv5 only in the set the pinned
  clients accept. Choose the Xray-compatible set (32–36 hex parse, 1–31 v5,
  empty/>36 rejected) and record the sing-box wider set as an explicit
  capability gap, or implement `UuidOrId` per the research note. The plan
  executes the conservative Xray set first; a row outside it stays `Invalid`
  and is not silently v5-derived.
- `write_identity` hashes `uuid` bytes only; `uuid_origin` is excluded (same
  rule as VLESS today). Export/reconstruct uses origin when present.
- `header::uuid_bytes` keeps its signature for VLESS; VMess/native read the
  canonical UUID directly, no per-dial string parse.

RED tests: uppercase UUID and 32-hex no-hyphen input collapse to one canonical
UUID; VMess short arbitrary id derives the same UUIDv5 as Xray/sing-vmess;
invalid VMess >36 is `Invalid` and capability refuses it; origin survives
export but never changes identity.

### T0.4 — identity byte writer (code only; not activated)

Files: `identity.rs`, `common.rs`, each `write_identity`.

- Add `IdentityWriter::cred_bytes(key, &[u8])` and
  `nonempty_bytes(tag, Option<&[u8]>)`; both frame tag+length+bytes.
- `write_security`: `pbk` 32 bytes, `sid` 8 bytes (or canonical prefix), pin 32,
  mldsa65 1952; no human-readable strings.
- `write_identity`: VLESS/TUIC/VMess `cred_bytes("uuid", uuid.as_bytes())`;
  WireGuard private/preshared keys use `cred_bytes`; public keys use
  `nonempty_bytes`.
- **Do not bump `IDENTITY_VERSION` and do not run rekey in S0.** The writer's
  byte stream is pinned by tests, but S0 claims no shippable database state: it
  leaves old rows on v4 IDs while new writes use the new bytes. That is
  acceptable because S0 is reviewed code+tests on the branch, not a release.
  The bump, canonical rewrite, codec encode, and dedup are one activation pass
  in T1.3.

RED tests: identity byte stream pins the 16-byte UUID frame, the 32-byte key
frames, and the 8-byte `sid` frame; a canonical-string write and the old path
differ, proving the version bump is required.

### T0.5 — secret hygiene (scoped)

Files: `canonical.rs`, credential fields (`vless.rs`, `vmess.rs`, `tuic.rs`,
`trojan.rs`, `ss.rs`, `hysteria2.rs`, `wireguard.rs`).

- `SecretString`/`SecretBytes` with `ZeroizeOnDrop`, redacted `Debug`, no
  `Display`, mode-aware serde; apply to passwords/auth/private keys/PSK.
- UUID credentials may use a secret wrapper if the public-key fields stay
  plain; do not zeroize `pbk`/`sid`/pin/mldsa65.
- Zero the codec encode buffer after use.
- Explicit non-goal: erasing DB files, OS caches, or every parser intermediate.
- Tests: `Debug` redacts, drop zeroes (unit-level), equality/serde still
  canonical, no log leaks in existing error paths.

---

## Slice S1 — binary config storage

### T1.1 — RED: the `Bin<T>` toasty adapter and codec

New: `crates/leas-db/src/codec.rs`; field type in `models_toasty.rs`.

- Implement `Bin<T>` exactly as the research proof: `Load`, `Field`,
  `IntoExpr`, `Assign`, `CompatibleWith<tag::Blob>`; `field_ty` returns
  `Type::Bytes`; `Load` accepts `Value::Bytes` (msgpack) and, for migration,
  `Value::String` (legacy JSON).
- Codec: one-byte version + `rmp-serde` `to_vec_named`/`from_slice`; reject an
  unknown version with a typed error.
- `use rmp-serde` in `leas-db/Cargo.toml`; no new codec in `leas-proto`.
- Tests: create/query round-trip through a real toasty SQLite DB with a nested
  `serde_json::Value`; legacy JSON text decodes; unknown version errors;
  stored `typeof(config)='blob'`; `Deferred` include works.

### T1.2 — model and raw DB readers/writers

Files: `models_toasty.rs`, `database.rs`, `export.rs`, `schema/rekey.rs`,
`profiles_query.rs` (only if the projection comment/decoder changes).

- `config: Deferred<Bin<ProtocolConfig>>`; `.get().0` stays the typed config.
- `upsert_protocols_bulk`: write `x'{hex}'` of the canonical codec blob; use
  `Bin`/`to_vec_named`; preserve the conflict column set.
- `purge_shapes_once`: match `Value::String` (legacy JSON) or `Value::Bytes`
  (codec), with one decoder helper.
- `export.rs`: read blob/text, decode, export canonical JSON.
- `rekey::read_protocols` and `rekey` tests: accept both variants; use the one
  decoder.
- All test constructors `Json(config)` → `Bin(config)` (mechanical sweep).

RED tests: protocol bulk upsert and export round-trip equal the typed writer;
raw page/purge paths decode both variants; old JSON test fixtures still open.

### T1.3 — one canonical migration: identity v5 + codec

Files: `database.rs`/`schema/mod.rs`, `schema/rekey.rs`, `codec.rs`.

- Bump `IDENTITY_VERSION` 4 → 5 and document the reason.
- **One data pass, one marker.** `app_meta.identity_version` gates:
  read each protocol (`Value::String` legacy JSON or `Value::Bytes` codec),
  decode through the tolerant typed wrapper, canonicalize every field, encode
  the rmp blob, compute the v5 uid/sig, merge same-uid collision groups, write
  the protocol rows and their codec blobs, and stamp the marker — one
  transaction. There is no separate `config_codec` marker and no second
  re-encode pass, so the uid is never recomputed from a stale spelling.
- Keep the existing marker order (this pass, then the encryption/flow
  normalizers); their existing `rebuild_identities` calls remain idempotent and
  read canonical typed configs. Convert those normalizers' typed writes from
  `Json(..)` to `Bin(..)`: after S1 the codec is the only config writer, so a
  later normalizer must not put JSON text back into the column. If measurement
  shows the extra one-time rebuild matters, move those normalizers before the
  combined pass; do not split the canonicalize+encode+rekey work.
- Idempotent by marker; a crash rolls back; a second open does not rewrite.
- Fresh DB: no data step; `push_schema` creates BLOB and new writes use the
  codec.
- Existing DBs: old `TEXT` declaration stores blobs; no cursor bump.
- Tests: v23 fixture with JSON rows opens, migrates, reopens without rewrite;
  mixed String/Bytes rows are tolerated; duplicate aliases merge; a malformed
  legacy field survives with `config_invalid`; unknown codec version fails the
  open explicitly, not silently; JSON export after rekey is canonical.

### T1.4 — remove the text-only assumptions

- Delete `serde_json` config writes from bulk/raw paths, but keep `serde_json`
  for `Value` fields, export, and JSON core configs.
- Keep the migration-only `Value::String` arm; add a comment and a retirement
  note. Do not present it as a runtime fallback.
- Update `database-manual-sql.md`'s `upsert_protocols_bulk` row and
  `database.md`'s config-column description.

---

## Slice S2 — prepared ingest

### T2.1 — bounded prepared raw-SQL cache in the driver

Files: `crates/leas-db/src/driver/mod.rs` (and `value.rs` only if a conversion
is missing).

- Add an explicit marker emitted only by the ingest helper, e.g.
  `/*leas:prepared*/`; `Operation::RawSql` uses a **bounded local cache**
  (cap ~8) keyed by SQL text when the marker is present, and the existing
  uncached `prepare` otherwise. Do not route arbitrary raw SQL to turso's
  unbounded `prepare_cached`.
- The cache holds `turso::Statement`; clear it on `push_schema`/schema reset,
  and let LRU evict.
- Add a test that dynamic `profiles_query` SQL stays uncached and that the
  ingest marker creates at most the configured number of entries.

RED tests: two executions of the same marked SQL prepare once (`prepare_count`
observable via a test hook or query log); unmarked SQL prepares per call; cache
cap eviction; schema push clears.

### T2.2 — protocol writer first, no common adapter

- `upsert_protocols_bulk` uses a fixed 100-200-row template, binary binds
  (`bind_typed` for nullable columns, `bind(Vec<u8>)` for config), and an exact
  tail template. Keep it local to the protocol writer; do not extract the
  common adapter yet.
- Preserve the exact `ON CONFLICT` column set, table CHECK labels, and
  `created_at` create-only behavior.
- Add `protocols_bulk_prepared_matches_literal` (all columns, stored
  typeof/length, update/create branches) and the tail boundary rows.
- Measure with the existing import harness/perf-lab: insert CPU, total
  allocation, cache entries. Acceptance: no regression; expected direction
  from the research (2-3x in-memory, ~1.6-2x file WAL).

### T2.3 — second family proves the shape, then extract `BulkSpec`/`BulkSink`

- Convert `upsert_endpoints_bulk` with the same local pattern.
- Only after both protocol and endpoint writers pass parity, extract
  `crates/leas-db/src/bulk.rs` (`pub(crate)`): `BulkSpec { statement_prefix,
  suffix, cols, width }`, `BulkSink<T: BindRow>` with `push`/`finish`, exact
  tail, error-keeps-buffer. Move protocols and endpoints onto it.
- Unit tests for `0,1,width-1,width,width+1,2*width-1`; prepared-vs-literal
  parity remains per family. If the two families disagree on shape, stop and
  keep local writers rather than forcing an adapter.

### T2.4 — convert the remaining families through the adapter

Order: endpoint_group_links, links (26 cols), endpoint_ip
(`insert_literals_bulk`, `set_countries_bulk`), endpoint_rank `write`.

- Each gets a `BulkSpec` and binder; conflict suffix per family; link patches
  pass the suffix per action bucket.
- `endpoint_rank` keeps `INSERT OR REPLACE`; no `ON CONFLICT`.
- Keep each existing behavior test green; add one prepared/literal parity test
  per family and a tail test.

### T2.5 — tune and record

- Width: 100-200 for 10-col protocols; 50-100 for the 26-col link family.
  Tail: exact width, one cached tail slot; no binary ladder (measured no gain).
- Record the cache memory per connection and the pool multiplier
  (`logical_cpu_count × 2`).
- Update `database-manual-sql.md` with the measured bind/prepare numbers and
  the bounded-cache rule; narrow the old ~0.8 ms/bind sentence to the typed
  read path.

---

## Acceptance and retirement (cross-slice)

### A1 — full migration fixture matrix

Fixtures (temp DBs, no live file):

- v23 JSON + uppercase `sid`/UUID/padded `pbk`/alphabet-varied pin;
- v23 with malformed legacy field (`Invalid` arm);
- v23 already canonical JSON;
- fresh file (cursor 0) with binary schema;
- a file interrupted between identity and codec markers (reopen resumes);
- unknown codec version (explicit error, no wipe).

Acceptance: open/reopen deterministic; duplicate aliases merged; no row lost
except intentional dedup; `config_invalid` preserved; no cursor bump.

### A2 — real-feed measurement

- Import a real feed snapshot into a copied DB, not the user's live file.
- Recorded on the 108k-protocol copied feed: 355.2 s wall, 315.7 s user,
  37.5 s sys, 844 MB peak RSS, 107,825 protocols after 231 merges, 27.97 MB
  blob vs 35.33 MB JSON, reopen 56 ms.
- Acceptance: binary blob is smaller than JSON; prepared protocol/link writes
  are no slower than literal; migration completes within a bounded multiple
  of the existing rekey; no new busy-timeout class.

### A3 — cleanup and retirement

- Remove dead literal/JSON config write helpers made obsolete by `Bin`/`BulkSink`
  (keep `sql_lit` for unrelated raw SQL).
- Keep the legacy JSON decode arm with a comment and a retirement trigger
  (after all supported DBs have the codec marker and one release has passed);
  do not keep a second writer.
- Update `AGENTS.md` only where the durable conventions changed (config
  encoding, identity version, prepared-cache rule); update `docs/reference/`
  pages and the research doc status.
- ADR signal for completion: record one ADR for binary config storage +
  identity v5 (owner, format byte, migration ordering, retirement), not before
  the evidence above is green.

---

## Verification gates

Per task: the focused tests named above; `cargo nextest run -p <crate>`.

At slice boundaries:

```sh
cargo fmt --check
cargo clippy --workspace --exclude leas-oracles --all-targets --all-features -- -D warnings
cargo nextest run --workspace
```

Final acceptance:

- `just quality-gate code` (fmt + clippy `-D warnings` + full nextest).
- `cargo nextest run --workspace`.
- Pinned-oracle wire parity for the typed fields and VMess/vless header paths
  (`cargo nextest run -p leas-oracles`; `LEAS_CORE_LOG=1` on a red row).
- Migration from a copy of a real feed, not the live file; rekey/dedup and
  codec marker evidence.
- Prepared-vs-literal stored-value parity per converted family, including
  `typeof(config)`, byte length, conflicts, and `created_at`.
- A release build (`cargo build --release`) before quoting memory/RSS numbers.

**Risks / rollback**

- Identity v5 changes every uid once; the existing rekey rebuild is the only
  safe path. Take a DB backup before executing the migration on a real file;
  no down-migration is written.
- Typed deserialization must be tolerant; a strict wrapper on a legacy row
  aborts the whole open.
- Prepared cache is bounded and marker-only; dynamic SQL must stay uncached.
- Width/tail parameters are measured, not guessed; the 400-row width is not
  copied blindly from the literal writer.

**Execution handoff:** inline. The slices are sequential (`S0` canonical code
→ `S1` storage + one activation pass → `S2` writer shape), then the acceptance
gates. Each Task lands as one reviewed commit in the same branch; S0 commits
carry code+tests only and do not claim a release or DB-open state. The identity
bump is activated strictly by T1.3. No independent workstream justifies
subagents. User confirmation required: no.
