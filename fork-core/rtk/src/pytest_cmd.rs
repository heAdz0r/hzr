use crate::stream::RelayedOutput; // 0.11.0 (US-007): relay signals while capturing
use crate::tracking;
use crate::utils::{strip_ansi, truncate};
use anyhow::{Context, Result};
use std::process::Command;

#[derive(Debug, PartialEq)]
enum ParseState {
    Header,
    TestProgress,
    Failures,
    Summary,
}

pub fn run(args: &[String], verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    // Try to detect pytest command (could be "pytest", "python -m pytest", etc.)
    let mut cmd = if let Ok(binary) = crate::utils::resolve_binary("pytest") {
        Command::new(binary)
    } else {
        // Fallback to python -m pytest
        let mut c = Command::new("python");
        c.arg("-m").arg("pytest");
        c
    };

    // Force short traceback and quiet mode for compact output
    let has_tb_flag = args.iter().any(|a| a.starts_with("--tb"));
    let has_quiet_flag = args.iter().any(|a| a == "-q" || a == "--quiet");

    if !has_tb_flag {
        cmd.arg("--tb=short");
    }
    if !has_quiet_flag {
        cmd.arg("-q");
    }

    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!("Running: pytest --tb=short -q {}", args.join(" "));
    }

    let output = cmd
        .output_relayed()
        .context("Failed to run pytest. Is it installed? Try: pip install pytest")?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let raw = format!("{}\n{}", stdout, stderr);

    let exit_code = crate::stream::status_to_exit_code(output.status);
    let clean = strip_ansi(&raw);
    let mut filtered = filter_pytest_output(&clean);
    if exit_code != 0 && exit_code != PYTEST_EXIT_NO_TESTS && filtered == PYTEST_NO_TESTS {
        filtered = truncate(clean.trim(), 2000);
    }
    // A collection error exits non-zero while the summary still reads green;
    // the guard replaces any such verdict with the failure fallback.
    if exit_code != PYTEST_EXIT_NO_TESTS {
        filtered = crate::guard::guard_exit(&clean, exit_code, "pytest", &filtered);
    }
    let shown = crate::guard::never_worse_for_exit(&clean, &filtered, exit_code);
    if let Some(hint) = crate::tee::tee_and_hint(&raw, "pytest", exit_code) {
        // upstream sync: tee
        println!("{}\n{}", shown, hint);
    } else if !shown.is_empty() {
        if shown.ends_with('\n') {
            print!("{}", shown);
        } else {
            println!("{}", shown);
        }
    }

    // Include stderr if present (import errors, etc.)
    if !stderr.trim().is_empty() {
        eprintln!("{}", stderr.trim());
    }

    timer.track(
        &format!("pytest {}", args.join(" ")),
        &format!("rtk pytest {}", args.join(" ")),
        &raw,
        shown,
    );

    // Preserve exit code for CI/CD
    if !output.status.success() {
        std::process::exit(exit_code); // upstream sync: use exit_code
    }

    Ok(())
}

const PYTEST_NO_TESTS: &str = "Pytest: No tests collected";
const PYTEST_EXIT_NO_TESTS: i32 = 5;

/// Проверяет, является ли строка итоговой сводкой pytest — как в обычном режиме
/// (`=== 2 failed, 15 passed in 0.02s ===`), так и в тихом режиме `-q` (`2 failed, 15 passed in 0.02s`).
fn is_pytest_summary_line(trimmed: &str) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let inner = trimmed.trim_matches('=').trim();
    if inner.is_empty() {
        return false;
    }
    // Исключаем строки FAILED/ERROR и заголовки секций.
    if inner.starts_with("FAILED ")
        || inner.starts_with("ERROR ")
        || inner.contains("test session starts")
        || inner.contains("short test summary")
    {
        return false;
    }
    let (passed, failed, skipped, errors) = parse_summary_counts(inner);
    let has_counts = passed > 0 || failed > 0 || skipped > 0 || errors > 0;
    if !has_counts {
        return false;
    }
    trimmed.starts_with("===") || inner.contains(" in ")
}

/// Извлекает длительность из итоговой строки pytest (например `"0.02s"` из `"... in 0.02s"`).
fn extract_duration(summary: &str) -> Option<&str> {
    let inner = summary.trim_matches('=').trim();
    let (_, after_in) = inner.rsplit_once(" in ")?;
    let token = after_in.split_whitespace().next()?;
    token.ends_with('s').then_some(token)
}

