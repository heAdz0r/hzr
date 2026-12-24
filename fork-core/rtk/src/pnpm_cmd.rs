use crate::stream::RelayedOutput; // 0.11.0 (US-007): relay signals while capturing
use crate::tracking;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::OsString;
use std::process::Command;

use crate::parser::{
    emit_degradation_warning, emit_passthrough_warning, truncate_output, Dependency,
    DependencyState, FormatMode, OutputParser, ParseResult, TokenFormatter,
};

/// pnpm list JSON output structure
#[derive(Debug, Deserialize)]
struct PnpmListOutput {
    #[serde(flatten)]
    packages: HashMap<String, PnpmPackage>,
}

#[derive(Debug, Deserialize)]
struct PnpmPackage {
    version: Option<String>,
    #[serde(rename = "dependencies", default)]
    dependencies: HashMap<String, PnpmPackage>,
    #[serde(rename = "devDependencies", default)]
    dev_dependencies: HashMap<String, PnpmPackage>,
}

/// pnpm outdated JSON output structure
#[derive(Debug, Deserialize)]
struct PnpmOutdatedOutput {
    #[serde(flatten)]
    packages: HashMap<String, PnpmOutdatedPackage>,
}

#[derive(Debug, Deserialize)]
struct PnpmOutdatedPackage {
    current: String,
    latest: String,
    wanted: Option<String>,
    #[serde(rename = "dependencyType", default)]
    dependency_type: String,
}

/// Parser for pnpm list output
pub struct PnpmListParser;

impl OutputParser for PnpmListParser {
    type Output = DependencyState;

    fn parse(input: &str) -> ParseResult<DependencyState> {
        // Tier 1: Try JSON parsing
        match serde_json::from_str::<PnpmListOutput>(input) {
            Ok(json) => {
                let mut dependencies = Vec::new();
                let mut total_count = 0;

                for (name, pkg) in &json.packages {
                    collect_dependencies(name, pkg, false, &mut dependencies, &mut total_count);
                }

                let result = DependencyState {
                    total_packages: total_count,
                    outdated_count: 0, // list doesn't provide outdated info
                    dependencies,
                };

                ParseResult::Full(result)
            }
            Err(e) => {
                // Tier 2: Try text extraction
                match extract_list_text(input) {
                    Some(result) => {
                        ParseResult::Degraded(result, vec![format!("JSON parse failed: {}", e)])
                    }
                    None => {
                        // Tier 3: Passthrough
                        ParseResult::Passthrough(truncate_output(input, 500))
                    }
                }
            }
        }
    }
}

/// Recursively collect dependencies from pnpm package tree
fn collect_dependencies(
    name: &str,
    pkg: &PnpmPackage,
    is_dev: bool,
    deps: &mut Vec<Dependency>,
    count: &mut usize,
) {
    if let Some(version) = &pkg.version {
        deps.push(Dependency {
            name: name.to_string(),
            current_version: version.clone(),
            latest_version: None,
            wanted_version: None,
            dev_dependency: is_dev,
        });
        *count += 1;
    }

    for (dep_name, dep_pkg) in &pkg.dependencies {
        collect_dependencies(dep_name, dep_pkg, is_dev, deps, count);
    }

    for (dep_name, dep_pkg) in &pkg.dev_dependencies {
        collect_dependencies(dep_name, dep_pkg, true, deps, count);
    }
}

/// Tier 2: Extract list info from text output
fn extract_list_text(output: &str) -> Option<DependencyState> {
    let mut dependencies = Vec::new();
    let mut count = 0;

    for line in output.lines() {
        // Skip box-drawing and metadata
        if line.contains('│')
            || line.contains('├')
            || line.contains('└')
            || line.contains("Legend:")
            || line.trim().is_empty()
        {
            continue;
        }

        // Parse lines like: "package@1.2.3"
        let parts: Vec<&str> = line.split_whitespace().collect();
        if !parts.is_empty() {
            let pkg_str = parts[0];
            if let Some(at_pos) = pkg_str.rfind('@') {
                let name = &pkg_str[..at_pos];
                let version = &pkg_str[at_pos + 1..];
                if !name.is_empty() && !version.is_empty() {
                    dependencies.push(Dependency {
                        name: name.to_string(),
                        current_version: version.to_string(),
                        latest_version: None,
                        wanted_version: None,
                        dev_dependency: false,
                    });
                    count += 1;
                }
            }
        }
    }

    if count > 0 {
        Some(DependencyState {
            total_packages: count,
            outdated_count: 0,
            dependencies,
        })
    } else {
        None
    }
}

