//! Замена вывода встроенных инструментов Claude (`PostToolUse`).
//! Исходная команда никогда не запускается повторно; перед заменой оригинал сохраняется в `hook-output/`.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::{Duration, SystemTime};

use hzr_core::Config;
use hzr_protocol::{CommandTermination, ForkRunApiRequest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::HookHost;
use crate::client::DaemonClient;

const MARKER_PREFIX: &str = "[HZR post-tool ";
const MIN_TEST_STDOUT_BYTES: usize = 4 * 1024;
const MIN_DIFF_SEARCH_STDOUT_BYTES: usize = 8 * 1024;
const MAX_STDOUT_BYTES: usize = 256 * 1024;
const RECOVERY_TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_PRUNE_PER_WRITE: usize = 256;
const MAX_PRESERVED_DIAG_LINES: usize = 40;
const MAX_DIFF_FILES_SHOWN: usize = 40;
const MAX_DIFF_PREVIEW_LINES: usize = 30;
const MAX_SEARCH_FILES_SHOWN: usize = 25;
const MAX_SEARCH_SAMPLE_LINES: usize = 20;
const MAX_LINE_PREVIEW_CHARS: usize = 200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PostToolFamily {
    CargoTest,
    BunTest,
    Vitest,
    Pytest,
    GoTest,
    GitDiff,
    Search,
}

impl PostToolFamily {
    const fn slug(self) -> &'static str {
        match self {
            Self::CargoTest => "cargo-test",
            Self::BunTest => "bun-test",
            Self::Vitest => "vitest",
            Self::Pytest => "pytest",
            Self::GoTest => "go-test",
            Self::GitDiff => "git-diff",
            Self::Search => "search",
        }
    }

    const fn min_stdout_bytes(self) -> usize {
        match self {
            Self::CargoTest | Self::BunTest | Self::Vitest | Self::Pytest | Self::GoTest => {
                MIN_TEST_STDOUT_BYTES
            }
            Self::GitDiff | Self::Search => MIN_DIFF_SEARCH_STDOUT_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Candidate<'a> {
    family: PostToolFamily,
    stdout: &'a str,
    stderr: &'a str,
}

/// Строгий белый список команд для безопасной замены вывода в `PostToolUse`.
/// Ошибки, прерывания, изображения, цепочки оболочки и уже обработанные ответы не изменяются.
fn classify_candidate(host: HookHost, input: &Value) -> Option<Candidate<'_>> {
    if host != HookHost::Claude
        || input["hook_event_name"] != "PostToolUse"
        || input["tool_name"] != "Bash"
    {
        return None;
    }
    let command = input["tool_input"]["command"].as_str()?;
    let family = match_command_family(command)?;

    let response = input.get("tool_response")?.as_object()?;
    if response.get("interrupted")?.as_bool()? || response.get("isImage")?.as_bool()? {
        return None;
    }
    let stderr = response.get("stderr")?.as_str()?;
    if response
        .get("exit_code")
        .is_some_and(|value| value.as_i64() != Some(0))
    {
        return None;
    }
    let stdout = response.get("stdout")?.as_str()?;
    if !(family.min_stdout_bytes()..=MAX_STDOUT_BYTES).contains(&stdout.len())
        || stdout.contains(MARKER_PREFIX)
    {
        return None;
    }
    if family == PostToolFamily::CargoTest && !is_valid_cargo_test_stdout(stdout) {
        return None;
    }
    Some(Candidate {
        family,
        stdout,
        stderr,
    })
}

/// Определяет семейство команды, исключая цепочки оболочки, перенаправления и управляемые команды `hzr`.
fn match_command_family(command: &str) -> Option<PostToolFamily> {
    let trimmed = command.trim();
    if trimmed.is_empty() || contains_shell_control_chars(trimmed) {
        return None;
    }
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    let first = *words.first()?;
    if first == "hzr" || first == "rtk" {
        return None;
    }
    if first == "cargo" && words.get(1) == Some(&"test") {
        return is_safe_cargo_test_command(trimmed, &words[2..])
            .then_some(PostToolFamily::CargoTest);
    }
    if first == "bun" && words.get(1) == Some(&"test") {
        return Some(PostToolFamily::BunTest);
    }
    if is_vitest_command(&words) {
        return Some(PostToolFamily::Vitest);
    }
    if is_pytest_command(&words) {
        return Some(PostToolFamily::Pytest);
    }
    if first == "go" && words.get(1) == Some(&"test") {
        return Some(PostToolFamily::GoTest);
    }
    if is_git_diff_command(&words) {
        return Some(PostToolFamily::GitDiff);
    }
    if matches!(first, "rg" | "grep") {
        return Some(PostToolFamily::Search);
    }
    None
}

fn contains_shell_control_chars(command: &str) -> bool {
    command.chars().any(|ch| {
        matches!(
            ch,
            ';' | '|' | '&' | '>' | '<' | '`' | '$' | '\n' | '\r' | '(' | ')'
        )
    })
}

/// Проверяет, что `cargo test` использует только безопасные флаги и не включает `--nocapture`.
fn is_safe_cargo_test_command(command: &str, args: &[&str]) -> bool {
    if command
        .chars()
        .any(|c| !c.is_ascii_alphanumeric() && !" \t-_=./:,".contains(c))
    {
        return false;
    }
    let mut after_double_dash = false;
    let mut index = 0usize;
    while index < args.len() {
        let arg = args[index];
        if arg == "--" {
            after_double_dash = true;
            index += 1;
            continue;
        }
        if after_double_dash {
            // Запрещаем `--nocapture` и `--show-output`, так как они намеренно печатают произвольный stdout.
            if matches!(arg, "--nocapture" | "--show-output") {
                return false;
            }
            index += 1;
            continue;
        }
        if matches!(arg, "--nocapture" | "--show-output") {
            return false;
        }
        if !arg.starts_with('-') {
            index += 1;
            continue;
        }
        let flag = arg.split_once('=').map_or(arg, |(name, _)| name);
        let takes_value = matches!(
            flag,
            "-p" | "--package"
                | "--bin"
                | "--test"
                | "--example"
                | "--features"
                | "--profile"
                | "--target"
                | "--manifest-path"
                | "--color"
                | "-j"
                | "--jobs"
        );
        let standalone = matches!(
            flag,
            "--workspace"
                | "--lib"
                | "--bins"
                | "--tests"
                | "--examples"
                | "--doc"
                | "--all-targets"
                | "--all-features"
                | "--no-default-features"
                | "--release"
                | "--offline"
                | "--frozen"
                | "--locked"
                | "-q"
                | "--quiet"
                | "--no-fail-fast"
        );
        if takes_value {
            if !arg.contains('=') {
                if index + 1 >= args.len() {
                    return false;
                }
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if standalone {
            index += 1;
            continue;
        }
        return false;
    }
    true
}

fn is_vitest_command(words: &[&str]) -> bool {
    matches!(
        words,
        ["vitest", ..]
            | ["npx" | "bunx" | "pnpm" | "yarn", "vitest", ..]
            | ["pnpm", "exec", "vitest", ..]
    )
}

fn is_pytest_command(words: &[&str]) -> bool {
    matches!(
        words,
        ["pytest", ..] | ["python" | "python3", "-m", "pytest", ..] | ["uv", "run", "pytest", ..]
    )
}

fn is_git_diff_command(words: &[&str]) -> bool {
    matches!(words, ["git", "diff", ..] | ["git", "-C", _, "diff", ..])
}

/// Проверяет структуру вывода `cargo test`: допускаются строки тестов, сборки и диагностики компилятора,
/// но отклоняются провалы и произвольный пользовательский stdout.
fn is_valid_cargo_test_stdout(stdout: &str) -> bool {
    let mut summaries = 0usize;
    let mut in_diagnostic = false;
    for raw_line in stdout.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            in_diagnostic = false;
            continue;
        }
        if line.starts_with("test result:") {
            in_diagnostic = false;
            if line.starts_with("test result: ok.") && line.contains("; 0 failed;") {
                summaries += 1;
                continue;
            }
            // Никогда не заменяем вывод при проваленных тестах.
            return false;
        }
        if line.starts_with("test ")
            && (line.ends_with(" ... ok") || line.ends_with(" ... ignored"))
        {
            in_diagnostic = false;
            continue;
        }
        if let Some(count) = line
            .strip_prefix("running ")
            .and_then(|s| s.strip_suffix(" tests").or_else(|| s.strip_suffix(" test")))
        {
            if count.parse::<u64>().is_ok() {
                in_diagnostic = false;
                continue;
            }
        }
        if is_cargo_progress_line(line) {
            in_diagnostic = false;
            continue;
        }
        if is_cargo_diagnostic_start(line) {
            in_diagnostic = true;
            continue;
        }
        if in_diagnostic && is_cargo_diagnostic_continuation(line) {
            continue;
        }
        return false;
    }
    summaries > 0
}

fn is_cargo_progress_line(line: &str) -> bool {
    [
        "Compiling ",
        "Checking ",
        "Finished ",
        "Running ",
        "Doc-tests ",
        "Fresh ",
        "Updating ",
        "Blocking ",
        "Locking ",
        "Packaging ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

fn is_cargo_diagnostic_start(line: &str) -> bool {
    line.starts_with("warning:")
        || line.starts_with("warning[")
        || line.starts_with("error:")
        || line.starts_with("error[")
        || line.starts_with("note:")
        || line.starts_with("help:")
}

fn is_cargo_diagnostic_continuation(line: &str) -> bool {
    line.starts_with("-->")
        || line.starts_with('|')
        || line.starts_with('=')
        || line.starts_with("note:")
        || line.starts_with("help:")
        || line.starts_with("for further information")
        || line.split_once('|').is_some_and(|(gutter, _)| {
            let g = gutter.trim();
            g.is_empty() || g.chars().all(|ch| ch.is_ascii_digit())
        })
}

fn extract_cargo_diagnostics(stdout: &str) -> Vec<&str> {
    let mut kept = Vec::new();
    let mut in_diagnostic = false;
    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            in_diagnostic = false;
            continue;
        }
        if is_cargo_diagnostic_start(trimmed) || trimmed.contains("FAILED") {
            in_diagnostic = true;
            kept.push(raw_line);
        } else if in_diagnostic && is_cargo_diagnostic_continuation(trimmed) {
            kept.push(raw_line);
        } else {
            in_diagnostic = false;
        }
    }
    kept
}

fn build_cargo_replacement(
    input: &Value,
    stdout: &str,
    filtered: &str,
    recovery: &str,
    digest: &str,
) -> Option<Value> {
    let summaries = stdout
        .lines()
        .filter(|line| line.trim_start().starts_with("test result:"))
        .collect::<Vec<_>>()
        .join("\n");
    let diagnostics: Vec<&str> = extract_cargo_diagnostics(stdout)
        .into_iter()
        .filter(|line| !filtered.contains(line.trim()))
        .collect();
    let diag_block = if diagnostics.is_empty() {
        String::new()
    } else {
        format!("\nPreserved diagnostics:\n{}\n", diagnostics.join("\n"))
    };
    let shown = format!(
        "{MARKER_PREFIX}cargo-test v1; transform={digest}; original stdout: {recovery}]\n{filtered}\nOriginal suite summaries:\n{summaries}\n{diag_block}"
    );
    wrap_replacement(input, shown)
}

fn wrap_replacement(input: &Value, shown: String) -> Option<Value> {
    let mut response = input["tool_response"].clone();
    response["stdout"] = json!(shown);
    let output =
        json!({"hookSpecificOutput":{"hookEventName":"PostToolUse","updatedToolOutput":response}});
    // Учитываем накладные расходы конверта и команды восстановления в проверке окупаемости.
    let original_bytes = serde_json::to_vec(&input["tool_response"]).ok()?.len();
    let replacement_bytes = serde_json::to_vec(&output).ok()?.len();
    (replacement_bytes.saturating_add(256) < original_bytes).then_some(output)
}

/// Локальное детерминированное сжатие для расширенных семейств (`bun test`, `vitest`, `pytest`,
/// `go test`, `git diff`, `rg`/`grep`) с сохранением всех предупреждений, пропусков и итогов.
/// При любых признаках падения тестов, паники, гонки данных или ошибок в `stdout`/`stderr`
/// возвращается `None` (fail-closed), даже если `exit_code` отсутствует в `tool_response`.
fn summarize_local(family: PostToolFamily, stdout: &str, stderr: &str) -> Option<String> {
    match family {
        PostToolFamily::CargoTest => None,
        PostToolFamily::BunTest => summarize_bun_test(stdout, stderr),
        PostToolFamily::Vitest => summarize_vitest(stdout, stderr),
        PostToolFamily::Pytest => summarize_pytest(stdout, stderr),
        PostToolFamily::GoTest => summarize_go_test(stdout, stderr),
        PostToolFamily::GitDiff => summarize_git_diff(stdout),
        PostToolFamily::Search => summarize_search_output(stdout),
    }
}

/// Проверяет, содержит ли строка ненулевой счётчик перед ключевым словом ошибки/провала
/// (например, `1 fail`, `2 failed`, `3 errors`), игнорируя `0 fail` / `0 failed`.
fn has_nonzero_failure_count(line: &str) -> bool {
    let tokens: Vec<String> = line
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(|part| part.to_ascii_lowercase())
        .collect();
    tokens.windows(2).any(|pair| {
        pair[0].parse::<u64>().is_ok_and(|count| count > 0)
            && matches!(
                pair[1].as_str(),
                "fail" | "fails" | "failed" | "failure" | "failures" | "error" | "errors"
            )
    })
}

/// Проверяет общие маркеры падения/паники/гонки данных в строке вывода тест-раннера.
fn has_common_test_failure_line(trimmed: &str) -> bool {
    if has_nonzero_failure_count(trimmed) {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    trimmed.contains("DATA RACE")
        || trimmed.contains("panic:")
        || trimmed.contains("=== FAILURES ===")
        || trimmed.contains("=== ERRORS ===")
        || trimmed.contains("--- FAIL:")
        || trimmed.contains("Traceback (most recent call last)")
        || trimmed.contains("AssertionError")
        || lower.contains("fatal error:")
        || lower.contains("segmentation fault")
        || lower.contains("unhandledpromiserejection")
        || lower.contains("[build failed]")
        || lower.contains("[setup failed]")
}

/// Проверяет `stderr` тест-раннера на признаки провала, ошибки сборки, паники или гонки данных.
/// Обычные предупреждения компилятора (`warning: ...`) не считаются провалом.
fn has_stderr_failure_signal(stderr: &str) -> bool {
    for raw_line in stderr.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if has_common_test_failure_line(trimmed) {
            return true;
        }
        let lower = trimmed.to_ascii_lowercase();
        if trimmed == "FAIL"
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAIL\t")
            || trimmed.starts_with("FAILED")
            || trimmed.contains(" FAILED")
            || trimmed.starts_with("(fail)")
            || trimmed.starts_with("ERRORS")
            || trimmed.starts_with("ERROR:")
            || trimmed.starts_with("ERROR ")
            || lower.starts_with("error:")
            || lower.starts_with("error[")
            || lower.contains("syntaxerror")
            || lower.contains("typeerror")
            || lower.contains("referenceerror")
            || lower.contains("importerror")
            || lower.contains("modulenotfounderror")
            || lower.contains("compilation failed")
            || lower.contains("build failed")
            || lower.contains("cannot find module")
        {
            return true;
        }
    }
    false
}

fn summarize_bun_test(stdout: &str, stderr: &str) -> Option<String> {
    if has_stderr_failure_signal(stderr) {
        return None;
    }
    let mut passed_lines = 0usize;
    let mut summaries = Vec::new();
    let mut diagnostics = Vec::new();

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Fail-closed при любом признаке падения или ошибки в `bun test`.
        let lower = trimmed.to_ascii_lowercase();
        if has_common_test_failure_line(trimmed)
            || trimmed.starts_with("(fail)")
            || trimmed.starts_with("✗ ")
            || trimmed.starts_with("✖ ")
            || trimmed.starts_with("× ")
            || trimmed == "FAIL"
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAILED")
            || trimmed.contains(" FAILED")
            || trimmed.starts_with("ERRORS")
            || lower.starts_with("error:")
            || lower.contains("unhandled error")
        {
            return None;
        }
        if is_bun_pass_line(trimmed) {
            passed_lines += 1;
            continue;
        }
        if is_bun_summary_line(trimmed) {
            summaries.push(trimmed);
            continue;
        }
        if is_notable_diagnostic(trimmed) {
            diagnostics.push(raw_line);
        }
    }
    if passed_lines == 0 && summaries.is_empty() {
        return None;
    }
    Some(format_test_summary(
        "bun test",
        passed_lines,
        &summaries,
        &diagnostics,
    ))
}

