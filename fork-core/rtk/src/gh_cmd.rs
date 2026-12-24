//! GitHub CLI (gh) command output compression.
//!
//! Provides token-optimized alternatives to verbose `gh` commands.
//! Focuses on extracting essential information from JSON outputs.

use crate::git;
use crate::tracking;
use crate::utils::{ok_confirmation, truncate};
use anyhow::{Context, Result};
use serde_json::Value;
use std::process::Command;

/// Run a gh command with token-optimized output
pub fn run(subcommand: &str, args: &[String], verbose: u8, ultra_compact: bool) -> Result<()> {
    // 0.11.0 (upstream PR #1661): `--help`/`-h` is gh's own text. `pr comment --help`
    // answered "ok commented" and `pr create --help` stitched "ok created" onto it.
    if args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--help" || a == "-h")
    {
        return run_passthrough("gh", subcommand, args);
    }
    // `--json` selects the caller's own field set, so no per-subcommand summary
    // applies; the only useful transform is removing the field names repeated on
    // every row. Reachable only when the lossless repacker is switched on — the
    // rewrite rule keeps `--json` on exact passthrough otherwise.
    if !has_jq_or_template(args) && args.iter().any(|arg| arg.starts_with("--json")) {
        return run_json_packed(subcommand, args);
    }

    match subcommand {
        "pr" => run_pr(args, verbose, ultra_compact),
        "issue" => run_issue(args, verbose, ultra_compact),
        "run" => run_workflow(args, verbose, ultra_compact),
        "repo" => run_repo(args, verbose, ultra_compact),
        "api" => run_api(args, verbose),
        "release" => run_passthrough("gh", "release", args), // explicit passthrough for release
        _ => {
            // Unknown subcommand, pass through
            run_passthrough("gh", subcommand, args)
        }
    }
}

fn run_pr(args: &[String], verbose: u8, ultra_compact: bool) -> Result<()> {
    if args.is_empty() {
        return run_passthrough("gh", "pr", args);
    }

    match args[0].as_str() {
        "list" => list_prs(&args[1..], verbose, ultra_compact),
        "view" => view_pr(&args[1..], verbose, ultra_compact),
        "checks" => pr_checks(&args[1..], verbose, ultra_compact),
        "status" => pr_status(verbose, ultra_compact),
        "create" => pr_create(&args[1..], verbose),
        "merge" => pr_merge(&args[1..], verbose),
        "diff" => pr_diff(&args[1..], verbose),
        "comment" => pr_action("commented", &args[1..], verbose),
        "edit" => pr_action("edited", &args[1..], verbose),
        _ => run_passthrough("gh", "pr", args),
    }
}

fn list_prs(args: &[String], _verbose: u8, ultra_compact: bool) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args([
        "pr",
        "list",
        "--json",
        "number,title,state,author,updatedAt",
    ]);

    // Pass through additional flags
    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd.output().context("Failed to run gh pr list")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track("gh pr list", "rtk gh pr list", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let json: Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse gh pr list output")?;

    let mut filtered = String::new();

    if let Some(prs) = json.as_array() {
        if ultra_compact {
            filtered.push_str("PRs\n");
            println!("PRs");
        } else {
            filtered.push_str("📋 Pull Requests\n");
            println!("📋 Pull Requests");
        }

        for pr in prs.iter().take(20) {
            let number = pr["number"].as_i64().unwrap_or(0);
            let title = pr["title"].as_str().unwrap_or("???");
            let state = pr["state"].as_str().unwrap_or("???");
            let author = pr["author"]["login"].as_str().unwrap_or("???");

            let state_icon = if ultra_compact {
                match state {
                    "OPEN" => "O",
                    "MERGED" => "M",
                    "CLOSED" => "C",
                    _ => "?",
                }
            } else {
                match state {
                    "OPEN" => "🟢",
                    "MERGED" => "🟣",
                    "CLOSED" => "🔴",
                    _ => "⚪",
                }
            };

            let line = format!(
                "  {} #{} {} ({})\n",
                state_icon,
                number,
                truncate(title, 60),
                author
            );
            filtered.push_str(&line);
            print!("{}", line);
        }

        if prs.len() > 20 {
            let more_line = format!("  ... {} more (use gh pr list for all)\n", prs.len() - 20);
            filtered.push_str(&more_line);
            print!("{}", more_line);
        }
    }

    timer.track("gh pr list", "rtk gh pr list", &raw, &filtered);
    Ok(())
}