/// Извлекает короткое имя теста для дедупликации между `=== FAILURES ===` и `short test summary info`.
fn failure_dedup_key(block: &str) -> Option<String> {
    let first = block.lines().next()?.trim();
    if first.starts_with("___") {
        let name = first.trim_matches('_').trim();
        return (!name.is_empty()).then(|| name.to_string());
    }
    if let Some(rest) = first
        .strip_prefix("FAILED ")
        .or_else(|| first.strip_prefix("ERROR "))
    {
        let test_path = rest.split(" - ").next().unwrap_or(rest).trim();
        let short = test_path
            .rsplit("::")
            .next()
            .unwrap_or(test_path)
            .replace("::", ".");
        return (!short.is_empty()).then_some(short);
    }
    None
}

/// Parse pytest output using state machine
pub(crate) fn filter_pytest_output(output: &str) -> String {
    let mut state = ParseState::Header;
    let mut test_files: Vec<String> = Vec::new();
    let mut failure_blocks: Vec<String> = Vec::new();
    let mut summary_failures: Vec<String> = Vec::new();
    let mut current_failure: Vec<String> = Vec::new();
    let mut summary_line = String::new();

    for line in output.lines() {
        let trimmed = line.trim();

        // State transitions
        if trimmed.starts_with("===") && trimmed.contains("test session starts") {
            state = ParseState::Header;
            continue;
        } else if trimmed.starts_with("===")
            && (trimmed.contains("FAILURES") || trimmed.contains("ERRORS"))
        {
            state = ParseState::Failures;
            continue;
        } else if trimmed.starts_with("===") && trimmed.contains("short test summary") {
            state = ParseState::Summary;
            if !current_failure.is_empty() {
                failure_blocks.push(current_failure.join("\n"));
                current_failure.clear();
            }
            continue;
        } else if is_pytest_summary_line(trimmed) {
            if !current_failure.is_empty() {
                failure_blocks.push(current_failure.join("\n"));
                current_failure.clear();
            }
            summary_line = trimmed.to_string();
            continue;
        }

        // Process based on state
        match state {
            ParseState::Header => {
                if trimmed.starts_with("collected") {
                    state = ParseState::TestProgress;
                }
            }
            ParseState::TestProgress => {
                // Lines like "tests/test_foo.py ....  [ 40%]"
                if !trimmed.is_empty()
                    && !trimmed.starts_with("===")
                    && (trimmed.contains(".py") || trimmed.contains("%]"))
                {
                    test_files.push(trimmed.to_string());
                }
            }
            ParseState::Failures => {
                if trimmed.starts_with("___") {
                    if !current_failure.is_empty() {
                        failure_blocks.push(current_failure.join("\n"));
                        current_failure.clear();
                    }
                    current_failure.push(trimmed.to_string());
                } else if !trimmed.is_empty() && !trimmed.starts_with("===") {
                    // Сохраняем оригинальный отступ для строк `E   ...`, убирая лишь хвостовые пробелы.
                    current_failure.push(line.trim_end().to_string());
                }
            }
            ParseState::Summary => {
                if trimmed.starts_with("FAILED ") || trimmed.starts_with("ERROR ") {
                    summary_failures.push(trimmed.to_string());
                }
            }
        }
    }

    if !current_failure.is_empty() {
        failure_blocks.push(current_failure.join("\n"));
    }

    // Объединяем детальные блоки из FAILURES и только те строки из short test summary info,
    // которых ещё нет в детальных блоках — без дублирования одного и того же теста.
    let mut seen_names: std::collections::HashSet<String> = failure_blocks
        .iter()
        .filter_map(|b| failure_dedup_key(b))
        .collect();
    let mut failures = failure_blocks;
    for line in summary_failures {
        if let Some(key) = failure_dedup_key(&line) {
            if seen_names.insert(key) {
                failures.push(line);
            }
        } else {
            failures.push(line);
        }
    }

    // Build compact output
    build_pytest_summary(&summary_line, &test_files, &failures)
}

