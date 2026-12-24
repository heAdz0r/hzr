# HZR 0.13.0

HZR 0.13.0 is a comprehensive efficiency, security, stability, pricing, and
upstream-engine overhaul grounded in 50 days of live telemetry and selective
syncing with upstream RTK `v1.4.0` (Apache-2.0 `src/` only) and ICM `0.11.9`.

## Security & Integrity

- **Line-continuation permission bypass closed:** `fork-core/rtk` now evaluates
  `deny` and `ask` rules (including nested `sh -c`/`bash -c` wrappers) against
  both the raw command and line-continuation-joined forms (`D=1 \<NL>a1=x git push`).
- **`ENV_PREFIX` quoted-assignment corruption fixed (#3262):** quoted variable
  values (`D='# shellcheck disable=SC2034'; echo hi`) are never rewritten inside
  quotes.
- **`--` separator before `rewrite-plan` (#5127):** commands beginning with `-`
  or `--help` can no longer be parsed as flags by `hzr-exec`.
- **`atomic_write` hardened:** config rewrites preserve existing Unix file mode
  bits (`settings.json`, `CLAUDE.md`, `AGENTS.md`) and fsync both file and
  parent directory before atomic rename.

## Real Efficiency & Honest Accounting

- **Fixed false E1/E5 bypass & zeroed savings:** normal quoted arguments
  (`rg -n "pattern"`, `sed -n '1,120p'`) are no longer flagged as `E1` evasion;
  safe `export K=V &&`, `cd <dir> &&`, and `umask N &&` chains unwrap cleanly to
  filtered routes; legitimately filtered commands keep `optimized` attribution
  and actual delivered tokens.
- **Honest `replacement_capability` & Tier-3 parse-failure accounting (#3339):**
  bypassed commands with concrete evidence now report `unavailable`
  (`no_managed_filter`) instead of opaque `unknown`, and parse failures in
  `vitest`, `pnpm`, and `playwright` route through `track_passthrough` (zero
  savings) while preserving combined stdout+stderr.
- **Zero-regression filters:** empty successful commands (`git add`,
  `git fetch -q`, `bun run typecheck`, `tsc --noEmit`, `sed -i`, `mkdir -p`)
  now emit 0 bytes instead of status wrappers; `search` and `read_head` apply a
  never-worse guard.
- **Hard `memory_recall` token budget (4,000 tokens default, max 16,000):**
  prevents 96K-token context bombs, returning `truncated`, `estimated_tokens`,
  and `omitted_ids` for exact `hzr memory get <id>` follow-up (`--max-tokens`
  in CLI and `max_tokens` in MCP).
- **Expanded `PostToolUse` `updatedToolOutput` & accurate native telemetry:**
  covers safe `cargo test` flags with preserved warnings, `bun test`, `vitest`,
  `pytest`, `go test`, `git diff`, and `rg`/`grep`, with bounded 24h recovery
  file cleanup; native `Read`/`Edit`/`Write` estimates now measure actual
  delivered payload capped at the host ceiling instead of raw JSON bloat.

## Pricing Catalog, New Models & Delegation

- **Catalog `hzr-public-api-pricing-2026-12-24-v1` (119 entries, 90-day freshness):**
  adds OpenAI `gpt-6.3-astra`, `gpt-6.2-astra`, `gpt-6.2-sol`, `gpt-6.2-cyber`
  (plus post-promo `gpt-5.6-sol`); Anthropic `claude-opus-5-6`,
  `claude-sonnet-5-6`, `claude-fable-5-2`, `claude-mythos-5-2` (retires
  `claude-sonnet-4-5`, marks `claude-opus-4-5` `valid_until = 2027-01-22`);
  Google `gemini-4-carbon`, `gemini-4-neon`, `gemini-4-hydrogen`,
  `gemini-3.5-flash-lite` (retires `gemini-4-argon` into `gemini-4-carbon`, and
  adds automatic **2027-01-01** post-promo rows for `gemini-3.8-flash` and
  `gemini-3.7-flash` under stable `standard_paid`/`batch_paid` methods);
  DeepSeek `DeepSeek-V4.1-Flash-1214` / `deepseek-v4.1-flash`; Qwen `qwen4-max`,
  `qwen3.8-flash`, `qwen3.7-flash` (CNY + International USD); Mistral
  `magistral-small`/`magistral-medium`; and delegation models `glm-5.4`/`5.3`,
  `kimi-k3`/`k3.1-pro`, and `minimax-m4`.
- **No more 30-day `hzr doctor` breakage:** catalog staleness past `max_age_days`
  now emits a `Warning` (keeping `healthy = true`) and labels estimates `stale`
  rather than failing closed; supports non-overlapping date-windowed rows,
  case-insensitive model matching, OpenAI 30m/12h cache-write TTLs, and opt-in
  `hzr billing update`.
- **Delegation endpoint & worker limits fixed:** migrated `opencode-go` from
  dead `/zen/go/v1` to `https://opencode.ai/inference/go/openai/v1`, added the
  `opencode` Console PAYG preset, raised default worker limits to 131K context /
  16K output, and fixed listener/memory leaks in `bridge.mjs`.

## Engines, Storage, Performance & Concurrency

- **Upstream RTK `v1.4.0` selective sync (`fork-core 1.4.0-fork.1`):**
  `git show` bare blob/`^{blob}` fidelity (#4823), local-only plain
  `git branch`, `git status` filename fix, `pnpm` update-notifier-only box
  stripping, `make.toml` `tail_lines = 50`, `jj.toml` `exclude_command`,
  Vitest 5 follow-up & leading-only `run`, `cargo +toolchain`/global flags/
  aliases/`--`/`cargo install` ANSI/`nextest` retries, CRLF JSON parser fix,
  `log` unclassified lines (#5282), BusyBox/BSD `grep` fallback (#5192), and
  global-flag `run_fallback`.
- **ICM upgraded to `0.11.9`:** recall engine v2, dedup data-loss fix, `0.11.8`
  security fixes, and lean `http-api,backend-sqlite` build.
- **Storage, startup & race-condition fixes:**
  - `runtime/exec-jobs`: O(1) cached capacity checks (no more 14K-file `read_dir`
    per `exec`), `<150 ms` daemon startup via `.running` markers, tighter limits
    (1,000 records / 128 MiB), periodic background compaction + 30-day rejected
    journal cleanup, and cooperative shutdown receipt draining.
  - `hzr.sqlite`: `project_scopes` normalization + `Ledger::compact()` (run
    automatically by `hzr doctor --fix`), WAL autocheckpoint & 5s busy timeout.
  - `workspaces/` & `grepai`: default `auto_index = false` (on-demand),
    ephemeral path exclusion (`/tmp`, `/var/folders`, `Claude/scratch-workspaces`,
    `.claude/worktrees` auto-index guard), `hzr index gc [--older-than N] [--apply]`,
    and self-healing `fleet_reconcile` for dead temp/re-initialized roots.
  - **macOS `service/hzrd`:** launchd runs an atomically updated stable binary
    at `service/hzrd` outside versioned release directories to prevent TCC path
    churn.
  - Eliminated 10+ memory leaks, zombie child processes, and TOCTOU races across
    `hzr-daemon`, `hzr-memory`, `hzr-index`, and `hook_runner` (including 80ms
    transient daemon retry in PreToolUse hooks).

## Upgrade

Run `hzr update` (or the installer), then run `hzr doctor --reconcile-fleet --fix`
to compact `hzr.sqlite` and prune stale ephemeral workspace registrations, and
optionally `hzr index gc --older-than 30 --apply` to reclaim unused `grepai`
index disk space.
