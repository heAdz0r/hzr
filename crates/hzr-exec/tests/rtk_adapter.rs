#![cfg(unix)]

use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow, bail};
use hzr_exec::{
    CanonicalCommand, CapturedContent, ExecutionEnvelope, ExecutionOutcome, ExecutionPipeline,
    ForkCoreInvocation, ForkRuntimePaths, PINNED_RTK_VERSION, PinnedRtkAdapter, RewriteDecision,
    RewriteSource, RtkAdapterConfig, RtkRewriteInterface, RtkRewriteRoute, StdinSpec,
    TerminationCause,
};
use hzr_protocol::{EnforcementTier, EvasionClass, EvasionPathForm, FidelityValidation};
use tempfile::TempDir;

static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct FakeFork {
    _directory: TempDir,
    binary: PathBuf,
    runtime_paths: ForkRuntimePaths,
}

impl FakeFork {
    fn new(version: &str, rewrite_body: &str) -> Result<Self> {
        let directory = TempDir::new()?;
        let binary = directory.path().join("rtk");
        let metadata: toml::Value =
            include_str!("../../../fork-core/CURRENT_ENGINE.toml").parse()?;
        let contract = serde_json::json!({
            "contract_version": hzr_engine_contract::ENGINE_CONTRACT_VERSION,
            "engine_version": metadata["engine_version"].as_str().ok_or_else(|| anyhow!("missing engine version"))?,
            "manifest_sha256": metadata["manifest_sha256"].as_str().ok_or_else(|| anyhow!("missing manifest hash"))?,
            "content_manifest_sha256": metadata["content_manifest_sha256"].as_str().ok_or_else(|| anyhow!("missing content manifest hash"))?,
        });
        let script = format!(
            r#"#!/bin/sh
check_hzr_env() {{
  test -n "${{RTK_MEM_DB_PATH:-}}"
  test -z "${{RTK_DB_PATH:-}}"
  test -n "${{RTK_TEE_DIR:-}}"
  test -n "${{RTK_AUDIT_DIR:-}}"
  test -n "${{HZR_INTERNAL_ACCOUNTING_RECEIPT_JOURNAL:-}}"
  test -n "${{HZR_INTERNAL_ACCOUNTING_FAILURE_JOURNAL:-}}"
  test -n "${{HZR_INTERNAL_ACCOUNTING_CORRELATION:-}}"
  test "${{RTK_TEE:-}}" = 0
  test "${{RTK_TELEMETRY_DISABLED:-}}" = 1
}}
check_hzr_env
if test "${{1:-}}" = --version; then
  printf '%s\n' 'rtk {version}'
  exit 0
fi
if test "${{1:-}}" = contract && test "${{2:-}}" = --json; then
  printf '%s\n' '{contract}'
  exit 0
fi
if test "${{1:-}}" = rewrite && test "${{2:-}}" = --help; then
  printf '%s\n' 'Usage: rtk rewrite [ARGS]... Raw command to rewrite'
  exit 0
fi
if test "${{1:-}}" = proxy && test "${{2:-}}" = --help; then
  printf '%s\n' 'Usage: rtk proxy [ARGS]... Execute command without filtering'
  exit 0
fi
if test "${{1:-}}" = rewrite-plan; then
  {rewrite_body}
  exit $?
fi
if test "${{1:-}}" = proxy; then
  shift
  if test "${{1:-}}" = --; then
    shift
  fi
  "$@"
  exit $?
fi
if test "${{1:-}}" = filtered; then
  printf 'fork-core'
  exit 0
fi
if test "${{1:-}}" = first; then
  printf 'A'
  exit 0
fi
if test "${{1:-}}" = second; then
  printf 'B'
  exit 0
fi
if test "${{1:-}}" = stdin; then
  cat
  exit 0
fi
if test "${{1:-}}" = path; then
  printf '[%s]' "$PATH" # 0.11.2: the PATH fork-core itself runs under
  exit 0
fi
if test "${{1:-}}" = accounting; then
  printf '%s' "${{RTK_TRACKING_DISABLED:-0}}"
  exit 0
fi
exit 64
"#
        );
        fs::write(&binary, script)?;
        let mut permissions = fs::metadata(&binary)?.permissions();
        permissions.set_mode(0o700);
        fs::set_permissions(&binary, permissions)?;
        let runtime_paths = ForkRuntimePaths::from_data_root(&directory.path().join("data"));
        Ok(Self {
            _directory: directory,
            binary,
            runtime_paths,
        })
    }