fn view_pr(args: &[String], _verbose: u8, ultra_compact: bool) -> Result<()> {
    if args.is_empty() {
        // No args at all — let gh default to current branch
        return run_passthrough("gh", "pr", &prepend_arg("view", args));
    }

    // fix #217 + #196: pass through when args contain flags rtk can't filter
    if should_passthrough_gh_view(args) {
        return run_passthrough("gh", "pr", &prepend_arg("view", args));
    }

    let timer = tracking::TimedExecution::start();
    let pr_number = &args[0];

    let mut cmd = Command::new("gh");
    cmd.args([
        "pr",
        "view",
        pr_number,
        "--json",
        "number,title,state,author,body,url,mergeable,reviews,statusCheckRollup",
    ]);

    let output = cmd.output().context("Failed to run gh pr view")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track(
            &format!("gh pr view {}", pr_number),
            &format!("rtk gh pr view {}", pr_number),
            &stderr,
            &stderr,
        );
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let json: Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse gh pr view output")?;

    let mut filtered = String::new();

    // Extract essential info
    let number = json["number"].as_i64().unwrap_or(0);
    let title = json["title"].as_str().unwrap_or("???");
    let state = json["state"].as_str().unwrap_or("???");
    let author = json["author"]["login"].as_str().unwrap_or("???");
    let url = json["url"].as_str().unwrap_or("");
    let mergeable = json["mergeable"].as_str().unwrap_or("UNKNOWN");

    let state_icon = if ultra_compact {
        match state {
            "OPEN" => "O",
            "MERGED" => "M",
            "CLOSED" => "C",
            _ => "?",
        }
    } else {
        match state {
            "OPEN" => "🟢",
            "MERGED" => "🟣",
            "CLOSED" => "🔴",
            _ => "⚪",
        }
    };

    let line = format!("{} PR #{}: {}\n", state_icon, number, title);
    filtered.push_str(&line);
    print!("{}", line);

    let line = format!("  {}\n", author);
    filtered.push_str(&line);
    print!("{}", line);

    let mergeable_str = match mergeable {
        "MERGEABLE" => "✓",
        "CONFLICTING" => "✗",
        _ => "?",
    };
    let line = format!("  {} | {}\n", state, mergeable_str);
    filtered.push_str(&line);
    print!("{}", line);

    // Show reviews summary
    if let Some(reviews) = json["reviews"]["nodes"].as_array() {
        let approved = reviews
            .iter()
            .filter(|r| r["state"].as_str() == Some("APPROVED"))
            .count();
        let changes = reviews
            .iter()
            .filter(|r| r["state"].as_str() == Some("CHANGES_REQUESTED"))
            .count();

        if approved > 0 || changes > 0 {
            let line = format!(
                "  Reviews: {} approved, {} changes requested\n",
                approved, changes
            );
            filtered.push_str(&line);
            print!("{}", line);
        }
    }

    // Show checks summary
    if let Some(checks) = json["statusCheckRollup"].as_array() {
        let total = checks.len();
        let passed = checks
            .iter()
            .filter(|c| {
                c["conclusion"].as_str() == Some("SUCCESS")
                    || c["state"].as_str() == Some("SUCCESS")
            })
            .count();
        let failed = checks
            .iter()
            .filter(|c| {
                c["conclusion"].as_str() == Some("FAILURE")
                    || c["state"].as_str() == Some("FAILURE")
            })
            .count();

        if ultra_compact {
            if failed > 0 {
                let line = format!("  ✗{}/{}  {} fail\n", passed, total, failed);
                filtered.push_str(&line);
                print!("{}", line);
            } else {
                let line = format!("  ✓{}/{}\n", passed, total);
                filtered.push_str(&line);
                print!("{}", line);
            }
        } else {
            let line = format!("  Checks: {}/{} passed\n", passed, total);
            filtered.push_str(&line);
            print!("{}", line);
            if failed > 0 {
                let line = format!("  ⚠️  {} checks failed\n", failed);
                filtered.push_str(&line);
                print!("{}", line);
            }
        }
    }

    let line = format!("  {}\n", url);
    filtered.push_str(&line);
    print!("{}", line);

    // Show body summary (first 3 lines max)
    if let Some(body) = json["body"].as_str() {
        if !body.is_empty() {
            filtered.push('\n');
            println!();
            for line in body.lines().take(3) {
                if !line.trim().is_empty() {
                    let formatted = format!("  {}\n", truncate(line, 80));
                    filtered.push_str(&formatted);
                    print!("{}", formatted);
                }
            }
            if body.lines().count() > 3 {
                let line = format!("  ... (gh pr view {} for full)\n", pr_number);
                filtered.push_str(&line);
                print!("{}", line);
            }
        }
    }

    timer.track(
        &format!("gh pr view {}", pr_number),
        &format!("rtk gh pr view {}", pr_number),
        &raw,
        &filtered,
    );
    Ok(())
}

