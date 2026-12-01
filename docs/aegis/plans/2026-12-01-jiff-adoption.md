# chrono + humantime → jiff 1.0 adoption — implementation plan

Date: 2026-12-01
Evidence: `cargo audit --quiet` on 2026-12-01 (baseline below), crates.io metadata for
`jiff` 1.0.3, jiff 1.0.0 changelog, and a throwaway probe crate compiled against
`jiff = "1.0.3"` + `humantime = "2.4.0"` comparing parse/format behaviour.
Domain: root `Cargo.toml`, `crates/leas`, `crates/leas-config`, `crates/leas-db`
(toasty feature edge), `crates/leas-hakari` (generated), `.cargo/audit.toml`.
Execution route: inline, one task at a time.
`User confirmation required: yes` — approve D2 (month/year duration inputs are
refused), D5 (audit-ignore for the transitive chrono), and the dependency-surface
change before execution.

## 1. Goal and acceptance

Remove every direct use of `chrono` and `humantime`, make `jiff` 1.0.3 the single
date/time and duration owner, and leave the audit output free of warnings the
workspace can act on.

| # | Item | Baseline (2026-12-01) | Target |
| --- | --- | --- | --- |
| A1 | `jiff` workspace pin | `0.2.38` (lock 0.2.46) | `1.0.3`, lock 1.0.3 |
| A2 | direct `chrono` edge | `crates/leas/Cargo.toml:80`, 3 call sites | gone |
| A3 | direct `humantime` edge | root workspace + `leas` + `leas-config`, 20 call sites | gone |
| A4 | `cargo tree -i humantime` | `leas`, `leas-config` | prints nothing |
| A5 | `cargo tree -i chrono` | `leas` + `turso_core`/`turso_ext` | only the `turso*` subtree |
| A6 | `cargo audit` warnings | chrono, humantime, rustls-pemfile | rustls-pemfile only |
| A7 | jiff 1.0 API | 3 × `to_zoned` calls (0.2-only) | `to_zoned_datetime`; workspace compiles |
| A8 | form/export output | chrono/humantime strings | same shape; documented day/hour delta (§6) |
| A9 | config round-trip | humantime strings | all shipped values still load; writes jiff friendly strings |

## 2. Baseline and authority

- `cargo audit --quiet` reports `RUSTSEC-2026-0543` (chrono unmaintained,
  2026-09-14) and `RUSTSEC-2026-0542` (humantime unmaintained, same date). Both
  are informational, no fixed upgrade; exit code 0 under the current
  `.cargo/audit.toml` (`informational_warnings`).
- `jiff` 1.0.3 is the newest release (2026-11-24), MSRV 1.85; workspace
  `rust-version = "1.100.0"`, so no toolchain change.
- 1.0 breaking changes that touch this tree: `Zoned` → `ZonedDateTime`,
  `Timestamp::to_zoned`/`DateTime::to_zoned` → `to_zoned_datetime`,
  `Timestamp - Timestamp` now yields `SignedDuration`, `ToSpan` sealed,
  `Offset::saturating_add` fallible, `Custom` is a trait object. Only the
  `to_zoned` rename matches existing code (probe compile against 1.0.3).
- `Timestamp::since` still returns a `Span` in 1.0 (probe), so
  `format_relative_ts` compiles unchanged.
- `turso_core 0.9.0-pre.6` (current pin) depends on chrono unconditionally;
  removing our edge cannot drop chrono from `Cargo.lock`.
- `toasty 0.11.0` exposes a `jiff` feature against `jiff ^0.2.23`. No toasty
  model field uses a jiff type (`models_toasty.rs` only converts epoch seconds),
  so the feature is removable and jiff 0.2 leaves the graph.

## 3. Non-goals (explicit)

- No migration of `format_relative_ts` (see §8 O1): its `since()` span is
  seconds-only under both 0.2 and 1.0, so all unit getters read 0 and the
  function returns `now`. Pre-existing defect, not caused by this change.
- No change to `std::time::Duration` usage elsewhere; jiff types are not pushed
  into new public APIs beyond the two duration helpers.
- No turso/toasty bump, no audit suppression for rustls-pemfile (already
  documented as optional-driver-only).
- No config schema/version bump: duration strings are values, not DDL.

## 4. Decisions

- **D1 — adopt `jiff = "1.0.3"` now.** Latest major+minor, API-stable commitment
  from the 1.0 release, MSRV satisfied. Pin the patch as the repo already does.
- **D2 — config durations are uniform durations; months/years are refused.**
  `Span::to_duration(SpanRelativeTo::days_are_24_hours())` accepts seconds
  through weeks and rejects months/years (probe: `1y`, `1month`, `1M` error).
  `humantime` accepted them at fixed 30.44/365.25-day constants; reproducing
  that needs a bespoke unit table and keeps the retired semantics alive. Risk:
  an existing config containing a month/year value would fail `AppConfig::load`
  (main exits). No shipped default or doc literal uses one (grep: max unit is
  `72h`/`24h`). If the reviewer wants byte-for-byte old-unit compatibility, the
  alternative is a fixed-anchor `Span::to_duration(reference_date)` — decided
  here as not worth the ambiguity.
