# Profiles display-row rebuild — reuse cells in place

- **Date:** 2026-12-02
- **Status:** **implemented 2026-12-02** — plan `plans/2026-12-02-profiles-row-reuse.md`.
- **Owner:** `crates/leas/src/ui/profiles.rs` (`build_display_rows`, `DisplayRowData`, the cache)
- **Origin:** `docs/research/2026-12-01-allocation-frequency-audit.md` §1 — a connected
  session's most frequent allocator is the display-row rebuild (711 761 allocations per
  330 s, only 1 670 rows live).

## 1. Problem

`build_display_rows` rebuilds a `Vec<DisplayRowData>` for the whole loaded row window
whenever any async input changes (`ROWS_DIRTY_TRAFFIC|TEST|COUNTRY`), and each row owns
~15 `String` cells plus formatting temporaries. The cache is a correctness cache
(fingerprint → rows) but not a **memory** cache: a dirty tick throws every row's strings
away and rebuilds them, so the same values allocate again and again.

The measured cost is per row, not per change:

| probe (mem-trace build, real 172 448-link DB, sandbox, Real Test) | value |
|---|---:|
| rebuilds in 120 s | 74 (0.62/s) |
| rows per rebuild | 200 (the loaded window) |
| `build_display_rows` allocations, 120 s | 470 371 (89.6 MB churn) |
| allocations per rebuild | 6 356 |
| **allocations per row** | **31.8** |
| rows unchanged since the previous rebuild | 89.4 % (98.5 % late in a second run) |
| top-level cell strings per row | 15 |
| of those, ≤ 24 B (CompactString-inlineable) | **99.7 %** |

Two consequences:

- The 15 top-level cells are tiny; the remaining ~17 allocations/row come from the
  formatting path (`format!`, `join`, per-IP `format!("[{ip}]")`, `truncate_pad`,
  `format_ts`/`format_relative_ts`, `flag_cell`, `iso_to_flag`). A string that is 99.7 %
  short still costs 32 allocations because it is **rebuilt**, not because it is long.
- The row list is one page: `ops::profiles::reload_profiles` replaces
  `state.endpoints` with a `PROFILES_PAGE_SIZE = 200` window, so `rows.len()` is at most
  200 and the rebuild cost is bounded by that, not by DB size (a second probe that
  pressed `End` repeatedly produced **one** rebuild). The cache header's "rebuilding
  40k of them (~160 ms per keypress)" comment is stale and this change corrects it.

## 2. Scope

In: the rebuild path in `crates/leas/src/ui/profiles.rs` — `DisplayRowData`, the per-cell
helper functions it calls, `build_display_rows`' construction loop, and the panel
sub-rows.

Out of scope, with reasons:

- **The cache fingerprint and selection patch.** They are correct and cheap; changing
  invalidation granularity is decision D3, deferred.
- **Renderer/DataTable.** It already borrows the `Rc<Vec<DisplayRowData>>`; no change.
- **Any state/event API.** Producers keep setting the same three dirty bits.
- **The stale "40k rows / 160 ms" comment** in the cache header is corrected here (the
  page is 200 rows); it is documentation, not behavior.

## 3. Decisions

### D1 — Rebuild into the cache's existing rows (cell buffers reused)

The cache's `Rc<Vec<DisplayRowData>>` is the working buffer. On rebuild:

```rust
let cache_rows = std::rc::Rc::make_mut(&mut cache.rows);
cache_rows.truncate(rows.len());
cache_rows.resize_with(rows.len(), DisplayRowData::default); // add Default: all-empty cells
for (i, row) in rows.iter().enumerate() {
    let d = &mut cache_rows[i];
    d.reset();              // clear() every cell; capacities stay
    write_row(d, row, i, selected, state, theme);
}
```

`reset` is `self.indicator.clear(); …` for every string field. Each former
`fn x_cell(..) -> String` becomes `fn write_x_cell(out: &mut String, ..)` that does
`out.clear()` then `write!/push_str`, and returns only the `Style` where one is needed.
`String::clear` keeps capacity, so a steady row count performs **zero** allocations after
the first build; a longer value grows once and then stays.

