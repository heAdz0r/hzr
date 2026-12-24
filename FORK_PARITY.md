# HZR 0.13.1 — fork-core parity ledger

**Audit date:** 2026-12-24
**Status:** HZR 0.13.1 preserves the imported command surface while improving security, diagnostic fidelity, filter compactness, effective routing, and honest accounting. Current changes remain subject to the complete deterministic gate.
**Import baseline:** exact `heAdz0r/rtk` worktree snapshot `0.44.1-fork.1` at HZR tag `v0.1.0`
**Current runtime core:** HZR-owned evolvable `fork-core/rtk` `1.4.0-fork.2`, derived from that complete baseline and synced selectively with upstream `rtk-ai/rtk` v1.4.0 (Apache-2.0 `src/` and `text/` only)

This ledger distinguishes between four verifiable assertions:

1. The full fork source is present in HZR byte-for-byte.
2. This source is collected and goes through its own regression suite.
3. Production routes actually call it, and not partial HZR reimplementation.
4. grepai, ICM and Caveman are connected around the fork through one control plane without duplicate stores/tools.

## Locked fork identity

|Field|Meaning|
|---|---|
| Source | `https://github.com/heAdz0r/rtk.git` |
| Branch at capture | `feat/upstream-0.42-fork.1` |
| Source HEAD | `5f403c465cbdbe148e9ca03e0ac8e856eef0bfee` |
| Effective version | `1.4.0-fork.2` (current engine; the `v0.1.0` import was `0.44.1-fork.1`) |
| Included files | 516 existing tracked/untracked non-ignored files |
| Recorded tracked deletions | 4 |
| Canonical snapshot schema | `hzr-fork-snapshot-v2-tsv`, hex-encoded paths |
| Canonical snapshot SHA-256 | `f4296ec404f461d6fc03c966c0dc79caee6c3118a73d1ed1a078ded5529f0a16` |
| Preserved v1 content digest | `072a62adc754b728ec99a507d2c1a223d83077d067a9249a26d357eec890b4cc` |
| Source diff SHA-256 | `37551ca1f2ac13661923b5c2225465c9538af6f3b146e6782158257d2dcc5fbc` |
| Source status SHA-256 | `cc3d82662a190ffcc5f9e7cd8bfff3dec985fd1a068bc58acc40c62fec8d69d4` |
| Runtime source | [`fork-core/rtk`](fork-core/rtk) |
| Canonical manifest | [`fork-core/SNAPSHOT_V2.tsv`](fork-core/SNAPSHOT_V2.tsv) |
| Metadata | [`fork-core/SNAPSHOT.toml`](fork-core/SNAPSHOT.toml) |
| Current engine manifest | [`fork-core/CURRENT_ENGINE.toml`](fork-core/CURRENT_ENGINE.toml) + `CURRENT_ENGINE_V1.tsv` |
| Current engine content list | `CURRENT_FILES` + `CURRENT_SHA256SUMS` |

Snapshot v2 includes ordered path, entry type, Git-portable mode, size and content/target digest, as well as source identity, tracked deletions, dirty diff/status hashes and explicit exclusions. Verifier rejects missing/extra files, type/mode/byte drift, traversal, undeclared deletion and nested `.git`.

Baseline identity immutable. `fork-core/rtk` after `v0.1.0` develops directly into HZR: each delta is required to preserve the inherited capability surface, update the current-engine identity/parity and go through a full regression suite. The old `/Users/andrew/Programming/rtk` is not changed.

The 0.6.0 gate verified current engine manifest
`be0459b8d4dde1a76dcfe836afd77fe0432cf5cb22e83845c522c4568f6a3f53`, 1,940 passed tests,
one intentionally ignored test, a 528-file current-engine set, and the reviewed 141-warning
inherited Clippy ratchet, whose count and recorded hash are both unchanged from 0.5.0.

### 0.13.1 benchmark-driven filter improvements & security hardening (fork-core `1.4.0-fork.2`)

Head-to-head isolated benchmarking against upstream `rtk-ai/rtk` `v1.4.0` (`53db0fe8254a`,
both default and `--no-default-features` builds, 36 overlapping command cases under the
30,000-char host-visible cap) plus a full line-by-line post-`0.13.0` security audit drove
the `1.4.0-fork.2` delta:

- **Security & permissions hardening:**
  - `permissions.rs` now evaluates `contains_unattestable_construct` and
    `ansi_c_quote_defeats_lexer` across all line-continuation variants (closing `$\<NL>(`
    and ANSI-C quote `Allow` bypasses) and uses quote/escape-aware `bash_join_continuations`
    in `command_matches_pattern`.
  - Double-quoted `sh -c "..."` payloads are unescaped before continuation evaluation so
    `sh -c "git \\<NL>push"` is caught as `Deny`.
  - `discover/registry.rs` rejects `RTK_*`, `HZR_*`, `LD_*`, `DYLD_*`, `BASH_ENV`, `ENV`,
    `CDPATH`, and `IFS` (in addition to `PATH`) in `export` prefix unwrapping, validates POSIX
    variable identifiers, and replaces regex continuation collapsing with quote/escape-aware
    normalizing.
  - `hzr-exec` passes `--` after `rtk proxy` and rejects leading-hyphen proxy programs;
    `tracking.rs` routes `E9DiagnosticBypass`, `E3InterpreterRead`, and `E6NestedUnboundedReader`
    to `Bypassed`.