    fn config(&self) -> RtkAdapterConfig {
        RtkAdapterConfig {
            binary: self.binary.clone(),
            runtime_paths: Some(self.runtime_paths.clone()),
            ..RtkAdapterConfig::default()
        }
    }
}

fn completed(outcome: ExecutionOutcome) -> Result<hzr_exec::ExecutionResult> {
    match outcome {
        ExecutionOutcome::Completed { result } => Ok(*result),
        ExecutionOutcome::ExecutedAccountingIncomplete { accounting, .. } => Err(
            std::io::Error::other(format!("unexpected accounting failure: {accounting:?}")).into(),
        ),
        ExecutionOutcome::NotStarted { disposition } => {
            bail!("execution did not start: {disposition:?}")
        }
    }
}

fn inline(content: CapturedContent) -> Result<Vec<u8>> {
    match content {
        CapturedContent::Inline { bytes } => Ok(bytes),
        CapturedContent::Spilled { path } => Ok(fs::read(path)?),
    }
}

async fn execute_decision(
    requested: CanonicalCommand,
    decision: RewriteDecision,
) -> Result<hzr_exec::ExecutionResult> {
    let mut envelope = ExecutionEnvelope::allow_raw(requested);
    envelope.decision = decision;
    completed(ExecutionPipeline.execute(envelope).await?)
}

#[tokio::test]
async fn test_adapter_exit_zero_executes_exact_pinned_fork() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"rewrite","proposed":"rtk filtered"}'"#,
    )?;
    let decoy_directory = TempDir::new()?;
    let decoy = decoy_directory.path().join("rtk");
    fs::write(&decoy, "#!/bin/sh\nprintf 'wrong-rtk'\n")?;
    fs::set_permissions(&decoy, fs::Permissions::from_mode(0o700))?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;

    assert_eq!(adapter.capabilities().rewrite, RtkRewriteInterface::ForkCli);
    let requested = CanonicalCommand::shell("git status");
    let decision = adapter.decide(&requested).await;
    let mut envelope = ExecutionEnvelope::allow_raw(requested);
    envelope.decision = decision;
    envelope.environment.set.insert(
        "PATH".to_owned(),
        decoy_directory.path().to_string_lossy().into_owned(),
    );
    let result = completed(ExecutionPipeline.execute(envelope).await?)?;

    assert_eq!(inline(result.stdout.content)?, b"fork-core");
    assert!(!result.raw_fallback);
    Ok(())
}

#[tokio::test]
async fn test_adapter_consumes_typed_payload_free_evasion_plan() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"rewrite","proposed":"rtk read README.md","attribution":{"class":"e2_shell_wrapper","wrapper_depth":1,"path_form":"bare","stage_count":1,"hatch_marker":false,"avoidable":true,"tier":"t1_named_correction","fidelity_validation":"not_requested"}}'"#,
    )?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let outcome = adapter
        .decide_with_plan_in(&CanonicalCommand::shell("sh -c 'cat README.md'"), None)
        .await;
    assert!(
        outcome.evasion.is_some(),
        "missing attribution: {outcome:?}"
    );
    let evasion = outcome.evasion.expect("typed evasion attribution");

    assert_eq!(evasion.class, EvasionClass::E2ShellWrapper);
    assert_eq!(evasion.wrapper_depth, 1);
    assert_eq!(evasion.path_form, EvasionPathForm::Bare);
    assert_eq!(evasion.tier, EnforcementTier::T1NamedCorrection);
    assert_eq!(
        evasion.fidelity_validation,
        FidelityValidation::NotRequested
    );
    assert!(matches!(
        outcome.decision,
        RewriteDecision::AllowRewrite { .. }
    ));
    let mut environment = hzr_exec::Environment::default();
    outcome.apply_evasion_environment(&mut environment)?;
    let internal = environment
        .set
        .get(hzr_exec::INTERNAL_EVASION_ENV)
        .expect("internal attribution environment");
    assert!(!internal.contains("README.md"));
    assert!(!internal.contains("sh -c"));
    Ok(())
}