// 0.11.0 (US-003, upstream ecdf332/d105227/656a864): `gh pr checks` exits 1 when a
// check failed and 8 while one is pending, and that is exactly when the table
// matters. The summary is rendered on every exit status, every bucket is counted,
// the caller's identifier and flags are forwarded, and stderr and the exit code
// are gh's own.
fn pr_checks(args: &[String], _verbose: u8, _ultra_compact: bool) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    // `--web` opens a browser; there is no table to summarise.
    if args.iter().any(|arg| arg == "--web" || arg == "-w") {
        let mut passthrough_args = vec!["checks".to_string()]; // 0.11.0 (US-003)
        passthrough_args.extend(args.iter().cloned());
        return run_passthrough("gh", "pr", &passthrough_args);
    }

    let mut cmd = Command::new("gh");
    cmd.args(["pr", "checks"]);
    cmd.args(args); // 0.11.0 (US-003): identifier optional, flags forwarded

    let output = cmd.output().context("Failed to run gh pr checks")?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let label = std::iter::once("gh pr checks".to_string())
        .chain(args.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ");

    // No parseable row (an error, an unknown format): gh's bytes, unchanged.
    let shown = match format_pr_checks(&stdout) {
        Some(summary) => crate::guard::never_worse_content(&stdout, &summary).to_string(),
        None => stdout.clone(),
    };
    print!("{}", shown);
    eprint!("{}", stderr);

    timer.track(
        &label,
        &format!("rtk {}", label),
        &format!("{stdout}{stderr}"),
        &format!("{shown}{stderr}"),
    );
    let code = crate::stream::status_to_exit_code(output.status);
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// Summarise the tab-separated table gh prints when stdout is not a terminal:
/// `name \t bucket \t elapsed \t link [\t description]`. (0.11.0, US-003)
///
/// `--watch` appends one table per poll, so the latest row per check wins.
/// Returns `None` when no row parses, so the caller can print gh's bytes.
fn format_pr_checks(stdout: &str) -> Option<String> {
    let mut checks: Vec<(&str, &str, PrCheckStatus, &str)> = Vec::new();
    for line in stdout.lines() {
        let Some((name, link, status)) = parse_pr_check_line(line) else {
            continue;
        };
        if let Some(check) = checks.iter_mut().find(|c| c.0 == name && c.1 == link) {
            check.2 = status;
            check.3 = line.trim();
        } else {
            checks.push((name, link, status, line.trim()));
        }
    }
    if checks.is_empty() {
        return None;
    }

    let count = |s: PrCheckStatus| checks.iter().filter(|c| c.2 == s).count();
    let (passed, failed) = (count(PrCheckStatus::Passed), count(PrCheckStatus::Failed));
    let (pending, other) = (count(PrCheckStatus::Pending), count(PrCheckStatus::Other));

    let mut out = String::from("CI Checks Summary:\n");
    out.push_str(&format!("  [ok] Passed: {}\n", passed));
    out.push_str(&format!("  [FAIL] Failed: {}\n", failed));
    if pending > 0 {
        out.push_str(&format!("  [pending] Pending: {}\n", pending));
    }
    if other > 0 {
        out.push_str(&format!("  [skip] Skipped/cancelled: {}\n", other));
    }
    if failed > 0 {
        out.push_str("\n  Failed checks:\n");
        for check in checks.iter().filter(|c| c.2 == PrCheckStatus::Failed) {
            out.push_str(&format!("    {}\n", check.3));
        }
    }
    Some(out)
}

// 0.11.0 (US-003): gh's own bucket column, not a substring anywhere in the row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PrCheckStatus {
    Passed,
    Failed,
    Pending,
    Other,
}

fn parse_pr_check_line(line: &str) -> Option<(&str, &str, PrCheckStatus)> {
    let mut fields = line.split('\t');
    let name = fields.next()?.trim();
    let status = match fields.next()?.trim() {
        "pass" => PrCheckStatus::Passed,
        "fail" => PrCheckStatus::Failed,
        "pending" | "*" => PrCheckStatus::Pending,
        // skipping, cancel and whatever a later gh adds: counted, never dropped,
        // so the totals add up and a cancelled run cannot read as a clean one.
        _ => PrCheckStatus::Other,
    };
    let link = fields.nth(1).unwrap_or("").trim();
    (!name.is_empty()).then_some((name, link, status))
}

fn pr_status(_verbose: u8, _ultra_compact: bool) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args([
        "pr",
        "status",
        "--json",
        "currentBranch,createdBy,reviewDecision,statusCheckRollup",
    ]);

    let output = cmd.output().context("Failed to run gh pr status")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track("gh pr status", "rtk gh pr status", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let json: Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse gh pr status output")?;

    let mut filtered = String::new();

    if let Some(created_by) = json["createdBy"].as_array() {
        let line = format!("📝 Your PRs ({}):\n", created_by.len());
        filtered.push_str(&line);
        print!("{}", line);
        for pr in created_by.iter().take(5) {
            let number = pr["number"].as_i64().unwrap_or(0);
            let title = pr["title"].as_str().unwrap_or("???");
            let reviews = pr["reviewDecision"].as_str().unwrap_or("PENDING");
            let line = format!("  #{} {} [{}]\n", number, truncate(title, 50), reviews);
            filtered.push_str(&line);
            print!("{}", line);
        }
    }

    timer.track("gh pr status", "rtk gh pr status", &raw, &filtered);
    Ok(())
}

fn run_issue(args: &[String], verbose: u8, ultra_compact: bool) -> Result<()> {
    if args.is_empty() {
        return run_passthrough("gh", "issue", args);
    }

    match args[0].as_str() {
        "list" => list_issues(&args[1..], verbose, ultra_compact),
        "view" => view_issue(&args[1..], verbose),
        _ => run_passthrough("gh", "issue", args),
    }
}

