//! Never-worse output guard: RTK never emits more tokens than the raw command.

use crate::tracking::estimate_tokens;
use regex::Regex;
use std::sync::LazyLock;

/// "1 failed" / "44 passed, 1 failed" — a NON-ZERO failed count. "0 failed" is a
/// green verdict and never matches; the digit boundary keeps "10 failed" and
/// "20 failed" (counts that merely end in a zero) reading as failures.
static NONZERO_FAILED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^0-9])[1-9]\d* failed").unwrap());

/// "3 errors" / "10 errors" — but NOT "0 errors" ("No errors found" is green).
static NONZERO_ERRORS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^0-9])[1-9]\d* errors").unwrap());

/// "2 issues" / "golangci-lint: 5 issues in 3 files" — but NOT "No issues found".
static NONZERO_ISSUES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^0-9])[1-9]\d* issues").unwrap());

static NONZERO_WARNINGS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^0-9])[1-9]\d* warnings").unwrap());

static NONZERO_PROBLEMS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[^0-9])[1-9]\d* problems").unwrap());

/// Bare "FAIL" — nextest `FAIL [...]`, pytest `[FAIL]`, vitest `FAIL (2)`.
/// Suppressed when the text only carries the green `FAIL (0)` verdict.
static FAILED_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bfail\b").unwrap());

/// "FAIL (0)" — the green formatter verdict; suppresses [`FAILED_WORD`].
static FAIL_ZERO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bfail\s*\(\s*0\s*\)").unwrap());

/// "Failures:" / "1 failure". Suppressed by a green "Failures: 0" count.
static FAILURES_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\bfailures?\b").unwrap());

/// "Failures: 0" / "failures = 0" — green counts that suppress [`FAILURES_WORD`].
static FAILURES_ZERO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bfailures?\s*[:=]\s*0(?:\D|$)").unwrap());

/// Compiler error lines: "error TS2322", "Error:", "error[E0308]". The word
/// boundary never matches the plural "errors", so "No errors found" stays green.
static BARE_ERROR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\berror\b").unwrap());

/// Panics, exceptions, crashes.
static EXCEPTION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:panic(?:ked)?|exception|assertionerror|crashed)\b").unwrap()
});

/// `ruff format --check`: files that need reformatting.
static NEED_FORMATTING: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"needs? formatting|would (be )?reformat").unwrap());

/// Таймауты выполнения (`timeout` / `timed out`) — сигнал сбоя (например, в cargo nextest).
static TIMED_OUT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:timed\s+out|timeout)\b").unwrap());

/// True when `text` contains "failed" that is not part of a "0 failed" verdict.
/// The optional leading count is captured so "0 failed" stays green while
/// "10 failed" and "20 failed" read as failures.
fn has_failed_word(text: &str) -> bool {
    static FAILED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:(\d+)\s+)?failed\b").unwrap());
    FAILED
        .captures_iter(text)
        .any(|caps| caps.get(1).is_none_or(|m| m.as_str() != "0"))
}

/// Token estimate for one rendered body, so callers can compare two candidate
/// renderings before handing the winner to [`never_worse`].
pub fn estimate_body_tokens(body: &str) -> usize {
    estimate_tokens(body)
}

/// Returns `filtered`, or `raw` when `filtered` would emit more tokens.
pub fn never_worse<'a>(raw: &'a str, filtered: &'a str) -> &'a str {
    let loses_machine_protocol = exact_machine_protocol(raw)
        && raw != filtered
        && !preserves_machine_protocol(raw, filtered);
    if loses_machine_protocol {
        return raw;
    }
    never_worse_summary(raw, filtered)
}

/// Вариант [`never_worse`] с учётом кода возврата: при ненулевом коде и пустом сыром выводе
/// сохраняет синтетическую диагностику `guard_exit` (`<tool>: failed (exit N)`), а не сворачивает её в 0 байт.
pub fn never_worse_for_exit<'a>(raw: &'a str, filtered: &'a str, exit_code: i32) -> &'a str {
    if exit_code != 0 && raw.trim().is_empty() {
        return filtered;
    }
    never_worse(raw, filtered)
}

/// Вариант [`never_worse_rendered`] с учётом кода возврата для пустого вывода при ошибке.
pub fn never_worse_rendered_for_exit<'a>(
    raw: &'a str,
    filtered: &'a str,
    exit_code: i32,
) -> &'a str {
    if exit_code != 0 && raw.trim().is_empty() {
        return filtered;
    }
    never_worse_rendered(raw, filtered)
}