#[tokio::test]
async fn test_adapter_exit_one_uses_proxy_and_propagates_child_exit() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, r#"printf '{"decision":"proxy"}'"#)?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let requested = CanonicalCommand::argv("/bin/sh", vec!["-c".to_owned(), "exit 7".to_owned()])?;
    let decision = adapter.decide(&requested).await;

    assert!(matches!(decision, RewriteDecision::AllowRewrite { .. }));
    let result = execute_decision(requested, decision).await?;
    assert_eq!(result.termination.cause, TerminationCause::Exited);
    assert_eq!(result.termination.exit_code, Some(7));
    assert!(!result.raw_fallback);
    Ok(())
}

#[tokio::test]
async fn test_adapter_exit_two_returns_typed_deny() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"deny","reason":"permission_policy"}'"#,
    )?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;

    assert!(matches!(
        adapter.decide(&CanonicalCommand::shell("git push")).await,
        RewriteDecision::Deny { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn test_adapter_exit_three_preserves_fork_approval() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"ask","proposed":"rtk filtered","reason":"permission_policy"}'"#,
    )?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;

    assert!(matches!(
        adapter.decide(&CanonicalCommand::shell("git status")).await,
        RewriteDecision::Ask {
            proposed: Some(_),
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn test_adapter_exit_four_asks_without_reconstructing_opaque_shell() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"ask","reason":"canonical_policy"}'"#,
    )?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;

    assert!(matches!(
        adapter
            .decide(&CanonicalCommand::shell("sh -c 'git status"))
            .await,
        RewriteDecision::Ask { proposed: None, .. }
    ));
    Ok(())
}

#[tokio::test]
async fn test_byte_fidelity_mode_requires_the_fork_to_select_proxy() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"if test "${HZR_INTERNAL_BYTE_FIDELITY:-}" = 1; then printf '{"decision":"proxy"}'; else printf '{"decision":"rewrite","proposed":"rtk filtered"}'; fi"#,
    )?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let command = CanonicalCommand::shell("rg -n needle src");

    assert!(matches!(
        adapter.decide_byte_fidelity_in(&command, None).await,
        RewriteDecision::AllowRewrite {
            source: RewriteSource::Rtk {
                route: RtkRewriteRoute::Proxy,
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        adapter.decide_in(&command, None).await,
        RewriteDecision::AllowRewrite {
            source: RewriteSource::Rtk {
                route: RtkRewriteRoute::Optimized,
                ..
            },
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn test_adapter_preserves_compound_fork_rewrite() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"rewrite","proposed":"rtk first && rtk second"}'"#,
    )?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let requested = CanonicalCommand::shell("git status && cargo test");
    let decision = adapter.decide(&requested).await;
    let result = execute_decision(requested, decision).await?;

    assert_eq!(inline(result.stdout.content)?, b"AB");
    Ok(())
}

#[tokio::test]
async fn test_adapter_passes_complete_shell_program_to_fork_rewrite() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let directory = TempDir::new()?;
    let marker = directory.path().join("raw-command");
    let marker_text = marker.to_string_lossy().replace('\'', "'\\''");
    let body = format!(
        "if [ \"$2\" = \"--\" ]; then printf '%s' \"$3\" > '{marker_text}'; else printf '%s' \"$2\" > '{marker_text}'; fi; printf '{{\"decision\":\"deny\",\"reason\":\"permission_policy\"}}'"
    );
    let fork = FakeFork::new(PINNED_RTK_VERSION, &body)?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let cases = [
        "printf 'a b' | sed 's/ /_/'",
        "printf '%s\\n' x > ./result.txt",
        "cat <<'EOF'\nalpha $HOME\nEOF",
        "git status && cargo test || printf 'failed\\n'",
        "printf '%s\\0' a b | xargs -0 -n1 printf '<%s>\\n'",
    ];

    for raw in cases {
        let decision = adapter.decide(&CanonicalCommand::shell(raw)).await;
        assert!(matches!(decision, RewriteDecision::Deny { .. }));
        assert_eq!(fs::read_to_string(&marker)?, raw);
    }
    Ok(())
}

#[tokio::test]
async fn test_adapter_version_mismatch_fails_closed() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new("9.9.9", "exit 1")?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;

    assert!(matches!(
        adapter.capabilities().rewrite,
        RtkRewriteInterface::Unavailable { .. }
    ));
    assert!(matches!(
        adapter.decide(&CanonicalCommand::shell("printf raw")).await,
        RewriteDecision::Deny { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn test_adapter_rejects_matching_help_and_version_with_wrong_contract_identity() -> Result<()>
{
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, "exit 1")?;
    let script = fs::read_to_string(&fork.binary)?;
    let metadata: toml::Value = include_str!("../../../fork-core/CURRENT_ENGINE.toml").parse()?;
    let expected = metadata["manifest_sha256"]
        .as_str()
        .ok_or_else(|| anyhow!("missing manifest hash"))?;
    fs::write(&fork.binary, script.replace(expected, &"0".repeat(64)))?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;

    assert!(matches!(
        adapter.capabilities().rewrite,
        RtkRewriteInterface::Unavailable { ref reason }
            if reason.contains("contract identity")
    ));
    Ok(())
}

#[tokio::test]
async fn test_adapter_and_runner_follow_atomic_upgrade_after_old_release_is_removed() -> Result<()>
{
    let _guard = TEST_LOCK.lock().await;
    let old = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"rewrite","proposed":"rtk first"}'"#,
    )?;
    let new = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"rewrite","proposed":"rtk second"}'"#,
    )?;
    let root = TempDir::new()?;
    let current = root.path().join("current");
    std::os::unix::fs::symlink(old.binary.parent().expect("old engine directory"), &current)?;
    let mut config = old.config();
    config.binary = current.join("rtk");
    config.runtime_paths = Some(ForkRuntimePaths::from_data_root(&root.path().join("data")));
    let adapter = PinnedRtkAdapter::detect(config).await;
    let runner = adapter.runner()?;
    let requested = CanonicalCommand::shell("git status");
    let first = execute_decision(requested.clone(), adapter.decide(&requested).await).await?;
    assert_eq!(inline(first.stdout.content)?, b"A");

    let replacement = root.path().join("replacement");
    std::os::unix::fs::symlink(
        new.binary.parent().expect("new engine directory"),
        &replacement,
    )?;
    fs::rename(replacement, &current)?;
    drop(old);

    let second = execute_decision(requested.clone(), adapter.decide(&requested).await).await?;
    assert_eq!(inline(second.stdout.content)?, b"B");
    let result = completed(
        runner
            .execute(ForkCoreInvocation::new(vec!["filtered".into()]))
            .await?,
    )?;
    assert_eq!(inline(result.stdout.content)?, b"fork-core");
    Ok(())
}