fn list_issues(args: &[String], _verbose: u8, ultra_compact: bool) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args(["issue", "list", "--json", "number,title,state,author"]);

    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd.output().context("Failed to run gh issue list")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track("gh issue list", "rtk gh issue list", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let json: Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse gh issue list output")?;

    let mut filtered = String::new();

    if let Some(issues) = json.as_array() {
        if ultra_compact {
            filtered.push_str("Issues\n");
            println!("Issues");
        } else {
            filtered.push_str("🐛 Issues\n");
            println!("🐛 Issues");
        }
        for issue in issues.iter().take(20) {
            let number = issue["number"].as_i64().unwrap_or(0);
            let title = issue["title"].as_str().unwrap_or("???");
            let state = issue["state"].as_str().unwrap_or("???");

            let icon = if ultra_compact {
                if state == "OPEN" {
                    "O"
                } else {
                    "C"
                }
            } else if state == "OPEN" {
                "🟢"
            } else {
                "🔴"
            };
            let line = format!("  {} #{} {}\n", icon, number, truncate(title, 60));
            filtered.push_str(&line);
            print!("{}", line);
        }

        if issues.len() > 20 {
            let line = format!("  ... {} more\n", issues.len() - 20);
            filtered.push_str(&line);
            print!("{}", line);
        }
    }

    timer.track("gh issue list", "rtk gh issue list", &raw, &filtered);
    Ok(())
}

fn view_issue(args: &[String], _verbose: u8) -> Result<()> {
    if args.is_empty() {
        return Err(anyhow::anyhow!("Issue number required"));
    }

    // fix #217 + #196: pass through when args contain flags rtk can't filter
    if should_passthrough_gh_view(args) {
        return run_passthrough("gh", "issue", &prepend_arg("view", args));
    }

    let timer = tracking::TimedExecution::start();
    let issue_number = &args[0];

    let mut cmd = Command::new("gh");
    cmd.args([
        "issue",
        "view",
        issue_number,
        "--json",
        "number,title,state,author,body,url",
    ]);

    let output = cmd.output().context("Failed to run gh issue view")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track(
            &format!("gh issue view {}", issue_number),
            &format!("rtk gh issue view {}", issue_number),
            &stderr,
            &stderr,
        );
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let json: Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse gh issue view output")?;

    let number = json["number"].as_i64().unwrap_or(0);
    let title = json["title"].as_str().unwrap_or("???");
    let state = json["state"].as_str().unwrap_or("???");
    let author = json["author"]["login"].as_str().unwrap_or("???");
    let url = json["url"].as_str().unwrap_or("");

    let icon = if state == "OPEN" { "🟢" } else { "🔴" };

    let mut filtered = String::new();

    let line = format!("{} Issue #{}: {}\n", icon, number, title);
    filtered.push_str(&line);
    print!("{}", line);

    let line = format!("  Author: @{}\n", author);
    filtered.push_str(&line);
    print!("{}", line);

    let line = format!("  Status: {}\n", state);
    filtered.push_str(&line);
    print!("{}", line);

    let line = format!("  URL: {}\n", url);
    filtered.push_str(&line);
    print!("{}", line);

    if let Some(body) = json["body"].as_str() {
        if !body.is_empty() {
            let line = "\n  Description:\n";
            filtered.push_str(line);
            print!("{}", line);
            for line in body.lines().take(3) {
                if !line.trim().is_empty() {
                    let formatted = format!("    {}\n", truncate(line, 80));
                    filtered.push_str(&formatted);
                    print!("{}", formatted);
                }
            }
        }
    }

    timer.track(
        &format!("gh issue view {}", issue_number),
        &format!("rtk gh issue view {}", issue_number),
        &raw,
        &filtered,
    );
    Ok(())
}

fn run_workflow(args: &[String], verbose: u8, ultra_compact: bool) -> Result<()> {
    if args.is_empty() {
        return run_passthrough("gh", "run", args);
    }

    match args[0].as_str() {
        "list" => list_runs(&args[1..], verbose, ultra_compact),
        "view" => view_run(&args[1..], verbose),
        _ => run_passthrough("gh", "run", args),
    }
}

fn list_runs(args: &[String], _verbose: u8, ultra_compact: bool) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args([
        "run",
        "list",
        "--json",
        "databaseId,name,status,conclusion,createdAt",
    ]);
    cmd.arg("--limit").arg("10");

    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd.output().context("Failed to run gh run list")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track("gh run list", "rtk gh run list", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let json: Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse gh run list output")?;

    let mut filtered = String::new();

    if let Some(runs) = json.as_array() {
        if ultra_compact {
            filtered.push_str("Runs\n");
            println!("Runs");
        } else {
            filtered.push_str("🏃 Workflow Runs\n");
            println!("🏃 Workflow Runs");
        }
        for run in runs {
            let id = run["databaseId"].as_i64().unwrap_or(0);
            let name = run["name"].as_str().unwrap_or("???");
            let status = run["status"].as_str().unwrap_or("???");
            let conclusion = run["conclusion"].as_str().unwrap_or("");

            let icon = if ultra_compact {
                match conclusion {
                    "success" => "✓",
                    "failure" => "✗",
                    "cancelled" => "X",
                    _ => {
                        if status == "in_progress" {
                            "~"
                        } else {
                            "?"
                        }
                    }
                }
            } else {
                match conclusion {
                    "success" => "✅",
                    "failure" => "❌",
                    "cancelled" => "🚫",
                    _ => {
                        if status == "in_progress" {
                            "⏳"
                        } else {
                            "⚪"
                        }
                    }
                }
            };

            let line = format!("  {} {} [{}]\n", icon, truncate(name, 50), id);
            filtered.push_str(&line);
            print!("{}", line);
        }
    }

    timer.track("gh run list", "rtk gh run list", &raw, &filtered);
    Ok(())
}