- **D3 — formatting owner is `SignedDuration`'s friendly form.**
  `format!("{sd:#}")` matches humantime for seconds/minutes/hours and
  milliseconds; it caps at hours (`86400s` → `24h`, humantime `1day`) and uses
  `µs` where humantime used `us`. Accepted: config files are internal and
  every old output still parses (§6).
- **D4 — one parser/formatter pair, owned by `leas-config`.** The crate already
  owns the serde adapter (`DurationOrSecs`); put `parse_duration` /
  `format_duration` beside it and re-export at the crate root. The TUI calls the
  same functions instead of a second convention.
- **D5 — ignore `RUSTSEC-2026-0543` with the turso cause.** `cargo audit` scans
  the lockfile, not reachability; the chrono warning survives our direct
  removal through `turso_core`. `RUSTSEC-2026-0542` disappears with humantime
  and needs no entry. The re-resolve also pruned the never-activated optional
  driver chains (`rsa`, `libsqlite3-sys`, `rustls-pemfile`, `sqlx-*`), so their
  ignores and the rustls-pemfile note are retired with the lock entries they
  described.
- **D6 — drop toasty's `jiff` feature.** Verified no model field uses it; this
  removes the 0.2 copy instead of carrying two jiff versions. If
  `cargo check -p leas-db` disagrees, keep the feature and record the duplicate
  (cargo supports it) rather than forcing a toasty fork.

## 5. TDD route

- Mode: `auto`; decision: **strict** for the duration/config contract, light for
  the mechanical renames.
- Authority: config persistence is a producer/consumer contract (A9) and the
  form/export output is user-visible (A8).
- Tests authored before the helper swap in T2: legacy strings (`"3days"`,
  `"72h"`, `"1h 30m"`, `"2m 0s"`) parse to the expected durations; the
  serialized form for 72 h is pinned; month/year input is rejected; and a
  golden `fmt_ts` case pins the millisecond timestamp shape.
- Verification: crate-scoped tests in T2-T4, then the `code` and `deps` gates.

## 6. Measured compatibility matrix

Probe: `jiff 1.0.3`, `humantime 2.4.0`, same machine.

Format (`humantime::format_duration` vs `SignedDuration` alternate display):

| Input | humantime | jiff |
| --- | --- | --- |
| 0 s | `0s` | `0s` |
| 45 s | `45s` | `45s` |
| 90 s | `1m 30s` | `1m 30s` |
| 3600 s | `1h` | `1h` |
| 3661 s | `1h 1m 1s` | `1h 1m 1s` |
| 86400 s | `1day` | `24h` |
| 604800 s | `7days` | `168h` |
| 31557600 s | `1year` | `8766h` |
| 1.5 ms | `1ms 500us` | `1ms 500µs` |

Parse: both accept `5s`, `1h`, `1h 30m`, `1h30m`, `1 hour`, `24h`, `1d`, `7d`,
`1day`, `2 days`, `1week`, `1w`, `0s`, `2m 0s`, `1h 1m 1s`, `1.5h`, `1us`,
`1µs`. humantime also accepts `1M`, `1month`, `1y`, `1year`; jiff conversion
refuses those by D2. Neither accepts a bare number.

## 7. Tasks

### T1 — bump jiff, retire the two direct edges, clear the 0.2 API
Files: `Cargo.toml` (`jiff`, remove `humantime`), `crates/leas/Cargo.toml`
(remove `chrono`, `humantime`), `crates/leas-config/Cargo.toml` (replace
`humantime` with `jiff`), `crates/leas-db/Cargo.toml` (drop `"jiff"` from
toasty features), `crates/leas/src/lib.rs:144,244`,
`crates/leas/src/ops/events.rs:53` (`to_zoned` → `to_zoned_datetime`),
`crates/leas-hakari/Cargo.toml` (generated).

Change: version edits plus the three renames; run `cargo hakari generate`.
No behavior change.

Verify: `cargo check --workspace --exclude leas-oracles`; `cargo tree -i jiff`
shows one 1.0.3 copy; `cargo hakari generate --check`.

### T2 — own parse/format in `leas-config`
Files: `crates/leas-config/src/duration_or_secs.rs`,
`crates/leas-config/src/lib.rs`.

Change: add and re-export:

```rust
pub fn parse_duration(s: &str) -> Result<Duration, jiff::Error> {
    let span: jiff::Span = s.trim().parse()?;
    let sd = span.to_duration(jiff::SpanRelativeTo::days_are_24_hours())?;
    Duration::try_from(sd)
}

pub fn format_duration(d: Duration) -> String {
    jiff::SignedDuration::try_from(d)
        .map_or_else(|_| format!("{}s", d.as_secs()), |sd| format!("{sd:#}"))
}
```

Switch `DurationOrSecs` serialize/deserialize and its doc/`expecting` text off
humantime. Tests first (strict): legacy strings from shipped configs, jiff
friendly round-trip, 72 h serialize pin, month/year refusal.