fn is_bun_pass_line(line: &str) -> bool {
    line.starts_with("(pass)")
        || line.starts_with("✓ ")
        || line.starts_with("✔ ")
        || line.starts_with("PASS ")
}

fn is_bun_summary_line(line: &str) -> bool {
    line.contains(" pass")
        || line.contains(" fail")
        || line.contains(" skip")
        || line.contains(" todo")
        || line.starts_with("Ran ")
        || line.contains("expect() calls")
}

fn summarize_vitest(stdout: &str, stderr: &str) -> Option<String> {
    if has_stderr_failure_signal(stderr) {
        return None;
    }
    let mut passed_lines = 0usize;
    let mut summaries = Vec::new();
    let mut diagnostics = Vec::new();

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Fail-closed при любом признаке падения или необработанной ошибки в `vitest`.
        if has_common_test_failure_line(trimmed)
            || trimmed == "FAIL"
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAILED")
            || trimmed.contains(" FAILED")
            || trimmed.starts_with("× ")
            || trimmed.starts_with("✖ ")
            || trimmed.starts_with("✗ ")
            || trimmed.starts_with("ERRORS")
            || trimmed.starts_with("Errors ")
            || trimmed.contains("Failed Tests")
            || trimmed.contains("Unhandled Errors")
        {
            return None;
        }
        if trimmed.starts_with("✓ ")
            || trimmed.starts_with("✔ ")
            || trimmed.starts_with("PASS ")
            || trimmed.starts_with("· ")
        {
            passed_lines += 1;
            continue;
        }
        if trimmed.starts_with("Test Files")
            || trimmed.starts_with("Tests")
            || trimmed.starts_with("Start at")
            || trimmed.starts_with("Duration")
            || trimmed.starts_with("Snapshots")
        {
            summaries.push(trimmed);
            continue;
        }
        if is_notable_diagnostic(trimmed) {
            diagnostics.push(raw_line);
        }
    }
    if passed_lines == 0 && summaries.is_empty() {
        return None;
    }
    Some(format_test_summary(
        "vitest",
        passed_lines,
        &summaries,
        &diagnostics,
    ))
}