/// Check if run view args should bypass filtering and pass through directly.
/// Flags like --log-failed, --log, and --json produce output that the filter
/// would incorrectly strip.
fn should_passthrough_run_view(extra_args: &[String]) -> bool {
    extra_args
        .iter()
        .any(|a| a == "--log-failed" || a == "--log" || a == "--json")
}

/// fix #217 + #196: check if `gh <resource> view` args should bypass rtk filtering.
///
/// Returns true when:
/// - The first arg is a flag (starts with `--`), meaning no identifier was given
///   and gh will default to the current branch/context
/// - Any arg is `--json`, `--log`, or `--log-failed`, which produce output
///   incompatible with rtk's summary filter
fn should_passthrough_gh_view(args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    // No identifier given — first arg is a flag
    if args[0].starts_with("--") {
        return true;
    }
    // User-supplied flags that override rtk's filtering
    args.iter()
        .any(|a| a == "--json" || a == "--log" || a == "--log-failed")
}

/// Prepend a subcommand to an args slice, returning a new Vec.
fn prepend_arg(subcmd: &str, args: &[String]) -> Vec<String> {
    let mut v = Vec::with_capacity(args.len() + 1);
    v.push(subcmd.to_string());
    v.extend_from_slice(args);
    v
}

fn view_run(args: &[String], _verbose: u8) -> Result<()> {
    if args.is_empty() {
        return Err(anyhow::anyhow!("Run ID required"));
    }

    // fix #217: pass through when args contain flags rtk can't filter
    if should_passthrough_gh_view(args) {
        return run_passthrough("gh", "run", &prepend_arg("view", args));
    }

    let run_id = &args[0];

    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args(["run", "view", run_id]);

    let output = cmd.output().context("Failed to run gh run view")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track(
            &format!("gh run view {}", run_id),
            &format!("rtk gh run view {}", run_id),
            &stderr,
            &stderr,
        );
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    // Parse output and show only failures
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut in_jobs = false;

    let mut filtered = String::new();

    let line = format!("🏃 Workflow Run #{}\n", run_id);
    filtered.push_str(&line);
    print!("{}", line);

    for line in stdout.lines() {
        if line.contains("JOBS") {
            in_jobs = true;
        }

        if in_jobs {
            if line.contains('✓') || line.contains("success") {
                // Skip successful jobs in compact mode
                continue;
            }
            if line.contains('✗') || line.contains("fail") {
                let formatted = format!("  ❌ {}\n", line.trim());
                filtered.push_str(&formatted);
                print!("{}", formatted);
            }
        } else if line.contains("Status:") || line.contains("Conclusion:") {
            let formatted = format!("  {}\n", line.trim());
            filtered.push_str(&formatted);
            print!("{}", formatted);
        }
    }

    timer.track(
        &format!("gh run view {}", run_id),
        &format!("rtk gh run view {}", run_id),
        &raw,
        &filtered,
    );
    Ok(())
}