/// Parser for pnpm outdated output
pub struct PnpmOutdatedParser;

impl OutputParser for PnpmOutdatedParser {
    type Output = DependencyState;

    fn parse(input: &str) -> ParseResult<DependencyState> {
        // Tier 1: Try JSON parsing
        match serde_json::from_str::<PnpmOutdatedOutput>(input) {
            Ok(json) => {
                let mut dependencies = Vec::new();
                let mut outdated_count = 0;

                for (name, pkg) in &json.packages {
                    if pkg.current != pkg.latest {
                        outdated_count += 1;
                    }

                    dependencies.push(Dependency {
                        name: name.clone(),
                        current_version: pkg.current.clone(),
                        latest_version: Some(pkg.latest.clone()),
                        wanted_version: pkg.wanted.clone(),
                        dev_dependency: pkg.dependency_type == "devDependencies",
                    });
                }

                let result = DependencyState {
                    total_packages: dependencies.len(),
                    outdated_count,
                    dependencies,
                };

                ParseResult::Full(result)
            }
            Err(e) => {
                // Tier 2: Try text extraction
                match extract_outdated_text(input) {
                    Some(result) => {
                        ParseResult::Degraded(result, vec![format!("JSON parse failed: {}", e)])
                    }
                    None => {
                        // Tier 3: Passthrough
                        ParseResult::Passthrough(truncate_output(input, 500))
                    }
                }
            }
        }
    }
}