/// Guard for outputs whose text IS the content: listings, file reads, diffs, commit logs.
///
/// There "error", "fail" or "panic" are file names (`error.rs`), code and commit subjects,
/// not a failure signal; the exit code carries failure for these commands. Applying the
/// failure-word check here threw away every capped `find` whose hidden tail held an
/// `errors.go`, and every bounded read of a file mentioning `panic!` past the cut.
pub fn never_worse_content<'a>(raw: &'a str, filtered: &'a str) -> &'a str {
    // 0.10.0: content outputs keep the protocol, emptiness and bloat checks only
    let loses_machine_protocol = exact_machine_protocol(raw)
        && raw != filtered
        && !preserves_machine_protocol(raw, filtered);
    let loses_content = !raw.trim().is_empty() && filtered.trim().is_empty();
    if loses_machine_protocol || loses_content || estimate_tokens(filtered) > estimate_tokens(raw) {
        raw
    } else {
        filtered
    }
}

/// Guard for a summary of a format rtk itself injected (`go test -json`,
/// `golangci-lint --output.json.path stdout`).
///
/// The raw text is rtk's own choice, not the caller's protocol, and the exit verdict is
/// enforced separately by [`guard_exit`]; only emptiness and bloat can make it worse.
pub fn never_worse_rendered<'a>(raw: &'a str, filtered: &'a str) -> &'a str {
    // 0.10.0: self-injected formats never trigger the protocol or failure-word fallback
    let loses_content = !raw.trim().is_empty() && filtered.trim().is_empty();
    if loses_content || estimate_tokens(filtered) > estimate_tokens(raw) {
        raw
    } else {
        filtered
    }
}

/// Guard for a rendering the caller asked for on purpose, such as `rtk json`.
///
/// An explicit schema view is expected to drop values, so the machine-protocol
/// fallback does not apply here. Emptiness, a lost failure signal and bloat still do.
pub fn never_worse_summary<'a>(raw: &'a str, filtered: &'a str) -> &'a str {
    let loses_content = !raw.trim().is_empty() && filtered.trim().is_empty();
    let loses_failure = looks_failed(raw) && !looks_failed(filtered);
    if loses_content || loses_failure || estimate_tokens(filtered) > estimate_tokens(raw) {
        raw
    } else {
        filtered
    }
}

/// Whether `filtered` still carries the same machine payload as `raw`.
///
/// Re-rendering JSON is lossless, so the guard must allow it to compress. A prose
/// summary such as `"1 record"` is not the protocol and always loses the contract.
fn preserves_machine_protocol(raw: &str, filtered: &str) -> bool {
    let Ok(raw_value) = serde_json::from_str::<serde_json::Value>(raw.trim()) else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(filtered.trim())
        .is_ok_and(|filtered_value| raw_value == filtered_value)
}

fn exact_machine_protocol(text: &str) -> bool {
    let trimmed = text.trim();
    text.as_bytes().contains(&0)
        || json_record_protocol(trimmed)
        || csv_record_protocol(trimmed)
        // Porcelain encodes status in the first two columns, so it must not be left-trimmed.
        || git_porcelain_protocol(text.trim_end())
        || trimmed.lines().any(|line| {
        let Some(separator_at) = line.find(char::is_whitespace) else {
            return false;
        };
        let digest = &line[..separator_at];
        let separator = &line[separator_at..];
        matches!(digest.len(), 32 | 40 | 64 | 128)
            && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            && (separator.starts_with("  ") || separator.starts_with(" *"))
        })
}

fn json_record_protocol(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    if serde_json::from_str::<serde_json::Value>(text).is_ok() {
        return true;
    }
    let mut records = text.lines().filter(|line| !line.trim().is_empty());
    let Some(first) = records.next() else {
        return false;
    };
    serde_json::from_str::<serde_json::Value>(first).is_ok()
        && records.all(|line| serde_json::from_str::<serde_json::Value>(line).is_ok())
}

fn csv_record_protocol(text: &str) -> bool {
    let mut lines = text.lines().filter(|line| !line.trim().is_empty());
    let Some(header) = lines.next() else {
        return false;
    };
    let fields = header.split(',').count();
    fields > 1
        && header
            .split(',')
            .all(|field| !field.trim().is_empty() && !field.contains(char::is_whitespace))
        && lines.clone().next().is_some()
        && lines.all(|line| line.split(',').count() == fields)
}