fn run_repo(args: &[String], _verbose: u8, _ultra_compact: bool) -> Result<()> {
    // Parse subcommand (default to "view")
    let (subcommand, rest_args) = if args.is_empty() {
        ("view", args)
    } else {
        (args[0].as_str(), &args[1..])
    };

    if subcommand != "view" {
        return run_passthrough("gh", "repo", args);
    }

    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.arg("repo").arg("view");

    for arg in rest_args {
        cmd.arg(arg);
    }

    cmd.args([
        "--json",
        "name,owner,description,url,stargazerCount,forkCount,isPrivate",
    ]);

    let output = cmd.output().context("Failed to run gh repo view")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track("gh repo view", "rtk gh repo view", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let json: Value =
        serde_json::from_slice(&output.stdout).context("Failed to parse gh repo view output")?;

    let name = json["name"].as_str().unwrap_or("???");
    let owner = json["owner"]["login"].as_str().unwrap_or("???");
    let description = json["description"].as_str().unwrap_or("");
    let url = json["url"].as_str().unwrap_or("");
    let stars = json["stargazerCount"].as_i64().unwrap_or(0);
    let forks = json["forkCount"].as_i64().unwrap_or(0);
    let private = json["isPrivate"].as_bool().unwrap_or(false);

    let visibility = if private {
        "🔒 Private"
    } else {
        "🌐 Public"
    };

    let mut filtered = String::new();

    let line = format!("📦 {}/{}\n", owner, name);
    filtered.push_str(&line);
    print!("{}", line);

    let line = format!("  {}\n", visibility);
    filtered.push_str(&line);
    print!("{}", line);

    if !description.is_empty() {
        let line = format!("  {}\n", truncate(description, 80));
        filtered.push_str(&line);
        print!("{}", line);
    }

    let line = format!("  ⭐ {} stars | 🔱 {} forks\n", stars, forks);
    filtered.push_str(&line);
    print!("{}", line);

    let line = format!("  {}\n", url);
    filtered.push_str(&line);
    print!("{}", line);

    timer.track("gh repo view", "rtk gh repo view", &raw, &filtered);
    Ok(())
}

fn pr_create(args: &[String], _verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args(["pr", "create"]);
    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd.output().context("Failed to run gh pr create")?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        timer.track("gh pr create", "rtk gh pr create", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    // gh pr create outputs the URL on success
    let url = stdout.trim();

    // Try to extract PR number from URL (e.g., https://github.com/owner/repo/pull/42)
    let pr_num = url.rsplit('/').next().unwrap_or("");

    let detail = if !pr_num.is_empty() && pr_num.chars().all(|c| c.is_ascii_digit()) {
        format!("#{} {}", pr_num, url)
    } else {
        url.to_string()
    };

    let filtered = ok_confirmation("created", &detail);
    println!("{}", filtered);

    timer.track("gh pr create", "rtk gh pr create", &stdout, &filtered);
    Ok(())
}

fn pr_merge(args: &[String], _verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args(["pr", "merge"]);
    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd.output().context("Failed to run gh pr merge")?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    if !output.status.success() {
        timer.track("gh pr merge", "rtk gh pr merge", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    // Extract PR number from args (first non-flag arg)
    let pr_num = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(|s| s.as_str())
        .unwrap_or("");

    let detail = if !pr_num.is_empty() {
        format!("#{}", pr_num)
    } else {
        String::new()
    };

    let filtered = ok_confirmation("merged", &detail);
    println!("{}", filtered);

    // Use stdout or detail as raw input (gh pr merge doesn't output much)
    let raw = if !stdout.trim().is_empty() {
        stdout
    } else {
        detail.clone()
    };

    timer.track("gh pr merge", "rtk gh pr merge", &raw, &filtered);
    Ok(())
}

fn pr_diff(args: &[String], _verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args(["pr", "diff"]);
    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd.output().context("Failed to run gh pr diff")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track("gh pr diff", "rtk gh pr diff", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    let filtered = if raw.trim().is_empty() {
        let msg = "No diff\n";
        print!("{}", msg);
        msg.to_string()
    } else {
        let compacted = git::compact_diff(&raw, 100);
        println!("{}", compacted);
        compacted
    };

    timer.track("gh pr diff", "rtk gh pr diff", &raw, &filtered);
    Ok(())
}

/// Generic PR action handler for comment/edit
fn pr_action(action: &str, args: &[String], _verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.args(["pr", action]);
    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd
        .output()
        .context(format!("Failed to run gh pr {}", action))?;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track(
            &format!("gh pr {}", action),
            &format!("rtk gh pr {}", action),
            &stderr,
            &stderr,
        );
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    // Extract PR number from args
    let pr_num = args
        .iter()
        .find(|a| !a.starts_with('-'))
        .map(|s| format!("#{}", s))
        .unwrap_or_default();

    let filtered = ok_confirmation(action, &pr_num);
    println!("{}", filtered);

    // Use stdout or pr_num as raw input
    let raw = if !stdout.trim().is_empty() {
        stdout
    } else {
        pr_num.clone()
    };

    timer.track(
        &format!("gh pr {}", action),
        &format!("rtk gh pr {}", action),
        &raw,
        &filtered,
    );
    Ok(())
}

fn run_api(args: &[String], _verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    // --jq / --template: user already filtering, passthrough with tracking
    if has_jq_or_template(args) {
        let mut cmd = Command::new("gh");
        cmd.arg("api");
        for arg in args {
            cmd.arg(arg);
        }
        let output = cmd.output().context("Failed to run gh api --jq")?;
        let raw = String::from_utf8_lossy(&output.stdout).to_string();
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            timer.track("gh api --jq", "rtk gh api --jq", &stderr, &stderr);
            eprintln!("{}", stderr.trim());
            std::process::exit(output.status.code().unwrap_or(1));
        }
        print!("{}", raw);
        timer.track("gh api --jq", "rtk gh api --jq", &raw, &raw); // 0% savings, correct tracking
        return Ok(());
    }

    // No --jq/--template: compact JSON preview
    let mut cmd = Command::new("gh");
    cmd.arg("api");
    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd.output().context("Failed to run gh api")?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        timer.track("gh api", "rtk gh api", &stderr, &stderr);
        eprintln!("{}", stderr.trim());
        std::process::exit(output.status.code().unwrap_or(1));
    }

    // Lossless repacking, not a preview.
    //
    // The previous rendering truncated strings past 200 chars and cut arrays to
    // five items — a body the caller could not act on, and could only recover by
    // re-fetching. `jsonpack` removes the repeated field names instead and
    // verifies its own output round-trips before emitting a byte; when it cannot
    // represent the payload it declines and the raw bytes are printed verbatim.
    let filtered = match crate::jsonpack::pack(&raw) {
        Some(packed) => crate::guard::never_worse(&raw, &packed).to_string(),
        None => raw.clone(),
    };
    print!("{}", filtered);
    if !filtered.ends_with('\n') {
        println!();
    }

    timer.track("gh api", "rtk gh api", &raw, &filtered);
    Ok(())
}

fn run_passthrough(cmd: &str, subcommand: &str, args: &[String]) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut command = Command::new(cmd);
    command.arg(subcommand);
    for arg in args {
        command.arg(arg);
    }

    let status = command
        .status()
        .context(format!("Failed to run {} {}", cmd, subcommand))?;

    let args_str = tracking::args_display(&args.iter().map(|s| s.into()).collect::<Vec<_>>());
    timer.track_passthrough(
        &format!("{} {} {}", cmd, subcommand, args_str),
        &format!("rtk {} {} {} (passthrough)", cmd, subcommand, args_str),
    );

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }

    Ok(())
}

// --- Pure functions for gh api filtering ---

/// Check if args contain --jq or --template (user-side filtering)
/// Run `gh <sub> --json …` and repack its array losslessly.
///
/// Every value is preserved; only the field names repeated on each row are
/// removed, and the packer verifies its own round-trip before emitting. When it
/// declines, the raw bytes are printed exactly as `gh` produced them.
fn run_json_packed(subcommand: &str, args: &[String]) -> Result<()> {
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("gh");
    cmd.arg(subcommand);
    for arg in args {
        cmd.arg(arg);
    }

    let output = cmd
        .output()
        .with_context(|| format!("Failed to run gh {}", subcommand))?;
    let raw = String::from_utf8_lossy(&output.stdout).to_string();

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        eprintln!("{}", stderr.trim());
        std::process::exit(crate::stream::status_to_exit_code(output.status));
    }

    let filtered = match crate::jsonpack::pack(&raw) {
        Some(packed) => crate::guard::never_worse(&raw, &packed).to_string(),
        None => raw.clone(),
    };
    print!("{}", filtered);
    if !filtered.ends_with('\n') {
        println!();
    }

    timer.track(
        &format!("gh {} {}", subcommand, args.join(" ")),
        &format!("rtk gh {} {}", subcommand, args.join(" ")),
        &raw,
        &filtered,
    );
    Ok(())
}