fn summarize_pytest(stdout: &str, stderr: &str) -> Option<String> {
    if has_stderr_failure_signal(stderr) {
        return None;
    }
    let mut passed_lines = 0usize;
    let mut summaries = Vec::new();
    let mut diagnostics = Vec::new();
    let mut in_warnings_section = false;

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Fail-closed при любых провалах/ошибках в `pytest` (при этом `XFAIL`/`XPASS` допустимы).
        if has_common_test_failure_line(trimmed)
            || trimmed == "FAIL"
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAILED ")
            || trimmed.contains(" FAILED")
            || trimmed.ends_with(" FAILED")
            || trimmed == "FAILED"
            || trimmed.starts_with("ERROR ")
            || trimmed.contains(" ERROR")
            || trimmed.ends_with(" ERROR")
            || trimmed.starts_with("ERRORS")
            || trimmed.starts_with("E       ")
        {
            return None;
        }
        if trimmed.starts_with("===") && trimmed.ends_with("===") {
            in_warnings_section = trimmed.to_ascii_lowercase().contains("warning");
            summaries.push(trimmed);
            continue;
        }
        if in_warnings_section {
            diagnostics.push(raw_line);
            continue;
        }
        if trimmed.contains(" PASSED") || trimmed.ends_with("PASSED") {
            passed_lines += 1;
            continue;
        }
        if trimmed.starts_with("collected ") || trimmed.starts_with("platform ") {
            summaries.push(trimmed);
            continue;
        }
        if is_notable_diagnostic(trimmed)
            || trimmed.contains(" SKIPPED")
            || trimmed.contains(" XFAIL")
            || trimmed.contains(" XPASS")
        {
            diagnostics.push(raw_line);
        }
    }
    if passed_lines == 0 && summaries.is_empty() {
        return None;
    }
    Some(format_test_summary(
        "pytest",
        passed_lines,
        &summaries,
        &diagnostics,
    ))
}