- **Correctness & crash fixes:**
  - Fixed UTF-8 char-boundary panic in `cargo_cmd.rs::extract_nextest_count` on multi-byte
    characters preceding counts.
  - Fixed `git.rs::run_branch` silently exiting `0` with 0 bytes on failure (`fatal: not a
    git repository`).
  - Preserved `guard_exit` failure notices on silent non-zero exits via `never_worse_for_exit`
    across `bun`, `tsc`, `vitest`, `cargo`, `go`, `pytest`, and `pnpm`; recognized `timeout` /
    `timed out` in `guard::looks_failed`; fixed `pnpm outdated` non-zero false-green output.
  - Fixed `search.rs::show_file` engine-aware short-option cluster parsing (`rg -g*.h`,
    `rg -r`, `grep -dread`) and generalized BusyBox/BSD `grep` fallback to non-zero exits.
  - Added attached `(?:-Z|-C)\S+` support in `cargo` rewrite rules, `-s`/`--color-words` in
    `filters/jj.toml`, `rgai` plain-fallback overflow footer, and UTF-8 safe `log_cmd`
    truncation.
- **Filter compactness & zero never-worse violations (HZR `0.13.1` **43.1%** vs upstream `v1.4.0` **31.9%** host-visible savings across 36 commands, **0** never-worse violations):**
  - Compact `ls -la` output (grouped directories, octal permissions, human sizes): `2,283 B → 921 B`.
  - Deduplicated failing `pytest` (`898 B → 331 B`) and `bun test` (`1,067 B → 389 B` fail,
    `73 B → 54 B` pass) while preserving 100% of failing test names, locations, and assertions.
  - Eliminated all 4 never-worse regressions: exact `head`/`tail` windows (`1,785 B → 1,742 B`),
    concise clean `cargo clippy` (`74 B → 30 B`), `cargo check` (`74 B → 16 B`), `cargo test`
    pass (`66 B → 40 B`), and `go build`/`go test` failing (`107 B → 106 B`, `226 B → 216 B`).
  - Hoisted shared search root in `find` (`843 B → 794 B`), tightened `git diff` header, and
    enabled safe rewrite of read-only listing/search producers (`rg`, `grep`, `find`, `ls`)
    piped to pure line-windowing sinks (`head`, `tail`, `cat`), cutting `rg ... | head` by 42%.
- **Clippy ratchet:** warning count unchanged at **134** (updated line-shifted baseline hash
  `a95431601eed47798b5b566636c2fb814873b49d4d641b16fdd87dbf2f11665d`).

### 0.13.0 upstream v1.4.0 sync delta (fork-core `1.4.0-fork.1`)

Selective re-implementation of upstream `rtk-ai/rtk` work between `develop@690616d` and `v1.4.0`
(`53db0fe8254ac6589b4c7f8ff8e4d00b880a3a56`), taken strictly from the Apache-2.0 `src/` and `text/`
trees; the BUSL-1.1 `engine/`, `proxy/`, and `plugin/` crates remain out of bounds. Full telemetry
analysis and acceptance record:
[`docs/PRD_HZR_0_13_0_COMPREHENSIVE_UPGRADE.md`](docs/PRD_HZR_0_13_0_COMPREHENSIVE_UPGRADE.md).