fn git_porcelain_protocol(text: &str) -> bool {
    let mut lines = text.lines().filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return false;
    };
    porcelain_line(first) && lines.all(porcelain_line)
}

fn porcelain_line(line: &str) -> bool {
    let bytes = line.as_bytes();
    // В `git status --porcelain` столбцы XY не могут оба быть пробелами —
    // иначе любая строка с отступом (например `    Finished ...`) ложно принимается за porcelain.
    bytes.len() >= 4
        && bytes[2] == b' '
        && !(bytes[0] == b' ' && bytes[1] == b' ')
        && matches!(
            bytes[0],
            b' ' | b'?' | b'!' | b'A' | b'C' | b'D' | b'M' | b'R' | b'T' | b'U'
        )
        && matches!(
            bytes[1],
            b' ' | b'?' | b'!' | b'A' | b'C' | b'D' | b'M' | b'R' | b'T' | b'U'
        )
}

/// Fallback rendering for an unparsed non-zero exit: `"<tool>: failed (exit N)"`
/// followed by a capped raw tail, so the agent still sees why.
pub fn failure_fallback(tool: &str, exit_code: i32, output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    if lines.is_empty() {
        return format!("{}: failed (exit {})", tool, exit_code);
    }

    let mut result = format!("{}: failed (exit {})", tool, exit_code);
    result.push('\n');

    const MAX_FAILURE_LINES: usize = crate::truncate::CAP_ERRORS;
    let head_lines = MAX_FAILURE_LINES.div_ceil(2);
    let tail_lines = MAX_FAILURE_LINES / 2;
    let omitted = lines.len().saturating_sub(MAX_FAILURE_LINES);
    let head_end = lines.len().min(head_lines);
    let tail_start = if omitted == 0 {
        head_end
    } else {
        lines.len().saturating_sub(tail_lines)
    };

    for (index, line) in lines.iter().take(head_end).enumerate() {
        let terminal_line = index + 1 == lines.len();
        let rendered = if terminal_line {
            bounded_terminal_line(line)
        } else {
            crate::utils::truncate(line, 120)
        };
        result.push_str(&format!("{}. {rendered}\n", index + 1));
    }
    if omitted > 0 {
        result.push_str(&format!("\n… {omitted} output lines omitted …\n\n"));
    }
    for (index, line) in lines.iter().enumerate().skip(tail_start) {
        let terminal_line = index + 1 == lines.len();
        let rendered = if terminal_line {
            bounded_terminal_line(line)
        } else {
            crate::utils::truncate(line, 120)
        };
        result.push_str(&format!("{}. {rendered}\n", index + 1));
    }

    result.trim().to_string()
}

fn bounded_terminal_line(line: &str) -> String {
    const MAX_TERMINAL_CHARS: usize = 512;
    const TERMINAL_HEAD_CHARS: usize = MAX_TERMINAL_CHARS / 2;
    const TERMINAL_TAIL_CHARS: usize = MAX_TERMINAL_CHARS - TERMINAL_HEAD_CHARS;

    if line.chars().count() <= MAX_TERMINAL_CHARS {
        return line.to_owned();
    }
    let head = line.chars().take(TERMINAL_HEAD_CHARS).collect::<String>();
    let tail = line
        .chars()
        .rev()
        .take(TERMINAL_TAIL_CHARS)
        .collect::<String>()
        .chars()
        .rev()
        .collect::<String>();
    let omitted_bytes = line
        .len()
        .saturating_sub(head.len())
        .saturating_sub(tail.len());
    format!(
        "{head} … {omitted_bytes} terminal bytes omitted; recover with \
         HZR_RAW_FIDELITY=1 HZR_RAW_FIDELITY_REASON=complete_log hzr exec run '<command>' … {tail}"
    )
}