fn summarize_go_test(stdout: &str, stderr: &str) -> Option<String> {
    if has_stderr_failure_signal(stderr) {
        return None;
    }
    let mut passed_lines = 0usize;
    let mut summaries = Vec::new();
    let mut diagnostics = Vec::new();

    for raw_line in stdout.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Fail-closed при любом `--- FAIL:`, `FAIL`, `panic:` или `DATA RACE` в `go test`.
        if has_common_test_failure_line(trimmed)
            || trimmed == "FAIL"
            || trimmed.starts_with("FAIL\t")
            || trimmed.starts_with("FAIL ")
            || trimmed.starts_with("FAILED")
        {
            return None;
        }
        if trimmed.starts_with("--- PASS:") {
            passed_lines += 1;
            continue;
        }
        if trimmed.starts_with("=== RUN")
            || trimmed.starts_with("=== PAUSE")
            || trimmed.starts_with("=== CONT")
        {
            continue;
        }
        if trimmed.starts_with("ok\t")
            || trimmed.starts_with("ok  ")
            || trimmed.starts_with("?\t")
            || trimmed == "PASS"
        {
            summaries.push(trimmed);
            continue;
        }
        if trimmed.starts_with("--- SKIP:") || is_notable_diagnostic(trimmed) {
            diagnostics.push(raw_line);
        }
    }
    if passed_lines == 0 && summaries.is_empty() {
        return None;
    }
    Some(format_test_summary(
        "go test",
        passed_lines,
        &summaries,
        &diagnostics,
    ))
}

fn is_notable_diagnostic(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("warning")
        || lower.contains("warn:")
        || lower.contains("error")
        || lower.contains("fail")
        || lower.contains("skip")
        || lower.contains("todo")
        || lower.contains("panic")
        || lower.contains("data race")
        || lower.contains("deprecated")
}