#[tokio::test]
async fn test_adapter_spawn_failure_executes_raw_without_fork_credit_and_recovers() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"rewrite","proposed":"rtk filtered"}'"#,
    )?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let saved = fork.binary.with_extension("saved");
    fs::rename(&fork.binary, &saved)?;
    let requested = CanonicalCommand::shell("printf 'exact raw bytes'");
    let plan = adapter.decide_with_plan_in(&requested, None).await;
    assert!(
        matches!(&plan.decision, RewriteDecision::AllowRaw { reason }
        if reason.contains(fork.binary.to_string_lossy().as_ref())
            && reason.contains("could not start"))
    );
    assert!(plan.accounting_correlation_id.is_none());
    assert!(plan.evasion.is_none());
    assert!(plan.host_permission.is_none());
    let result = execute_decision(requested.clone(), plan.decision).await?;
    assert_eq!(inline(result.stdout.content)?, b"exact raw bytes");
    assert_eq!(result.executed, requested);

    fs::rename(saved, &fork.binary)?;
    assert!(matches!(
        adapter.decide(&requested).await,
        RewriteDecision::AllowRewrite { .. }
    ));

    fs::set_permissions(&fork.binary, fs::Permissions::from_mode(0o600))?;
    assert!(matches!(
        adapter.decide(&requested).await,
        RewriteDecision::AllowRaw { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn test_adapter_missing_binary_fails_closed() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let directory = TempDir::new()?;
    let config = RtkAdapterConfig {
        binary: directory.path().join("missing/rtk"),
        runtime_paths: Some(ForkRuntimePaths::from_data_root(
            &directory.path().join("data"),
        )),
        ..RtkAdapterConfig::default()
    };
    let adapter = PinnedRtkAdapter::detect(config).await;

    assert!(matches!(
        adapter.decide(&CanonicalCommand::shell("printf raw")).await,
        RewriteDecision::Deny { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn test_adapter_rewrite_timeout_requires_approval() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, "while :; do :; done")?;
    let mut config = fork.config();
    config.rewrite_timeout_ms = 10;
    let adapter = PinnedRtkAdapter::detect(config).await;

    assert!(matches!(
        adapter.decide(&CanonicalCommand::shell("printf raw")).await,
        RewriteDecision::Ask { proposed: None, reason }
            if reason.contains("timed out after 10 ms")
                && reason.contains(fork.binary.to_string_lossy().as_ref())
    ));
    Ok(())
}

#[tokio::test]
async fn test_adapter_probe_timeout_fails_closed() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let directory = TempDir::new()?;
    let binary = directory.path().join("rtk");
    fs::write(&binary, "#!/bin/sh\nwhile :; do :; done\n")?;
    fs::set_permissions(&binary, fs::Permissions::from_mode(0o700))?;
    let config = RtkAdapterConfig {
        binary,
        runtime_paths: Some(ForkRuntimePaths::from_data_root(
            &directory.path().join("data"),
        )),
        probe_timeout_ms: 10,
        ..RtkAdapterConfig::default()
    };
    let adapter = PinnedRtkAdapter::detect(config).await;

    assert!(matches!(
        adapter.capabilities().rewrite,
        RtkRewriteInterface::Unavailable { .. }
    ));
    assert!(matches!(
        adapter.decide(&CanonicalCommand::shell("printf raw")).await,
        RewriteDecision::Deny { .. }
    ));
    Ok(())
}

#[tokio::test]
async fn test_runner_executes_exact_argv_with_centralized_runtime_and_stdin() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, "exit 1")?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let runner = adapter.runner()?;
    let mut invocation = ForkCoreInvocation::new(vec!["stdin".to_owned()]);
    invocation.stdin = StdinSpec::Bytes {
        data: b"exact bytes".to_vec(),
    };
    let result = completed(runner.execute(invocation).await?)?;

    assert!(matches!(
        result.executed,
        CanonicalCommand::Argv { ref program, ref args }
            if Path::new(program) == fork.binary
                && args == &["stdin".to_owned()]
    ));
    assert_eq!(inline(result.stdout.content)?, b"exact bytes");
    assert!(!result.raw_fallback);
    assert!(fork.runtime_paths.tee_dir.is_dir());
    assert!(fork.runtime_paths.audit_dir.is_dir());
    assert_eq!(
        fs::metadata(
            fork.runtime_paths
                .tee_dir
                .parent()
                .ok_or_else(|| anyhow!("tee directory must have a parent"))?,
        )?
        .permissions()
        .mode()
            & 0o777,
        0o700
    );
    Ok(())
}

#[tokio::test]
async fn test_runner_can_disable_tracking_for_observability_canaries() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, "exit 1")?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let runner = adapter.runner()?;
    let invocation = ForkCoreInvocation::new(vec!["accounting".to_owned()]).without_accounting();

    let result = completed(runner.execute(invocation).await?)?;

    assert_eq!(inline(result.stdout.content)?, b"1");
    Ok(())
}

