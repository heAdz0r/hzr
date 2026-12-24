use crate::tracking;
use anyhow::{Context, Result};
use std::process::Command;

/// npm's own subcommands (and aliases): `rtk npm ci` must stay `npm ci`, not become
/// `npm run ci`. `start`/`stop`/`restart`/`test` are run-script shortcuts and keep
/// going through `npm run`. (0.11.0, US-017, upstream 56519c4)
const NPM_BUILTINS: &[&str] = &[
    "access",
    "add",
    "adduser",
    "audit",
    "bugs",
    "cache",
    "ci",
    "cit",
    "clean-install",
    "completion",
    "config",
    "dedupe",
    "deprecate",
    "diff",
    "dist-tag",
    "docs",
    "doctor",
    "edit",
    "exec",
    "explain",
    "explore",
    "find-dupes",
    "fund",
    "help",
    "hook",
    "i",
    "init",
    "install",
    "install-ci-test",
    "install-test",
    "it",
    "link",
    "ln",
    "login",
    "logout",
    "ls",
    "list",
    "org",
    "outdated",
    "owner",
    "pack",
    "ping",
    "pkg",
    "prefix",
    "profile",
    "prune",
    "publish",
    "query",
    "rebuild",
    "remove",
    "repo",
    "rm",
    "root",
    "sbom",
    "search",
    "shrinkwrap",
    "star",
    "stars",
    "team",
    "token",
    "un",
    "uninstall",
    "unpublish",
    "unstar",
    "up",
    "update",
    "upgrade",
    "version",
    "view",
    "whoami",
    "x",
];

pub fn run(args: &[String], verbose: u8, skip_env: bool) -> Result<()> {
    if args
        .first()
        .is_some_and(|a| NPM_BUILTINS.contains(&a.as_str()))
    {
        return run_builtin(args, verbose); // 0.11.0 (US-017)
    }
    let timer = tracking::TimedExecution::start();

    let mut cmd = Command::new("npm");
    cmd.arg("run");

    for arg in args {
        cmd.arg(arg);
    }

    if skip_env {
        cmd.env("SKIP_ENV_VALIDATION", "1");
    }

    if verbose > 0 {
        eprintln!("Running: npm run {}", args.join(" "));
    }

    // Streamed, not buffered until exit. A long-running script (dev server,
    // watcher, daemon) emits its readiness line and then keeps running; with a
    // capture-until-exit read the parent never saw that line, which broke any
    // orchestration that starts a service before launching a dependent step.
    // The npm filter is line-oriented, so it maps onto the streaming filter
    // without having to guess which script names are long-running.
    let result = crate::stream::run_streaming(
        &mut cmd,
        crate::stream::StdinMode::Inherit,
        crate::stream::FilterMode::Streaming(Box::new(NpmStreamFilter::default())),
    )
    .context("Failed to run npm run")?;

    let raw = format!("{}\n{}", result.raw_stdout, result.raw_stderr);
    timer.track(
        &format!("npm run {}", args.join(" ")),
        &format!("rtk npm run {}", args.join(" ")),
        &raw,
        &result.filtered,
    );

    if result.exit_code != 0 {
        std::process::exit(result.exit_code);
    }

    Ok(())
}

/// Line-oriented streaming form of [`filter_npm_output`]: identical predicate,
/// emitted as each line arrives instead of after the child exits.
#[derive(Default)]
struct NpmStreamFilter {
    saw_any_line: bool,
    emitted: bool,
}

impl crate::stream::StreamFilter for NpmStreamFilter {
    fn feed_line(&mut self, line: &str) -> Option<String> {
        self.saw_any_line = true;
        if !keep_npm_line(line) {
            return None;
        }
        self.emitted = true;
        Some(format!("{}\n", line))
    }

    fn flush(&mut self) -> String {
        // Инвариант пустого успеха (US-004): если не пришло ни одной строки, отдаём 0 байт;
        // если отфильтровали только boilerplate — оставляем краткое `ok ✓`.
        if self.emitted || !self.saw_any_line {
            String::new()
        } else {
            "ok ✓\n".to_string()
        }
    }
}

