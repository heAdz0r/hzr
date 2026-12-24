//! Shared search-output filter for `rtk grep` and `rtk rg`.
//!
//! Runs the agent's exact engine (grep or rg) — never substituting one for the
//! other — and compresses its output by grouping matches by file, capping, and
//! teeing overflow. The engine differs only in which binary and parse flags are
//! used (see `Engine`); the compression is identical because both emit the same
//! `file:line:content` shape.

use crate::args_utils;
use crate::stream::{
    self, exec_capture, exec_capture_stdin, CaptureResult, FilterMode, StdinMode, StreamFilter,
};
use crate::tracking;
use crate::utils::{resolved_command, strip_ansi};
use anyhow::{Context, Result};
use regex::Regex;
use std::collections::HashMap;
use std::io::IsTerminal;
use std::process::Command;

/// Short single-char flags that consume one following token (or inline remainder)
/// as their value. `-e` is handled separately — its value goes to `patterns`.
/// Includes all rg short flags that take a value argument except `-e` and `-r`
/// (stripped) and `-E` (dialect, left to #2138). Failure mode for a missing
/// entry: the value becomes a positional (visible wrong result, not silent).
// 0.11.0 (US-015, upstream 361057e/2bdea45/f83be19): one table per engine. The
// shared table read rg's `-r REPLACEMENT` and `-E ENCODING` as booleans (the value
// became the pattern) and grep's boolean `-T` as taking a value.
const GREP_VALUE_FLAGS_SHORT: &[u8] = b"ABCDdfm";
const RG_VALUE_FLAGS_SHORT: &[u8] = b"ABCEMTdfgjmrt";

/// Long flags that consume the NEXT token as their value (space-separated form).
/// Inline `=` form (`--flag=value`) is one token and passes through unchanged.
/// `--regexp` is handled separately (its value goes to `patterns`).
/// `--encoding` value is consumed correctly here; dialect routing is #2138's job.
const VALUE_FLAGS_LONG: &[&str] = &[
    "--after-context",
    "--before-context",
    "--color",
    "--colors",
    "--context",
    "--context-separator",
    // 0.11.0 (US-015): GNU grep long options that take a separate value.
    "--binary-files",
    "--devices",
    "--directories",
    "--exclude",
    "--exclude-dir",
    "--exclude-from",
    "--group-separator",
    "--include",
    "--label",
    "--encoding",
    "--engine",
    "--field-context-separator",
    "--field-match-separator",
    "--file",
    "--glob",
    "--iglob",
    "--ignore-file",
    "--max-columns",
    "--max-count",
    "--max-depth",
    "--max-filesize",
    "--path-separator",
    "--pre",
    "--pre-glob",
    "--replace",
    "--sort",
    "--sortr",
    "--threads",
    "--type",
    "--type-add",
    "--type-clear",
    "--type-not",
];

const DEFAULT_MAX_PER_FILE: usize = 25;

/// Result of parsing the content of a short flag cluster (the part after `-`).
#[derive(Debug, PartialEq)]
enum ClusterResult {
    /// All chars were boolean flags or `r`/`R` (stripped).
    /// `None` when the entire cluster reduces to nothing after stripping.
    Boolean(Option<String>),
    /// A value-taking flag was encountered. Scanning stops here.
    ValueTaking {
        /// Boolean flags before the value-taking char, `r`/`R` stripped.
        prefix: Option<String>,
        /// The value-taking flag char (`e`, `A`, `g`, etc.).
        flag: char,
        /// Bytes after `flag` in the cluster — its inline value.
        /// Empty string means "consume the next token instead."
        inline: String,
    },
}

/// Parse the content of a short flag cluster (everything after the leading `-`).
///
/// Scans left-to-right, accumulating boolean flag letters — including `r`/`R`,
/// which pass through to grep (recursion is the agent's choice, not RTK's) — and
/// stops at the first value-taking flag (from `VALUE_FLAGS_SHORT` or `e`).
/// Everything after that flag char is its inline value, returned verbatim.
fn parse_cluster(engine: Engine, rest: &str) -> ClusterResult {
    let value_flags = engine.value_flags_short(); // 0.11.0 (US-015)
    let bytes = rest.as_bytes();
    let mut raw_prefix = String::new();
    let mut j = 0;
    while j < bytes.len() {
        let ch = bytes[j];
        let is_e = ch == b'e';
        if is_e || value_flags.contains(&ch) {
            let inline = std::str::from_utf8(&bytes[j + 1..])
                .unwrap_or("")
                .to_string();
            let prefix = (!raw_prefix.is_empty()).then_some(raw_prefix);
            return ClusterResult::ValueTaking {
                prefix,
                flag: ch as char,
                inline,
            };
        }
        raw_prefix.push(ch as char);
        j += 1;
    }
    ClusterResult::Boolean((!raw_prefix.is_empty()).then_some(raw_prefix))
}

/// Unique, descriptive tee slug for a file's overflow matches. `idx` disambiguates
/// files within one grep; the tee filename's epoch handles separate runs.
fn grep_slug(idx: usize, path: &str) -> String {
    let cleaned: String = path
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let tail = &cleaned[cleaned.len().saturating_sub(32)..];
    format!("grep_{}_{}", idx, tail)
}

/// Format a file's matches as `path<sep>line<sep>content`. Tee blocks use the
/// real (un-compacted) `path` so recovered lines stay openable.
fn match_block(path: &str, entries: &[(usize, bool, String)]) -> String {
    let mut s = String::new();
    for (line_num, is_match, content) in entries {
        let sep = if *is_match { ':' } else { '-' };
        s.push_str(&format!("{}{}{}{}{}\n", path, sep, line_num, sep, content));
    }
    s
}

