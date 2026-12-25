# mbq

Metabase + BigQuery from the terminal, for people and agents. It replaces
`~/.claude/skills/metabase/mb.py`, guards the **100 GB/day BigQuery scan limit**, maps every
table Metabase can see, and has a full-screen workbench.

## Install

```sh
gh release download -R pankajyadav-blitz/mbq -p install.sh -O - | sh
```

Without `gh`, use plain git over ssh:

```sh
rm -rf /tmp/mbq-install && git clone -q --depth 1 -b release git@github.com:pankajyadav-blitz/mbq.git /tmp/mbq-install && sh /tmp/mbq-install/install.sh; rm -rf /tmp/mbq-install
```

On Windows (PowerShell): `gh release download -R pankajyadav-blitz/mbq -p install.ps1 -O - | iex`

This installs a static binary to `~/.local/bin/mbq` (Linux musl, macOS, Windows). Update with
`mbq update`; remove with `mbq uninstall` (`--purge` also deletes the catalog, cache, usage and history).

## Animation

Queries show a row of 20 rods while they wait. The rods are the daily scan limit: orange is used, blue is this query, and red means the limit is near. Windows Terminal, WezTerm, iTerm2 and other terminals with Sixel images show it as real pixels; the rest get the same scene in coloured blocks. Piped output, `NO_COLOR` and CI stay plain. Turn it off with `MBQ_NO_FUN=1`.

On Windows the output stays plain.

## First run

```sh
mbq init            # email + hidden password, checked, saved to ~/.metabase/env (0600), writes config.toml
mbq catalog sync    # every database → dataset → table → column into ~/.metabase/catalog.db (~15 s)
mbq doctor          # check everything
mbq                 # no arguments: the workbench on a terminal; the agent guide when piped
```

## Everyday

```sh
mbq estimate "SELECT ..."                  # free dry run: GB, % of limit, % after today's usage
mbq sql "SELECT ..." [--db 6] [--param k=v] [--explain] [--yes] [--json|--csv out.csv]
mbq describe customer_products             # partition/cluster columns, rows, freshness, cheapest query
mbq find seller_id --columns               # every table that has it, deduped across databases
mbq open https://metabase.kaip.in/question/1234-x?seller_id=abc [--run]
mbq card 1234 · mbq card show|sql|cost 1234 · mbq dashboard 45 · mbq search "gmv" --sql
mbq usage --today · mbq history · mbq history clear · mbq status
mbq clean          # (alias: clear) cache, history, session; --all also the catalog
```

Run `mbq --help` or `mbq <command> --help` for every command and flag.

## The guard

Every BigQuery query is dry-run first. Over `warn_gb` (10 GB) it shows cheaper-query hints
(with a rewrite and the GB saved) and needs `--yes`. If today's usage plus the estimate would
pass `daily_limit_gb` (100 GB), it is refused. `--force-over-limit` overrides that. Only
`SELECT`/`WITH` run, one query at a time. Identical SQL repeats from a local 30-minute cache at 0 GB.
Today's usage comes from mbq's own log; when Metabase's quota check reports the remaining
quota, mbq adopts that figure, so runs from the Metabase UI and the extension are counted too.

## Connections

Metadata calls, the estimate and login retry with backoff on 5xx, timeouts and dropped
connections. An expired session logs in again automatically. A query that reached the server
is never resent, because a rerun would scan again. A connection that never opened is retried.
`diff-mongo` filters Mongo on indexed fields only (`short_id`, `updatedAt`).

## Files (`~/.metabase`, or `MBQ_HOME`)

`env` (login, 0600) · `session` · `config.toml` · `catalog.db` · `usage.jsonl` · `history.jsonl` ·
`cache/` · `snippets/` · `quota.json`

## Config

`mbq config` shows it; `mbq config set warn_gb 5` changes one key. Keys: `base_url`,
`default_db` (6), `daily_limit_gb` (100), `warn_gb` (10), `cache_minutes` (30), `timeout_seconds`
(300), `timezone` (Asia/Kolkata), `max_retries` (3), `hint_days` (30), `dbq_path`, `inbox_path`,
`sheets_token_command`.

Exit codes: 0 ok · 1 usage/API/SQL error · 2 blocked by the guard · 3 auth failure · 4 cancelled.

See [TESTING.md](TESTING.md) for the test map and the acceptance runs.