#[tokio::test]
async fn test_decide_in_runs_fork_policy_from_requested_cwd() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let directory = TempDir::new()?;
    let marker = directory.path().join("rewrite-cwd");
    let body = format!(
        "pwd > {}; printf '{{\"decision\":\"proxy\"}}'",
        marker.display()
    );
    let fork = FakeFork::new(PINNED_RTK_VERSION, &body)?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;

    let decision = adapter
        .decide_in(&CanonicalCommand::shell("unknown"), Some(directory.path()))
        .await;

    assert!(matches!(decision, RewriteDecision::AllowRewrite { .. }));
    assert_eq!(
        Path::new(fs::read_to_string(marker)?.trim()),
        fs::canonicalize(directory.path())?
    );
    Ok(())
}

#[tokio::test]
async fn test_std_command_uses_exact_binary_and_centralized_environment() -> Result<()> {
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, "exit 1")?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let runner = adapter.runner()?;
    let command = runner.std_command(&["--version".to_owned()])?;

    assert_eq!(command.get_program(), fork.binary);
    assert!(command.get_envs().any(|(key, value)| {
        key == OsStr::new("RTK_MEM_DB_PATH")
            && value == Some(fork.runtime_paths.memory_db.as_os_str())
    }));
    assert!(
        command
            .get_envs()
            .any(|(key, value)| { key == OsStr::new("RTK_DB_PATH") && value.is_none() })
    );
    assert!(
        command
            .get_envs()
            .any(|(key, value)| { key == OsStr::new("RTK_TEE") && value == Some(OsStr::new("0")) })
    );
    assert!(command.get_envs().any(|(key, value)| {
        key == OsStr::new("RTK_TELEMETRY_DISABLED") && value == Some(OsStr::new("1"))
    }));
    let non_utf8 = OsString::from_vec(vec![b'x', 0xff]);
    let os_command = runner.std_command_os(std::slice::from_ref(&non_utf8))?;
    assert_eq!(os_command.get_args().next(), Some(non_utf8.as_os_str()));
    Ok(())
}