fn has_jq_or_template(args: &[String]) -> bool {
    args.iter()
        .any(|a| a == "--jq" || a == "-q" || a == "--template" || a == "-t")
}

#[cfg(test)]
mod tests {
    use super::*;

    // 0.11.0 (US-003): gh's non-TTY row shape — name, bucket, elapsed, link, description.
    const CHECKS_FAILING: &str =
        "build\tpass\t1m2s\thttps://github.com/o/r/actions/runs/1/job/1\t\n\
fail-fast-lint\tpass\t20s\thttps://github.com/o/r/actions/runs/1/job/2\t\n\
test (ubuntu)\tfail\t3m1s\thttps://github.com/o/r/actions/runs/1/job/3\t\n\
deploy\tskipping\t0\thttps://github.com/o/r/actions/runs/1/job/4\t\n\
e2e\tcancel\t5s\thttps://github.com/o/r/actions/runs/1/job/5\t\n\
docs\tpending\t0\thttps://github.com/o/r/actions/runs/1/job/6\t\n";

    #[test]
    fn test_pr_checks_counts_every_bucket_by_column() {
        let out = format_pr_checks(CHECKS_FAILING).unwrap();
        // A job named `fail-fast-lint` that passed is a pass, not a failure.
        assert!(out.contains("[ok] Passed: 2"), "{out}");
        assert!(out.contains("[FAIL] Failed: 1"), "{out}");
        assert!(out.contains("[pending] Pending: 1"), "{out}");
        assert!(out.contains("[skip] Skipped/cancelled: 2"), "{out}");
        assert!(out.contains("test (ubuntu)\tfail"), "{out}");
        assert!(!out.contains("fail-fast-lint"), "{out}");
    }

    #[test]
    fn test_pr_checks_watch_keeps_latest_row_per_check() {
        let polls = "build\tpending\t0\thttps://x/1\t\nbuild\tpending\t10s\thttps://x/1\t\nbuild\tfail\t40s\thttps://x/1\t\n";
        let out = format_pr_checks(polls).unwrap();
        assert!(out.contains("[FAIL] Failed: 1"), "{out}");
        assert!(!out.contains("Pending"), "{out}");
        assert!(out.contains("Passed: 0"), "{out}");
    }

    #[test]
    fn test_pr_checks_unparsed_output_is_left_to_the_caller() {
        assert!(format_pr_checks("").is_none());
        assert!(format_pr_checks("no checks reported on the 'main' branch\n").is_none());
    }

