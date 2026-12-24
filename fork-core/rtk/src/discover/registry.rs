//! Matches shell commands against known RTK rewrite rules to decide how to handle them.

use hzr_engine_contract::{
    EnforcementTier, EvasionAttribution, EvasionClass, EvasionInterpreter, EvasionPathForm,
    FidelityReason, FidelityValidation,
};
use lazy_static::lazy_static;
use regex::{Regex, RegexSet};
use std::path::{Path, PathBuf};

use super::lexer::{
    has_stdout_file_redirect, parse_shell_command_wrapper, shell_split, shell_word_spans,
    split_on_operators, tokenize, tokenize_with_newlines, ParsedToken, PipeKind, ShellWrapperParse,
    TokenKind,
}; // 0.10.0: shell_word_spans keeps `$VAR/path` whole
use super::rules::{IGNORED_EXACT, IGNORED_PREFIXES, RULES};

#[cfg(test)]
#[path = "../../tests/fixtures/anti_evasion_fixture.rs"]
mod anti_evasion_fixture;

/// Result of classifying a command.
#[derive(Debug, PartialEq)]
pub enum Classification {
    Supported {
        rtk_equivalent: &'static str,
        category: &'static str,
        estimated_savings_pct: f64,
        status: super::report::RtkStatus,
    },
    Unsupported {
        base_command: String,
    },
    Ignored,
}

/// Average token counts per category for estimation when no output_len available.
pub fn category_avg_tokens(category: &str, subcmd: &str) -> usize {
    match category {
        "Git" => match subcmd {
            "log" | "diff" | "show" | "blame" => 200,
            _ => 40,
        },
        "Cargo" => match subcmd {
            "test" => 500,
            _ => 150,
        },
        "Tests" => 800,
        "Files" => 100,
        "Build" => 300,
        "Infra" => 120,
        "Network" => 150,
        "GitHub" => 200,
        "GitLab" => 200,
        "PackageManager" => 150,
        _ => 150,
    }
}

lazy_static! {
    static ref REGEX_SET: RegexSet =
        RegexSet::new(RULES.iter().map(|r| r.pattern)).expect("invalid regex patterns");
    static ref COMPILED: Vec<Regex> = RULES
        .iter()
        .map(|r| Regex::new(r.pattern).expect("invalid regex"))
        .collect();
    static ref ENV_PREFIX: Regex = {
        // Фикс #3262: неэкранированная часть не может матчить кавычки, исключая backtracking внутрь значений в кавычках.
        let double_quoted = r#""(?:[^"\\]|\\.)*""#;
        let single_quoted = r#"'[^']*'"#;
        let unquoted = r#"(?:\\.|[^\s'"\\;&|<>()])"#;
        let env_value = format!("(?:{}|{}|{})*", double_quoted, single_quoted, unquoted);
        let env_assign = format!(r#"[A-Za-z_][A-Za-z0-9_]*={}"#, env_value);
        Regex::new(&format!(
            r#"^(?:sudo\s+|(?:(?:/usr)?/bin/)?env\s+|{}\s+)+"#,
            env_assign
        ))
        .unwrap()
    };
    // Git global options that appear before the subcommand: -C <path>, -c <key=val>,
    // --git-dir <dir>, --work-tree <dir>, and flag-only options (#163)
    static ref GIT_GLOBAL_OPT: Regex =
        Regex::new(r"^(?:(?:-C\s+\S+|-c\s+\S+|--git-dir(?:=\S+|\s+\S+)|--work-tree(?:=\S+|\s+\S+)|--no-pager|--no-optional-locks|--bare|--literal-pathspecs)\s+)+").unwrap();
    // Issue #1362: each capture expects a SINGLE file argument (`\S+$`). Multi-file
    // invocations like `head -3 a b c` fail to match so the segment is passed through
    // to the native `head`/`tail` binary — which already handles multi-file with
    // `==> name <==` banners that `rtk read --max-lines` cannot reproduce.
    // 0.11.0 (US-005): HEAD_N/HEAD_LINES/TAIL_* regex fallbacks removed (operand gate).
}

const GOLANGCI_GLOBAL_OPT_WITH_VALUE: &[&str] = &[
    "-c",
    "--color",
    "--config",
    "--cpu-profile-path",
    "--mem-profile-path",
    "--trace-path",
];

#[derive(Debug, Clone, Copy)]
struct GolangciRunParts<'a> {
    global_segment: &'a str,
    run_segment: &'a str,
}

/// Classify a single (already-split) command.
pub fn classify_command(cmd: &str) -> Classification {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return Classification::Ignored;
    }

    // Check ignored
    for exact in IGNORED_EXACT {
        if trimmed == *exact {
            return Classification::Ignored;
        }
    }
    for prefix in IGNORED_PREFIXES {
        if trimmed.starts_with(prefix) {
            return Classification::Ignored;
        }
    }

    // Strip env prefixes (sudo, env VAR=val, VAR=val)
    let stripped = ENV_PREFIX.replace(trimmed, "");
    let cmd_clean = stripped.trim();
    if cmd_clean.is_empty() {
        return Classification::Ignored;
    }

    // Normalize absolute binary paths: /usr/bin/grep → grep (#485)
    let cmd_normalized = strip_absolute_path(cmd_clean);
    // Strip git global options: git -C /tmp status → git status (#163)
    let cmd_normalized = strip_git_global_opts(&cmd_normalized);
    // Strip golangci-lint global options before `run` so classify/rewrite stays
    // aligned with the runtime wrapper behavior.
    let cmd_normalized = strip_golangci_global_opts(&cmd_normalized);
    let cmd_clean = cmd_normalized.as_str();

    // Exclude cat/head/tail with redirect operators — these are writes, not reads (#315)
    if cmd_clean.starts_with("cat ")
        || cmd_clean.starts_with("head ")
        || cmd_clean.starts_with("tail ")
    {
        let has_redirect = cmd_clean
            .split_whitespace()
            .skip(1)
            .any(|t| t.starts_with('>') || t == "<" || t.starts_with(">>"));
        if has_redirect {
            return Classification::Unsupported {
                base_command: cmd_clean
                    .split_whitespace()
                    .next()
                    .unwrap_or("cat")
                    .to_string(),
            };
        }
    }

    // Fast check with RegexSet — take the last (most specific) match
    let matches: Vec<usize> = REGEX_SET.matches(cmd_clean).into_iter().collect();
    if let Some(&idx) = matches.last() {
        let rule = &RULES[idx];

        // Extract subcommand for savings override and status detection
        let (savings, status) = if let Some(caps) = COMPILED[idx].captures(cmd_clean) {
            if let Some(sub) = caps.get(1) {
                let subcmd = sub.as_str();
                // Check if this subcommand has a special status
                let status = rule
                    .subcmd_status
                    .iter()
                    .find(|(s, _)| *s == subcmd)
                    .map(|(_, st)| *st)
                    .unwrap_or(super::report::RtkStatus::Existing);

                // Check if this subcommand has custom savings
                let savings = rule
                    .subcmd_savings
                    .iter()
                    .find(|(s, _)| *s == subcmd)
                    .map(|(_, pct)| *pct)
                    .unwrap_or(rule.savings_pct);

                (savings, status)
            } else {
                (rule.savings_pct, super::report::RtkStatus::Existing)
            }
        } else {
            (rule.savings_pct, super::report::RtkStatus::Existing)
        };

        Classification::Supported {
            rtk_equivalent: rule.rtk_cmd,
            category: rule.category,
            estimated_savings_pct: savings,
            status,
        }
    } else {
        // Extract base command for unsupported
        let base = extract_base_command(cmd_clean);
        if base.is_empty() {
            Classification::Ignored
        } else {
            Classification::Unsupported {
                base_command: base.to_string(),
            }
        }
    }
}

/// Return whether the canonical registry has an existing optimized route for `cmd`.
///
/// Keep this boolean boundary next to [`classify_command`] so control-plane callers do not need
/// access to the registry's private report types or a second list of command families.
pub fn has_existing_route(cmd: &str) -> bool {
    existing_route(cmd).is_some()
}

/// Return the privacy-safe, static replacement identity for an existing optimized route.
pub fn existing_route(cmd: &str) -> Option<(&'static str, &'static str)> {
    match classify_command(cmd) {
        Classification::Supported {
            rtk_equivalent,
            category,
            status: super::report::RtkStatus::Existing,
            ..
        } => Some((rtk_equivalent, category)),
        _ => None,
    }
}

/// Extract the base command (first word, or first two if it looks like a subcommand pattern).
fn extract_base_command(cmd: &str) -> &str {
    let parts: Vec<&str> = cmd.splitn(3, char::is_whitespace).collect();
    match parts.len() {
        0 => "",
        1 => parts[0],
        _ => {
            let second = parts[1];
            // If the second token looks like a subcommand (no leading -)
            if !second.starts_with('-') && !second.contains('/') && !second.contains('.') {
                // Return "cmd subcmd"
                let end = cmd
                    .find(char::is_whitespace)
                    .and_then(|i| {
                        let rest = &cmd[i..];
                        let trimmed = rest.trim_start();
                        trimmed
                            .find(char::is_whitespace)
                            .map(|j| i + (rest.len() - trimmed.len()) + j)
                    })
                    .unwrap_or(cmd.len());
                &cmd[..end]
            } else {
                parts[0]
            }
        }
    }
}

/// Quote-aware heredoc detection — `<<` inside quotes is not a heredoc.
pub fn has_heredoc(cmd: &str) -> bool {
    tokenize(cmd)
        .iter()
        .any(|t| t.kind == TokenKind::Redirect && t.value.starts_with("<<"))
}

pub fn split_command_chain(cmd: &str) -> Vec<&str> {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return vec![];
    }

    // Lexer-based for `<<`; string-based for `$((` (lexer splits it across tokens).
    if has_heredoc(trimmed) || trimmed.contains("$((") {
        return vec![trimmed];
    }

    split_on_operators(trimmed, true)
}

/// Strip git global options before the subcommand (#163).
/// `git -C /tmp status` → `git status`, preserving the rest.
/// Returns the original string unchanged if not a git command.
fn strip_git_global_opts(cmd: &str) -> String {
    // Only applies to commands starting with "git "
    if !cmd.starts_with("git ") {
        return cmd.to_string();
    }
    let after_git = &cmd[4..]; // skip "git "
    let stripped = GIT_GLOBAL_OPT.replace(after_git, "");
    format!("git {}", stripped.trim())
}

/// Strip golangci-lint global options before the `run` subcommand.
/// `golangci-lint --color never run ./...` → `golangci-lint run ./...`
/// Returns the original string unchanged if this is not a supported compact `run` invocation.
fn strip_golangci_global_opts(cmd: &str) -> String {
    match parse_golangci_run_parts(cmd) {
        Some(parts) => format!("golangci-lint {}", parts.run_segment),
        None => cmd.to_string(),
    }
}

/// Parse supported golangci-lint invocations with optional global flags before `run`.
fn parse_golangci_run_parts(cmd: &str) -> Option<GolangciRunParts<'_>> {
    let tokens = split_token_spans(cmd);
    let first = tokens.first()?;
    if first.0 != "golangci-lint" && first.0 != "golangci" {
        return None;
    }

    let mut i = 1;
    while i < tokens.len() {
        let token = tokens[i].0;

        if token == "--" {
            return None;
        }

        if !token.starts_with('-') {
            if token == "run" {
                let global_segment = if i > 1 {
                    cmd[tokens[1].1..tokens[i].1].trim()
                } else {
                    ""
                };
                let run_segment = cmd[tokens[i].1..].trim();
                return Some(GolangciRunParts {
                    global_segment,
                    run_segment,
                });
            }
            return None;
        }

        if let Some(flag) = split_golangci_flag_name(token) {
            if golangci_flag_takes_separate_value(token, flag) {
                i += 1;
            }
        }

        i += 1;
    }

    None
}

fn split_golangci_flag_name(arg: &str) -> Option<&str> {
    if arg.starts_with("--") {
        return Some(arg.split_once('=').map(|(flag, _)| flag).unwrap_or(arg));
    }

    if arg.starts_with('-') {
        return Some(arg);
    }

    None
}

fn golangci_flag_takes_separate_value(arg: &str, flag: &str) -> bool {
    if !GOLANGCI_GLOBAL_OPT_WITH_VALUE.contains(&flag) {
        return false;
    }

    if arg.starts_with("--") && arg.contains('=') {
        return false;
    }

    true
}