/// Filter npm run output - strip boilerplate, progress bars, npm WARN
/// Buffered form of the filter, kept as the reference the streaming path is
/// asserted against. Production output goes through [`NpmStreamFilter`].
/// A builtin npm subcommand, unfiltered, with npm's own exit code. (0.11.0, US-017)
fn run_builtin(args: &[String], verbose: u8) -> Result<()> {
    let timer = tracking::TimedExecution::start();
    if verbose > 0 {
        eprintln!("Running: npm {}", args.join(" "));
    }
    let status = Command::new("npm")
        .args(args)
        .status()
        .context("Failed to run npm")?;
    let label = format!("npm {}", args.join(" "));
    timer.track_passthrough(&label, &format!("rtk {label} (passthrough)"));
    let code = crate::stream::status_to_exit_code(status);
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

#[cfg(test)]
fn filter_npm_output(output: &str) -> String {
    if output.is_empty() {
        return String::new();
    }
    let result: Vec<&str> = output.lines().filter(|line| keep_npm_line(line)).collect();

    if result.is_empty() {
        "ok ✓".to_string()
    } else {
        result.join("\n")
    }
}

/// Single source of truth for what npm output is worth showing, shared by the
/// buffered and streaming paths so the two can never disagree.
fn keep_npm_line(line: &str) -> bool {
    // npm boilerplate
    if line.starts_with('>') && line.contains('@') {
        return false;
    }
    // npm lifecycle noise
    if line.trim_start().starts_with("npm WARN") {
        return false;
    }
    if line.trim_start().starts_with("npm notice") {
        return false;
    }
    // progress indicators
    // 0.11.0 (upstream PR #2655): `&&` bound tighter than `||`, so any line with a
    // `⸨`/`⸩` glyph was dropped whatever its length; the guard covers all three.
    let is_progress_glyph = line.contains('⸩') || line.contains('⸨') || line.contains("...");
    if is_progress_glyph && line.len() < 10 {
        return false;
    }
    !line.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::StreamFilter;

    /// Drive the streaming filter the way `run_streaming` does, so the two paths
    /// are asserted to agree instead of assumed to.
    fn stream_filter(input: &str) -> String {
        let mut filter = NpmStreamFilter::default();
        let mut out = String::new();
        for line in input.lines() {
            if let Some(emitted) = filter.feed_line(line) {
                out.push_str(&emitted);
            }
        }
        out.push_str(&filter.flush());
        out.trim_end().to_string()
    }

    #[test]
    fn streaming_and_buffered_filters_agree() {
        for input in [
            "> app@1.0.0 dev\nnpm WARN deprecated\nready on :3000\n",
            "npm notice new version\n\n",
            "",
            "listening\nnpm WARN x\ncompiled\n",
        ] {
            assert_eq!(
                stream_filter(input),
                filter_npm_output(input),
                "streaming and buffered filters diverged on {input:?}"
            );
        }
    }

    #[test]
    fn streaming_emits_a_readiness_line_before_the_child_exits() {
        let mut filter = NpmStreamFilter::default();
        assert_eq!(
            filter.feed_line("ready - started server on :3000"),
            Some("ready - started server on :3000\n".to_string()),
            "a readiness line must be observable while the script is still alive"
        );
    }

    #[test]
    fn test_filter_npm_output() {
        let output = r#"
> project@1.0.0 build
> next build

npm WARN deprecated inflight@1.0.6: This module is not supported
npm notice

   Creating an optimized production build...
   ✓ Build completed
"#;
        let result = filter_npm_output(output);
        assert!(!result.contains("npm WARN"));
        assert!(!result.contains("npm notice"));
        assert!(!result.contains("> project@"));
        assert!(result.contains("Build completed"));
    }

    #[test]
    fn test_filter_npm_output_empty() {
        let output = "\n\n\n";
        let result = filter_npm_output(output);
        assert_eq!(result, "ok ✓");
    }
}