    #[test]
    fn test_truncate() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(
            truncate("this is a very long string", 15),
            "this is a ve..."
        );
    }

    #[test]
    fn test_truncate_multibyte_utf8() {
        // Emoji: 🚀 = 4 bytes, 1 char
        assert_eq!(truncate("🚀🎉🔥abc", 6), "🚀🎉🔥abc"); // 6 chars, fits
        assert_eq!(truncate("🚀🎉🔥abcdef", 8), "🚀🎉🔥ab..."); // 10 chars > 8
                                                                // Edge case: all multibyte
        assert_eq!(truncate("🚀🎉🔥🌟🎯", 5), "🚀🎉🔥🌟🎯"); // exact fit
        assert_eq!(truncate("🚀🎉🔥🌟🎯x", 5), "🚀🎉..."); // 6 chars > 5
    }

    #[test]
    fn test_truncate_empty_and_short() {
        assert_eq!(truncate("", 10), "");
        assert_eq!(truncate("ab", 10), "ab");
        assert_eq!(truncate("abc", 3), "abc"); // exact fit
    }

    #[test]
    fn test_ok_confirmation_pr_create() {
        let result = ok_confirmation("created", "#42 https://github.com/foo/bar/pull/42");
        assert!(result.contains("ok created"));
        assert!(result.contains("#42"));
    }

    #[test]
    fn test_ok_confirmation_pr_merge() {
        let result = ok_confirmation("merged", "#42");
        assert_eq!(result, "ok merged #42");
    }

    #[test]
    fn test_ok_confirmation_pr_comment() {
        let result = ok_confirmation("commented", "#42");
        assert_eq!(result, "ok commented #42");
    }

    #[test]
    fn test_ok_confirmation_pr_edit() {
        let result = ok_confirmation("edited", "#42");
        assert_eq!(result, "ok edited #42");
    }

    // --- gh api filtering tests ---

    #[test]
    fn test_has_jq_or_template_with_jq() {
        let args: Vec<String> = vec!["repos/o/r/pulls".into(), "--jq".into(), ".[].body".into()];
        assert!(has_jq_or_template(&args));
    }

    #[test]
    fn test_has_jq_or_template_with_template() {
        let args: Vec<String> = vec![
            "repos/o/r/pulls".into(),
            "--template".into(),
            "{{.body}}".into(),
        ];
        assert!(has_jq_or_template(&args));
    }

    #[test]
    fn test_has_jq_or_template_without() {
        let args: Vec<String> = vec!["repos/o/r/pulls".into(), "--paginate".into()];
        assert!(!has_jq_or_template(&args));
    }

    #[test]
    fn gh_api_repacking_is_lossless_or_declines() {
        // The previous rendering truncated strings past 200 chars and cut arrays
        // to five items; the replacement must never lose a value.
        let long_body = "a".repeat(300);
        let payload = serde_json::json!({"title": "short", "body": long_body}).to_string();
        // Declining to pack leaves the raw bytes, which is also lossless.
        if let Some(packed) = crate::jsonpack::pack(&payload) {
            assert_eq!(
                crate::jsonpack::unpack(&packed).expect("round-trips"),
                serde_json::from_str::<Value>(&payload).unwrap()
            );
        }
    }

    #[test]
    fn gh_api_long_arrays_keep_every_item() {
        let items: Vec<Value> = (0..20)
            .map(|i| serde_json::json!({"id": i, "title": format!("item-{}", i)}))
            .collect();
        let payload = Value::Array(items).to_string();
        let packed = crate::jsonpack::pack(&payload).expect("a 20-row table packs");
        assert!(packed.contains("item-19"), "the last row must survive");
        assert!(
            !packed.contains("more"),
            "no row-dropping marker may appear: {packed}"
        );
        assert_eq!(
            crate::jsonpack::unpack(&packed).unwrap(),
            serde_json::from_str::<Value>(&payload).unwrap()
        );
    }

    // upstream sync 0.21.1: should_passthrough_run_view
    #[test]
    fn test_run_view_passthrough_log_failed() {
        assert!(should_passthrough_run_view(&["--log-failed".into()]));
    }

    #[test]
    fn test_run_view_passthrough_log() {
        assert!(should_passthrough_run_view(&["--log".into()]));
    }

    #[test]
    fn test_run_view_passthrough_json() {
        assert!(should_passthrough_run_view(&[
            "--json".into(),
            "jobs".into()
        ]));
    }

    #[test]
    fn test_run_view_no_passthrough_empty() {
        assert!(!should_passthrough_run_view(&[]));
    }

    #[test]
    fn test_run_view_no_passthrough_other_flags() {
        assert!(!should_passthrough_run_view(&["--web".into()]));
    }

    // fix #217 + #196: should_passthrough_gh_view tests (aligned with PR)
    #[test]
    fn test_gh_view_passthrough_json_as_first_arg() {
        // gh pr view --json fields (no PR number, current branch)
        assert!(should_passthrough_gh_view(&[
            "--json".into(),
            "number,title".into()
        ]));
    }

    #[test]
    fn test_gh_view_passthrough_json_after_id() {
        // gh pr view 42 --json fields (user-supplied --json overrides rtk's)
        assert!(should_passthrough_gh_view(&[
            "42".into(),
            "--json".into(),
            "number".into()
        ]));
    }

    #[test]
    fn test_gh_view_passthrough_log_failed() {
        assert!(should_passthrough_gh_view(&[
            "123".into(),
            "--log-failed".into()
        ]));
    }

    #[test]
    fn test_gh_view_passthrough_log() {
        assert!(should_passthrough_gh_view(&["123".into(), "--log".into()]));
    }

    #[test]
    fn test_gh_view_passthrough_flag_as_first_arg() {
        // gh pr view --web (no PR number, flag first)
        assert!(should_passthrough_gh_view(&["--web".into()]));
    }

    #[test]
    fn test_gh_view_no_passthrough_id_only() {
        // gh pr view 42 (just a number, let rtk filter)
        assert!(!should_passthrough_gh_view(&["42".into()]));
    }

    #[test]
    fn test_gh_view_no_passthrough_empty() {
        assert!(!should_passthrough_gh_view(&[]));
    }
}