fn build_pytest_summary(summary: &str, _test_files: &[String], failures: &[String]) -> String {
    let (passed, failed, skipped, errors) = parse_summary_counts(summary);
    let total_bad = failed + errors;

    if total_bad == 0 && passed > 0 {
        return format!("✓ Pytest: {} passed", passed);
    }

    if passed == 0 && total_bad == 0 && failures.is_empty() {
        return PYTEST_NO_TESTS.to_string();
    }

    let mut header_parts = Vec::new();
    if passed > 0 {
        header_parts.push(format!("{} passed", passed));
    }
    if failed > 0 {
        header_parts.push(format!("{} failed", failed));
    }
    if errors > 0 {
        header_parts.push(format!(
            "{} error{}",
            errors,
            if errors == 1 { "" } else { "s" }
        ));
    }
    if skipped > 0 {
        header_parts.push(format!("{} skipped", skipped));
    }
    if header_parts.is_empty() && !failures.is_empty() {
        header_parts.push(format!("{} failed", failures.len()));
    }

    let mut result = format!("Pytest: {}", header_parts.join(", "));
    if let Some(dur) = extract_duration(summary) {
        result.push_str(&format!(" in {}", dur));
    }

    if failures.is_empty() {
        return result;
    }

    result.push_str("\n\nFailures:\n");

    let max_shown = 10;
    for (i, failure) in failures.iter().take(max_shown).enumerate() {
        let lines: Vec<&str> = failure.lines().collect();

        if let Some(first_line) = lines.first() {
            let first_trimmed = first_line.trim();
            if first_trimmed.starts_with("___") {
                let test_name = first_trimmed.trim_matches('_').trim();
                result.push_str(&format!("{}. [FAIL] {}\n", i + 1, test_name));
            } else if first_trimmed.starts_with("FAILED ") || first_trimmed.starts_with("ERROR ") {
                let rest = first_trimmed
                    .strip_prefix("FAILED ")
                    .or_else(|| first_trimmed.strip_prefix("ERROR "))
                    .unwrap_or(first_trimmed);
                let parts: Vec<&str> = rest.splitn(2, " - ").collect();
                if let Some(test_path) = parts.first() {
                    result.push_str(&format!("{}. [FAIL] {}\n", i + 1, test_path));
                }
                if parts.len() > 1 {
                    result.push_str(&format!("  {}\n", truncate(parts[1], 120)));
                }
                if i + 1 < failures.len().min(max_shown) {
                    result.push('\n');
                }
                continue;
            }
        }

        // Извлекаем location-строки (`file.py:line:...`) и строки утверждений `E ...`
        // (пропуская пустые разделители `E   `), без дублирования исходного кода теста.
        let mut loc_lines: Vec<&str> = Vec::new();
        let mut e_lines: Vec<&str> = Vec::new();
        let mut fallback_lines: Vec<&str> = Vec::new();

        for line in &lines[1..] {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with("E ") || trimmed.starts_with("E\t") {
                if trimmed[1..].trim().is_empty() {
                    continue;
                }
                e_lines.push(trimmed);
            } else if trimmed == "E" {
                continue;
            } else if trimmed.contains(".py:") {
                loc_lines.push(trimmed);
            } else {
                let lower = trimmed.to_lowercase();
                if trimmed.starts_with('>') || lower.contains("assert") || lower.contains("error") {
                    fallback_lines.push(trimmed);
                }
            }
        }

        let mut emitted = 0usize;
        for loc in loc_lines.iter().take(2) {
            result.push_str(&format!("  {}\n", truncate(loc, 120)));
            emitted += 1;
        }
        if !e_lines.is_empty() {
            for e_line in e_lines.iter().take(6) {
                result.push_str(&format!("  {}\n", truncate(e_line, 120)));
                emitted += 1;
            }
        } else {
            for fb in fallback_lines.iter().take(3) {
                result.push_str(&format!("  {}\n", truncate(fb, 120)));
                emitted += 1;
            }
        }
        let _ = emitted;

        if i + 1 < failures.len().min(max_shown) {
            result.push('\n');
        }
    }

    if failures.len() > max_shown {
        result.push_str(&format!(
            "\n... +{} more failures\n",
            failures.len() - max_shown
        ));
    }

    result.trim().to_string()
}

fn parse_summary_counts(summary: &str) -> (usize, usize, usize, usize) {
    let mut passed = 0;
    let mut failed = 0;
    let mut skipped = 0;
    let mut errors = 0;

    let inner = summary.trim_matches('=').trim();
    for part in inner.split(',') {
        let words: Vec<&str> = part.split_whitespace().collect();
        for (i, word) in words.iter().enumerate() {
            if i > 0 {
                if word.contains("passed") {
                    if let Ok(n) = words[i - 1].parse::<usize>() {
                        passed = n;
                    }
                } else if word.contains("failed") {
                    if let Ok(n) = words[i - 1].parse::<usize>() {
                        failed = n;
                    }
                } else if word.contains("skipped") {
                    if let Ok(n) = words[i - 1].parse::<usize>() {
                        skipped = n;
                    }
                } else if word.starts_with("error") {
                    if let Ok(n) = words[i - 1].parse::<usize>() {
                        errors = n;
                    }
                }
            }
        }
    }

    (passed, failed, skipped, errors)
}