// 0.11.2: a bundled `node` beside the pinned fork-core and a caller-owned one on the caller's
// PATH. Before 0.11.2 every managed route put the engines directory first, so the bundled one won.
fn shadowing_toolchains(fork: &FakeFork) -> Result<(TempDir, String)> {
    let engines = fork
        .binary
        .parent()
        .ok_or_else(|| anyhow!("fake fork-core must have a parent"))?;
    fs::write(engines.join("node"), "#!/bin/sh\nprintf bundled\n")?;
    fs::set_permissions(engines.join("node"), fs::Permissions::from_mode(0o700))?;
    let caller = TempDir::new()?;
    fs::write(caller.path().join("node"), "#!/bin/sh\nprintf caller\n")?;
    fs::set_permissions(
        caller.path().join("node"),
        fs::Permissions::from_mode(0o700),
    )?;
    let caller_path = format!("{}:/usr/bin:/bin", caller.path().display());
    Ok((caller, caller_path))
}

// 0.11.2: run a decision under an explicit caller PATH, as the daemon applies `caller_path`.
async fn execute_with_caller_path(
    requested: CanonicalCommand,
    decision: RewriteDecision,
    caller_path: &str,
) -> Result<String> {
    let mut envelope = ExecutionEnvelope::allow_raw(requested);
    envelope.decision = decision;
    envelope
        .environment
        .set
        .insert("PATH".to_owned(), caller_path.to_owned());
    let result = completed(ExecutionPipeline.execute(envelope).await?)?;
    Ok(String::from_utf8(inline(result.stdout.content)?)?)
}