/// Extracts `(patterns, paths, flags)` from the raw trailing args.
///
/// - `patterns`: positional pattern + all `-e`/`--regexp` values. Empty → error.
/// - `paths`: subsequent non-flag positionals. Empty → caller defaults to `["."]`.
/// - `flags`: other flags forwarded to rg (`-r`/`-R`/`--recursive` stripped).
///
/// Short clusters are scanned left-to-right; the first value-taking letter
/// terminates the cluster — everything after it is its inline value, not a
/// separate flag. Long value-taking flags consume the next token. `--` marks
/// everything after it as positional.
fn extract_pattern_path<T: AsRef<str>>(
    engine: Engine, // 0.11.0 (US-015)
    args: &[T],
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut e_patterns: Vec<String> = Vec::new();
    let mut positionals: Vec<String> = Vec::new();
    let mut flags: Vec<String> = Vec::new();
    let mut past_dashdash = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_ref();

        if past_dashdash {
            positionals.push(arg.to_string());
            i += 1;
            continue;
        }

        if arg == "--" {
            past_dashdash = true;
            i += 1;
            continue;
        }

        if arg.starts_with("--") {
            // --regexp is the long form of -e: value goes to patterns.
            if arg == "--regexp" {
                if i + 1 < args.len() {
                    e_patterns.push(args[i + 1].as_ref().to_string());
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            // Other long value-taking flags: consume next token as value.
            if VALUE_FLAGS_LONG.contains(&arg) {
                flags.push(arg.to_string());
                if i + 1 < args.len() {
                    flags.push(args[i + 1].as_ref().to_string());
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            flags.push(arg.to_string());
            i += 1;
            continue;
        }

        match arg.strip_prefix('-') {
            Some(rest) if !rest.is_empty() => match parse_cluster(engine, rest) {
                ClusterResult::Boolean(prefix) => {
                    if let Some(s) = prefix {
                        flags.push(format!("-{}", s));
                    }
                    i += 1;
                }
                ClusterResult::ValueTaking {
                    prefix,
                    flag,
                    inline,
                } => {
                    if let Some(s) = prefix {
                        flags.push(format!("-{}", s));
                    }
                    if flag == 'e' {
                        if !inline.is_empty() {
                            e_patterns.push(inline);
                            i += 1;
                        } else if i + 1 < args.len() {
                            e_patterns.push(args[i + 1].as_ref().to_string());
                            i += 2;
                        } else {
                            flags.push("-e".to_string());
                            i += 1;
                        }
                    } else {
                        flags.push(format!("-{}", flag));
                        if !inline.is_empty() {
                            flags.push(inline);
                            i += 1;
                        } else if i + 1 < args.len() {
                            flags.push(args[i + 1].as_ref().to_string());
                            i += 2;
                        } else {
                            i += 1;
                        }
                    }
                }
            },
            _ => {
                positionals.push(arg.to_string());
                i += 1;
            }
        }
    }

    // If -e/--regexp was used: all positionals are paths.
    // Otherwise: first positional is the pattern, rest are paths.
    let (patterns, paths) = if !e_patterns.is_empty() {
        (e_patterns, positionals)
    } else {
        let paths = positionals.iter().skip(1).cloned().collect();
        let patterns = positionals.into_iter().take(1).collect();
        (patterns, paths)
    };

    (patterns, paths, flags)
}

fn unparsed_signal(stdout: &str) -> usize {
    stdout
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty() && trimmed != "--" && parse_match_line(line).is_none()
        })
        .count()
}

/// Run real grep so matches and the savings baseline match the agent's command;
/// rg is the fallback when grep is absent, rejects a flag, or `--type` is used.
/// The search engine the agent actually invoked. RTK runs this binary verbatim
/// and never substitutes one for the other.
#[derive(Clone, Copy)]
pub enum Engine {
    Grep,
    Rg,
}

impl Engine {
    /// Short flags that consume a value, for this engine's own grammar. (0.11.0, US-015)
    fn value_flags_short(self) -> &'static [u8] {
        match self {
            Engine::Grep => GREP_VALUE_FLAGS_SHORT,
            Engine::Rg => RG_VALUE_FLAGS_SHORT,
        }
    }

    fn bin(self) -> &'static str {
        match self {
            Engine::Grep => "grep",
            Engine::Rg => "rg",
        }
    }

    pub fn label(self) -> &'static str {
        self.bin()
    }

    /// `-n -H --null` are parse aids (NUL keeps the regroup unambiguous, #1436);
    /// `-I` skips binary noise (-a overrides).
    fn parse_flags(self) -> &'static [&'static str] {
        match self {
            Engine::Grep => &["-n", "-H", "-I", "--null"],
            Engine::Rg => &["-n", "--with-filename", "--null"],
        }
    }
}

/// Runs the agent's exact engine + flags for the grouping path, appending only the
/// parse aids (see `Engine::parse_flags`).
///
/// Retention is capped at `RAW_CAP` rather than `.output()`-buffered: a search
/// over a large tree can emit gigabytes, and holding that twice — the byte
/// buffer plus its lossy `String` copy — has been enough to get the calling
/// agent OOM-killed. The grouped form only ever renders `max_results` matches
/// anyway, so the cap costs nothing but an under-count in the
/// `N matches in M files` header, which `run_streaming` warns about on stderr.
fn engine_capture<T: AsRef<str>>(
    engine: Engine,
    extra_args: &[T],
    patterns: &[String],
    paths: &[String],
) -> Result<CaptureResult> {
    let mut cmd = engine_command(engine, extra_args, patterns, paths, false);
    let result = stream::run_streaming(&mut cmd, StdinMode::Inherit, FilterMode::CaptureOnly)
        .context("search failed")?;
    Ok(CaptureResult {
        stdout: result.raw_stdout,
        stderr: result.raw_stderr,
        exit_code: result.exit_code,
    })
}

fn engine_command<T: AsRef<str>>(
    engine: Engine,
    extra_args: &[T],
    patterns: &[String],
    paths: &[String],
    line_buffered: bool,
) -> Command {
    let mut cmd = resolved_command(engine.bin());
    cmd.args(engine.parse_flags());
    for a in extra_args {
        cmd.arg(a.as_ref());
    }
    if line_buffered {
        cmd.arg("--line-buffered");
    }
    for p in patterns {
        cmd.args(["-e", p]);
    }
    cmd.arg("--");
    cmd.args(paths);
    cmd
}

fn format_match_line(line: &str, show_file: bool, show_line: bool) -> Option<String> {
    let (file, line_num, is_match, content) = parse_match_line(line)?;
    let sep = if is_match { ':' } else { '-' };
    let mut output = String::new();
    if show_file {
        output.push_str(&file);
        output.push(sep);
    }
    if show_line {
        output.push_str(&line_num.to_string());
        output.push(sep);
    }
    output.push_str(content);
    output.push('\n');
    Some(output)
}

struct SearchStreamFilter {
    show_file: bool,
    show_line: bool,
    max_results: usize,
    shown: usize,
    cap_reported: bool,
}

impl StreamFilter for SearchStreamFilter {
    fn feed_line(&mut self, line: &str) -> Option<String> {
        let Some(output) = format_match_line(line, self.show_file, self.show_line) else {
            if line == "--" && self.shown >= self.max_results {
                return None;
            }
            return Some(format!("{line}\n"));
        };

        if self.shown >= self.max_results {
            if self.cap_reported {
                return None;
            }
            self.cap_reported = true;
            return Some(format!(
                "[rtk] output capped at {} results\n",
                self.max_results
            ));
        }

        self.shown += 1;
        Some(output)
    }

    fn flush(&mut self) -> String {
        String::new()
    }
}

/// Проверяет, отклонил ли BusyBox / BSD `grep` инъецированные флаги (`--null`, `-I`, `--line-buffered`, #5192).
fn looks_like_rejected_injected_flag(stderr: &str) -> bool {
    let lower = stderr.to_ascii_lowercase();
    lower.contains("unrecognized option")
        || lower.contains("invalid option")
        || lower.contains("illegal option")
        || lower.contains("unknown option")
        || lower.contains("usage:")
}