fn format_test_summary(
    label: &str,
    passed_lines: usize,
    summaries: &[&str],
    diagnostics: &[&str],
) -> String {
    let mut out = format!("{label}: {passed_lines} passing test lines compacted\n");
    if !summaries.is_empty() {
        out.push_str("Suite summaries:\n");
        for line in summaries {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !diagnostics.is_empty() {
        out.push_str("Preserved warnings/skips/diagnostics:\n");
        for line in diagnostics.iter().take(MAX_PRESERVED_DIAG_LINES) {
            out.push_str(line);
            out.push('\n');
        }
        if diagnostics.len() > MAX_PRESERVED_DIAG_LINES {
            let omitted = diagnostics.len() - MAX_PRESERVED_DIAG_LINES;
            out.push_str(&format!(
                "... +{omitted} more diagnostic lines in original stdout\n"
            ));
        }
    }
    out
}

/// Разбирает путь из заголовка `diff --git ...`, корректно поддерживая как пути в кавычках
/// (`"a/foo bar.rs" "b/foo bar.rs"`), так и неэкранированные пути с пробелами.
fn parse_git_diff_header_path(rest: &str) -> String {
    let trimmed = rest.trim();
    if trimmed.starts_with('"') || trimmed.ends_with('"') {
        let tokens = parse_git_diff_tokens(trimmed);
        if let Some(second) = tokens.get(1) {
            return second.strip_prefix("b/").unwrap_or(second).to_owned();
        }
    }
    // Для неэкранированных путей с пробелами (`a/foo bar.rs b/foo bar.rs`) сначала ищем
    // симметричное разбиение по `" b/"`, иначе берём последнее вхождение `" b/"`.
    if let Some(without_a) = trimmed.strip_prefix("a/") {
        for (idx, _) in without_a.match_indices(" b/") {
            let left = &without_a[..idx];
            let right = &without_a[idx + 3..];
            if left == right {
                return right.to_owned();
            }
        }
        if let Some((_, right)) = without_a.rsplit_once(" b/") {
            return right.to_owned();
        }
    }
    trimmed
        .split_whitespace()
        .nth(1)
        .map(|p| p.strip_prefix("b/").unwrap_or(p))
        .unwrap_or(trimmed)
        .to_owned()
}

/// Извлекает токены из строки заголовка `diff --git` с учётом двойных кавычек и escape-последовательностей.
fn parse_git_diff_tokens(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();
    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut token = String::new();
        if ch == '"' {
            chars.next();
            while let Some(next) = chars.next() {
                if next == '\\' {
                    if let Some(escaped) = chars.next() {
                        token.push(escaped);
                    }
                } else if next == '"' {
                    break;
                } else {
                    token.push(next);
                }
            }
        } else {
            while let Some(&next) = chars.peek() {
                if next.is_whitespace() {
                    break;
                }
                token.push(next);
                chars.next();
            }
        }
        tokens.push(token);
    }
    tokens
}

fn summarize_git_diff(stdout: &str) -> Option<String> {
    let mut files: Vec<(String, usize, usize)> = Vec::new();
    let mut total_added = 0usize;
    let mut total_deleted = 0usize;
    let mut total_lines = 0usize;
    let mut preview = Vec::new();

    for line in stdout.lines() {
        total_lines += 1;
        if preview.len() < MAX_DIFF_PREVIEW_LINES {
            preview.push(truncate_chars(line, MAX_LINE_PREVIEW_CHARS));
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let path = parse_git_diff_header_path(rest);
            files.push((path, 0, 0));
        } else if line.starts_with('+') && !line.starts_with("+++") {
            total_added += 1;
            if let Some(current) = files.last_mut() {
                current.1 += 1;
            }
        } else if line.starts_with('-') && !line.starts_with("---") {
            total_deleted += 1;
            if let Some(current) = files.last_mut() {
                current.2 += 1;
            }
        }
    }

    // Не заменяем вывод без заголовков `diff --git` (например, `--stat`, `--name-only`, `--numstat`),
    // чтобы не выдавать ложную сводку `"0 files, +0 / -0 lines"`.
    if total_lines == 0 || files.is_empty() {
        return None;
    }

    let mut out = format!(
        "git diff summary: {} files, +{} / -{} lines ({} total diff lines, {} bytes)\n",
        files.len(),
        total_added,
        total_deleted,
        total_lines,
        stdout.len()
    );
    out.push_str("Changed files:\n");
    for (path, added, deleted) in files.iter().take(MAX_DIFF_FILES_SHOWN) {
        out.push_str(&format!("  {path} (+{added}/-{deleted})\n"));
    }
    if files.len() > MAX_DIFF_FILES_SHOWN {
        let omitted = files.len() - MAX_DIFF_FILES_SHOWN;
        out.push_str(&format!("  ... +{omitted} more files\n"));
    }
    out.push_str("Preview (first lines):\n");
    for line in preview {
        out.push_str(&line);
        out.push('\n');
    }
    Some(out)
}

fn summarize_search_output(stdout: &str) -> Option<String> {
    let mut total_lines = 0usize;
    let mut per_file: BTreeMap<&str, usize> = BTreeMap::new();
    let mut sample = Vec::new();

    for line in stdout.lines() {
        if line.is_empty() {
            continue;
        }
        total_lines += 1;
        if sample.len() < MAX_SEARCH_SAMPLE_LINES {
            sample.push(truncate_chars(line, MAX_LINE_PREVIEW_CHARS));
        }
        if let Some((file, _)) = line.split_once(':') {
            if !file.is_empty() && !file.chars().any(char::is_whitespace) {
                *per_file.entry(file).or_insert(0) += 1;
            }
        }
    }

    if total_lines == 0 {
        return None;
    }

    let mut ranked: Vec<(&str, usize)> = per_file.into_iter().collect();
    ranked.sort_by(|left, right| right.1.cmp(&left.1).then_with(|| left.0.cmp(right.0)));

    let mut out = format!(
        "search summary: {total_lines} matching lines across {} files ({} bytes)\n",
        ranked.len(),
        stdout.len()
    );
    if !ranked.is_empty() {
        out.push_str("Top files:\n");
        for (file, count) in ranked.iter().take(MAX_SEARCH_FILES_SHOWN) {
            out.push_str(&format!("  {file}: {count}\n"));
        }
        if ranked.len() > MAX_SEARCH_FILES_SHOWN {
            let omitted = ranked.len() - MAX_SEARCH_FILES_SHOWN;
            out.push_str(&format!("  ... +{omitted} more files\n"));
        }
    }
    out.push_str("Sample matches:\n");
    for line in sample {
        out.push_str(&line);
        out.push('\n');
    }
    Some(out)
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

/// Все ошибки сохраняют исходный результат хоста. Возвращаемое значение — предложение замены,
/// а не подтверждение доставки хостом и не квитанция биллинговой экономии.
pub async fn replace_tool_output(config: &Config, input: &Value, host: HookHost) -> Option<Value> {
    let candidate = classify_candidate(host, input)?;
    let digest = hex::encode(Sha256::digest(candidate.stdout.as_bytes()));
    let path = config
        .data_dir
        .join("hook-output")
        .join(format!("{}-v1-{digest}.txt", candidate.family.slug()));
    let path_text = path.to_str()?;
    let recovery = format!(
        "hzr read '{}' --level none",
        path_text.replace('\'', "'\\''")
    );

    let output = match candidate.family {
        PostToolFamily::CargoTest => {
            let cwd = input["cwd"].as_str()?;
            let client = DaemonClient::from_config(config).ok()?;
            let result = client
                .fork_run(&ForkRunApiRequest {
                    cwd: cwd.to_owned(),
                    args: vec!["pipe".into(), "--filter".into(), "cargo-test".into()],
                    stdin: Some(candidate.stdout.to_owned()),
                    timeout_ms: Some(1000),
                    agent: Some("claude-post-tool".into()),
                    session_id: input["session_id"].as_str().map(str::to_owned),
                    managed_write: None,
                })
                .await
                .ok()?;
            if result.termination != CommandTermination::Exited
                || result.exit_code != Some(0)
                || result.stdout_truncated
                || result.stderr_truncated
                || !result.stderr.is_empty()
                || result.stdout.trim().is_empty()
            {
                return None;
            }
            build_cargo_replacement(input, candidate.stdout, &result.stdout, &recovery, &digest)?
        }
        family => {
            let summary = summarize_local(family, candidate.stdout, candidate.stderr)?;
            let shown = format!(
                "{MARKER_PREFIX}{} v1; transform={digest}; original stdout: {recovery}]\n{summary}",
                family.slug()
            );
            wrap_replacement(input, shown)?
        }
    };

    // Точный оригинал сохраняется на диск до выдачи замены; устаревшие артефакты (>24ч) подчищаются.
    persist_original(&path, candidate.stdout.as_bytes(), 128 * 1024 * 1024, 2048).ok()?;
    Some(output)
}

/// Сохраняет оригинал под квотой; при записи оппортунистически очищает артефакты старше 24 часов.
fn persist_original(
    path: &Path,
    bytes: &[u8],
    max_bytes: u64,
    max_artifacts: usize,
) -> anyhow::Result<()> {
    persist_original_at(path, bytes, max_bytes, max_artifacts, SystemTime::now())
}

fn persist_original_at(
    path: &Path,
    bytes: &[u8],
    max_bytes: u64,
    max_artifacts: usize,
    now: SystemTime,
) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("recovery path has no parent"))?;
    let lock_path = parent.join(".quota.lock");
    crate::adoption::validate_lifecycle_target(&lock_path)?;
    fs::create_dir_all(parent)?;
    crate::adoption::validate_lifecycle_target(&lock_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(nix::libc::O_NOFOLLOW);
    }
    let lock = options.open(&lock_path)?;
    anyhow::ensure!(
        lock.metadata()?.is_file(),
        "quota lock is not a regular file"
    );
    // 0.8.2: a sibling observer may hold the quota lock for a few milliseconds; wait briefly
    // instead of failing the recovery on the first EAGAIN. A lock held longer still refuses.
    let mut attempts = 0u32;
    loop {
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => break,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && attempts < 25 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    }

    // Ограниченная нефатальная очистка файлов восстановления старше 24 часов под блокировкой квоты.
    prune_expired_recovery_files(parent, path, now);

    // Dropping the descriptor releases the process lock even on early return.
    crate::adoption::validate_lifecycle_target(path)?;
    match fs::symlink_metadata(path) {
        Ok(_) => {
            let stored = hzr_core::read_bounded_regular_file(path, MAX_STDOUT_BYTES as u64)?;
            anyhow::ensure!(stored == bytes, "content-addressed original is corrupted");
            return Ok(());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut count = 0usize;
    let mut total = 0u64;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if entry.file_name() == ".quota.lock" {
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        anyhow::ensure!(
            metadata.is_file(),
            "recovery directory contains a non-regular entry"
        );
        count = count.saturating_add(1);
        total = total.saturating_add(metadata.len());
        anyhow::ensure!(
            count < max_artifacts && total.saturating_add(bytes.len() as u64) <= max_bytes,
            "recovery quota reached"
        );
    }
    anyhow::ensure!(
        count < max_artifacts && total.saturating_add(bytes.len() as u64) <= max_bytes,
        "recovery quota reached"
    );
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary.as_file().sync_all()?;
    // Never overwrite an existing artifact, including a concurrently corrupted one.
    temporary
        .persist_noclobber(path)
        .map_err(|error| error.error)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Удаляет устаревшие (>24ч) регулярные файлы из `hook-output/` без переходов по симлинкам.
fn prune_expired_recovery_files(parent: &Path, keep_path: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    let mut pruned = 0usize;
    for entry in entries.flatten() {
        if pruned >= MAX_PRUNE_PER_WRITE {
            break;
        }
        if entry.file_name() == ".quota.lock" {
            continue;
        }
        let entry_path = entry.path();
        if entry_path == keep_path {
            continue;
        }
        let Ok(metadata) = fs::symlink_metadata(&entry_path) else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if now
            .duration_since(modified)
            .is_ok_and(|age| age > RECOVERY_TTL)
            && fs::remove_file(&entry_path).is_ok()
        {
            pruned += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bash_post_input(command: &str, stdout: String) -> Value {
        json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Bash",
            "tool_input": {"command": command},
            "tool_response": {
                "stdout": stdout,
                "stderr": "compiler warning: preserve exactly\n",
                "interrupted": false,
                "isImage": false,
                "extra": {"status": "preserved"}
            }
        })
    }

    fn input() -> Value {
        let stdout = format!(
            "running 180 tests\n{}\ntest result: ok. 180 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            (0..180)
                .map(|n| format!("test module::case_{n} ... ok"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        bash_post_input("cargo test --lib", stdout)
    }

    #[test]
    fn replacement_preserves_shape_status_stderr_and_suite_totals() {
        let input = input();
        let candidate = classify_candidate(HookHost::Claude, &input).expect("supported fixture");
        assert_eq!(candidate.family, PostToolFamily::CargoTest);
        let output = build_cargo_replacement(
            &input,
            candidate.stdout,
            "cargo test: 180 passed",
            "hzr read '/private/recovery' --level none",
            "abc",
        )
        .expect("useful");
        let response = &output["hookSpecificOutput"]["updatedToolOutput"];
        for key in ["stderr", "interrupted", "isImage", "extra"] {
            assert_eq!(response[key], input["tool_response"][key]);
        }
        assert!(
            response["stdout"]
                .as_str()
                .expect("fixture value")
                .contains("test result: ok. 180 passed")
        );
        assert_eq!(output["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        let mut replay = input.clone();
        replay["tool_response"] = response.clone();
        assert!(classify_candidate(HookHost::Claude, &replay).is_none());
    }

    #[test]
    fn cargo_test_accepts_safe_flags_preserves_warnings_and_rejects_nocapture() {
        let stdout = format!(
            "Compiling hzr-cli v0.13.0\nwarning: unused variable: `x`\n --> src/lib.rs:12:9\n  |\n12 |     let x = 1;\n  |         ^ help: if this is intentional\nrunning 180 tests\n{}\ntest result: ok. 180 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s\n",
            (0..180)
                .map(|n| format!("test suite::case_{n} ... ok"))
                .collect::<Vec<_>>()
                .join("\n")
        );

        for cmd in [
            "cargo test --workspace --all-targets --all-features",
            "cargo test -p hzr-cli --bin hzr",
            "cargo test --lib -- filter_name",
        ] {
            let payload = bash_post_input(cmd, stdout.clone());
            let found =
                classify_candidate(HookHost::Claude, &payload).expect("expected cargo test match");
            assert_eq!(found.family, PostToolFamily::CargoTest);
            let output = build_cargo_replacement(
                &payload,
                found.stdout,
                "cargo test: 180 passed",
                "hzr read '/private/recovery' --level none",
                "digest",
            )
            .expect("replacement breaks even");
            let shown = output["hookSpecificOutput"]["updatedToolOutput"]["stdout"]
                .as_str()
                .expect("stdout string");
            assert!(shown.contains("warning: unused variable: `x`"), "{shown}");
            assert!(shown.contains("--> src/lib.rs:12:9"), "{shown}");
        }

        for rejected in [
            "cargo test -- --nocapture",
            "cargo test --lib -- --show-output",
            "cargo test --nocapture",
        ] {
            let payload = bash_post_input(rejected, stdout.clone());
            assert!(
                classify_candidate(HookHost::Claude, &payload).is_none(),
                "must reject {rejected}"
            );
        }
    }

    #[test]
    fn expanded_test_runners_summarize_passing_lines_and_preserve_warnings() {
        // bun test
        let bun_stdout = format!(
            "bun test v1.2.0\n{}\nwarn: experimental flag enabled\n 200 pass\n 0 fail\n 1 skip\nRan 201 tests across 4 files. [120.00ms]\n",
            (0..200)
                .map(|n| format!("(pass) suite > case number {n} [0.10ms]"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let bun_in = bash_post_input("bun test src/", bun_stdout);
        let bun_cand = classify_candidate(HookHost::Claude, &bun_in).expect("bun candidate");
        assert_eq!(bun_cand.family, PostToolFamily::BunTest);
        let bun_sum = summarize_local(bun_cand.family, bun_cand.stdout, bun_cand.stderr)
            .expect("bun summary");
        assert!(bun_sum.contains("200 passing test lines compacted"));
        assert!(bun_sum.contains("warn: experimental flag enabled"));
        assert!(bun_sum.contains("200 pass"));
        assert!(wrap_replacement(&bun_in, bun_sum).is_some());

        // vitest
        let vitest_stdout = format!(
            "{}\nwarning: deprecated matcher\n Test Files  3 passed (3)\n      Tests  180 passed (180)\n   Duration  1.12s\n",
            (0..180)
                .map(|n| format!(" ✓ src/mod_{n}.test.ts (1 test) 2ms"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let vitest_in = bash_post_input("npx vitest run", vitest_stdout);
        let vitest_cand =
            classify_candidate(HookHost::Claude, &vitest_in).expect("vitest candidate");
        assert_eq!(vitest_cand.family, PostToolFamily::Vitest);
        let vitest_sum =
            summarize_local(vitest_cand.family, vitest_cand.stdout, vitest_cand.stderr)
                .expect("vitest summary");
        assert!(vitest_sum.contains("180 passing test lines compacted"));
        assert!(vitest_sum.contains("Test Files  3 passed"));
        assert!(vitest_sum.contains("warning: deprecated matcher"));
        assert!(wrap_replacement(&vitest_in, vitest_sum).is_some());

        // pytest
        let pytest_stdout = format!(
            "collected 180 items\n{}\ntests/test_skip.py::test_opt SKIPPED (linux only)\n=== warnings summary ===\nDeprecationWarning: old api\n=== 180 passed, 1 skipped, 1 warning in 1.23s ===\n",
            (0..180)
                .map(|n| format!("tests/test_core.py::test_case_{n} PASSED [ 50%]"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let pytest_in = bash_post_input("python3 -m pytest -v", pytest_stdout);
        let pytest_cand =
            classify_candidate(HookHost::Claude, &pytest_in).expect("pytest candidate");
        assert_eq!(pytest_cand.family, PostToolFamily::Pytest);
        let pytest_sum =
            summarize_local(pytest_cand.family, pytest_cand.stdout, pytest_cand.stderr)
                .expect("pytest summary");
        assert!(pytest_sum.contains("180 passing test lines compacted"));
        assert!(pytest_sum.contains("SKIPPED (linux only)"));
        assert!(pytest_sum.contains("DeprecationWarning: old api"));
        assert!(pytest_sum.contains("180 passed, 1 skipped"));
        assert!(wrap_replacement(&pytest_in, pytest_sum).is_some());

        // go test
        let go_stdout = format!(
            "{}\n--- SKIP: TestOptional (0.00s)\nPASS\nok  \tgithub.com/hzr/pkg\t0.42s\n",
            (0..180)
                .map(|n| format!("=== RUN   TestCase{n}\n--- PASS: TestCase{n} (0.00s)"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let go_in = bash_post_input("go test -v ./...", go_stdout);
        let go_cand = classify_candidate(HookHost::Claude, &go_in).expect("go test candidate");
        assert_eq!(go_cand.family, PostToolFamily::GoTest);
        let go_sum = summarize_local(go_cand.family, go_cand.stdout, go_cand.stderr)
            .expect("go test summary");
        assert!(go_sum.contains("180 passing test lines compacted"));
        assert!(go_sum.contains("--- SKIP: TestOptional"));
        assert!(go_sum.contains("ok  \tgithub.com/hzr/pkg"));
        assert!(wrap_replacement(&go_in, go_sum).is_some());
    }

    #[test]
    fn git_diff_and_search_bound_large_outputs_above_8kb() {
        let diff_stdout = (0..25)
            .map(|i| {
                format!(
                    "diff --git a/src/file_{i}.rs b/src/file_{i}.rs\n--- a/src/file_{i}.rs\n+++ b/src/file_{i}.rs\n@@ -1,5 +1,10 @@\n{}\n",
                    (0..10)
                        .map(|l| format!("+pub fn added_line_{i}_{l}() -> usize {{ {l} }}"))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(diff_stdout.len() >= MIN_DIFF_SEARCH_STDOUT_BYTES);
        let diff_in = bash_post_input("git diff main..HEAD", diff_stdout);
        let diff_cand = classify_candidate(HookHost::Claude, &diff_in).expect("git diff candidate");
        assert_eq!(diff_cand.family, PostToolFamily::GitDiff);
        let diff_sum = summarize_local(diff_cand.family, diff_cand.stdout, diff_cand.stderr)
            .expect("git diff summary");
        assert!(diff_sum.contains("25 files, +250 / -0 lines"));
        assert!(diff_sum.contains("src/file_0.rs (+10/-0)"));
        assert!(wrap_replacement(&diff_in, diff_sum).is_some());

        let rg_stdout = (0..300)
            .map(|i| {
                format!(
                    "crates/hzr-cli/src/mod_{}.rs:{i}:pub fn matched_symbol_{i}() {{}}",
                    i % 10
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rg_stdout.len() >= MIN_DIFF_SEARCH_STDOUT_BYTES);
        let rg_in = bash_post_input("rg -n \"matched_symbol\" crates/", rg_stdout);
        let rg_cand = classify_candidate(HookHost::Claude, &rg_in).expect("rg candidate");
        assert_eq!(rg_cand.family, PostToolFamily::Search);
        let rg_sum =
            summarize_local(rg_cand.family, rg_cand.stdout, rg_cand.stderr).expect("rg summary");
        assert!(rg_sum.contains("300 matching lines across 10 files"));
        assert!(rg_sum.contains("crates/hzr-cli/src/mod_0.rs: 30"));
        assert!(wrap_replacement(&rg_in, rg_sum).is_some());
    }

    #[test]
    fn unsupported_or_sensitive_output_is_not_replaced() {
        let original = input();
        assert!(classify_candidate(HookHost::Codex, &original).is_none());
        for (pointer, value) in [
            ("/tool_input/command", json!("hzr exec run 'cargo test'")),
            ("/tool_input/command", json!("cargo test; cat secret")),
            ("/tool_input/command", json!("git diff | head -20")),
            ("/tool_input/command", json!("rg foo src/ && rm -rf /tmp/x")),
            ("/hook_event_name", json!("PostToolUseFailure")),
            ("/tool_name", json!("Read")),
            ("/tool_response/interrupted", json!(true)),
            ("/tool_response/isImage", json!(true)),
            (
                "/tool_response/stdout",
                json!("test result: ok. 1 passed; 0 failed;"),
            ),
            ("/tool_response/stderr", json!({"changed":"shape"})),
            ("/tool_response/exit_code", json!(1)),
        ] {
            let mut input = original.clone();
            if pointer == "/tool_response/exit_code" {
                input["tool_response"]["exit_code"] = value;
            } else {
                *input.pointer_mut(pointer).expect("fixture value") = value;
            }
            assert!(
                classify_candidate(HookHost::Claude, &input).is_none(),
                "{pointer}"
            );
        }
        let mut custom = original;
        let stdout = custom["tool_response"]["stdout"]
            .as_str()
            .expect("fixture value")
            .to_owned();
        custom["tool_response"]["stdout"] =
            json!(format!("{stdout}important custom test output\n"));
        assert!(classify_candidate(HookHost::Claude, &custom).is_none());
    }

    #[test]
    fn original_recovery_is_quota_bounded_and_never_overwrites_corruption() {
        let directory = tempfile::tempdir().expect("directory");
        let first = directory.path().join("hook-output/first.txt");
        let second = directory.path().join("hook-output/second.txt");
        persist_original(&first, b"original", 8, 1).expect("first original");
        persist_original(&first, b"original", 8, 1).expect("content reuse at quota");
        assert!(persist_original(&second, b"new", 8, 1).is_err());
        assert!(!second.exists());
        assert!(
            persist_original(&second, b"new", 10, 4).is_err(),
            "byte quota"
        );
        std::fs::write(&first, b"corrupt").expect("corrupt fixture");
        assert!(persist_original(&first, b"original", 128, 4).is_err());
        assert_eq!(std::fs::read(&first).expect("original"), b"corrupt");
    }

    #[test]
    fn recovery_prunes_files_older_than_24_hours_before_quota_check() {
        let directory = tempfile::tempdir().expect("directory");
        let stale = directory.path().join("hook-output/stale.txt");
        let fresh = directory.path().join("hook-output/fresh.txt");
        persist_original(&stale, b"old-data", 16, 1).expect("write stale");
        assert!(stale.exists());

        // Сдвигаем контрольное время вперёд на 25 часов, чтобы `stale.txt` стал просроченным.
        let future = SystemTime::now() + Duration::from_secs(25 * 60 * 60);
        persist_original_at(&fresh, b"new-data", 16, 1, future)
            .expect("pruning expired artifact frees quota for new write");
        assert!(!stale.exists(), "expired hook-output file must be pruned");
        assert_eq!(fs::read(&fresh).expect("fresh"), b"new-data");
    }

    #[cfg(unix)]
    #[test]
    fn recovery_rejects_symlinks_and_uses_private_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let directory = tempfile::tempdir().expect("directory");
        let private = directory.path().join("private");
        let source = private.join("original.txt");
        persist_original(&source, b"exact", 100, 4).expect("private original");
        assert_eq!(
            std::fs::metadata(&private)
                .expect("directory")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&source)
                .expect("file")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let linked = directory.path().join("linked");
        symlink(&private, &linked).expect("directory symlink");
        assert!(persist_original(&linked.join("new.txt"), b"new", 100, 4).is_err());
        assert!(!private.join("new.txt").exists());
        symlink(&source, private.join("other.txt")).expect("file symlink");
        assert!(persist_original(&private.join("other.txt"), b"exact", 100, 4).is_err());
        assert_eq!(std::fs::read(source).expect("source"), b"exact");
    }

    #[test]
    fn busy_recovery_quota_lock_preserves_original_response() {
        let directory = tempfile::tempdir().expect("directory");
        let original = directory.path().join("original.txt");
        persist_original(&original, b"first", 100, 4).expect("original");
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(directory.path().join(".quota.lock"))
            .expect("lock");
        fs2::FileExt::lock_exclusive(&lock).expect("hold lock");
        let next = directory.path().join("next.txt");
        assert!(persist_original(&next, b"next", 100, 4).is_err());
        assert!(!next.exists());
    }

    #[test]
    fn envelope_overhead_must_break_even() {
        let input = input();
        let cand = classify_candidate(HookHost::Claude, &input).expect("fixture value");
        assert!(
            build_cargo_replacement(&input, cand.stdout, cand.stdout, "recovery", "hash").is_none()
        );
    }

    #[test]
    fn failing_test_runners_fail_closed_even_without_exit_code() {
        // bun test с `(fail)` и `1 fail` без поля `exit_code` в tool_response.
        let bun_fail = format!(
            "bun test v1.2.0\n{}\n(fail) suite > broken case [0.20ms]\n 199 pass\n 1 fail\n",
            (0..199)
                .map(|n| format!("(pass) suite > case number {n} [0.10ms]"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let bun_in = bash_post_input("bun test src/", bun_fail);
        let bun_cand = classify_candidate(HookHost::Claude, &bun_in).expect("bun candidate");
        assert!(summarize_local(bun_cand.family, bun_cand.stdout, bun_cand.stderr).is_none());

        // vitest с `FAIL` и `1 failed` без `exit_code`.
        let vitest_fail = format!(
            "{}\n FAIL  src/broken.test.ts\n Test Files  1 failed | 2 passed (3)\n      Tests  1 failed | 179 passed (180)\n",
            (0..179)
                .map(|n| format!(" ✓ src/mod_{n}.test.ts (1 test) 2ms"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let vitest_in = bash_post_input("npx vitest run", vitest_fail);
        let vitest_cand =
            classify_candidate(HookHost::Claude, &vitest_in).expect("vitest candidate");
        assert!(
            summarize_local(vitest_cand.family, vitest_cand.stdout, vitest_cand.stderr).is_none()
        );

        // pytest с `=== FAILURES ===` и `1 failed` без `exit_code`.
        let pytest_fail = format!(
            "collected 180 items\n{}\ntests/test_core.py::test_bad FAILED [100%]\n=== FAILURES ===\nE       assert 1 == 2\n=== 1 failed, 179 passed in 1.20s ===\n",
            (0..179)
                .map(|n| format!("tests/test_core.py::test_case_{n} PASSED [ 50%]"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let pytest_in = bash_post_input("pytest -v", pytest_fail);
        let pytest_cand =
            classify_candidate(HookHost::Claude, &pytest_in).expect("pytest candidate");
        assert!(
            summarize_local(pytest_cand.family, pytest_cand.stdout, pytest_cand.stderr).is_none()
        );

        // go test с `--- FAIL:`, `panic:` и `DATA RACE` без `exit_code`.
        let go_base = (0..180)
            .map(|n| format!("=== RUN   TestCase{n}\n--- PASS: TestCase{n} (0.00s)"))
            .collect::<Vec<_>>()
            .join("\n");
        for failure_tail in [
            "\n--- FAIL: TestBroken (0.01s)\nFAIL\tgithub.com/hzr/pkg\t0.42s\n",
            "\npanic: runtime error: invalid memory address\n",
            "\nWARNING: DATA RACE\nWrite at 0x00c00001\n",
        ] {
            let go_in = bash_post_input("go test -v ./...", format!("{go_base}{failure_tail}"));
            let go_cand = classify_candidate(HookHost::Claude, &go_in).expect("go candidate");
            assert!(
                summarize_local(go_cand.family, go_cand.stdout, go_cand.stderr).is_none(),
                "must fail closed for {failure_tail}"
            );
        }

        // Чистый stdout, но stderr содержит признак ошибки/паники -> fail-closed.
        let passing_bun = format!(
            "bun test v1.2.0\n{}\n 200 pass\n 0 fail\n",
            (0..200)
                .map(|n| format!("(pass) suite > case number {n} [0.10ms]"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert!(
            summarize_local(
                PostToolFamily::BunTest,
                &passing_bun,
                "error: AssertionError: expected true\n"
            )
            .is_none()
        );
        assert!(
            summarize_local(
                PostToolFamily::GoTest,
                &format!("{go_base}\nPASS\nok\tgithub.com/hzr/pkg\t0.10s\n"),
                "WARNING: DATA RACE\n"
            )
            .is_none()
        );
    }

    #[test]
    fn git_diff_stat_is_not_summarized_and_paths_with_spaces_are_parsed_cleanly() {
        // `git diff --stat` не содержит заголовков `diff --git` и должен оставаться без изменений.
        let stat_stdout = (0..250)
            .map(|i| format!(" src/module_{i:03}/long_filename_component_{i}.rs | 12 ++++++------"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(stat_stdout.len() >= MIN_DIFF_SEARCH_STDOUT_BYTES);
        let stat_in = bash_post_input("git diff --stat", stat_stdout);
        let stat_cand = classify_candidate(HookHost::Claude, &stat_in).expect("stat candidate");
        assert!(
            summarize_local(stat_cand.family, stat_cand.stdout, stat_cand.stderr).is_none(),
            "git diff --stat must return None instead of 0 files summary"
        );

        // Пути в кавычках и без кавычек с пробелами должны разбираться без обрезания по пробелу.
        let spaced_diff = (0..25)
            .map(|i| {
                if i % 2 == 0 {
                    format!(
                        "diff --git \"a/src/dir {i}/foo bar.rs\" \"b/src/dir {i}/foo bar.rs\"\n--- \"a/src/dir {i}/foo bar.rs\"\n+++ \"b/src/dir {i}/foo bar.rs\"\n@@ -1,2 +1,10 @@\n{}\n",
                        (0..10)
                            .map(|l| format!("+pub fn quoted_{i}_{l}() -> usize {{ {l} }}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )
                } else {
                    format!(
                        "diff --git a/src/my dir/file {i}.rs b/src/my dir/file {i}.rs\n--- a/src/my dir/file {i}.rs\n+++ b/src/my dir/file {i}.rs\n@@ -1,2 +1,10 @@\n{}\n",
                        (0..10)
                            .map(|l| format!("+pub fn unquoted_{i}_{l}() -> usize {{ {l} }}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    )
                }
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(spaced_diff.len() >= MIN_DIFF_SEARCH_STDOUT_BYTES);
        let summary = summarize_git_diff(&spaced_diff).expect("spaced diff summary");
        assert!(summary.contains("25 files, +250 / -0 lines"), "{summary}");
        assert!(
            summary.contains("src/dir 0/foo bar.rs (+10/-0)"),
            "{summary}"
        );
        assert!(
            summary.contains("src/my dir/file 1.rs (+10/-0)"),
            "{summary}"
        );
    }
}
