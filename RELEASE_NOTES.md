# HZR 0.13.1

HZR 0.13.1 is a benchmark-driven efficiency, security hardening, and upgrade
reliability release following `0.13.0`, upgrading `fork-core/rtk` to
`1.4.0-fork.2`.

## Highlights

### Head-to-Head Benchmark Wins vs Upstream RTK `v1.4.0`

Across an isolated 36-command benchmark (30,000-char host-visible cap), HZR
`0.13.1` reduces host-visible output by **43.1%** compared to **31.9%** for
upstream RTK `v1.4.0`, with **0** never-worse violations (vs 3 in upstream):

- **Compact `ls -la`:** `2,283 B → 921 B` (grouped directories, octal
  permissions, human-readable sizes, symlinks and dotfiles preserved).
- **Deduplicated failing `pytest` & `bun test`:** `pytest` fail `898 B → 331 B`
  (vs upstream `352 B`); `bun test` fail `1,067 B → 389 B` (vs upstream `420 B`)
  and pass `73 B → 54 B` (vs upstream `69 B`) while keeping 100% of failing test
  names, file/line locations, and assertion errors.
- **Zero never-worse regressions across `head`, `cargo`, and `go`:** exact
  `head`/`tail` windows (`1,785 B → 1,742 B`), clean `cargo clippy`
  (`74 B → 30 B`), clean `cargo check` (`74 B → 16 B`), passing `cargo test`
  (`66 B → 40 B`), and `go build`/`go test` failing (`107 B → 106 B`,
  `226 B → 216 B`).
- **Safe pipe rewriting & `find` tightening:** read-only search/listing
  producers (`rg`, `grep`, `find`, `ls`) piped to pure line-windowing sinks
  (`head`, `tail`, `cat`) now rewrite safely (`rg ... | head` reduced by 42%);
  `find` hoists the shared search root (`843 B → 794 B`).

### Security Hardening (`fork-core 1.4.0-fork.2` & Control Plane)

- Closed `permissions.rs` line-continuation `Allow` bypasses (`echo "$\<NL>(...)"`
  and ANSI-C quote continuations) and double-quoted `sh -c "git \\<NL>push"`
  `Deny` bypasses.
- Blocked `RTK_*`, `HZR_*`, `LD_*`, `DYLD_*`, `BASH_ENV`, `ENV`, `CDPATH`, and
  `IFS` in `export` shell-prefix unwrapping and validated POSIX variable names.
- Hardened `hzr billing update` with HTTPS-only transport, bounded redirects,
  streaming 1 MiB body limit, and stable default URL `data/pricing/latest.json`.
- Closed the Unix symlink TOCTOU window in `hzr-index` registration locks with
  `O_NOFOLLOW`, and passed `--` after `rtk proxy` in `hzr-exec`.

### Upgrade & Runtime Reliability Fixes

- **macOS `launchctl bootstrap` exit 5 & Linux `systemd` upgrades:**
  `hzr daemon service install` now unloads existing LaunchAgents before writing
  the updated plist (`0o644`) and `service/hzrd`, polls `launchctl print` until
  teardown completes, retries transient exit 5 with backoff, and captures both
  files in `InitTransaction` for atomic rollback. Linux `systemd` upgrades now
  run `daemon-reload` + `enable` + `restart` and check unit-file drift.
- **`PostToolUse` fail-closed test runners:** `bun test`, `vitest`, `pytest`,
  and `go test` summarizers now fail closed on any error/failure/panic/race
  signal in `stdout` or `stderr` even when `exit_code` is absent; fixed
  `git diff --stat`/`--name-only` and space-containing paths.
- **CLI & storage reliability:**
  - `hzr install --force --workspace <repo>` now preserves git-tracked
    `AGENTS.md` and `CLAUDE.md` managed blocks without leaving backup files.
  - Fixed `hzr memory recall --expand <ID>` under the 4K default budget and
    aligned CLI `--max-tokens` bounds (`1..=16000`) with MCP.
  - Added authenticated `POST /v1/ledger/compact` serialized through
    `LedgerWriter` for `hzr doctor --fix`, moved `PRAGMA busy_timeout=5000`
    ahead of `PRAGMA journal_mode=WAL`, and guaranteed longest scope chain
    selection during `project_scopes` normalization.
  - Fixed `cargo nextest` UTF-8 char-boundary panic, `git branch` silent exit 0
    on errors, `guard_exit` preservation on silent non-zero exits, `pnpm outdated`
    false-green on non-zero exit, `search.rs` short-flag cluster parsing,
    `exec_jobs` spilled-output cache accounting, ICM `SIGTERM` graceful watchdog
    shutdown, Linux external mount detection in `hzr index gc`, layered pricing
    in Daemon Agent Economics, stale-catalog badges in `hzr stats`, and UTF-8
    byte counting in the `caveman-code` bridge.