#[cfg(test)]
fn parse_summary_line(summary: &str) -> (usize, usize, usize) {
    let (p, f, s, _) = parse_summary_counts(summary);
    (p, f, s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filter_pytest_all_pass() {
        let output = r#"=== test session starts ===
platform darwin -- Python 3.11.0
collected 5 items

tests/test_foo.py .....                                            [100%]

=== 5 passed in 0.50s ==="#;

        let result = filter_pytest_output(output);
        assert!(result.contains("✓ Pytest"));
        assert!(result.contains("5 passed"));
    }

    #[test]
    fn test_filter_pytest_with_failures() {
        let output = r#"=== test session starts ===
collected 5 items

tests/test_foo.py ..F..                                            [100%]

=== FAILURES ===
___ test_something ___

    def test_something():
>       assert False
E       assert False

tests/test_foo.py:10: AssertionError

=== short test summary info ===
FAILED tests/test_foo.py::test_something - assert False
=== 4 passed, 1 failed in 0.50s ==="#;

        let result = filter_pytest_output(output);
        assert!(result.contains("4 passed, 1 failed"));
        assert!(result.contains("test_something"));
        assert!(result.contains("assert False"));
    }

    #[test]
    fn test_filter_pytest_multiple_failures() {
        let output = r#"=== test session starts ===
collected 3 items

tests/test_foo.py FFF                                              [100%]

=== FAILURES ===
___ test_one ___
E   AssertionError: expected 5

___ test_two ___
E   ValueError: invalid value

=== short test summary info ===
FAILED tests/test_foo.py::test_one - AssertionError: expected 5
FAILED tests/test_foo.py::test_two - ValueError: invalid value
FAILED tests/test_foo.py::test_three - KeyError
=== 3 failed in 0.20s ==="#;

        let result = filter_pytest_output(output);
        assert!(result.contains("3 failed"));
        assert!(result.contains("test_one"));
        assert!(result.contains("test_two"));
        assert!(result.contains("expected 5"));
    }

    #[test]
    fn test_filter_pytest_no_tests() {
        let output = r#"=== test session starts ===
collected 0 items

=== no tests ran in 0.00s ==="#;

        let result = filter_pytest_output(output);
        assert!(result.contains("No tests collected"));
    }

    #[test]
    fn test_parse_summary_line() {
        assert_eq!(parse_summary_line("=== 5 passed in 0.50s ==="), (5, 0, 0));
        assert_eq!(
            parse_summary_line("=== 4 passed, 1 failed in 0.50s ==="),
            (4, 1, 0)
        );
        assert_eq!(
            parse_summary_line("=== 3 passed, 1 failed, 2 skipped in 1.0s ==="),
            (3, 1, 2)
        );
    }

    #[test]
    fn test_filter_pytest_quiet_tb_short_compacts_without_duplication() {
        let output = r#"...............FF                                                        [100%]
=================================== FAILURES ===================================
____________________________ test_broken_assertion _____________________________
test_fail.py:9: in test_broken_assertion
    assert result["status"] == "ok", "pytest_sentinel_mismatch"
E   AssertionError: pytest_sentinel_mismatch
E   assert 'error' == 'ok'
E     
E     - ok
E     + error
________________________________ test_zero_div _________________________________
test_fail.py:12: in test_zero_div
    x = 1 / 0
        ^^^^^
E   ZeroDivisionError: division by zero
=========================== short test summary info ============================
FAILED test_fail.py::test_broken_assertion - AssertionError: pytest_sentinel_...
FAILED test_fail.py::test_zero_div - ZeroDivisionError: division by zero
2 failed, 15 passed in 0.02s"#;

        let result = filter_pytest_output(output);
        assert!(
            result.starts_with("Pytest: 15 passed, 2 failed in 0.02s"),
            "{result}"
        );
        assert!(result.contains("test_broken_assertion"), "{result}");
        assert!(result.contains("test_fail.py:9:"), "{result}");
        assert!(result.contains("pytest_sentinel_mismatch"), "{result}");
        assert!(result.contains("test_zero_div"), "{result}");
        assert!(result.contains("test_fail.py:12:"), "{result}");
        assert!(
            result.contains("ZeroDivisionError: division by zero"),
            "{result}"
        );
        // Не должно быть дублирования имён тестов из short test summary info и баннеров ===.
        assert_eq!(
            result.matches("[FAIL] test_broken_assertion").count(),
            1,
            "{result}"
        );
        assert_eq!(
            result.matches("[FAIL] test_zero_div").count(),
            1,
            "{result}"
        );
        assert!(!result.contains("==="), "{result}");
        assert!(
            result.len() < 360,
            "expected compact output (<360 B), got {} B:\n{result}",
            result.len()
        );
    }
}