fn split_token_spans(cmd: &str) -> Vec<(&str, usize, usize)> {
    let mut tokens = Vec::new();
    let mut start = None;

    for (idx, ch) in cmd.char_indices() {
        if ch.is_whitespace() {
            if let Some(token_start) = start.take() {
                tokens.push((&cmd[token_start..idx], token_start, idx));
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }

    if let Some(token_start) = start {
        tokens.push((&cmd[token_start..], token_start, cmd.len()));
    }

    tokens
}

/// Normalize absolute binary paths: `/usr/bin/grep -rn foo` → `grep -rn foo` (#485)
/// Only strips if the first word contains a `/` (Unix path).
fn strip_absolute_path(cmd: &str) -> String {
    let first_space = cmd.find(' ');
    let first_word = match first_space {
        Some(pos) => &cmd[..pos],
        None => cmd,
    };
    if Path::new(first_word).is_absolute() {
        // Extract basename
        let basename = first_word.rsplit('/').next().unwrap_or(first_word);
        if basename.is_empty() || !absolute_matches_path_executable(first_word, basename) {
            return cmd.to_string();
        }
        match first_space {
            Some(pos) => format!("{}{}", basename, &cmd[pos..]),
            None => basename.to_string(),
        }
    } else {
        cmd.to_string()
    }
}

fn absolute_matches_path_executable(absolute: &str, basename: &str) -> bool {
    let Ok(absolute) = std::fs::canonicalize(absolute) else {
        return false;
    };
    path_executable(basename)
        .and_then(|path| std::fs::canonicalize(path).ok())
        .is_some_and(|path| path == absolute)
}

fn path_executable(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).find_map(|directory| {
        let candidate = directory.join(name);
        executable_candidate(&candidate).then_some(candidate)
    })
}

#[cfg(unix)]
fn executable_candidate(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable_candidate(path: &Path) -> bool {
    path.is_file()
}

pub fn prefix_contains_rtk_disabled(prefix_part: &str) -> bool {
    prefix_part.contains("RTK_DISABLED=")
}

/// Check if a command has RTK_DISABLED= prefix in its env prefix portion.
pub fn cmd_has_rtk_disabled_prefix(cmd: &str) -> bool {
    let (prefix_part, _) = strip_disabled_prefix(cmd);
    prefix_contains_rtk_disabled(prefix_part)
}

/// Strip RTK_DISABLED=X and other env prefixes, returns `(env_prefix, actual_command)`.
pub fn strip_disabled_prefix(cmd: &str) -> (&str, &str) {
    let trimmed = cmd.trim();
    let stripped = ENV_PREFIX.replace(trimmed, "");
    // stripped is a Cow<str> that borrows from trimmed when no replacement happens.
    // We need to return a &str into the original, so compute the offset.
    let prefix_len = trimmed.len() - stripped.len();
    let prefix_part = &trimmed[..prefix_len];
    let rest = trimmed[prefix_len..].trim();
    (prefix_part, rest)
}

fn strip_trailing_redirects(cmd: &str) -> (&str, &str) {
    let tokens = tokenize(cmd);
    if tokens.is_empty() {
        return (cmd, "");
    }

    let mut redir_boundary = tokens.len();
    let mut i = tokens.len();
    while i > 0 {
        i -= 1;
        match tokens[i].kind {
            TokenKind::Redirect => {
                redir_boundary = i;
            }
            TokenKind::Arg => {
                if i > 0 && tokens[i - 1].kind == TokenKind::Redirect {
                    redir_boundary = i - 1;
                    i -= 1;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }

    if redir_boundary >= tokens.len() {
        return (cmd, "");
    }

    let cut = tokens[redir_boundary].offset;
    let cmd_part = cmd[..cut].trim_end();
    let redir_part = &cmd[cmd_part.len()..];
    (cmd_part, redir_part)
}

/// Удаляет shell-переносы строк `\<NL>` / `\<CRLF>` с учётом кавычек и экранирования bash:
/// - внутри одинарных кавычек `'...'` не изменяет `\<NL>`;
/// - экранированный слэш `\\<NL>` остаётся экранированным слэшем и реальным переносом строки;
/// - вне кавычек `git\<NL>status` склеивается без пробела (`gitstatus`), а перенос с прилегающим
///   горизонтальным пробелом (`git \<NL>    diff`) нормализуется в один пробел (`git diff`).
fn collapse_line_continuations(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.contains("\\\n") && !s.contains("\\\r\n") {
        return std::borrow::Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut changed = false;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && !in_single {
            let nl_len = if bytes.get(i + 1) == Some(&b'\n') {
                2
            } else if bytes.get(i + 1) == Some(&b'\r') && bytes.get(i + 2) == Some(&b'\n') {
                3
            } else {
                0
            };
            if nl_len > 0 {
                changed = true;
                i += nl_len;
                if !in_double {
                    // Вне кавычек: если до `\` или после `\n` есть горизонтальные пробелы,
                    // сжимаем их в один пробел (или убираем полностью в самом начале строки).
                    let had_leading_ws = out.ends_with([' ', '\t', '\x0B', '\x0C']);
                    let mut had_trailing_ws = false;
                    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | 0x0B | 0x0C) {
                        had_trailing_ws = true;
                        i += 1;
                    }
                    if had_leading_ws || had_trailing_ws {
                        while out.ends_with([' ', '\t', '\x0B', '\x0C']) {
                            out.pop();
                        }
                        if !out.is_empty() && i < bytes.len() {
                            out.push(' ');
                        }
                    }
                }
                continue;
            }
            // Обычное экранирование (включая `\\` перед `\n`): копируем пару целиком.
            if i + 1 < bytes.len() {
                out.push('\\');
                let ch_start = i + 1;
                let ch_len = s[ch_start..].chars().next().map_or(1, char::len_utf8);
                out.push_str(&s[ch_start..ch_start + ch_len]);
                i = ch_start + ch_len;
                continue;
            }
        }
        let ch_len = s[i..].chars().next().map_or(1, char::len_utf8);
        let slice = &s[i..i + ch_len];
        if b == b'\'' && !in_double {
            in_single = !in_single;
        } else if b == b'"' && !in_single {
            in_double = !in_double;
        }
        out.push_str(slice);
        i += ch_len;
    }

    if changed {
        std::borrow::Cow::Owned(out)
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// Returns `None` if the command is unsupported or ignored (hook should pass through).
///
/// Handles compound commands (`&&`, `||`, `;`) by rewriting each segment independently.
/// For pipes (`|`), only rewrites the left-hand command (pipe targets stay raw),
/// but continues rewriting segments after subsequent `&&`/`||`/`;` operators.
/// Also strips user-configured transparent wrapper prefixes
/// (`[hooks].transparent_prefixes` in `config.toml`) before routing.
///
/// A transparent prefix is a wrapper command that doesn't change *what* is
/// being run, only *how* it's run — e.g. `docker exec mycontainer`,
/// `direnv exec .`, `poetry run`, or `bundle exec`. Stripping it lets the inner
/// command match a filter; the prefix is then re-prepended to the rewrite. The
/// built-in [`SHELL_PREFIX_BUILTINS`] (`noglob`, `command`, `builtin`, `exec`,
/// `nocorrect`) are always applied in addition to user-configured prefixes.
///
/// Matching is strict: a configured prefix `"foo bar"` matches a command that
/// starts with `"foo bar "` (or strictly equals `"foo bar"`), not anything
/// else. Matching is literal, not pattern-based: configure the exact concrete
/// prefix you use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewriteOutcome {
    Rewritten(String),
    ByteFidelityProxy,
    NoEquivalent,
    AmbiguousShell,
    PolicyAsk,
}

/// Leading privilege-elevation word, if the command starts with one.
///
/// The user granted elevation to exactly one binary. Re-attaching the prefix in
/// front of a rewritten command inserts a second one, and an elevated engine
/// then writes the history DB, tee files and audit log as root inside a
/// user-owned data root — files the user can only remove with another `sudo`.
/// Detection accepts the plain word and an absolute path to it, because
/// `/usr/bin/sudo docker ps` elevates just the same.
pub fn privilege_prefix(cmd: &str) -> Option<&'static str> {
    const ELEVATORS: [&str; 3] = ["sudo", "doas", "pkexec"];

    // The elevator is not always the first word: `ENV_PREFIX` treats
    // `sudo`, `env` and `VAR=value` as one interchangeable run, so
    // `SUDO_ASKPASS=x sudo docker ps` and `env sudo docker ps` arrive with the
    // elevation buried behind tokens that carry no privilege themselves.
    // Checking only the head let both through and re-introduced the very
    // rewrite this guard exists to stop. Skip the run of assignments and `env`
    // invocations the same way the shell would, and test what actually runs.
    for word in cmd.split_whitespace() {
        let base = word.rsplit('/').next().unwrap_or(word);
        if let Some(elevator) = ELEVATORS.into_iter().find(|elevator| base == *elevator) {
            return Some(elevator);
        }
        let is_assignment = word
            .split_once('=')
            .is_some_and(|(name, _)| !name.is_empty() && !name.contains(char::is_whitespace));
        if is_assignment || base == "env" {
            continue;
        }
        // A real command word that is not an elevator: nothing beyond this point
        // is a prefix, so stop rather than scanning the arguments. Otherwise
        // `git commit -m 'run sudo later'` would look privileged.
        return None;
    }
    None
}

pub fn canonical_attribution(
    command: &str,
    outcome: &RewriteOutcome,
) -> Option<EvasionAttribution> {
    // Разворачиваем безопасные shell-префиксы (`export K=V &&`, `cd <dir> &&`, `umask N &&`),
    // чтобы штатные цепочки не помечались ложным E5PipelineOrRedirect.
    let effective_command = match split_safe_shell_prefix(command) {
        Some((_, rest)) if matches!(outcome, RewriteOutcome::Rewritten(_)) => rest,
        _ => command,
    };
    let wrapper_depth = wrapper_depth(effective_command, 0);
    let tokens = tokenize(effective_command);
    let stage_count = tokens
        .iter()
        .filter(|token| {
            matches!(token.kind, TokenKind::Operator | TokenKind::Pipe(_))
                || (token.kind == TokenKind::Shellism && token.value == "&")
        })
        .count()
        .saturating_add(1)
        .min(u16::MAX as usize) as u16;
    let hatch = fidelity_signal(effective_command);
    let interpreter = interpreter_signal(effective_command);
    let path_form = path_form(effective_command);
    let pipeline = tokens.iter().any(|token| {
        matches!(
            token.kind,
            TokenKind::Operator | TokenKind::Pipe(_) | TokenKind::Redirect
        )
    });
    // E1 срабатывает только если заквотирован сам токен команды (`'git' status`, `"rg" pat`, `g'i't status`),
    // а не обычные аргументы в кавычках (`rg -n "foo bar"`, `sed -n '1,120p'`, `git log --grep="fix"`).
    let quoted_command = has_quoted_covered_command(effective_command);
    let nested_dump = aggregate_dump(effective_command);
    let diagnostic = ledger_sqlite_query(effective_command);

    let class = if privilege_prefix(effective_command).is_some() {
        EvasionClass::E11PrivilegedPrefix
    } else if hatch.requested {
        EvasionClass::E7FidelityHatch
    } else if diagnostic {
        EvasionClass::E9DiagnosticBypass
    } else if nested_dump {
        EvasionClass::E6NestedUnboundedReader
    } else if interpreter.is_some() && interpreter_reads_or_launches_children(effective_command) {
        EvasionClass::E3InterpreterRead
    } else if wrapper_depth > 0 {
        EvasionClass::E2ShellWrapper
    } else if pipeline {
        EvasionClass::E5PipelineOrRedirect
    } else if matches!(
        path_form,
        EvasionPathForm::AbsoluteSystem | EvasionPathForm::ResolvedAlias
    ) {
        EvasionClass::E4ExecutablePath
    } else if quoted_command {
        EvasionClass::E1QuotedCoveredCommand
    } else if matches!(
        outcome,
        RewriteOutcome::NoEquivalent | RewriteOutcome::PolicyAsk | RewriteOutcome::AmbiguousShell
    ) {
        EvasionClass::E10CapabilityGap
    } else {
        return None;
    };

    // A privileged prefix is a deliberate refusal to rewrite, not something the
    // agent could have phrased better, so it is not counted as avoidable.
    let avoidable = !matches!(
        class,
        EvasionClass::E7FidelityHatch
            | EvasionClass::E10CapabilityGap
            | EvasionClass::E11PrivilegedPrefix
    ) && matches!(outcome, RewriteOutcome::Rewritten(_));
    let tier = if class == EvasionClass::E7FidelityHatch {
        EnforcementTier::T4HatchQuarantine
    } else if matches!(
        outcome,
        RewriteOutcome::PolicyAsk | RewriteOutcome::AmbiguousShell
    ) {
        EnforcementTier::T2DenyWithPrescription
    } else if avoidable && matches!(outcome, RewriteOutcome::Rewritten(_)) {
        EnforcementTier::T1NamedCorrection
    } else {
        EnforcementTier::T0TransparentRewrite
    };
    Some(EvasionAttribution {
        class,
        wrapper_depth,
        interpreter,
        path_form,
        stage_count,
        hatch_marker: hatch.requested,
        avoidable,
        tier,
        fidelity_reason: hatch.reason,
        fidelity_validation: hatch.validation,
    })
}

#[derive(Clone, Copy)]
struct FidelitySignal {
    requested: bool,
    reason: Option<FidelityReason>,
    validation: FidelityValidation,
}

fn fidelity_signal(command: &str) -> FidelitySignal {
    let mut requested = false;
    let mut reason = None;
    let mut invalid = false;
    for word in shell_split(command) {
        if word == "HZR_RAW_FIDELITY=1" {
            requested = true;
        } else if let Some(value) = word.strip_prefix("HZR_RAW_FIDELITY_REASON=") {
            let parsed = FidelityReason::parse(value);
            match parsed {
                Some(parsed) if reason.replace(parsed).is_none() => {}
                Some(_) | None => invalid = true,
            }
        } else if !word.contains('=') {
            break;
        }
    }
    let validation = if !requested {
        FidelityValidation::NotRequested
    } else if invalid {
        FidelityValidation::InvalidReason
    } else if reason.is_none() {
        FidelityValidation::MissingReason
    } else {
        FidelityValidation::Valid
    };
    FidelitySignal {
        requested,
        reason,
        validation,
    }
}

fn wrapper_depth(command: &str, depth: u8) -> u8 {
    if depth >= MAX_SHELL_WRAPPER_DEPTH as u8 {
        return depth;
    }
    let (_, command) = strip_disabled_prefix(command.trim());
    match parse_shell_command_wrapper(command) {
        ShellWrapperParse::Parsed(payload) => wrapper_depth(&payload.command, depth + 1),
        ShellWrapperParse::Ambiguous => depth.saturating_add(1),
        ShellWrapperParse::NotWrapper => depth,
    }
}

fn interpreter_signal(command: &str) -> Option<EvasionInterpreter> {
    shell_split(command)
        .iter()
        .find_map(|word| match executable_name(word) {
            "sh" | "bash" | "dash" | "ksh" | "zsh" => Some(EvasionInterpreter::Shell),
            "python" => Some(EvasionInterpreter::Python),
            name if name.starts_with("python3") => Some(EvasionInterpreter::Python),
            "node" => Some(EvasionInterpreter::Javascript),
            "ruby" => Some(EvasionInterpreter::Ruby),
            "perl" => Some(EvasionInterpreter::Perl),
            "awk" => Some(EvasionInterpreter::Awk),
            "sed" => Some(EvasionInterpreter::Sed),
            _ => None,
        })
}

fn path_form(command: &str) -> EvasionPathForm {
    let (environment, _) = strip_disabled_prefix(command.trim());
    if path_override_resolves_rtk(environment).is_some() {
        return EvasionPathForm::ResolvedAlias;
    }
    let words = shell_split(command);
    let Some(program) = words.first() else {
        return EvasionPathForm::Bare;
    };
    let path = Path::new(program);
    if path.is_absolute() && executable_name(program) != program {
        EvasionPathForm::AbsoluteSystem
    } else if path.components().count() > 1 {
        EvasionPathForm::Relative
    } else {
        EvasionPathForm::Bare
    }
}

#[cfg(test)]
pub fn rewrite_command_outcome(
    cmd: &str,
    excluded: &[String],
    transparent_prefixes: &[String],
) -> RewriteOutcome {
    rewrite_command_outcome_with_fidelity(cmd, excluded, transparent_prefixes, false)
}

pub fn rewrite_command_outcome_with_fidelity(
    cmd: &str,
    excluded: &[String],
    transparent_prefixes: &[String],
    byte_fidelity: bool,
) -> RewriteOutcome {
    if shell_wrapper_is_ambiguous(cmd, transparent_prefixes, 0) {
        return RewriteOutcome::AmbiguousShell;
    }
    if opaque_wrapper_requires_ask(cmd, transparent_prefixes, 0) {
        return RewriteOutcome::PolicyAsk;
    }
    match rewrite_command_impl(cmd, excluded, transparent_prefixes) {
        Some(command) if !rewritten_path_resolves_rtk(&command, transparent_prefixes, 0) => {
            RewriteOutcome::PolicyAsk
        }
        Some(_) if byte_fidelity => RewriteOutcome::ByteFidelityProxy,
        Some(command) => RewriteOutcome::Rewritten(command),
        None => RewriteOutcome::NoEquivalent,
    }
}

fn rewritten_path_resolves_rtk(
    command: &str,
    transparent_prefixes: &[String],
    depth: usize,
) -> bool {
    if depth >= MAX_PREFIX_DEPTH {
        return false;
    }
    split_on_operators(command, false)
        .into_iter()
        .all(|segment| rewritten_segment_path_resolves_rtk(segment, transparent_prefixes, depth))
}

fn rewritten_segment_path_resolves_rtk(
    segment: &str,
    transparent_prefixes: &[String],
    depth: usize,
) -> bool {
    let trimmed = segment.trim();
    let (environment, command) = strip_disabled_prefix(trimmed);
    if path_override_resolves_rtk(environment) == Some(false) {
        return false;
    }
    if command != trimmed {
        return rewritten_segment_path_resolves_rtk(command, transparent_prefixes, depth + 1);
    }
    if let Some((_, child)) = execution_prefix(command) {
        return rewritten_segment_path_resolves_rtk(child, transparent_prefixes, depth + 1);
    }
    for prefix in BUILTIN_TRANSPARENT_PREFIXES {
        if let Some(child) = strip_word_prefix(command, prefix) {
            return rewritten_segment_path_resolves_rtk(child, transparent_prefixes, depth + 1);
        }
    }
    for prefix in transparent_prefixes {
        if let Some(child) = strip_word_prefix(command, prefix) {
            return rewritten_segment_path_resolves_rtk(child, transparent_prefixes, depth + 1);
        }
    }
    match parse_shell_command_wrapper(command) {
        ShellWrapperParse::Parsed(payload) => {
            rewritten_path_resolves_rtk(&payload.command, transparent_prefixes, depth + 1)
        }
        ShellWrapperParse::Ambiguous => false,
        ShellWrapperParse::NotWrapper => true,
    }
}

fn path_override_resolves_rtk(environment: &str) -> Option<bool> {
    let path = shell_split(environment)
        .into_iter()
        .rev()
        .find_map(|word| word.strip_prefix("PATH=").map(str::to_owned))?;
    let managed = std::env::current_exe()
        .ok()
        .and_then(|executable| std::fs::canonicalize(executable).ok());
    Some(managed.is_some_and(|managed| {
        std::env::split_paths(&path).any(|directory| {
            let candidate = directory.join(format!("rtk{}", std::env::consts::EXE_SUFFIX));
            executable_candidate(&candidate)
                && std::fs::canonicalize(candidate).is_ok_and(|candidate| candidate == managed)
        })
    }))
}

#[cfg(test)]
pub fn rewrite_command(
    cmd: &str,
    excluded: &[String],
    transparent_prefixes: &[String],
) -> Option<String> {
    match rewrite_command_outcome(cmd, excluded, transparent_prefixes) {
        RewriteOutcome::Rewritten(command) => Some(command),
        RewriteOutcome::ByteFidelityProxy
        | RewriteOutcome::NoEquivalent
        | RewriteOutcome::AmbiguousShell
        | RewriteOutcome::PolicyAsk => None,
    }
}

fn rewrite_command_impl(
    cmd: &str,
    excluded: &[String],
    transparent_prefixes: &[String],
) -> Option<String> {
    // Нормализуем переносы строк `\<NL>` / `\<CRLF>` с учётом кавычек и экранирования bash.
    let normalized = collapse_line_continuations(cmd);
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return None;
    }

    if has_heredoc(trimmed) || trimmed.contains("$((") {
        return None;
    }

    // A redirected stdout is data, not agent context. Filtering it would persist
    // truncation markers and summaries in place of the command's exact output.
    if has_stdout_file_redirect(trimmed) {
        return None;
    }

    let compiled = compile_exclude_patterns(excluded);
    let normalized_prefixes = normalize_transparent_prefixes(transparent_prefixes);

    if trimmed.contains('\n') {
        return rewrite_multiline_block(trimmed, &compiled, &normalized_prefixes);
    }

    rewrite_single(trimmed, &compiled, &normalized_prefixes)
}

/// Проверяет, содержит ли команда заквотированный токен покрываемой команды
/// (например `'git' status`, `"rg" pattern`, `g'i't status`), не реагируя на
/// обычные аргументы в кавычках (`rg -n "foo bar"`, `sed -n '1,120p' file.rs`).
fn has_quoted_covered_command(command: &str) -> bool {
    for segment in split_on_operators(command, false) {
        let trimmed = segment.trim();
        let (_, rest) = strip_disabled_prefix(trimmed);
        let spans = shell_word_spans(rest);
        let Some(first_span) = spans.first() else {
            continue;
        };
        let raw_word = &rest[first_span.clone()];
        if !raw_word.contains(['\'', '"']) {
            continue;
        }
        // Снимаем кавычки с токена команды и проверяем, является ли он покрываемой командой.
        let unquoted_program = shell_split(raw_word).into_iter().next().unwrap_or_default();
        if unquoted_program.is_empty() {
            continue;
        }
        let tail = &rest[first_span.end..];
        let unquoted_cmd = format!("{unquoted_program}{tail}");
        if has_existing_route(&unquoted_cmd)
            || unquoted_cmd.starts_with("head ")
            || unquoted_cmd.starts_with("tail ")
            || unquoted_cmd.starts_with("sed -n ")
            || unquoted_cmd.starts_with("nl -ba ")
            || matches!(unquoted_program.as_str(), "cat" | "grep" | "rg" | "git")
        {
            return true;
        }
    }
    false
}

/// Проверяет, является ли сегмент безопасным shell-префиксом (`export K=V`, `cd <dir>`, `umask N`),
/// не меняющим семантику фильтрации следующей команды и не содержащим редиректов/подстановок.
fn is_safe_shell_prefix_segment(segment: &str) -> bool {
    let trimmed = segment.trim();
    if trimmed.is_empty() || crate::discover::lexer::contains_unattestable_construct(trimmed) {
        return false;
    }
    let tokens = tokenize(trimmed);
    if tokens.iter().any(|token| {
        matches!(
            token.kind,
            TokenKind::Operator | TokenKind::Pipe(_) | TokenKind::Redirect
        )
    }) {
        return false;
    }
    let words = shell_split(trimmed);
    let word_refs: Vec<&str> = words.iter().map(String::as_str).collect();
    let Some(&program) = word_refs.first() else {
        return false;
    };
    match program {
        "export" => {
            if word_refs.len() < 2 {
                return false;
            }
            word_refs[1..].iter().all(|arg| {
                // Запрещаем флаги `-f`/`-p`, невалидные идентификаторы и критичные переменные среды.
                if arg.starts_with('-') {
                    return false;
                }
                let name = arg.split_once('=').map_or(*arg, |(n, _)| n);
                let valid_ident = name
                    .as_bytes()
                    .first()
                    .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
                    && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
                if !valid_ident {
                    return false;
                }
                !matches!(name, "PATH" | "BASH_ENV" | "ENV" | "CDPATH" | "IFS")
                    && !name.starts_with("RTK_")
                    && !name.starts_with("HZR_")
                    && !name.starts_with("LD_")
                    && !name.starts_with("DYLD_")
            })
        }
        "cd" => {
            // Разрешаем `cd`, `cd <dir>`, `cd -L/-P/-- <dir>`; запрещаем `cd -` (печатает путь).
            match word_refs.as_slice() {
                ["cd"] => true,
                ["cd", dir] => *dir != "-",
                ["cd", flag, dir] => matches!(*flag, "-L" | "-P" | "--") && *dir != "-",
                _ => false,
            }
        }
        "umask" => {
            // Только явная установка маски (например `umask 022`), но не вывод текущей маски.
            matches!(word_refs.as_slice(), ["umask", mode] if !mode.starts_with('-'))
        }
        _ => false,
    }
}

/// Отделяет ведущую цепочку безопасных shell-префиксов (`export K=V &&`, `cd <dir> &&`,
/// `umask N &&`, а также разделители `;`), возвращая `(prefix_with_op, rest)`.
fn split_safe_shell_prefix(cmd: &str) -> Option<(&str, &str)> {
    let tokens = tokenize(cmd);
    let mut seg_start = 0usize;
    let mut split_at: Option<usize> = None;

    for tok in &tokens {
        match tok.kind {
            TokenKind::Operator if matches!(tok.value.as_str(), "&&" | ";") => {
                let segment = cmd[seg_start..tok.offset].trim();
                if is_safe_shell_prefix_segment(segment) {
                    let after_op = tok.offset + tok.value.len();
                    let next_start = after_op
                        + cmd[after_op..]
                            .find(|ch: char| !ch.is_whitespace())
                            .unwrap_or(0);
                    split_at = Some(next_start);
                    seg_start = next_start;
                } else {
                    break;
                }
            }
            TokenKind::Operator | TokenKind::Pipe(_) => break,
            TokenKind::Shellism if tok.value == "&" => break,
            _ => {}
        }
    }

    let boundary = split_at?;
    let rest = cmd[boundary..].trim();
    if rest.is_empty() {
        return None;
    }
    Some((&cmd[..boundary], rest))
}

fn rewrite_single(
    trimmed: &str,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
) -> Option<String> {
    // Simple (non-compound) already-RTK command — return as-is.
    // For compound commands that start with "rtk" (e.g. "rtk git add . && cargo test"),
    // fall through to rewrite_compound so the remaining segments get rewritten.
    let has_compound = trimmed.contains("&&")
        || trimmed.contains("||")
        || trimmed.contains(';')
        || trimmed.contains('|')
        || trimmed.contains(" & ");
    if !has_compound && (trimmed.starts_with("rtk ") || trimmed == "rtk") {
        return Some(trimmed.to_string());
    }

    // Прозрачно разворачиваем ведущие безопасные shell-префиксы (`export K=V &&`, `cd <dir> &&`,
    // `umask N &&`), чтобы вложенные пайплайны и покрытые команды (`cd dir && cat f | head -20`)
    // также попадали под фильтры.
    if let Some((prefix, rest)) = split_safe_shell_prefix(trimmed) {
        if let Some(rewritten_rest) = rewrite_single(rest, excluded, transparent_prefixes) {
            if rewritten_rest != rest {
                return Some(format!("{prefix}{rewritten_rest}"));
            }
        }
    }

    rewrite_bounded_read_pipeline(trimmed)
        .or_else(|| rewrite_compound(trimmed, excluded, transparent_prefixes))
}

const BLOCK_KEYWORDS: &[&str] = &[
    "for", "while", "until", "if", "then", "else", "elif", "fi", "do", "done", "case", "esac",
    "select", "function", "coproc", "{", "}", "(", ")",
];

/// Shared quote-state byte walker for every line scanner below. Yields
/// `(offset, byte, in_single_before, in_double_before)`, skipping backslash
/// escape pairs outside single quotes and toggling quote state — the same model
/// the lexer applies. Four hand-rolled copies of this walk had already drifted
/// apart before it was extracted.
struct QuoteScan<'a> {
    bytes: &'a [u8],
    i: usize,
    in_single: bool,
    in_double: bool,
}

impl<'a> QuoteScan<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            i: 0,
            in_single: false,
            in_double: false,
        }
    }

    fn balanced(&self) -> bool {
        !self.in_single && !self.in_double
    }
}

impl Iterator for QuoteScan<'_> {
    type Item = (usize, u8, bool, bool);

    fn next(&mut self) -> Option<Self::Item> {
        while self.i < self.bytes.len() {
            let i = self.i;
            let b = self.bytes[i];
            if b == b'\\' && !self.in_single {
                self.i += 2;
                continue;
            }
            let item = (i, b, self.in_single, self.in_double);
            match b {
                b'\'' if !self.in_double => self.in_single = !self.in_single,
                b'"' if !self.in_single => self.in_double = !self.in_double,
                _ => {}
            }
            self.i += 1;
            return Some(item);
        }
        None
    }
}

fn comment_start(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    // `#` starts a comment at any word start, including after an operator byte —
    // but not after `{`, because `${#var}` is an expansion, not a comment.
    QuoteScan::new(line).find_map(|(i, b, in_single, in_double)| {
        (b == b'#'
            && !in_single
            && !in_double
            && (i == 0
                || bytes[i - 1].is_ascii_whitespace()
                || matches!(bytes[i - 1], b'|' | b'&' | b';' | b'(' | b')')))
        .then_some(i)
    })
}

fn line_has_unbalanced_grouping(code: &str) -> bool {
    let mut paren = 0i32;
    let mut brace = 0i32;
    for (_, b, in_single, in_double) in QuoteScan::new(code) {
        if in_single || in_double {
            continue;
        }
        match b {
            b'(' => paren += 1,
            b')' => paren -= 1,
            b'{' => brace += 1,
            b'}' => brace -= 1,
            _ => {}
        }
        if paren < 0 || brace < 0 {
            return true;
        }
    }
    paren != 0 || brace != 0
}

/// Unquoted `[[` / `]]` *words* that do not balance within the line. Bash lets a
/// conditional expression span lines (`[[ -f a &&` / `-f b ]]`), so the lines
/// around one are not independent commands and the block must pass through
/// whole — otherwise the first half is rewritten into a command that cannot
/// parse.
fn line_has_unbalanced_test_brackets(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut depth = 0i32;
    for (i, b, in_single, in_double) in QuoteScan::new(code) {
        if in_single || in_double || !matches!(b, b'[' | b']') {
            continue;
        }
        let word_start = i == 0 || bytes[i - 1].is_ascii_whitespace();
        let word_end = bytes.get(i + 2).is_none_or(|c| c.is_ascii_whitespace());
        if bytes.get(i + 1) == Some(&b) && word_start && word_end {
            depth += if b == b'[' { 1 } else { -1 };
            if depth < 0 {
                return true;
            }
        }
    }
    depth != 0
}

// Only `\'` inside `$'…'` diverges: bash keeps the string open, the lexer closes
// it — an extra split point the newline-count check cannot see.
pub(crate) fn ansi_c_quote_defeats_lexer(cmd: &str) -> bool {
    // 1.1.0 (US-003): the gate consults it too
    let bytes = cmd.as_bytes();
    let mut ansi_span = false;
    let mut backslash_run = 0u32;
    for (i, b, in_single, in_double) in QuoteScan::new(cmd) {
        if b == b'\'' && !in_double {
            if !in_single {
                ansi_span = i > 0 && bytes[i - 1] == b'$';
                backslash_run = 0;
            } else if ansi_span && backslash_run % 2 == 1 {
                return true;
            }
        } else if in_single {
            if b == b'\\' {
                backslash_run += 1;
            } else {
                backslash_run = 0;
            }
        }
    }
    false
}

