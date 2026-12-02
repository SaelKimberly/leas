# Profiles display-row rebuild — implementation plan

- **Date:** 2026-12-02
- **Status:** executed 2026-12-02 — T1–T6 landed; measured rebuild allocations 0 (initial build only).
- **Spec:** `specs/2026-12-02-profiles-row-reuse-design.md` (approved 2026-12-02)
- **Owner:** `crates/leas/src/ui/profiles.rs` (build path + cell helpers);
  `crates/leas-db/src/models_toasty.rs` and `crates/leas/src/state.rs` gain one
  borrow-only accessor each (D1's writer path)
- **Baseline:** `docs/research/2026-12-01-allocation-frequency-audit.md` §1, probes
  `target/mem-trace/probe1..3` (local): 470 371 allocations / 120 s, 6 356 per rebuild,
  31.8 per row, 15 cells/row, 99.7 % of cells ≤ 24 B.

## Goal

A dirty-tick rebuild of the Profiles display rows allocates no per-row text: the
row list is rebuilt into its resident buffers (`Rc::make_mut`), every cell is written
with `clear()` + `write!`, and panel content is produced only for expanded rows.
Acceptance: ≤ 5 % of the measured baseline allocations over the same probe workload,
with the rendered rows byte-identical to a fresh build.

## Architecture / tech stack

Rust 2024 workspace, `ratatui` cells (`String` + `Style`), `std::rc::Rc` cache,
`RefCell` on `AppState`. No new dependency.

## Compatibility boundary

`DisplayRowData`/`PanelRow` are crate-`pub` UI types; field types stay `String`.
`display_host` keeps its `String` signature (new `write_*` sibling only), and
`DisplayRowsCache` keeps its fields. No state, event, schema or wire change.

## Change Necessity

Docs cannot fix measured allocation churn: the builder is the owner of the strings
and must write them into resident buffers. Minimum boundary: the cell writers in
`ui/profiles.rs` plus the two borrow-only accessors.

## TDD Route

Mode `off` (no explicit TDD request); decision `skipped`. The post-change regression
is the discriminating equality test `reused_rows_equal_a_fresh_build` (behavior
preservation) plus the acceptance probe. No RED step.

## Tasks

### T1 — Resident row buffer

- `DisplayRowData`: add `Default` (all-empty cells; styles `Style::default()`) and
  `reset(&mut self)` that `clear()`s every cell string and truncates `panel_rows`.
- `build_display_rows` rebuild branch: `let rows_buf = Rc::make_mut(&mut cache.rows);`
  `truncate(rows.len())`, `resize_with(rows.len(), DisplayRowData::default)`, then
  write row `i` into `rows_buf[i]`.

### T2 — Cell writers

Convert the returning helpers into `write_*` functions taking `&mut String`
(`clear()` first) and returning only `Style` where one was returned:

`test_cell_content`/`compute_test_cell`, `fast_cell_content`/`compute_fast_cell`,
`compute_auth_cell`, `compute_stab_cell`, `compute_streak_cell`,
`compute_speed_cell`, `protocol_cell`, `config_cell`, `flag_cell`, `white_cell`,
and the inline indicator / port / outbound cells. Add `write_center(out, s, w)`,
`write_truncate_pad(out, s, w)`, `write_speed_mibps(out, bps)`, and
`write_flag(out, iso, flags_ok)` (regional-indicator pair written directly).
`#[cfg(test)]` wrappers keep the old `(String, Style)` shape for the existing
unit tests.

### T3 — Borrow-only accessors (remove the last per-row allocations)

- `Endpoint::write_display_host(&self, addresses, out)` in `leas-db`
  (`display_host` delegates to it) — the address cell no longer allocates.
- `AppState::with_outbound_country(&self, ip, f)` — the outbound country cell
  writes inside the lock instead of cloning the `Option<String>`.

### T4 — Panel content only when expanded

`panel_ips` is written only when `row.expanded` (it is rendered only there);
`panel_rows` is built only when expanded and cleared otherwise. Collapsed rows
never format IPs. Panel sub-rows stay allocating (≤ 8 visible rows when expanded;
out of scope, recorded in the spec).

### T5 — Equality guard

Add `#[cfg(test)]` `PartialEq` to `DisplayRowData`/`PanelRow`. Test
`reused_rows_equal_a_fresh_build`: build via the cache; mark
`ROWS_DIRTY_TEST`; build again through the reuse path; then build into a fresh
cache from the same state and assert the row vectors are equal (covers every
field, collapse/expand and panel resets).

### T6 — Acceptance measurement, docs, gates

- Same probe workload (mem-trace build, real-DB sandbox, `t` → 7×Down → Enter,
  120 s, `ROWS=symbol`); record `build_display_rows` allocations vs 470 371.
- Update the spec status to implemented with the measured number; INDEX row.
- Gates: `cargo fmt --check`, workspace clippy, `cargo nextest run -p leas profiles`,
  `-p leas-db` where touched.

## Verification

| check | expected |
|---|---|
| `reused_rows_equal_a_fresh_build` | pass |
| existing profiles tests | pass |
| acceptance probe allocs / 120 s | ≤ 23 500 (5 % of 470 371) |
| rebuild count / rows | unchanged (74 / 200) |

## Risks / retirement

- Writer coverage: the equality test is the guard; a missed field fails it.
- `Rc::make_mut` clone when a prior frame still holds the handle: one burst, correct.
- Retirement: the old returning helpers are kept only as `#[cfg(test)]` wrappers;
  no production path retains a second builder. Rollback is one commit revert.