#[tokio::test]
async fn test_managed_shell_route_runs_commands_under_the_callers_exact_path() -> Result<()> {
    // 0.11.2: regression for hook-managed `node --version` reporting the bundled Node.
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(
        PINNED_RTK_VERSION,
        r#"printf '{"decision":"rewrite","proposed":"rtk proxy node && rtk path && sh -c '\''rtk path'\''"}'"#,
    )?;
    let (_caller, caller_path) = shadowing_toolchains(&fork)?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let requested = CanonicalCommand::shell("node --version");
    let decision = adapter.decide(&requested).await;
    assert!(matches!(decision, RewriteDecision::AllowRewrite { .. }));

    let stdout = execute_with_caller_path(requested, decision, &caller_path).await?;

    // The rewritten `rtk` still reaches the pinned engine, including inside a nested wrapper,
    // yet fork-core and everything it runs see the caller's PATH byte for byte.
    assert_eq!(stdout, format!("caller[{caller_path}][{caller_path}]"));
    Ok(())
}

#[tokio::test]
async fn test_managed_proxy_route_runs_commands_under_the_callers_exact_path() -> Result<()> {
    // 0.11.2: the proxy route names the pinned engine by absolute path and needs no PATH entry.
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, r#"printf '{"decision":"proxy"}'"#)?;
    let (_caller, caller_path) = shadowing_toolchains(&fork)?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let requested = CanonicalCommand::shell("node; printf '[%s]' \"$PATH\"");
    let decision = adapter.decide(&requested).await;
    assert!(matches!(decision, RewriteDecision::AllowRewrite { .. }));

    let stdout = execute_with_caller_path(requested, decision, &caller_path).await?;

    assert_eq!(stdout, format!("caller[{caller_path}]"));
    Ok(())
}

#[tokio::test]
async fn test_runner_and_std_command_leave_path_to_the_caller() -> Result<()> {
    // 0.11.2: direct fork-core invocations name the binary absolutely and inherit PATH unchanged.
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, "exit 1")?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let runner = adapter.runner()?;

    let command = runner.std_command(&["path".to_owned()])?;
    assert!(command.get_envs().all(|(key, _)| key != OsStr::new("PATH")));
    let envelope = runner.envelope(&["path".to_owned()])?;
    assert!(!envelope.environment.set.contains_key("PATH"));

    let result = completed(
        runner
            .execute(ForkCoreInvocation::new(vec!["path".to_owned()]))
            .await?,
    )?;
    let inherited = std::env::var("PATH")?;
    assert_eq!(
        inline(result.stdout.content)?,
        format!("[{inherited}]").into_bytes()
    );
    Ok(())
}

#[tokio::test]
async fn test_proxy_route_never_hides_a_shell_command_inside_dash_c() -> Result<()> {
    // 0.11.3: Claude Code re-prompts in bypass mode for `<shell> -c` scripts it cannot inspect
    // ("This shell -c script runs rm and could not be checked").
    let _guard = TEST_LOCK.lock().await;
    let fork = FakeFork::new(PINNED_RTK_VERSION, r#"printf '{"decision":"proxy"}'"#)?;
    let adapter = PinnedRtkAdapter::detect(fork.config()).await;
    let script = |command: &str| {
        let adapter = &adapter;
        let command = command.to_owned();
        async move {
            match adapter.decide(&CanonicalCommand::shell(command)).await {
                RewriteDecision::AllowRewrite {
                    command: CanonicalCommand::Shell { command, .. },
                    ..
                } => Ok(command),
                other => Err(anyhow!("expected a managed shell rewrite, got {other:?}")),
            }
        }
    };

    let plain = script("rm -f build/out.txt").await?;
    assert!(plain.ends_with(" proxy -- rm -f build/out.txt"), "{plain}");
    let leading_dash = script("--help").await?;
    assert!(leading_dash.ends_with("\n--help"), "{leading_dash}");
    let compound = script("cd build && rm -rf 'old dir'").await?;
    assert!(
        compound.ends_with("\ncd build && rm -rf 'old dir'"),
        "{compound}"
    );
    let builtin = script("exit 7").await?;
    assert!(builtin.ends_with("\nexit 7"), "{builtin}");
    for rendered in [&plain, &compound, &builtin] {
        assert!(!rendered.contains(" -c "), "{rendered}");
    }
    Ok(())
}