- Security & corruption: line-continuation deny/ask evaluation in `permissions.rs` (including
  nested `sh -c`), `ENV_PREFIX` regex backtracking fix (#3262) with bash-equivalence tests, and
  `--` separator before raw command arguments in `hzr-exec` (#5127).
- Honest accounting & zero regressions: `E1` limited to quoted command names, safe `export`/`cd`/
  `umask` prefix unwrapping, `tracking.rs` preserving `Optimized` on legitimately rewritten
  commands, Tier-3 parse-failure `track_passthrough` (#3339), empty-success 0-byte invariant, and
  `rgai`/`read_head` never-worse guards.
- Fidelity & filters: `git show` bare blob/`^{blob}` (#4823), local-only plain `git branch`,
  `git status` filename fix, `pnpm` update-notifier-only box stripping, `make.toml`
  `tail_lines = 50`, `jj.toml` `exclude_command`, Vitest 5 follow-up + RAII temp cleanup +
  leading-only `run`, `cargo +toolchain`/global flags/aliases/`--`/`cargo install` ANSI/`nextest`
  retries, CRLF JSON parser offset fix, `log` unclassified lines (#5282), BusyBox/BSD `grep`
  fallback (#5192), and global-flag `run_fallback`.
- Clippy ratchet: warning count unchanged at **134** (updated line-shifted baseline hash
  `1e0f1f11cb5b8e98f09f5833f57c38980e0d422d56192f67377a0581ba269380`).

### 1.1.0 upstream v1.1.0 sync delta (fork-core `1.1.0-fork.1`)

Selective re-implementation of upstream `rtk-ai/rtk` work between tag `v0.50.0` (`1d87b8e`) and
`develop@690616d` (after `v1.1.0`, `753a3b0e`), taken only from the Apache-2.0 `src/` tree; the
BUSL-1.1 `engine/`, `proxy/` and `plugin/` crates are out of bounds. Analysis, decisions and
deviations: [`docs/PRD_HZR_UPSTREAM_RTK_SYNC_1_1_0.md`](docs/PRD_HZR_UPSTREAM_RTK_SYNC_1_1_0.md).

Permission gate (reproduced as hook auto-approvals on `0.50.0-fork.1` first): deny and ask rules
now match past assignments, `env`, `timeout`/`nice`/`nohup`/`time`/`stdbuf`, keyword and
configured transparent prefixes, `sudo` and bare `xargs`, and inside quoted `sh -c` scripts; a
leading redirect, `{ … }` residue, heredocs and an ANSI-C `\'` no longer hide a command; settings
that cannot be read or parsed fail closed, a BOM is tolerated, `CLAUDE_CONFIG_DIR` is honoured.
The hook keeps an operator ask rule with the host under `bypassPermissions`. Fidelity: plain
`cat`/`cat -n`/stdin reads of non-UTF-8 or CR bytes are byte-exact; a wrapped tool's `--help` is
the tool's; rewrites copy the author's text between segments (`;;` intact). Regression:
`tests/permission_gate_matrix.rs`, parity probe 22 → 27. Clippy ratchet 137 → 134 (three
dead_code warnings resolved; none added). Engines moved with it: grepai 0.37.0 → 1.2.0 (the
backpressure patch is upstream; the worktree-discovery flag patch is rebased). ICM stays 0.10.61
pending a macOS 14.4+ SDK for `embeddings-static`.

### 0.11.0 upstream v0.50.0 sync delta (fork-core `0.50.0-fork.1`)

Selective re-implementation of upstream `rtk-ai/rtk` work between `develop@f8d636d`
(the 0.5.0 sync point) and tag `v0.50.0` (`1d87b8e`). The analysis, the per-item
decisions and the items deliberately not adopted are recorded in
[`docs/PRD_HZR_UPSTREAM_RTK_SYNC_0_50_0.md`](docs/PRD_HZR_UPSTREAM_RTK_SYNC_0_50_0.md).
The version names the upstream reference point, not full parity.

Fidelity defects closed, each reproduced on the installed 0.44.1-fork.1 engine first:
`rtk diff` printed both files and exited 0 for differing files (now the native diff,
bounded); `grep -m/-l/-t` and a global `-v`/`-u` captured the wrapped tool's own flags
(`grep -v` lost invert-match); `gh pr checks` printed nothing when a check failed;
`find` on a missing root was an empty success, read `find src` as a name pattern and
dropped unknown predicates; `head`/`tail` rewrites corrupted non-UTF-8 bytes and CRLF
and bare `head` read the whole file; `ls` listed dot entries without `-a`; colour
configuration emptied the compacted `git diff`; `git show --oneline -p <sha>` reported
HEAD; `go build`, `next build` and `bun test` rendered success beside a non-zero exit;
`rtk pnpm install` had an invalid clap definition; `tsc --pretty` fell back to raw and
`tsc --version` was replaced by a summary; rg's `-r`/`-E` were read as booleans.

Added: SIGINT/SIGTERM relay while output is captured (group-wide when no stdio is a
terminal, then death by the same signal); Bun lockfile detection and the named JS runner
(`rtk --js-runner bunx`); `rtk deno lint|check|test`; pnpm global flags; `timeout`/`nohup`
peeling; anchored TOML `match_command` enforcement; large UTF-8 blob windowing for
`git show rev:path`. Anti-evasion fixture 91 → 97 cases. Regression: new integration
suites `diff_native`, `git_show_diff_fidelity`, `signal_relay`, `stderr_visibility`, and
the differential probe `scripts/upstream-parity-probe.sh` (22 cases). Fixes from open upstream
pull requests that reproduced on this engine are ported with `tests/upstream_pr_fixes.rs`; among
them, injected JSON reports (vitest, ESLint, playwright, pip, pnpm) were returned raw by the
machine-protocol guard and now use the self-injected-format guard.

Accounting direction: the diff, grep, find, head/tail and git fixes return native bytes
where the old rendering was a loss, so measured savings fall on those calls. The Clippy
ratchet keeps 137 inherited warnings (multiset unchanged; line positions moved).

### Contributor find-path fidelity delta (2026-09-10)

PR #10 preserves the caller's absolute or relative search root when collecting
find matches, including a matching directory root itself. Review additionally
removed grouped-output directory shortening: it discarded path bytes and could
panic when slicing a Unicode directory. Grouping and bounded result recovery
remain intact. Tests cover absolute/relative roots and long Unicode directory
headers. The immutable import baseline remains unchanged; current-engine
manifests are refreshed after these edits.

### 0.9.6 host-verdict and push-notice delta

The typed `rewrite-plan` interface carries `host_permission` — the verdict of the
host's own Claude Bash rules for the command as written (`allow`, `ask`, `deny`,
`default`) — beside the decision it already emitted. Decisions, proposed commands
and exit codes are unchanged; older engines simply omit the field. `git push`
keeps `remote:` notices that carry a URL or name a merge or pull request after
the `ok <ref>` line; progress, blank and decoration rows stay filtered.
Regression coverage: the four isolated permission policies on `rewrite-plan`, and
GitLab, GitHub, plain and up-to-date push transcripts on the compaction. No
accounting measurements change.

### 0.9.6 managed permission-planning delta

The typed `rewrite-plan` interface distinguishes a missing Claude Bash rule from
an explicit ask rule. The former selects the existing optimized command; the
host still evaluates its normal permissions. Explicit ask/deny rules and
canonical-policy ambiguity retain their previous decisions. The legacy
`rewrite` interface retains its default exit code 3 and proposed command.
Regression coverage includes isolated default/ask/deny policies and the unchanged
legacy interface. No filters or accounting measurements change.

### 0.8.4 numbered-read accounting delta

File reads with requested line numbers now use the same numbered presentation on both
sides of the transform comparison, matching the existing stdin-reader contract. Exact
numbered reads preserve output bytes and source coordinates while recording zero transform
savings. Unnumbered reads and recovery-notice accounting are unchanged. Regression fixtures
cover full and ranged reads, Unicode, and a missing trailing newline. Historical ledger rows
are not rewritten. The immutable import baseline and engine version remain unchanged;
CURRENT_ENGINE identifies this delta, with the complete deterministic gate and inherited
warning ratchet required.

### 0.8.3 diagnostic fidelity delta

Failed Rust test wrappers retain the complete stdout/stderr failure blocks, including
unindented anyhow errors, assertion values and source locations. Cargo output is identified
from its result markers even when invoked through a shell script. For an unrecognized failure
format, the runner returns the original captured output instead of a misleading last-five-lines
summary. The existing never-worse guard and exact exit status remain unchanged.

Standalone host-grant and read-accounting fixtures clear inherited managed accounting
variables. The synthetic regression gate also isolates the test engines' receipt environment
from its outer invoking operation. Managed receipt tests retain their own explicit journals.
The inherited stdin pipe now emits a typed internal-transform receipt, including zero-credit
passthrough; post-tool filtering never fabricates a host-delivery acknowledgement. The immutable import baseline
and engine version remain unchanged; CURRENT_ENGINE identifies this HZR-owned delta.
Full deterministic parity and the inherited warning ratchet remain required before release.

The 0.8.3 router no longer requires optimizer approval for interpreter reads or aggregate
commands solely because no equivalent filter exists. Unsupported commands retain tracked
fallback; typed SQL, archive and remote-log safety restrictions remain. Read-only SQLite SELECT
queries, including ledger diagnostics and the optional `-readonly` flag, use the bounded SQLite
engine. Attribution calls work avoidable only when an actual rewrite exists. Successful test
summaries preserve compiler-warning titles so the failure guard does not restore pages of warning
details. Explicit full reads retain their requested fidelity; they do not require an artificial
recovery marker. Shared policy fixtures record these deliberate current-engine changes.

Git diff check, quiet and exit-code modes preserve one native invocation, both output streams
and the native status. Ordinary compact diffs retain their successful summaries while Git
errors stay exact and nonzero. This corrects the inherited reducer's unconditional-success
path; accounting is emitted before status forwarding. Isolated real-Git regressions cover
whitespace checks, changed/unchanged status, invalid revisions and receipt production.

### 0.7.1 bounded-output and accounting delta

HZR 0.7.1 changes three current-engine surfaces without changing the immutable import baseline.
Unsupported native `find` predicates and actions still execute through the system `find`, retain
the child exit status, and remain recoverable, but model-visible output is now bounded to 200 lines
and 16 KiB. Because this path is not an HZR transform, its receipt is passthrough, unmeasured, and
ineligible for savings credit. Native filtered `find` behavior is unchanged.

An unqualified `rtk read <file>` now applies a 400-line and 44-KiB safety budget. Explicit ranges,
outlines, batch reads, and exact-fidelity operation retain their prior semantics. The delivered
receipt includes the recovery notice, so the accounting measure matches the bytes shown.

Rewrite discovery treats a no-equivalent pipeline or control-flow construct as non-avoidable and
recognizes top-level `hzr` commands as native HZR operations instead of recommending recursive
proxying. The 50 empty `.rtk-lock` artifacts were removed from the current file set. The refreshed
current engine manifest is `e7f747d624f563eff93647aa605569789b902b6e9caee8e976dc320ebd8989a4`
over 483 files; the complete fork regression gate and inherited warning ratchet remain required.

### 0.6.1 guard delta

Running the deferred fork-core suite against the immutable 0.6.0 tree failed two tests, and both
failures were real defects in the never-worse guard rather than stale expectations.

`exact_machine_protocol` trimmed its input before testing for git porcelain. Porcelain encodes
status in the first two columns, so left-trimming removed the very bytes that identify the
format: the protocol was never recognized, and `git status --porcelain` could be replaced by a
filtered rendering. The porcelain test now runs on `trim_end()` only.

The same predicate treated any valid JSON as an exact machine protocol and returned raw whenever
the filtered text differed at all. That disabled every rendering the caller had explicitly asked
for — `rtk json` is a schema view and `rtk read` produces CSV/JSON digests, and all of them fell
back to raw bytes, so the commands rendered nothing. The guard now separates two contracts: an
*automatic* filter keeps the machine-protocol fallback and additionally allows a lossless
re-rendering that parses back to the same value, while an *explicitly requested* summary uses
`never_worse_summary`, which still refuses to lose content, a failure signal, or size.

Changed files: `src/guard.rs`, `src/json_cmd.rs`, `src/read.rs`. `CURRENT_ENGINE.toml`,
`CURRENT_ENGINE_V1.tsv` and `CURRENT_SHA256SUMS` were refreshed with
`scripts/refresh-current-engine.sh`; the v0.1.0 import baseline is untouched.

### 0.6.0 audit delta

A post-release audit of 0.5.0 for correctness, races and efficiency headroom found two defects
in 0.5.0's own new code and one long-standing cost in the most-used route.

The privilege guard only inspected the head of the command, but `ENV_PREFIX` folds `sudo`, `env`
and `VAR=value` into one interchangeable run — so `SUDO_ASKPASS=… sudo docker ps` and
`env sudo docker ps` arrived with the elevation already stripped into the prefix and were
rewritten, re-creating the root-owned-state problem 0.5.0 closed. The guard now skips the
assignment/`env` run the way the shell would and stops at the first real command word. The
`playwright` reporter stripper also removed `-r` and its value, which is not a playwright
reporter alias.

`hzr read <file> --max-lines N` loaded the whole file to keep N lines and read it a second time
to count newlines for the bound notice. The read now stops at the bound, the file total streams
through a fixed buffer, and the filter path borrows rather than cloning. Output is byte-identical;
peak memory for a bounded read of a 20 MB log falls from 51.7 MB to 10.5 MB and no longer scales
with file size, and a filtered whole-file read falls from 199 MB to 137 MB. `jsonpack` column
collection went from quadratic to one indexed pass.

Verified in the same audit and recorded so it need not be re-derived: the ledger writer is a
single-threaded actor over a bounded channel with one connection; SQLite is WAL with a busy
timeout on every path, the shorter timeout on read-only dashboard queries being deliberate;
`Cancellation` registers its `Notify` future before checking the flag, closing the lost-wakeup
race; the exec capture path is bounded with overflow to disk and a `truncated` flag; and
`ensure_watcher` serializes per worktree under the lifecycle read guard.

### 0.5.0 upstream-sync delta

0.5.0 adopts upstream `rtk-ai/rtk` work published after the `v0.44.1` import base — 59 commits to
`develop` @ `f8d636d`, plus reviewed unmerged proposals. Because the trees diverged structurally
(upstream `src/{core,cmds/<lang>,hooks}` against our flat `src/*.rs`), no change is a merge; each
is a re-implementation with its own tests. The full analysis, the items deliberately **not**
adopted, and the reasoning per item are recorded in
[`docs/PRD_HZR_UPSTREAM_RTK_SYNC_0_4_7.md`](docs/PRD_HZR_UPSTREAM_RTK_SYNC_0_4_7.md).

Three inherited defects lost agent-visible output and are closed here: a non-UTF-8 byte truncated
the remainder of a stream and the loss was booked as a saving; `git log --stat` and its
neighbours were reformatted instead of passed through; and a multi-line `[[ … ]]` could be split
into a command that cannot parse. One inherited rewrite rule inserted the engine into `sudo`
elevation, leaving root-owned state in a user-owned data root — privilege prefixes now stop the
rewrite and are accounted as the non-avoidable `e11_privileged_prefix` class. Data files are
created owner-only rather than tightened after the write.

`gh api` moved from a lossy preview — strings cut at 200 characters, arrays at five items — to
`jsonpack`, a lossless re-encoding that verifies its own round-trip before emitting a byte and
returns the raw bytes when it cannot. `gh --json` stays exact passthrough behind an explicit
switch. Filters no longer render an all-green summary beside a non-zero child exit, which is the
one failure mode a token-efficiency layer must not have.

Passing raw diff shapes through unchanged **reduces** measured savings on those invocations. That
is the correct direction, and a ledger delta across this boundary is a behaviour change rather
than a regression.

### 0.6.0 fidelity correction delta

A critical command-fidelity audit found that `git log` changed history semantics by adding
`--no-merges` and truncating records without a recovery path. The current engine now preserves
the requested `git log` byte stream, including merge commits and its terminal newline. The generic
never-worse guard also rejects an empty successful rendering when the child emitted content and
rejects a rendering that erases the child failure signal. Bounded failure recovery retains both
the beginning and terminal evidence, with an explicit omitted-line count.

`read` accounting now measures the complete delivered stdout, including recovery notices and the
newlines that join them to source text. Regression tests compare native and filtered merge history,
verify terminal failure evidence, and assert the ledger token estimate against the exact captured
stdout. These fidelity changes intentionally take zero savings credit where preserving semantics
requires the native output.

### Current command-output parity delta

The controlled RAW / upstream RTK v0.44.1 / HZR run, methodology and replayable
evidence live under
[`benchmarks/hzr-vs-rtk-upstream-v0.44.1`](benchmarks/hzr-vs-rtk-upstream-v0.44.1).

The first pass found four shared-command gaps: missing `cargo test` failure
details, a wrong `cargo check` label, an extra `find` icon and an interactive
`ls` summary in captured output. The current engine now retains bounded
actionable failure details, labels `check` correctly and matches upstream for
the measured `find` and `ls` cases. Final matrix: 8 HZR wins, 6 token-count
ties, 0 HZR losses, with matching exit-code vectors in all 14 cases.

The current engine also records typed, non-sensitive observability for direct read and search
operations. Read mode, filter level, ranges, source size, search mode, result limit and accounting
stage use closed fields; query text, paths and contents are omitted. Fork-core rows are explicitly
`internal_transport`, while the HZR operation API can record the final delivered response as
`final_delivery`. The legacy nested Claude routing block was removed because it could override the
current managed HZR contract; this changes instruction precedence without reducing the fork CLI.

HZR 0.4.6 added one canonical typed rewrite plan over the fork lexer and registry. It recognizes
shell/env/utility prefixes, quoted ranges and bounded pipelines, and returns a closed decision plus
payload-free attribution — E1–E10 then, E1–E11 since 0.5.0 added the non-avoidable
`e11_privileged_prefix` for `sudo`/`doas`/`pkexec`. Operational replacement text remains ephemeral and is never used
as ledger metadata. The fixture (85 cases at 0.4.6, 91 since 0.5.0) includes ambiguous, native and no-equivalent cases so normalization
cannot silently broaden into source interpretation. New compact routes cover grouped blame,
budgeted batch reads, SELECT-only SQLite, tar listing and bounded remote Docker logs. The shared
fidelity validator rejects missing, unknown and incompatible exact-output reasons before spawning
the external command. Generic test/error routes preserve argv and exact child exit status, so
failure-first filtering cannot change a failing verification command into success.

## Statuses

|Marker|Meaning|
|---|---|
| ✅ |Implemented and locally tested in the specified area|
| 🟡 |There is a working path, but an honestly described border remains|
| ⚪ |Not knowingly included in 0.6.0; exact compatibility path is not affected|

## Capability and routing matrix

| Surface |Actual HZR route|Check/bound|Status|
|---|---|---|---|
| Exact source snapshot | `fork-core/rtk` + manifest v2 |528 files, modes/types/bytes/deletions/exclusions; verifier before build| ✅ |
| Exact fork build |`cargo build --locked --release` inside snapshot|Bundle only accepts output `rtk 1.1.0-fork.1`| ✅ |
| Fork regression suite | Synthetic temporary Git history + `cargo test --locked --all-targets` |Git history is needed by the staff `git_churn`; `.git` is not included in the snapshot| ✅ |
| No stock RTK fallback | Runtime pin — fork; upstream RTK — `reference-only` |Bundle not fetch/build/install stock RTK| ✅ |
| Full fork CLI |`hzr rtk -- <args>` and `bin/rtk -> bin/hzr`|Unix passthrough saves argv, non-UTF8, cwd, stdio, signals, PID and exit| ✅ |
| Runtime detection |`PinnedRtkAdapter` requires exact version `1.1.0-fork.1`|Binary is built only after snapshot verification; runtime separately does not re-hash-it compiled executable| 🟡 |
| Raw shell rewrite |The complete line is passed to fork `rewrite`| Pipes, redirects, heredoc, multiline, quoting, `&&/||`, xargs are covered by tests| ✅ |
| Exit `0/1/2/3` | rewrite / raw / deny / one-time approval |Approval ID bounded, TTL and single-use; approve/deny CLI/API| ✅ |
| Command filters/guards |Fork rewrite selects exact command, HZR transport executes it|Private PATH resolves `rtk` again in exact fork; no generic replacement table| ✅ |
| Enhanced read | Agent `hzr_read` → allowlisted `/v1/fork/run` → fork `read` | Bounds/modes are checked; traversal and symlink escape are rejected; digests, ranges, long lines, head/tail windows and memory-list caps identify omissions and provide shell-safe recovery; Markdown outlines use ATX headings with source spans; numbered reads preserve source coordinates | ✅ |
| Atomic edit/write | Agent edit/write → fork `write --output json patch|create` |Native Caveman file tools are not available; fork atomic semantics saved| ✅ |
| `rgai` behavior | `/v1/search`, `hzr search|rgai`, agent search → exact fork `rgai --json` |Exact adds `--literal`, places the query after `--`, and preserves case plus leading/trailing whitespace; semantic/auto uses managed grepai| ✅ |
| One grepai store | Managed `.grepai` symlink → `<data>/workspaces/<repo>/<worktree>/index/grepai` |Real legacy, foreign link and nested duplicate fail closed| ✅ |
| grepai lifecycle | `IndexCoordinator` owns init/generation/watcher; daemon owns coordinator | Patched 0.35 watcher, one worktree owner lock, one daemon per data root | ✅ |
| Legacy index migration | Explicit `hzr migrate apply --workspace` | Full-SHA retained backup, prepared/applied manifests, idempotent replay | ✅ |
| Fork IMG planner | Every context plan invokes fork `memory plan --format json` | `RTK_MEM_DB_PATH=<data>/fork/mem.db`; it remains derived cache | ✅ |
| Central ICM | One HZR-supervised 0.10.61 DB/process; MCP store + typed JSON recall | Required workspace → repository topic/project namespace; strict post-filter blocks global/foreign records and quarantines legacy imports without trustworthy provenance | ✅ |
| Context composition | Fork plan + one ICM recall in parallel; one fork `rgai` only on empty planner | No unconditional second semantic pass; evidence estimates stay within hard limit | ✅ |
| Context/code consumption | Plan returns bounded metadata/snippets/memory summaries; agent exact-reads chosen paths later |There is no false claim about eager reread of all selected files or final provider-token proof| ✅ |
| Context exposure | `/v1/context/plan`, `hzr context plan`, `hzr_context`, bounded prefetch | Native pre-read hooks/repo map disabled | ✅ |
| Fork runtime state | `RTK_MEM_DB_PATH`, `RTK_DB_PATH`, private PATH/audit dirs | Managed path also sets `RTK_TEE=0`, `RTK_TELEMETRY_DISABLED=1` | ✅ |
| Trust/custom filters |Fork remains the source rewrite/filter verdict|HZR saves exact output/exit and approval state| ✅ |
| Caveman response density | Short stable contract injected before generation | No post-hoc lossy rewrite; strict JSON parses, empty output fails | ✅ |
| Explicit codec | Exact duplicate-paragraph transform + protected spans/raw guard | Shadow returns original with counterfactual bytes; trailing newline preserved | ✅ |
| Caveman tool boundary | Exact HZR custom-tool allowlist; native layers/resources disabled and repeatedly asserted | SDK still makes inactive `cavemem --version` probe at session construction | 🟡 |
| Usage ledger | Bridge finalizer posts one terminal outcome; fork rows declare channel, measurement, route and typed read/search mode; internal fork transport is distinct from final delivery; inherited-stdio passthrough is explicitly unmeasured | Legacy rows have no mode/stage; `SIGKILL` can bypass finalizer; `accepted` requires external/user label | 🟡 |
| Daemon ownership | Filesystem singleton lock acquired before services | Symlink/non-regular lock targets rejected; RAII release | ✅ |
| Assembled bundle | Public `bin/hzr`, compatibility `bin/rtk`, private `engines/*`, managed npm runtime | Local-platform build/smoke; real provider run needs credentials and is not a release build step | ✅ |
| Hook installer | `install/uninstall/hooks status`, one combined dispatcher, SessionStart init | Full-SHA backup, CAS lock, atomic write, RTK replacement, ICM/unknown preservation | ✅ |
| Hook degraded path | 2 s managed rewrite then `PinnedRtkAdapter` fallback | Typed allow/ask/deny at hook exit 0; doctor/savings expose unaccounted calls | ✅ |
| Cross-platform/legal/KPI proof | CI covers Linux; local gate covers development platform | Windows artifact, formal legal review and paired provider benchmark remain external gates | ⚪ |

## Compatibility boundary

Fork-core remains a separate exact executable, because converting its monolithic CLI to HZR library would require rewriting `process::exit`, global state, shell behavior and dozens of command-local subprocess paths.

```text
bin/hzr                    public product CLI
bin/hzrd                   local control plane
bin/rtk -> hzr             invocation compatibility alias
engines/rtk                exact private fork-core executable
engines/grepai             HZR-owned patched 1.2.0
engines/icm                HZR-owned pinned 0.10.61
engines/caveman-code/      managed bridge + exact npm production tree
```

`hzr rtk`/`bin/rtk` do not pass repeated rewrite: explicit compatibility invocation is already a user decision. Managed `hzr exec` first receives a fork verdict; HZR adds only cwd confinement, timeout, bounded capture and typed approval lifecycle.

## Actual context composition

```mermaid
flowchart TD
    I["Original task intent"] --> P["prepare one canonical grepai lifecycle"]
    I --> M["one project-scoped ICM recall"]
    P --> F["fork memory plan"]
    F --> Z{"selected code candidates?"}
    Z -->|"yes"| N["normalize fork metadata"]
    Z -->|"no"| R["one fork rgai adaptive / builtin fallback"]
    R --> N
    M --> D["content-ref dedupe + weighted fusion"]
    N --> D
    D --> B["hard evidence-estimate budget"]
    B --> C["bounded untrusted context prefetch"]
    C --> A["managed Caveman agent"]
    A --> X["exact fork-backed reads/writes as needed"]
```

Important boundaries:

- Fork IMG planner itself calls builtin `rgai --files`; HZR does not duplicate it as a separate unconditional semantic query.
- grepai remains the only code-embedding base, even when the current turn bypassed the structural planner result.
- Content-ref dedupe stores one candidate/content; protocol 0.1 has one primary provenance record, not a provenance multiset.
- Budget limits the amount of marked token estimates evidence. It is not presented as an exact provider tokenizer or a complete future agent context.
- Agent reads the necessary files after plan via fork-backed tool; planner does not download each selected file entirely.

## Single grepai ownership

1. `Workspace::discover_managed` calculates canonical repository/worktree identity.
2. Store is located only under HZR data root, project `.grepai` - verified symlink.
3. `IndexCoordinator` — lifecycle/store owner; search ranking remains in fork `rgai`.
4. Patched watcher receives `--no-worktree-discovery`; HZR holds one owner lock on the worktree.
5. Daemon singleton excludes the second HZR coordinator for the same data root.
6. Fork config is checked: disabled grepai or foreign `binary_path` blocks adaptive delegation.
7. Legacy real directory is not used silently; recoverable explicit migration is required.

An external grepai process that does not respect HZR `hzr-owner.lock` cannot be reliably stopped without a separate process-ownership model. Migration re-hashes source before switch and fail closed when change detected; the user must stop the proven external writer before apply.

## Caveman boundary

Managed bridge disables native RTK, repo map, memory, hooks, tool/ML compression, auto-snapshot, telemetry, external resources, builtins, agents, skills and extensions. An exact custom-tool allowlist applies before each tool call. Node/npm integrity is checked before the agent session; to prompt - authenticated daemon health with protocol 1, HZR 0.6.0 and exactly one ready `rtk`. The order is checked by the real Node runtime test through the same `prepareManagedRuntime` that calls production `run()`.

Response density is set before generation by a short cache-stable contract. HZR Codec remains a separate explicit protected transform for CLI/API. Text quality is protected by instructions, native layer guards and raw exact tools; this is not a formal semantic equivalence proof.

## Release gates

### Functional 0.6.0 gates

- [x] Exact dirty fork snapshot v2 imported and verified.
- [x] Exact fork builds and its synthetic-Git suite passes.
- [x] Stock RTK absent from runtime/fallback.
- [x] Complete compatibility CLI and raw rewrite/approval semantics.
- [x] Agent read/edit/write and command execution reach fork-core.
- [x] Fork `rgai` owns search behavior; one grepai store/watcher lifecycle.
- [x] Safe explicit legacy-index migration.
- [x] Fork IMG + centralized ICM context path exposed to CLI/agent.
- [x] Caveman duplicate layers fail closed; density contract is pre-generation.
- [x] Actual and estimated usage fields remain separate.
- [x] Daemon singleton/auth/path/capture boundaries.
- [x] Relocatable assembled local-platform bundle and compatibility alias.
- [x] Typed anti-evasion plan and 91-case E1–E11 acceptance matrix.
- [x] Closed fidelity reason validation and per-session allowance.
- [x] Compact blame, batch-read, SQLite, tar-list and remote-log routes.
- [x] Internal policy attribution consumed before child execution and written to one tracking row.
- [x] Child output survives invalid UTF-8 on every capture and streaming route.
- [x] Privilege prefixes stop the rewrite and are accounted as non-avoidable `e11`.
- [x] Engine and HZR data files created owner-only, including SQLite `-wal`/`-shm` siblings.
- [x] Raw `git` diff shapes pass through byte-for-byte with the child's exit code.
- [x] Tool filters cannot render a green summary beside a non-zero child exit.
- [x] `gh api` repacking verifies its own round-trip before emitting and falls back to raw bytes.

### Honestly left boundaries

- [ ] Final paired provider-billed benchmark and accepted-task feedback workflow.
- [ ] Crash-safe usage outbox for hard process termination.
- [x] HZR hook installer/status/uninstall and hybrid dispatcher.
- [ ] Background service manager/engine updater.
- [ ] Runtime re-attestation of compiled fork binary beyond verified build chain + exact version.
- [ ] Windows assembled artifact and formal third-party legal review.

These items do not replace or bypass fork functionality. They are a measurement/operability of the next stage and do not create a second runtime path.

## 0.12.2 test isolation

The loopback health-check regression keeps its original ephemeral-port listener
instead of dropping and rebinding it. Parallel socket users can no longer take
the selected port between those two operations. This changes only a `#[test]`
function; production command routing, output and engine version remain unchanged.
The current-engine manifests identify the test-source delta; the immutable
`v0.1.0` baseline remains untouched.

## Verification commands

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets --all-features
cargo +1.85.0 check --workspace --all-targets --all-features
bash -n scripts/*.sh
scripts/verify-fork-core.sh --test
node --check integrations/caveman-code/bridge.mjs
npm audit --omit=dev --audit-level=high --prefix integrations/caveman-code
scripts/build-bundle.sh /absolute/temporary/hzr-dist
```

The final results, commit/tag and unchanged-source proof are written to README checkpoint and centralized ICM handoff.