Verify: `cargo nextest run -p leas-config duration_or_secs`.

### T3 — route the TUI through the one helper
Files: `crates/leas/src/ui/settings.rs:1592`,
`crates/leas/src/ops/settings.rs:519,526,563,566,587,591,601,673,722,725,754,760,785`,
`crates/leas/src/ops/dns.rs:409,441`,
`crates/leas/src/ops/subscriptions.rs:47,84,146`.

Change: `humantime::parse_duration` → `leas_config::parse_duration`;
`humantime::format_duration(x).to_string()` → `leas_config::format_duration(x)`.
Fix the two comments that name humantime.

Verify: `cargo check -p leas`; form-behaviour tests already in the crate.

### T4 — replace the three chrono sites
Files: `crates/leas/src/ops/export.rs:117-118,241`,
`crates/leas/src/ui/logs.rs:1028`.

Change:

```rust
let now = jiff::Timestamp::now()
    .to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::Offset::constant(3)));
// header: now.strftime("%Y-%m-%d / %H:%M")

jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M")
// export path

jiff::Timestamp::from_nanosecond(i128::from(ts_nanos))
    .ok()
    .map_or_else(
        || format!("{}s", ts_nanos / 1_000_000_000),
        |ts| ts.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    )
// fmt_ts
```

Add the golden `fmt_ts` test (`1_700_000_000_123_456_789` →
`2023-11-14T22:13:20.123Z`; negative and zero cases are covered by the same
formatter). No new public surface.

Verify: `cargo nextest run -p leas logs` (or the exact new test name);
`cargo check -p leas`.

### T5 — audit configuration and dependency gate
Files: `.cargo/audit.toml`.

Change: add `RUSTSEC-2026-0543` to `ignore` with the cause: chrono enters only
through `turso_core 0.9.0-pre.6`, which no workspace bump can change. The
re-resolved lock drops the never-activated optional driver chains, so retire
the now-dead `RUSTSEC-2023-0071` (`rsa`) and `RUSTSEC-2026-0459`
(`libsqlite3-sys`) entries and the rustls-pemfile note. `cargo audit` must then
be silent.

Verify: `cargo audit --quiet`; `cargo tree -i chrono` shows only `turso*`.

### T6 — gate and user-visible smoke
Run `just quality-gate code` and `just quality-gate deps`.
Manual smoke (the parts a test cannot cover): open Settings, round-trip a
duration form field (`5s` → change → save → reopen); export once and inspect the
header timestamp and filename. Both use system/Moscow zones by design.

## 8. Risks, rollback, retirement

- **Duration input regression (D2).** Months/years stop validating. Rollback is
  a one-line switch to a fixed-anchor converter in `parse_duration`; no schema
  or stored-value change.
- **Display delta ≥ 24 h (D3).** `72h` renders as `72h` rather than the old
  `3days`; previously written `3days` still loads. Rollback: custom formatter.
- **Two jiff copies (D6).** If toasty keeps 0.2 alive after the feature removal,
  keep it; the API surface we use is 1.0 only.
- **chrono remains in lock (D5).** The warning is silenced by a documented
  ignore, not by a fix; it disappears when turso drops chrono. Re-evaluate on
  the next turso pin bump.
- **O1 (out of scope).** `format_relative_ts` is already wrong: `Timestamp::since`
  yields a seconds-only span, so every unit getter is 0 and the result is always
  `now`. Recommended separate fix: derive days/hours/minutes from
  `span.total(Unit::Second)` arithmetic and pin a 2-day case.

## 9. Execution notes (2026-12-01)

- T1–T6 landed. `cargo check --workspace --exclude leas-oracles`, clippy
  (`--all-targets --all-features -D warnings`), `cargo fmt --check`,
  `cargo deny check bans licenses sources`, `cargo shear` (exit 0; one
  pre-existing ignored-path warning), and `cargo audit --quiet` (fully silent)
  are green.
- Test suite: 3173 passed / 12 skipped, including the new duration contract
  (6), `fmt_ts` golden, and the export-header Moscow-instant test. Reviewer
  verdict: correct, no material findings; its two non-blocking notes are
  addressed here and by `header_at`.
- Lockfile: one `jiff` 1.0.3; chrono only under `turso*`; stale `turso 0.7.2`
  and optional `toasty` driver subtrees pruned (911 lines).
- `cargo metadata`/builds resolved without `leas-oracles`; the oracle crate is
  left for the normal CI build.

## 10. Verification summary

| Check | Command |
| --- | --- |
| Config contract | `cargo nextest run -p leas-config duration_or_secs` |
| Timestamp shape | `cargo nextest run -p leas fmt_ts` |
| Compile all members | `cargo check --workspace --exclude leas-oracles` |
| Single jiff / no humantime | `cargo tree -i jiff`, `cargo tree -i humantime` |
| Hakari | `cargo hakari generate --check` |
| Audit | `cargo audit --quiet` |
| Full gate | `just quality-gate code && just quality-gate deps` |