/// True when `text` already communicates failure.
///
/// This is a DENYLIST, deliberately. The exit guard fires unless a non-zero-exit
/// filter result reads as a failure, so a new filter or a reworded green summary
/// can never silently bypass it — the default is the failure fallback. Only
/// phrases that genuinely communicate failure belong here; green verdicts
/// ("N passed", "No issues found", "All files formatted correctly") must stay
/// marker-free so the guard catches them.
fn looks_failed(text: &str) -> bool {
    let text = text.to_lowercase();
    NONZERO_FAILED.is_match(&text)
        || NONZERO_ERRORS.is_match(&text)
        || NONZERO_ISSUES.is_match(&text)
        || NONZERO_WARNINGS.is_match(&text)
        || NONZERO_PROBLEMS.is_match(&text)
        || (FAILED_WORD.is_match(&text) && !FAIL_ZERO.is_match(&text))
        || (FAILURES_WORD.is_match(&text) && !FAILURES_ZERO.is_match(&text))
        || BARE_ERROR.is_match(&text)
        || EXCEPTION.is_match(&text)
        || NEED_FORMATTING.is_match(&text)
        || TIMED_OUT.is_match(&text)
        || has_failed_word(&text)
}

/// Enforce the exit-code invariant: a filter must never render an all-green
/// summary when the child exited non-zero.
///
/// A compacted summary that says "No tests collected" next to exit 2, or
/// "All files formatted correctly" next to exit 1, is worse than no filtering at
/// all — it converts a hard failure into a confident pass.
pub fn guard_exit(raw: &str, exit_code: i32, tool: &str, filtered: &str) -> String {
    if exit_code == 0 || looks_failed(filtered) {
        return filtered.to_string();
    }
    failure_fallback(tool, exit_code, raw)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 0.10.0: a file named error.rs in a capped listing is content, not a failure
    #[test]
    fn content_guard_ignores_failure_words_in_listed_names() {
        let raw = (0..80)
            .map(|index| format!("src/module_{index}/mod.rs"))
            .chain(["src/error.rs".to_owned(), "src/panic_hook.rs".to_owned()])
            .collect::<Vec<_>>()
            .join("\n");
        let capped = "82F 81D:\n\nsrc/module_0/ mod.rs\n+81 more";
        assert_eq!(never_worse(&raw, capped), raw, "legacy guard reverts");
        assert_eq!(never_worse_content(&raw, capped), capped);
        assert_eq!(never_worse_content(&raw, ""), raw);
        assert_eq!(never_worse_content("ab", "abcdefghijkl"), "ab");
    }

    #[test]
    fn keeps_filtered_when_smaller() {
        let raw = "a".repeat(400);
        assert_eq!(never_worse(&raw, "ok"), "ok");
    }

    #[test]
    fn falls_back_to_raw_when_filtered_bigger() {
        let raw = "{}";
        let filtered = "{\n  \"pretty\": true\n}";
        assert_eq!(never_worse(raw, filtered), raw);
    }

    #[test]
    fn tie_keeps_filtered() {
        assert_eq!(never_worse("abcd", "wxyz"), "wxyz");
    }

    #[test]
    fn token_boundary_follows_estimate_tokens() {
        assert_eq!(never_worse("abcd", "abcde"), "abcd");
        assert_eq!(never_worse("abcdefgh", "ijklmnop"), "ijklmnop");
    }

    #[test]
    fn empty_raw_returns_raw() {
        assert_eq!(never_worse("", "0 matches"), "");
    }

    #[test]
    fn nonempty_raw_never_becomes_empty() {
        assert_eq!(never_worse("data", ""), "data");
        assert_eq!(never_worse("data", "   \n"), "data");
    }

    #[test]
    fn failure_signal_is_not_removed_by_a_smaller_rendering() {
        assert_eq!(
            never_worse("compile error: missing item", "short"),
            "compile error: missing item"
        );
    }

    #[test]
    fn checksum_protocol_is_exact_even_when_a_summary_is_smaller() {
        let raw = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef  artifact.bin";
        assert_eq!(never_worse(raw, "ok"), raw);
    }

    #[test]
    fn structured_record_protocols_fall_back_to_raw_on_omission() {
        for raw in [
            "{\"items\":[{\"id\":1},{\"id\":2}]}",
            "{\"id\":1}\n{\"id\":2}",
            "id,name\n1,alpha\n2,beta",
            " M src/lib.rs\n?? new.txt",
            "first\0second\0",
        ] {
            assert_eq!(never_worse(raw, "1 record"), raw, "{raw:?}");
        }
    }

    #[test]
    fn both_empty_returns_filtered() {
        assert_eq!(never_worse("", ""), "");
    }

    #[test]
    fn zero_exit_keeps_the_filtered_summary() {
        assert_eq!(
            guard_exit("raw", 0, "pytest", "12 passed"),
            "12 passed",
            "a passing run must not be rewritten"
        );
    }

    #[test]
    fn green_verdicts_are_replaced_on_a_non_zero_exit() {
        for green in [
            "No tests collected",
            "All files formatted correctly",
            "No issues found",
            "Go vet: No issues found",
            "12 passed",
            "0 failed",
            "Failures: 0",
            "FAIL (0)",
            "No errors found",
        ] {
            let guarded = guard_exit("raw tail line", 1, "tool", green);
            assert!(
                guarded.starts_with("tool: failed (exit 1)"),
                "{green:?} must not survive a non-zero exit, got: {guarded}"
            );
        }
    }

    #[test]
    fn results_that_already_read_as_failures_are_left_alone() {
        for failing in [
            "1 failed",
            "10 failed",
            "3 errors",
            "golangci-lint: 5 issues in 3 files",
            "error TS2322: bad type",
            "thread 'main' panicked at src/lib.rs:1",
            "2 files would be reformatted",
            "Failures: 2",
            "build failed",
        ] {
            assert_eq!(
                guard_exit("raw", 1, "tool", failing),
                failing,
                "{failing:?} already communicates failure"
            );
        }
    }

    #[test]
    fn failure_fallback_keeps_head_and_terminal_evidence() {
        let raw = (1..=100)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let rendered = failure_fallback("tool", 137, &raw);
        assert!(rendered.starts_with("tool: failed (exit 137)"));
        assert!(rendered.contains("80 output lines omitted"));
        assert!(rendered.contains("1. line 1"));
        assert!(rendered.contains("100. line 100"));
        assert!(!rendered.contains("11. line 11"));
    }

    #[test]
    fn failure_fallback_preserves_a_long_terminal_cause() {
        let terminal = format!("fatal: {} terminal-cause-sentinel", "x".repeat(200));
        let raw = format!("setup\n{terminal}");
        let rendered = failure_fallback("tool", 1, &raw);
        assert!(rendered.contains(&terminal));
        assert!(rendered.ends_with("terminal-cause-sentinel"));
    }

    #[test]
    fn failure_fallback_bounds_adversarial_terminal_line_and_preserves_tail() {
        let terminal = format!(
            "fatal-json:{}:terminal-cause-sentinel",
            "A".repeat(1_000_000)
        );
        let rendered = failure_fallback("tool", 1, &terminal);
        assert!(
            rendered.len() < 2_000,
            "fallback grew to {} bytes",
            rendered.len()
        );
        assert!(rendered.contains("fatal-json:"));
        assert!(rendered.contains("terminal bytes omitted"));
        assert!(rendered.contains("HZR_RAW_FIDELITY_REASON=complete_log"));
        assert!(rendered.ends_with("terminal-cause-sentinel"));
    }

    #[test]
    fn failure_fallback_without_output_still_names_the_exit() {
        assert_eq!(
            failure_fallback("tool", 2, "   \n \n"),
            "tool: failed (exit 2)"
        );
    }

    #[test]
    fn indented_cargo_output_is_not_mistaken_for_git_porcelain() {
        let raw = "    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.04s\n";
        assert_eq!(
            never_worse(raw, "cargo clippy: No issues found"),
            "cargo clippy: No issues found"
        );
    }

    #[test]
    fn timeout_summary_is_recognized_as_failure_by_guard_exit() {
        for summary in [
            "cargo nextest: 0 passed, 1 timed out (5.00s)",
            "TIMEOUT [ 5.00s] crate::slow_test",
            "command timeout after 10s",
        ] {
            assert_eq!(
                guard_exit("raw", 100, "cargo nextest", summary),
                summary,
                "timeout summary must not be overwritten by fallback: {summary}"
            );
        }
    }

    #[test]
    fn never_worse_for_exit_preserves_empty_output_failure_summary() {
        let guarded = guard_exit("", 1, "bun", "ok");
        assert_eq!(guarded, "bun: failed (exit 1)");
        assert_eq!(
            never_worse_for_exit("", &guarded, 1),
            "bun: failed (exit 1)"
        );
        assert_eq!(
            never_worse_rendered_for_exit("   \n", &guarded, 2),
            "bun: failed (exit 1)"
        );
        // При успешном коде возврата пустой вывод остаётся пустым.
        assert_eq!(never_worse_for_exit("", "ok", 0), "");
    }
}