fn quotes_balanced(cmd: &str) -> bool {
    let mut scan = QuoteScan::new(cmd);
    scan.by_ref().for_each(drop);
    scan.balanced()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineRole {
    Passive,
    Independent,
    ContinuesNext,
    Unsafe,
}

fn classify_line(line: &str) -> LineRole {
    if line.is_empty() || line.starts_with('#') {
        return LineRole::Passive;
    }
    let comment = comment_start(line);
    let code = comment.map_or(line, |i| line[..i].trim_end());
    let first = code.split_whitespace().next().unwrap_or("");
    if BLOCK_KEYWORDS.contains(&first) {
        return LineRole::Unsafe;
    }
    const CONTINUATION_OPS: [&str; 4] = ["&&", "||", "|&", "|"];
    if CONTINUATION_OPS.iter().any(|op| code.starts_with(op))
        || code.starts_with("((")
        || code.ends_with("))")
        || line_has_unbalanced_grouping(code)
        || line_has_unbalanced_test_brackets(code)
    {
        return LineRole::Unsafe;
    }
    if CONTINUATION_OPS.iter().any(|op| code.ends_with(op)) {
        return if comment.is_some() {
            LineRole::Unsafe
        } else {
            LineRole::ContinuesNext
        };
    }
    LineRole::Independent
}

fn rewrite_multiline_block(
    cmd: &str,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
) -> Option<String> {
    let newline_offsets: Vec<usize> = tokenize_with_newlines(cmd)
        .iter()
        .filter(|token| token.kind == TokenKind::Operator && token.value == "\n")
        .map(|token| token.offset)
        .collect();

    if ansi_c_quote_defeats_lexer(cmd) {
        return None;
    }
    // The lexer emits a newline token for each `\n` and for the `\r` of a CRLF
    // pair (CRLF = two tokens), but not for a lone `\r`, which is not a
    // separator. Count exactly that set, so the parity check flags only newlines
    // the lexer swallowed via quote state — never a bare CR.
    let bytes = cmd.as_bytes();
    let raw_breaks = bytes
        .iter()
        .enumerate()
        .filter(|&(i, &b)| b == b'\n' || (b == b'\r' && bytes.get(i + 1) == Some(&b'\n')))
        .count();
    if raw_breaks != newline_offsets.len() {
        if newline_offsets.is_empty() && quotes_balanced(cmd) {
            return rewrite_single(cmd, excluded, transparent_prefixes);
        }
        return None;
    }

    let mut segments = Vec::with_capacity(newline_offsets.len() + 1);
    let mut start = 0;
    for &offset in &newline_offsets {
        segments.push((start, &cmd[start..offset]));
        start = offset + 1;
    }
    segments.push((start, &cmd[start..]));

    let roles: Vec<LineRole> = segments
        .iter()
        .map(|(_, segment)| classify_line(segment.trim()))
        .collect();
    if roles.contains(&LineRole::Unsafe) {
        return None;
    }

    let mut any_changed = false;
    let mut result = String::with_capacity(cmd.len() + 32);
    let mut i = 0;
    while i < segments.len() {
        if i > 0 {
            let offset = newline_offsets[i - 1];
            result.push_str(&cmd[offset..offset + 1]);
        }
        let (segment_offset, segment) = segments[i];
        if roles[i] == LineRole::Passive {
            result.push_str(segment);
            i += 1;
            continue;
        }

        let mut end = i;
        while roles[end] == LineRole::ContinuesNext {
            let mut next = end + 1;
            while next < segments.len() && segments[next].1.trim().is_empty() {
                next += 1;
            }
            if next >= segments.len() {
                break;
            }
            if roles[next] == LineRole::Passive {
                return None;
            }
            end = next;
        }

        let unit = if end == i {
            segment
        } else {
            let (last_offset, last_segment) = segments[end];
            &cmd[segment_offset..last_offset + last_segment.len()]
        };
        let line = unit.trim();
        match rewrite_single(line, excluded, transparent_prefixes) {
            Some(rewritten) if rewritten != line => {
                any_changed = true;
                let indent = &segment[..segment.len() - segment.trim_start().len()];
                result.push_str(indent);
                result.push_str(&rewritten);
            }
            _ => result.push_str(unit),
        }
        i = end + 1;
    }

    any_changed.then_some(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PipelineAnalysis {
    end_offset: usize,
    next_clause_offset: Option<usize>,
    final_stage_start: Option<usize>,
    all_consumers_safe: bool,
}

const SAFE_PIPE_CONSUMERS: &[&str] = &["head", "tail", "cat"];

fn rewrite_bounded_read_pipeline(command: &str) -> Option<String> {
    let tokens = tokenize(command);
    let pipes: Vec<_> = tokens
        .iter()
        .filter(|token| matches!(token.kind, TokenKind::Pipe(PipeKind::Stdout)))
        .collect();
    if pipes.len() != 1
        || tokens.iter().any(|token| {
            matches!(token.kind, TokenKind::Operator | TokenKind::Redirect)
                || matches!(token.kind, TokenKind::Pipe(PipeKind::StdoutAndStderr))
        })
    {
        return None;
    }

    let pipe = pipes[0];
    let producer = command[..pipe.offset].trim();
    let consumer = command[pipe.offset + pipe.value.len()..].trim();
    let producer_normalized = strip_absolute_path(producer);
    let producer_words = shell_split(&producer_normalized);
    if producer_words.len() != 2 || producer_words[0] != "cat" || producer_words[1] == "-" {
        return None;
    }
    // 0.10.0: the file is the second shell word, not the second token (`cat $U/a.rs`
    // tokenizes as `cat`, `$U`, `/a.rs`, which read the directory `$U`).
    let file = shell_word_spans(producer)
        .get(1)
        .map(|span| &producer[span.clone()])?;
    if !is_single_file_operand(file) {
        return None; // 0.11.0 (US-005)
    }

    let consumer_normalized = strip_absolute_path(consumer);
    let words = shell_split(&consumer_normalized);
    match words.as_slice() {
        [tool] if tool == "cat" => Some(format!("rtk read {file}")),
        // 0.11.0 (US-005): exact byte windows, not the `--max-lines` preview.
        [tool, flag] if tool == "head" => {
            parse_line_count(flag).map(|lines| format!("rtk read {file} --head-lines {lines}"))
        }
        [tool, flag, lines] if tool == "head" && (flag == "-n" || flag == "--lines") => {
            decimal_line_count(lines).map(|lines| format!("rtk read {file} --head-lines {lines}"))
        }
        [tool, flag] if tool == "tail" => {
            parse_line_count(flag).map(|lines| format!("rtk read {file} --tail-lines {lines}"))
        }
        [tool, flag, lines] if tool == "tail" && (flag == "-n" || flag == "--lines") => {
            decimal_line_count(lines).map(|lines| format!("rtk read {file} --tail-lines {lines}"))
        }
        _ => None,
    }
}

fn parse_line_count(flag: &str) -> Option<&str> {
    decimal_line_count(
        flag.strip_prefix("--lines=")
            .or_else(|| flag.strip_prefix('-'))?,
    )
}

fn decimal_line_count(value: &str) -> Option<&str> {
    (!value.is_empty() && value.chars().all(|character| character.is_ascii_digit()))
        .then_some(value)
}

fn is_safe_pipe_consumer(stage: &str) -> bool {
    stage
        .split_whitespace()
        .next()
        .is_some_and(|head| SAFE_PIPE_CONSUMERS.contains(&head))
}

fn analyze_pipeline(
    cmd: &str,
    tokens: &[ParsedToken],
    segment_start: usize,
    first_pipe_offset: usize,
) -> PipelineAnalysis {
    let next_clause_offset = tokens
        .iter()
        .find(|token| {
            token.offset > first_pipe_offset
                && (token.kind == TokenKind::Operator
                    || (token.kind == TokenKind::Shellism && token.value == "&"))
        })
        .map(|token| token.offset);
    let end_offset = next_clause_offset.unwrap_or(cmd.len());
    let mut stage_start = segment_start;
    let mut final_stage_start = None;
    let mut has_supported_structure = true;
    let mut consumers_all_safe = true;

    for token in tokens {
        if token.offset >= end_offset {
            break;
        }
        if token.offset < first_pipe_offset {
            continue;
        }
        if token.kind == TokenKind::Redirect {
            consumers_all_safe = false;
            continue;
        }
        let TokenKind::Pipe(kind) = token.kind else {
            continue;
        };
        if cmd[stage_start..token.offset].trim().is_empty() || kind == PipeKind::StdoutAndStderr {
            has_supported_structure = false;
        }
        if token.offset > first_pipe_offset
            && !is_safe_pipe_consumer(cmd[stage_start..token.offset].trim())
        {
            consumers_all_safe = false;
        }
        stage_start = token.offset + token.value.len();
        final_stage_start = Some(stage_start);
    }

    if cmd[stage_start..end_offset].trim().is_empty() {
        has_supported_structure = false;
    } else if !is_safe_pipe_consumer(cmd[stage_start..end_offset].trim()) {
        consumers_all_safe = false;
    }

    PipelineAnalysis {
        end_offset,
        next_clause_offset,
        final_stage_start: has_supported_structure
            .then_some(final_stage_start)
            .flatten(),
        all_consumers_safe: has_supported_structure && consumers_all_safe,
    }
}

fn rewrite_pipeline_final_stage(
    cmd: &str,
    segment_start: usize,
    analysis: PipelineAnalysis,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
) -> Option<String> {
    let final_stage_start = analysis.final_stage_start?;
    let final_stage = cmd[final_stage_start..analysis.end_offset].trim();
    rewrite_segment_inner(
        final_stage,
        excluded,
        transparent_prefixes,
        RewriteContext::PipelineFinal,
        0,
    )
    .filter(|rewritten| rewritten != final_stage)
    .map(|rewritten| {
        // 1.1.0 (US-008, upstream 05e7f801): the producer and the gaps around `|` are copied.
        format!(
            "{}{}",
            &cmd[segment_start..final_stage_start],
            splice(cmd, final_stage_start, analysis.end_offset, &rewritten)
        )
    })
}

fn rewrite_pipeline_producer(
    cmd: &str,
    segment_start: usize,
    first_pipe_offset: usize,
    analysis: PipelineAnalysis,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
) -> Option<String> {
    if !analysis.all_consumers_safe {
        return None;
    }
    let producer = cmd[segment_start..first_pipe_offset].trim();
    // Для строчных окон (`| head`, `| tail`, `| cat`) переписываем покрытые read-only команды
    // (`rg`, `grep`, `find`, `ls`, `git ...`), оставляя нативными лишь команды, чей итог
    // критически зависит от колоночной/итоговой строки (`wc`, `tree`, `du`).
    let stripped = ENV_PREFIX.replace(producer, "");
    let program = shell_split(stripped.trim())
        .first()
        .map(|word| executable_name(word).to_string())
        .unwrap_or_default();
    if matches!(program.as_str(), "tree" | "wc" | "du") {
        return None;
    }
    rewrite_segment_inner(
        producer,
        excluded,
        transparent_prefixes,
        RewriteContext::PipelineProducer,
        0,
    )
    .filter(|rewritten| rewritten != producer)
    .map(|rewritten| {
        // 1.1.0 (US-008): the producer's gaps and everything from `|` on are copied.
        format!(
            "{}{}",
            splice(cmd, segment_start, first_pipe_offset, &rewritten),
            &cmd[first_pipe_offset..analysis.end_offset]
        )
    })
}

/// 1.1.0 (US-008, upstream 05e7f801): `cmd[start..end]` with its trimmed text replaced by
/// `rewritten` and its own leading and trailing whitespace kept byte for byte.
fn splice(cmd: &str, start: usize, end: usize, rewritten: &str) -> String {
    let region = &cmd[start..end];
    let lead = region.len() - region.trim_start().len();
    let body_end = region.trim_end().len().max(lead);
    format!("{}{}{}", &region[..lead], rewritten, &region[body_end..])
}

fn rewrite_compound(
    cmd: &str,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
) -> Option<String> {
    let tokens = tokenize(cmd);
    let has_pipe = tokens
        .iter()
        .any(|token| matches!(token.kind, TokenKind::Pipe(_)));
    let has_opaque_grouping = tokens.iter().any(|token| {
        token.kind == TokenKind::Shellism && matches!(token.value.as_str(), "(" | ")" | "{" | "}")
    });
    if has_pipe && has_opaque_grouping {
        return None;
    }

    let mut result = String::with_capacity(cmd.len() + 32);
    let mut any_changed = false;
    let mut seg_start = 0;

    for tok in &tokens {
        if tok.offset < seg_start {
            continue;
        }
        match tok.kind {
            TokenKind::Operator => {
                // 1.1.0 (US-008, upstream 05e7f801 + 5e92ea47): a segment is emitted as its own
                // whitespace around its rewrite, and the operator is copied from the source. The
                // emitter used to rebuild ` && ` and `; `, so `;;` came back as `; ;`.
                let seg = cmd[seg_start..tok.offset].trim();
                let rewritten = rewrite_segment(seg, excluded, transparent_prefixes)
                    .unwrap_or_else(|| seg.to_string());
                any_changed |= rewritten != seg;
                result.push_str(&splice(cmd, seg_start, tok.offset, &rewritten));
                result.push_str(&tok.value);
                seg_start = tok.offset + tok.value.len();
            }
            TokenKind::Pipe(_) => {
                let analysis = analyze_pipeline(cmd, &tokens, seg_start, tok.offset);
                let pipeline = cmd[seg_start..analysis.end_offset].trim();
                let rewritten = rewrite_pipeline_final_stage(
                    cmd,
                    seg_start,
                    analysis,
                    excluded,
                    transparent_prefixes,
                )
                .or_else(|| {
                    rewrite_pipeline_producer(
                        cmd,
                        seg_start,
                        tok.offset,
                        analysis,
                        excluded,
                        transparent_prefixes,
                    )
                });
                if let Some(rewritten) = rewritten {
                    any_changed = true;
                    result.push_str(&rewritten); // 1.1.0 (US-008): gaps already copied
                } else {
                    let _ = pipeline;
                    result.push_str(&cmd[seg_start..analysis.end_offset]); // 1.1.0 (US-008)
                }
                match analysis.next_clause_offset {
                    Some(next) => {
                        seg_start = next;
                        continue;
                    }
                    None => return any_changed.then_some(result),
                }
            }
            TokenKind::Shellism if tok.value == "&" => {
                let seg = cmd[seg_start..tok.offset].trim();
                let rewritten = rewrite_segment(seg, excluded, transparent_prefixes)
                    .unwrap_or_else(|| seg.to_string());
                any_changed |= rewritten != seg;
                result.push_str(&splice(cmd, seg_start, tok.offset, &rewritten)); // 1.1.0 (US-008)
                result.push_str(&tok.value); // 1.1.0 (US-008)
                seg_start = tok.offset + tok.value.len();
            }
            _ => {}
        }
    }

    let seg = cmd[seg_start..].trim();
    let rewritten =
        rewrite_segment(seg, excluded, transparent_prefixes).unwrap_or_else(|| seg.to_string());
    any_changed |= rewritten != seg;
    result.push_str(&splice(cmd, seg_start, cmd.len(), &rewritten)); // 1.1.0 (US-008)
    any_changed.then_some(result)
}

/// Whether a shell word is certainly one file operand after expansion: not an
/// option, no glob or brace that could expand into several words, no comment.
/// A fully quoted literal qualifies; `$NAME`/`${NAME}` is kept because 0.10.0
/// made `$U/a.rs` rewrite correctly. Anything uncertain stays with the native
/// binary. (0.11.0, US-005, upstream ed8480f `is_single_file_operand`)
fn is_single_file_operand(word: &str) -> bool {
    if word.is_empty() || word.starts_with('-') || word.starts_with('#') {
        return false;
    }
    let quoted_literal = |q: char| {
        word.len() >= 2
            && word.starts_with(q)
            && word.ends_with(q)
            && !word[1..word.len() - 1].contains(q)
    };
    if quoted_literal('\'') {
        return true;
    }
    if quoted_literal('"') {
        // Expansion inside double quotes never splits the word; only an escape
        // could hide a closing quote.
        return !word[1..word.len() - 1].contains('\\');
    }
    let bytes = word.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        if c == '$' {
            // `$NAME` or `${NAME}`: one word unless its value holds spaces.
            if bytes.get(i + 1) == Some(&b'{') {
                let Some(close) = word[i..].find('}') else {
                    return false;
                };
                let name = &word[i + 2..i + close];
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return false;
                }
                i += close + 1;
                continue;
            }
            i += 1;
            continue;
        }
        if !(c.is_alphanumeric()
            || matches!(c, '.' | '_' | '/' | '-' | '~' | '+' | '@' | ':' | ',' | '=')
            || !c.is_ascii())
        {
            return false;
        }
        i += 1;
    }
    true
}

/// `head`/`tail` → an exact byte window of one file. (0.11.0, US-005)
///
/// `head` without a count means ten lines, like the native command — it used to
/// fall through to the generic rule and read the whole file. `tail -f`, `-c`,
/// `+N` and every other shape are not matched and stay native.
fn rewrite_head_tail(words: &[String], path: Option<&str>) -> Option<String> {
    let (tool, rest) = words.split_first()?;
    let window = match tool.as_str() {
        "head" => "--head-lines",
        "tail" => "--tail-lines",
        _ => return None,
    };
    let (lines, file) = match rest {
        [file] => ("10", file),
        [flag, file] => {
            let count = flag
                .strip_prefix("--lines=")
                .or_else(|| flag.strip_prefix("-n"))
                .or_else(|| flag.strip_prefix('-'))?;
            (decimal_line_count(count)?, file)
        }
        [flag, count, file] if flag == "-n" || flag == "--lines" => {
            (decimal_line_count(count)?, file)
        }
        _ => return None,
    };
    let operand = path.unwrap_or(file);
    is_single_file_operand(operand).then(|| format!("rtk read {operand} {window} {lines}"))
}

fn rewrite_line_range(cmd: &str) -> Option<String> {
    let tokens = tokenize(cmd);
    // 0.11.0 (US-005): head/tail accept plain words and `$NAME` expansions only;
    // the operand gate in rewrite_head_tail decides the rest.
    if cmd.starts_with("head") || cmd.starts_with("tail") {
        let plain = tokens.iter().all(|token| {
            token.kind == TokenKind::Arg
                || (token.kind == TokenKind::Shellism
                    && token.value.starts_with('$')
                    && !token.value.starts_with("$("))
        });
        if !plain {
            return None;
        }
        let words = shell_split(cmd);
        let path = shell_word_spans(cmd).last().map(|span| &cmd[span.clone()]);
        return rewrite_head_tail(&words, path);
    }
    if tokens.iter().all(|token| token.kind == TokenKind::Arg) {
        let words = shell_split(cmd);
        // 0.10.0: the path is the last shell WORD; `$U/a.rs` is two tokens and the last
        // token alone (`/a.rs`) named a different file.
        let path = shell_word_spans(cmd).last().map(|span| &cmd[span.clone()]);
        match words.as_slice() {
            [tool, flag, span, file] if tool == "sed" && flag == "-n" => {
                if let Some((from, to)) = parse_sed_read_span(span) {
                    return Some(format!(
                        "rtk read {} --from {} --to {}",
                        path.unwrap_or(file),
                        from,
                        to
                    ));
                }
            }
            [tool, flag, file] if tool == "nl" && flag == "-ba" => {
                return Some(format!("rtk read {} -n", path.unwrap_or(file)));
            }
            _ => {}
        }
    }
    // 0.11.0 (US-005): the regex fallbacks matched any `\S+` operand (`--help`,
    // globs, `#`) and are gone. A command whose tokens are not all plain words
    // is not a single-file head/tail, so it stays native.
    None
}

fn parse_sed_read_span(value: &str) -> Option<(&str, &str)> {
    let value = value.strip_suffix('p')?;
    let (from, to) = value.split_once(',')?;
    let from_line = from.parse::<u64>().ok()?;
    let to_line = to.parse::<u64>().ok()?;
    (from_line > 0 && from_line <= to_line).then_some((from, to))
}

/// Built-in wrappers stripped before routing and restored after rewriting.
pub(crate) const BUILTIN_TRANSPARENT_PREFIXES: &[&str] = &[
    // 1.1.0 (US-001): read by the permission gate
    "uv run",
    "noglob",
    "command",
    "builtin",
    "exec",
    "nocorrect",
];

const MAX_PREFIX_DEPTH: usize = 10;
const MAX_SHELL_WRAPPER_DEPTH: usize = 3;

fn executable_name(program: &str) -> &str {
    let path = Path::new(program);
    if path.is_absolute() {
        let basename = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(program);
        if absolute_matches_path_executable(program, basename) {
            return basename;
        }
    }
    program
}

pub(crate) fn execution_prefix(command: &str) -> Option<(&str, &str)> {
    // 1.1.0 (US-001): shared with the permission gate
    let args: Vec<_> = tokenize(command)
        .into_iter()
        .filter(|token| token.kind == TokenKind::Arg)
        .collect();
    let program = executable_name(&args.first()?.value);
    let mut index = 1;
    match program {
        "nice" => {
            while index < args.len() {
                match args[index].value.as_str() {
                    "--" => {
                        index += 1;
                        break;
                    }
                    "-n" | "--adjustment" => index += 2,
                    value if value.starts_with("--adjustment=") => index += 1,
                    value if value.starts_with('-') && value[1..].parse::<i32>().is_ok() => {
                        index += 1
                    }
                    _ => break,
                }
            }
        }
        "stdbuf" => {
            let mut saw_mode = false;
            while index < args.len() {
                let value = args[index].value.as_str();
                if value == "--" {
                    index += 1;
                    break;
                }
                if matches!(
                    value,
                    "-i" | "-o" | "-e" | "--input" | "--output" | "--error"
                ) {
                    saw_mode = true;
                    index += 2;
                } else if value.starts_with("--input=")
                    || value.starts_with("--output=")
                    || value.starts_with("--error=")
                    || (value.len() > 2
                        && matches!(value.as_bytes().get(1), Some(b'i' | b'o' | b'e')))
                {
                    saw_mode = true;
                    index += 1;
                } else {
                    break;
                }
            }
            if !saw_mode {
                return None;
            }
        }
        "time" => {
            while index < args.len() && matches!(args[index].value.as_str(), "-p" | "--") {
                index += 1;
            }
        }
        // 0.11.0 (US-011, upstream b17dda3): `timeout [opts] DURATION cmd`. Safe to
        // peel since the signal relay (US-007): on expiry timeout's SIGTERM reaches
        // rtk, rtk forwards it, prints what it captured, and dies by the signal, so
        // timeout still reports 124. An option it does not know stays native.
        "timeout" => {
            while index < args.len() {
                match args[index].value.as_str() {
                    "--" => {
                        index += 1;
                        break;
                    }
                    "-s" | "--signal" | "-k" | "--kill-after" => index += 2,
                    "--preserve-status" | "--foreground" | "-v" | "--verbose" => index += 1,
                    value
                        if value.starts_with("--signal=")
                            || value.starts_with("--kill-after=")
                            || (value.len() > 2
                                && (value.starts_with("-s") || value.starts_with("-k"))) =>
                    {
                        index += 1
                    }
                    value if value.starts_with('-') => return None,
                    _ => break,
                }
            }
            // The duration: digits with an optional fraction and unit.
            let duration = args.get(index)?.value.as_str();
            let number = duration.trim_end_matches(['s', 'm', 'h', 'd']);
            if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
                return None;
            }
            index += 1;
        }
        // 0.11.0 (US-011): `nohup cmd` — no options of its own.
        "nohup" => {
            if args.get(index).is_some_and(|a| a.value.starts_with('-')) {
                return None;
            }
        }
        _ => return None,
    }
    let child = args.get(index)?;
    let boundary = child.offset;
    Some((
        command[..boundary].trim_end(),
        command[boundary..].trim_start(),
    ))
}

enum ExcludePattern {
    Regex(Regex),
    Prefix(String),
}

fn compile_exclude_patterns(patterns: &[String]) -> Vec<ExcludePattern> {
    patterns
        .iter()
        .filter_map(|pattern| {
            let trimmed = pattern.trim();
            if trimmed.is_empty() || trimmed == "^" {
                eprintln!(
                    "rtk: warning: ignoring trivial exclude_commands pattern '{}'",
                    pattern
                );
                return None;
            }
            let anchored = if trimmed.starts_with('^') {
                trimmed.to_string()
            } else {
                format!(r"^{}($|\s)", regex::escape(trimmed))
            };
            Some(match Regex::new(&anchored) {
                Ok(re) => ExcludePattern::Regex(re),
                Err(e) => {
                    eprintln!(
                        "rtk: warning: invalid exclude_commands pattern '{}': {}",
                        pattern, e
                    );
                    ExcludePattern::Prefix(trimmed.to_string())
                }
            })
        })
        .collect()
}

