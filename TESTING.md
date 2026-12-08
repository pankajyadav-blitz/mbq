# Testing mbq

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test   # what CI runs
cargo test --features live --test live -- --test-threads=1 --nocapture         # live, ≤ 50 MB
INSTA_UPDATE=always cargo test                                                  # accept new snapshots
```

`cargo test` never touches the network outside a local wiremock server and never reads `~/.metabase`
(tests use temp dirs and `MBQ_HOME`).

## Feature → tests

| Feature (spec §) | Tests |
|---|---|
| Config, env file, 0600 writes (§1) | `config::tests::*`, `paths`, `cli::history_usage_and_clear` |
| Secret redaction (§1) | `redact::tests::*`, `http::bad_password_is_exit_3_and_never_echoes_the_secret`, `cli::assert_no_secrets` (every CLI test) |
| Login, session cache, 401 → re-login (§1) | `http::logs_in_and_caches_the_session_privately`, `expired_session_relogs_in_once_and_retries`, `expired_session_during_a_query_relogs_and_runs_once`, `refused_twice_is_an_auth_error` |
| Retry policy: metadata only, never a query (§1, §10) | `http::tests::*` (pure policy), `http::metadata_retries_5xx_then_succeeds`, `metadata_gives_up_after_max_retries`, `a_query_is_never_retried_on_5xx`, `a_query_is_never_retried_on_timeout_but_metadata_is`, `a_refused_connection_is_retried_even_for_queries` |
| Both `/api/database` shapes (§10) | `mb::tests::both_database_shapes` |
| Catalog: parse, dedupe, find ranking, resolve, describe skeleton, live merge, staleness (§2) | `catalog::tests::*` |
| Mongo path → column (§2) | `catalog::tests::mongo_paths_flatten` |
| Templating and quoting (§3) | `template::tests::*` |
| Estimate endpoint, serde body, BigQuery error verbatim (§3) | `http::estimate_ok_and_bigquery_error_verbatim_without_retry`, `estimate_body_is_built_by_serde_not_by_hand`, `cli::estimate_exit_codes_and_json` (+ JSON snapshot) |
| GB math, verdicts (§3) | `estimate::tests::*` |
| Read-only rule, statement splitting (§4) | `sqlcheck::tests::*`, `http::writes_are_refused_before_any_request`, `cli::guard_and_read_only_exit_codes` |
| Guard decisions (§4) | `guard::tests::*`, `http::guard_blocks_without_running_and_logs_it`, `estimate_failure_means_no_run`, `redshift_skips_the_estimate` |
| Metabase's own quota refusal → exit 2, usage corrected | `usage::tests::server_quota_messages`, `server_quota_raises_todays_usage` |
| `--explain`, `--stats` (§4) | `cli::explain_runs_nothing` (snapshot), `cli::sql_piped_is_tsv_with_a_footer_and_stats` (snapshot) |
| Result cache, cache keys, lock (§4) | `cache::tests::*`, `http::second_identical_run_is_a_cache_hit_at_zero_gb` |
| Output formats TSV/JSON/JSONL/MD/vertical/TTY (§4, §9) | `output::tests::*` (insta snapshots) |
| Streaming CSV export, no row cap (§4) | `http::csv_export_streams_to_a_file_and_counts_rows` |
| Query errors in 202 bodies, partition suggestion (§4) | `query::tests::*`, `http::query_error_in_a_202_is_shown_cleanly`, `estimate_failure_means_no_run` |
| Hint engine: every rule detect → rewrite → expected SQL (§5) | `hints::tests::*` (15 tests) |
| Usage, IST day rollover, projection, history + clear (§6) | `usage::tests::*`, `cli::history_usage_and_clear` |
| MBQL 5 / legacy card parsing (§7) | `cards::tests::*` |
| Card run with URL filters, dashboard card, ad-hoc link (§7, §7b) | `http::card_run_with_url_filters`, `dashboard_card_runs_with_dashboard_filters`, `adhoc_link_runs_its_native_sql` |
| Link shapes, filters → parameters, broken links (§7b) | `links::tests::*` (table-driven, every row of the spec table) , `cli::bad_link_lists_shapes_and_other_hosts_are_refused` |
| Snippets, recipes, compare, Mongo (indexed fields only), flatten/diff (§8) | `extras::tests::*` |
| `--to-slack`, `--to-sheet` (§8) | `share::tests::*` |
| `skill`, completions (§8) | `cli::skill_and_completions` |
| TUI screens and keys (§9) | `tui::tests::*` (TestBackend snapshots: workbench + estimate badge + gauge, results grid, confirm, block, help, viewer), `tui::app::tests::*` (debounce, run → confirm, block, params, explain/save/cancel/help, command bar, paste), `tui::editor::tests::*` |
| Exit codes (§10) | `error::tests::*`, `cli::*` |
| clean / clear, update version compare (§1) | `admin::tests::*` |
| CLI definition | `tests::cli_definition_is_valid` (bin) |
| Live smoke (§10) | `tests/live.rs` (`--features live`): whoami/version, estimates, both engines, 2 tiny queries; prints spend (last run: 10 MB) |

## Acceptance checklist (live runs on metabase.kaip.in, 2026-12-08)

| # | Item | Result |
|---|---|---|
| 1 | `whoami`, `dbs`, `tables 6 seller`, `columns 6 customer_products` match mb.py | ✓ `dbs`, `tables`, `columns`: `diff` empty. `whoami` adds the email (spec §1) |
| 2 | `estimate "SELECT 1"` → 0.0 GB; `"SELEC 1"` → syntax error, exit 1 | ✓ |
| 3 | `customer_products` unfiltered → clean partition error + `created_at` filter; `--explain` shows hint and GB saved | ✓ (rewrite 9.7 MB, saves 0.3 GB vs full history) |
| 4 | Small nushop aggregate with estimate + freshness footer; TSV/JSON/CSV match mb.py; repeat is a cache hit at 0 GB | ✓ all three byte-identical; `cached 0m ago · 0 GB` |
| 5 | > 10 GB blocked without `--yes`; over the limit refused even with `--yes`; INSERT/DELETE refused | ✓ 46 GB → exit 2; over-limit → exit 2 (Metabase's quota refusal is also mapped to exit 2); writes → exit 1 |
| 6 | `card <id>` and its URL work; GUI card shows compiled SQL; `card cost` gives GB | ✓ card 7049 by id and URL with filters; GUI card 4435 compiled; `card cost 7049` → 1.0 GB, GUI ad-hoc link on db 6 compiled + estimated |
| 7 | `catalog sync` indexes all databases; `find seller_id --columns` deduped; `describe customer_products` shows `created_at`; `--live` reports GB | ✓ 13/13 dbs, 83 datasets, 4,055 tables, 68,620 columns in 13 s; `--live` on nushop: 20 MB |
| 8 | `usage --today` sums the runs; expired session re-logs in; no secret in output or logs | ✓ (session file overwritten with a dead token → auto re-login; grep for password/token over all files: none) |
| 9 | TTY: fitted coloured table; piped: TSV; `mbq tui` opens, live-estimates, runs through the guard | ✓ (pty run: table with box chars; bare `mbq` opened the TUI, `≈` badge after typing, F5 ran it) |