Formatting helpers get buffer forms where they currently own their text
(`truncate_pad`, `format_traffic`, `flag_cell`, `iso_to_flag`, the panel row fields).
`format!` is replaced by `fmt::Write` into the destination; `display_host`/`as_str`
borrows are copied with `push_str`.

Resizing is positional: the row list order is the state's order, every row is rewritten
wholesale, so reuse by index never shows another row's text.

### D2 — Build panel content only when the row is expanded

`panel_ips` is currently built for every row every rebuild (`map` + `format!("[{ip}]")`
per IP + `join`), and `panel_rows` for every expanded row. Both are rendered only inside
the expanded panel. The rebuild writes them only when `row.expanded`, and truncates/clears
them otherwise (the `reset` already clears; a collapsed row never fills them). The
resolve hint becomes a `bool` computed without a `String`.

Measured share is inside the ~17 non-cell allocations/row; the acceptance run in §5
includes it.

### D3 — Keep coarse invalidation; defer per-row patching

89–98 % of rows are unchanged between consecutive rebuilds, so patching only the rows the
event touched would cut both allocations and CPU. It is **not** in this change: it needs
per-endpoint dirty ids from every producer (`ops/events`, ping entry points, enrich,
settings), and a producer that forgets to mark a row shows stale text — a silent
correctness bug traded for a CPU win that D1 already makes cheap (steady-state rebuild is
200 rows × ~15 `write!`s, well under a millisecond). Recorded as the next lever; its own
spec if a profile shows the rebuild's CPU, not its allocations, as the cost.

### D4 — Reject CompactString for this change

99.7 % of cells fit inline, so `CompactString` would remove most top-level cell
allocations — but **not** the ~17/row formatting temporaries unless the same `write!`
rewrite is done anyway, in which case plain `String` reuse is already allocation-free and
changes no field types, no constructors, and no test expectations. Rejected as a larger
diff buying less.

## 4. Shape

```rust
impl DisplayRowData {
    /// Blank every cell; capacity is kept. Styles are overwritten by the writers.
    fn reset(&mut self) { /* clear() each String */ }
}

/// One row, written into a resident buffer.
fn write_row(d: &mut DisplayRowData, row: &EndpointRow, i: usize, selected: usize,
             state: &AppState, theme: &Theme) {
    d.indicator.push_str(..);
    d.indicator_fg = ..;
    write_protocol_cell(&mut d.protocol_str, row, dns_unresolved);
    write_config_cell(&mut d.config_str, row, dns_unresolved);
    write_flag(&mut d.inbound_flag, ..);
    // … one writer per cell; styles assigned directly
    if row.expanded {
        write_panel_ips(&mut d.panel_ips, info);
        d.panel_rows.clear();
        write_panel_rows(&mut d.panel_rows, row, state);
    }
}
```

The selection-only path (`restyle_row` under `Rc::make_mut`) is untouched — it already
avoids a rebuild and only touches two rows.

## 5. Correctness and guards

- **Reuse must equal a fresh build.** New test `reused_rows_equal_a_fresh_build`
  (`#[cfg(test)] derive PartialEq` on `DisplayRowData`/`PanelRow`): build once; mark
  `ROWS_DIRTY_TEST`; build again through the reuse path; then build into a clean
  `DisplayRowsCache` from the same state and assert the two `Vec<DisplayRowData>` are
  equal. Covers every field, including collapse/expand resets and the panel.
- **Row-count changes.** `truncate` drops surplus rows; `resize_with(Default)` seeds new
  ones; the loop rewrites index `i` from `rows[i]` in every case.
- **`Rc::make_mut`.** If a previous frame still holds the `Rc` (should not: the renderer
  drops it at frame end), it deep-clones once — correct, just one allocation burst.
- **No visual change.** Cells are the same strings and styles; the existing UI/profile
  tests stay green.