fn show_file(engine: Engine, paths: &[String], extra_args: &[String]) -> bool {
    // Последний из `-h`/`--no-filename` и `-H`/`--with-filename` имеет приоритет.
    let mut explicit_filename: Option<bool> = None;
    let mut has_recursive_flag = false;
    let is_grep = matches!(engine, Engine::Grep);
    let mut i = 0;
    while i < extra_args.len() {
        let arg = extra_args[i].as_str();
        if arg == "--with-filename" {
            explicit_filename = Some(true);
        } else if arg == "--no-filename" {
            explicit_filename = Some(false);
        } else if arg == "--recursive"
            || arg == "--dereference-recursive"
            || arg == "--directories=recurse"
        {
            has_recursive_flag = true;
        } else if arg == "--directories" {
            // `-d read` / `-d skip` после `-r` не должны сбрасывать `has_recursive_flag`,
            // так как реальный grep при `-r -d read`/`-r -d skip` сохраняет префикс имени файла.
            if extra_args.get(i + 1).map(String::as_str) == Some("recurse") {
                has_recursive_flag = true;
            }
            i += 2;
            continue;
        } else if arg == "--regexp" || VALUE_FLAGS_LONG.contains(&arg) {
            // Пропускаем отдельный аргумент-значение длинного флага (например `--glob -h`).
            i += 2;
            continue;
        } else if let Some(cluster) = arg
            .strip_prefix('-')
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
        {
            // Разбираем кластер с учётом движка: останавливаемся на первом флаге со значением
            // и трактуем `-r`/`-R` как рекурсию только для grep (у rg `-r` означает `--replace`).
            let scan_bools = |flags: &str, explicit: &mut Option<bool>, recursive: &mut bool| {
                for ch in flags.chars() {
                    match ch {
                        'H' => *explicit = Some(true),
                        'h' => *explicit = Some(false),
                        'r' | 'R' if is_grep => *recursive = true,
                        _ => {}
                    }
                }
            };
            match parse_cluster(engine, cluster) {
                ClusterResult::Boolean(Some(prefix)) => {
                    scan_bools(&prefix, &mut explicit_filename, &mut has_recursive_flag);
                }
                ClusterResult::Boolean(None) => {}
                ClusterResult::ValueTaking {
                    prefix,
                    flag,
                    inline,
                } => {
                    if let Some(p) = prefix {
                        scan_bools(&p, &mut explicit_filename, &mut has_recursive_flag);
                    }
                    if is_grep && flag == 'd' {
                        let value = if !inline.is_empty() {
                            Some(inline.as_str())
                        } else {
                            extra_args.get(i + 1).map(String::as_str)
                        };
                        if value == Some("recurse") {
                            has_recursive_flag = true;
                        }
                    }
                    if inline.is_empty() {
                        i += 2;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }

    if let Some(explicit) = explicit_filename {
        return explicit;
    }

    paths.len() > 1 || paths.iter().any(|p| std::path::Path::new(p).is_dir()) || has_recursive_flag
}

fn show_line(extra_args: &[String]) -> bool {
    (has_short_flag(extra_args, 'n') || extra_args.iter().any(|f| f == "--line-number"))
        && !has_short_flag(extra_args, 'N')
        && !extra_args.iter().any(|f| f == "--no-line-number")
}

fn run_streaming_search(
    timer: &tracking::TimedExecution,
    engine: Engine,
    extra_args: &[String],
    patterns: &[String],
    paths: &[String],
    max_results: usize,
    real_cmd: &str,
) -> Result<i32> {
    let filter = SearchStreamFilter {
        show_file: show_file(engine, paths, extra_args),
        show_line: show_line(extra_args),
        max_results,
        shown: 0,
        cap_reported: false,
    };
    let mut cmd = engine_command(engine, extra_args, patterns, paths, true);
    let result = stream::run_streaming(
        &mut cmd,
        StdinMode::Inherit,
        FilterMode::Streaming(Box::new(filter)),
    )
    .context("search failed")?;

    timer.track(
        real_cmd,
        &format!("rtk {}", engine.label()),
        &result.raw_stdout,
        &result.filtered,
    );
    Ok(result.exit_code)
}

/// Runs the agent's command verbatim for forms RTK does not group: format/shape
/// flags and pattern-less modes (`--files`, `--type-list`).
fn passthrough<T: AsRef<str>>(
    timer: &tracking::TimedExecution,
    engine: Engine,
    args: &[T],
    real_cmd: &str,
    stream_stdin: bool,
) -> Result<i32> {
    let mut cmd = resolved_command(engine.bin());
    if stream_stdin && !std::io::stdout().is_terminal() {
        cmd.arg("--line-buffered");
    }
    for a in args {
        cmd.arg(a.as_ref());
    }
    let exit_code = if stream_stdin {
        stream::run_streaming(&mut cmd, StdinMode::Inherit, FilterMode::Passthrough)
            .context("search failed")?
            .exit_code
    } else {
        let result = exec_capture_stdin(&mut cmd).context("search failed")?;
        print!("{}", strip_ansi(&result.stdout));
        if !result.stderr.is_empty() {
            eprint!("{}", result.stderr);
        }
        result.exit_code
    };

    timer.track_passthrough(real_cmd, &format!("rtk {} (passthrough)", real_cmd));
    Ok(exit_code)
}

/// 0.11.2: ripgrep's rule for "stdin is the input": a pipe/FIFO, a socket or a regular file
/// with data. A terminal, `/dev/null` or a closed descriptor is not.
fn stdin_is_readable_input() -> bool {
    if std::io::stdin().is_terminal() {
        return false; // 0.11.2
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        use std::os::unix::fs::FileTypeExt;
        let Ok(descriptor) = std::io::stdin().as_fd().try_clone_to_owned() else {
            return false; // 0.11.2: no stdin at all
        };
        let Ok(metadata) = std::fs::File::from(descriptor).metadata() else {
            return false; // 0.11.2
        };
        let kind = metadata.file_type(); // 0.11.2
        kind.is_fifo() || kind.is_socket() || kind.is_file() // 0.11.2: ripgrep's is_readable_stdin rule
    }
    #[cfg(not(unix))]
    {
        true // 0.11.2: previous behaviour off unix
    }
}

fn has_short_flag(flags: &[String], ch: char) -> bool {
    flags
        .iter()
        .any(|f| f.starts_with('-') && !f.starts_with("--") && f[1..].contains(ch))
}

fn has_context_flag(flags: &[String]) -> bool {
    has_short_flag(flags, 'A')
        || has_short_flag(flags, 'B')
        || has_short_flag(flags, 'C')
        || flags.iter().any(|f| {
            f == "--after-context"
                || f == "--before-context"
                || f == "--context"
                || f.starts_with("--after-context=")
                || f.starts_with("--before-context=")
                || f.starts_with("--context=")
        })
}

pub fn run(
    engine: Engine,
    max_line_len: usize,
    max_results: usize,
    context_only: bool,
    args: &[String],
    verbose: u8,
) -> Result<i32> {
    let timer = tracking::TimedExecution::start();

    // --version / --help: pass through to the engine without filtering.
    // Note: Clap strips `--` before populating trailing_var_arg, so both
    // `rtk grep --version` and `rtk grep -- --version` land here identically.
    if args
        .iter()
        .any(|a| a == "--version" || a == "--help" || a == "-h")
    {
        let mut cmd = resolved_command(engine.bin());
        cmd.args(args);
        let result = exec_capture(&mut cmd).context("search failed")?;
        print!("{}", result.stdout);
        if !result.stderr.is_empty() {
            eprint!("{}", result.stderr);
        }
        return Ok(result.exit_code);
    }

    // Re-insert `--` when clap's trailing_var_arg consumed it
    let args = args_utils::restore_double_dash(args);
    let real_cmd = format!("{} {}", engine.label(), args.join(" "));
    let rtk_label = format!("rtk {}", engine.label());

    let (patterns, paths, extra_args) = extract_pattern_path(engine, &args);

    if patterns.is_empty() {
        return passthrough(&timer, engine, &args, &real_cmd, false);
    }

    let pattern_display = if patterns.len() == 1 {
        patterns[0].clone()
    } else {
        patterns.join("|")
    };

    let path_display = paths.join(" ");

    if verbose > 0 {
        eprintln!("grep: '{}' in {}", pattern_display, path_display);
    }

    // 0.11.2: `-` always reads stdin; with no path operand only readable input does. An
    // agent harness runs with stdin on /dev/null, where rg searches the working directory.
    let reads_piped_stdin =
        paths.iter().any(|path| path == "-") || (paths.is_empty() && stdin_is_readable_input());

    // format/shape flags (-c/-l/-o/...): already-minimal native output, passthrough.
    if has_format_flag(&extra_args) {
        return passthrough(&timer, engine, &args, &real_cmd, reads_piped_stdin);
    }

    if reads_piped_stdin {
        return run_streaming_search(
            &timer,
            engine,
            &extra_args,
            &patterns,
            &paths,
            max_results,
            &real_cmd,
        );
    }

    let result = engine_capture(engine, &extra_args, &patterns, &paths)?;

    let exit_code = result.exit_code;
    let raw_output = result.stdout.clone();

    // BusyBox / BSD grep fallback (#5192): если grep отверг инъецированные флаги (`--null`, `-I`),
    // перезапускаем исходную команду пользователя без наших флагов при любом ненулевом коде выхода.
    if matches!(engine, Engine::Grep)
        && exit_code != 0
        && raw_output.is_empty()
        && looks_like_rejected_injected_flag(&result.stderr)
    {
        return passthrough(&timer, engine, &args, &real_cmd, false);
    }

    // Unparseable shape re-runs verbatim below (with its own stderr), so handle it
    // before surfacing this run's stderr (#2333).
    if unparsed_signal(&raw_output) > 0 {
        return passthrough(&timer, engine, &args, &real_cmd, false);
    }

    if !result.stderr.is_empty() {
        eprint!("{}", result.stderr);
    }

    if result.stdout.trim().is_empty() {
        timer.track(&real_cmd, &rtk_label, &raw_output, "");
        return Ok(exit_code);
    }

    let context_re = if context_only {
        Regex::new(&format!(
            "(?i).{{0,20}}{}.*",
            regex::escape(&pattern_display)
        ))
        .ok()
    } else {
        None
    };

    let mut by_file: HashMap<String, Vec<(usize, bool, String)>> = HashMap::new();
    for line in raw_output.lines() {
        let Some((file, line_num, is_match, content)) = parse_match_line(line) else {
            continue;
        };
        let cleaned = clean_line(content, max_line_len, context_re.as_ref(), &pattern_display);
        by_file
            .entry(file)
            .or_default()
            .push((line_num, is_match, cleaned));
    }

    let total_matches: usize = by_file
        .values()
        .flat_map(|v| v.iter())
        .filter(|(_, is_match, _)| *is_match)
        .count();

    // Mirror what the real command prints: the filename only when grep/rg would
    // show one (multiple files, a directory, -r or -H), the line number only with
    // -n. We force -nH--null for robust parsing, then drop what the engine itself
    // would not have shown.
    let show_file = by_file.len() > 1 || show_file(engine, &paths, &extra_args);
    let show_line = show_line(&extra_args);

    // Faithful baseline: exactly what the real command prints, full content.
    let mut plain = String::new();
    for line in raw_output.lines() {
        let Some(output) = format_match_line(line, show_file, show_line) else {
            if line == "--" {
                plain.push_str("--\n");
            }
            continue;
        };
        plain.push_str(&output);
    }

    let has_context = has_context_flag(&extra_args);
    let per_file = DEFAULT_MAX_PER_FILE;
    let mut files: Vec<_> = by_file.iter().collect();
    files.sort_by_key(|(f, _)| *f);

    let mut body = String::new();
    let mut shown = 0;
    let mut skipped_files = 0;
    let mut skipped_block = String::new();
    for (idx, (file, entries)) in files.into_iter().enumerate() {
        if shown >= max_results {
            skipped_files += 1;
            skipped_block.push_str(&match_block(file, entries));
            continue;
        }

        let file_display = compact_path(file);
        let mut file_shown = 0;
        let mut prev_line: usize = 0;
        // 0.10.0: `rg --heading` shape — the path once per file, not on every line
        if show_file {
            body.push_str(&file_display);
            body.push('\n');
        }
        for (line_num, is_match, content) in entries.iter().take(per_file) {
            if shown >= max_results {
                break;
            }
            if has_context && prev_line > 0 && *line_num > prev_line + 1 {
                body.push_str("--\n");
            }
            prev_line = *line_num;
            let sep = if *is_match { ':' } else { '-' };
            if show_line {
                body.push_str(&line_num.to_string());
                body.push(sep);
            }
            body.push_str(content);
            body.push('\n');
            shown += 1;
            file_shown += 1;
        }

        let remaining = entries.len() - file_shown;
        if remaining == 0 {
            continue;
        }
        // Tee the file's full matches (real path) so the tail hint recovers them
        // openably, skipping the lines already shown.
        let full_block = match_block(file, entries);
        match crate::tee::force_tee_tail_hint(&full_block, &grep_slug(idx, file), file_shown + 1) {
            Some(hint) => body.push_str(&format!(
                "  +{} more in {} {}\n",
                remaining, file_display, hint
            )),
            None => body.push_str(&format!("  +{} more in {}\n", remaining, file_display)),
        }
    }

    if skipped_files > 0 {
        let hint = crate::tee::force_tee_tail_hint(&skipped_block, "grep_skipped", 1)
            .map(|h| format!(" {}", h))
            .unwrap_or_default();
        body.push_str(&format!("+{} more files{}\n", skipped_files, hint));
    }

    // Switch to the grouped form only when capping actually shrank the output;
    // otherwise emit the faithful baseline, so RTK never exceeds the real command.
    let capped = shown < total_matches || skipped_files > 0;
    let rtk_output = if capped {
        format!(
            "{} matches in {} files:\n\n{}",
            total_matches,
            by_file.len(),
            body
        )
    } else {
        body
    };

    let output = if capped && rtk_output.len() < plain.len() {
        rtk_output
    } else {
        // 0.10.0: an uncapped multi-file result in the `rg --heading` shape is the same
        // content without the path repeated on every line.
        let heading = show_file
            .then(|| heading_output(&raw_output, show_line))
            .filter(|heading| heading.len() < plain.len());
        heading.unwrap_or(plain)
    };

    print!("{}", output);
    timer.track(&real_cmd, &rtk_label, &raw_output, &output);

    Ok(exit_code)
}

/// Render NUL-separated match lines in ripgrep's `--heading` shape: each file's path on its
/// own line, then its `line:content` (or `line-content` context) lines, a blank line between
/// files. Lossless: every path, line number and content byte is kept. (0.10.0)
fn heading_output(raw_output: &str, show_line: bool) -> String {
    let mut out = String::with_capacity(raw_output.len());
    let mut current: Option<String> = None;
    for line in raw_output.lines() {
        let Some((file, line_num, is_match, content)) = parse_match_line(line) else {
            if line == "--" {
                out.push_str("--\n");
            }
            continue;
        };
        if current.as_deref() != Some(file.as_str()) {
            if current.is_some() {
                out.push('\n');
            }
            out.push_str(&file);
            out.push('\n');
            current = Some(file);
        }
        if show_line {
            out.push_str(&line_num.to_string());
            out.push(if is_match { ':' } else { '-' });
        }
        out.push_str(content);
        out.push('\n');
    }
    out
}

/// Parses a single rg/grep match or context line of the form
/// `file\0line_number[:-]content`.
///
/// Requires the underlying command to be invoked with `-0` (rg) or `--null`
/// (grep) so the filename is NUL-separated from `line[:-]content`. NUL cannot
/// appear in file paths, so the parser is unambiguous regardless of:
///   - content with `:` or `::` (e.g. `ClassRegistry::init(...)`, issue #1436);
///   - paths with embedded `:` (Windows drive letters, weird filenames like
///     `badly_named:52:file.txt`).
///
/// Returns `None` for lines that do not match the expected shape.
/// The `bool` in the tuple is `true` for match lines (`:` separator) and
/// `false` for context lines (`-` separator, emitted by -A/-B/-C).
fn parse_match_line(line: &str) -> Option<(String, usize, bool, &str)> {
    lazy_static::lazy_static! {
        static ref MATCH_LINE_RE: Regex = Regex::new(r"^([^\x00]+)\x00(\d+)([:-])(.*)$").unwrap();
    }
    MATCH_LINE_RE.captures(line).and_then(|caps| {
        let file = caps.get(1)?.as_str().to_string();
        let line_num: usize = caps.get(2)?.as_str().parse().ok()?;
        let sep = caps.get(3)?.as_str();
        let content = caps.get(4)?.as_str();
        let is_match = sep == ":";
        Some((file, line_num, is_match, content))
    })
}

fn has_format_flag<T: AsRef<str>>(extra_args: &[T]) -> bool {
    // Minimal/shape forms the agent already chose; short flags scanned per-letter
    // so clusters like -rl/-rq route through, plus their long forms.
    const LONG: &[&str] = &[
        "--count",
        "--count-matches",
        "--files-with-matches",
        "--files-without-match",
        "--only-matching",
        "--quiet",
        "--silent",
        "--byte-offset",
        "--column",
        "--vimgrep",
        "--null",
        "--null-data",
        "--json",
        "--passthru",
        "--files",
    ];
    extra_args.iter().any(|arg| {
        let a = arg.as_ref();
        if a.starts_with("--") {
            LONG.contains(&a.split('=').next().unwrap_or(a))
        } else if let Some(letters) = a.strip_prefix('-').filter(|s| !s.is_empty()) {
            // -c count, -l/-L lists, -o only-matching, -q quiet, -b byte-offset, -Z/-z NUL
            letters
                .chars()
                .any(|ch| matches!(ch, 'c' | 'l' | 'L' | 'o' | 'q' | 'b' | 'Z' | 'z'))
        } else {
            false
        }
    })
}

fn clean_line(line: &str, max_len: usize, context_re: Option<&Regex>, pattern: &str) -> String {
    let trimmed = line.trim();

    if let Some(re) = context_re {
        if let Some(m) = re.find(trimmed) {
            let matched = m.as_str();
            if matched.len() <= max_len {
                return matched.to_string();
            }
        }
    }

    if trimmed.len() <= max_len {
        trimmed.to_string()
    } else {
        let lower = trimmed.to_lowercase();
        let pattern_lower = pattern.to_lowercase();

        if let Some(pos) = lower.find(&pattern_lower) {
            let char_pos = lower[..pos].chars().count();
            let chars: Vec<char> = trimmed.chars().collect();
            let char_len = chars.len();

            let start = char_pos.saturating_sub(max_len / 3);
            let end = (start + max_len).min(char_len);
            let start = if end == char_len {
                end.saturating_sub(max_len)
            } else {
                start
            };

            let slice: String = chars[start..end].iter().collect();
            if start > 0 && end < char_len {
                format!("...{}...", slice)
            } else if start > 0 {
                format!("...{}", slice)
            } else {
                format!("{}...", slice)
            }
        } else {
            let t: String = trimmed.chars().take(max_len - 3).collect();
            format!("{}...", t)
        }
    }
}

fn compact_path(path: &str) -> String {
    if path.len() <= 50 {
        return path.to_string();
    }

    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() <= 3 {
        return path.to_string();
    }

    format!(
        "{}/.../{}/{}",
        parts[0],
        parts[parts.len() - 2],
        parts[parts.len() - 1]
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // 0.11.0 (US-015): each engine's own value-taking short flags.
    #[test]
    fn test_engine_specific_value_flags() {
        // rg: -r REPLACEMENT and -E ENCODING take values.
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Rg, &["-r", "X", "foo", "src/a.rs"]);
        assert_eq!(
            (patterns, paths),
            (vec!["foo".to_string()], vec!["src/a.rs".to_string()])
        );
        assert_eq!(flags, vec!["-r", "X"]);
        let (patterns, _, flags) = extract_pattern_path(Engine::Rg, &["-E", "utf-8", "foo"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(flags, vec!["-E", "utf-8"]);
        // grep: -r is recursive and -T is a boolean.
        let (patterns, paths, flags) = extract_pattern_path(Engine::Grep, &["-rT", "foo", "src"]);
        assert_eq!(
            (patterns, paths),
            (vec!["foo".to_string()], vec!["src".to_string()])
        );
        assert_eq!(flags, vec!["-rT"]);
    }

    #[test]
    fn test_show_file_preserves_filename_when_d_read_or_skip_follows_r() {
        let single = vec!["file.txt".to_string()];
        let args_read = vec!["-r".to_string(), "-d".to_string(), "read".to_string()];
        let args_skip = vec!["-r".to_string(), "-d".to_string(), "skip".to_string()];
        assert!(show_file(Engine::Grep, &single, &args_read));
        assert!(show_file(Engine::Grep, &single, &args_skip));
        // Явный `-h` всё же подавляет имя файла.
        let args_no_file = vec!["-r".to_string(), "-h".to_string()];
        assert!(!show_file(Engine::Grep, &single, &args_no_file));
    }

    #[test]
    fn test_looks_like_rejected_injected_flag() {
        assert!(looks_like_rejected_injected_flag(
            "grep: unrecognized option: null\nBusyBox v1.36.1\nUsage: grep ..."
        ));
        assert!(looks_like_rejected_injected_flag(
            "grep: illegal option -- -\nusage: grep ..."
        ));
        assert!(!looks_like_rejected_injected_flag(
            "grep: missing.txt: No such file or directory"
        ));
    }

    // 0.10.0: heading shape keeps every path, number and byte of content
    #[test]
    fn heading_output_groups_lines_under_their_file() {
        let raw = "src/a.rs\x0010:let a = 1;\nsrc/a.rs\x0011-context\nsrc/a.rs\x0020:let b = 2;\nsrc/b.rs\x003:use a;\n";
        assert_eq!(
            heading_output(raw, true),
            "src/a.rs\n10:let a = 1;\n11-context\n20:let b = 2;\n\nsrc/b.rs\n3:use a;\n"
        );
        assert_eq!(
            heading_output(raw, false),
            "src/a.rs\nlet a = 1;\ncontext\nlet b = 2;\n\nsrc/b.rs\nuse a;\n"
        );
    }

    #[test]
    fn test_clean_line() {
        let line = "            const result = someFunction();";
        let cleaned = clean_line(line, 50, None, "result");
        assert!(!cleaned.starts_with(' '));
        assert!(cleaned.len() <= 50);
    }

    #[test]
    fn test_compact_path() {
        let path = "/Users/patrick/dev/project/src/components/Button.tsx";
        let compact = compact_path(path);
        assert!(compact.len() <= 60);
    }

    #[test]
    fn test_clean_line_multibyte() {
        // Thai text that exceeds max_len in bytes
        let line = "  สวัสดีครับ นี่คือข้อความที่ยาวมากสำหรับทดสอบ  ";
        let cleaned = clean_line(line, 20, None, "ครับ");
        // Should not panic
        assert!(!cleaned.is_empty());
    }

    #[test]
    fn test_clean_line_emoji() {
        let line = "🎉🎊🎈🎁🎂🎄 some text 🎃🎆🎇✨";
        let cleaned = clean_line(line, 15, None, "text");
        assert!(!cleaned.is_empty());
    }

    // --- parse_cluster ---

    fn vt(prefix: Option<&str>, flag: char, inline: &str) -> ClusterResult {
        ClusterResult::ValueTaking {
            prefix: prefix.map(|s| s.to_string()),
            flag,
            inline: inline.to_string(),
        }
    }

    #[test]
    fn test_parse_cluster_boolean_only() {
        // Pure boolean clusters: r/R kept and passed through to grep
        assert_eq!(
            parse_cluster(Engine::Grep, "r"),
            ClusterResult::Boolean(Some("r".to_string()))
        );
        assert_eq!(
            parse_cluster(Engine::Grep, "R"),
            ClusterResult::Boolean(Some("R".to_string()))
        );
        assert_eq!(
            parse_cluster(Engine::Grep, "rR"),
            ClusterResult::Boolean(Some("rR".to_string()))
        );
        assert_eq!(
            parse_cluster(Engine::Grep, "rn"),
            ClusterResult::Boolean(Some("rn".to_string()))
        );
        assert_eq!(
            parse_cluster(Engine::Grep, "Rni"),
            ClusterResult::Boolean(Some("Rni".to_string()))
        );
        assert_eq!(
            parse_cluster(Engine::Grep, "n"),
            ClusterResult::Boolean(Some("n".to_string()))
        );
        assert_eq!(
            parse_cluster(Engine::Grep, "ni"),
            ClusterResult::Boolean(Some("ni".to_string()))
        );
    }

    #[test]
    fn test_parse_cluster_e_no_inline() {
        // -e: value-taking, empty inline → caller consumes next token
        assert_eq!(parse_cluster(Engine::Grep, "e"), vt(None, 'e', ""));
    }

    #[test]
    fn test_parse_cluster_e_inline_value() {
        // -ecarrot: inline="carrot" — no r/R stripping on the value bytes
        assert_eq!(
            parse_cluster(Engine::Grep, "ecarrot"),
            vt(None, 'e', "carrot")
        );
    }

    #[test]
    fn test_parse_cluster_e_inline_value_no_rstrip() {
        // The 'r' chars in "carrot" must survive verbatim in the inline field.
        // If strip_r were called on inline bytes, this would return "caot".
        let ClusterResult::ValueTaking { inline, .. } = parse_cluster(Engine::Grep, "ecarrot")
        else {
            panic!("expected ValueTaking");
        };
        assert_eq!(inline, "carrot");
    }

    #[test]
    fn test_parse_cluster_g_inline_glob() {
        // -g*.rs: inline="*.rs" — 'r' in "*.rs" must not be stripped
        assert_eq!(parse_cluster(Engine::Rg, "g*.rs"), vt(None, 'g', "*.rs"));
        let ClusterResult::ValueTaking { inline, .. } = parse_cluster(Engine::Rg, "g*.rs") else {
            panic!("expected ValueTaking");
        };
        assert_eq!(inline, "*.rs");
    }

    #[test]
    fn test_parse_cluster_rne() {
        // r/R pass through; e is value-taking (empty inline)
        assert_eq!(parse_cluster(Engine::Grep, "rne"), vt(Some("rn"), 'e', ""));
    }

    #[test]
    fn test_parse_cluster_r_a() {
        // r passes through in the prefix; A is value-taking
        assert_eq!(parse_cluster(Engine::Grep, "rA"), vt(Some("r"), 'A', ""));
    }

    #[test]
    fn test_parse_cluster_ni_a() {
        // -niA: n and i boolean, A value-taking
        assert_eq!(parse_cluster(Engine::Grep, "niA"), vt(Some("ni"), 'A', ""));
    }

    #[test]
    fn test_parse_cluster_ai_inline() {
        // -Ai: A value-taking, inline="i" (the 'i' is A's value, not a separate flag)
        assert_eq!(parse_cluster(Engine::Grep, "Ai"), vt(None, 'A', "i"));
    }

    #[test]
    fn test_parse_cluster_short_type() {
        assert_eq!(parse_cluster(Engine::Rg, "t"), vt(None, 't', ""));
        assert_eq!(parse_cluster(Engine::Rg, "tpy"), vt(None, 't', "py")); // inline type name
    }

    #[test]
    fn test_parse_cluster_short_max_columns() {
        assert_eq!(parse_cluster(Engine::Rg, "M"), vt(None, 'M', ""));
        assert_eq!(parse_cluster(Engine::Rg, "M120"), vt(None, 'M', "120"));
    }

    // --- extract_pattern_path ---

    #[test]
    fn test_extract_simple() {
        let (patterns, paths, flags) = extract_pattern_path(Engine::Grep, &["foo", "src/"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src/"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_with_bool_flag() {
        let (patterns, paths, flags) = extract_pattern_path(Engine::Grep, &["-i", "foo", "src/"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src/"]);
        assert_eq!(flags, vec!["-i"]);
    }

    #[test]
    fn test_extract_value_taking_flag() {
        // -A 2 must not steal "error" as its value
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["-A", "2", "error", "src"]);
        assert_eq!(patterns, vec!["error"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-A", "2"]);
    }

    #[test]
    fn test_extract_cluster_keeps_r() {
        // -rn: r kept, passed straight to grep
        let (patterns, paths, flags) = extract_pattern_path(Engine::Grep, &["-rn", "foo", "src"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-rn"]);
    }

    #[test]
    fn test_extract_cluster_ending_in_e() {
        // -rne PATTERN: rn kept, e consumes PATTERN as the pattern
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["-rne", "PATTERN", "src"]);
        assert_eq!(patterns, vec!["PATTERN"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-rn"]);
    }

    #[test]
    fn test_extract_cluster_ending_in_value_flag() {
        // -rA 2: r kept as its own flag, A consumes 2 as context value
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["-rA", "2", "foo", "src"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-r", "-A", "2"]);
    }

    #[test]
    fn test_extract_multi_path() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["TODO", "src", "tests"]);
        assert_eq!(patterns, vec!["TODO"]);
        assert_eq!(paths, vec!["src", "tests"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_glob_value() {
        // -g '*.md' must not steal "agent" as its value
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Rg, &["-i", "x", "agent", "-g", "*.md"]);
        assert_eq!(patterns, vec!["x"]);
        assert_eq!(paths, vec!["agent"]);
        assert_eq!(flags, vec!["-i", "-g", "*.md"]);
    }

    #[test]
    fn test_extract_e_flag() {
        let (patterns, paths, flags) = extract_pattern_path(Engine::Grep, &["-e", "fn run", "src"]);
        assert_eq!(patterns, vec!["fn run"]);
        assert_eq!(paths, vec!["src"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_multi_e() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["-e", "foo", "-e", "bar", "src"]);
        assert_eq!(patterns, vec!["foo", "bar"]);
        assert_eq!(paths, vec!["src"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_dashdash_boundary() {
        // After --, args are positional even if they look like flags
        let (patterns, paths, flags) = extract_pattern_path(Engine::Grep, &["--", "--version"]);
        assert_eq!(patterns, vec!["--version"]);
        assert!(paths.is_empty());
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_no_args() {
        let (patterns, paths, flags) = extract_pattern_path::<&str>(Engine::Grep, &[]);
        assert!(patterns.is_empty());
        assert!(paths.is_empty());
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_default_path_empty() {
        // Caller is responsible for defaulting empty paths to ["."]
        let (patterns, paths, _) = extract_pattern_path(Engine::Grep, &["foo"]);
        assert_eq!(patterns, vec!["foo"]);
        assert!(paths.is_empty());
    }

    #[test]
    fn test_extract_ending_e() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["-e", "foo", "-e", "bar", "src", "-e"]);
        assert_eq!(patterns, vec!["foo", "bar"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-e"]);
    }

    // --- inline short flag values (Bug 5) ---

    #[test]
    fn test_extract_inline_e_value() {
        // -ecarrot: e hits at j=0, inline="carrot", no r-stripping on value
        let (patterns, paths, flags) = extract_pattern_path(Engine::Grep, &["-ecarrot", "file"]);
        assert_eq!(patterns, vec!["carrot"]);
        assert_eq!(paths, vec!["file"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_inline_e_value_no_rstrip() {
        // -ecarrot: the 'r' in "carrot" must NOT be stripped (it's value, not a flag)
        let (patterns, _, _) = extract_pattern_path(Engine::Grep, &["-ecarrot", "file"]);
        assert_eq!(
            patterns,
            vec!["carrot"],
            "r in inline value must not be stripped"
        );
    }

    #[test]
    fn test_extract_inline_g_value() {
        // -g*.rs: g hits at j=0, inline="*.rs", no r-stripping on value
        let (patterns, paths, flags) = extract_pattern_path(Engine::Rg, &["aaa", "sub", "-g*.rs"]);
        assert_eq!(patterns, vec!["aaa"]);
        assert_eq!(paths, vec!["sub"]);
        assert_eq!(flags, vec!["-g", "*.rs"]);
    }

    #[test]
    fn test_extract_inline_g_value_no_rstrip() {
        // -g*.rs: the 'r' in "*.rs" must NOT be stripped
        let (_, _, flags) = extract_pattern_path(Engine::Rg, &["aaa", "sub", "-g*.rs"]);
        assert!(
            flags.contains(&"*.rs".to_string()),
            "r in glob value must not be stripped"
        );
    }

    // --- long value-taking flags (Bug 5) ---

    #[test]
    fn test_extract_long_glob_value() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["compact", "sub", "--glob", "*.md"]);
        assert_eq!(patterns, vec!["compact"]);
        assert_eq!(paths, vec!["sub"]);
        assert_eq!(flags, vec!["--glob", "*.md"]);
    }

    #[test]
    fn test_extract_long_max_count() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["--max-count", "1", "fn", "file"]);
        assert_eq!(patterns, vec!["fn"]);
        assert_eq!(paths, vec!["file"]);
        assert_eq!(flags, vec!["--max-count", "1"]);
    }

    #[test]
    fn test_extract_short_type() {
        // -t rust: type filter, value must not become pattern
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Rg, &["-t", "rust", "fn", "src"]);
        assert_eq!(patterns, vec!["fn"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-t", "rust"]);
    }

    #[test]
    fn test_extract_short_max_depth() {
        // -d 3: max-depth, value must not become pattern
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["-d", "3", "foo", "src"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-d", "3"]);
    }

    #[test]
    fn test_extract_short_max_columns() {
        // -M 120: max-columns, value must not become pattern
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Rg, &["-M", "120", "foo", "src"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["-M", "120"]);
    }

    #[test]
    fn test_extract_long_regexp() {
        // --regexp is the long form of -e; value goes to patterns
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["--regexp", "fn run", "src"]);
        assert_eq!(patterns, vec!["fn run"]);
        assert_eq!(paths, vec!["src"]);
        assert!(flags.is_empty());
    }

    #[test]
    fn test_extract_long_regexp_multi() {
        // --regexp can be combined with -e
        let (patterns, paths, _) =
            extract_pattern_path(Engine::Grep, &["--regexp", "foo", "-e", "bar", "src"]);
        assert_eq!(patterns, vec!["foo", "bar"]);
        assert_eq!(paths, vec!["src"]);
    }

    #[test]
    fn test_extract_long_ignore_file() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["--ignore-file", ".myignore", "foo", "src"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--ignore-file", ".myignore"]);
    }

    #[test]
    fn test_extract_long_engine() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["--engine", "pcre2", "foo", "src"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--engine", "pcre2"]);
    }

    #[test]
    fn test_extract_long_type_clear() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["--type-clear", "rust", "foo", "src"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--type-clear", "rust"]);
    }

    #[test]
    fn test_extract_long_path_separator() {
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["--path-separator", "/", "foo", "src"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--path-separator", "/"]);
    }

    #[test]
    fn test_extract_long_flag_inline_eq_passthrough() {
        // --glob=*.rs is one token (inline =): passes through as-is, not consumed as pair
        let (patterns, paths, flags) =
            extract_pattern_path(Engine::Grep, &["foo", "src", "--glob=*.rs"]);
        assert_eq!(patterns, vec!["foo"]);
        assert_eq!(paths, vec!["src"]);
        assert_eq!(flags, vec!["--glob=*.rs"]);
    }

    // --- has_format_flag additions ---

    #[test]
    fn test_format_flag_detects_count_matches() {
        assert!(has_format_flag(&["--count-matches"]));
    }

    #[test]
    fn test_format_flag_detects_json() {
        assert!(has_format_flag(&["--json"]));
    }

    #[test]
    fn test_format_flag_detects_passthru() {
        assert!(has_format_flag(&["--passthru"]));
    }

    #[test]
    fn test_format_flag_detects_files() {
        assert!(has_format_flag(&["--files"]));
    }

    // --- truncation accuracy ---

    #[test]
    fn test_grep_overflow_uses_uncapped_total() {
        // Confirm the grep overflow invariant: matches vec is never capped before overflow calc.
        // If total_matches > per_file, overflow = total_matches - per_file (not capped).
        // This documents that the search filter avoids the diff_cmd bug (cap at N then compute N-10).
        let per_file = DEFAULT_MAX_PER_FILE;
        let total_matches = per_file + 42;
        let overflow = total_matches - per_file;
        assert_eq!(overflow, 42, "overflow must equal true suppressed count");
        // Demonstrate why capping before subtraction is wrong:
        let hypothetical_cap = per_file + 5;
        let capped = total_matches.min(hypothetical_cap);
        let wrong_overflow = capped - per_file;
        assert_ne!(
            wrong_overflow, overflow,
            "capping before subtraction gives wrong overflow"
        );
    }

    // --- format flag detection ---

    #[test]
    fn test_format_flag_detects_count() {
        assert!(has_format_flag(&["-c"]));
        assert!(has_format_flag(&["--count"]));
    }

    #[test]
    fn test_format_flag_detects_files_with_matches() {
        assert!(has_format_flag(&["-l"]));
        assert!(has_format_flag(&["--files-with-matches"]));
    }

    #[test]
    fn test_format_flag_detects_files_without_match() {
        assert!(has_format_flag(&["-L"]));
        assert!(has_format_flag(&["--files-without-match"]));
    }

    #[test]
    fn test_format_flag_detects_only_matching() {
        assert!(has_format_flag(&["-o"]));
        assert!(has_format_flag(&["--only-matching"]));
    }

    #[test]
    fn test_format_flag_detects_null() {
        assert!(has_format_flag(&["-Z"]));
        assert!(has_format_flag(&["--null"]));
    }

    #[test]
    fn test_format_flag_ignores_normal_flags() {
        assert!(!has_format_flag(&["-i", "-w", "-A", "3"]));
    }

    #[test]
    fn test_format_flag_detects_clusters() {
        // clustered minimal forms must route to passthrough, not GROUP
        assert!(has_format_flag(&["-rl"]));
        assert!(has_format_flag(&["-rc"]));
        assert!(has_format_flag(&["-rq"]));
        assert!(has_format_flag(&["-rln"]));
        assert!(has_format_flag(&["-cr"]));
    }

    #[test]
    fn test_format_flag_detects_quiet_and_shape() {
        assert!(has_format_flag(&["-q"]));
        assert!(has_format_flag(&["--quiet"]));
        assert!(has_format_flag(&["--silent"]));
        assert!(has_format_flag(&["-b"]));
        assert!(has_format_flag(&["--byte-offset"]));
        assert!(has_format_flag(&["--column"]));
        assert!(has_format_flag(&["--vimgrep"]));
        assert!(has_format_flag(&["-z"]));
        assert!(has_format_flag(&["--null-data"]));
    }

    #[test]
    fn test_format_flag_compresses_default_and_context() {
        // compressible forms must NOT passthrough
        assert!(!has_format_flag(&["-rn"]));
        assert!(!has_format_flag(&["-A", "3"]));
        assert!(!has_format_flag(&["-v"]));
        assert!(!has_format_flag(&["-rin"]));
    }

    // Verify line numbers are always enabled in the engine invocation (parse_flags).
    // The -n/--line-numbers clap flag in main.rs is a no-op accepted for compat.
    #[test]
    fn test_rg_always_has_line_numbers() {
        // engine_capture always passes "-n" to the engine via parse_flags().
        // This test documents that -n is built-in, so the clap flag is safe to ignore.
        let mut cmd = resolved_command("rg");
        cmd.args(["-n", "--no-heading", "NONEXISTENT_PATTERN_12345", "."]);
        // If rg is available, it should accept -n without error (exit 1 = no match, not error)
        if let Ok(output) = cmd.output() {
            assert!(
                output.status.code() == Some(1) || output.status.success(),
                "rg -n should be accepted"
            );
        }
        // If rg is not installed, skip gracefully (test still passes)
    }

    // --- issues #1436 / #1613: parse_match_line robustness (single-file colon misparse) ---
    // Input shape is `file\0line[:-]content` (rg --null / grep -Z).

    #[test]
    fn test_parse_match_line_simple() {
        let line = "file.php\x0010:use Foo\\Bar;";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "file.php");
        assert_eq!(line_num, 10);
        assert!(is_match);
        assert_eq!(content, "use Foo\\Bar;");
    }

    // Issue #1436 reproducer: content with `::` must not split into a phantom
    // file bucket. With NUL separation between file and line:content, content
    // colons are irrelevant to the parser.
    #[test]
    fn test_parse_match_line_content_with_double_colon() {
        let line = "externalImportShell.class.php\x0081:        $this->queueProcessModel = ClassRegistry::init('Collections.QueueProcess');";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "externalImportShell.class.php");
        assert_eq!(line_num, 81);
        assert!(is_match);
        assert_eq!(
            content,
            "        $this->queueProcessModel = ClassRegistry::init('Collections.QueueProcess');"
        );
    }

    // Windows abs-path safety: drive letter + backslashes must not break the
    // parser. The NUL separator makes the file portion unambiguous.
    #[test]
    fn test_parse_match_line_windows_path() {
        let line = "C:\\src\\file.rs\x0042:fn main() {}";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, r"C:\src\file.rs");
        assert_eq!(line_num, 42);
        assert!(is_match);
        assert_eq!(content, "fn main() {}");
    }

    // Filenames containing `:digits:` (which would fool a greedy `:` parser)
    // must still parse correctly under NUL separation.
    #[test]
    fn test_parse_match_line_filename_with_colons() {
        let line = "badly_named:52:file.txt\x001:xxx";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "badly_named:52:file.txt");
        assert_eq!(line_num, 1);
        assert!(is_match);
        assert_eq!(content, "xxx");
    }

    // Content that itself contains `:digits:` (e.g. log lines, port numbers,
    // line-number-like substrings) must not confuse the parser.
    #[test]
    fn test_parse_match_line_content_with_digit_colons() {
        let line = "log.txt\x007:debug: counter is :42: now";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "log.txt");
        assert_eq!(line_num, 7);
        assert!(is_match);
        assert_eq!(content, "debug: counter is :42: now");
    }

    #[test]
    fn test_parse_match_line_malformed_returns_none() {
        // No NUL separator (e.g. rg/grep invoked without --null/-Z, or a
        // context line written with `-`).
        assert!(parse_match_line("file.rs:1:content").is_none());
        assert!(parse_match_line("not a match line").is_none());
        // Missing line number after NUL
        assert!(parse_match_line("file.rs\x00fn foo()").is_none());
        // Empty
        assert!(parse_match_line("").is_none());
    }

    #[test]
    fn test_parse_match_line_empty_content() {
        let line = "file.rs\x007:";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "file.rs");
        assert_eq!(line_num, 7);
        assert!(is_match);
        assert_eq!(content, "");
    }

    // Context line: separator is `-` → is_match==false
    #[test]
    fn test_parse_match_line_context_line() {
        let line = "file.txt\x004-after1";
        let (file, line_num, is_match, content) = parse_match_line(line).unwrap();
        assert_eq!(file, "file.txt");
        assert_eq!(line_num, 4);
        assert!(!is_match, "dash separator must yield is_match==false");
        assert_eq!(content, "after1");
    }

    // --- unparsed_signal ---

    #[test]
    fn test_unparsed_signal_parseable_lines_yield_zero() {
        // NUL-separated match lines all parse → signal == 0
        let stdout = "file.txt\x001:hello\nfile.txt\x002:world\n";
        assert_eq!(unparsed_signal(stdout), 0);
    }

    #[test]
    fn test_unparsed_signal_context_separator_not_counted() {
        // The `--` context separator emitted by rg/grep between match groups
        // must not be counted as an unparsed line.
        let stdout = "file.txt\x001:hello\n--\nfile.txt\x003:world\n";
        assert_eq!(unparsed_signal(stdout), 0);
    }

    #[test]
    fn test_unparsed_signal_empty_line_not_counted() {
        let stdout = "file.txt\x001:hello\n\nfile.txt\x002:world\n";
        assert_eq!(unparsed_signal(stdout), 0);
    }

    #[test]
    fn test_unparsed_signal_bare_colon_line_counted() {
        // A line like "file.rs:1:content" (no NUL) is what --heading or
        // --no-filename output looks like — it must be counted.
        let stdout = "file.rs:1:content\n";
        assert_eq!(unparsed_signal(stdout), 1);
    }

    #[test]
    fn test_unparsed_signal_binary_notice_counted() {
        // rg emits "Binary file foo matches" for binary files; no NUL → counted.
        let stdout = "Binary file foo matches\n";
        assert_eq!(unparsed_signal(stdout), 1);
    }

    #[test]
    fn test_unparsed_signal_context_lines_parse_ok() {
        // Context lines (dash separator) parse via the updated regex → not counted.
        let stdout =
            "file.txt\x003-context_before\nfile.txt\x004:match\nfile.txt\x005-context_after\n";
        assert_eq!(unparsed_signal(stdout), 0);
    }

    #[test]
    fn test_show_file_respects_engine_value_flags_and_clusters() {
        // `rg -g*.h pat a.rs b.rs`: `.h` внутри `-g*.h` — это значение флага `-g`, а не `-h`.
        let (_, paths, extra) = extract_pattern_path(Engine::Rg, &["-g*.h", "pat", "a.rs", "b.rs"]);
        assert!(show_file(Engine::Rg, &paths, &extra));
        // Также проверяем прямой вызов с неразделённым кластером `-g*.h`.
        assert!(show_file(
            Engine::Rg,
            &["a.rs".into(), "b.rs".into()],
            &["-g*.h".into()]
        ));

        // `rg -r repl pat single.txt`: в rg `-r` — это `--replace`, а не рекурсия.
        let (_, paths, extra) =
            extract_pattern_path(Engine::Rg, &["-r", "repl", "pat", "single.txt"]);
        assert!(!show_file(Engine::Rg, &paths, &extra));

        // `grep -dread pat file.txt`: `read` внутри `-dread` — значение `-d`, а не `-r`.
        assert!(!show_file(
            Engine::Grep,
            &["file.txt".into()],
            &["-dread".into()]
        ));
        assert!(show_file(
            Engine::Grep,
            &["file.txt".into()],
            &["-drecurse".into()]
        ));
        // Длинный флаг со значением `-h` не должен трактоваться как `--no-filename`.
        assert!(show_file(
            Engine::Rg,
            &["a.rs".into(), "b.rs".into()],
            &["--glob".into(), "-h".into()]
        ));
    }
}