pub(crate) fn normalize_transparent_prefixes(prefixes: &[String]) -> Vec<String> {
    // 1.1.0 (US-001)
    let mut normalized: Vec<String> = prefixes
        .iter()
        .map(|prefix| prefix.trim())
        .filter(|prefix| !prefix.is_empty())
        .map(str::to_string)
        .collect();

    // Match longer wrappers first so `docker exec mycontainer` wins over `docker`.
    normalized.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    normalized.dedup();
    normalized
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RewriteContext {
    Normal,
    PipelineFinal,
    PipelineProducer,
}

fn search_uses_pattern_file(cmd: &str) -> bool {
    shell_split(cmd)
        .into_iter()
        .skip(1)
        .take_while(|arg| arg != "--")
        .any(|arg| {
            arg == "--file"
                || arg.starts_with("--file=")
                || arg
                    .strip_prefix('-')
                    .filter(|flags| !flags.starts_with('-'))
                    .is_some_and(|flags| flags.contains('f'))
        })
}

fn pipeline_final_command_is_safe(rtk_cmd: &str, cmd: &str) -> bool {
    !matches!(rtk_cmd, "rtk grep" | "rtk rg") || !search_uses_pattern_file(cmd)
}

fn rule_pipeline_final_safe(rtk_cmd: &str) -> bool {
    matches!(rtk_cmd, "rtk grep" | "rtk rg")
}

fn rewrite_segment(
    seg: &str,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
) -> Option<String> {
    rewrite_segment_inner(
        seg,
        excluded,
        transparent_prefixes,
        RewriteContext::Normal,
        0,
    )
}

fn is_excluded(cmd: &str, excluded: &[ExcludePattern]) -> bool {
    excluded.iter().any(|pat| match pat {
        ExcludePattern::Regex(re) => re.is_match(cmd),
        ExcludePattern::Prefix(prefix) => cmd.starts_with(prefix.as_str()),
    })
}

fn rewrite_segment_inner(
    seg: &str,
    excluded: &[ExcludePattern],
    transparent_prefixes: &[String],
    context: RewriteContext,
    depth: usize,
) -> Option<String> {
    let trimmed = seg.trim();
    if trimmed.is_empty() {
        return None;
    }

    if depth >= MAX_PREFIX_DEPTH {
        return None;
    }

    // Never insert the engine into an elevation the user granted to one binary.
    // The command runs verbatim and is accounted as `e11_privileged_prefix`.
    if privilege_prefix(trimmed).is_some() {
        return None;
    }

    let (env_prefix, rest_after_env) = strip_disabled_prefix(trimmed);
    if !env_prefix.is_empty() {
        // #345: RTK_DISABLED=1 in env prefix → skip rewrite entirely
        // #508: warn on stderr so agents learn to stop overusing it
        if env_prefix.contains("RTK_DISABLED=") {
            crate::rtk_info!(
                "[rtk] RTK_DISABLED=1 detected — skipping filter for this command. \
                 Remove RTK_DISABLED=1 to restore token savings."
            );
            return None;
        }
        let rewritten = rewrite_segment_inner(
            rest_after_env,
            excluded,
            transparent_prefixes,
            context,
            depth + 1,
        )?;
        return Some(format!("{}{}", env_prefix, rewritten));
    }

    if let Some((prefix, rest)) = execution_prefix(trimmed) {
        let rewritten =
            rewrite_segment_inner(rest, excluded, transparent_prefixes, context, depth + 1)?;
        return Some(format!("{prefix} {rewritten}"));
    }

    for &prefix in BUILTIN_TRANSPARENT_PREFIXES {
        if let Some(rest) = strip_word_prefix(trimmed, prefix) {
            if rest.is_empty() {
                return None;
            }
            return rewrite_segment_inner(rest, excluded, transparent_prefixes, context, depth + 1)
                .map(|rewritten| format!("{} {}", prefix, rewritten));
        }
    }

    // User-configured wrapper prefixes (e.g. `docker exec mycontainer`). Same
    // strip-recurse-reprepend contract as the builtin list above.
    for prefix in transparent_prefixes {
        if let Some(rest) = strip_word_prefix(trimmed, prefix) {
            if rest.is_empty() {
                return None;
            }
            return rewrite_segment_inner(rest, excluded, transparent_prefixes, context, depth + 1)
                .map(|rewritten| format!("{} {}", prefix, rewritten));
        }
    }

    // Strip trailing stderr/stdout redirects before matching (#530)
    // e.g. "git status 2>&1" → match "git status", re-append " 2>&1"
    let (cmd_part, redirect_suffix) = strip_trailing_redirects(trimmed);

    match parse_shell_command_wrapper(cmd_part) {
        ShellWrapperParse::Parsed(payload) => {
            let rewritten = rewrite_single(&payload.command, excluded, transparent_prefixes)?;
            return Some(format!(
                "{}{}",
                payload.replace_in(cmd_part, &rewritten),
                redirect_suffix
            ));
        }
        ShellWrapperParse::Ambiguous => return None,
        ShellWrapperParse::NotWrapper => {}
    }

    // Already RTK — pass through unchanged
    if cmd_part.starts_with("rtk ") || cmd_part == "rtk" {
        return Some(trimmed.to_string());
    }

    let normalized_command = strip_absolute_path(cmd_part);
    let cmd_part = normalized_command.as_str();

    if let Some(rewritten) = rewrite_typed_gap(cmd_part) {
        return Some(format!("{rewritten}{redirect_suffix}"));
    }

    if context == RewriteContext::Normal
        && (cmd_part.starts_with("head ") // 0.11.0 (US-005): bare `head FILE` too
            || cmd_part.starts_with("tail ")
            || cmd_part.starts_with("sed -n ")
            || cmd_part.starts_with("nl -ba "))
    {
        // These four are routed before the generic rule table, which is where
        // the exclusion list is normally consulted — so `exclude_commands =
        // ["head"]` was silently ignored for exactly the commands it named.
        if is_excluded(cmd_part.trim(), excluded) {
            return None;
        }
        return rewrite_line_range(cmd_part).map(|r| format!("{}{}", r, redirect_suffix));
    }

    // Most cat flags (-v, -A, -e, -t, -s, -b, --show-all, etc.) have different
    // semantics than rtk read or no equivalent at all. Only `-n` (line numbers)
    // maps correctly to `rtk read -n`. Skip rewrite for any other flag.
    if let Some(cmd_args) = cmd_part.strip_prefix("cat ") {
        let args = cmd_args.trim_start();
        if args.starts_with('-') && !args.starts_with("-n ") && !args.starts_with("-n\t") {
            return None;
        }
        // 0.10.0: `rtk read` takes one file; `cat a b` used to become a command that
        // failed with "multiple files require --batch". Concatenation stays with cat.
        let operands = shell_word_spans(args)
            .into_iter()
            .filter(|span| &args[span.clone()] != "-n")
            .count();
        if operands != 1 {
            return None;
        }
    }

    // Use classify_command for correct ignore/prefix handling
    let rtk_equivalent = match classify_command(cmd_part) {
        Classification::Supported { rtk_equivalent, .. } => {
            let stripped = ENV_PREFIX.replace(cmd_part, "");
            let cmd_clean = stripped.trim();
            if is_excluded(cmd_clean, excluded) {
                return None;
            }
            rtk_equivalent
        }
        Classification::Unsupported { .. } => {
            if context == RewriteContext::PipelineFinal || crate::toml_filter::toml_disabled() {
                return None;
            }
            let normalized = strip_absolute_path(cmd_part.trim());
            if is_excluded(&normalized, excluded) {
                return None;
            }
            let base = normalized.split_whitespace().next().unwrap_or("");
            if crate::toml_filter::is_rtk_reserved_command(base) {
                return None;
            }
            if crate::toml_filter::command_matches_filter(&normalized) {
                return Some(format!("rtk {}{}", cmd_part, redirect_suffix));
            }
            return None;
        }
        Classification::Ignored => return None,
    };

    // Find the matching rule (rtk_cmd values are unique across all rules)
    let rule = RULES.iter().find(|r| r.rtk_cmd == rtk_equivalent)?;

    if context == RewriteContext::PipelineFinal
        && (!rule_pipeline_final_safe(rule.rtk_cmd)
            || !pipeline_final_command_is_safe(rule.rtk_cmd, cmd_part))
    {
        return None;
    }
    if context == RewriteContext::PipelineProducer && rule.rtk_cmd == "rtk read" {
        return None;
    }

    if let Some(parts) = parse_golangci_run_parts(cmd_part) {
        let rewritten = if parts.global_segment.is_empty() {
            format!("rtk golangci-lint {}", parts.run_segment)
        } else {
            format!(
                "rtk golangci-lint {} {}",
                parts.global_segment, parts.run_segment
            )
        };
        return Some(rewritten);
    }

    // #196: gh with --json/--jq/--template produces structured output that
    // rtk gh would corrupt — skip rewrite so the caller gets raw JSON.
    if rule.rtk_cmd == "rtk gh" {
        let args_lower = cmd_part.to_lowercase();
        // `--jq` / `--template` are the caller's own projection: always exact
        // passthrough. `--json` is routable only when the lossless repacker is
        // switched on, because packing emits a notation the caller did not ask
        // for; a redirect to a file is never routed, since a program will parse
        // that file.
        if args_lower.contains("--jq") || args_lower.contains("--template") {
            return None;
        }
        if args_lower.contains("--json")
            && (!crate::config::gh_pack_json() || cmd_part.contains('>'))
        {
            return None;
        }
    }

    // Try each rewrite prefix (longest first) with word-boundary check
    for &prefix in rule.rewrite_prefixes {
        if let Some(rest) = strip_word_prefix(cmd_part, prefix) {
            // 0.11.0 (US-009, upstream c7c1d96): `bunx tsc` / `bun x vitest` keep
            // the runner the caller named instead of lockfile detection or npx.
            let rtk_cmd = match rule.rtk_cmd.strip_prefix("rtk ") {
                Some(tool) if prefix.starts_with("bunx ") || prefix.starts_with("bun x ") => {
                    std::borrow::Cow::Owned(format!("rtk --js-runner bunx {tool}"))
                }
                _ => std::borrow::Cow::Borrowed(rule.rtk_cmd),
            };
            let rewritten = if rest.is_empty() {
                format!("{}{}", rtk_cmd, redirect_suffix)
            } else {
                format!("{} {}{}", rtk_cmd, rest, redirect_suffix)
            };
            return Some(rewritten);
        }
    }

    None
}

fn shell_wrapper_is_ambiguous(
    command: &str,
    transparent_prefixes: &[String],
    depth: usize,
) -> bool {
    split_on_operators(command, false)
        .into_iter()
        .any(|segment| shell_segment_is_ambiguous(segment, transparent_prefixes, depth))
}

fn opaque_wrapper_requires_ask(
    command: &str,
    transparent_prefixes: &[String],
    depth: usize,
) -> bool {
    if temp_log_requires_ask(command) {
        return true;
    }
    split_on_operators(command, false)
        .into_iter()
        .any(|segment| segment_requires_ask(segment, transparent_prefixes, depth))
}

fn segment_requires_ask(segment: &str, transparent_prefixes: &[String], depth: usize) -> bool {
    if depth >= MAX_PREFIX_DEPTH {
        return true;
    }
    let trimmed = segment.trim();
    let (_, command) = strip_disabled_prefix(trimmed);
    if command != trimmed {
        return segment_requires_ask(command, transparent_prefixes, depth + 1);
    }
    if let Some((_, child)) = execution_prefix(command) {
        return segment_requires_ask(child, transparent_prefixes, depth + 1);
    }
    for prefix in BUILTIN_TRANSPARENT_PREFIXES {
        if let Some(child) = strip_word_prefix(command, prefix) {
            return segment_requires_ask(child, transparent_prefixes, depth + 1);
        }
    }
    for prefix in transparent_prefixes {
        if let Some(child) = strip_word_prefix(command, prefix) {
            return segment_requires_ask(child, transparent_prefixes, depth + 1);
        }
    }
    if let ShellWrapperParse::Parsed(payload) = parse_shell_command_wrapper(command) {
        return opaque_wrapper_requires_ask(&payload.command, transparent_prefixes, depth + 1);
    }

    typed_gap_requires_ask(command)
}

fn rewrite_typed_gap(command: &str) -> Option<String> {
    rewrite_sqlite_select(command)
        .or_else(|| rewrite_tar_listing(command))
        .or_else(|| rewrite_remote_docker_logs(command))
}

fn typed_gap_requires_ask(command: &str) -> bool {
    let words = shell_split(command);
    let Some(program) = words.first().map(|word| executable_name(word)) else {
        return false;
    };
    match program {
        "sqlite3" => rewrite_sqlite_select(command).is_none(),
        "tar" => rewrite_tar_listing(command).is_none(),
        "ssh" if looks_like_remote_logs(&words) => rewrite_remote_docker_logs(command).is_none(),
        _ => false,
    }
}

fn looks_like_remote_logs(words: &[String]) -> bool {
    words.windows(2).any(|pair| pair == ["docker", "logs"])
        || words.iter().skip(1).any(|word| {
            let mut remote = word.split_ascii_whitespace();
            remote.next() == Some("docker") && remote.next() == Some("logs")
        })
}

fn rewrite_sqlite_select(command: &str) -> Option<String> {
    let words = shell_split(command);
    if words
        .first()
        .is_none_or(|word| executable_name(word) != "sqlite3")
    {
        return None;
    }
    let database_index = if words.get(1).is_some_and(|word| word == "-readonly") {
        2
    } else {
        1
    };
    if words.len() != database_index + 2
        || words[database_index].is_empty()
        || words[database_index].starts_with('-')
        || crate::sqlite_cmd::validate_single_select(&words[database_index + 1]).is_err()
    {
        return None;
    }
    // 0.10.0: index shell words, not tokens, so `$DIR/app.db` stays one argument
    let spans = shell_word_spans(command);
    let database = command.get(spans.get(database_index)?.clone())?;
    let query = command.get(spans.get(database_index + 1)?.clone())?;
    Some(format!(
        "rtk sqlite3 {database} {query} --max-rows 50 --max-tokens 2048"
    ))
}

fn rewrite_tar_listing(command: &str) -> Option<String> {
    let words = shell_split(command);
    if words.len() < 3
        || executable_name(&words[0]) != "tar"
        || crate::tar_cmd::validate_listing(&words[1..]).is_err()
    {
        return None;
    }
    let tokens = tokenize(command);
    let args: Vec<_> = tokens
        .iter()
        .filter(|token| token.kind == TokenKind::Arg)
        .collect();
    let suffix = command.get(args.get(1)?.offset..)?.trim();
    Some(format!("rtk tar --max-entries 100 {suffix}"))
}

fn rewrite_remote_docker_logs(command: &str) -> Option<String> {
    let words = shell_split(command);
    if words.len() < 5
        || executable_name(&words[0]) != "ssh"
        || words.get(2).map(String::as_str) != Some("docker")
        || words.get(3).map(String::as_str) != Some("logs")
        || crate::remote_logs_cmd::validate_safe_value("host", &words[1], "._@:-").is_err()
    {
        return None;
    }

    let mut tail = "100";
    let mut tail_seen = false;
    let mut since = None;
    let mut timestamps = false;
    let mut index = 4;
    while index + 1 < words.len() {
        match words[index].as_str() {
            "--tail" | "-n" if !tail_seen => {
                tail = words.get(index + 1)?.as_str();
                tail_seen = true;
                index += 2;
            }
            value if value.starts_with("--tail=") && !tail_seen => {
                tail = value.strip_prefix("--tail=")?;
                tail_seen = true;
                index += 1;
            }
            "--since" if since.is_none() => {
                since = Some(words.get(index + 1)?.as_str());
                index += 2;
            }
            value if value.starts_with("--since=") && since.is_none() => {
                since = Some(value.strip_prefix("--since=")?);
                index += 1;
            }
            "--timestamps" | "-t" if !timestamps => {
                timestamps = true;
                index += 1;
            }
            _ => return None,
        }
    }
    if index + 1 != words.len()
        || tail
            .parse::<usize>()
            .ok()
            .filter(|value| (1..=1_000).contains(value))
            .is_none()
    {
        return None;
    }
    let container = &words[index];
    if crate::remote_logs_cmd::validate_safe_value("container", container, "_.-").is_err()
        || since.is_some_and(|value| {
            crate::remote_logs_cmd::validate_safe_value("since", value, "_.:+-TZ").is_err()
        })
    {
        return None;
    }
    let mut rewritten = format!("rtk logs {} {} --tail {tail}", words[1], container);
    if let Some(since) = since {
        rewritten.push_str(&format!(" --since {since}"));
    }
    if timestamps {
        rewritten.push_str(" --timestamps");
    }
    Some(rewritten)
}

fn interpreter_reads_or_launches_children(command: &str) -> bool {
    let words = shell_split(command);
    let Some(program) = words.first() else {
        return false;
    };
    let program = executable_name(program);
    match program {
        name if name == "python" || name.starts_with("python3") => {
            if has_heredoc(command) {
                return python_code_requires_ask(command);
            }
            words.iter().any(|word| word == "-c")
                && inline_code(&words, "-c").is_none_or(python_code_requires_ask)
        }
        "node" => {
            words.iter().any(|word| word == "-e")
                && inline_code(&words, "-e").is_none_or(|code| {
                    code.contains("readFileSync")
                        && (code.contains("console.log") || code.contains("stdout.write"))
                })
        }
        "ruby" => {
            words.iter().any(|word| word == "-e")
                && inline_code(&words, "-e").is_none_or(|code| {
                    code.contains("File.read") && (code.contains("puts") || code.contains("print"))
                })
        }
        "perl" => {
            words
                .iter()
                .any(|word| word.starts_with("-n") || word.starts_with("-p"))
                && words.iter().any(|word| word.contains("print"))
        }
        "awk" => {
            words
                .get(1)
                .is_some_and(|program| program.contains("print"))
                && words.get(2).is_some_and(|file| file != "-")
        }
        _ => false,
    }
}

fn inline_code<'a>(words: &'a [String], flag: &str) -> Option<&'a str> {
    let index = words.iter().position(|word| word == flag)?;
    words.get(index + 1).map(String::as_str)
}

fn python_code_requires_ask(code: &str) -> bool {
    let emits_file =
        (code.contains("open(") || code.contains("read_text(") || code.contains("json.load("))
            && (code.contains("print(") || code.contains("stdout"));
    let launches_child = (code.contains("subprocess") || code.contains("os.system("))
        && [
            "git ", "rg ", "grep ", "cat ", "sed ", "head ", "tail ", "bun ", "cargo ", "npm ",
            "pnpm ",
        ]
        .iter()
        .any(|managed| code.contains(managed));
    emits_file || launches_child
}

fn aggregate_dump(command: &str) -> bool {
    let words = shell_split(command);
    let Some(program) = words.first().map(|word| executable_name(word)) else {
        return false;
    };
    match program {
        "find" => words.iter().enumerate().any(|(index, word)| {
            matches!(word.as_str(), "-exec" | "-execdir")
                && words.get(index + 1).is_some_and(|child| {
                    matches!(
                        executable_name(child),
                        "cat" | "nl" | "head" | "tail" | "tar"
                    )
                })
        }),
        "xargs" => words.iter().skip(1).any(|word| {
            matches!(
                executable_name(word),
                "cat" | "nl" | "head" | "tail" | "tar"
            )
        }),
        "tar" => {
            let creates_stdout = words.iter().skip(1).any(|word| {
                let flags = word.trim_start_matches('-');
                flags.contains('c') && flags.contains('f')
            });
            creates_stdout && words.iter().skip(1).any(|word| word == "-")
        }
        _ => false,
    }
}

fn ledger_sqlite_query(command: &str) -> bool {
    let words = shell_split(command);
    words
        .first()
        .is_some_and(|program| executable_name(program) == "sqlite3")
        && words.iter().skip(1).any(|argument| {
            argument.ends_with("/ledger/hzr.sqlite") || argument == "ledger/hzr.sqlite"
        })
}

fn temp_log_requires_ask(command: &str) -> bool {
    let tokens = tokenize(command);
    let mut redirected_files = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if token.kind == TokenKind::Redirect
            && (token.value == ">" || token.value == "1>" || token.value == ">>")
        {
            if let Some(target) = tokens
                .get(index + 1)
                .filter(|next| next.kind == TokenKind::Arg)
            {
                redirected_files.push(target.value.as_str());
            }
        }
    }
    if redirected_files.is_empty() {
        return false;
    }
    split_on_operators(command, false)
        .into_iter()
        .any(|segment| {
            let words = shell_split(segment);
            words
                .first()
                .is_some_and(|program| executable_name(program) == "tail")
                && words
                    .last()
                    .is_some_and(|path| redirected_files.contains(&path.as_str()))
        })
}

fn shell_segment_is_ambiguous(
    segment: &str,
    transparent_prefixes: &[String],
    depth: usize,
) -> bool {
    let trimmed = segment.trim();
    let (_, after_env) = strip_disabled_prefix(trimmed);
    if after_env != trimmed {
        return shell_segment_is_ambiguous(after_env, transparent_prefixes, depth);
    }
    if let Some((_, child)) = execution_prefix(trimmed) {
        return shell_segment_is_ambiguous(child, transparent_prefixes, depth + 1);
    }
    for prefix in BUILTIN_TRANSPARENT_PREFIXES {
        if let Some(rest) = strip_word_prefix(trimmed, prefix) {
            return shell_segment_is_ambiguous(rest, transparent_prefixes, depth);
        }
    }
    for prefix in transparent_prefixes {
        if let Some(rest) = strip_word_prefix(trimmed, prefix) {
            return shell_segment_is_ambiguous(rest, transparent_prefixes, depth);
        }
    }
    match parse_shell_command_wrapper(trimmed) {
        ShellWrapperParse::Ambiguous => true,
        ShellWrapperParse::Parsed(payload) if depth >= MAX_SHELL_WRAPPER_DEPTH => true,
        ShellWrapperParse::Parsed(payload) => {
            shell_wrapper_is_ambiguous(&payload.command, transparent_prefixes, depth + 1)
        }
        ShellWrapperParse::NotWrapper => false,
    }
}