## 6. Acceptance

Same probe workload as §1 (mem-trace build, sandbox copy of the real DB, `t` → 7×Down →
Enter, 120 s, `ROWS=symbol`):

| metric | before | target |
|---|---:|---:|
| `build_display_rows` allocations / 120 s | 470 371 | **≤ 20 000 (≤ 5 %)** — first build plus row growth |
| allocations per rebuild | 6 356 | ≤ 500 |
| rebuild count / rows | 74 / 200 | unchanged (no invalidation change) |

Plus `reused_rows_equal_a_fresh_build`, the profiles UI tests, `cargo fmt --check` and the
workspace clippy gate. Report the measured after-number in the implementing commit.

## 6a. Result (2026-12-02)

Measured with the same probe (mem-trace build, real-DB sandbox copy, `t` → 7×Down →
Enter):

- A dirty rebuild allocates **0** for 200 rows: three sampled rebuilds show 0
  allocations charged to the build symbol, and the resident buffer is kept (same
  `Rc` pointer, `test_str` capacity retained) — asserted by
  `reused_rows_equal_a_fresh_build` alongside panel/expand/collapse correctness.
- The one-time **initial** build costs 2 160 allocations (the row build inlines into
  `leas::ui::profiles::render` in the release build, so that is where they appear); the
  measured probe run never produced a dirty tick, so this is not an end-to-end A/B with
  the 470 371 baseline. The rebuild half is measured separately, per rebuild (0), as
  above.
- `EndpointRow::representative_link_index` is now allocation-free (no weight `HashMap`,
  no `RankLink` `Vec`) and the build computes it **once per row**, passing the index to
  every cell writer; `models_toasty` disappears from the profile.
- `fingerprint_id` replaces the error-formatting `parse_fingerprint_id` on the label
  path, so a row whose `fp` is not in the roster no longer allocates per rebuild.
- Shared owners: `Endpoint::display_host` delegates to `write_display_host`,
  `iso_to_flag` to `write_iso_flag`; `with_outbound_country` writes under the cache
  lock instead of cloning.

Guards: `reused_rows_equal_a_fresh_build` (value, buffer identity, panel, collapse),
the retained `returning_to_an_enriched_page_renders_it`, profiles 54/54, leas-db
299/299, fingerprint 12/12, workspace clippy clean, `fmt --check` clean.

## 7. Risks and rollback

- **Writer coverage** (a field not reset) — the equality test is the guard; no field is
  left to trust.
- **Borrow surface** — the rebuild already holds `state.display_rows_cache.borrow_mut()`
  and an immutable `&AppState`; `Rc::make_mut` hands out `&mut` to the rows with no new
  borrow relationship.
- **Blast radius** — one module, no state, DB or event change; rollback is a single
  commit revert.

## 8. Reproduction

```sh
# sandbox: real DB copy, ports rewritten, groups pinned
mkdir -p /tmp/lab/.config && cp -a ~/.config/leas /tmp/lab/.config/leas
# rewrite inbound.socks_port/mixed_port in /tmp/lab/.config/leas/config.json
cargo build --release -p leas --features mem-trace --target-dir target-mt
env -u MIMALLOC_ALLOW_THP HOME=/tmp/lab \
  LEAS_MEM_TRACE_DIR=$PWD/target/mem-trace/probe \
  LEAS_MEM_TRACE_INTERVAL_SECS=10 LEAS_MEM_TRACE_FOLD=live \
  LEAS_MEM_TRACE_ROWS=symbol DELAY=120 \
  KEYS="t:1,DOWN:1,DOWN:1,DOWN:1,DOWN:1,DOWN:1,DOWN:1,DOWN:1,ENTER:2" \
  python3 mem-audit/pty_run.py target-mt/release/leas
# read the last tick: `build_display_rows` total #; rebuild/rows counts came from a
# temporary PROBE eprintln in the rebuild path (reverted; numbers in §1).
```

Artifacts from the probes: `target/mem-trace/probe1..3` (local, gitignored).