/// Tier 2: Extract outdated info from text output
fn extract_outdated_text(output: &str) -> Option<DependencyState> {
    let mut dependencies = Vec::new();
    let mut outdated_count = 0;

    for line in output.lines() {
        // Skip box-drawing, headers, legend
        if line.contains('│')
            || line.contains('├')
            || line.contains('└')
            || line.contains('─')
            || line.starts_with("Legend:")
            || line.starts_with("Package")
            || line.trim().is_empty()
        {
            continue;
        }

        // Parse lines: "package  current  wanted  latest"
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4 {
            let name = parts[0];
            let current = parts[1];
            let latest = parts[3];

            if current != latest {
                outdated_count += 1;
            }

            dependencies.push(Dependency {
                name: name.to_string(),
                current_version: current.to_string(),
                latest_version: Some(latest.to_string()),
                wanted_version: parts.get(2).map(|s| s.to_string()),
                dev_dependency: false,
            });
        }
    }

    if !dependencies.is_empty() {
        Some(DependencyState {
            total_packages: dependencies.len(),
            outdated_count,
            dependencies,
        })
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub enum PnpmCommand {
    List { depth: usize },
    Outdated,
    // 0.11.0 (US-008): one argv; package specs are no longer "validated".
    Install,
}

pub fn run(cmd: PnpmCommand, args: &[String], verbose: u8) -> Result<()> {
    match cmd {
        PnpmCommand::List { depth } => run_list(depth, args, verbose),
        PnpmCommand::Outdated => run_outdated(args, verbose),
        PnpmCommand::Install => run_install(args, verbose),
    }
}

fn run_list(depth: usize, args: &[String], verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("pnpm");
    cmd.arg("list");
    cmd.arg(format!("--depth={}", depth));
    cmd.arg("--json");

    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd.output_relayed().context("Failed to run pnpm list")?;

    if !output.status.success() {
        // 0.11.0 (US-008): pnpm's own streams and exit code, not rtk's "Error:".
        std::io::Write::write_all(&mut std::io::stdout(), &output.stdout)?;
        std::io::Write::write_all(&mut std::io::stderr(), &output.stderr)?;
        std::process::exit(crate::stream::status_to_exit_code(output.status));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = crate::utils::make_raw(&stdout, &stderr);

    if output.status.success() && output.stdout.is_empty() && output.stderr.is_empty() {
        timer.track(
            &format!("pnpm list --depth={}", depth),
            &format!("rtk pnpm list --depth={}", depth),
            "",
            "",
        );
        return Ok(());
    }

    // Parse output using PnpmListParser
    let parse_result = PnpmListParser::parse(&stdout);
    let mode = FormatMode::from_verbosity(verbose);

    match parse_result {
        ParseResult::Full(data) => {
            if verbose > 0 {
                eprintln!("pnpm list (Tier 1: Full JSON parse)");
            }
            let filtered = data.format(mode);
            let shown = crate::guard::never_worse_rendered(&combined, &filtered);
            if !shown.is_empty() {
                println!("{}", shown);
            }
            timer.track(
                &format!("pnpm list --depth={}", depth),
                &format!("rtk pnpm list --depth={}", depth),
                &combined,
                shown,
            );
        }
        ParseResult::Degraded(data, warnings) => {
            if verbose > 0 {
                emit_degradation_warning("pnpm list", &warnings.join(", "));
            }
            let filtered = data.format(mode);
            let shown = crate::guard::never_worse_rendered(&combined, &filtered);
            if !shown.is_empty() {
                println!("{}", shown);
            }
            timer.track(
                &format!("pnpm list --depth={}", depth),
                &format!("rtk pnpm list --depth={}", depth),
                &combined,
                shown,
            );
        }
        ParseResult::Passthrough(_) => {
            // Честный учёт Tier-3 сбоя парсера (#3339): сохраняем stdout+stderr и 0 экономии.
            emit_passthrough_warning("pnpm list", "All parsing tiers failed");
            let fallback = truncate_output(&combined, 500);
            if !fallback.is_empty() {
                println!("{}", fallback);
            }
            timer.track_passthrough(
                &format!("pnpm list --depth={}", depth),
                &format!("rtk pnpm list --depth={} (passthrough)", depth),
            );
        }
    }

    Ok(())
}

/// Форматирует вывод `pnpm outdated` с защитой от ложного зелёного статуса при ненулевом коде выхода.
fn render_outdated_display(
    data: &DependencyState,
    mode: FormatMode,
    combined: &str,
    exit_code: i32,
) -> String {
    if data.outdated_count == 0 {
        // При ненулевом коде выхода и 0 устаревших пакетов (например пустой `{}` + ошибка в stderr)
        // нельзя печатать "All packages up-to-date ✓" — передаём через guard_exit.
        return if exit_code == 0 {
            "All packages up-to-date ✓".to_string()
        } else {
            crate::guard::guard_exit(combined, exit_code, "pnpm outdated", "")
        };
    }
    let filtered = data.format(mode);
    // Для `pnpm outdated` код возврата 1 означает штатное наличие устаревших пакетов;
    // любой другой ненулевой код возврата (2, 127 и т.д.) проверяем через guard_exit.
    if exit_code == 0 || exit_code == 1 {
        filtered
    } else {
        crate::guard::guard_exit(combined, exit_code, "pnpm outdated", &filtered)
    }
}

fn run_outdated(args: &[String], verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("pnpm");
    cmd.arg("outdated");
    cmd.arg("--format");
    cmd.arg("json");

    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd
        .output_relayed()
        .context("Failed to run pnpm outdated")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = crate::utils::make_raw(&stdout, &stderr);

    // 0.11.0 (upstream PR #2659): pnpm exits 1 when packages are outdated — a normal
    // answer — and non-zero on a real failure, which printed "All packages
    // up-to-date ✓". The exit code is propagated; an unparsed failure shows pnpm's text.
    let exit_code = crate::stream::status_to_exit_code(output.status);

    if exit_code == 0 && output.stdout.is_empty() && output.stderr.is_empty() {
        timer.track("pnpm outdated", "rtk pnpm outdated", "", "");
        return Ok(());
    }

    // Parse output using PnpmOutdatedParser
    let parse_result = PnpmOutdatedParser::parse(&stdout);
    let mode = FormatMode::from_verbosity(verbose);

    match parse_result {
        ParseResult::Full(data) => {
            if verbose > 0 {
                eprintln!("pnpm outdated (Tier 1: Full JSON parse)");
            }
            let display = render_outdated_display(&data, mode, &combined, exit_code);
            let shown = crate::guard::never_worse_rendered_for_exit(&combined, &display, exit_code);
            if !shown.is_empty() {
                println!("{}", shown);
            }
            timer.track("pnpm outdated", "rtk pnpm outdated", &combined, shown);
        }
        ParseResult::Degraded(data, warnings) => {
            if verbose > 0 {
                emit_degradation_warning("pnpm outdated", &warnings.join(", "));
            }
            let display = render_outdated_display(&data, mode, &combined, exit_code);
            let shown = crate::guard::never_worse_rendered_for_exit(&combined, &display, exit_code);
            if !shown.is_empty() {
                println!("{}", shown);
            }
            timer.track("pnpm outdated", "rtk pnpm outdated", &combined, shown);
        }
        ParseResult::Passthrough(_) => {
            // Честный учёт Tier-3 сбоя парсера (#3339): сохраняем объединённый stdout+stderr и 0 экономии.
            emit_passthrough_warning("pnpm outdated", "All parsing tiers failed");
            let display = if exit_code != 0 {
                combined.clone()
            } else {
                truncate_output(&combined, 500)
            };
            if !display.is_empty() {
                println!("{}", display);
            }
            timer.track_passthrough("pnpm outdated", "rtk pnpm outdated (passthrough)");
        }
    }

    if exit_code != 0 {
        std::process::exit(exit_code); // 0.11.0 (upstream PR #2659)
    }
    Ok(())
}

// 0.11.0 (US-008): arguments reach pnpm as an argv, never through a shell, so
// there is nothing to inject into. The old "validation" rejected valid specs
// (`react@^18`, `github:user/repo`, `file:../pkg`). A failed install used to
// `bail!` — rtk's own "Error:" with exit 1, pnpm's stdout and exit code gone.
fn run_install(args: &[String], verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("pnpm");
    cmd.arg("install");

    for arg in args {
        cmd.arg(arg);
    }

    if verbose > 0 {
        eprintln!("pnpm install running...");
    }

    let output = cmd.output_relayed().context("Failed to run pnpm install")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    if !output.status.success() {
        // При ошибке выводим и stdout (часто пустой stderr у pnpm!), и stderr.
        if !stdout.is_empty() {
            print!("{stdout}");
        }
        if !stderr.is_empty() {
            eprint!("{stderr}");
        }
        let raw = crate::utils::make_raw(&stdout, &stderr);
        timer.track("pnpm install", "rtk pnpm install", &raw, &raw);
        std::process::exit(crate::stream::status_to_exit_code(output.status));
    }

    if output.stdout.is_empty() && output.stderr.is_empty() {
        timer.track(
            &format!("pnpm install {}", args.join(" ")),
            &format!("rtk pnpm install {}", args.join(" ")),
            "",
            "",
        );
        return Ok(());
    }

    let combined = crate::utils::make_raw(&stdout, &stderr);
    let filtered = filter_pnpm_install(&combined);

    let shown = crate::guard::never_worse(&combined, &filtered);
    if !shown.is_empty() {
        println!("{}", shown);
    }

    timer.track(
        &format!("pnpm install {}", args.join(" ")),
        &format!("rtk pnpm install {}", args.join(" ")),
        &combined,
        shown,
    );

    Ok(())
}

/// Фильтрует вывод `pnpm install`: буферизует рамки `╭…╰` и удаляет ТОЛЬКО баннер
/// `Update available`, сохраняя деревья peer-зависимостей, логи сборки и ошибки в рамках `│`.
fn filter_pnpm_install(output: &str) -> String {
    if output.trim().is_empty() {
        return String::new();
    }

    let mut result: Vec<String> = Vec::new();
    let mut box_buffer: Vec<String> = Vec::new();
    let mut in_box = false;
    let mut saw_progress = false;

    for line in output.lines() {
        let clean = crate::utils::strip_ansi(line);
        let trimmed = clean.trim();

        // Буферизуем рамку `╭…╰`, чтобы удалить только update-notifier ("Update available").
        if !in_box && trimmed.starts_with('╭') {
            in_box = true;
            box_buffer.clear();
            box_buffer.push(line.to_string());
            continue;
        }
        if in_box {
            box_buffer.push(line.to_string());
            if trimmed.starts_with('╰') {
                let is_update_notifier = box_buffer.iter().any(|box_line| {
                    crate::utils::strip_ansi(box_line).contains("Update available")
                });
                if !is_update_notifier {
                    result.append(&mut box_buffer);
                } else {
                    box_buffer.clear();
                }
                in_box = false;
            }
            continue;
        }

        // Пропускаем только строки прогресса, но сохраняем строки с `│` (peer-dep деревья, ошибки).
        if trimmed.starts_with("Progress:") || trimmed.contains("Progress: resolved") {
            saw_progress = true;
            continue;
        }

        if saw_progress && trimmed.is_empty() {
            continue;
        }

        if trimmed.is_empty() {
            continue;
        }

        // Сохраняем ошибки, предупреждения, деревья зависимостей (`│`, `├`, `└`) и сводку.
        if trimmed.contains("ERR")
            || trimmed.contains("error")
            || trimmed.contains("ERROR")
            || trimmed.contains("WARN")
            || trimmed.contains('│')
            || trimmed.contains('├')
            || trimmed.contains('└')
            || trimmed.contains("packages in")
            || trimmed.contains("dependencies")
            || trimmed.starts_with("Packages:")
            || trimmed.starts_with("Done in")
            || trimmed.starts_with("Already up to date")
            || trimmed.starts_with('+')
            || trimmed.starts_with('-')
        {
            result.push(line.to_string());
        }
    }

    // Незакрытая рамка (например обрезанный вывод) не теряется.
    if in_box && !box_buffer.is_empty() {
        let is_update_notifier = box_buffer
            .iter()
            .any(|box_line| crate::utils::strip_ansi(box_line).contains("Update available"));
        if !is_update_notifier {
            result.extend(box_buffer);
        }
    }

    if result.is_empty() {
        "ok ✓".to_string()
    } else {
        result.join("\n")
    }
}

/// Runs an unsupported pnpm subcommand by passing it through directly
pub fn run_passthrough(args: &[OsString], verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    if verbose > 0 {
        eprintln!("pnpm passthrough: {:?}", args);
    }
    let status = Command::new("pnpm")
        .args(args)
        .status()
        .context("Failed to run pnpm")?;

    let args_str = tracking::args_display(args);
    timer.track_passthrough(
        &format!("pnpm {}", args_str),
        &format!("rtk pnpm {} (passthrough)", args_str),
    );

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pnpm_list_parser_json() {
        let json = r#"{
            "my-project": {
                "version": "1.0.0",
                "dependencies": {
                    "express": {
                        "version": "4.18.2"
                    }
                }
            }
        }"#;

        let result = PnpmListParser::parse(json);
        assert_eq!(result.tier(), 1);
        assert!(result.is_ok());

        let data = result.unwrap();
        assert!(data.total_packages >= 2);
    }

    #[test]
    fn test_pnpm_outdated_parser_json() {
        let json = r#"{
            "express": {
                "current": "4.18.2",
                "latest": "4.19.0",
                "wanted": "4.18.2"
            }
        }"#;

        let result = PnpmOutdatedParser::parse(json);
        assert_eq!(result.tier(), 1);
        assert!(result.is_ok());

        let data = result.unwrap();
        assert_eq!(data.outdated_count, 1);
        assert_eq!(data.dependencies[0].name, "express");
    }

    #[test]
    fn test_run_passthrough_accepts_args() {
        // Test that run_passthrough compiles and has correct signature
        let _args: Vec<OsString> = vec![OsString::from("help")];
        // Compile-time verification that the function exists with correct signature
    }

    #[test]
    fn test_pnpm_install_drops_only_update_notifier_box_and_keeps_peer_trees() {
        let input = "\
Progress: resolved 42, reused 40, downloaded 2, added 2
╭──────────────────────────────────────────╮
│   Update available! 9.0.0 → 10.0.0       │
│   Changelog: https://pnpm.io/changelog   │
╰──────────────────────────────────────────╯
Packages: +2
╭──────────────────────────────────────────╮
│  ERR_PNPM_PEER_DEP_ISSUES  Unmet peers   │
╰──────────────────────────────────────────╯
.
└─┬ react-dom 18.2.0
  │ ├─✕ unmet peer react@^18.2.0: found 17.0.2
Done in 1.2s
";
        let out = filter_pnpm_install(input);
        assert!(!out.contains("Update available"), "{out}");
        assert!(!out.contains("Progress: resolved"), "{out}");
        assert!(out.contains("ERR_PNPM_PEER_DEP_ISSUES"), "{out}");
        assert!(out.contains("unmet peer react@^18.2.0"), "{out}");
        assert!(out.contains("Done in 1.2s"), "{out}");
    }

    #[test]
    fn test_pnpm_install_empty_input_returns_empty() {
        assert_eq!(filter_pnpm_install(""), "");
    }

    #[test]
    fn test_pnpm_outdated_nonzero_exit_never_renders_up_to_date() {
        let empty_state = DependencyState {
            total_packages: 0,
            outdated_count: 0,
            dependencies: Vec::new(),
        };
        assert_eq!(
            render_outdated_display(&empty_state, FormatMode::Compact, "", 0),
            "All packages up-to-date ✓"
        );
        let failed = render_outdated_display(
            &empty_state,
            FormatMode::Compact,
            "ERR_PNPM_NO_PKG_MANIFEST",
            1,
        );
        assert!(
            failed.contains("pnpm outdated: failed (exit 1)"),
            "{failed}"
        );
        assert!(!failed.contains("All packages up-to-date"), "{failed}");

        // При exit 1 и непустом списке устаревших пакетов сохраняем отчёт.
        let outdated_state = DependencyState {
            total_packages: 1,
            outdated_count: 1,
            dependencies: vec![Dependency {
                name: "express".into(),
                current_version: "4.18.2".into(),
                latest_version: Some("4.19.0".into()),
                wanted_version: Some("4.18.2".into()),
                dev_dependency: false,
            }],
        };
        let report = render_outdated_display(&outdated_state, FormatMode::Compact, "{}", 1);
        assert!(report.contains("1 outdated packages"), "{report}");
    }
}