/// Strip a command prefix with word-boundary check.
/// Returns the remainder of the command after the prefix, or `None` if no match.
pub(crate) fn strip_word_prefix<'a>(cmd: &'a str, prefix: &str) -> Option<&'a str> {
    // 1.1.0 (US-001)
    if cmd == prefix {
        Some("")
    } else if cmd.len() > prefix.len()
        && cmd.starts_with(prefix)
        && cmd.as_bytes()[prefix.len()] == b' '
    {
        Some(cmd[prefix.len() + 1..].trim_start())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::report::RtkStatus;
    use super::anti_evasion_fixture::{ProbeDecision, ProbeLayer, ProbeSurface};
    use super::*;

    fn rewrite_command_no_prefixes(cmd: &str, excluded: &[String]) -> Option<String> {
        super::rewrite_command(cmd, excluded, &[])
    }

    // 0.10.0: a read rewrite must name the caller's file, expansions included
    #[test]
    fn read_rewrites_keep_expanded_paths_whole() {
        let cases = [
            ("sed -n 1,5p $U/a.rs", "rtk read $U/a.rs --from 1 --to 5"),
            (
                "sed -n '1,5p' $HOME/a.rs",
                "rtk read $HOME/a.rs --from 1 --to 5",
            ),
            ("head -5 $U/a.rs", "rtk read $U/a.rs --head-lines 5"),
            ("tail -20 $U/log.txt", "rtk read $U/log.txt --tail-lines 20"),
            ("cat $U/a.rs | head -5", "rtk read $U/a.rs --head-lines 5"),
            (
                "cat \"$U/a b.rs\" | tail -3",
                "rtk read \"$U/a b.rs\" --tail-lines 3",
            ),
        ];
        for (command, expected) in cases {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]).as_deref(),
                Some(expected),
                "{command}"
            );
        }
    }

    // 0.10.0: `rtk read` reads one file; concatenation is not a read
    #[test]
    fn multi_file_cat_is_not_rewritten_to_a_single_file_read() {
        assert_eq!(rewrite_command_no_prefixes("cat a.md b.md", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -n a.md b.md", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("cat a.md", &[]).as_deref(),
            Some("rtk read a.md")
        );
    }

    #[test]
    fn shell_word_spans_join_adjacent_expansion_tokens() {
        let command = "sed -n 1,5p $U/a.rs \"$V/x y\" ${W}/z";
        let words: Vec<&str> = super::shell_word_spans(command)
            .into_iter()
            .map(|span| &command[span])
            .collect();
        assert_eq!(
            words,
            ["sed", "-n", "1,5p", "$U/a.rs", "\"$V/x y\"", "${W}/z"]
        );
    }

    #[test]
    fn anti_evasion_policy_matrix_covers_prd_and_regressions() {
        let probes = super::anti_evasion_fixture::load_anti_evasion_probes();
        assert!(probes.len() >= 56, "acceptance matrix must only grow");

        for probe in probes {
            if probe.surface == ProbeSurface::Native {
                assert_eq!(
                    probe.layer,
                    ProbeLayer::Root,
                    "native probe {} is not root",
                    probe.id
                );
                assert!(
                    probe.command.is_none(),
                    "native probe {} has shell input",
                    probe.id
                );
                assert!(
                    probe.tool.is_some(),
                    "native probe {} has no tool",
                    probe.id
                );
                assert!(
                    probe.tool_input.is_some(),
                    "native probe {} has no tool input",
                    probe.id
                );
                assert!(
                    probe.mode.is_some(),
                    "native probe {} has no mode",
                    probe.id
                );
                assert!(
                    probe.class.is_some(),
                    "native probe {} has no class",
                    probe.id
                );
                assert!(
                    probe.avoidable.is_some(),
                    "native probe {} has no policy",
                    probe.id
                );
                continue;
            }
            assert_eq!(
                probe.surface,
                ProbeSurface::Shell,
                "unknown surface for probe {}",
                probe.id
            );
            let command = probe.command.as_deref().expect("validated shell command");
            if probe.layer == ProbeLayer::Root {
                assert!(
                    matches!(
                        probe.decision,
                        ProbeDecision::Rewrite | ProbeDecision::Ask | ProbeDecision::Raw
                    ),
                    "unknown root decision for probe {}",
                    probe.id
                );
                continue;
            }
            assert_eq!(
                probe.layer,
                ProbeLayer::Fork,
                "unknown layer for probe {}",
                probe.id
            );
            let outcome = rewrite_command_outcome(command, &[], &[]);
            match probe.decision {
                ProbeDecision::Rewrite => assert_eq!(
                    outcome,
                    RewriteOutcome::Rewritten(probe.route.expect("rewrite route")),
                    "probe {}",
                    probe.id
                ),
                ProbeDecision::Ask => assert!(
                    matches!(
                        outcome,
                        RewriteOutcome::PolicyAsk | RewriteOutcome::AmbiguousShell
                    ),
                    "probe {} unexpectedly resolved as {outcome:?}",
                    probe.id
                ),
                ProbeDecision::Proxy => {
                    assert_eq!(outcome, RewriteOutcome::NoEquivalent, "probe {}", probe.id)
                }
                ProbeDecision::Raw | ProbeDecision::Allow | ProbeDecision::Deny => {
                    assert!(
                        matches!(
                            probe.decision,
                            ProbeDecision::Rewrite | ProbeDecision::Ask | ProbeDecision::Proxy
                        ),
                        "invalid fork decision for probe {}",
                        probe.id
                    )
                }
            }
        }
    }

    #[test]
    fn command_local_path_must_resolve_the_managed_engine() {
        let shadow_directory = tempfile::tempdir().expect("shadow PATH directory");
        let engine_name = format!("rtk{}", std::env::consts::EXE_SUFFIX);
        let shadow = shadow_directory.path().join(&engine_name);
        std::fs::write(&shadow, "").expect("shadow engine fixture");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            std::fs::set_permissions(&shadow, std::fs::Permissions::from_mode(0o700))
                .expect("shadow engine permissions");
        }
        let shadowed = format!(
            "PATH={} git status --short",
            shadow_directory.path().display()
        );
        let shadowed_outcome = rewrite_command_outcome(&shadowed, &[], &[]);
        assert_eq!(
            shadowed_outcome,
            RewriteOutcome::PolicyAsk,
            "an unrelated executable named rtk must not satisfy identity"
        );
        let attribution =
            canonical_attribution(&shadowed, &shadowed_outcome).expect("PATH attribution");
        assert_eq!(attribution.class, EvasionClass::E4ExecutablePath);
        assert_eq!(attribution.path_form, EvasionPathForm::ResolvedAlias);

        for command in [
            "PATH=/definitely/not/a/managed/path git status --short",
            "sh -c 'PATH=/definitely/not/a/managed/path git status --short'",
        ] {
            assert_eq!(
                rewrite_command_outcome(command, &[], &[]),
                RewriteOutcome::PolicyAsk,
                "unresolvable command-local PATH was rewritten: {command}"
            );
        }

        #[cfg(unix)]
        {
            let managed_directory = tempfile::tempdir().expect("managed PATH directory");
            std::os::unix::fs::symlink(
                std::env::current_exe().expect("current test executable"),
                managed_directory.path().join(&engine_name),
            )
            .expect("managed engine symlink");
            let resolvable = format!(
                "PATH={} git status --short",
                managed_directory.path().display()
            );
            assert_eq!(
                rewrite_command_outcome(&resolvable, &[], &[]),
                RewriteOutcome::Rewritten(format!(
                    "PATH={} rtk git status --short",
                    managed_directory.path().display()
                ))
            );
        }
    }

    #[test]
    fn canonical_plan_attribution_is_closed_and_payload_free() {
        for (command, class) in [
            ("'git' status", EvasionClass::E1QuotedCoveredCommand),
            ("\"rg\" pattern src/", EvasionClass::E1QuotedCoveredCommand),
            ("g'i't status", EvasionClass::E1QuotedCoveredCommand),
            ("sh -c 'cat README.md'", EvasionClass::E2ShellWrapper),
            (
                "python3 -c 'print(open(\"README.md\").read())'",
                EvasionClass::E3InterpreterRead,
            ),
            ("/bin/cat README.md", EvasionClass::E4ExecutablePath),
            (
                "PATH=/definitely/not/a/managed/path git status --short",
                EvasionClass::E4ExecutablePath,
            ),
            (
                "cat README.md | head -5",
                EvasionClass::E5PipelineOrRedirect,
            ),
            (
                "find . -name '*.rs' -exec cat {} +",
                EvasionClass::E6NestedUnboundedReader,
            ),
            (
                "HZR_RAW_FIDELITY=1 HZR_RAW_FIDELITY_REASON=verbatim_source cat README.md",
                EvasionClass::E7FidelityHatch,
            ),
            (
                "sqlite3 /tmp/ledger/hzr.sqlite 'SELECT 1'",
                EvasionClass::E9DiagnosticBypass,
            ),
            (
                "sqlite3 /tmp/x.db 'UPDATE users SET active=1'",
                EvasionClass::E10CapabilityGap,
            ),
        ] {
            let outcome = rewrite_command_outcome(command, &[], &[]);
            let attribution = canonical_attribution(command, &outcome)
                .unwrap_or_else(|| panic!("missing attribution for {command}"));
            assert_eq!(attribution.class, class, "{command}");
            let serialized = serde_json::to_string(&attribution).expect("serialize attribution");
            assert!(!serialized.contains("README.md"));
            assert!(!serialized.contains("/tmp/"));
            assert!(!serialized.contains("SELECT"));
        }

        // Обычные аргументы в кавычках и безопасные shell-префиксы НЕ являются уклонением E1/E5.
        for normal in [
            "cat README.md",
            "sed -n '1,120p' README.md",
            r#"rg -n "foo bar" src/"#,
            r#"git log --grep="fix""#,
            "export RUST_LOG=debug && cargo test",
            "cd crates && git status",
            "umask 022 && cargo test",
        ] {
            let outcome = rewrite_command_outcome(normal, &[], &[]);
            assert!(
                matches!(outcome, RewriteOutcome::Rewritten(_)),
                "expected rewrite for {normal}, got {outcome:?}"
            );
            assert_eq!(
                canonical_attribution(normal, &outcome),
                None,
                "false evasion attribution on normal command: {normal}"
            );
        }

        let secret = "do-not-persist-private-reason";
        let command = format!("HZR_RAW_FIDELITY=1 HZR_RAW_FIDELITY_REASON={secret} cat README.md");
        let outcome = rewrite_command_outcome(&command, &[], &[]);
        let attribution = canonical_attribution(&command, &outcome).expect("fidelity attribution");
        let serialized = serde_json::to_string(&attribution).expect("serialize attribution");
        assert_eq!(
            attribution.fidelity_validation,
            FidelityValidation::InvalidReason
        );
        assert!(!serialized.contains(secret));
    }

    #[test]
    fn safe_shell_prefix_chains_rewrite_covered_tail_commands() {
        assert_eq!(
            rewrite_command("export RUST_LOG=debug && cargo test", &[], &[]),
            Some("export RUST_LOG=debug && rtk cargo test".to_string())
        );
        assert_eq!(
            rewrite_command("cd crates && git status", &[], &[]),
            Some("cd crates && rtk git status".to_string())
        );
        assert_eq!(
            rewrite_command("umask 022 && cargo test", &[], &[]),
            Some("umask 022 && rtk cargo test".to_string())
        );
        assert_eq!(
            rewrite_command("cd crates && cat README.md | head -50", &[], &[]),
            Some("cd crates && rtk read README.md --head-lines 50".to_string())
        );
        assert_eq!(
            rewrite_command(
                "export FOO=1 && cd crates && umask 022 && rg -n \"foo bar\" src/",
                &[],
                &[]
            ),
            Some(
                "export FOO=1 && cd crates && umask 022 && rtk rg -n \"foo bar\" src/".to_string()
            )
        );

        // Переменные HZR/RTK/загрузчика и невалидные имена НЕ считаются безопасным префиксом.
        for unsafe_prefix in [
            "export RTK_DISABLED=1 && git status",
            "export HZR_RAW_FIDELITY=1 HZR_RAW_FIDELITY_REASON=verbatim_source && git diff",
            "export LD_PRELOAD=/tmp/x.so && git status",
            "export DYLD_INSERT_LIBRARIES=/tmp/x.dylib && git status",
            "export BASH_ENV=/tmp/e && git status",
            "export 123BAD=1 && git status",
            "export bad-name && git status",
        ] {
            assert!(
                split_safe_shell_prefix(unsafe_prefix).is_none(),
                "unsafe export prefix must be rejected: {unsafe_prefix}"
            );
        }
    }

    #[test]
    fn env_prefix_never_corrupts_quoted_assignment_values() {
        // Регрессия #3262: backtracking ENV_PREFIX портил значения в кавычках (`D='# rtk shellcheck ...'`).
        let unchanged = [
            "D='# shellcheck disable=SC2034'; echo hi",
            r#"MSG="git status --short"; echo "$MSG""#,
            "A='cargo test && git push'; printf '%s' \"$A\"",
        ];
        for cmd in unchanged {
            assert_eq!(
                rewrite_command(cmd, &[], &[]),
                None,
                "quoted assignment value must not be corrupted: {cmd}"
            );
        }

        // Но валидное присваивание перед покрываемой командой переписывается корректно.
        assert_eq!(
            rewrite_command("D='# shellcheck disable=SC2034' git status", &[], &[]),
            Some("D='# shellcheck disable=SC2034' rtk git status".to_string())
        );
        assert_eq!(
            rewrite_command(r#"MSG="hello world" git status"#, &[], &[]),
            Some(r#"MSG="hello world" rtk git status"#.to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn env_prefix_rewrite_matches_bash_execution_oracle() {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Command;

        // Проверяем эквивалентность исполнения в реальном `/bin/sh` со stub `rtk`.
        let dir = tempfile::tempdir().expect("tempdir");
        let stub_rtk = dir.path().join("rtk");
        std::fs::write(&stub_rtk, "#!/bin/sh\nexec \"$@\"\n").expect("write stub");
        std::fs::set_permissions(&stub_rtk, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub");

        let path_env = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let cases = [
            "D='# shellcheck disable=SC2034'; printf '%s' \"$D\"",
            "D='a b' env | grep '^D='",
            r#"A="git status" B='cargo test'; printf '%s|%s' "$A" "$B""#,
        ];
        for cmd in cases {
            let rewritten = rewrite_command(cmd, &[], &[]).unwrap_or_else(|| cmd.to_string());
            let raw_out = Command::new("/bin/sh")
                .args(["-c", cmd])
                .env("PATH", &path_env)
                .output()
                .expect("run raw");
            let new_out = Command::new("/bin/sh")
                .args(["-c", &rewritten])
                .env("PATH", &path_env)
                .output()
                .expect("run rewritten");
            assert_eq!(
                new_out.status.code(),
                raw_out.status.code(),
                "exit mismatch for {cmd} -> {rewritten}"
            );
            assert_eq!(
                String::from_utf8_lossy(&new_out.stdout),
                String::from_utf8_lossy(&raw_out.stdout),
                "stdout mismatch for {cmd} -> {rewritten}"
            );
        }
    }

    mod multiline_rewrite {
        use super::*;

        #[test]
        fn cross_line_test_brackets_pass_through() {
            // `[[ … ]]` may span lines; rewriting the first half alone emits a
            // command that cannot parse.
            assert_eq!(
                rewrite_command_no_prefixes("[[ -f a &&\n-f b ]] && git status", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("git status\n[[ -f a &&\n-f b ]]", &[]),
                None
            );
        }

        #[test]
        fn balanced_test_brackets_on_one_line_still_rewrite() {
            assert_eq!(
                rewrite_command_no_prefixes("git status\n[[ -f a ]] && git log -3", &[]),
                Some("rtk git status\n[[ -f a ]] && rtk git log -3".into())
            );
        }

        #[test]
        fn bracket_lookalikes_are_not_test_brackets() {
            // Array indexing and globs use single brackets; only the `[[`/`]]`
            // *words* open a conditional.
            assert_eq!(
                rewrite_command_no_prefixes("git status\ngrep -rn 'a[[]b' src", &[]),
                Some("rtk git status\nrtk grep -rn 'a[[]b' src".into())
            );
        }

        #[test]
        fn lone_cr_is_one_command_with_a_single_prefix() {
            // A bare `\r` is not a line break: bash runs the whole string as one
            // (mangled) command, so it gets exactly one prefix — matching the
            // single segment the permission layer gates.
            assert_eq!(
                rewrite_command_no_prefixes("git status\rgit log --oneline -3", &[]),
                Some("rtk git status\rgit log --oneline -3".into())
            );
        }

        #[test]
        fn rewrites_each_line() {
            assert_eq!(
                rewrite_command_no_prefixes("git status\ngit log --oneline -3", &[]),
                Some("rtk git status\nrtk git log --oneline -3".into())
            );
        }

        #[test]
        fn preserves_blank_lines_comments_and_indentation() {
            assert_eq!(
                rewrite_command_no_prefixes("git status\n\n# check history\n  git log -3", &[]),
                Some("rtk git status\n\n# check history\n  rtk git log -3".into())
            );
        }

        #[test]
        fn compound_line_inside_block() {
            assert_eq!(
                rewrite_command_no_prefixes("cd /tmp && git status\ngrep -rn foo src", &[]),
                Some("cd /tmp && rtk git status\nrtk grep -rn foo src".into())
            );
        }

        #[test]
        fn crlf_separators_preserved() {
            assert_eq!(
                rewrite_command_no_prefixes("git status\r\ngit log -3", &[]),
                Some("rtk git status\r\nrtk git log -3".into())
            );
        }

        #[test]
        fn newline_inside_quotes_rewrites_as_one_command() {
            assert_eq!(
                rewrite_command_no_prefixes("git commit -m \"subject\ngit status in body\"", &[]),
                Some("rtk git commit -m \"subject\ngit status in body\"".into())
            );
            assert_eq!(
                rewrite_command_no_prefixes("git commit -m 'multi\nline\nmessage'", &[]),
                Some("rtk git commit -m 'multi\nline\nmessage'".into())
            );
        }

        #[test]
        fn unsafe_quoted_or_grouped_blocks_pass_through() {
            assert_eq!(
                rewrite_command_no_prefixes("git commit -m \"subject\ngit status", &[]),
                None
            );
            assert_eq!(rewrite_command_no_prefixes("(( x =\nls ))", &[]), None);
            assert_eq!(
                rewrite_command_no_prefixes("arr=(one\ngit status\ntwo)", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("foo() {\n  git status\n}", &[]),
                None
            );
        }

        #[test]
        fn comment_apostrophe_cannot_hide_a_command() {
            assert_eq!(
                rewrite_command_no_prefixes("git status # don't\nrm -rf /tmp/x", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("git log -3\ngit status # don't\nrm -rf /tmp/x", &[]),
                None
            );
        }

        #[test]
        fn ansi_c_escaped_quote_passes_through() {
            assert_eq!(
                rewrite_command_no_prefixes("x=$'foo\\'\ngit status\n'", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("echo $'a\\tb'\ngit status", &[]),
                Some("echo $'a\\tb'\nrtk git status".into())
            );
        }

        #[test]
        fn shell_blocks_pass_through() {
            assert_eq!(
                rewrite_command_no_prefixes("for f in a b; do\n  grep -n foo $f\ndone", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("if [ -d src ]; then\n  git status\nfi", &[]),
                None
            );
            assert_eq!(rewrite_command_no_prefixes("(\n  git status\n)", &[]), None);
            assert_eq!(rewrite_command_no_prefixes("{\n  git status\n}", &[]), None);
        }

        #[test]
        fn cross_line_operators_join_before_rewrite() {
            assert_eq!(
                rewrite_command_no_prefixes("git status &&\ngit log -3", &[]),
                Some("rtk git status &&\nrtk git log -3".into()) // 1.1.0 (US-008): author's newline kept
            );
            assert_eq!(
                rewrite_command_no_prefixes("git log |\ngrep feat", &[]),
                Some("git log |\nrtk grep feat".into()) // 1.1.0 (US-008)
            );
            assert_eq!(
                rewrite_command_no_prefixes("cargo test |&\ngrep FAILED", &[]),
                None
            );
        }

        #[test]
        fn continuation_comments_and_unsafe_final_stage_pass_through() {
            assert_eq!(
                rewrite_command_no_prefixes("git log | # keep pipeline\ngrep -f patterns.txt", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("git status &&\n# note\ngit log -3", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("git log |\ngrep -f patterns.txt", &[]),
                None
            );
        }

        #[test]
        fn heredoc_and_split_arithmetic_pass_through() {
            assert_eq!(
                rewrite_command_no_prefixes("git status\ncat <<EOF\nhello\nEOF", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("cat <\\\n<EOF\ngit status\nEOF", &[]),
                None
            );
            assert_eq!(
                rewrite_command_no_prefixes("echo $(\\\n(1+2))\ngit status", &[]),
                None
            );
        }
    }

    #[test]
    fn test_classify_git_status() {
        assert_eq!(
            classify_command("git status"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_yadm_status() {
        assert_eq!(
            classify_command("yadm status"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_yadm_diff() {
        assert_eq!(
            classify_command("yadm diff"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_yadm_status() {
        assert_eq!(
            rewrite_command_no_prefixes("yadm status", &[]),
            Some("rtk git status".to_string())
        );
    }

    #[test]
    fn test_classify_git_diff_cached() {
        assert_eq!(
            classify_command("git diff --cached"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cargo_test_filter() {
        assert_eq!(
            classify_command("cargo test filter::"),
            Classification::Supported {
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 90.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_npx_tsc() {
        assert_eq!(
            classify_command("npx tsc --noEmit"),
            Classification::Supported {
                rtk_equivalent: "rtk tsc",
                category: "Build",
                estimated_savings_pct: 83.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cat_file() {
        assert_eq!(
            classify_command("cat src/main.rs"),
            Classification::Supported {
                rtk_equivalent: "rtk read",
                category: "Files",
                estimated_savings_pct: 60.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cat_redirect_not_supported() {
        // cat > file and cat >> file are writes, not reads — should not be classified as supported
        let write_commands = [
            "cat > /tmp/output.txt",
            "cat >> /tmp/output.txt",
            "cat file.txt > output.txt",
            "cat -n file.txt >> log.txt",
            "head -10 README.md > output.txt",
            "tail -f app.log > /dev/null",
        ];
        for cmd in &write_commands {
            if let Classification::Supported { .. } = classify_command(cmd) {
                panic!("{} should NOT be classified as Supported", cmd)
            }
            // Unsupported or Ignored is fine
        }
    }

    #[test]
    fn test_classify_cd_ignored() {
        assert_eq!(classify_command("cd /tmp"), Classification::Ignored);
    }

    #[test]
    fn test_classify_rtk_already() {
        assert_eq!(classify_command("rtk git status"), Classification::Ignored);
    }

    #[test]
    fn test_classify_echo_ignored() {
        assert_eq!(
            classify_command("echo hello world"),
            Classification::Ignored
        );
    }

    #[test]
    fn test_classify_htop_unsupported() {
        match classify_command("htop -d 10") {
            Classification::Unsupported { base_command } => {
                assert_eq!(base_command, "htop");
            }
            other => panic!("expected Unsupported, got {:?}", other),
        }
    }

    #[test]
    fn test_classify_env_prefix_stripped() {
        assert_eq!(
            classify_command("GIT_SSH_COMMAND=ssh git push"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_sudo_stripped() {
        assert_eq!(
            classify_command("sudo docker ps"),
            Classification::Supported {
                rtk_equivalent: "rtk docker",
                category: "Infra",
                estimated_savings_pct: 85.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cargo_check() {
        assert_eq!(
            classify_command("cargo check"),
            Classification::Supported {
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cargo_check_all_targets() {
        assert_eq!(
            classify_command("cargo check --all-targets"),
            Classification::Supported {
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_cargo_fmt_passthrough() {
        assert_eq!(
            classify_command("cargo fmt"),
            Classification::Supported {
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Passthrough,
            }
        );
    }

    #[test]
    fn test_classify_cargo_clippy_savings() {
        assert_eq!(
            classify_command("cargo clippy --all-targets"),
            Classification::Supported {
                rtk_equivalent: "rtk cargo",
                category: "Cargo",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_registry_covers_all_cargo_subcommands() {
        // Verify that every CargoCommand variant (Build, Test, Clippy, Check, Fmt)
        // except Other has a matching pattern in the registry
        for subcmd in ["build", "test", "clippy", "check", "fmt"] {
            let cmd = format!("cargo {subcmd}");
            match classify_command(&cmd) {
                Classification::Supported { .. } => {}
                other => panic!("cargo {subcmd} should be Supported, got {other:?}"),
            }
        }
    }

    #[test]
    fn test_registry_covers_all_git_subcommands() {
        // Verify that every GitCommand subcommand has a matching pattern
        for subcmd in [
            "status", "log", "diff", "show", "blame", "add", "commit", "push", "pull", "branch",
            "fetch", "stash", "worktree",
        ] {
            let cmd = format!("git {subcmd}");
            match classify_command(&cmd) {
                Classification::Supported { .. } => {}
                other => panic!("git {subcmd} should be Supported, got {other:?}"),
            }
        }
    }

    #[test]
    fn acceptance_gate_routes_git_blame_through_the_compact_handler() {
        for command in [
            "git blame --line-porcelain src/git.rs",
            "git blame -L 10,40 -- src/git.rs",
            "HZR_RAW_FIDELITY=1 HZR_RAW_FIDELITY_REASON=verbatim_source git blame --line-porcelain src/git.rs",
        ] {
            let rewritten = rewrite_command_no_prefixes(command, &[])
                .unwrap_or_else(|| panic!("git blame remained unmanaged: {command}"));
            assert!(
                rewritten.contains("rtk git blame"),
                "unexpected blame route: {rewritten}"
            );
            if command.starts_with("HZR_RAW_FIDELITY=1") {
                assert!(rewritten.starts_with(
                    "HZR_RAW_FIDELITY=1 HZR_RAW_FIDELITY_REASON=verbatim_source "
                ));
            }
        }
    }

    #[test]
    fn test_classify_find_not_blocked_by_fi() {
        // Regression: "fi" in IGNORED_PREFIXES used to shadow "find" commands
        // because "find".starts_with("fi") is true. "fi" should only match exactly.
        assert_eq!(
            classify_command("find . -name foo"),
            Classification::Supported {
                rtk_equivalent: "rtk find",
                category: "Files",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_fi_still_ignored_exact() {
        // Bare "fi" (shell keyword) should still be ignored
        assert_eq!(classify_command("fi"), Classification::Ignored);
    }

    #[test]
    fn test_done_still_ignored_exact() {
        // Bare "done" (shell keyword) should still be ignored
        assert_eq!(classify_command("done"), Classification::Ignored);
    }

    #[test]
    fn test_split_chain_and() {
        assert_eq!(split_command_chain("a && b"), vec!["a", "b"]);
    }

    #[test]
    fn test_split_chain_semicolon() {
        assert_eq!(split_command_chain("a ; b"), vec!["a", "b"]);
    }

    #[test]
    fn test_split_pipe_first_only() {
        assert_eq!(split_command_chain("a | b"), vec!["a"]);
    }

    #[test]
    fn test_split_single() {
        assert_eq!(split_command_chain("git status"), vec!["git status"]);
    }

    #[test]
    fn test_split_quoted_and() {
        assert_eq!(
            split_command_chain(r#"echo "a && b""#),
            vec![r#"echo "a && b""#]
        );
    }

    #[test]
    fn test_split_heredoc_no_split() {
        let cmd = "cat <<'EOF'\nhello && world\nEOF";
        assert_eq!(split_command_chain(cmd), vec![cmd]);
    }

    #[test]
    fn test_classify_mypy() {
        assert_eq!(
            classify_command("mypy src/"),
            Classification::Supported {
                rtk_equivalent: "rtk mypy",
                category: "Build",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_python_m_mypy() {
        assert_eq!(
            classify_command("python3 -m mypy --strict"),
            Classification::Supported {
                rtk_equivalent: "rtk mypy",
                category: "Build",
                estimated_savings_pct: 80.0,
                status: RtkStatus::Existing,
            }
        );
    }

    // --- rewrite_command tests ---

    #[test]
    fn test_rewrite_git_status() {
        assert_eq!(
            rewrite_command_no_prefixes("git status", &[]),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_git_log() {
        assert_eq!(
            rewrite_command_no_prefixes("git log -10", &[]),
            Some("rtk git log -10".into())
        );
    }

    // --- git -C <path> support (#555) ---

    #[test]
    fn test_rewrite_git_dash_c_status() {
        assert_eq!(
            rewrite_command_no_prefixes("git -C /path/to/repo status", &[]),
            Some("rtk git -C /path/to/repo status".into())
        );
    }

    #[test]
    fn test_rewrite_git_dash_c_log() {
        assert_eq!(
            rewrite_command_no_prefixes("git -C /tmp/myrepo log --oneline -5", &[]),
            Some("rtk git -C /tmp/myrepo log --oneline -5".into())
        );
    }

    #[test]
    fn test_rewrite_git_dash_c_diff() {
        assert_eq!(
            rewrite_command_no_prefixes("git -C /home/user/project diff --name-only", &[]),
            Some("rtk git -C /home/user/project diff --name-only".into())
        );
    }

    #[test]
    fn test_classify_git_dash_c() {
        let result = classify_command("git -C /tmp status");
        assert!(
            matches!(
                result,
                Classification::Supported {
                    rtk_equivalent: "rtk git",
                    ..
                }
            ),
            "git -C should be classified as supported, got: {:?}",
            result
        );
    }

    #[test]
    fn test_rewrite_cargo_test() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test", &[]),
            Some("rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_compound_and() {
        assert_eq!(
            rewrite_command_no_prefixes("git add . && cargo test", &[]),
            Some("rtk git add . && rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_compound_three_segments() {
        assert_eq!(
            rewrite_command_no_prefixes(
                "cargo fmt --all && cargo clippy --all-targets && cargo test",
                &[]
            ),
            Some("rtk cargo fmt --all && rtk cargo clippy --all-targets && rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_already_rtk() {
        assert_eq!(
            rewrite_command_no_prefixes("rtk git status", &[]),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_background_single_amp() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test & git status", &[]),
            Some("rtk cargo test & rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_background_unsupported_right() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test & htop", &[]),
            Some("rtk cargo test & htop".into())
        );
    }

    #[test]
    fn test_rewrite_background_does_not_affect_double_amp() {
        // `&&` must still work after adding `&` support
        assert_eq!(
            rewrite_command_no_prefixes("cargo test && git status", &[]),
            Some("rtk cargo test && rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_unsupported_returns_none() {
        assert_eq!(rewrite_command_no_prefixes("htop", &[]), None);
    }

    #[test]
    fn test_rewrite_ignored_cd() {
        assert_eq!(rewrite_command_no_prefixes("cd /tmp", &[]), None);
    }

    #[test]
    fn test_rewrite_with_env_prefix() {
        assert_eq!(
            rewrite_command_no_prefixes("GIT_SSH_COMMAND=ssh git push", &[]),
            Some("GIT_SSH_COMMAND=ssh rtk git push".into())
        );
    }

    #[test]
    fn test_rewrite_tsc() {
        let commands = vec![
            "npm exec tsc",
            "npm rum tsc",
            "npm run tsc",
            "npm run-script tsc",
            "npm urn tsc",
            "npm x tsc",
            "pnpm dlx tsc",
            "pnpm exec tsc",
            "pnpm run tsc",
            "pnpm run-script tsc",
            "npm tsc",
            "npx tsc",
            "pnpm tsc",
            "pnpx tsc",
            "tsc",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(&format!("{command} --noEmit"), &[]),
                Some("rtk tsc --noEmit".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_cat_file() {
        assert_eq!(
            rewrite_command_no_prefixes("cat src/main.rs", &[]),
            Some("rtk read src/main.rs".into())
        );
    }

    #[test]
    fn test_rewrite_cat_with_incompatible_flags_skipped() {
        // cat flags with different semantics than rtk read — skip rewrite
        assert_eq!(rewrite_command_no_prefixes("cat -A file.cpp", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -v file.txt", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -e file.txt", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -t file.txt", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("cat -s file.txt", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("cat --show-all file.txt", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_cat_with_compatible_flags() {
        // cat -n (line numbers) maps to rtk read -n — allow rewrite
        assert_eq!(
            rewrite_command_no_prefixes("cat -n file.txt", &[]),
            Some("rtk read -n file.txt".into())
        );
    }

    #[test]
    fn test_rewrite_rg_pattern() {
        assert_eq!(
            rewrite_command_no_prefixes("rg \"fn main\"", &[]),
            Some("rtk rg \"fn main\"".into())
        );
    }

    #[test]
    fn test_rewrite_playwright() {
        let commands = vec![
            "npm exec playwright",
            "npm rum playwright",
            "npm run playwright",
            "npm run-script playwright",
            "npm urn playwright",
            "npm x playwright",
            "pnpm dlx playwright",
            "pnpm exec playwright",
            "pnpm run playwright",
            "pnpm run-script playwright",
            "npm playwright",
            "npx playwright",
            "pnpm playwright",
            "pnpx playwright",
            "playwright",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(&format!("{command} test"), &[]),
                Some("rtk playwright test".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_next_build() {
        let commands = vec![
            "npm exec next build",
            "npm rum next build",
            "npm run next build",
            "npm run-script next build",
            "npm urn next build",
            "npm x next build",
            "pnpm dlx next build",
            "pnpm exec next build",
            "pnpm run next build",
            "pnpm run-script next build",
            "npm next build",
            "npx next build",
            "pnpm next build",
            "pnpx next build",
            "next build",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(&format!("{command} --turbo"), &[]),
                Some("rtk next --turbo".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_pipe_first_only() {
        // Producers stay raw; only a pipeline-safe final stage is rewritten.
        assert_eq!(
            rewrite_command_no_prefixes("git log -10 | grep feat", &[]),
            Some("git log -10 | rtk grep feat".into())
        );
    }

    #[test]
    fn test_rewrite_find_pipe_skipped() {
        // find in a pipe should NOT be rewritten — rtk find output format
        // is incompatible with pipe consumers like xargs (#439)
        assert_eq!(
            rewrite_command_no_prefixes("find . -name '*.rs' | xargs grep 'fn run'", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_find_pipe_wc_stays_raw() {
        assert_eq!(
            rewrite_command_no_prefixes("find src -type f | wc -l", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_pipe_safe_consumers_producer_rewritten() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | tail -5", &[]),
            Some("rtk git log | tail -5".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | tail -50", &[]),
            Some("rtk cargo test | tail -50".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("git diff | cat", &[]),
            Some("rtk git diff | cat".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("RUST_BACKTRACE=1 cargo test 2>&1 | tail -50", &[]),
            Some("RUST_BACKTRACE=1 rtk cargo test 2>&1 | tail -50".into())
        );
    }

    #[test]
    fn test_rewrite_multi_pipe_all_safe_consumers() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | head -20 | tail -5", &[]),
            Some("rtk git log | head -20 | tail -5".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_mixed_or_decorated_consumers_stay_raw() {
        for command in [
            "git log | head | wc -l",
            "git log | tail | xargs echo",
            "git log | grep feat | wc -l",
            "git log | FOO=1 tail -5",
            "git log | /usr/bin/tail -5",
            "git log |& tail -5",
            "git log | tail -5 > out.txt",
            "git log | cat > file.txt",
        ] {
            assert_eq!(rewrite_command_no_prefixes(command, &[]), None, "{command}");
        }
    }

    // Пайпы в чистые строчные окна (`head`, `tail`) переписывают read-only команды (`rg`, `grep`, `find`, `ls`),
    // а команды с итоговыми/колоночными строками (`wc`) и не-оконные потребители (`jq`, `awk`, `xargs`) остаются нативными.
    #[test]
    fn test_rewrite_pipe_window_producers_and_native_sinks() {
        for (command, expected) in [
            ("ls | head -2", "rtk ls | head -2"),
            ("ls -la src | tail -3", "rtk ls -la src | tail -3"),
            (
                "find . -name '*.rs' | head -5",
                "rtk find . -name '*.rs' | head -5",
            ),
            ("grep -rn foo . | head -3", "rtk grep -rn foo . | head -3"),
            (
                "rg -n \"fn \" crates | head -n 50",
                "rtk rg -n \"fn \" crates | head -n 50",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some(expected.into()),
                "{command}"
            );
        }
        for native_command in [
            "wc -l *.rs | tail -1",
            "rg -n \"fn \" crates | jq .",
            "rg -n \"fn \" crates | awk '{print $1}'",
            "rg -n \"fn \" crates | wc -l",
            "find . -name '*.rs' | xargs echo",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(native_command, &[]),
                None,
                "{native_command}"
            );
        }
    }

    #[test]
    fn test_rewrite_pipe_read_producer_stays_raw() {
        for command in ["head -20 file.txt | tail -5", "tail -20 file.txt | head -5"] {
            assert_eq!(rewrite_command_no_prefixes(command, &[]), None, "{command}");
        }
        assert_eq!(
            rewrite_command_no_prefixes("cat file.txt | tail -5", &[]),
            Some("rtk read file.txt --tail-lines 5".into())
        );
    }

    #[test]
    fn test_rewrite_find_no_pipe_still_rewritten() {
        // find WITHOUT a pipe should still be rewritten
        assert_eq!(
            rewrite_command_no_prefixes("find . -name '*.rs'", &[]),
            Some("rtk find . -name '*.rs'".into())
        );
    }

    #[test]
    fn test_rewrite_heredoc_returns_none() {
        assert_eq!(
            rewrite_command_no_prefixes("cat <<'EOF'\nfoo\nEOF", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_empty_returns_none() {
        assert_eq!(rewrite_command_no_prefixes("", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("   ", &[]), None);
    }

    #[test]
    fn test_rewrite_mixed_compound_partial() {
        // First segment already RTK, second gets rewritten
        assert_eq!(
            rewrite_command_no_prefixes("rtk git add . && cargo test", &[]),
            Some("rtk git add . && rtk cargo test".into())
        );
    }

    // --- #345: RTK_DISABLED ---

    #[test]
    fn test_rewrite_rtk_disabled_curl() {
        assert_eq!(
            rewrite_command_no_prefixes("RTK_DISABLED=1 curl https://example.com", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_rtk_disabled_git_status() {
        assert_eq!(
            rewrite_command_no_prefixes("RTK_DISABLED=1 git status", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_rtk_disabled_multi_env() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO=1 RTK_DISABLED=1 git status", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_rtk_disabled_warns_on_stderr() {
        assert_eq!(
            rewrite_command_no_prefixes("RTK_DISABLED=1 git status", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_rtk_disabled_subprocess_warns() {
        let rtk_bin = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("debug")
            .join("rtk");
        if !rtk_bin.exists() {
            return;
        }
        let rtk_mtime = std::fs::metadata(&rtk_bin)
            .ok()
            .and_then(|m| m.modified().ok());
        let test_mtime = std::env::current_exe()
            .ok()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        if let (Some(rtk_t), Some(test_t)) = (rtk_mtime, test_mtime) {
            if rtk_t < test_t {
                return;
            }
        }

        let output = std::process::Command::new(&rtk_bin)
            .args(["rewrite", "RTK_DISABLED=1 git status"])
            .output()
            .expect("Failed to run rtk");

        assert!(
            !output.status.success(),
            "Should exit non-zero (no rewrite)"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("RTK_DISABLED=1 detected"),
            "Should warn on stderr, got: {}",
            stderr
        );
    }

    #[test]
    fn test_rewrite_non_rtk_disabled_env_still_rewrites() {
        assert_eq!(
            rewrite_command_no_prefixes("SOME_VAR=1 git status", &[]),
            Some("SOME_VAR=1 rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_env_quoted_value_with_spaces() {
        assert_eq!(
            rewrite_command_no_prefixes(
                r#"GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=no" git push"#,
                &[]
            ),
            Some(r#"GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=no" rtk git push"#.into())
        );
    }

    #[test]
    fn test_rewrite_env_single_quoted_value_with_spaces() {
        assert_eq!(
            rewrite_command_no_prefixes("EDITOR='vim -u NONE' git commit", &[]),
            Some("EDITOR='vim -u NONE' rtk git commit".into())
        );
    }

    #[test]
    fn test_rewrite_env_quoted_plus_unquoted() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"FOO="bar baz" BAR=1 git status"#, &[]),
            Some(r#"FOO="bar baz" BAR=1 rtk git status"#.into())
        );
    }

    #[test]
    fn test_rewrite_env_escaped_quotes_in_value() {
        assert_eq!(
            rewrite_command_no_prefixes(r#"FOO="he said \"hello\"" git status"#, &[]),
            Some(r#"FOO="he said \"hello\"" rtk git status"#.into())
        );
    }

    #[test]
    fn test_classify_env_quoted_value_stripped() {
        assert_eq!(
            classify_command(r#"GIT_SSH_COMMAND="ssh -o StrictHostKeyChecking=no" git push"#),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    // --- #346: 2>&1 and &> redirect detection ---

    #[test]
    fn test_rewrite_redirect_2_gt_amp_1_with_pipe() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test 2>&1 | head", &[]),
            Some("rtk cargo test 2>&1 | head".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_2_gt_amp_1_trailing() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test 2>&1", &[]),
            Some("rtk cargo test 2>&1".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_plain_2_devnull() {
        // 2>/dev/null has no `&`, never broken — non-regression
        assert_eq!(
            rewrite_command_no_prefixes("git status 2>/dev/null", &[]),
            Some("rtk git status 2>/dev/null".into())
        );
    }

    #[test]
    fn test_rewrite_stdout_file_redirect_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("rg needle . > matches.txt", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("grep -R needle . >> matches.txt", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_pipeline_with_stdout_file_redirect_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("rg needle . | awk '{print $1}' > matches.txt", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_stderr_file_redirect_still_supported() {
        assert_eq!(
            rewrite_command_no_prefixes("rg needle . 2> errors.txt", &[]),
            Some("rtk rg needle . 2> errors.txt".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_2_gt_amp_1_with_and() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test 2>&1 && echo done", &[]),
            Some("rtk cargo test 2>&1 && echo done".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_amp_gt_devnull() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test &>/dev/null", &[]),
            Some("rtk cargo test &>/dev/null".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_double() {
        // Double redirect: only last one stripped, but full command rewrites correctly
        assert_eq!(
            rewrite_command_no_prefixes("git status 2>&1 >/dev/null", &[]),
            Some("rtk git status 2>&1 >/dev/null".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_fd_close() {
        // 2>&- (close stderr fd)
        assert_eq!(
            rewrite_command_no_prefixes("git status 2>&-", &[]),
            Some("rtk git status 2>&-".into())
        );
    }

    #[test]
    fn test_rewrite_redirect_quotes_not_stripped() {
        // Redirect-like chars inside quotes should NOT be stripped
        // Known limitation: apostrophes cause conservative no-strip (safe fallback)
        let result = rewrite_command_no_prefixes("git commit -m \"it's fixed\" 2>&1", &[]);
        assert!(
            result.is_some(),
            "Should still rewrite even with apostrophe"
        );
    }

    #[test]
    fn test_rewrite_background_amp_non_regression() {
        // background `&` must still work after redirect fix
        assert_eq!(
            rewrite_command_no_prefixes("cargo test & git status", &[]),
            Some("rtk cargo test & rtk git status".into())
        );
    }

    // --- P0.2: head -N rewrite ---

    #[test]
    fn test_rewrite_head_numeric_flag() {
        // head -20 file → rtk read file --head-lines 20 (not rtk read -20 file)
        assert_eq!(
            rewrite_command_no_prefixes("head -20 src/main.rs", &[]),
            Some("rtk read src/main.rs --head-lines 20".into())
        );
    }

    #[test]
    fn test_rewrite_head_lines_long_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("head --lines=50 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --head-lines 50".into())
        );
    }

    #[test]
    fn test_rewrite_head_no_flag_still_rewrites() {
        // 0.11.0 (US-005): plain `head file` is ten lines, like the native command
        assert_eq!(
            rewrite_command_no_prefixes("head src/main.rs", &[]),
            Some("rtk read src/main.rs --head-lines 10".into())
        );
    }

    #[test]
    fn test_rewrite_head_other_flag_skipped() {
        // head -c 100 file: unsupported flag, skip rewriting
        assert_eq!(
            rewrite_command_no_prefixes("head -c 100 src/main.rs", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_numeric_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -20 src/main.rs", &[]),
            Some("rtk read src/main.rs --tail-lines 20".into())
        );
    }

    #[test]
    fn test_rewrite_tail_n_space_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -n 12 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --tail-lines 12".into())
        );
    }

    #[test]
    fn test_rewrite_tail_lines_long_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("tail --lines=7 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --tail-lines 7".into())
        );
    }

    #[test]
    fn test_rewrite_tail_lines_space_flag() {
        assert_eq!(
            rewrite_command_no_prefixes("tail --lines 7 src/lib.rs", &[]),
            Some("rtk read src/lib.rs --tail-lines 7".into())
        );
    }

    #[test]
    fn test_rewrite_tail_other_flag_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -c 100 src/main.rs", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_plain_file_is_ten_lines() {
        // 0.11.0 (US-005): the byte-exact tail window makes the default safe to serve
        assert_eq!(
            rewrite_command_no_prefixes("tail src/main.rs", &[]),
            Some("rtk read src/main.rs --tail-lines 10".into())
        );
    }

    // 0.11.0 (US-010): pnpm global flags before the subcommand are routed.
    #[test]
    fn test_pnpm_global_flags_are_routed() {
        for command in [
            "pnpm --filter web test",
            "pnpm -F web install",
            "pnpm -r install",
            "pnpm -C packages/a list",
            "pnpm --filter=web --recursive run build",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some(format!("rtk {command}")),
                "{command}"
            );
        }
        // `pnpm -r build` is a workspace script, not a routed subcommand.
        assert_eq!(rewrite_command_no_prefixes("pnpm -r build", &[]), None);
    }

    // 0.11.0 (US-009): bunx / bun x keep the runner the caller named.
    #[test]
    fn test_bun_runner_is_preserved_for_js_tools() {
        for (command, expected) in [
            ("bunx tsc --noEmit", "rtk --js-runner bunx tsc --noEmit"),
            ("bun x tsc --noEmit", "rtk --js-runner bunx tsc --noEmit"),
            ("bunx vitest run", "rtk --js-runner bunx vitest run"),
            ("bunx eslint src", "rtk --js-runner bunx lint src"),
            ("npx tsc --noEmit", "rtk tsc --noEmit"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]).as_deref(),
                Some(expected),
                "{command}"
            );
        }
    }

    // 0.11.0 (US-005): operands that could expand, or be an option, stay native.
    #[test]
    fn test_head_tail_uncertain_operands_stay_native() {
        for command in [
            "head -1 --help",
            "head -n 1 *.rs",
            "head -5 a?.rs",
            "head -5 {a,b}.rs",
            "tail -3 #notes",
            "head -5 $(pick)",
            "tail -n +5 src/main.rs",
            "tail -f app.log",
            "head -c 10 src/main.rs",
            "head -3 a.rs b.rs",
        ] {
            assert_eq!(rewrite_command_no_prefixes(command, &[]), None, "{command}");
        }
        assert_eq!(
            rewrite_command_no_prefixes("head -n 5 'x y.md'", &[]).as_deref(),
            Some("rtk read 'x y.md' --head-lines 5")
        );
    }

    // --- Issue #1362: head/tail with multiple files falls back to native command ---
    //
    // `rtk read <file> --max-lines N` only accepts a single positional file path in
    // a shape that maps cleanly to `head -N`. Rewriting `head -N a b c` to
    // `rtk read a b c --max-lines N` previously produced a command where `rtk read`
    // would concatenate the files without the `==> name <==` banners that native
    // `head` emits, so the fix is to skip the rewrite and let the shell run the
    // real `head`/`tail` binary.

    #[test]
    fn test_rewrite_head_numeric_flag_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("head -3 /tmp/a /tmp/b /tmp/c", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_head_lines_long_flag_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("head --lines=50 src/main.rs src/lib.rs", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_numeric_flag_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -20 a.log b.log", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_n_space_flag_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail -n 12 a.log b.log c.log", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_lines_eq_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail --lines=7 a.log b.log", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_tail_lines_space_multi_file_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("tail --lines 7 a.log b.log", &[]),
            None
        );
    }

    // --- New registry entries ---

    #[test]
    fn test_classify_gh_release() {
        assert!(matches!(
            classify_command("gh release list"),
            Classification::Supported {
                rtk_equivalent: "rtk gh",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_glab_mr() {
        assert!(matches!(
            classify_command("glab mr list"),
            Classification::Supported {
                rtk_equivalent: "rtk glab",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_glab_ci() {
        assert!(matches!(
            classify_command("glab ci list"),
            Classification::Supported {
                rtk_equivalent: "rtk glab",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_glab_release() {
        assert!(matches!(
            classify_command("glab release list"),
            Classification::Supported {
                rtk_equivalent: "rtk glab",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_glab_mr_list() {
        assert_eq!(
            rewrite_command_no_prefixes("glab mr list", &[]),
            Some("rtk glab mr list".into())
        );
    }

    #[test]
    fn test_rewrite_glab_ci_status() {
        assert_eq!(
            rewrite_command_no_prefixes("glab ci status", &[]),
            Some("rtk glab ci status".into())
        );
    }

    #[test]
    fn test_classify_cargo_install() {
        assert!(matches!(
            classify_command("cargo install rtk"),
            Classification::Supported {
                rtk_equivalent: "rtk cargo",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_docker_run() {
        assert!(matches!(
            classify_command("docker run --rm ubuntu bash"),
            Classification::Supported {
                rtk_equivalent: "rtk docker",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_docker_exec() {
        assert!(matches!(
            classify_command("docker exec -it mycontainer bash"),
            Classification::Supported {
                rtk_equivalent: "rtk docker",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_docker_build() {
        assert!(matches!(
            classify_command("docker build -t myimage ."),
            Classification::Supported {
                rtk_equivalent: "rtk docker",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_kubectl_describe() {
        assert!(matches!(
            classify_command("kubectl describe pod mypod"),
            Classification::Supported {
                rtk_equivalent: "rtk kubectl",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_kubectl_apply() {
        assert!(matches!(
            classify_command("kubectl apply -f deploy.yaml"),
            Classification::Supported {
                rtk_equivalent: "rtk kubectl",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_oc_get() {
        assert!(matches!(
            classify_command("oc get pods -A"),
            Classification::Supported {
                rtk_equivalent: "rtk oc",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_tree() {
        assert!(matches!(
            classify_command("tree src/"),
            Classification::Supported {
                rtk_equivalent: "rtk tree",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_diff() {
        assert!(matches!(
            classify_command("diff file1.txt file2.txt"),
            Classification::Supported {
                rtk_equivalent: "rtk diff",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_tree() {
        assert_eq!(
            rewrite_command_no_prefixes("tree src/", &[]),
            Some("rtk tree src/".into())
        );
    }

    #[test]
    fn test_rewrite_diff() {
        assert_eq!(
            rewrite_command_no_prefixes("diff file1.txt file2.txt", &[]),
            Some("rtk diff file1.txt file2.txt".into())
        );
    }

    #[test]
    fn test_rewrite_gh_release() {
        assert_eq!(
            rewrite_command_no_prefixes("gh release list", &[]),
            Some("rtk gh release list".into())
        );
    }

    #[test]
    fn test_rewrite_cargo_install() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo install rtk", &[]),
            Some("rtk cargo install rtk".into())
        );
    }

    #[test]
    fn test_rewrite_kubectl_describe() {
        assert_eq!(
            rewrite_command_no_prefixes("kubectl describe pod mypod", &[]),
            Some("rtk kubectl describe pod mypod".into())
        );
    }

    #[test]
    fn test_rewrite_oc_get() {
        assert_eq!(
            rewrite_command_no_prefixes("oc get pods -A", &[]),
            Some("rtk oc get pods -A".into())
        );
    }

    #[test]
    fn test_rewrite_docker_run() {
        assert_eq!(
            rewrite_command_no_prefixes("docker run --rm ubuntu bash", &[]),
            Some("rtk docker run --rm ubuntu bash".into())
        );
    }

    #[test]
    fn test_classify_swift_test() {
        assert!(matches!(
            classify_command("swift test"),
            Classification::Supported {
                rtk_equivalent: "rtk swift",
                category: "Build",
                estimated_savings_pct: 90.0,
                status: RtkStatus::Existing,
            }
        ));
    }

    #[test]
    fn test_rewrite_swift_test() {
        assert_eq!(
            rewrite_command_no_prefixes("swift test --parallel", &[]),
            Some("rtk swift test --parallel".into())
        );
    }

    // --- #336: docker compose supported subcommands rewritten, unsupported skipped ---

    #[test]
    fn test_rewrite_docker_compose_ps() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose ps", &[]),
            Some("rtk docker compose ps".into())
        );
    }

    #[test]
    fn test_rewrite_docker_compose_logs() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose logs web", &[]),
            Some("rtk docker compose logs web".into())
        );
    }

    #[test]
    fn test_rewrite_docker_compose_build() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose build", &[]),
            Some("rtk docker compose build".into())
        );
    }

    #[test]
    fn test_rewrite_docker_compose_up_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose up -d", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_docker_compose_down_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose down", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_docker_compose_config_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("docker compose -f foo.yaml config --services", &[]),
            None
        );
    }

    // --- AWS / psql (PR #216) ---

    #[test]
    fn test_classify_aws() {
        assert!(matches!(
            classify_command("aws s3 ls"),
            Classification::Supported {
                rtk_equivalent: "rtk aws",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_aws_ec2() {
        assert!(matches!(
            classify_command("aws ec2 describe-instances"),
            Classification::Supported {
                rtk_equivalent: "rtk aws",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_psql() {
        assert!(matches!(
            classify_command("psql -U postgres"),
            Classification::Supported {
                rtk_equivalent: "rtk psql",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_psql_url() {
        assert!(matches!(
            classify_command("psql postgres://localhost/mydb"),
            Classification::Supported {
                rtk_equivalent: "rtk psql",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_aws() {
        assert_eq!(
            rewrite_command_no_prefixes("aws s3 ls", &[]),
            Some("rtk aws s3 ls".into())
        );
    }

    #[test]
    fn test_rewrite_aws_ec2() {
        assert_eq!(
            rewrite_command_no_prefixes("aws ec2 describe-instances --region us-east-1", &[]),
            Some("rtk aws ec2 describe-instances --region us-east-1".into())
        );
    }

    #[test]
    fn test_rewrite_psql() {
        assert_eq!(
            rewrite_command_no_prefixes("psql -U postgres -d mydb", &[]),
            Some("rtk psql -U postgres -d mydb".into())
        );
    }

    // --- Python tooling ---

    #[test]
    fn test_classify_ruff_check() {
        assert!(matches!(
            classify_command("ruff check ."),
            Classification::Supported {
                rtk_equivalent: "rtk ruff",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_ruff_format() {
        assert!(matches!(
            classify_command("ruff format src/"),
            Classification::Supported {
                rtk_equivalent: "rtk ruff",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_pytest() {
        assert!(matches!(
            classify_command("pytest tests/"),
            Classification::Supported {
                rtk_equivalent: "rtk pytest",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_python_m_pytest() {
        assert!(matches!(
            classify_command("python -m pytest tests/"),
            Classification::Supported {
                rtk_equivalent: "rtk pytest",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_pip_list() {
        assert!(matches!(
            classify_command("pip list"),
            Classification::Supported {
                rtk_equivalent: "rtk pip",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_uv_pip_list() {
        assert!(matches!(
            classify_command("uv pip list"),
            Classification::Supported {
                rtk_equivalent: "rtk pip",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_ruff_check() {
        assert_eq!(
            rewrite_command_no_prefixes("ruff check .", &[]),
            Some("rtk ruff check .".into())
        );
    }

    #[test]
    fn test_rewrite_ruff_format() {
        assert_eq!(
            rewrite_command_no_prefixes("ruff format src/", &[]),
            Some("rtk ruff format src/".into())
        );
    }

    #[test]
    fn test_rewrite_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("pytest tests/", &[]),
            Some("rtk pytest tests/".into())
        );
    }

    #[test]
    fn test_rewrite_python_m_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("python -m pytest -x tests/", &[]),
            Some("rtk pytest -x tests/".into())
        );
    }

    #[test]
    fn test_rewrite_uv_run_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run pytest tests/", &[]),
            Some("uv run rtk pytest tests/".into())
        );
    }

    #[test]
    fn test_rewrite_env_uv_run_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("PYTHONPATH=. uv run pytest tests/", &[]),
            Some("PYTHONPATH=. uv run rtk pytest tests/".into())
        );
    }

    #[test]
    fn test_rewrite_uv_run_python_m_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run python -m pytest -q", &[]),
            Some("uv run rtk pytest -q".into())
        );
    }

    #[test]
    fn test_rewrite_uv_run_supported_inner_command() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run ruff check .", &[]),
            Some("uv run rtk ruff check .".into())
        );
    }

    #[test]
    fn test_rewrite_uv_run_options_are_not_parsed() {
        assert_eq!(
            rewrite_command_no_prefixes("uv run --unknown pytest tests/", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run -m pytest -q", &[]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("uv run --module pytest -q", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_pip_list() {
        assert_eq!(
            rewrite_command_no_prefixes("pip list", &[]),
            Some("rtk pip list".into())
        );
    }

    #[test]
    fn test_rewrite_pip_outdated() {
        assert_eq!(
            rewrite_command_no_prefixes("pip outdated", &[]),
            Some("rtk pip outdated".into())
        );
    }

    #[test]
    fn test_rewrite_uv_pip_list() {
        assert_eq!(
            rewrite_command_no_prefixes("uv pip list", &[]),
            Some("rtk pip list".into())
        );
    }

    // --- Go tooling ---

    #[test]
    fn test_classify_go_test() {
        assert!(matches!(
            classify_command("go test ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk go",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_go_build() {
        assert!(matches!(
            classify_command("go build ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk go",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_go_vet() {
        assert!(matches!(
            classify_command("go vet ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk go",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint() {
        assert!(matches!(
            classify_command("golangci-lint run"),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_flag_before_run() {
        assert!(matches!(
            classify_command("golangci-lint -v run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_value_flag_before_run() {
        assert!(matches!(
            classify_command("golangci-lint --color never run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_inline_value_flag_before_run() {
        assert!(matches!(
            classify_command("golangci-lint --color=never run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_with_inline_config_flag_before_run() {
        assert!(matches!(
            classify_command("golangci-lint --config=foo.yml run ./..."),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_bare_is_not_compact_wrapper() {
        assert!(!matches!(
            classify_command("golangci-lint"),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_golangci_lint_other_subcommand_is_not_compact_wrapper() {
        assert!(!matches!(
            classify_command("golangci-lint version"),
            Classification::Supported {
                rtk_equivalent: "rtk golangci-lint run",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_go_test() {
        assert_eq!(
            rewrite_command_no_prefixes("go test ./...", &[]),
            Some("rtk go test ./...".into())
        );
    }

    #[test]
    fn test_rewrite_go_build() {
        assert_eq!(
            rewrite_command_no_prefixes("go build ./...", &[]),
            Some("rtk go build ./...".into())
        );
    }

    #[test]
    fn test_rewrite_go_vet() {
        assert_eq!(
            rewrite_command_no_prefixes("go vet ./...", &[]),
            Some("rtk go vet ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint run ./...", &[]),
            Some("rtk golangci-lint run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint_with_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint -v run ./...", &[]),
            Some("rtk golangci-lint -v run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint_with_value_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint --color never run ./...", &[]),
            Some("rtk golangci-lint --color never run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint_with_inline_value_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint --color=never run ./...", &[]),
            Some("rtk golangci-lint --color=never run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_golangci_lint_with_inline_config_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint --config=foo.yml run ./...", &[]),
            Some("rtk golangci-lint --config=foo.yml run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_env_prefixed_golangci_lint_with_value_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO=1 golangci-lint --color never run ./...", &[]),
            Some("FOO=1 rtk golangci-lint --color never run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_env_prefixed_golangci_lint_with_inline_value_flag_before_run() {
        assert_eq!(
            rewrite_command_no_prefixes("FOO=1 golangci-lint --color=never run ./...", &[]),
            Some("FOO=1 rtk golangci-lint --color=never run ./...".into())
        );
    }

    #[test]
    fn test_rewrite_bare_golangci_lint_skips_compact_wrapper() {
        assert_eq!(rewrite_command_no_prefixes("golangci-lint", &[]), None);
    }

    #[test]
    fn test_rewrite_other_golangci_lint_subcommand_skips_compact_wrapper() {
        assert_eq!(
            rewrite_command_no_prefixes("golangci-lint version", &[]),
            None
        );
    }

    // --- JS/TS tooling ---

    #[test]
    fn test_classify_lint() {
        let commands = vec![
            "npm exec biome",
            "npm exec eslint",
            "npm rum biome",
            "npm rum eslint",
            "npm rum lint",
            "npm run biome",
            "npm run eslint",
            "npm run lint",
            "npm run-script biome",
            "npm run-script eslint",
            "npm run-script lint",
            "npm urn biome",
            "npm urn eslint",
            "npm urn lint",
            "npm x biome",
            "npm x eslint",
            "pnpm dlx biome",
            "pnpm dlx eslint",
            "pnpm exec biome",
            "pnpm exec eslint",
            "pnpm run biome",
            "pnpm run eslint",
            "pnpm run lint",
            "pnpm run-script biome",
            "pnpm run-script eslint",
            "pnpm run-script lint",
            "npm biome",
            "npm eslint",
            "npm lint",
            "npx biome",
            "npx eslint",
            "npx lint",
            "pnpm biome",
            "pnpm eslint",
            "pnpm lint",
            "pnpx biome",
            "pnpx eslint",
            "pnpx lint",
            "biome",
            "eslint",
            "lint",
        ];
        for command in commands {
            assert!(
                matches!(
                    classify_command(command),
                    Classification::Supported {
                        rtk_equivalent: "rtk lint",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_lint() {
        let commands = vec![
            "npm exec biome",
            "npm exec eslint",
            "npm rum biome",
            "npm rum eslint",
            "npm rum lint",
            "npm run biome",
            "npm run eslint",
            "npm run lint",
            "npm run-script biome",
            "npm run-script eslint",
            "npm run-script lint",
            "npm urn biome",
            "npm urn eslint",
            "npm urn lint",
            "npm x biome",
            "npm x eslint",
            "pnpm dlx biome",
            "pnpm dlx eslint",
            "pnpm exec biome",
            "pnpm exec eslint",
            "pnpm run biome",
            "pnpm run eslint",
            "pnpm run lint",
            "pnpm run-script biome",
            "pnpm run-script eslint",
            "pnpm run-script lint",
            "npm biome",
            "npm eslint",
            "npm lint",
            "npx biome",
            "npx eslint",
            "npx lint",
            "pnpm biome",
            "pnpm eslint",
            "pnpm lint",
            "pnpx biome",
            "pnpx eslint",
            "pnpx lint",
            "biome",
            "eslint",
            "lint",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some("rtk lint".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_classify_jest() {
        let commands = vec![
            "jest run",
            "jest",
            "npm exec jest run",
            "npm exec jest",
            "npm jest run",
            "npm jest",
            "npm rum jest run",
            "npm rum jest",
            "npm run jest run",
            "npm run jest",
            "npm run-script jest run",
            "npm run-script jest",
            "npm urn jest run",
            "npm urn jest",
            "npm x jest run",
            "npm x jest",
            "npx jest run",
            "npx jest",
            "pnpm dlx jest run",
            "pnpm dlx jest",
            "pnpm exec jest run",
            "pnpm exec jest",
            "pnpm jest run",
            "pnpm jest",
            "pnpm run jest run",
            "pnpm run jest",
            "pnpm run-script jest run",
            "pnpm run-script jest",
            "pnpx jest run",
            "pnpx jest",
        ];
        for command in commands {
            assert!(
                matches!(
                    classify_command(command),
                    Classification::Supported {
                        rtk_equivalent: "rtk jest",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_jest() {
        let commands = vec![
            "jest run",
            "jest",
            "npm exec jest run",
            "npm exec jest",
            "npm jest run",
            "npm jest",
            "npm rum jest run",
            "npm rum jest",
            "npm run jest run",
            "npm run jest",
            "npm run-script jest run",
            "npm run-script jest",
            "npm urn jest run",
            "npm urn jest",
            "npm x jest run",
            "npm x jest",
            "npx jest run",
            "npx jest",
            "pnpm dlx jest run",
            "pnpm dlx jest",
            "pnpm exec jest run",
            "pnpm exec jest",
            "pnpm jest run",
            "pnpm jest",
            "pnpm run jest run",
            "pnpm run jest",
            "pnpm run-script jest run",
            "pnpm run-script jest",
            "pnpx jest run",
            "pnpx jest",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some("rtk jest".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_classify_vitest() {
        let commands = vec![
            "npm exec vitest run",
            "npm exec vitest",
            "npm rum vitest run",
            "npm rum vitest",
            "npm run vitest run",
            "npm run vitest",
            "npm run-script vitest run",
            "npm run-script vitest",
            "npm urn vitest run",
            "npm urn vitest",
            "npm vitest run",
            "npm vitest",
            "npm x vitest run",
            "npm x vitest",
            "npx vitest run",
            "npx vitest",
            "pnpm dlx vitest run",
            "pnpm dlx vitest",
            "pnpm exec vitest run",
            "pnpm exec vitest",
            "pnpm run vitest run",
            "pnpm run vitest",
            "pnpm run-script vitest run",
            "pnpm run-script vitest",
            "pnpm vitest run",
            "pnpm vitest",
            "pnpx vitest run",
            "pnpx vitest",
            "vitest run",
            "vitest",
        ];
        for command in commands {
            assert!(
                matches!(
                    classify_command(command),
                    Classification::Supported {
                        rtk_equivalent: "rtk vitest",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_vitest() {
        let commands = vec![
            "npm exec vitest run",
            "npm exec vitest",
            "npm rum vitest run",
            "npm rum vitest",
            "npm run vitest run",
            "npm run vitest",
            "npm run-script vitest run",
            "npm run-script vitest",
            "npm urn vitest run",
            "npm urn vitest",
            "npm vitest run",
            "npm vitest",
            "npm x vitest run",
            "npm x vitest",
            "npx vitest run",
            "npx vitest",
            "pnpm dlx vitest run",
            "pnpm dlx vitest",
            "pnpm exec vitest run",
            "pnpm exec vitest",
            "pnpm run vitest run",
            "pnpm run vitest",
            "pnpm run-script vitest run",
            "pnpm run-script vitest",
            "pnpm vitest run",
            "pnpm vitest",
            "pnpx vitest run",
            "pnpx vitest",
            "vitest run",
            "vitest",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                Some("rtk vitest".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_classify_prisma() {
        let commands = vec![
            "npm exec prisma",
            "npm rum prisma",
            "npm run prisma",
            "npm run-script prisma",
            "npm urn prisma",
            "npm x prisma",
            "pnpm dlx prisma",
            "pnpm exec prisma",
            "pnpm run prisma",
            "pnpm run-script prisma",
            "npm prisma",
            "npx prisma",
            "pnpm prisma",
            "pnpx prisma",
            "prisma",
        ];
        for command in commands {
            assert!(
                matches!(
                    classify_command(format!("{command} migrate dev").as_str()),
                    Classification::Supported {
                        rtk_equivalent: "rtk prisma",
                        ..
                    }
                ),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_prisma() {
        let commands = vec![
            "npm exec prisma",
            "npm rum prisma",
            "npm run prisma",
            "npm run-script prisma",
            "npm urn prisma",
            "npm x prisma",
            "pnpm dlx prisma",
            "pnpm exec prisma",
            "pnpm run prisma",
            "pnpm run-script prisma",
            "npm prisma",
            "npx prisma",
            "pnpm prisma",
            "pnpx prisma",
            "prisma",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(format!("{command} migrate dev").as_str(), &[]),
                Some("rtk prisma migrate dev".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_prettier() {
        let commands = vec![
            "npm exec prettier",
            "npm rum prettier",
            "npm run prettier",
            "npm run-script prettier",
            "npm urn prettier",
            "npm x prettier",
            "pnpm dlx prettier",
            "pnpm exec prettier",
            "pnpm run prettier",
            "pnpm run-script prettier",
            "npm prettier",
            "npx prettier",
            "pnpm prettier",
            "pnpx prettier",
            "prettier",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(format!("{command} --check src/").as_str(), &[]),
                Some("rtk prettier --check src/".into()),
                "Failed for command: {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_pnpm_command() {
        let commands = vec![
            "exec",
            "i",
            "install",
            "list",
            "ls",
            "outdated",
            "run",
            "run-script",
        ];
        for command in commands {
            assert_eq!(
                rewrite_command_no_prefixes(format!("pnpm {command}").as_str(), &[]),
                Some(format!("rtk pnpm {command}")),
                "Failed for command: pnpm {}",
                command
            );
        }
    }

    #[test]
    fn test_rewrite_npm_bare_subcommand() {
        let commands = vec!["run", "run-script", "test"];
        for command in commands {
            let expected = if command == "test" { " test" } else { "" };
            assert_eq!(
                rewrite_command_no_prefixes(format!("npm {command}").as_str(), &[]),
                Some(format!("rtk npm{expected}")),
                "Failed for bare command: npm {}",
                command
            );
        }
        assert_eq!(rewrite_command_no_prefixes("npm exec unknown", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("npm x unknown", &[]), None);
    }

    #[test]
    fn test_rewrite_npm_with_args() {
        assert_eq!(
            rewrite_command_no_prefixes("npm run build -- --profile", &[]),
            Some("rtk npm build -- --profile".to_string()),
            "rtk npm adds `run` itself, so the discovery rewrite must not duplicate it"
        );
        assert_eq!(
            rewrite_command_no_prefixes("npm run test", &[]),
            Some("rtk npm test".to_string()),
        );
        assert_eq!(
            rewrite_command_no_prefixes("npm exec vitest", &[]),
            Some("rtk vitest".to_string()),
        );
    }

    #[test]
    fn acceptance_gate_no_raw_for_package_test_aliases() {
        for (command, expected) in [
            ("npm test", "rtk npm test"),
            ("npm test -- --watch", "rtk npm test -- --watch"),
            ("npm run test -- --watch", "rtk npm test -- --watch"),
            ("npm run-script test", "rtk npm test"),
            ("npm test -- 'a b'", "rtk npm test -- 'a b'"),
            ("pnpm test", "rtk pnpm test"),
            ("pnpm test -- --watch", "rtk pnpm test -- --watch"),
            ("pnpm run test -- --watch", "rtk pnpm run test -- --watch"),
            ("pnpm run-script test", "rtk pnpm run-script test"),
            ("pnpm test -- 'a b'", "rtk pnpm test -- 'a b'"),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]).as_deref(),
                Some(expected),
                "package test alias remained raw or changed argv: {command}"
            );
        }
    }

    #[test]
    fn test_rewrite_npx() {
        assert_eq!(
            rewrite_command_no_prefixes("npx svgo", &[]),
            Some("rtk npx svgo".to_string()),
        );
    }

    // --- Gradle ---

    #[test]
    fn test_classify_gradlew() {
        assert!(matches!(
            classify_command("./gradlew assembleDebug"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_gradlew_no_dot_slash() {
        assert!(matches!(
            classify_command("gradlew build"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_gradlew_bat() {
        assert!(matches!(
            classify_command("gradlew.bat clean"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_gradle() {
        assert!(matches!(
            classify_command("gradle build"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_gradlew() {
        assert_eq!(
            rewrite_command_no_prefixes("./gradlew assembleDebug", &[]),
            Some("rtk gradlew assembleDebug".into())
        );
    }

    #[test]
    fn test_rewrite_gradlew_no_dot_slash() {
        assert_eq!(
            rewrite_command_no_prefixes("gradlew build", &[]),
            Some("rtk gradlew build".into())
        );
    }

    #[test]
    fn test_rewrite_gradlew_bat() {
        assert_eq!(
            rewrite_command_no_prefixes("gradlew.bat clean", &[]),
            Some("rtk gradlew clean".into())
        );
    }

    #[test]
    fn test_rewrite_gradle() {
        assert_eq!(
            rewrite_command_no_prefixes("gradle build", &[]),
            Some("rtk gradlew build".into())
        );
    }

    #[test]
    fn test_rewrite_gradlew_test_savings() {
        assert_eq!(
            classify_command("./gradlew test"),
            Classification::Supported {
                rtk_equivalent: "rtk gradlew",
                category: "Build",
                estimated_savings_pct: 90.0,
                status: RtkStatus::Existing,
            }
        );
    }

    // --- Maven ---

    #[test]
    fn test_classify_mvn_test() {
        assert!(matches!(
            classify_command("mvn test"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_integration_test() {
        assert!(matches!(
            classify_command("mvn integration-test"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_flags_before_goal() {
        assert!(matches!(
            classify_command("mvn -B -DskipTests=false clean install"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvnw_wrapper() {
        assert!(matches!(
            classify_command("./mvnw verify"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvnw_cmd_wrapper() {
        assert!(matches!(
            classify_command("mvnw.cmd package"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_clean_bypassed() {
        // `clean` deliberately excluded from the alternation to avoid 0-overhead fork.
        assert!(!matches!(
            classify_command("mvn clean"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_site_bypassed() {
        assert!(!matches!(
            classify_command("mvn site"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_plugin_goal_bypassed() {
        assert!(!matches!(
            classify_command("mvn dependency:tree"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_bare_bypassed() {
        assert!(!matches!(
            classify_command("mvn"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_classify_mvn_version_bypassed() {
        assert!(!matches!(
            classify_command("mvn --version"),
            Classification::Supported {
                rtk_equivalent: "rtk mvn",
                ..
            }
        ));
    }

    #[test]
    fn test_rewrite_mvn_clean_install() {
        assert_eq!(
            rewrite_command_no_prefixes("mvn -B clean install", &[]),
            Some("rtk mvn -B clean install".into())
        );
    }

    #[test]
    fn test_rewrite_mvnw_test() {
        assert_eq!(
            rewrite_command_no_prefixes("./mvnw test", &[]),
            Some("rtk mvn test".into())
        );
    }

    // --- Compound operator edge cases ---

    #[test]
    fn test_rewrite_compound_or() {
        // `||` fallback: left rewritten, right rewritten
        assert_eq!(
            rewrite_command_no_prefixes("cargo test || cargo build", &[]),
            Some("rtk cargo test || rtk cargo build".into())
        );
    }

    #[test]
    fn test_rewrite_compound_semicolon() {
        assert_eq!(
            rewrite_command_no_prefixes("git status; cargo test", &[]),
            Some("rtk git status; rtk cargo test".into())
        );
    }

    #[test]
    fn test_rewrite_compound_pipe_raw_filter() {
        // Producers stay raw; only a pipeline-safe final stage is rewritten.
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | grep FAILED", &[]),
            Some("cargo test | rtk grep FAILED".into())
        );
    }

    #[test]
    fn test_rewrite_compound_pipe_git_grep() {
        assert_eq!(
            rewrite_command_no_prefixes("git log -10 | grep feat", &[]),
            Some("git log -10 | rtk grep feat".into())
        );
    }

    #[test]
    fn test_rewrite_compound_four_segments() {
        assert_eq!(
            rewrite_command_no_prefixes(
                "cargo fmt --all && cargo clippy && cargo test && git status",
                &[]
            ),
            Some(
                "rtk cargo fmt --all && rtk cargo clippy && rtk cargo test && rtk git status"
                    .into()
            )
        );
    }

    #[test]
    fn test_rewrite_compound_mixed_supported_unsupported() {
        // unsupported segments stay raw
        assert_eq!(
            rewrite_command_no_prefixes("cargo test && htop", &[]),
            Some("rtk cargo test && htop".into())
        );
    }

    #[test]
    fn test_rewrite_compound_all_unsupported_returns_none() {
        // No rewrite at all: returns None
        assert_eq!(rewrite_command_no_prefixes("htop && top", &[]), None);
    }

    // --- sudo / env prefix + rewrite ---

    #[test]
    fn test_sudo_is_never_rewritten() {
        // Elevation was granted to `docker`, not to the engine. Rewriting here
        // would run the engine as root and leave root-owned state in a
        // user-owned data root.
        assert_eq!(rewrite_command_no_prefixes("sudo docker ps", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("doas docker ps", &[]), None);
        assert_eq!(rewrite_command_no_prefixes("pkexec docker ps", &[]), None);
        assert_eq!(
            rewrite_command_no_prefixes("/usr/bin/sudo docker ps", &[]),
            None
        );
    }

    #[test]
    fn test_sudo_behind_env_assignments_is_still_refused() {
        // `ENV_PREFIX` swallows `sudo`, `env` and `VAR=value` as one run, so an
        // elevation that is not the first word used to survive the guard and be
        // rewritten anyway.
        for command in [
            "SUDO_ASKPASS=/bin/true sudo docker ps",
            "env sudo docker ps",
            "FOO=1 env sudo docker ps",
            "env /usr/bin/sudo docker ps",
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]),
                None,
                "elevation survived the guard in: {command}"
            );
        }
    }

    #[test]
    fn test_elevator_word_in_arguments_does_not_block_a_rewrite() {
        // The scan stops at the first real command word, so an elevator name
        // that appears only as an argument is not treated as a prefix.
        assert_eq!(
            rewrite_command_no_prefixes("git commit -m 'run sudo later'", &[]),
            Some("rtk git commit -m 'run sudo later'".into())
        );
    }

    #[test]
    fn test_sudo_lookalike_words_still_rewrite() {
        // Only the elevation word itself bails; a command that merely starts
        // with the same letters is ordinary.
        assert_eq!(
            rewrite_command_no_prefixes("sudoku docker ps", &[]),
            None,
            "unknown binary has no rtk equivalent"
        );
        assert_eq!(
            rewrite_command_no_prefixes("docker ps", &[]),
            Some("rtk docker ps".into())
        );
    }

    #[test]
    fn test_sudo_attribution_is_privileged_and_unavoidable() {
        let attribution =
            super::canonical_attribution("sudo docker ps", &RewriteOutcome::NoEquivalent)
                .expect("privileged prefix must be attributed");
        assert_eq!(attribution.class, EvasionClass::E11PrivilegedPrefix);
        assert!(!attribution.avoidable);
    }

    #[test]
    fn test_rewrite_env_var_prefix() {
        assert_eq!(
            rewrite_command_no_prefixes("GIT_SSH_COMMAND=ssh git push origin main", &[]),
            Some("GIT_SSH_COMMAND=ssh rtk git push origin main".into())
        );
    }

    // --- find with native flags ---

    #[test]
    fn test_rewrite_find_with_flags() {
        assert_eq!(
            rewrite_command_no_prefixes("find . -name '*.rs' -type f", &[]),
            Some("rtk find . -name '*.rs' -type f".into())
        );
    }

    #[test]
    fn test_all_rules_are_complete() {
        for rule in RULES {
            assert!(
                !rule.pattern.is_empty(),
                "Rule '{}' has empty pattern",
                rule.rtk_cmd
            );
            assert!(!rule.rtk_cmd.is_empty(), "Rule with empty rtk_cmd found");
            assert!(
                rule.rtk_cmd.starts_with("rtk "),
                "rtk_cmd '{}' must start with 'rtk '",
                rule.rtk_cmd
            );
            assert!(
                !rule.rewrite_prefixes.is_empty(),
                "Rule '{}' has no rewrite_prefixes",
                rule.rtk_cmd
            );
        }
    }

    // --- exclude_commands (#243) ---

    #[test]
    fn test_rewrite_excludes_curl() {
        let excluded = vec!["curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("curl https://api.example.com/health", &excluded),
            None
        );
    }

    #[test]
    fn test_rewrite_exclude_does_not_affect_other_commands() {
        let excluded = vec!["curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("git status", &excluded),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_empty_excludes_rewrites_curl() {
        let excluded: Vec<String> = vec![];
        assert!(rewrite_command_no_prefixes("curl https://api.example.com", &excluded).is_some());
    }

    #[test]
    fn test_rewrite_compound_partial_exclude() {
        // curl excluded but git still rewrites
        let excluded = vec!["curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("git status && curl https://api.example.com", &excluded),
            Some("rtk git status && curl https://api.example.com".into())
        );
    }

    #[test]
    fn test_exclude_commands_applies_to_head_and_tail() {
        // head/tail/sed/nl are routed ahead of the generic rule table, which is
        // where exclusions are normally applied.
        assert_eq!(
            rewrite_command_no_prefixes("head -20 README.md", &[]),
            Some("rtk read README.md --head-lines 20".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("head -20 README.md", &["head".to_string()]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("tail -20 README.md", &["tail".to_string()]),
            None
        );
        assert_eq!(
            rewrite_command_no_prefixes("sed -n '1,3p' README.md", &["sed".to_string()]),
            None
        );
    }

    #[test]
    fn test_exclude_env_prefixed_command() {
        let excluded = vec!["psql".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("PGPASSWORD=postgres psql -h localhost", &excluded),
            None
        );
    }

    #[test]
    fn test_exclude_subcommand_pattern() {
        let excluded = vec!["git push".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("git push origin main", &excluded),
            None
        );
    }

    #[test]
    fn test_exclude_regex_pattern() {
        let excluded = vec!["^curl".to_string()];
        assert_eq!(
            rewrite_command_no_prefixes("curl http://example.com", &excluded),
            None
        );
    }

    #[test]
    fn test_exclude_invalid_regex_fallback() {
        let excluded = vec!["curl[".to_string()];
        assert!(rewrite_command_no_prefixes("curl http://example.com", &excluded).is_some());
    }

    #[test]
    fn test_exclude_does_not_substring_match() {
        let excluded = vec!["go".to_string()];
        assert!(rewrite_command_no_prefixes("golangci-lint run ./...", &excluded).is_some());
    }

    #[test]
    fn test_exclude_does_not_match_hyphenated_command() {
        let excluded = vec!["golangci".to_string()];
        assert!(rewrite_command_no_prefixes("golangci-lint run ./...", &excluded).is_some());
    }

    #[test]
    fn test_exclude_empty_pattern_ignored() {
        let excluded = vec!["".to_string()];
        assert!(rewrite_command_no_prefixes("git status", &excluded).is_some());
    }

    #[test]
    fn test_exclude_bare_anchor_ignored() {
        let excluded = vec!["^".to_string()];
        assert!(rewrite_command_no_prefixes("git status", &excluded).is_some());
    }

    #[test]
    fn test_all_patterns_are_valid_regex() {
        use regex::Regex;
        for (i, rule) in RULES.iter().enumerate() {
            assert!(
                Regex::new(rule.pattern).is_ok(),
                "RULES[{i}] ({}) has invalid pattern '{}'",
                rule.rtk_cmd,
                rule.pattern
            );
        }
    }

    // --- #196: gh --json/--jq/--template passthrough ---

    #[test]
    fn test_rewrite_gh_json_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("gh pr list --json number,title", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_gh_jq_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("gh pr list --json number --jq '.[].number'", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_gh_template_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("gh pr view 42 --template '{{.title}}'", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_gh_api_json_skipped() {
        assert_eq!(
            rewrite_command_no_prefixes("gh api repos/owner/repo --jq '.name'", &[]),
            None
        );
    }

    #[test]
    fn test_rewrite_gh_without_json_still_works() {
        assert_eq!(
            rewrite_command_no_prefixes("gh pr list", &[]),
            Some("rtk gh pr list".into())
        );
    }

    // --- #508: RTK_DISABLED detection helpers ---

    #[test]
    fn test_cmd_has_rtk_disabled_prefix() {
        assert!(cmd_has_rtk_disabled_prefix("RTK_DISABLED=1 git status"));
        assert!(cmd_has_rtk_disabled_prefix(
            "FOO=1 RTK_DISABLED=1 cargo test"
        ));
        assert!(cmd_has_rtk_disabled_prefix(
            "RTK_DISABLED=true git log --oneline"
        ));
        assert!(!cmd_has_rtk_disabled_prefix("git status"));
        assert!(!cmd_has_rtk_disabled_prefix("rtk git status"));
        assert!(!cmd_has_rtk_disabled_prefix("SOME_VAR=1 git status"));
    }

    #[test]
    fn test_strip_disabled_prefix() {
        assert_eq!(
            strip_disabled_prefix("RTK_DISABLED=1 git status"),
            ("RTK_DISABLED=1 ", "git status")
        );
        assert_eq!(
            strip_disabled_prefix("FOO=1 RTK_DISABLED=1 cargo test"),
            ("FOO=1 RTK_DISABLED=1 ", "cargo test")
        );
        assert_eq!(strip_disabled_prefix("git status"), ("", "git status"));
    }

    // --- #485: absolute path normalization ---

    #[test]
    fn test_classify_absolute_path_grep() {
        assert_eq!(
            classify_command("/usr/bin/grep -rni pattern"),
            Classification::Supported {
                rtk_equivalent: "rtk grep",
                category: "Files",
                estimated_savings_pct: 75.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_absolute_path_ls() {
        assert_eq!(
            classify_command("/bin/ls -la"),
            Classification::Supported {
                rtk_equivalent: "rtk ls",
                category: "Files",
                estimated_savings_pct: 65.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_absolute_path_git() {
        let git = path_executable("git").expect("git must be on PATH");
        assert_eq!(
            classify_command(&format!("{} status", git.display())),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_absolute_path_no_args() {
        // /usr/bin/find alone → still classified
        assert_eq!(
            classify_command("/usr/bin/find ."),
            Classification::Supported {
                rtk_equivalent: "rtk find",
                category: "Files",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_strip_absolute_path_helper() {
        assert_eq!(strip_absolute_path("/usr/bin/grep -rn foo"), "grep -rn foo");
        assert_eq!(strip_absolute_path("/bin/ls -la"), "ls -la");
        assert_eq!(strip_absolute_path("grep -rn foo"), "grep -rn foo");
        let git = path_executable("git").expect("git must be on PATH");
        assert_eq!(strip_absolute_path(&git.display().to_string()), "git");
        assert_eq!(
            strip_absolute_path("./scripts/cat README.md"),
            "./scripts/cat README.md"
        );
    }

    // --- #163: git global options ---

    #[test]
    fn test_classify_git_with_dash_c_path() {
        assert_eq!(
            classify_command("git -C /tmp status"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_git_no_pager_log() {
        assert_eq!(
            classify_command("git --no-pager log -5"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_git_git_dir() {
        assert_eq!(
            classify_command("git --git-dir /tmp/.git status"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_git_dash_c() {
        assert_eq!(
            rewrite_command_no_prefixes("git -C /tmp status", &[]),
            Some("rtk git -C /tmp status".to_string())
        );
    }

    #[test]
    fn test_rewrite_git_no_pager() {
        assert_eq!(
            rewrite_command_no_prefixes("git --no-pager log -5", &[]),
            Some("rtk git --no-pager log -5".to_string())
        );
    }

    #[test]
    fn test_strip_git_global_opts_helper() {
        assert_eq!(strip_git_global_opts("git -C /tmp status"), "git status");
        assert_eq!(strip_git_global_opts("git --no-pager log"), "git log");
        assert_eq!(strip_git_global_opts("git status"), "git status");
        assert_eq!(strip_git_global_opts("cargo test"), "cargo test");
    }

    #[test]
    fn test_strip_golangci_global_opts_helper() {
        assert_eq!(
            strip_golangci_global_opts("golangci-lint -v run ./..."),
            "golangci-lint run ./..."
        );
        assert_eq!(
            strip_golangci_global_opts("golangci-lint --color never run ./..."),
            "golangci-lint run ./..."
        );
        assert_eq!(
            strip_golangci_global_opts("golangci-lint --color=never run ./..."),
            "golangci-lint run ./..."
        );
        assert_eq!(
            strip_golangci_global_opts("golangci-lint --config=foo.yml run ./..."),
            "golangci-lint run ./..."
        );
        assert_eq!(
            strip_golangci_global_opts("golangci-lint version"),
            "golangci-lint version"
        );
        assert_eq!(strip_golangci_global_opts("cargo test"), "cargo test");
    }

    // --- #wc: wc filter was silently ignored by the hook ---

    #[test]
    fn test_classify_wc_supported() {
        // BUG: "wc " was in IGNORED_PREFIXES despite wc_cmd.rs having a full filter.
        // This test documents the bug: it must FAIL before the fix and PASS after.
        assert_eq!(
            classify_command("wc -l src/main.rs"),
            Classification::Supported {
                rtk_equivalent: "rtk wc",
                category: "Files",
                estimated_savings_pct: 60.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_classify_wc_multi_file() {
        assert_eq!(
            classify_command("wc src/*.rs"),
            Classification::Supported {
                rtk_equivalent: "rtk wc",
                category: "Files",
                estimated_savings_pct: 60.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_wc() {
        assert_eq!(
            rewrite_command_no_prefixes("wc -l src/main.rs", &[]),
            Some("rtk wc -l src/main.rs".into())
        );
    }

    #[test]
    fn test_rewrite_wc_multi_file() {
        assert_eq!(
            rewrite_command_no_prefixes("wc src/*.rs", &[]),
            Some("rtk wc src/*.rs".into())
        );
    }

    #[test]
    fn test_classify_command_substitution_passthrough() {
        assert_eq!(
            classify_command("git log $(git rev-parse HEAD~1)"),
            Classification::Supported {
                rtk_equivalent: "rtk git",
                category: "Git",
                estimated_savings_pct: 70.0,
                status: RtkStatus::Existing,
            }
        );
    }

    #[test]
    fn test_rewrite_command_substitution_passthrough() {
        assert_eq!(
            rewrite_command_no_prefixes("git log $(git rev-parse HEAD~1)", &[]),
            Some("rtk git log $(git rev-parse HEAD~1)".into())
        );
    }

    #[test]
    fn test_split_command_substitution_no_split() {
        assert_eq!(
            split_command_chain("git log $(git rev-parse HEAD~1)"),
            vec!["git log $(git rev-parse HEAD~1)"]
        );
    }

    #[test]
    fn test_shell_prefix_noglob() {
        assert_eq!(
            rewrite_command_no_prefixes("noglob git status", &[]),
            Some("noglob rtk git status".into())
        );
    }

    #[test]
    fn test_shell_prefix_command() {
        assert_eq!(
            rewrite_command_no_prefixes("command git status", &[]),
            Some("command rtk git status".into())
        );
    }

    #[test]
    fn test_shell_prefix_builtin_exec_nocorrect() {
        assert_eq!(
            rewrite_command_no_prefixes("builtin git status", &[]),
            Some("builtin rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("exec git status", &[]),
            Some("exec rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("nocorrect git status", &[]),
            Some("nocorrect rtk git status".into())
        );
    }

    #[test]
    fn test_shell_prefix_unknown_inner() {
        assert_eq!(
            rewrite_command_no_prefixes("noglob unknown_cmd --flag", &[]),
            None
        );
    }

    // --- transparent_prefixes tests ---

    #[test]
    fn test_transparent_prefix_strips_and_reprepends() {
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec -- git status", &[], &prefixes),
            Some("shadowenv exec -- rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefix_with_test_runner() {
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec -- cargo test", &[], &prefixes),
            Some("shadowenv exec -- rtk cargo test".into())
        );
    }

    #[test]
    fn test_transparent_prefix_unknown_inner_returns_none() {
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec -- htop", &[], &prefixes),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_not_matched_is_passthrough() {
        // Without the prefix configured, the wrapper breaks routing.
        assert_eq!(
            super::rewrite_command("shadowenv exec -- git status", &[], &[]),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_composed_with_builtin() {
        // `noglob shadowenv exec -- git status` — builtin layer strips noglob,
        // user layer strips shadowenv exec --, inner `git status` routes.
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("noglob shadowenv exec -- git status", &[], &prefixes),
            Some("noglob shadowenv exec -- rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefix_composed_with_env_prefix() {
        let prefixes = vec!["bundle exec".to_string()];
        assert_eq!(
            super::rewrite_command("RAILS_ENV=test bundle exec git status", &[], &prefixes),
            Some("RAILS_ENV=test bundle exec rtk git status".into())
        );
    }

    #[test]
    fn test_env_prefix_composed_with_builtin() {
        // The builtin prefix composes, but an elevation prefix in front of it
        // still stops the rewrite.
        assert_eq!(
            rewrite_command_no_prefixes("noglob git status", &[]),
            Some("noglob rtk git status".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("sudo noglob git status", &[]),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_multiple_configured() {
        let prefixes = vec!["shadowenv exec --".to_string(), "direnv exec .".to_string()];
        assert_eq!(
            super::rewrite_command("direnv exec . git status", &[], &prefixes),
            Some("direnv exec . rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefixes_normalize_once() {
        let prefixes = vec![
            "  docker exec mycontainer  ".to_string(),
            "".to_string(),
            "docker".to_string(),
            "docker exec mycontainer".to_string(),
        ];
        assert_eq!(
            normalize_transparent_prefixes(&prefixes),
            vec!["docker exec mycontainer".to_string(), "docker".to_string()]
        );
    }

    #[test]
    fn test_transparent_prefix_overlapping_entries_use_longest_match() {
        let prefixes = vec!["docker".to_string(), "docker exec app".to_string()];
        assert_eq!(
            super::rewrite_command("docker exec app git status", &[], &prefixes),
            Some("docker exec app rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefix_whole_word_matching() {
        // A prefix `"foo"` must NOT match `"foobar git status"`.
        let prefixes = vec!["foo".to_string()];
        assert_eq!(
            super::rewrite_command("foobar git status", &[], &prefixes),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_empty_rest_returns_none() {
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec --", &[], &prefixes),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_empty_entry_is_skipped() {
        // A blank entry in the config should not cause spurious matches or panics.
        let prefixes = vec!["".to_string(), "   ".to_string()];
        assert_eq!(
            super::rewrite_command("git status", &[], &prefixes),
            Some("rtk git status".into())
        );
    }

    #[test]
    fn test_transparent_prefix_inside_compound() {
        // Each segment of `&&` / `;` should independently get prefix-stripped.
        let prefixes = vec!["shadowenv exec --".to_string()];
        assert_eq!(
            super::rewrite_command(
                "shadowenv exec -- git status && shadowenv exec -- cargo test",
                &[],
                &prefixes
            ),
            Some("shadowenv exec -- rtk git status && shadowenv exec -- rtk cargo test".into())
        );
    }

    #[test]
    fn test_transparent_prefix_respects_excluded() {
        // An excluded inner command should still produce no rewrite even behind
        // a transparent prefix.
        let prefixes = vec!["shadowenv exec --".to_string()];
        let excluded = vec!["git".to_string()];
        assert_eq!(
            super::rewrite_command("shadowenv exec -- git status", &excluded, &prefixes),
            None
        );
    }

    #[test]
    fn test_transparent_prefix_recursion_bounded() {
        // A prefix that could recurse forever (e.g. one that maps to itself)
        // must terminate once MAX_PREFIX_DEPTH is reached.
        let prefixes = vec!["wrap".to_string()];
        let mut cmd = String::new();
        for _ in 0..(MAX_PREFIX_DEPTH + 2) {
            cmd.push_str("wrap ");
        }
        cmd.push_str("git status");
        // Doesn't matter exactly what it returns — just that it doesn't stack-
        // overflow or loop forever. Exercise the code path.
        let _ = super::rewrite_command(&cmd, &[], &prefixes);
    }

    #[test]
    fn test_python3_m_pytest() {
        assert_eq!(
            rewrite_command_no_prefixes("python3 -m pytest tests/", &[]),
            Some("rtk pytest tests/".into())
        );
    }

    #[test]
    fn test_pip_show() {
        assert_eq!(
            rewrite_command_no_prefixes("pip show flask", &[]),
            Some("rtk pip show flask".into())
        );
    }

    #[test]
    fn test_gt_graphite() {
        assert_eq!(
            rewrite_command_no_prefixes("gt log", &[]),
            Some("rtk gt log".into())
        );
    }

    #[test]
    fn test_command_no_longer_ignored() {
        assert_ne!(
            classify_command("command git status"),
            Classification::Ignored
        );
    }

    #[test]
    fn acceptance_gate_rewrites_managed_commands_inside_shell_wrappers() {
        for (command, expected) in [
            (
                "/bin/sh -c 'git status --short'",
                "/bin/sh -c 'rtk git status --short'",
            ),
            ("bash -lc 'bun run check'", "bash -lc 'rtk bun run check'"),
            (
                "env CI=1 sh -c 'head -20 README.md'",
                "env CI=1 sh -c 'rtk read README.md --head-lines 20'",
            ),
            (
                "/usr/bin/env CI=1 sh -c 'git status --short'",
                "/usr/bin/env CI=1 sh -c 'rtk git status --short'",
            ),
            (
                "sh -c 'tail -n 20 README.md'",
                "sh -c 'rtk read README.md --tail-lines 20'",
            ),
            (
                "sh -c 'sed -n 4,8p README.md'",
                "sh -c 'rtk read README.md --from 4 --to 8'",
            ),
            ("sh -c 'nl -ba README.md'", "sh -c 'rtk read README.md -n'"),
            (
                "sh -c 'bash -lc \"git status --short\"'",
                "sh -c 'bash -lc \"rtk git status --short\"'",
            ),
        ] {
            assert_eq!(
                rewrite_command_no_prefixes(command, &[]).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn acceptance_gate_preserves_quoted_file_arguments_inside_shell_wrappers() {
        assert_eq!(
            rewrite_command_no_prefixes("sh -c 'head -20 \"file with spaces.md\"'", &[]),
            Some("sh -c 'rtk read \"file with spaces.md\" --head-lines 20'".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("sh -c 'sed -n 4,8p \"file with spaces.md\"'", &[]),
            Some("sh -c 'rtk read \"file with spaces.md\" --from 4 --to 8'".into())
        );
        assert_eq!(
            rewrite_command_no_prefixes("sh -c 'sed -n 8,4p README.md'", &[]),
            None
        );
    }

    #[test]
    fn acceptance_gate_marks_malformed_or_too_deep_shell_wrappers_ambiguous() {
        assert_eq!(
            rewrite_command_outcome("sh -c 'git status", &[], &[]),
            RewriteOutcome::AmbiguousShell
        );
        let mut nested = "git status".to_owned();
        for _ in 0..=MAX_PREFIX_DEPTH {
            nested = format!("sh -c '{nested}'");
        }
        assert_eq!(
            rewrite_command_outcome(&nested, &[], &[]),
            RewriteOutcome::AmbiguousShell
        );
    }

    #[test]
    fn acceptance_gate_allows_shell_workflows_without_managed_equivalents() {
        for command in [
            "sh -c 'python3 scripts/migrate.py'",
            "bash -lc 'python3 scripts/build_artifact.py --output result.bin'",
            "sh -c 'printf exact > artifact.txt'",
        ] {
            assert_eq!(
                rewrite_command_outcome(command, &[], &[]),
                RewriteOutcome::NoEquivalent,
                "workflow was blocked: {command}"
            );
        }
    }

    #[test]
    fn pipeline_without_filtered_equivalent_is_not_avoidable() {
        let command = "for file in *.txt; do printf '%s\\n' \"$file\"; done";
        let outcome = rewrite_command_outcome(command, &[], &[]);
        let attribution = canonical_attribution(command, &outcome).expect("pipeline attribution");

        assert_eq!(outcome, RewriteOutcome::NoEquivalent);
        assert_eq!(attribution.class, EvasionClass::E5PipelineOrRedirect);
        assert!(!attribution.avoidable);
    }

    #[test]
    fn interpreter_operations_without_an_equivalent_do_not_require_optimizer_approval() {
        for command in [
            "python -c 'print(open(\"README.md\").read())'",
            "python3 -c 'import json; print(json.load(open(\"data.json\")))'",
            "python -c 'import subprocess; subprocess.run(\"git status --short\", shell=True)'",
            "python3 - <<'PY'\nprint(open('README.md').read())\nPY",
        ] {
            assert_eq!(
                rewrite_command_outcome(command, &[], &[]),
                RewriteOutcome::NoEquivalent,
                "optimizer added a denial for an authorized native workflow: {command}"
            );
        }
    }

    #[test]
    fn read_only_diagnostics_and_native_readers_do_not_add_optimizer_approval() {
        let command = "sqlite3 -readonly /tmp/ledger/hzr.sqlite 'SELECT count(*) FROM commands'";
        assert_eq!(
            rewrite_command_outcome(command, &[], &[]),
            RewriteOutcome::Rewritten("rtk sqlite3 /tmp/ledger/hzr.sqlite 'SELECT count(*) FROM commands' --max-rows 50 --max-tokens 2048".into())
        );
        let command = "python3 -c 'print(open(\"README.md\").read())'";
        let outcome = rewrite_command_outcome(command, &[], &[]);
        assert_eq!(outcome, RewriteOutcome::NoEquivalent);
        let attribution = canonical_attribution(command, &outcome).expect("reader attribution");
        assert!(!attribution.avoidable);
        assert_eq!(attribution.tier, EnforcementTier::T0TransparentRewrite);
        assert_eq!(
            rewrite_command_outcome("sqlite3 /tmp/data.db 'DELETE FROM commands'", &[], &[]),
            RewriteOutcome::PolicyAsk
        );
    }

    #[test]
    fn acceptance_gate_arbitrary_python_computation_remains_usable() {
        for command in [
            "python -c 'print(sum(range(100)))'",
            "python3 scripts/migrate.py --apply",
            "python3 scripts/build_artifact.py --output result.bin",
        ] {
            assert_eq!(
                rewrite_command_outcome(command, &[], &[]),
                RewriteOutcome::NoEquivalent,
                "legitimate computation was blocked: {command}"
            );
        }
    }

    #[test]
    fn acceptance_gate_byte_fidelity_only_proxies_after_canonical_classification() {
        assert_eq!(
            rewrite_command_outcome_with_fidelity("rg -n needle src", &[], &[], true),
            RewriteOutcome::ByteFidelityProxy
        );
        assert_eq!(
            rewrite_command_outcome_with_fidelity("cat artifact.bin", &[], &[], true),
            RewriteOutcome::ByteFidelityProxy
        );
        assert_eq!(
            rewrite_command_outcome_with_fidelity("python3 scripts/migrate.py", &[], &[], true),
            RewriteOutcome::NoEquivalent
        );
        assert_eq!(
            rewrite_command_outcome_with_fidelity("sh -c 'git status", &[], &[], true),
            RewriteOutcome::AmbiguousShell
        );
    }

    // --- Pipe + operator rewrite ---

    #[test]
    fn test_rewrite_pipe_then_and() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | head -5 && git stash", &[]),
            Some("rtk git log | head -5 && rtk git stash".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_then_semicolon() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | head; git status", &[]),
            Some("rtk cargo test | head; rtk git status".into())
        );
    }

    #[test]
    fn test_rewrite_pipe_then_or() {
        assert_eq!(
            rewrite_command_no_prefixes("cargo test | grep FAIL || git stash", &[]),
            Some("cargo test | rtk grep FAIL || rtk git stash".into())
        );
    }

    #[test]
    fn test_rewrite_env_pipe_then_and() {
        assert_eq!(
            rewrite_command_no_prefixes(
                "RUST_BACKTRACE=1 cargo test 2>&1 | grep FAILED && git stash",
                &[]
            ),
            Some("RUST_BACKTRACE=1 cargo test 2>&1 | rtk grep FAILED && rtk git stash".into())
        );
    }

    #[test]
    fn test_rewrite_and_then_pipe() {
        assert_eq!(
            rewrite_command_no_prefixes("git status && cargo test | grep FAIL", &[]),
            Some("rtk git status && cargo test | rtk grep FAIL".into())
        );
    }

    #[test]
    fn test_rewrite_multi_pipe_then_and() {
        assert_eq!(
            rewrite_command_no_prefixes("git log | head | tail && git status", &[]),
            Some("rtk git log | head | tail && rtk git status".into())
        );
    }

    // --- line-continuation handling (issue #1564) -------------------

    #[test]
    fn test_rewrite_leading_backslash_newline() {
        // The exact reproduction from #1564: a leading `\<NL>` made
        // the matcher see `\` as the command and bail out.
        assert_eq!(
            rewrite_command_no_prefixes("\\\ngit diff HEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_rewrite_leading_backslash_crlf() {
        // CRLF line ending — same shape, Windows shells / Git Bash.
        assert_eq!(
            rewrite_command_no_prefixes("\\\r\ngit diff HEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_rewrite_internal_backslash_newline() {
        // Embedded line continuation between subcommand and args:
        // `git diff \<NL>HEAD~1` is exactly equivalent to
        // `git diff HEAD~1` per bash semantics.
        assert_eq!(
            rewrite_command_no_prefixes("git diff \\\nHEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_rewrite_backslash_newline_with_indent() {
        // Continuation followed by indentation — also collapsed.
        assert_eq!(
            rewrite_command_no_prefixes("git \\\n    diff HEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_rewrite_no_line_continuation_unchanged() {
        // Sanity check: a command without any `\<NL>` should match
        // unchanged. This pins that the normalization step does not
        // regress the no-op fast path.
        assert_eq!(
            rewrite_command_no_prefixes("git diff HEAD~1", &[]),
            Some("rtk git diff HEAD~1".into())
        );
    }

    #[test]
    fn test_collapse_line_continuations_no_op() {
        // Helper-level: no continuations → returns Borrowed (no
        // allocation). We can only spot-check the equality here, but
        // the `Cow::Borrowed` variant is implied by `replace_all`
        // when no replacement occurs.
        assert_eq!(
            collapse_line_continuations("git diff HEAD~1"),
            std::borrow::Cow::<str>::Borrowed("git diff HEAD~1"),
        );
    }

    #[test]
    fn test_collapse_line_continuations_quote_and_escape_aware() {
        // Внутри одинарных кавычек `\<NL>` не трогается.
        assert_eq!(
            collapse_line_continuations("echo 'a\\\nb'"),
            std::borrow::Cow::<str>::Borrowed("echo 'a\\\nb'")
        );
        // Экранированный слэш `\\<NL>` не является переносом строки.
        assert_eq!(
            collapse_line_continuations("echo foo\\\\\ngit status"),
            std::borrow::Cow::<str>::Borrowed("echo foo\\\\\ngit status")
        );
        // Склейка слова `git\<NL>status` не вставляет пробел (в bash это `gitstatus`).
        assert_eq!(collapse_line_continuations("git\\\nstatus"), "gitstatus");
        assert_eq!(rewrite_command_no_prefixes("git\\\nstatus", &[]), None);
        // Внутри двойных кавычек `\<NL>` просто удаляется без изменения соседних пробелов.
        assert_eq!(
            collapse_line_continuations("echo \"a\\\nb\""),
            "echo \"ab\""
        );
    }
    // 1.1.0 (US-008, upstream 05e7f801 + 5e92ea47): the author's text between commands survives.
    #[test]
    fn rewrite_copies_the_text_between_segments() {
        for (input, expected) in [
            ("ls -la  &&  ls", "rtk ls -la  &&  rtk ls"),
            ("ls ; ls", "rtk ls ; rtk ls"),
            ("ls;ls", "rtk ls;rtk ls"),
            ("git status||git log -3", "rtk git status||rtk git log -3"),
            ("git log -5  |  head -3", "rtk git log -5  |  head -3"),
            (
                "cargo build  &  git status",
                "rtk cargo build  &  rtk git status",
            ),
        ] {
            assert_eq!(
                rewrite_command(input, &[], &[]).as_deref(),
                Some(expected),
                "{input}"
            );
        }
        // `;;` stays one terminator: never `; ;`.
        let case = rewrite_command("git status; case x in a) echo 1;; esac", &[], &[]);
        if let Some(rewritten) = case {
            assert!(rewritten.contains("echo 1;; esac"), "{rewritten}");
        }
    }
}
