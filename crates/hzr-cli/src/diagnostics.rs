use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use hzr_agent::{IntegrationLayout, PROJECT_INSTRUCTIONS_BUDGET_BYTES, PreflightError, preflight};
use hzr_codec::ResponseCodecCoverageState;
use hzr_core::{
    Config, DEFAULT_FIDELITY_OPERATION_ALLOWANCE, DEFAULT_FIDELITY_TOKEN_ALLOWANCE, Ledger,
    RawPublicEstimateRequest, load_pricing_catalog_layered, locked_engines,
    price_avoided_input_tokens,
};
use hzr_index::{
    Deadlines, IndexGeneration, IndexMigrationOutcome, IndexPlacement, IndexStatus, Workspace,
    migrate_legacy_index, registered_workspaces,
};
use hzr_protocol::{EngineState, PROTOCOL_VERSION};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::process::Command;
use tokio::time::timeout;

use crate::cli::ServiceCommand;
use crate::client::DaemonClient;
use crate::fleet_exemption;
use crate::{
    activation, adoption, client_config, foreign, hook_runner, instructions, prefix, service,
    settings,
};

const INSTRUCTION_AUDIT_TIMEOUT: Duration = Duration::from_secs(2);

fn receive_instruction_audit(
    receiver: &Receiver<anyhow::Result<instructions::InstructionAudit>>,
    path: &Path,
    deadline: Duration,
) -> anyhow::Result<instructions::InstructionAudit> {
    match receiver.recv_timeout(deadline) {
        Ok(result) => result,
        Err(RecvTimeoutError::Timeout) => anyhow::bail!(
            "instruction audit timed out after {} ms while reading {}",
            deadline.as_millis(),
            path.display()
        ),
        Err(RecvTimeoutError::Disconnected) => anyhow::bail!(
            "instruction audit worker stopped before reading {}",
            path.display()
        ),
    }
}

fn bounded_instruction_audit(
    surface: instructions::Surface,
    path: &Path,
) -> anyhow::Result<instructions::InstructionAudit> {
    let owned_path = path.to_path_buf();
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("hzr-instruction-audit".to_owned())
        .spawn(move || {
            let result = instructions::audit(surface, &owned_path);
            let _ = sender.send(result);
        })
        .map_err(|error| {
            anyhow::anyhow!(
                "cannot start instruction audit worker for {}: {error}",
                path.display()
            )
        })?;
    receive_instruction_audit(&receiver, path, INSTRUCTION_AUDIT_TIMEOUT)
}

mod readiness;
pub use readiness::ReadinessReport;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Warning,
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct DoctorCheck {
    pub name: String,
    pub status: CheckStatus,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct DoctorReport {
    pub hzr_version: String,
    pub config_path: PathBuf,
    pub data_dir: PathBuf,
    pub workspace: PathBuf,
    /// Compatibility summary: no Error checks. Warnings do not establish readiness.
    pub healthy: bool,
    pub readiness: ReadinessReport,
    pub checks: Vec<DoctorCheck>,
    pub client_workspace_bindings: Vec<client_config::ClientWorkspaceBinding>,
    pub response_codec_coverage: Vec<ResponseCodecCoverage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair: Option<IndexMigrationOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fidelity_reconcile: Option<hzr_protocol::FidelityReconcileReceipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fleet_reconcile: Option<FleetReconcileReport>,
    // 0.8.1: `--fix` reports every orphaned HZR-launched engine it signalled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orphan_cleanup: Option<Vec<foreign::OrphanStopOutcome>>,
    // 0.9.8: `--fix` closed this many stale open daemon-unreachable accounting gaps.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accounting_gap_repair: Option<usize>,
    // 0.11.4: `--fix` dropped this many exited grepai watchers that kept the daemon `Degraded`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_watcher_repair: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_ownership_repair: Option<Vec<client_config::ClientOwnershipRepair>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ResponseCodecCoverage {
    pub client: String,
    pub state: ResponseCodecCoverageState,
    pub mechanism: String,
    pub global_response_replacement_confirmed: bool,
    pub global_response_token_credit_eligible: bool,
    pub action: String,
}

pub async fn repair_legacy_index(
    config: &Config,
    workspace: &Path,
) -> hzr_index::Result<Option<IndexMigrationOutcome>> {
    let deadlines = Deadlines::default();
    let discovered = Workspace::discover_managed(
        workspace,
        Path::new("git"),
        &config.data_dir,
        deadlines.version,
    )
    .await?;
    // Doctor must still print its warnings and finish fleet reconciliation. Explicit
    // migration retains its stricter completeness gate.
    if !discovered.unreadable_index_paths.is_empty()
        || !matches!(
            discovered.placement()?,
            IndexPlacement::LegacyProject { .. }
        )
    {
        return Ok(None);
    }
    migrate_legacy_index(
        workspace,
        Path::new("git"),
        &config.data_dir,
        deadlines.version,
    )
    .await
    .map(Some)
}

/// 0.9.8: `hzr doctor --fix` closes every stale open daemon-unreachable gap — Hook, RewriteDaemon,
/// Cli and Mcp — that an earlier outage left open. Returns how many intervals were closed.
/// 0.9.10: it also closes stale fork-producer registrations once the pending grace has elapsed
/// (no receipt within the grace), so a transient `LIVE DEGRADED` from a daemon-free command that
/// never drained does not linger until the day-long abandon TTL.
pub async fn repair_accounting_gaps(
    config: &Config,
) -> Result<Option<usize>, hzr_core::AccountingCoverageError> {
    // An operator requesting repair is not evidence that the outage has ended.
    let health = match DaemonClient::from_config(config) {
        Ok(client) => client.health().await.ok(),
        Err(_) => None,
    };
    if !health.is_some_and(|health| {
        health.protocol_version == PROTOCOL_VERSION
            && health.hzr_version == env!("CARGO_PKG_VERSION")
    }) {
        return Ok(None);
    }
    let recovered_at_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .max(1);
    let store = hzr_core::AccountingCoverageStore::new(&config.data_dir);
    let daemon_unreachable =
        store.recover_surfaces(&hzr_core::DAEMON_UNREACHABLE_SURFACES, recovered_at_unix)?;
    let stale = store.recover_stale_fork_producer_gaps(
        recovered_at_unix.saturating_sub(hzr_core::FORK_PRODUCER_PENDING_GRACE_SECS),
        recovered_at_unix,
    )?;
    Ok(Some(daemon_unreachable + stale))
}

/// `hzr doctor --fix`: drop exited grepai watchers. Grepai health aggregates every workspace,
/// so one dead watcher — a deleted worktree, a crashed watch — kept the daemon `Degraded` and
/// refused delegation until its 15-minute tombstone expired. (0.11.4)
pub async fn clear_failed_index_watchers(config: &Config) -> Result<usize, String> {
    DaemonClient::from_config(config)
        .map_err(|error| error.to_string())?
        .clear_failed_watchers()
        .await
        .map(|response| response.cleared)
        .map_err(|error| error.to_string())
}

/// Name each engine behind a `Degraded` daemon, with the remedy where one exists. The check
/// used to say only `state Degraded`, which gave the operator nothing to act on. (0.11.4)
fn degraded_engines_detail(engines: &[hzr_protocol::EngineHealth]) -> String {
    engines
        .iter()
        .filter(|engine| engine.state == EngineState::Degraded)
        .map(|engine| {
            let detail = engine.detail.as_deref().unwrap_or("no detail");
            let remedy = if engine.name == "grepai" {
                "; run `hzr doctor --fix` to clear failed index watchers"
            } else {
                ""
            };
            format!("; {} degraded: {detail}{remedy}", engine.name)
        })
        .collect()
}

fn hook_ownership_check(status: adoption::HookStatus) -> DoctorCheck {
    if status.conflict || status.hzr_entries > 7 {
        check(
            "hook_ownership",
            CheckStatus::Error,
            format!(
                "HZR={} RTK={}; exactly six HZR hooks plus one accounting status line and zero RTK handlers are allowed",
                status.hzr_entries, status.rtk_entries
            ),
        )
    } else if status.installed {
        check(
            "hook_ownership",
            CheckStatus::Pass,
            "native-aware dispatcher, SessionStart, observer, prompt nudge, bounded stop scorecards, and accounting status line",
        )
    } else {
        check(
            "hook_ownership",
            CheckStatus::Warning,
            format!(
                "HZR={} RTK={}; run `hzr install --dry-run`",
                status.hzr_entries, status.rtk_entries
            ),
        )
    }
}

fn fidelity_allowance_check() -> DoctorCheck {
    check(
        "fidelity_allowance",
        CheckStatus::Pass,
        format!(
            "per-session hatch allowance active: {} operations or {} delivered tokens; current-session usage appears in the Stop scorecard",
            DEFAULT_FIDELITY_OPERATION_ALLOWANCE, DEFAULT_FIDELITY_TOKEN_ALLOWANCE
        ),
    )
}

fn billing_pricing_check(config: &Config) -> DoctorCheck {
    if !config.billing.public_estimate_enabled {
        return check(
            "billing_pricing",
            CheckStatus::Pass,
            "public pricing estimate is disabled; receipt-reported amounts remain independent",
        );
    }
    let catalog = match load_pricing_catalog_layered(
        &config.data_dir,
        config.billing.pricing_file.as_deref(),
    ) {
        Ok(catalog) => catalog,
        Err(error) => {
            return check(
                "billing_pricing",
                CheckStatus::Error,
                format!(
                    "pricing catalog is unusable: {error}; run `hzr billing catalog --json`, then fix [billing].pricing_file or its catalog"
                ),
            );
        }
    };
    match price_avoided_input_tokens(
        &catalog,
        RawPublicEstimateRequest {
            harness: &config.billing.harness,
            provider: &config.billing.provider,
            model: &config.billing.model,
            method: &config.billing.method,
            request_input_tokens: config.billing.request_input_tokens,
            basis: config.billing.effective_pricing_basis(),
            avoided_tokens: 1,
        },
    ) {
        Ok(estimate) if estimate.stale => {
            // 0.13.0: устаревание справочника цен больше не ломает `doctor.healthy`,
            // а выдаёт предупреждение с командой обновления каталога.
            let age_note = estimate
                .catalog_age_days
                .map_or_else(|| "stale".into(), |days| format!("stale ({days} days old)"));
            check(
                "billing_pricing",
                CheckStatus::Warning,
                format!(
                    "selection resolves to {}/{}/{}/{} {} via {} catalog {}; run `hzr billing update` or `hzr billing catalog --json` to refresh",
                    estimate.harness,
                    estimate.provider,
                    estimate.model,
                    estimate.method,
                    estimate.currency,
                    age_note,
                    estimate.price_table_identity
                ),
            )
        }
        Ok(estimate) => check(
            "billing_pricing",
            CheckStatus::Pass,
            format!(
                "selection resolves to {}/{}/{}/{} {} via catalog {}",
                estimate.harness,
                estimate.provider,
                estimate.model,
                estimate.method,
                estimate.currency,
                estimate.price_table_identity
            ),
        ),
        Err(error) => check(
            "billing_pricing",
            CheckStatus::Error,
            format!(
                "configured pricing selection is unavailable: {error}; run `hzr billing catalog --json`, then fix provider/model/method/request_input_tokens/pricing_basis or the override"
            ),
        ),
    }
}

fn fidelity_durability_check(config: &Config) -> DoctorCheck {
    let directory = config.data_dir.join("ledger/fidelity-pending");
    match hzr_daemon::inspect_fidelity_pending(&directory) {
        Ok(status) => fidelity_durability_status_check(&directory, status),
        Err(error) => check(
            "fidelity_durability",
            CheckStatus::Error,
            format!("cannot inspect {}: {error}", directory.display()),
        ),
    }
}

fn host_permission_grant_propagation_check(config: &Config) -> DoctorCheck {
    let path = config.data_dir.join("ledger/hzr.sqlite");
    if !path.is_file() {
        return check(
            "host_permission_grant_propagation",
            CheckStatus::Pass,
            "no ledger rows exist yet",
        );
    }
    match Ledger::open(&path).and_then(|ledger| ledger.host_permission_grant_propagation_drift()) {
        Ok(0) => check(
            "host_permission_grant_propagation",
            CheckStatus::Pass,
            "no hook-approved command was re-refused by exec run",
        ),
        Ok(count) => check(
            "host_permission_grant_propagation",
            CheckStatus::Error,
            format!(
                "{count} command/session pair(s) were host-approved but later recorded an HZR approval refusal"
            ),
        ),
        Err(error) => check(
            "host_permission_grant_propagation",
            CheckStatus::Error,
            format!("cannot verify host grant propagation: {error}"),
        ),
    }
}

fn fidelity_durability_status_check(
    directory: &Path,
    status: hzr_daemon::FidelityDurabilityStatus,
) -> DoctorCheck {
    if status.healthy() && status.reserved == 0 {
        return check(
            "fidelity_durability",
            CheckStatus::Pass,
            "no pending fidelity reservations, unknown executions, replay backlog, or corrupt records",
        );
    }
    if status.healthy() {
        return check(
            "fidelity_durability",
            CheckStatus::Warning,
            format!(
                "{} provably pre-execution reservation(s) are pending in {}; stale reservations auto-expire after 5 minutes",
                status.reserved,
                directory.display()
            ),
        );
    }
    check(
        "fidelity_durability",
        CheckStatus::Error,
        format!(
            "reserved={}, executing_unknown={}, executed_pending_replay={}, corrupt={} in {}; unknown_ids={}; never retry or delete an unknown execution because it may already have been billed - reconcile it with `hzr doctor --resolve-fidelity <ID> --acknowledge-executed` (records zero unmeasured tokens) or only after proof use `hzr doctor --resolve-fidelity <ID> --prove-not-executed`; restart hzrd to idempotently replay executed records; preserve corrupt records because corruption blocks new fidelity execution",
            status.reserved,
            status.executing_unknown,
            status.executed_pending_replay,
            status.corrupt,
            directory.display(),
            status.unknown_reservation_ids.join(",")
        ),
    )
}

fn instruction_health_check(
    name: &str,
    surface: instructions::Surface,
    path: &Path,
) -> DoctorCheck {
    instruction_health_check_with_exemptions(
        name,
        surface,
        path,
        &fleet_exemption::FleetExemptions::default(),
    )
}

fn instruction_health_check_with_exemptions(
    name: &str,
    surface: instructions::Surface,
    path: &Path,
    exemptions: &fleet_exemption::FleetExemptions,
) -> DoctorCheck {
    match bounded_instruction_audit(surface, path) {
        Ok(mut report) => {
            let waived = report
                .conflicting_mandates
                .iter()
                .filter(|conflict| exemptions.covers(conflict))
                .count();
            report
                .conflicting_mandates
                .retain(|conflict| !exemptions.covers(conflict));
            if report.healthy() {
                return if waived == 0 {
                    check(name, CheckStatus::Pass, report.path.display())
                } else {
                    check(
                        name,
                        CheckStatus::Warning,
                        format!(
                            "{}: {waived} direct engine directive(s) retained under {}; the waiver is reported, not silently passed",
                            report.path.display(),
                            exemptions.summary()
                        ),
                    )
                };
            }
            let mut reasons = Vec::new();
            let mut managed_repair_needed = false;
            if !report.installed {
                reasons.push("HZR contract block is absent".to_owned());
                managed_repair_needed = true;
            }
            if report.installed && !report.current {
                reasons.push("managed routing policy is stale".to_owned());
                managed_repair_needed = true;
            }
            if report.installed && !report.contract_readable {
                managed_repair_needed = true;
                reasons.push(match &report.contract_path {
                    Some(contract) => {
                        format!("referenced contract {} is unreadable", contract.display())
                    }
                    None => "block references no contract asset".to_owned(),
                });
            }
            if !report.conflicting_mandates.is_empty() {
                reasons.push(format!(
                    "directives still active outside the managed block: {}",
                    report.conflicting_mandates.join(", ")
                ));
            }
            let remediation = match (
                managed_repair_needed,
                report.conflicting_mandates.is_empty(),
            ) {
                (true, true) => "run `hzr init --if-needed`",
                (true, false) => {
                    "run `hzr init --if-needed` for the managed block, then manually edit the listed user-authored lines and re-run `hzr doctor`; HZR will not rewrite those lines"
                }
                (false, false) => {
                    "manually edit the listed user-authored lines and re-run `hzr doctor`; `hzr init` intentionally will not rewrite those lines"
                }
                (false, true) => "re-run `hzr doctor`",
            };
            check(
                name,
                CheckStatus::Error,
                format!(
                    "{}: {}; {remediation}{}",
                    report.path.display(),
                    reasons.join("; "),
                    if waived == 0 {
                        String::new()
                    } else {
                        format!(
                            "; {waived} other directive(s) covered by {}",
                            exemptions.summary()
                        )
                    }
                ),
            )
        }
        Err(error) => check(name, CheckStatus::Warning, error),
    }
}

fn workspace_instruction_health_check(
    name: &str,
    surface: instructions::Surface,
    path: &Path,
    exemptions: &fleet_exemption::FleetExemptions,
) -> DoctorCheck {
    match bounded_instruction_audit(surface, path) {
        Ok(report)
            if !report.installed
                && report
                    .conflicting_mandates
                    .iter()
                    .all(|conflict| exemptions.covers(conflict)) =>
        {
            check(
                name,
                CheckStatus::Warning,
                format!(
                    "{}: managed project contract is absent; run `hzr init --if-needed`{}",
                    path.display(),
                    if report.conflicting_mandates.is_empty() {
                        String::new()
                    } else {
                        format!(
                            "; direct engine directive(s) are covered by {}",
                            exemptions.summary()
                        )
                    }
                ),
            )
        }
        _ => instruction_health_check_with_exemptions(name, surface, path, exemptions),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FleetContractRewrite {
    pub path: PathBuf,
    pub surface: &'static str,
    pub changed: bool,
    pub error: Option<String>,
}

/// What `hzr doctor --reconcile-fleet` did, or would do.
#[derive(Clone, Debug, Serialize)]
pub struct FleetReconcileReport {
    pub dry_run: bool,
    pub workspaces_scanned: usize,
    /// Recursive duplicate-index discovery is opt-in because it walks each repository tree.
    pub legacy_index_audit: &'static str,
    pub rewritten: Vec<FleetContractRewrite>,
    pub project_codex_mcp: Vec<FleetProjectMcpRewrite>,
    pub local_excludes: Vec<activation::LocalExcludeReport>,
    /// Leftovers of earlier HZR versions repaired per workspace. (0.10.1)
    pub hygiene: Vec<WorkspaceHygieneRepair>,
    pub legacy_indexes: Vec<FleetLegacyIndexAction>,
    pub workspace_errors: Vec<FleetWorkspaceError>,
    pub workspace_warnings: Vec<FleetWorkspaceError>,
    pub skipped_disabled: Vec<PathBuf>,
    // 0.8.1: registrations whose root directory was deleted (removed worktrees) and their fate.
    pub stale_registrations: Vec<FleetStaleRegistration>,
    /// Files whose managed block is stale *and* which also carry a user-authored directive.
    /// The block is still refreshed; the conflicting line is reported, never rewritten.
    pub conflicts_left_for_the_owner: Vec<PathBuf>,
    /// Set when nothing was written because the running binary has no portable contract.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

impl FleetReconcileReport {
    pub fn completion_check(&self) -> DoctorCheck {
        let write_errors = self
            .rewritten
            .iter()
            .filter(|entry| entry.error.is_some())
            .count()
            .saturating_add(
                self.project_codex_mcp
                    .iter()
                    .filter(|entry| entry.error.is_some())
                    .count(),
            );
        let pending_preview = self.dry_run
            && (self.rewritten.iter().any(|entry| entry.changed)
                || self.project_codex_mcp.iter().any(|entry| entry.changed)
                || self.local_excludes.iter().any(|entry| entry.changed)
                // 0.8.1: a stale registration that would be pruned is still pending work.
                || self
                    .stale_registrations
                    .iter()
                    .any(|entry| entry.state == "would_prune"));
        let write_errors = write_errors.saturating_add(
            self.stale_registrations
                .iter()
                .filter(|entry| entry.error.is_some())
                .count(),
        );
        let unresolved_indexes = self
            .legacy_indexes
            .iter()
            .filter(|entry| entry.state != "migrated")
            .count();
        let complete = self.refused.is_none()
            && write_errors == 0
            && self.workspace_errors.is_empty()
            && self.conflicts_left_for_the_owner.is_empty()
            && !pending_preview
            && unresolved_indexes == 0;
        check(
            "fleet_reconcile",
            if complete {
                CheckStatus::Pass
            } else {
                CheckStatus::Error
            },
            if complete {
                format!(
                    "{} registered workspace(s) match managed instruction and project Codex MCP desired state",
                    self.workspaces_scanned
                )
            } else {
                format!(
                    "fleet closure incomplete: refused={}, write_errors={write_errors}, workspace_errors={}, owner_conflicts={}, unresolved_indexes={unresolved_indexes}, preview_changes={pending_preview}; follow the structured fleet_reconcile actions",
                    self.refused.is_some(),
                    self.workspace_errors.len(),
                    self.conflicts_left_for_the_owner.len()
                )
            },
        )
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct FleetProjectMcpRewrite {
    pub workspace: PathBuf,
    pub path: PathBuf,
    pub changed: bool,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FleetWorkspaceError {
    pub workspace: PathBuf,
    pub error: String,
}

/// 0.8.1: a registered workspace whose root directory no longer exists.
///
/// `state` is `would_prune` (dry run), `pruned` (registry directory removed) or `failed`.
/// Roots whose parent directory is also absent are never pruned: an unmounted volume must
/// not lose its registration, so those stay in `workspace_errors`.
#[derive(Clone, Debug, Serialize)]
pub struct FleetStaleRegistration {
    pub workspace: PathBuf,
    pub registry_directory: PathBuf,
    pub state: &'static str,
    pub reason: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FleetNextAction {
    pub program: &'static str,
    pub arguments: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FleetLegacyIndexAction {
    pub workspace: PathBuf,
    pub state: &'static str,
    pub source: Option<PathBuf>,
    pub duplicate_paths: Vec<PathBuf>,
    pub changed: bool,
    pub required_action: Option<&'static str>,
    pub next_action: Option<FleetNextAction>,
    pub resolution_commands: Vec<FleetNextAction>,
    pub outcome: Option<IndexMigrationOutcome>,
    pub error: Option<String>,
}

/// Whether a contract path is one every workspace in the fleet can follow.
///
/// `contract_asset_path` resolves relative to the running executable, so a binary started
/// from a source checkout points at that checkout's `HZR.md`. Writing that path into another
/// project's instructions hands it a contract it cannot read. Only the bundled
/// `share/hzr/HZR.md` — the `current` pointer or a versioned release root — is portable.
fn contract_is_portable(contract: &Path) -> bool {
    contract.ends_with("share/hzr/HZR.md") && contract.is_file()
}

fn confined_workspace_target(workspace: &Path, target: &Path) -> Result<(), String> {
    let root_metadata = std::fs::symlink_metadata(workspace).map_err(|error| {
        format!(
            "cannot inspect registered root {}: {error}",
            workspace.display()
        )
    })?;
    if !root_metadata.file_type().is_dir() || root_metadata.file_type().is_symlink() {
        return Err(format!(
            "registered root is not a real directory: {}",
            workspace.display()
        ));
    }
    let canonical = workspace.canonicalize().map_err(|error| {
        format!(
            "cannot canonicalize registered root {}: {error}",
            workspace.display()
        )
    })?;
    if canonical != workspace {
        return Err(format!(
            "registered root {} resolves to {}; refresh the workspace registration before fleet reconciliation",
            workspace.display(),
            canonical.display()
        ));
    }
    let relative = target.strip_prefix(workspace).map_err(|_| {
        format!(
            "fleet target {} escapes registered root {}",
            target.display(),
            workspace.display()
        )
    })?;
    let components = relative.components().collect::<Vec<_>>();
    let mut current = workspace.to_path_buf();
    for (index, component) in components.iter().enumerate() {
        let std::path::Component::Normal(component) = component else {
            return Err(format!(
                "fleet target has an unsafe component: {}",
                target.display()
            ));
        };
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(format!(
                    "fleet target contains a symlink component: {}",
                    current.display()
                ));
            }
            Ok(metadata) if index + 1 < components.len() && !metadata.file_type().is_dir() => {
                return Err(format!(
                    "fleet target parent is not a directory: {}",
                    current.display()
                ));
            }
            Ok(metadata) if index + 1 == components.len() && !metadata.file_type().is_file() => {
                return Err(format!(
                    "fleet target is not a regular file: {}",
                    current.display()
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            Err(error) => {
                return Err(format!(
                    "cannot inspect fleet target component {}: {error}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

/// Refresh the managed contract block in every registered workspace reporting a stale one.
///
/// Doctor could name the stale set but not repair it, so the only remedy was visiting each
/// workspace by hand — which is how a fleet drifts to 158 stale files in the first place.
/// This walks the same registry the check walks and applies the same instruction and project
/// MCP writes the workspace's own `hzr init` would. Registration is the adoption boundary:
/// missing surfaces are created for registered roots, while unregistered directories are never
/// discovered or changed. User-authored lines outside the managed block are preserved.
pub async fn reconcile_fleet_contracts(
    config: &Config,
    contract: &Path,
    binary: &Path,
    dry_run: bool,
    migrate_legacy_indexes: bool,
) -> FleetReconcileReport {
    // One pass, one Git-probe budget: a wedged project reports and the walk continues.
    activation::reset_git_probe_budget();
    let snapshot = registered_workspaces(&config.data_dir);
    let mut report = FleetReconcileReport {
        dry_run,
        workspaces_scanned: 0,
        legacy_index_audit: if migrate_legacy_indexes {
            "full"
        } else {
            "not_requested"
        },
        rewritten: Vec::new(),
        project_codex_mcp: Vec::new(),
        local_excludes: Vec::new(),
        hygiene: Vec::new(), // 0.10.1
        legacy_indexes: Vec::new(),
        workspace_errors: Vec::new(),
        workspace_warnings: Vec::new(),
        skipped_disabled: Vec::new(),
        stale_registrations: Vec::new(), // 0.8.1
        conflicts_left_for_the_owner: Vec::new(),
        refused: None,
    };
    // Fail closed rather than teach 158 files a path only this machine's checkout has.
    if !dry_run && !contract_is_portable(contract) {
        report.refused = Some(format!(
            "{} is not a bundled contract; run `hzr doctor --reconcile-fleet` from an installed HZR so every workspace is given a contract path it can read",
            contract.display()
        ));
        return report;
    }
    if !dry_run && !binary.is_file() {
        report.refused = Some(format!(
            "{} is not a durable HZR binary; install HZR before reconciling project MCP pins",
            binary.display()
        ));
        return report;
    }
    for registration in snapshot.registrations {
        if !config
            .activation
            .allows(&registration.repository_id, &registration.worktree_id)
        {
            report.skipped_disabled.push(registration.root);
            continue;
        }
        if !registration.root.is_dir() {
            // 0.8.1: a deleted root (parent still present) is pruned instead of failing forever.
            reconcile_stale_registration(config, registration, dry_run, &mut report);
            continue;
        }
        if vacated_root(&registration) {
            // 0.11.4: a temp-directory cleaner removed the repository but not HZR's link.
            reconcile_vacated_registration(config, registration, dry_run, &mut report);
            continue;
        }
        let verified = match Workspace::discover_managed_fast(
            &registration.root,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        {
            Ok(verified) => verified,
            Err(error) => {
                report.workspace_errors.push(FleetWorkspaceError {
                    workspace: registration.root,
                    error: format!("cannot verify registered workspace identity: {error}"),
                });
                continue;
            }
        };
        // 0.13.1: используем единый предикат `hzr_index::is_ephemeral_temp_path`, но сохраняем
        // существующие тестовые воркспейсы, когда сам `config.data_dir` лежит во временном каталоге
        // (за исключением явных scratch-каталогов Claude).
        let data_dir_is_temp = hzr_index::is_ephemeral_temp_path(&config.data_dir);
        let is_ephemeral_fleet_root = hzr_index::is_ephemeral_temp_path(&registration.root)
            && (!data_dir_is_temp || is_claude_scratch_components(&registration.root));
        if is_ephemeral_fleet_root {
            let reason = format!(
                "ephemeral temporary workspace {} is excluded from fleet tracking",
                registration.root.display()
            );
            prune_registration(config, registration, reason, None, dry_run, &mut report);
            continue;
        }
        if verified.identity.root != registration.root
            || verified.identity.repository_id != registration.repository_id
            || verified.identity.worktree_id != registration.worktree_id
            || verified.identity.git_common_dir.is_some() != registration.git_backed
            || verified.identity.linked_worktree != registration.linked_worktree
        {
            // 0.13.0: если сам путь не изменился (`verified.identity.root == registration.root`),
            // а изменилась лишь git-идентичность (например, в каталоге выполнили `git init`),
            // безопасно обновляем регистрацию при `!dry_run`. Подмену пути по-прежнему отклоняем.
            if !dry_run
                && verified.identity.root == registration.root
                && !registration.git_backed
                && verified.identity.git_common_dir.is_some()
            {
                let reason = format!(
                    "workspace {} became git-backed; replaced pre-git registration with canonical identity",
                    registration.root.display()
                );
                if verified.register().is_ok() {
                    prune_registration(config, registration, reason, None, false, &mut report);
                    continue;
                }
            }
            report.workspace_errors.push(FleetWorkspaceError {
                workspace: registration.root,
                error: "registered workspace identity no longer matches canonical discovery; run `hzr init --if-needed` from the real workspace before fleet reconciliation".to_owned(),
            });
            continue;
        }
        report.workspaces_scanned = report.workspaces_scanned.saturating_add(1);
        let exemptions = match fleet_exemption::load(&registration.root) {
            Ok(exemptions) => exemptions,
            Err(error) => {
                report.workspace_errors.push(FleetWorkspaceError {
                    workspace: registration.root.clone(),
                    error: format!("{error:#}; an unauditable waiver is not honoured"),
                });
                fleet_exemption::FleetExemptions::default()
            }
        };
        let instruction_state = match activation::instruction_desired_state(
            &registration.root,
            config.activation.mode,
            config.instructions.scope,
        ) {
            Ok(state) => state,
            Err(error) => {
                report.workspace_errors.push(FleetWorkspaceError {
                    workspace: registration.root.clone(),
                    error: format!("cannot plan instruction desired state: {error:#}"),
                });
                continue;
            }
        };
        // 0.8.1: user-global surfaces belong to `hzr init`/`hzr install`, which reconcile them
        // once per machine. Rewriting them from every registered workspace produced spurious
        // "refreshed" reports and let fixture fleets in tests reach the real home directory.
        for target in instruction_state
            .desired
            .iter()
            .filter(|target| target.location != activation::InstructionLocation::UserGlobal)
        {
            if target.path.starts_with(&registration.root) {
                if let Err(error) = confined_workspace_target(&registration.root, &target.path) {
                    report.rewritten.push(FleetContractRewrite {
                        path: target.path.clone(),
                        surface: target.surface.as_str(),
                        changed: false,
                        error: Some(error),
                    });
                    continue;
                }
            }
            let audit = match bounded_instruction_audit(target.surface, &target.path) {
                Ok(audit) => audit,
                Err(error) => {
                    report.rewritten.push(FleetContractRewrite {
                        path: target.path.clone(),
                        surface: target.surface.as_str(),
                        changed: false,
                        error: Some(format!("{error:#}")),
                    });
                    continue;
                }
            };
            if audit
                .conflicting_mandates
                .iter()
                .any(|conflict| !exemptions.covers(conflict))
            {
                report
                    .conflicts_left_for_the_owner
                    .push(target.path.clone());
            }
            if audit.installed && audit.current && audit.contract_readable {
                continue;
            }
            match instructions::install_target(target, contract, dry_run, true) {
                Ok(installed) => report.rewritten.push(FleetContractRewrite {
                    path: target.path.clone(),
                    surface: target.surface.as_str(),
                    changed: installed.changed,
                    error: None,
                }),
                Err(error) => report.rewritten.push(FleetContractRewrite {
                    path: target.path.clone(),
                    surface: target.surface.as_str(),
                    changed: false,
                    error: Some(format!("{error:#}")),
                }),
            }
        }
        for target in instruction_state
            .obsolete
            .iter()
            .filter(|target| target.location != activation::InstructionLocation::UserGlobal)
        {
            match activation::is_tracked_shared_instruction(&registration.root, target) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => {
                    report.rewritten.push(FleetContractRewrite {
                        path: target.path.clone(),
                        surface: target.surface.as_str(),
                        changed: false,
                        error: Some(format!("{error:#}")),
                    });
                    continue;
                }
            }
            if target.path.starts_with(&registration.root) {
                if let Err(error) = confined_workspace_target(&registration.root, &target.path) {
                    report.rewritten.push(FleetContractRewrite {
                        path: target.path.clone(),
                        surface: target.surface.as_str(),
                        changed: false,
                        error: Some(error),
                    });
                    continue;
                }
            }
            match instructions::uninstall_target(target, dry_run, true) {
                Ok(uninstalled) if uninstalled.changed => {
                    report.rewritten.push(FleetContractRewrite {
                        path: target.path.clone(),
                        surface: target.surface.as_str(),
                        changed: true,
                        error: None,
                    });
                }
                Ok(_) => {}
                Err(error) => report.rewritten.push(FleetContractRewrite {
                    path: target.path.clone(),
                    surface: target.surface.as_str(),
                    changed: false,
                    error: Some(format!("{error:#}")),
                }),
            }
        }
        match activation::reconcile_local_instruction_excludes(
            &registration.root,
            &instruction_state,
            dry_run,
        ) {
            Ok(exclude) => report.local_excludes.push(exclude),
            Err(error) => report.workspace_errors.push(FleetWorkspaceError {
                workspace: registration.root.clone(),
                error: format!("cannot reconcile local instruction exclude: {error:#}"),
            }),
        }
        let project_codex_path = client_config::project_codex_path(&registration.root);
        let project_codex = confined_workspace_target(&registration.root, &project_codex_path)
            .map_err(anyhow::Error::msg)
            .and_then(|()| {
                // 0.10.1: only where Codex is installed or the file exists; excluded from git
                client_config::session_project_codex(binary, &registration.root, dry_run)
            });
        match project_codex {
            Ok(mcp) => report.project_codex_mcp.push(FleetProjectMcpRewrite {
                workspace: registration.root.clone(),
                path: mcp.path,
                changed: mcp.changed,
                error: None,
            }),
            Err(error) => report.project_codex_mcp.push(FleetProjectMcpRewrite {
                workspace: registration.root.clone(),
                path: project_codex_path,
                changed: false,
                error: Some(format!("{error:#}")),
            }),
        }
        // 0.10.1: leftovers of earlier versions, repaired in every registered workspace
        match repair_workspace_hygiene(config, &registration.root, dry_run) {
            Ok(repair) => report.hygiene.push(repair),
            Err(error) => report.workspace_warnings.push(FleetWorkspaceError {
                workspace: registration.root.clone(),
                error: format!("cannot repair workspace hygiene: {error:#}"),
            }),
        }
        if migrate_legacy_indexes {
            reconcile_legacy_index(config, &registration.root, dry_run, &mut report).await;
        }
    }
    report
}

/// 0.8.1: retire the registration of a workspace whose root directory was deleted.
///
/// Only the exact `workspaces/<repository>/<worktree>` directory named by the registration is
/// removed, and only when the root's parent still exists (so the root was deleted rather than
/// unmounted). The index inside it indexed a tree that no longer exists.
/// A git-backed root whose repository is gone and whose only remaining entry is HZR's own
/// `.grepai` link into this registration's index — what a temporary-directory cleaner leaves
/// behind. Without this the registration failed fleet reconciliation forever as an identity
/// mismatch, and `hzr doctor --reconcile-fleet --fix` could never finish clean. (0.11.4)
fn vacated_root(registration: &hzr_index::WorkspaceRegistration) -> bool {
    if !registration.git_backed {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(&registration.root) else {
        return false;
    };
    let mut managed_link = false;
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        if entry.file_name() != ".grepai" {
            return false;
        }
        match std::fs::read_link(entry.path()) {
            Ok(target) if target == registration.index_directory => managed_link = true,
            _ => return false,
        }
    }
    managed_link
}

/// Prune a [`vacated_root`] registration: its registry directory, then the dangling link.
/// The emptied root directory itself is left to whoever created it. (0.11.4)
fn reconcile_vacated_registration(
    config: &Config,
    registration: hzr_index::WorkspaceRegistration,
    dry_run: bool,
    report: &mut FleetReconcileReport,
) {
    let reason = format!(
        "repository at {} was removed; only HZR's index link remained",
        registration.root.display()
    );
    let link = registration.root.join(".grepai");
    prune_registration(config, registration, reason, Some(&link), dry_run, report);
}

/// Проверяет, содержит ли путь последовательные компоненты `Claude/scratch-workspaces`
/// без привязки к платформенному разделителю пути.
fn is_claude_scratch_components(path: &Path) -> bool {
    let normals: Vec<&std::ffi::OsStr> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(value) => Some(value),
            _ => None,
        })
        .collect();
    normals
        .windows(2)
        .any(|window| window[0] == "Claude" && window[1] == "scratch-workspaces")
}

fn reconcile_stale_registration(
    config: &Config,
    registration: hzr_index::WorkspaceRegistration,
    dry_run: bool,
    report: &mut FleetReconcileReport,
) {
    let parent_present = registration.root.parent().is_some_and(Path::is_dir);
    let root_exists = registration.root.exists();
    if !root_exists && hzr_index::is_ephemeral_temp_path(&registration.root) {
        // 0.13.0: удалённые временные каталоги (/private/var/folders, /tmp, scratch-workspaces)
        // не являются отмонтированными томами и должны очищаться при fleet reconciliation.
        let reason = format!(
            "ephemeral temporary root {} no longer exists",
            registration.root.display()
        );
        prune_registration(config, registration, reason, None, dry_run, report);
        return;
    }
    if !parent_present || root_exists {
        report.workspace_errors.push(FleetWorkspaceError {
            workspace: registration.root,
            error: if root_exists {
                "registered workspace root is not a directory".to_owned()
            } else {
                "registered workspace root is absent and so is its parent; retained in case the volume is unmounted".to_owned()
            },
        });
        return;
    }
    let reason = format!(
        "root directory {} was deleted while {} remains",
        registration.root.display(),
        registration
            .root
            .parent()
            .map_or_else(String::new, |parent| parent.display().to_string())
    );
    prune_registration(config, registration, reason, None, dry_run, report);
}

/// Remove a stale registration's registry directory and, when given, HZR's link that pointed
/// into it. Dry runs only report. (0.8.1; link removal 0.11.4)
fn prune_registration(
    config: &Config,
    registration: hzr_index::WorkspaceRegistration,
    reason: String,
    managed_link: Option<&Path>,
    dry_run: bool,
    report: &mut FleetReconcileReport,
) {
    let registry_directory = config
        .data_dir
        .join("workspaces")
        .join(&registration.repository_id)
        .join(&registration.worktree_id);
    if !registration
        .index_directory
        .starts_with(&registry_directory)
        || !registry_directory.is_dir()
    {
        report.stale_registrations.push(FleetStaleRegistration {
            workspace: registration.root,
            registry_directory,
            state: "failed",
            reason,
            error: Some("registration does not name its own registry directory".to_owned()),
        });
        return;
    }
    if dry_run {
        report.stale_registrations.push(FleetStaleRegistration {
            workspace: registration.root,
            registry_directory,
            state: "would_prune",
            reason,
            error: None,
        });
        return;
    }
    let removed = std::fs::remove_dir_all(&registry_directory)
        .and_then(|()| managed_link.map_or(Ok(()), std::fs::remove_file));
    let (state, error) = match removed {
        Ok(()) => ("pruned", None),
        Err(error) => ("failed", Some(error.to_string())),
    };
    report.stale_registrations.push(FleetStaleRegistration {
        workspace: registration.root,
        registry_directory,
        state,
        reason,
        error,
    });
}

async fn reconcile_legacy_index(
    config: &Config,
    workspace_root: &Path,
    dry_run: bool,
    report: &mut FleetReconcileReport,
) {
    let deadline = Deadlines::default().version;
    let discovered = match Workspace::discover_managed(
        workspace_root,
        Path::new("git"),
        &config.data_dir,
        deadline,
    )
    .await
    {
        Ok(discovered) => discovered,
        Err(error) => {
            report.workspace_errors.push(FleetWorkspaceError {
                workspace: workspace_root.to_path_buf(),
                error: format!("cannot inspect grepai placement: {error}"),
            });
            return;
        }
    };
    for path in &discovered.unreadable_index_paths {
        report.workspace_warnings.push(FleetWorkspaceError {
            workspace: workspace_root.to_path_buf(),
            error: format!(
                "index audit incomplete: permission denied at {}",
                path.display()
            ),
        });
    }
    let placement = match discovered.placement() {
        Ok(placement) => placement,
        Err(error) => {
            report.workspace_errors.push(FleetWorkspaceError {
                workspace: workspace_root.to_path_buf(),
                error: format!("cannot classify grepai placement: {error}"),
            });
            return;
        }
    };
    let source = match placement {
        IndexPlacement::LegacyProject { directory } => Some(directory),
        IndexPlacement::ManagedSymlink { .. } if discovered.duplicate_index_dirs.is_empty() => {
            return;
        }
        IndexPlacement::Missing { .. } if discovered.duplicate_index_dirs.is_empty() => return,
        _ => None,
    };
    let next_action = FleetNextAction {
        program: "hzr",
        arguments: vec![
            "doctor".to_owned(),
            "--fix".to_owned(),
            "--workspace".to_owned(),
            workspace_root.to_string_lossy().into_owned(),
            "--json".to_owned(),
        ],
    };
    if !discovered.duplicate_index_dirs.is_empty() {
        let migrate_root = source.is_some();
        let mut resolution_commands = Vec::new();
        for duplicate in &discovered.duplicate_index_dirs {
            for mode in ["--dry-run", "--force"] {
                resolution_commands.push(FleetNextAction {
                    program: "hzr",
                    arguments: vec![
                        "migrate".to_owned(),
                        "archive-index".to_owned(),
                        "--workspace".to_owned(),
                        workspace_root.to_string_lossy().into_owned(),
                        "--source".to_owned(),
                        duplicate.to_string_lossy().into_owned(),
                        mode.to_owned(),
                    ],
                });
            }
        }
        if migrate_root {
            resolution_commands.push(FleetNextAction {
                program: "hzr",
                arguments: vec![
                    "migrate".to_owned(),
                    "apply".to_owned(),
                    "--workspace".to_owned(),
                    workspace_root.to_string_lossy().into_owned(),
                ],
            });
        }
        report.legacy_indexes.push(FleetLegacyIndexAction {
            workspace: workspace_root.to_path_buf(),
            state: "blocked_duplicates",
            source,
            duplicate_paths: discovered.duplicate_index_dirs,
            changed: false,
            required_action: Some("archive_or_remove_confirmed_duplicates"),
            next_action: migrate_root.then_some(next_action),
            resolution_commands,
            outcome: None,
            error: Some(
                "duplicate .grepai directories are never deleted automatically; archive or remove each confirmed dormant duplicate, then run the reported command"
                    .to_owned(),
            ),
        });
        return;
    }
    let Some(source) = source else {
        report.legacy_indexes.push(FleetLegacyIndexAction {
            workspace: workspace_root.to_path_buf(),
            state: "conflicting_placement",
            source: None,
            duplicate_paths: Vec::new(),
            changed: false,
            required_action: Some("inspect_conflicting_placement"),
            next_action: Some(next_action),
            resolution_commands: Vec::new(),
            outcome: None,
            error: Some("grepai placement is neither managed, missing, nor a root legacy directory; inspect before mutation".to_owned()),
        });
        return;
    };
    let source_empty = match std::fs::read_dir(&source) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => {
            report.legacy_indexes.push(FleetLegacyIndexAction {
                workspace: workspace_root.to_path_buf(),
                state: "legacy_index_unreadable",
                source: Some(source),
                duplicate_paths: Vec::new(),
                changed: false,
                required_action: Some("repair_permissions_or_archive_legacy_index"),
                next_action: None,
                resolution_commands: Vec::new(),
                outcome: None,
                error: Some(error.to_string()),
            });
            return;
        }
    };
    let config_is_regular = std::fs::symlink_metadata(source.join("config.yaml"))
        .is_ok_and(|metadata| metadata.file_type().is_file());
    if !config_is_regular {
        report.legacy_indexes.push(FleetLegacyIndexAction {
            workspace: workspace_root.to_path_buf(),
            state: if source_empty {
                "empty_legacy_shell"
            } else {
                "incomplete_legacy_index"
            },
            source: Some(source),
            duplicate_paths: Vec::new(),
            changed: false,
            required_action: Some(if source_empty {
                "archive_or_remove_empty_legacy_shell"
            } else {
                "repair_or_archive_incomplete_legacy_index"
            }),
            next_action: None,
            resolution_commands: Vec::new(),
            outcome: None,
            error: Some(
                "root .grepai has no regular config.yaml and is not eligible for automatic migration"
                    .to_owned(),
            ),
        });
        return;
    }
    if dry_run {
        report.legacy_indexes.push(FleetLegacyIndexAction {
            workspace: workspace_root.to_path_buf(),
            state: "would_migrate",
            source: Some(source),
            duplicate_paths: Vec::new(),
            changed: false,
            required_action: Some("review_dry_run_then_apply"),
            next_action: Some(next_action),
            resolution_commands: Vec::new(),
            outcome: None,
            error: None,
        });
        return;
    }
    match migrate_legacy_index(workspace_root, Path::new("git"), &config.data_dir, deadline).await {
        Ok(outcome) => report.legacy_indexes.push(FleetLegacyIndexAction {
            workspace: workspace_root.to_path_buf(),
            state: "migrated",
            source: Some(source),
            duplicate_paths: Vec::new(),
            changed: true,
            required_action: None,
            next_action: None,
            resolution_commands: Vec::new(),
            outcome: Some(outcome),
            error: None,
        }),
        Err(error) => report.legacy_indexes.push(FleetLegacyIndexAction {
            workspace: workspace_root.to_path_buf(),
            state: "migration_failed",
            source: Some(source),
            duplicate_paths: Vec::new(),
            changed: false,
            required_action: Some("inspect_failure_then_retry_reported_command"),
            next_action: Some(next_action),
            resolution_commands: Vec::new(),
            outcome: None,
            error: Some(error.to_string()),
        }),
    }
}

fn fleet_instruction_health_checks(config: &Config, current_workspace: &Path) -> Vec<DoctorCheck> {
    let snapshot = registered_workspaces(&config.data_dir);
    let mut checks = Vec::new();
    let mut stale_paths = Vec::new();
    let mut conflict_count = 0_usize;
    for warning in snapshot.warnings {
        checks.push(check(
            "fleet_instruction_registry",
            CheckStatus::Warning,
            format!("{}: {}", warning.path.display(), warning.detail),
        ));
    }
    let mut waived_projects = Vec::new();
    for registration in snapshot.registrations {
        if registration.root == current_workspace {
            continue;
        }
        if !config
            .activation
            .allows(&registration.repository_id, &registration.worktree_id)
        {
            continue;
        }
        // A waiver is read once per project and reported, never inferred from the path.
        let exemptions = match fleet_exemption::load(&registration.root) {
            Ok(exemptions) => exemptions,
            Err(error) => {
                checks.push(check(
                    "fleet_instruction_exemption",
                    CheckStatus::Error,
                    format!("{error:#}; an unauditable waiver is not honoured"),
                ));
                fleet_exemption::FleetExemptions::default()
            }
        };
        let state = match activation::instruction_desired_state(
            &registration.root,
            config.activation.mode,
            config.instructions.scope,
        ) {
            Ok(state) => state,
            Err(error) => {
                checks.push(check(
                    "fleet_instruction_desired_state",
                    CheckStatus::Error,
                    format!("{}: {error:#}", registration.root.display()),
                ));
                continue;
            }
        };
        for target in state
            .desired
            .iter()
            .filter(|target| target.path.starts_with(&registration.root))
        {
            match activation::is_tracked_shared_instruction(&registration.root, target) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => checks.push(check(
                    "fleet_instruction_tracking",
                    CheckStatus::Warning,
                    format!("{}: {error:#}", target.path.display()),
                )),
            }
            let surface = target.surface;
            let path = target.path.clone();
            let audit = match bounded_instruction_audit(surface, &path) {
                Ok(audit) => audit,
                Err(error) => {
                    checks.push(check(
                        format!("fleet_{}_instructions", surface.as_str()),
                        CheckStatus::Warning,
                        format!("{}: {error}", path.display()),
                    ));
                    continue;
                }
            };
            if !audit.installed && audit.conflicting_mandates.is_empty() {
                continue;
            }
            // A declared waiver removes only the rules it names. Anything left is still a
            // finding, so a policy file cannot broaden itself into a blanket opt-out.
            let unwaived: Vec<&String> = audit
                .conflicting_mandates
                .iter()
                .filter(|conflict| !exemptions.covers(conflict))
                .collect();
            if unwaived.is_empty() {
                if !audit.conflicting_mandates.is_empty() {
                    waived_projects.push(format!(
                        "{} ({} directive(s); {})",
                        path.display(),
                        audit.conflicting_mandates.len(),
                        exemptions.summary()
                    ));
                }
                // A waiver covers directives, never the managed block itself: a stale or
                // unreadable contract stays a finding even in an exempt project.
                if !audit.installed || !audit.current || !audit.contract_readable {
                    stale_paths.push(path);
                }
                continue;
            }
            conflict_count = conflict_count.saturating_add(1);
            if conflict_count > 32 {
                continue;
            }
            let mut finding = instruction_health_check(
                &format!("fleet_{}_instructions", surface.as_str()),
                surface,
                &path,
            );
            if finding.status != CheckStatus::Pass {
                finding.detail.push_str(&format!(
                    "; the managed block can be refreshed with `cd {} && hzr init --if-needed`; manually apply each listed line remediation because direct user-authored conflict lines are never auto-rewritten",
                    registration.root.display()
                ));
            }
            checks.push(finding);
        }
        for target in state
            .obsolete
            .iter()
            .filter(|target| target.path.starts_with(&registration.root))
        {
            match activation::is_tracked_shared_instruction(&registration.root, target) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => checks.push(check(
                    "fleet_instruction_tracking",
                    CheckStatus::Warning,
                    format!("{}: {error:#}", target.path.display()),
                )),
            }
            match bounded_instruction_audit(target.surface, &target.path) {
                Ok(audit) if audit.installed => stale_paths.push(target.path.clone()),
                Ok(_) => {}
                Err(error) => checks.push(check(
                    format!("fleet_obsolete_{}_instructions", target.surface.as_str()),
                    CheckStatus::Warning,
                    format!("{}: {error}", target.path.display()),
                )),
            }
        }
    }
    if !stale_paths.is_empty() {
        stale_paths.sort();
        let examples = stale_paths
            .iter()
            .take(8)
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        checks.push(check(
            "fleet_stale_managed_contracts",
            CheckStatus::Error,
            format!(
                "{} registered instruction files have a stale/unreadable managed block; examples: {}; refresh them all with `hzr doctor --reconcile-fleet` (add `--dry-run` to see the exact files first), or reconcile one owning workspace with `hzr init --if-needed` ({} more not expanded)",
                stale_paths.len(),
                examples,
                stale_paths.len().saturating_sub(8)
            ),
        ));
    }
    if !waived_projects.is_empty() {
        waived_projects.sort();
        checks.push(check(
            "fleet_instruction_exemptions",
            CheckStatus::Warning,
            format!(
                "{} instruction file(s) keep a direct engine directive under a declared `{}` waiver, so they are reported rather than silently passed: {}",
                waived_projects.len(),
                fleet_exemption::POLICY_RELATIVE_PATH,
                waived_projects.join("; ")
            ),
        ));
    }
    if conflict_count > 32 {
        checks.push(check(
            "fleet_instruction_conflicts_truncated",
            CheckStatus::Error,
            format!(
                "{} additional registered instruction files contain direct engine/native mandates; output is capped at 32 detailed files",
                conflict_count - 32
            ),
        ));
    }
    if checks.is_empty() {
        checks.push(check(
            "fleet_instructions",
            CheckStatus::Pass,
            "registered workspace instruction files have no stale managed block or direct engine mandate",
        ));
    }
    checks
}

pub async fn doctor(config_path: &Path, config: &Config, workspace: &Path) -> DoctorReport {
    // One pass, one Git-probe budget: a wedged project reports and the walk continues.
    activation::reset_git_probe_budget();
    let mut checks = Vec::new();
    let mut client_workspace_bindings = Vec::new();
    let adoption_status =
        adoption::default_settings_path().and_then(|path| adoption::status(&path));
    checks.push(install_transaction_check(config_path, config, workspace));
    match &adoption_status {
        Ok(status) => checks.push(hook_ownership_check(status.clone())),
        Err(error) => checks.push(check(
            "hook_ownership",
            CheckStatus::Warning,
            error.to_string(),
        )),
    }
    match &adoption_status {
        Ok(status) => checks.push(match status.native_tool_mode {
            Some(mode) => check(
                "native_tool_mode",
                CheckStatus::Pass,
                format!("{}: native arguments preserved; observation only, no optimization denial or savings credit", mode.as_str()),
            ),
            None => check(
                "native_tool_mode",
                CheckStatus::Warning,
                "native tool policy is not installed; run `hzr install --force`",
            ),
        }),
        Err(error) => checks.push(check(
            "native_tool_mode",
            CheckStatus::Warning,
            error.to_string(),
        )),
    }
    checks.push(fidelity_allowance_check());
    checks.push(fidelity_durability_check(config));
    checks.push(host_permission_grant_propagation_check(config));
    checks.push(billing_pricing_check(config));
    if let Ok(status) = &adoption_status {
        if status.external_icm_entries > 0 {
            // A direct `icm hook` writes to a store HZR does not supervise: that is a
            // second durable memory layer, which §6.5 gives HZR sole ownership of.
            checks.push(check(
                "external_icm_hooks",
                CheckStatus::Error,
                format!(
                    "{} external ICM hook(s) bypass HZR memory ownership; run `hzr install` \
                     (or `--keep-external-icm` to accept the duplicate deliberately)",
                    status.external_icm_entries
                ),
            ));
        }
    }
    // `hzr` must be reachable by name: hooks and the CLAUDE.md contract both call it.
    match prefix::default_prefix() {
        Ok(prefix_dir) => {
            let installed = prefix_dir.join("hzr").exists();
            let on_path = prefix::is_on_path(&prefix_dir);
            checks.push(match (installed, on_path) {
                (true, true) => check(
                    "hzr_on_path",
                    CheckStatus::Pass,
                    format!("{}", prefix_dir.join("hzr").display()),
                ),
                (true, false) => check(
                    "hzr_on_path",
                    CheckStatus::Error,
                    format!(
                        "{} is not on PATH; add it to the shell profile",
                        prefix_dir.display()
                    ),
                ),
                (false, _) => check(
                    "hzr_on_path",
                    CheckStatus::Error,
                    format!(
                        "no durable `hzr` in {}; run `hzr install --prefix {}`",
                        prefix_dir.display(),
                        prefix_dir.display()
                    ),
                ),
            });
        }
        Err(error) => checks.push(check("hzr_on_path", CheckStatus::Warning, error)),
    }
    // Agent instructions are what make an agent *prefer* hzr; hooks alone only
    // rewrite Bash. All-project activation uses the two global surfaces. Selected
    // activation uses workspace-local surfaces so disabled projects stay untouched.
    let workspace_enabled = activation::is_enabled(config, workspace)
        .await
        .unwrap_or(false);
    let audits_workspace_instructions = config.activation.mode == hzr_core::ActivationMode::All
        || (config.activation.mode == hzr_core::ActivationMode::Selected && workspace_enabled);
    let workspace_exemptions = if audits_workspace_instructions {
        match fleet_exemption::load(workspace) {
            Ok(exemptions) => exemptions,
            Err(error) => {
                checks.push(check(
                    "workspace_instruction_exemption",
                    CheckStatus::Error,
                    format!("{error:#}; an unauditable waiver is not honoured"),
                ));
                fleet_exemption::FleetExemptions::default()
            }
        }
    } else {
        fleet_exemption::FleetExemptions::default()
    };
    if config.activation.mode == hzr_core::ActivationMode::Selected && !workspace_enabled {
        checks.push(check(
            "workspace_instructions",
            CheckStatus::Pass,
            "workspace is disabled; no local HZR contract is required",
        ));
    } else {
        match activation::instruction_desired_state(
            workspace,
            config.activation.mode,
            config.instructions.scope,
        ) {
            Ok(state) => {
                for target in &state.desired {
                    let name = match (target.location, target.surface) {
                        (
                            activation::InstructionLocation::UserGlobal,
                            instructions::Surface::Claude,
                        ) => "claude_instructions",
                        (
                            activation::InstructionLocation::UserGlobal,
                            instructions::Surface::Codex,
                        ) => "codex_instructions",
                        (_, instructions::Surface::Claude) => "workspace_claude_instructions",
                        (_, instructions::Surface::Codex) => "workspace_codex_instructions",
                    };
                    let finding = if target.location == activation::InstructionLocation::UserGlobal
                    {
                        instruction_health_check(name, target.surface, &target.path)
                    } else {
                        workspace_instruction_health_check(
                            name,
                            target.surface,
                            &target.path,
                            &workspace_exemptions,
                        )
                    };
                    checks.push(finding);
                }
                for target in &state.obsolete {
                    match activation::is_tracked_shared_instruction(workspace, target) {
                        Ok(true) => {
                            checks.push(check(
                                format!("tracked_{}_instructions", target.surface.as_str()),
                                CheckStatus::Pass,
                                format!(
                                    "preserved repository-owned HZR block in {}",
                                    target.path.display()
                                ),
                            ));
                            continue;
                        }
                        Ok(false) => {}
                        Err(error) => {
                            checks.push(check(
                                format!("tracked_{}_instructions", target.surface.as_str()),
                                CheckStatus::Warning,
                                format!("{error:#}"),
                            ));
                            continue;
                        }
                    }
                    match bounded_instruction_audit(target.surface, &target.path) {
                        Ok(audit) if audit.installed => checks.push(check(
                            format!("obsolete_{}_instructions", target.surface.as_str()),
                            CheckStatus::Error,
                            format!(
                                "obsolete opposite-scope HZR block remains in {}; rerun `hzr init --force`",
                                target.path.display()
                            ),
                        )),
                        Ok(_) => {}
                        Err(error) => checks.push(check(
                            format!("obsolete_{}_instructions", target.surface.as_str()),
                            CheckStatus::Warning,
                            error,
                        )),
                    }
                }
                match activation::reconcile_local_instruction_excludes(workspace, &state, true) {
                    Ok(exclude) if exclude.changed => checks.push(check(
                        "local_instruction_exclude",
                        CheckStatus::Error,
                        "local instruction exclude is stale; rerun `hzr init --force`",
                    )),
                    Ok(_) => checks.push(check(
                        "local_instruction_exclude",
                        CheckStatus::Pass,
                        "local instruction exclude matches desired scope",
                    )),
                    Err(error) => checks.push(check(
                        "local_instruction_exclude",
                        CheckStatus::Warning,
                        error,
                    )),
                }
            }
            Err(error) => checks.push(check(
                "instruction_desired_state",
                CheckStatus::Error,
                error,
            )),
        }
    }
    checks.extend(fleet_instruction_health_checks(config, workspace));
    // Direct client ICM registration is a second memory writer regardless of what the
    // instruction files say, so it is audited separately from the text.
    match client_config::direct_icm_registrations(workspace) {
        Ok(found) if found.is_empty() => checks.push(check(
            "client_mcp_ownership",
            CheckStatus::Pass,
            "no direct ICM registration in client MCP configs",
        )),
        Ok(found) => checks.push(check(
            "client_mcp_ownership",
            CheckStatus::Error,
            direct_icm_registration_detail(&found),
        )),
        Err(error) => checks.push(check("client_mcp_ownership", CheckStatus::Warning, error)),
    }
    // Ownership is not enough: a server HZR owns can still be bound to a directory that is
    // not the project, which is invisible until a recall comes back empty. Claude Code is
    // audited but never written by install, so a missing HZR MCP there is its own check —
    // otherwise hooks can look healthy while `hzr mcp status` shows registered=false.
    match client_config::status_all() {
        Ok(mut statuses) => {
            let project_codex_path = client_config::project_codex_path(workspace);
            match client_config::project_codex_status(workspace) {
                Ok(project_codex) if project_codex.registered => {
                    // Trusted project configuration has precedence over the user-global Codex
                    // registration. Audit the effective pin instead of reporting a stale global
                    // fallback that Codex will not launch in this workspace.
                    statuses =
                        effective_workspace_mcp_statuses(statuses, Some(project_codex), None);
                }
                Ok(_) => {}
                Err(error) => checks.push(check(
                    "project_codex_mcp",
                    CheckStatus::Error,
                    format!(
                        "invalid project Codex MCP {}: {error}",
                        project_codex_path.display()
                    ),
                )),
            }
            // Claude Code stores its per-project servers inside the same user config. The
            // project scope wins for this workspace; the user-global entry is only a fallback.
            match client_config::claude_code_workspace_status(workspace) {
                Ok(project_claude_code) => {
                    if !project_claude_code.linked_local_workspaces.is_empty() {
                        checks.push(linked_claude_code_worktree_check(
                            workspace,
                            &project_claude_code.linked_local_workspaces,
                            project_claude_code.effective.as_ref(),
                        ));
                    }
                    statuses = effective_workspace_mcp_statuses(
                        statuses,
                        None,
                        project_claude_code.effective,
                    );
                }
                Err(error) => checks.push(check(
                    "project_claude_code_mcp",
                    CheckStatus::Error,
                    format!("invalid project Claude Code MCP scope: {error}"),
                )),
            }
            client_workspace_bindings = statuses
                .iter()
                .map(|status| client_config::evaluate_workspace_binding(status, workspace))
                .collect();
            checks.push(workspace_binding_check(&statuses, workspace));
            checks.push(claude_code_mcp_check(&statuses));
        }
        Err(error) => {
            checks.push(check("client_mcp_workspace", CheckStatus::Warning, &error));
            checks.push(check("claude_code_mcp", CheckStatus::Warning, error));
        }
    }
    let codec_instruction_surfaces =
        audited_codec_instruction_surfaces(config.activation.mode, workspace_enabled, workspace);
    let response_codec_coverage = response_codec_coverage(
        &client_workspace_bindings,
        codec_instruction_surfaces,
        workspace,
    );
    for coverage in &response_codec_coverage {
        checks.push(check(
            format!("{}_global_codec", coverage.client.replace('-', "_")),
            CheckStatus::Warning,
            format!(
                "{}: global response replacement confirmed={} global response token credit={}; {}",
                match coverage.state {
                    ResponseCodecCoverageState::Applied => "applied",
                    ResponseCodecCoverageState::ShadowMeasured => "shadow-measured",
                    ResponseCodecCoverageState::Instructed => "instructed, not intercepted",
                    ResponseCodecCoverageState::Unavailable => "unavailable",
                },
                coverage.global_response_replacement_confirmed,
                coverage.global_response_token_credit_eligible,
                coverage.action
            ),
        ));
    }
    // Report only. Stopping foreign processes stays an explicit user decision (§11).
    // 0.8.1: orphaned HZR launches (installation removed, parent gone) are the one exception:
    // they are reported separately and `hzr doctor --fix` stops them.
    match foreign::scan(&config.data_dir) {
        Ok(report) => {
            if report.unmanaged_active_total() > 0 {
                let detail = foreign::ForeignReport::engine_summary(&report.unmanaged_by_engine);
                checks.push(check(
                    "foreign_engine_processes",
                    CheckStatus::Error,
                    format!(
                        "{} unmanaged engine process(es) ({detail}) duplicate HZR ownership; \
                         run doctor --fix for verified OpenCode registrations; inspect client_mcp_ownership for other launching configs; unrelated external processes are never stopped",
                        report.unmanaged_active_total()
                    ),
                ));
            } else {
                checks.push(check(
                    "foreign_engine_processes",
                    CheckStatus::Pass,
                    "none detected",
                ));
            }
            if report.orphaned_total() > 0 {
                let detail = foreign::ForeignReport::engine_summary(&report.orphaned_by_engine);
                checks.push(check(
                    "orphaned_engine_processes",
                    CheckStatus::Warning,
                    format!(
                        "{} orphaned HZR-launched engine process(es) ({detail}) outlived a removed installation; run `hzr doctor --fix` to stop them",
                        report.orphaned_total()
                    ),
                ));
            } else {
                checks.push(check(
                    "orphaned_engine_processes",
                    CheckStatus::Pass,
                    "none detected",
                ));
            }
            if report.unmanaged_wrapper_total() > 0 {
                let detail = report
                    .unmanaged_wrappers_by_engine
                    .iter()
                    .map(|(engine, count)| format!("{engine}={count}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                checks.push(check(
                    "foreign_engine_wrappers",
                    CheckStatus::Warning,
                    format!(
                        "{} client wrapper(s) still mention direct engines ({detail}); restart clients after config migration",
                        report.unmanaged_wrapper_total()
                    ),
                ));
            } else {
                checks.push(check(
                    "foreign_engine_wrappers",
                    CheckStatus::Pass,
                    "none detected",
                ));
            }
        }
        Err(error) => {
            checks.push(check(
                "foreign_engine_processes",
                CheckStatus::Warning,
                &error,
            ));
            checks.push(check(
                "orphaned_engine_processes",
                CheckStatus::Warning,
                &error,
            )); // 0.8.1
            checks.push(check(
                "foreign_engine_wrappers",
                CheckStatus::Warning,
                error,
            ));
        }
    }
    // 0.8.1: the post-upgrade reference-state reconciliation must have run for this version.
    checks.push(crate::post_upgrade::reference_state_check(config));
    // 0.9.8: stale open daemon-unreachable gaps (hook/rewrite/cli/mcp) are repairable without
    // waiting for the exact session that opened them to reappear; `hzr doctor --fix` closes them.
    let open_daemon_unreachable = hzr_core::AccountingCoverageStore::new(&config.data_dir)
        .open_daemon_unreachable_intervals()
        .unwrap_or(0);
    // 0.9.10: stale fork-producer registrations (no receipt within the pending grace) are
    // repairable the same way, so a transient gap does not linger until the day-long abandon TTL.
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .max(1);
    let open_stale_fork = hzr_core::AccountingCoverageStore::new(&config.data_dir)
        .open_stale_fork_producer_intervals(
            now_unix.saturating_sub(hzr_core::FORK_PRODUCER_PENDING_GRACE_SECS),
        )
        .unwrap_or(0);
    match hook_runner::degraded_rewrite_coverage(config) {
        // 0.8.1: readiness describes the current state. Journals still waiting for the daemon
        // and open gaps degrade accounting; closed intervals are history and stay visible in
        // the detail line (and in `hzr stats`) instead of degrading readiness forever. The
        // previous logic summed lifetime per-surface totals, so one past gap kept
        // `undrained_receipts` red permanently.
        Ok(coverage) if coverage.undrained_receipts > 0 => {
            checks.push(check(
                "undrained_receipts",
                CheckStatus::Warning,
                format!(
                    "{} fork receipt operation(s) await daemon drain",
                    coverage.undrained_receipts
                ),
            ));
            checks.push(check(
                "degraded_rewrites",
                CheckStatus::Warning,
                format!(
                    "{} operation(s) are not in the ledger",
                    coverage.unreconciled_rewrites
                ),
            ));
        }
        Ok(coverage) if open_daemon_unreachable > 0 => checks.push(check(
            "degraded_rewrites",
            CheckStatus::Warning,
            format!(
                "{} open gap interval(s) are stale daemon-unreachable gaps (hook/rewrite/cli/mcp); run `hzr doctor --fix` to reconcile them",
                open_daemon_unreachable
            ),
        )),
        Ok(coverage) if open_stale_fork > 0 => checks.push(check(
            "degraded_rewrites",
            CheckStatus::Warning,
            format!(
                "{} open gap interval(s) are stale fork-producer registrations (no receipt within the pending grace); run `hzr doctor --fix` to reconcile them",
                open_stale_fork
            ),
        )),
        Ok(coverage) if coverage.unreconciled_rewrites > 0 => checks.push(check(
            "degraded_rewrites",
            CheckStatus::Warning,
            format!(
                "{} operation(s) are not in the ledger yet ({} open gap interval(s)); the next managed rewrite or receipt drain reconciles them",
                coverage.unreconciled_rewrites, coverage.open_intervals
            ),
        )),
        Ok(coverage) if coverage.lifetime_rewrites == 0 => checks.push(check(
            "degraded_rewrites",
            CheckStatus::Pass,
            "none recorded",
        )),
        Ok(coverage) => checks.push(check(
            "degraded_rewrites",
            CheckStatus::Pass,
            format!(
                "live accounting complete; {} historical gap operation(s) across {} closed interval(s) remain recorded",
                coverage.lifetime_rewrites, coverage.closed_intervals
            ),
        )),
        Err(error) => checks.push(check("degraded_rewrites", CheckStatus::Warning, error)),
    }
    let global_binary_exists = prefix::default_prefix()
        .map(|directory| directory.join("hzr").exists())
        .unwrap_or(false);
    match service::execute(ServiceCommand::Status) {
        Ok(report) if report.active && !report.binary.to_string_lossy().contains("/versions/") => {
            checks.push(check(
                "daemon_service",
                CheckStatus::Pass,
                format!(
                    "{:?} owns {} through {}",
                    report.manager,
                    report.binary.display(),
                    report.definition.display()
                ),
            ));
        }
        Ok(report) => checks.push(check(
            "daemon_service",
            if global_binary_exists {
                CheckStatus::Error
            } else {
                CheckStatus::Warning
            },
            format!(
                "{:?} service is inactive or not stable (binary {}); run `hzr daemon service install`",
                report.manager,
                report.binary.display()
            ),
        )),
        Err(error) => checks.push(check(
            "daemon_service",
            if global_binary_exists {
                CheckStatus::Error
            } else {
                CheckStatus::Warning
            },
            error,
        )),
    }
    checks.push(if config_path.is_file() {
        check("config", CheckStatus::Pass, config_path.display())
    } else {
        check(
            "config",
            CheckStatus::Warning,
            format!("{} is absent; defaults are active", config_path.display()),
        )
    });
    checks.push(if config.data_dir.is_dir() {
        check("data_root", CheckStatus::Pass, config.data_dir.display())
    } else {
        check(
            "data_root",
            CheckStatus::Warning,
            format!("{} is absent; run `hzr init`", config.data_dir.display()),
        )
    });

    match locked_engines() {
        Ok(manifest) => {
            checks.push(check(
                "engine_lock",
                CheckStatus::Pass,
                format!("{} pinned components", manifest.engine.len()),
            ));
            for pin in manifest.engine.iter().filter(|pin| {
                // Source-only components are excluded; bundled runtimes are required
                // even when their integration has not been enabled.
                !pin.binary.is_empty() && pin.name != "caveman-code" && pin.runtime != Some(false)
            }) {
                checks.push(
                    inspect_engine(
                        &pin.name,
                        &pin.version,
                        &config.engines.binary(&pin.binary),
                        config.engines.strict_versions,
                    )
                    .await,
                );
            }
        }
        Err(error) => checks.push(check("engine_lock", CheckStatus::Error, error)),
    }
    checks.extend(attest_active_bundle(config));
    checks.push(optional_agent_component(config));

    let integration = integration_layout(config);
    let node = std::env::var_os("HZR_NODE")
        .map(PathBuf::from)
        .unwrap_or_else(|| config.engines.binary("node"));
    match preflight(&node, &integration).await {
        Ok(report) => checks.push(check(
            "caveman_code",
            CheckStatus::Pass,
            format!(
                "Node {}; caveman-code {} ({})",
                report.node_version,
                report.runtime.version,
                report.runtime.installed_package.display()
            ),
        )),
        Err(error) => {
            let remediation = caveman_remediation(&error);
            checks.push(check(
                "caveman_code",
                strict_status(config),
                format!("{error}; {remediation}"),
            ));
        }
    }
    checks.push(delegation_check(config));
    checks.push(delegation_instructions_check(workspace));

    let deadlines = Deadlines::default();
    match Workspace::discover_managed(
        workspace,
        Path::new("git"),
        &config.data_dir,
        deadlines.version,
    )
    .await
    {
        Ok(discovered) => {
            match discovered.placement() {
                Ok(IndexPlacement::ManagedSymlink { link, target }) => checks.push(check(
                    "grepai_ownership",
                    CheckStatus::Pass,
                    format!("{} -> {}", link.display(), target.display()),
                )),
                Ok(IndexPlacement::Missing {
                    intended_directory, ..
                }) => checks.push(check(
                    "grepai_ownership",
                    CheckStatus::Pass,
                    format!(
                        "uninitialized; canonical target is {}",
                        intended_directory.display()
                    ),
                )),
                Ok(IndexPlacement::LegacyProject { directory }) => checks.push(check(
                    "grepai_ownership",
                    CheckStatus::Warning,
                    format!("legacy project index at {}", directory.display()),
                )),
                Ok(placement) => checks.push(check(
                    "grepai_ownership",
                    CheckStatus::Error,
                    format!("conflicting placement: {placement:?}"),
                )),
                Err(error) => checks.push(check("grepai_ownership", CheckStatus::Error, error)),
            }
            for path in &discovered.unreadable_index_paths {
                checks.push(check(
                    "grepai_scan",
                    CheckStatus::Warning,
                    format!(
                        "index audit incomplete: permission denied at {}",
                        path.display()
                    ),
                ));
            }
            let duplicate_detail = discovered
                .duplicate_index_dirs
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            checks.push(if discovered.duplicate_index_dirs.is_empty() {
                check(
                    "grepai_duplicates",
                    CheckStatus::Pass,
                    "none found in readable scan scope",
                )
            } else if matches!(
                discovered.require_single_index(),
                Err(hzr_index::IndexError::DuplicateIndexes { .. })
            ) {
                check("grepai_duplicates", CheckStatus::Error, duplicate_detail)
            } else {
                check("grepai_duplicates", CheckStatus::Warning, duplicate_detail)
            });
            // Ownership alone does not mean semantic search works: cold/missing artifacts
            // only showed up in context-plan warnings before this probe existed.
            match index_status_snapshot(&discovered) {
                Ok(status) => checks.push(index_readiness_check(&status)),
                Err(error) => checks.push(check("index_readiness", CheckStatus::Warning, error)),
            }
            // 0.10.0: a complete index is not a working semantic search. Without the embedding
            // provider every `hzr search` quietly fell back to lexical ripgrep while doctor
            // reported semantic readiness from configuration alone.
            if let Some(embedder) = read_embedder_config(&workspace.join(".grepai/config.yaml")) {
                checks.push(embedding_provider_check(&embedder).await);
            }
            // 0.11.2: the repository root, not the directory doctor ran in; from a subdirectory
            // neither `.grepai` nor `.git` was found and the check passed vacuously.
            checks.push(workspace_hygiene_check(config, &discovered.identity.root));
        }
        Err(error) => checks.push(check("grepai_ownership", CheckStatus::Error, error)),
    }

    let token_path = config.data_dir.join("runtime/hzrd.token");
    if token_path.exists() {
        match DaemonClient::from_config(config) {
            Ok(client) => match client.health().await {
                Ok(health) => {
                    let compatible = health.protocol_version == PROTOCOL_VERSION
                        && health.hzr_version == env!("CARGO_PKG_VERSION");
                    checks.push(check(
                        "daemon_process",
                        if compatible {
                            CheckStatus::Pass
                        } else {
                            CheckStatus::Error
                        },
                        "authenticated daemon response; version/protocol compatibility checked",
                    ));
                    checks.push(
                        match health.engines.iter().find(|engine| engine.name == "icm") {
                            Some(engine) => check(
                                "memory_runtime",
                                if engine.state == EngineState::Ready {
                                    CheckStatus::Pass
                                } else {
                                    CheckStatus::Warning
                                },
                                // 0.10.0: name the retrieval mode, not just the state
                                match engine.detail.as_deref() {
                                    Some(detail) => format!("{:?}: {detail}", engine.state),
                                    None => format!("memory engine state {:?}", engine.state),
                                },
                            ),
                            None => check(
                                "memory_runtime",
                                CheckStatus::Warning,
                                "memory engine readiness was not reported",
                            ),
                        },
                    );
                    let fts_only = health.engines.iter().any(|engine| {
                        engine.name == "icm"
                            && engine.state == EngineState::Degraded
                            && engine.detail.as_deref().is_some_and(|detail| {
                                detail.contains("FTS-only mode; embeddings are disabled")
                            })
                    });
                    let unexpected_degraded = health.engines.iter().any(|engine| {
                        engine.state == EngineState::Degraded
                            && !(engine.name == "icm"
                                && engine.detail.as_deref().is_some_and(|detail| {
                                    detail.contains("FTS-only mode; embeddings are disabled")
                                }))
                    });
                    let status = if !compatible || unexpected_degraded {
                        CheckStatus::Error
                    } else if fts_only {
                        CheckStatus::Warning
                    } else {
                        CheckStatus::Pass
                    };
                    checks.push(check(
                        "daemon",
                        status,
                        format!(
                            "HZR {}, protocol {}, state {:?}{}",
                            health.hzr_version,
                            health.protocol_version,
                            health.state,
                            degraded_engines_detail(&health.engines) // 0.11.4
                        ),
                    ));
                    match client.semantic_readiness(workspace).await {
                        Ok(readiness) if readiness.ready => checks.push(check(
                            "semantic_runtime",
                            CheckStatus::Pass,
                            readiness.detail,
                        )),
                        Ok(readiness) => checks.push(check(
                            "semantic_runtime",
                            CheckStatus::Error,
                            readiness.detail,
                        )),
                        Err(error) => checks.push(check(
                            "semantic_runtime",
                            CheckStatus::Error,
                            format!(
                                "semantic-search runtime probe failed: {error}; run `hzr doctor --fix` after updating HZR"
                            ),
                        )),
                    }
                }
                Err(error) => checks.push(check("daemon", CheckStatus::Warning, error)),
            },
            Err(error) => checks.push(check("daemon_token", CheckStatus::Error, error)),
        }
    } else {
        checks.push(check(
            "daemon",
            CheckStatus::Warning,
            "not initialized; run `hzr daemon serve`",
        ));
    }

    let healthy = checks
        .iter()
        .all(|check| check.status != CheckStatus::Error);
    DoctorReport {
        hzr_version: env!("CARGO_PKG_VERSION").into(),
        config_path: config_path.to_path_buf(),
        data_dir: config.data_dir.clone(),
        workspace: workspace.to_path_buf(),
        healthy,
        readiness: ReadinessReport::from_checks(&checks, &response_codec_coverage),
        checks,
        client_workspace_bindings,
        response_codec_coverage,
        repair: None,
        fidelity_reconcile: None,
        fleet_reconcile: None,
        orphan_cleanup: None, // 0.8.1
        client_ownership_repair: None,
        accounting_gap_repair: None, // 0.9.8
        failed_watcher_repair: None, // 0.11.4
    }
}

fn effective_workspace_mcp_statuses(
    mut global: Vec<client_config::ClientMcpStatus>,
    project_codex: Option<client_config::ClientMcpStatus>,
    project_claude_code: Option<client_config::ClientMcpStatus>,
) -> Vec<client_config::ClientMcpStatus> {
    if let Some(project_codex) = project_codex.filter(|status| status.registered) {
        global.retain(|status| status.client != client_config::Client::Codex);
        global.push(project_codex);
    }
    if let Some(project_claude_code) = project_claude_code.filter(|status| status.registered) {
        global.retain(|status| status.client != client_config::Client::ClaudeCode);
        global.push(project_claude_code);
    }
    global
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct CodecInstructionSurfaces {
    workspace_active: bool,
    claude: bool,
    codex: bool,
}

fn audited_codec_instruction_surfaces(
    mode: hzr_core::ActivationMode,
    workspace_enabled: bool,
    workspace: &Path,
) -> CodecInstructionSurfaces {
    let workspace_active = mode == hzr_core::ActivationMode::All || workspace_enabled;
    if !workspace_active {
        return CodecInstructionSurfaces {
            workspace_active,
            claude: false,
            codex: false,
        };
    }
    let healthy = |surface| {
        let local = match surface {
            instructions::Surface::Claude => workspace.join("CLAUDE.md"),
            instructions::Surface::Codex => workspace.join("AGENTS.md"),
        };
        bounded_instruction_audit(surface, &local).is_ok_and(|audit| audit.healthy())
            || (mode == hzr_core::ActivationMode::All
                && surface
                    .default_path()
                    .ok()
                    .and_then(|path| bounded_instruction_audit(surface, &path).ok())
                    .is_some_and(|audit| audit.healthy()))
    };
    CodecInstructionSurfaces {
        workspace_active,
        claude: healthy(instructions::Surface::Claude),
        codex: healthy(instructions::Surface::Codex),
    }
}

fn response_codec_coverage(
    bindings: &[client_config::ClientWorkspaceBinding],
    instructions: CodecInstructionSurfaces,
    workspace: &Path,
) -> Vec<ResponseCodecCoverage> {
    let desktop_available = bindings.iter().any(|binding| {
        binding.client == client_config::Client::ClaudeDesktop
            && binding.availability == client_config::WorkspaceAvailability::Available
    });
    let instructed = |client: &str, active: bool, mechanism: &str| ResponseCodecCoverage {
        client: client.into(),
        state: if active {
            ResponseCodecCoverageState::Instructed
        } else {
            ResponseCodecCoverageState::Unavailable
        },
        mechanism: if active {
            mechanism.into()
        } else if instructions.workspace_active {
            "missing_or_stale_managed_instruction".into()
        } else {
            "workspace_activation_disabled".into()
        },
        global_response_replacement_confirmed: false,
        global_response_token_credit_eligible: false,
        action: if active {
            // 0.10.0: matches the managed policy — concise generation, codec only on request
            "write concisely; call `hzr_codec` only on explicit request or with `profile: \"shadow\"`; coverage stays instructed-only".into()
        } else if instructions.workspace_active {
            format!(
                "run `hzr doctor --workspace {}` and `hzr init` from that workspace before claiming instructed codec coverage",
                workspace.display()
            )
        } else {
            format!(
                "enable {} with `hzr enable --workspace {}` and run `hzr init`; until then codec coverage is unavailable",
                workspace.display(),
                workspace.display()
            )
        },
    };
    vec![
        instructed(
            "claude-code",
            instructions.claude,
            "audited_managed_instruction",
        ),
        instructed("codex", instructions.codex, "audited_managed_instruction"),
        ResponseCodecCoverage {
            client: "claude-desktop".into(),
            state: if desktop_available {
                ResponseCodecCoverageState::Instructed
            } else {
                ResponseCodecCoverageState::Unavailable
            },
            mechanism: if desktop_available {
                "selected_workspace_mcp_tool".into()
            } else {
                "none_for_this_workspace".into()
            },
            global_response_replacement_confirmed: false,
            global_response_token_credit_eligible: false,
            action: if desktop_available {
                "call `hzr_codec` and use the returned content; global final-response replacement remains unavailable".into()
            } else {
                "select this workspace in Claude Desktop before using `hzr_codec`, or use the workspace-pinned HZR CLI".into()
            },
        },
    ]
}

fn linked_claude_code_worktree_check(
    workspace: &Path,
    linked: &[PathBuf],
    effective: Option<&client_config::ClientMcpStatus>,
) -> DoctorCheck {
    let linked = linked
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if effective.is_some_and(|status| {
        status.registration_scope == client_config::RegistrationScope::Project
            && client_config::evaluate_workspace_binding(status, workspace).availability
                == client_config::WorkspaceAvailability::Available
    }) {
        return check(
            "claude_code_linked_worktrees",
            CheckStatus::Pass,
            format!(
                "linked local identities detected ({linked}); this worktree uses its own `.mcp.json` project scope and does not overwrite them"
            ),
        );
    }
    check(
        "claude_code_linked_worktrees",
        CheckStatus::Warning,
        format!(
            "linked worktrees share Claude Code local identity ({linked}); do not retarget the shared local entry for {}. Add a worktree-safe project registration with `claude mcp add -s project hzr -- hzr mcp serve --workspace {}` or use the workspace-pinned HZR CLI",
            workspace.display(),
            workspace.display()
        ),
    )
}

fn install_transaction_check(config_path: &Path, config: &Config, workspace: &Path) -> DoctorCheck {
    let path = config.data_dir.join("runtime/install-transaction.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return check(
                "install_transaction",
                CheckStatus::Warning,
                "no install transaction journal; run `hzr install --dry-run` to inspect desired state",
            );
        }
        Err(error) => return check("install_transaction", CheckStatus::Error, error),
    };
    let journal: serde_json::Value = match serde_json::from_slice(&bytes) {
        Ok(journal) => journal,
        Err(error) => {
            return check(
                "install_transaction",
                CheckStatus::Error,
                format!("invalid install journal {}: {error}", path.display()),
            );
        }
    };
    let expected_stages = crate::INSTALL_STAGES
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>();
    let planned = journal["planned_stages"].as_array().map(|stages| {
        stages
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
    });
    let completed = journal["completed_stages"].as_array().map(|stages| {
        stages
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
    });
    let valid_plan = planned.as_ref().is_some_and(|stages| {
        stages.len() == crate::INSTALL_STAGES.len()
            && stages
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                == expected_stages
    });
    let valid_completed = completed.as_ref().is_some_and(|stages| {
        stages.len() == journal["completed_stages"].as_array().map_or(0, Vec::len)
            && stages
                .iter()
                .copied()
                .collect::<std::collections::HashSet<_>>()
                .len()
                == stages.len()
            && stages.iter().all(|stage| expected_stages.contains(stage))
    });
    let valid_digest = journal["plan_sha256"].as_str().is_some_and(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    });
    let state = journal["state"].as_str();
    let owner_config = journal["config_path"].as_str();
    let owner_workspace = journal["workspace"].as_str();
    if journal["schema_version"].as_u64() != Some(u64::from(crate::INSTALL_JOURNAL_SCHEMA_VERSION))
        || !matches!(state, Some("applying" | "recovering" | "complete"))
        || !valid_plan
        || !valid_completed
        || !valid_digest
        || owner_config.is_none()
        || owner_workspace.is_none()
    {
        return check(
            "install_transaction",
            CheckStatus::Error,
            format!(
                "install journal {} has invalid schema or receipt metadata",
                path.display()
            ),
        );
    }
    let owner_config = PathBuf::from(owner_config.expect("validated owner config"));
    let owner_workspace = PathBuf::from(owner_workspace.expect("validated owner workspace"));
    if state == Some("complete") {
        let completed_all = completed.as_ref().is_some_and(|stages| {
            stages.len() == crate::INSTALL_STAGES.len()
                && stages
                    .iter()
                    .copied()
                    .collect::<std::collections::HashSet<_>>()
                    == expected_stages
        });
        if !completed_all {
            return check(
                "install_transaction",
                CheckStatus::Error,
                format!(
                    "complete install journal {} is missing stage receipts",
                    path.display()
                ),
            );
        }
        return check(
            "install_transaction",
            CheckStatus::Pass,
            format!(
                "complete global forward-recovery journal at {} (recorded from config {} workspace {})",
                path.display(),
                owner_config.display(),
                owner_workspace.display()
            ),
        );
    }
    let current_config = if config_path.is_absolute() {
        config_path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(config_path)
    };
    let current_workspace =
        std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let journal_workspace =
        std::fs::canonicalize(&owner_workspace).unwrap_or_else(|_| owner_workspace.clone());
    if owner_config != current_config || journal_workspace != current_workspace {
        return check(
            "install_transaction",
            CheckStatus::Error,
            format!(
                "install journal {} belongs to config {} workspace {}, not current config {} workspace {}",
                path.display(),
                owner_config.display(),
                owner_workspace.display(),
                current_config.display(),
                current_workspace.display()
            ),
        );
    }
    check(
        "install_transaction",
        CheckStatus::Error,
        format!(
            "incomplete forward-recovery install transaction at {}; recover the same desired state with `hzr --config {} install --force --workspace {}`",
            path.display(),
            shell_quote_diagnostic(&owner_config.to_string_lossy()),
            shell_quote_diagnostic(&owner_workspace.to_string_lossy())
        ),
    )
}

// A managed-agent preflight failure names the artifact, never the way out of it. The
// operator reading `hzr doctor` needs the command, and the command differs by cause:
// a stale bundled engine is reinstalled, an unsupported Node is replaced by the operator.
fn caveman_remediation(error: &PreflightError) -> &'static str {
    match error {
        PreflightError::DigestMismatch { .. }
        | PreflightError::BridgeVersionMismatch { .. }
        | PreflightError::MissingLockEntry
        | PreflightError::PinMismatch { .. } => {
            "the installed engine does not match this binary; run `hzr update`, or `hzr install --force` to re-materialize the bundle"
        }
        PreflightError::NodeTooOld { .. } | PreflightError::NodeTooNew { .. } => {
            "install a supported Node (>=20.18.1, <26) or point HZR_NODE at one"
        }
        PreflightError::Io { .. } | PreflightError::Json { .. } => {
            "the engine directory is incomplete; run `hzr install --force`"
        }
        PreflightError::NodeCommand(_)
        | PreflightError::NodeTimeout
        | PreflightError::NodeStatus(_)
        | PreflightError::InvalidNodeVersion(_) => {
            "the bundled Node did not answer `--version`; run `hzr install --force`"
        }
    }
}

fn delegation_check(config: &Config) -> DoctorCheck {
    let delegation = &config.delegation;
    if !delegation.enabled {
        return check(
            "delegation",
            CheckStatus::Pass,
            "disabled; enable it with `hzr settings delegation --enabled true`",
        );
    }
    if let Err(error) = delegation.validate() {
        return check(
            "delegation",
            CheckStatus::Error,
            format!("{error}; repair it with `hzr settings delegation`"),
        );
    }
    match settings::require_credential(config) {
        Ok(_) => check(
            "delegation",
            CheckStatus::Pass,
            format!(
                "{} / {}; {} turns, {} ms",
                delegation.provider, delegation.model, delegation.max_turns, delegation.timeout_ms
            ),
        ),
        Err(_) => check(
            "delegation",
            CheckStatus::Error,
            format!(
                "no worker credential for {}; run `hzr settings login --provider {}`",
                delegation.provider, delegation.provider
            ),
        ),
    }
}

// What the delegated worker will actually be given in this workspace. Oversized rules are a
// warning, not a fault: the bridge preloads the head of each file and names the sections it
// left out, and the worker reads them with hzr_read. A symlinked or unreadable file is a
// fault, because the bridge refuses to run at all rather than follow rules from another tree.
fn delegation_instructions_check(workspace: &Path) -> DoctorCheck {
    let mut preloaded: Vec<(&str, String)> = Vec::new();
    for name in ["AGENTS.md", "CLAUDE.md"] {
        match instructions::delegated_instructions(&workspace.join(name)) {
            Ok(instructions::DelegatedInstructions::Absent) => {}
            Ok(instructions::DelegatedInstructions::Rejected(reason)) => {
                return check(
                    "delegation_instructions",
                    CheckStatus::Error,
                    format!(
                        "{} is {reason}; `hzr delegate` refuses to run here until it is a regular file in the workspace",
                        workspace.join(name).display()
                    ),
                );
            }
            Ok(instructions::DelegatedInstructions::Preloadable(text)) => {
                // The bridge skips an empty file and a second copy of the same rules.
                if text.is_empty() || preloaded.iter().any(|(_, seen)| *seen == text) {
                    continue;
                }
                preloaded.push((name, text));
            }
            Err(error) => {
                return check(
                    "delegation_instructions",
                    CheckStatus::Warning,
                    error.to_string(),
                );
            }
        }
    }
    if preloaded.is_empty() {
        return check(
            "delegation_instructions",
            CheckStatus::Pass,
            "no repository instructions; the delegated worker runs on the HZR contract alone",
        );
    }
    let inventory = preloaded
        .iter()
        .map(|(name, text)| format!("{name} {} B", text.len()))
        .collect::<Vec<_>>()
        .join(" + ");
    let total: usize = preloaded.iter().map(|(_, text)| text.len()).sum();
    if total <= PROJECT_INSTRUCTIONS_BUDGET_BYTES {
        return check(
            "delegation_instructions",
            CheckStatus::Pass,
            format!("{inventory} preloaded whole, within {PROJECT_INSTRUCTIONS_BUDGET_BYTES} B"),
        );
    }
    check(
        "delegation_instructions",
        CheckStatus::Warning,
        format!(
            "{inventory} exceed the {PROJECT_INSTRUCTIONS_BUDGET_BYTES} B preload budget; the worker preloads the head of each file, is told which sections were left out, and reads them with hzr_read"
        ),
    )
}

fn shell_quote_diagnostic(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn attest_active_bundle(config: &Config) -> Vec<DoctorCheck> {
    const ARTIFACTS: [(&str, &str); 11] = [
        ("hzr", "bin/hzr"),
        ("hzrd", "bin/hzrd"),
        ("rtk", "engines/rtk"),
        ("grepai", "engines/grepai"),
        ("icm", "engines/icm"),
        ("node", "runtime/node/bin/node"),
        ("caveman_bridge", "engines/caveman-code/bridge.mjs"),
        ("contract", "share/hzr/HZR.md"),
        ("agent_capabilities", "share/hzr/agent-capabilities.json"),
        ("hzr_tdd_skill", "share/hzr/skills/hzr-tdd/SKILL.md"),
        (
            "hzr_tdd_patterns",
            "share/hzr/skills/hzr-tdd/references/testing-patterns.md",
        ),
    ];
    let Some(engine_directory) = &config.engines.directory else {
        return vec![check(
            "bundle_attestation",
            strict_status(config),
            "no self-contained engine directory is configured",
        )];
    };
    let Some(root) = engine_directory.parent() else {
        return vec![check(
            "bundle_attestation",
            CheckStatus::Error,
            format!(
                "engine directory has no bundle root: {}",
                engine_directory.display()
            ),
        )];
    };
    let manifest_path = root.join("share/hzr/BUNDLE_MANIFEST.sha256");
    let manifest = match std::fs::read_to_string(&manifest_path) {
        Ok(manifest) => manifest,
        Err(error) => {
            return vec![check(
                "bundle_attestation",
                strict_status(config),
                format!("failed to read {}: {error}", manifest_path.display()),
            )];
        }
    };
    let expected: BTreeMap<&str, &str> = manifest
        .lines()
        .filter_map(|line| {
            let (digest, path) = line.split_once(char::is_whitespace)?;
            Some((path.trim().trim_start_matches("./"), digest))
        })
        .collect();
    let canonical_root = match root.canonicalize() {
        Ok(root) => root,
        Err(error) => {
            return vec![check(
                "bundle_attestation",
                CheckStatus::Error,
                format!("failed to resolve {}: {error}", root.display()),
            )];
        }
    };

    ARTIFACTS
        .into_iter()
        .map(|(name, relative)| {
            let path = root.join(relative);
            let resolved = match path.canonicalize() {
                Ok(resolved) if resolved.starts_with(&canonical_root) => resolved,
                Ok(resolved) => {
                    return check(
                        format!("bundle_{name}"),
                        CheckStatus::Error,
                        format!(
                            "{} resolves outside the active bundle to {}",
                            path.display(),
                            resolved.display()
                        ),
                    );
                }
                Err(error) => {
                    return check(
                        format!("bundle_{name}"),
                        CheckStatus::Error,
                        format!("failed to resolve {}: {error}", path.display()),
                    );
                }
            };
            let Some(expected_digest) = expected.get(relative) else {
                return check(
                    format!("bundle_{name}"),
                    CheckStatus::Error,
                    format!("{relative} is absent from {}", manifest_path.display()),
                );
            };
            match std::fs::read(&resolved) {
                Ok(bytes) => {
                    let actual = hex::encode(Sha256::digest(bytes));
                    if actual == *expected_digest {
                        check(
                            format!("bundle_{name}"),
                            CheckStatus::Pass,
                            format!("{} sha256={actual}", path.display()),
                        )
                    } else {
                        check(
                            format!("bundle_{name}"),
                            CheckStatus::Error,
                            format!(
                                "{} digest mismatch: expected {}, got {actual}",
                                path.display(),
                                expected_digest
                            ),
                        )
                    }
                }
                Err(error) => check(
                    format!("bundle_{name}"),
                    CheckStatus::Error,
                    format!("failed to read {}: {error}", path.display()),
                ),
            }
        })
        .collect()
}

pub fn integration_layout(config: &Config) -> IntegrationLayout {
    if let Some(root) = std::env::var_os("HZR_CAVEMAN_CODE_DIR") {
        return IntegrationLayout::new(PathBuf::from(root));
    }
    if let Some(engine_directory) = &config.engines.directory {
        return IntegrationLayout::new(engine_directory.join("caveman-code"));
    }
    IntegrationLayout::new(config.data_dir.join("engines/caveman-code"))
}

pub fn resolve_binary(candidate: &Path) -> Option<PathBuf> {
    if candidate.components().count() > 1 || candidate.is_absolute() {
        return is_executable(candidate).then(|| candidate.to_path_buf());
    }
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|directory| binary_candidates(&directory, candidate))
        .find(|path| is_executable(path))
}

#[cfg(test)]
mod agent_component_tests {
    use super::{CheckStatus, optional_agent_component};
    use hzr_core::{AgtxProject, Config};
    use std::path::PathBuf;

    fn config(directory: &std::path::Path) -> Config {
        let mut config = Config {
            data_dir: directory.join("data"),
            ..Config::default()
        };
        config.engines.directory = Some(directory.join("engines"));
        config
    }

    #[test]
    fn an_absent_optional_component_is_not_a_health_failure() {
        // The whole point of "optional" is that a default install, which has
        // neither the component nor an enrollment, is completely healthy.
        let directory = tempfile::tempdir().expect("temporary directory");
        let check = optional_agent_component(&config(directory.path()));
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(check.detail.contains("not installed"));
    }

    #[test]
    fn an_enrollment_without_its_component_warns_and_names_the_command() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut config = config(directory.path());
        config.integrations.agtx.enabled = true;
        config.integrations.agtx.projects = vec![AgtxProject {
            project_path: PathBuf::from("/absolute/worktree"),
            data_dir: PathBuf::from("/absolute/store"),
            enabled: true,
        }];
        let check = optional_agent_component(&config);
        assert_eq!(check.status, CheckStatus::Warning);
        assert!(check.detail.contains("hzr agents component install"));
    }

    #[test]
    fn bundled_agtx_binaries_are_included_in_the_mandatory_engine_sweep() {
        let manifest = hzr_core::locked_engines().expect("engine lock parses");
        let binaries: Vec<_> = manifest
            .engine
            .iter()
            .filter(|pin| {
                !pin.binary.is_empty() && pin.name != "caveman-code" && pin.runtime != Some(false)
            })
            .map(|pin| pin.binary.as_str())
            .collect();
        assert!(binaries.contains(&"agtx"));
        assert!(binaries.contains(&"hzr-agtx-observer"));
    }
}

/// Report the optional agtx observer without ever failing HZR's health.
///
/// The component is off by default and absent on every ordinary install, so its
/// absence is not a fault: monitoring is what degrades, and only when somebody
/// asked for it. An enrollment without a component is a real half-state and
/// earns a warning naming the command that completes it; everything else passes.
fn optional_agent_component(config: &Config) -> DoctorCheck {
    let path = config
        .engines
        .directory
        .clone()
        .unwrap_or_else(|| config.data_dir.join("components"))
        .join("hzr-agtx-observer");
    let installed = is_executable(&path);
    let enrolled = config.integrations.agtx.active_projects().len();
    match (enrolled, installed) {
        (0, false) => check(
            "agents_component",
            CheckStatus::Pass,
            "optional agtx observer is not installed and no project is enrolled",
        ),
        (0, true) => check(
            "agents_component",
            CheckStatus::Pass,
            format!(
                "optional agtx observer installed at {}; no project enrolled",
                path.display()
            ),
        ),
        (enrolled, true) => check(
            "agents_component",
            CheckStatus::Pass,
            format!("optional agtx observer installed; {enrolled} enrolled project(s)"),
        ),
        (enrolled, false) => check(
            "agents_component",
            CheckStatus::Warning,
            format!(
                "{enrolled} agtx project(s) enrolled but the observer is missing; run `hzr agents component install`"
            ),
        ),
    }
}

async fn inspect_engine(name: &str, expected: &str, candidate: &Path, strict: bool) -> DoctorCheck {
    let Some(binary) = resolve_binary(candidate) else {
        return check(
            format!("engine_{name}"),
            if strict {
                CheckStatus::Error
            } else {
                CheckStatus::Warning
            },
            format!("{} is not executable or not on PATH", candidate.display()),
        );
    };
    let version_argument = if name == "grepai" {
        "version"
    } else {
        "--version"
    };
    let child = Command::new(&binary)
        .arg(version_argument)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let output = match child {
        Ok(child) => match timeout(Duration::from_secs(5), child.wait_with_output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => {
                return check(format!("engine_{name}"), CheckStatus::Error, error);
            }
            Err(_) => {
                return check(
                    format!("engine_{name}"),
                    CheckStatus::Error,
                    "version probe exceeded five seconds",
                );
            }
        },
        Err(error) => return check(format!("engine_{name}"), CheckStatus::Error, error),
    };
    let rendered = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let rendered = rendered.trim();
    if !output.status.success() {
        return check(
            format!("engine_{name}"),
            CheckStatus::Error,
            format!(
                "{} exited with {}: {rendered}",
                binary.display(),
                output.status
            ),
        );
    }
    if !rendered.contains(expected) {
        return check(
            format!("engine_{name}"),
            if strict {
                CheckStatus::Error
            } else {
                CheckStatus::Warning
            },
            format!(
                "expected {expected}, got {} from {}",
                bounded(rendered),
                binary.display()
            ),
        );
    }
    check(
        format!("engine_{name}"),
        CheckStatus::Pass,
        format!("{}: {}", binary.display(), bounded(rendered)),
    )
}

fn strict_status(config: &Config) -> CheckStatus {
    if config.engines.strict_versions {
        CheckStatus::Error
    } else {
        CheckStatus::Warning
    }
}

/// Claude Code's state file is audited, never rewritten by `hzr install`. When HZR MCP is
/// absent there, hooks can still look healthy while the agent has no native HZR tools —
/// the same gap `hzr mcp status` already shows as `claude-code registered=false`.
fn claude_code_mcp_check(statuses: &[client_config::ClientMcpStatus]) -> DoctorCheck {
    match statuses
        .iter()
        .find(|status| status.client == client_config::Client::ClaudeCode)
    {
        Some(status) if status.registered => check(
            "claude_code_mcp",
            CheckStatus::Pass,
            format!("HZR MCP registered at {}", status.path.display()),
        ),
        Some(status) => check(
            "claude_code_mcp",
            CheckStatus::Warning,
            format!(
                "HZR MCP is not registered for Claude Code ({}); {}",
                status.path.display(),
                client_config::Client::ClaudeCode.direct_icm_remediation()
            ),
        ),
        None => check(
            "claude_code_mcp",
            CheckStatus::Warning,
            format!(
                "Claude Code MCP status unavailable; {}",
                client_config::Client::ClaudeCode.direct_icm_remediation()
            ),
        ),
    }
}

/// Снимок артефактов индекса без запуска grepai — doctor только читает файлы.
fn index_status_snapshot(workspace: &Workspace) -> Result<IndexStatus, String> {
    let initialized = workspace.index.config.is_file();
    Ok(IndexStatus {
        placement: workspace.placement().map_err(|error| error.to_string())?,
        initialized,
        vectors_present: workspace.index.vectors.is_file(),
        symbols_present: workspace.index.symbols.is_file(),
        repository_graph_present: workspace.index.repository_graph.is_file(),
        duplicate_index_dirs: workspace.duplicate_index_dirs.clone(),
        unreadable_index_paths: workspace.unreadable_index_paths.clone(),
        generation: initialized
            .then(|| IndexGeneration::read(workspace))
            .transpose()
            .map_err(|error| error.to_string())?,
    })
}

/// Готовность семантического индекса для doctor: init + vectors/symbols/graph.
///
/// Совпадает с тем, что оператор видит в `hzr index status`, и даёт remediation до
/// первого `context plan` warning о cold warm-up.
/// Leftovers of earlier HZR versions repaired in one working tree. (0.10.1)
#[derive(Clone, Debug, Default, Serialize)]
pub struct WorkspaceHygieneRepair {
    pub workspace: PathBuf,
    pub dry_run: bool,
    /// Patterns added to the repository's local `info/exclude`.
    pub excluded: Vec<String>,
    /// Zero-byte `*.rtk-lock` sidecars from HZR < 0.10.0 removed from the tree.
    pub removed_lock_files: usize,
    /// Lock sidecars committed to the repository; deleting tracked files is the owner's call.
    pub tracked_lock_files: usize,
    /// A tracked `.gitignore` restored from HEAD: grepai < 0.37 under HZR < 0.11.0 appended
    /// `.grepai/` to it in every workspace and worktree. (0.11.1, heAdz0r/hzr#22)
    #[serde(default)]
    pub restored_gitignore: bool,
}

impl WorkspaceHygieneRepair {
    #[must_use]
    pub fn changed(&self) -> bool {
        !self.excluded.is_empty() || self.removed_lock_files > 0 || self.restored_gitignore
    }
}

/// Repair what HZR itself left in a repository, idempotently. (0.10.1)
///
/// - `.grepai` — the managed index link grepai needs — is kept out of `git status` through the
///   local `info/exclude`, never a tracked `.gitignore`;
/// - an untracked `.codex/config.toml` holding HZR's registration gets the same treatment;
/// - untracked zero-byte `*.rtk-lock` sidecars from HZR < 0.10.0 are deleted.
///
/// A second run changes nothing. Tracked files are counted, not touched.
pub fn repair_workspace_hygiene(
    config: &Config,
    workspace: &Path,
    dry_run: bool,
) -> anyhow::Result<WorkspaceHygieneRepair> {
    repair_workspace_hygiene_scoped(config, workspace, dry_run, true)
}

/// [`repair_workspace_hygiene`] without the lock-file scan, cheap enough for every session
/// start: `git ls-files --others` walks ignored trees such as `node_modules`. (0.10.1)
pub fn repair_workspace_excludes(
    config: &Config,
    workspace: &Path,
) -> anyhow::Result<WorkspaceHygieneRepair> {
    repair_workspace_hygiene_scoped(config, workspace, false, false)
}

fn repair_workspace_hygiene_scoped(
    config: &Config,
    workspace: &Path,
    dry_run: bool,
    scan_lock_files: bool,
) -> anyhow::Result<WorkspaceHygieneRepair> {
    let workspace = &hygiene_root(workspace); // 0.11.2: `hzr doctor --fix` from a subdirectory
    let mut repair = WorkspaceHygieneRepair {
        workspace: workspace.to_path_buf(),
        dry_run,
        ..WorkspaceHygieneRepair::default()
    };
    let Some(exclude) = activation::local_exclude_path(workspace)? else {
        return Ok(repair);
    };

    // 0.11.2: canonical comparison; a textual `starts_with(config.data_dir)` missed every link
    // whose data_dir was spelled through a symlinked alias, and doctor reported PASS.
    let managed_link =
        hzr_index::is_managed_index_link(&workspace.join(".grepai"), &config.data_dir);
    if managed_link
        && ensure_local_exclude(&exclude, "/.grepai", "managed grepai index link", dry_run)?
    {
        repair.excluded.push("/.grepai".to_owned());
    }

    let codex = client_config::project_codex_path(workspace);
    let hzr_codex =
        std::fs::read_to_string(&codex).is_ok_and(|text| text.contains("[mcp_servers.hzr]"));
    if hzr_codex
        && !git_tracks(workspace, ".codex/config.toml")
        && ensure_local_exclude(
            &exclude,
            "/.codex/config.toml",
            "Codex MCP registration for this worktree",
            dry_run,
        )?
    {
        repair.excluded.push("/.codex/config.toml".to_owned());
    }

    if !scan_lock_files {
        return Ok(repair);
    }
    repair.restored_gitignore = restore_grepai_gitignore_append(workspace, dry_run)?; // 0.11.1 (#22)
    for relative in git_list(
        workspace,
        &["ls-files", "-z", "--others", "--", "*.rtk-lock"],
    ) {
        let path = workspace.join(&relative);
        let zero_byte_sidecar = relative.ends_with(".rtk-lock")
            && std::fs::symlink_metadata(&path)
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() == 0);
        if !zero_byte_sidecar {
            continue;
        }
        if !dry_run {
            anyhow::Context::with_context(std::fs::remove_file(&path), || {
                format!("remove {}", path.display())
            })?;
        }
        repair.removed_lock_files += 1;
    }
    repair.tracked_lock_files = git_list(
        workspace,
        &["ls-files", "-z", "--cached", "--", "*.rtk-lock"],
    )
    .len();
    Ok(repair)
}

/// The working-tree root that owns `workspace`. (0.11.2)
///
/// Hygiene is about the entries HZR places at the root (`.grepai`, `.codex/config.toml`), and
/// `hzr doctor` runs from wherever the operator stands. From a subdirectory neither the link nor
/// `.git` was found, so the check passed vacuously and `--fix` repaired nothing.
fn hygiene_root(workspace: &Path) -> PathBuf {
    if workspace.join(".git").exists() {
        return workspace.to_path_buf();
    }
    activation::git_probe(
        workspace,
        &[
            std::ffi::OsStr::new("rev-parse"),
            std::ffi::OsStr::new("--show-toplevel"),
        ],
        true,
        "worktree-root probe",
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .map(|root| PathBuf::from(root.trim_end_matches(['\n', '\r'])))
    .filter(|root| root.is_absolute() && root.join(".git").exists())
    .unwrap_or_else(|| workspace.to_path_buf())
}

/// Undo the `.grepai/` line that `grepai init` appended to a tracked `.gitignore` before
/// 0.11.0. The file is restored from HEAD only when the working copy is HEAD plus exactly
/// that line; any other edit is the owner's, and a committed `.grepai/` line is a choice
/// already made. Returns whether it was (or, in a dry run, would be) restored.
/// (0.11.1, heAdz0r/hzr#22)
fn restore_grepai_gitignore_append(workspace: &Path, dry_run: bool) -> anyhow::Result<bool> {
    let path = workspace.join(".gitignore");
    let Ok(current) = std::fs::read(&path) else {
        return Ok(false);
    };
    if !git_tracks(workspace, ".gitignore") {
        return Ok(false);
    }
    let head = match activation::git_probe(
        workspace,
        &[
            std::ffi::OsStr::new("show"),
            std::ffi::OsStr::new("HEAD:./.gitignore"),
        ],
        true,
        "workspace hygiene .gitignore probe",
    ) {
        Ok(output) if output.status.success() => output.stdout,
        _ => return Ok(false),
    };
    if !hzr_index::is_only_grepai_gitignore_append(&head, &current) {
        return Ok(false);
    }
    if !dry_run {
        anyhow::Context::with_context(std::fs::write(&path, &head), || {
            format!("restore {}", path.display())
        })?;
    }
    Ok(true)
}

/// Append `pattern` to a local exclude file unless an equivalent line is present. Returns
/// whether it was (or, in a dry run, would be) added.
fn ensure_local_exclude(
    exclude: &Path,
    pattern: &str,
    why: &str,
    dry_run: bool,
) -> anyhow::Result<bool> {
    let before = std::fs::read_to_string(exclude).unwrap_or_default();
    let bare = pattern.trim_start_matches('/');
    let covered = before.lines().map(str::trim).any(|line| {
        line == pattern
            || line == bare
            || (pattern == "/.codex/config.toml"
                && matches!(line, "/.codex/" | "/.codex" | ".codex/" | ".codex"))
    });
    if covered {
        return Ok(false);
    }
    if !dry_run {
        let mut after = before;
        if !after.is_empty() && !after.ends_with('\n') {
            after.push('\n');
        }
        after.push_str(&format!("# HZR: {why}\n{pattern}\n"));
        if let Some(parent) = exclude.parent() {
            std::fs::create_dir_all(parent)?;
        }
        anyhow::Context::with_context(std::fs::write(exclude, after), || {
            format!("update {}", exclude.display())
        })?;
    }
    Ok(true)
}

fn git_tracks(workspace: &Path, relative: &str) -> bool {
    activation::git_probe(
        workspace,
        &[
            std::ffi::OsStr::new("ls-files"),
            std::ffi::OsStr::new("--error-unmatch"),
            std::ffi::OsStr::new(relative),
        ],
        true,
        "workspace hygiene tracking probe",
    )
    .is_ok_and(|output| output.status.success())
}

fn git_list(workspace: &Path, args: &[&str]) -> Vec<String> {
    let args = args.iter().map(std::ffi::OsStr::new).collect::<Vec<_>>();
    match activation::git_probe(workspace, &args, true, "workspace hygiene scan") {
        Ok(output) if output.status.success() => output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| std::str::from_utf8(entry).ok().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

/// Leftovers earlier HZR versions left in the working tree, found by a dry run of
/// [`repair_workspace_hygiene`]. (0.10.1)
fn workspace_hygiene_check(config: &Config, workspace: &Path) -> DoctorCheck {
    match repair_workspace_hygiene(config, workspace, true) {
        Ok(plan) if !plan.changed() && plan.tracked_lock_files == 0 => check(
            "workspace_hygiene",
            CheckStatus::Pass,
            "no HZR leftovers in the working tree",
        ),
        Ok(plan) => {
            let mut findings = Vec::new();
            if !plan.excluded.is_empty() {
                findings.push(format!(
                    "not excluded from git status: {}",
                    plan.excluded.join(", ")
                ));
            }
            if plan.restored_gitignore {
                // 0.11.1 (heAdz0r/hzr#22)
                findings.push(
                    "`.grepai/` appended to the tracked `.gitignore` by an earlier grepai init"
                        .to_owned(),
                );
            }
            if plan.removed_lock_files > 0 {
                findings.push(format!(
                    "{} zero-byte `*.rtk-lock` file(s) from HZR < 0.10.0",
                    plan.removed_lock_files
                ));
            }
            if plan.tracked_lock_files > 0 {
                findings.push(format!(
                    "{} committed `*.rtk-lock` file(s) — remove them with `git rm`",
                    plan.tracked_lock_files
                ));
            }
            check(
                "workspace_hygiene",
                CheckStatus::Warning,
                format!(
                    "{}; `hzr doctor --fix` repairs this safely",
                    findings.join("; ")
                ),
            )
        }
        Err(error) => check("workspace_hygiene", CheckStatus::Warning, error),
    }
}

/// The `embedder:` section of a grepai `config.yaml`. (0.10.0)
#[derive(Debug, Default, PartialEq, Eq)]
struct EmbedderConfig {
    provider: String,
    model: String,
    endpoint: String,
}

fn read_embedder_config(path: &Path) -> Option<EmbedderConfig> {
    parse_embedder_config(&std::fs::read_to_string(path).ok()?)
}

/// Reads the three scalar keys under the top-level `embedder:` mapping; grepai writes them
/// unquoted, one per line.
fn parse_embedder_config(text: &str) -> Option<EmbedderConfig> {
    let mut config = EmbedderConfig::default();
    let mut inside = false;
    for line in text.lines() {
        if !line.starts_with(' ') && !line.trim().is_empty() {
            inside = line.trim_end() == "embedder:";
            continue;
        }
        if !inside {
            continue;
        }
        let Some((key, value)) = line.trim().split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches(['"', '\'']).to_owned();
        match key.trim() {
            "provider" => config.provider = value,
            "model" => config.model = value,
            "endpoint" => config.endpoint = value,
            _ => {}
        }
    }
    (!config.provider.is_empty()).then_some(config)
}

/// Probe the embedding provider the workspace index is configured for. (0.10.0)
async fn embedding_provider_check(embedder: &EmbedderConfig) -> DoctorCheck {
    if embedder.provider != "ollama" {
        return check(
            "embedding_provider",
            CheckStatus::Pass,
            format!(
                "{} model {} (remote provider; not probed)",
                embedder.provider, embedder.model
            ),
        );
    }
    let endpoint = if embedder.endpoint.is_empty() {
        "http://localhost:11434"
    } else {
        embedder.endpoint.trim_end_matches('/')
    };
    let fallback = "semantic search falls back to lexical ripgrep until it is fixed";
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(1_500))
        .build()
    {
        Ok(client) => client,
        Err(error) => return check("embedding_provider", CheckStatus::Warning, error),
    };
    let tags = match client.get(format!("{endpoint}/api/tags")).send().await {
        Ok(response) => response.json::<serde_json::Value>().await.ok(),
        Err(_) => {
            return check(
                "embedding_provider",
                CheckStatus::Warning,
                format!(
                    "Ollama is not reachable at {endpoint}; {fallback}. Install Ollama, run \
                     `ollama serve` and `ollama pull {}`",
                    embedder.model
                ),
            );
        }
    };
    let pulled = tags
        .as_ref()
        .and_then(|tags| tags.get("models"))
        .and_then(serde_json::Value::as_array)
        .is_some_and(|models| {
            models.iter().any(|model| {
                model
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|name| {
                        name == embedder.model
                            || name.strip_suffix(":latest") == Some(embedder.model.as_str())
                    })
            })
        });
    if pulled {
        check(
            "embedding_provider",
            CheckStatus::Pass,
            format!("Ollama at {endpoint} serves {}", embedder.model),
        )
    } else {
        check(
            "embedding_provider",
            CheckStatus::Warning,
            format!(
                "Ollama at {endpoint} has no {} model; {fallback}. Run `ollama pull {}`",
                embedder.model, embedder.model
            ),
        )
    }
}

fn index_readiness_check(status: &IndexStatus) -> DoctorCheck {
    if !status.initialized {
        return check(
            "index_readiness",
            CheckStatus::Warning,
            "semantic index is not initialized; run `hzr index init --workspace .` \
             (the first semantic query also starts the hzrd watcher warm-up)",
        );
    }

    let mut missing = Vec::new();
    if !status.vectors_present {
        missing.push("vectors");
    }
    if !status.symbols_present {
        missing.push("symbols");
    }
    if !status.repository_graph_present {
        missing.push("repository_graph");
    }
    if !missing.is_empty() {
        return check(
            "index_readiness",
            CheckStatus::Warning,
            format!(
                "semantic index is not ready (missing {}); wait for the hzrd watcher or run a \
                 semantic query to warm, then check with `hzr index status --workspace .`",
                missing.join(", ")
            ),
        );
    }

    check(
        "index_readiness",
        CheckStatus::Pass,
        "ready; vectors, symbols, and repository graph are present",
    )
}

/// Report registered MCP servers whose project namespace is decided by the client's working
/// directory rather than pinned.
///
/// A registration used to be judged only on existing, which hid the worst binding failure
/// there is: the Claude desktop app launches MCP servers from `/`, so an unpinned server
/// wrote every memory into the namespace of the filesystem root while looking healthy. This
/// is a warning and not an error because an unpinned server bound to a real repository still
/// works — it is the *silence* that was wrong, not the configuration in every case.
fn workspace_binding_check(
    statuses: &[client_config::ClientMcpStatus],
    workspace: &Path,
) -> DoctorCheck {
    let expected = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let bindings = statuses
        .iter()
        .map(|status| client_config::evaluate_workspace_binding(status, workspace))
        .collect::<Vec<_>>();
    let mismatched = bindings
        .iter()
        .filter(|binding| {
            binding.availability == client_config::WorkspaceAvailability::MismatchedProjectScope
        })
        .map(|binding| {
            format!(
                "{}={}",
                binding.client.as_str(),
                binding
                    .selected_workspace
                    .as_deref()
                    .unwrap_or("unselected")
            )
        })
        .collect::<Vec<_>>();
    if !mismatched.is_empty() {
        return check(
            "client_mcp_workspace",
            CheckStatus::Error,
            format!(
                "registered MCP workspace mismatch: expected {}; found {}. Re-register every client for the current project before using project-scoped tools",
                expected.display(),
                mismatched.join(", ")
            ),
        );
    }
    let unavailable = bindings
        .iter()
        .filter(|binding| {
            binding.availability
                == client_config::WorkspaceAvailability::UnavailableForThisWorkspace
        })
        .map(|binding| {
            format!(
                "{} selected {} ({})",
                binding.client.as_str(),
                binding.selected_workspace.as_deref().unwrap_or("none"),
                binding.action
            )
        })
        .collect::<Vec<_>>();
    let unpinned = bindings
        .iter()
        .filter(|binding| {
            binding.availability == client_config::WorkspaceAvailability::UnsafeUnpinned
        })
        .map(|binding| format!("{} ({})", binding.client.as_str(), binding.action))
        .collect::<Vec<_>>();

    if unpinned.is_empty() && unavailable.is_empty() {
        return check(
            "client_mcp_workspace",
            CheckStatus::Pass,
            "every registered MCP server pins or dynamically resolves its project workspace",
        );
    }

    let mut findings = Vec::new();
    if !unavailable.is_empty() {
        findings.push(format!(
            "unavailable_for_this_workspace: {}. A singleton client may select only one workspace at a time; mismatched MCP must not be used",
            unavailable.join(", ")
        ));
    }
    if !unpinned.is_empty() {
        findings.push(format!(
            "{} registered without `--workspace`, so the memory namespace comes from the client launch directory. Re-register with an exact workspace pin",
            unpinned.join(", ")
        ));
    }
    check(
        "client_mcp_workspace",
        CheckStatus::Warning,
        findings.join("; "),
    )
}

fn check(
    name: impl Into<String>,
    status: CheckStatus,
    detail: impl std::fmt::Display,
) -> DoctorCheck {
    DoctorCheck {
        name: name.into(),
        status,
        detail: detail.to_string(),
    }
}

/// Each entry already carries the remediation for its own client, because they differ: HZR
/// rewrites Codex and the desktop app, and must never rewrite Claude Code's own state file.
/// A single generic instruction here would be wrong for whichever client it did not fit.
fn direct_icm_registration_detail(found: &[String]) -> String {
    format!(
        "direct ICM MCP registration bypasses HZR memory ownership in: {}",
        found.join("; ")
    )
}

fn bounded(value: &str) -> &str {
    let mut boundary = value.len().min(512);
    while !value.is_char_boundary(boundary) {
        boundary -= 1;
    }
    &value[..boundary]
}

fn binary_candidates(directory: &Path, candidate: &Path) -> Vec<PathBuf> {
    let path = directory.join(candidate);
    #[cfg(windows)]
    {
        let mut candidates = vec![path.clone()];
        if path.extension().is_none() {
            candidates
                .extend(["exe", "cmd", "bat"].map(|extension| path.with_extension(extension)));
        }
        candidates
    }
    #[cfg(not(windows))]
    {
        vec![path]
    }
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.metadata()
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::mpsc;
    use std::time::Duration;

    use hzr_core::{
        Config, DetailedOperationAttribution, Ledger, OperationAttribution, OperationChannel,
        OperationMeasurement, OperationRoute, PolicyEvent, builtin_pricing_catalog,
    };
    use hzr_index::{Deadlines, IndexMigrationOutcome, IndexPlacement, IndexStatus, Workspace};
    use hzr_protocol::{
        EnforcementTier, EvasionAttribution, EvasionClass, EvasionPathForm, FidelityValidation,
        PolicyDecision,
    };
    use sha2::{Digest, Sha256};

    use crate::client_config::{Client, ClientMcpStatus, RegistrationScope};
    use crate::instructions::{self, Surface};

    use super::{
        CheckStatus, CodecInstructionSurfaces, attest_active_bundle,
        audited_codec_instruction_surfaces, billing_pricing_check, bounded, claude_code_mcp_check,
        contract_is_portable, delegation_check, delegation_instructions_check,
        direct_icm_registration_detail, effective_workspace_mcp_statuses, fidelity_allowance_check,
        fidelity_durability_status_check, fleet_instruction_health_checks, hook_ownership_check,
        host_permission_grant_propagation_check, index_readiness_check, install_transaction_check,
        instruction_health_check, instruction_health_check_with_exemptions, integration_layout,
        reconcile_fleet_contracts, repair_accounting_gaps, repair_legacy_index,
        response_codec_coverage, workspace_binding_check, workspace_instruction_health_check,
    };

    #[test]
    fn oversized_repository_rules_are_a_delegation_warning_not_a_failure() {
        let workspace = tempfile::tempdir().expect("workspace");
        fs::write(
            workspace.path().join("AGENTS.md"),
            "# Shared\nBranch from main.\n",
        )
        .expect("shared rules");
        fs::write(
            workspace.path().join("CLAUDE.md"),
            "# Rules\n".to_owned() + &"Repeat one paragraph.\n".repeat(4_000),
        )
        .expect("project rules");

        let report = delegation_instructions_check(workspace.path());

        assert_eq!(report.status, CheckStatus::Warning);
        assert!(report.detail.contains("AGENTS.md 26 B + CLAUDE.md 88007 B"));
        assert!(report.detail.contains("24576 B preload budget"));
        assert!(report.detail.contains("hzr_read"));
    }

    #[test]
    fn rules_within_the_budget_and_an_empty_workspace_both_pass() {
        let workspace = tempfile::tempdir().expect("workspace");
        assert_eq!(
            delegation_instructions_check(workspace.path()).status,
            CheckStatus::Pass
        );

        fs::write(
            workspace.path().join("CLAUDE.md"),
            "# Rules\nPreserve errors.\n",
        )
        .expect("project rules");
        // The same rules in both files are one preload, exactly as the bridge loads them.
        fs::write(
            workspace.path().join("AGENTS.md"),
            "# Rules\nPreserve errors.\n",
        )
        .expect("shared rules");

        let report = delegation_instructions_check(workspace.path());

        assert_eq!(report.status, CheckStatus::Pass);
        assert_eq!(
            report.detail,
            "AGENTS.md 24 B preloaded whole, within 24576 B"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_instruction_file_is_a_delegation_failure_with_its_cause() {
        let root = tempfile::tempdir().expect("root");
        let workspace = root.path().join("workspace");
        fs::create_dir(&workspace).expect("workspace");
        fs::write(root.path().join("elsewhere.md"), "# Rules\n").expect("outside rules");
        std::os::unix::fs::symlink(
            root.path().join("elsewhere.md"),
            workspace.join("CLAUDE.md"),
        )
        .expect("symlink");

        let report = delegation_instructions_check(&workspace);

        assert_eq!(report.status, CheckStatus::Error);
        assert!(report.detail.contains("CLAUDE.md is a symlink"));
        assert!(report.detail.contains("refuses to run here"));
    }

    #[test]
    fn delegation_reports_the_missing_credential_and_the_command_that_supplies_it() {
        let mut config = Config::default();
        assert_eq!(delegation_check(&config).status, CheckStatus::Pass);

        config.delegation.enabled = true;
        config.data_dir = tempfile::tempdir().expect("data dir").keep();

        let report = delegation_check(&config);

        assert_eq!(report.status, CheckStatus::Error);
        assert!(
            report
                .detail
                .contains("hzr settings login --provider opencode-go")
        );
    }

    #[test]
    fn instruction_audit_deadline_returns_an_actionable_error() {
        let (_sender, receiver) = mpsc::sync_channel(1);
        let path = Path::new("/unavailable/AGENTS.md");

        let error = super::receive_instruction_audit(&receiver, path, Duration::from_millis(1))
            .expect_err("an unavailable instruction file must not block doctor forever");

        let detail = error.to_string();
        assert!(detail.contains("timed out after 1 ms"));
        assert!(detail.contains("/unavailable/AGENTS.md"));
    }

    fn enabled_billing_config() -> Config {
        let mut config = Config::default();
        config.billing.public_estimate_enabled = true;
        config.billing.harness = "codex".into();
        config.billing.provider = "openai".into();
        config.billing.model = "gpt-5.6-sol".into();
        config.billing.method = "standard_short_context_lte_272k".into();
        config.billing.request_input_tokens = Some(100_000);
        config.billing.pricing_basis = "input".into();
        config
    }

    #[test]
    fn doctor_rejects_invalid_billing_selection_with_exact_action() {
        let mut config = enabled_billing_config();
        config.billing.model = "typo-model".into();

        let result = billing_pricing_check(&config);

        assert_eq!(result.status, CheckStatus::Error);
        assert!(result.detail.contains("hzr billing catalog --json"));
        assert!(
            result
                .detail
                .contains("provider/model/method/request_input_tokens")
        );
    }

    #[test]
    fn doctor_rejects_stale_pricing_override() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("stale-pricing.json");
        let mut catalog = builtin_pricing_catalog().expect("catalog");
        let mut entry = catalog.entries.remove(0);
        entry.retrieved_at = Some("2020-01-01".into());
        entry.max_age_days = Some(1);
        catalog.identity = "stale-customer-pricing".into();
        catalog.entries = vec![entry];
        fs::write(&path, serde_json::to_vec(&catalog).expect("catalog JSON"))
            .expect("stale override");
        let mut config = enabled_billing_config();
        config.billing.pricing_file = Some(path);

        let result = billing_pricing_check(&config);

        assert_eq!(result.status, CheckStatus::Warning);
        assert!(result.detail.contains("stale"));
        assert!(result.detail.contains("hzr billing catalog --json"));
    }

    #[test]
    fn acceptance_gate_doctor_renders_fidelity_allowance() {
        let result = fidelity_allowance_check();
        assert_eq!(result.status, CheckStatus::Pass);
        assert!(result.detail.contains("5 operations"));
        assert!(result.detail.contains("100000 delivered tokens"));
        assert!(result.detail.contains("Stop scorecard"));
    }

    #[test]
    fn doctor_distinguishes_reserved_unknown_replay_and_corrupt_fidelity_records() {
        let directory = Path::new("/data/ledger/fidelity-pending");
        let reserved = fidelity_durability_status_check(
            directory,
            hzr_daemon::FidelityDurabilityStatus {
                reserved: 1,
                ..Default::default()
            },
        );
        assert_eq!(reserved.status, CheckStatus::Warning);
        assert!(reserved.detail.contains("pre-execution"));
        assert!(reserved.detail.contains("auto-expire after 5 minutes"));

        let unsafe_pending = fidelity_durability_status_check(
            directory,
            hzr_daemon::FidelityDurabilityStatus {
                executing_unknown: 1,
                executed_pending_replay: 1,
                corrupt: 1,
                ..Default::default()
            },
        );
        assert_eq!(unsafe_pending.status, CheckStatus::Error);
        assert!(unsafe_pending.detail.contains("never retry or delete"));
        assert!(unsafe_pending.detail.contains("idempotently replay"));
        assert!(
            unsafe_pending
                .detail
                .contains("blocks new fidelity execution")
        );
    }

    // 0.9.8: `--fix` closes stale open daemon-unreachable gaps. 0.9.10: it also closes stale
    // fork-producer registrations past the pending grace, whose receipts will not arrive.
    #[tokio::test]
    async fn repair_accounting_gaps_closes_daemon_unreachable_and_stale_fork_gaps() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let directory = tempfile::tempdir().expect("temporary directory");
        let config = Config {
            data_dir: directory.path().to_path_buf(),
            ..Config::default()
        };
        let store = hzr_core::AccountingCoverageStore::new(&config.data_dir);
        let hook = hzr_core::AccountingGapEvent {
            surface: hzr_core::AccountingGapSurface::Hook,
            workspace_hash: Some("w".into()),
            session_hash: Some("s".into()),
            operation_family: Some("policy".into()),
            at_unix: 1,
        };
        let fork = hzr_core::AccountingGapEvent {
            surface: hzr_core::AccountingGapSurface::ForkProducer,
            workspace_hash: Some("w".into()),
            session_hash: Some("s".into()),
            operation_family: None,
            at_unix: 1,
        };
        store.record_missing(hook).expect("hook");
        store.record_missing(fork).expect("fork");

        assert_eq!(
            repair_accounting_gaps(&config).await.expect("offline"),
            None
        );
        assert_eq!(store.open_daemon_unreachable_intervals().expect("count"), 1);

        let runtime = config.data_dir.join("runtime");
        std::fs::create_dir_all(&runtime).expect("runtime");
        let token_path = runtime.join("hzrd.token");
        std::fs::write(&token_path, "z".repeat(64)).expect("token");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&token_path, std::fs::Permissions::from_mode(0o600))
                .expect("private token");
        }
        let mut config = config;
        for version in ["incompatible", env!("CARGO_PKG_VERSION")] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("listener");
            config.daemon.bind = listener.local_addr().expect("address");
            let body = serde_json::to_vec(&hzr_protocol::HealthResponse {
                protocol_version: hzr_protocol::PROTOCOL_VERSION,
                hzr_version: version.into(),
                state: hzr_protocol::EngineState::Ready,
                workspace_root: None,
                engines: vec![],
                capabilities: vec![],
            })
            .expect("health");
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.expect("request");
                let mut request = [0; 8192];
                let size = stream.read(&mut request).await.expect("read");
                let request = String::from_utf8_lossy(&request[..size]).to_ascii_lowercase();
                assert!(request.contains("get /v1/health http/1.1"));
                assert!(request.contains(&format!("authorization: bearer {}", "z".repeat(64))));
                let header = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).await.expect("headers");
                stream.write_all(&body).await.expect("body");
            });
            let closed = repair_accounting_gaps(&config).await.expect("repair");
            server.await.expect("server");
            if version == "incompatible" {
                assert_eq!(closed, None);
                assert_eq!(store.open_daemon_unreachable_intervals().expect("count"), 1);
            } else {
                assert_eq!(closed, Some(2), "hook and abandoned fork gaps are closed");
            }
        }
        assert_eq!(store.open_daemon_unreachable_intervals().expect("count"), 0);

        let settled = 1 + hzr_core::FORK_PRODUCER_PENDING_GRACE_SECS;
        let snapshot = store.snapshot(settled).expect("snapshot");
        assert_eq!(
            snapshot.open_intervals, 0,
            "the abandoned fork gap is closed as historical loss"
        );
        assert_eq!(snapshot.fork_producer_missing_operations, 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn doctor_fix_defers_legacy_migration_when_a_subtree_is_unreadable() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().expect("fixture");
        let root = fixture.path().join("workspace");
        let blocked = root.join("blocked");
        fs::create_dir_all(root.join(".grepai")).expect("legacy index");
        fs::write(root.join(".grepai/config.yaml"), "version: 1").expect("legacy config");
        fs::create_dir(&blocked).expect("blocked subtree");
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).expect("permissions");
        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        let inaccessible = fs::read_dir(&blocked).is_err();
        let result = if inaccessible {
            Some(repair_legacy_index(&config, &root).await)
        } else {
            None
        };
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o700))
            .expect("restore permissions");
        if let Some(result) = result {
            assert!(result.expect("doctor continues").is_none());
        }
        assert!(root.join(".grepai/config.yaml").is_file());
        assert!(!config.data_dir.exists());
    }

    #[test]
    fn acceptance_gate_doctor_rejects_stale_managed_instructions() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let contract = fixture.path().join("HZR.md");
        let target = fixture.path().join("AGENTS.md");
        fs::write(&contract, "contract").expect("contract fixture");
        instructions::install(Surface::Codex, &target, &contract, false, true)
            .expect("managed instruction fixture");
        let stale = fs::read_to_string(&target)
            .expect("managed instructions")
            .replace("never treat it as", "always treat it as"); // 0.10.0 block wording
        fs::write(&target, stale).expect("stale instructions");

        let result = instruction_health_check("codex_instructions", Surface::Codex, &target);
        assert_eq!(result.status, CheckStatus::Error);
        assert!(result.detail.contains("managed routing policy is stale"));
        assert!(result.detail.contains("hzr init --if-needed"));
    }

    #[tokio::test]
    async fn acceptance_gate_doctor_audits_registered_workspace_direct_engine_mandates() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let current = fixture.path().join("current");
        let fleet = fixture.path().join("fleet");
        let contract = fixture.path().join("HZR.md");
        fs::create_dir_all(&current).expect("current workspace");
        fs::create_dir_all(&fleet).expect("fleet workspace");
        fs::write(&contract, "contract").expect("contract fixture");
        let mut config = Config {
            data_dir: fixture.path().join("data"),
            ..Default::default()
        };
        let workspace = Workspace::discover_managed(
            &fleet,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        .expect("workspace discovery");
        workspace
            .ensure_managed_location()
            .expect("managed placement");
        workspace.register().expect("workspace registration");
        config.activation.mode = hzr_core::ActivationMode::Selected;
        config
            .activation
            .enable(crate::activation::record(&workspace));
        let target = fleet.join("CLAUDE.md");
        fs::write(
            &target,
            "# Rules\nUse Bash: grepai callers important_symbol\n",
        )
        .expect("user instruction fixture");
        instructions::install(Surface::Claude, &target, &contract, false, true)
            .expect("managed instruction fixture");

        let checks = fleet_instruction_health_checks(&config, &current);
        let finding = checks
            .iter()
            .find(|check| check.detail.contains("direct-grepai at line 2"))
            .expect("fleet conflict finding");
        assert_eq!(finding.status, CheckStatus::Error);
        assert!(finding.detail.contains(&target.display().to_string()));
        assert!(finding.detail.contains("remediation:"));
    }

    #[test]
    fn acceptance_gate_doctor_truthfully_marks_user_conflicts_as_manual_only() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let contract = fixture.path().join("HZR.md");
        let target = fixture.path().join("AGENTS.md");
        fs::write(&contract, "contract").expect("contract fixture");
        fs::write(&target, "Run `grepai trace important_symbol`.\n").expect("user rules");
        instructions::install(Surface::Codex, &target, &contract, false, true)
            .expect("managed instruction fixture");

        let result = instruction_health_check("codex_instructions", Surface::Codex, &target);
        assert_eq!(result.status, CheckStatus::Error);
        assert!(
            result
                .detail
                .contains("manually edit the listed user-authored lines")
        );
        assert!(
            result
                .detail
                .contains("`hzr init` intentionally will not rewrite those lines")
        );
        assert!(!result.detail.contains("run `hzr init --if-needed`"));
    }

    #[test]
    fn acceptance_gate_doctor_warns_for_missing_project_contract() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let target = fixture.path().join("AGENTS.md");
        let result = workspace_instruction_health_check(
            "workspace_codex_instructions",
            Surface::Codex,
            &target,
            &crate::fleet_exemption::FleetExemptions::default(),
        );
        assert_eq!(result.status, CheckStatus::Warning);
        assert!(result.detail.contains("managed project contract is absent"));
        assert!(result.detail.contains("hzr init --if-needed"));
    }

    #[test]
    fn current_workspace_honours_auditable_direct_rtk_waiver() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let contract = fixture.path().join("HZR.md");
        let target = fixture.path().join("AGENTS.md");
        fs::write(&contract, "contract").expect("contract fixture");
        fs::write(&target, "Run `rtk cargo test` as the measured baseline.\n")
            .expect("benchmark instruction");
        instructions::install(Surface::Codex, &target, &contract, false, true)
            .expect("managed instruction fixture");
        let policy_dir = fixture.path().join(".hzr");
        fs::create_dir_all(&policy_dir).expect("policy directory");
        fs::write(
            policy_dir.join("policy.toml"),
            r#"schema_version = 1

[[exemption]]
rule = "direct-rtk"
reason = "benchmark-subject"
justification = "This repository measures upstream RTK as the explicit benchmark baseline against the HZR-owned fork."
"#,
        )
        .expect("policy fixture");
        let exemptions = crate::fleet_exemption::load(fixture.path()).expect("valid waiver");

        let result = instruction_health_check_with_exemptions(
            "workspace_codex_instructions",
            Surface::Codex,
            &target,
            &exemptions,
        );

        assert_eq!(result.status, CheckStatus::Warning);
        assert!(result.detail.contains("benchmark-subject"));
        assert!(result.detail.contains("not silently passed"));
    }

    fn index_status(
        initialized: bool,
        vectors: bool,
        symbols: bool,
        repository_graph: bool,
    ) -> IndexStatus {
        IndexStatus {
            placement: IndexPlacement::Missing {
                project_entry: "/tmp/project/.grepai".into(),
                intended_directory: "/tmp/data/workspaces/x/.grepai".into(),
                managed: true,
            },
            initialized,
            vectors_present: vectors,
            symbols_present: symbols,
            repository_graph_present: repository_graph,
            duplicate_index_dirs: Vec::new(),
            unreadable_index_paths: Vec::new(),
            generation: None,
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_doctor_fix_migrates_one_legacy_index_with_a_backup() {
        let fixture = tempfile::tempdir().expect("fixture directory");
        let workspace = fixture.path().join("workspace");
        let legacy = workspace.join(".grepai");
        fs::create_dir_all(&legacy).expect("legacy index directory");
        fs::write(legacy.join("config.yaml"), "version: 1\n").expect("legacy config");
        fs::write(legacy.join("index.gob"), b"vectors").expect("legacy vectors");
        fs::write(legacy.join("symbols.gob"), b"symbols").expect("legacy symbols");
        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        config.ensure_layout().expect("HZR data layout");

        let outcome = repair_legacy_index(&config, &workspace)
            .await
            .expect("doctor repair")
            .expect("legacy repair outcome");
        assert!(matches!(outcome, IndexMigrationOutcome::Applied { .. }));
        let manifest = match outcome {
            IndexMigrationOutcome::Applied { manifest, .. }
            | IndexMigrationOutcome::AlreadyApplied { manifest, .. } => manifest,
        };

        assert!(
            fs::symlink_metadata(workspace.join(".grepai"))
                .expect("managed project link")
                .file_type()
                .is_symlink()
        );
        assert!(std::path::Path::new(&manifest.backup.display).is_dir());
    }

    /// Операторы не должны узнавать о холодном индексе только из warning'а context plan.
    #[test]
    fn test_doctor_warns_when_semantic_index_is_not_initialized() {
        let check = index_readiness_check(&index_status(false, false, false, false));
        assert_eq!(check.name, "index_readiness");
        assert_eq!(check.status, CheckStatus::Warning);
        assert!(
            check.detail.contains("hzr index init"),
            "remediation must name index init, got: {}",
            check.detail
        );
    }

    #[test]
    fn test_doctor_warns_when_semantic_index_artifacts_are_incomplete() {
        let check = index_readiness_check(&index_status(true, false, false, false));
        assert_eq!(check.status, CheckStatus::Warning);
        assert!(
            check.detail.contains("not ready"),
            "detail must say not ready, got: {}",
            check.detail
        );
        assert!(
            check.detail.contains("repository_graph")
                || check.detail.contains("vectors")
                || check.detail.contains("symbols"),
            "detail must name missing artifacts, got: {}",
            check.detail
        );
        assert!(
            check.detail.contains("hzrd") || check.detail.contains("warm"),
            "detail must point at watcher/warm remediation, got: {}",
            check.detail
        );
    }

    #[test]
    fn test_doctor_passes_when_semantic_index_artifacts_are_present() {
        let check = index_readiness_check(&index_status(true, true, true, true));
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(check.detail.contains("ready") || check.detail.contains("present"));
    }

    #[test]
    fn test_doctor_accepts_the_dispatch_init_and_observer_hooks() {
        let status = crate::adoption::HookStatus {
            settings_path: "/tmp/settings.json".into(),
            hzr_entries: 7,
            rtk_entries: 0,
            external_icm_entries: 0,
            installed: true,
            conflict: false,
            native_tool_mode: Some(crate::adoption::NativeToolMode::Steer),
            missing_hzr_identities: Vec::new(),
            duplicate_hzr_identities: Vec::new(),
            altered_hzr_identities: Vec::new(),
        };

        let check = hook_ownership_check(status);
        assert_eq!(check.status, CheckStatus::Pass);
        assert!(check.detail.contains("observer"));
    }

    #[test]
    fn acceptance_gate_doctor_fails_on_host_grant_propagation_drift() {
        let directory = tempfile::tempdir().expect("fixture directory");
        let config = Config {
            data_dir: directory.path().to_path_buf(),
            ..Config::default()
        };
        let ledger_path = config.data_dir.join("ledger/hzr.sqlite");
        let ledger = Ledger::open(&ledger_path).expect("ledger");
        let command = "hzr stats --accounting-version all";
        let evasion = EvasionAttribution {
            class: EvasionClass::E9DiagnosticBypass,
            wrapper_depth: 0,
            interpreter: None,
            path_form: EvasionPathForm::Bare,
            stage_count: 1,
            hatch_marker: false,
            avoidable: true,
            tier: EnforcementTier::T2DenyWithPrescription,
            fidelity_reason: None,
            fidelity_validation: FidelityValidation::NotRequested,
        };
        ledger
            .record_operation_attributed_with_detail(
                command,
                command,
                8,
                8,
                1,
                DetailedOperationAttribution {
                    attribution: OperationAttribution {
                        project_path: directory.path().to_str().expect("UTF-8 path"),
                        agent: Some("claude-code"),
                        session_id: Some("granted-session"),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Bypassed,
                    },
                    detail: None,
                    evasion: Some(&evasion),
                    host_grant_applied: true,
                },
            )
            .expect("granted operation");
        ledger
            .record_policy_event(PolicyEvent {
                project_path: directory.path().to_str().expect("UTF-8 path"),
                agent: Some("claude-code"),
                session_id: Some("granted-session"),
                evasion,
                decision: PolicyDecision::Ask,
                replacement_family: Some("stats"),
                command_identity: Some(command),
            })
            .expect("approval refusal");

        let result = host_permission_grant_propagation_check(&config);
        assert_eq!(result.status, CheckStatus::Error);
        assert!(result.detail.contains("1 command/session pair"));
        assert!(result.detail.contains("host-approved"));
    }

    fn registration(client: Client, pinned: Option<&str>) -> ClientMcpStatus {
        ClientMcpStatus {
            client,
            path: std::path::PathBuf::from("/tmp/config"),
            config_exists: true,
            registered: true,
            command: Some("/opt/hzr/bin/hzr".into()),
            args: vec!["mcp".into(), "serve".into()],
            direct_icm_registrations: 0,
            pinned_workspace: pinned.map(str::to_owned),
            workspace_binding_capability: client.workspace_binding_capability(),
            registration_scope: RegistrationScope::UserFallback,
            lifecycle: "client_managed_stdio",
            started_by_init: false,
        }
    }

    /// An unpinned registration means the memory namespace is whatever directory the client
    /// launched from. That produced the worst observed failure — the desktop app launches
    /// from `/`, so its stores were unreachable from the repository they described — and
    /// nothing reported it, because a registration was judged only on being present.
    #[test]
    fn test_doctor_reports_an_unpinned_client_workspace() {
        let workspace = std::path::Path::new("/Users/andrew/code/app");
        let pinned = workspace_binding_check(
            &[registration(
                Client::ClaudeDesktop,
                Some("/Users/andrew/code/app"),
            )],
            workspace,
        );
        assert_eq!(pinned.status, CheckStatus::Pass);

        let unpinned =
            workspace_binding_check(&[registration(Client::ClaudeDesktop, None)], workspace);
        assert_eq!(unpinned.status, CheckStatus::Warning);
        assert!(
            unpinned.detail.contains("--workspace") && unpinned.detail.contains("--apply"),
            "the warning must name the apply fix, got: {}",
            unpinned.detail
        );
        assert!(
            unpinned.detail.contains("claude-desktop"),
            "the warning must name the client, got: {}",
            unpinned.detail
        );
    }

    #[test]
    fn test_doctor_rejects_a_pinned_workspace_other_than_the_current_project() {
        let check = workspace_binding_check(
            &[registration(
                Client::Codex,
                Some("/Users/andrew/code/other"),
            )],
            std::path::Path::new("/Users/andrew/code/app"),
        );

        assert_eq!(check.status, CheckStatus::Error);
        assert!(check.detail.contains("workspace mismatch"));
        assert!(check.detail.contains("codex=/Users/andrew/code/other"));
        assert!(check.detail.contains("expected /Users/andrew/code/app"));
    }

    #[test]
    fn acceptance_gate_desktop_selection_is_unavailable_not_a_project_scope_error() {
        let workspace = std::path::Path::new("/Users/andrew/code/app");
        let desktop = registration(
            Client::ClaudeDesktop,
            Some("/Users/andrew/code/selected-elsewhere"),
        );
        let check = workspace_binding_check(std::slice::from_ref(&desktop), workspace);
        let binding = crate::client_config::evaluate_workspace_binding(&desktop, workspace);

        assert_eq!(check.status, CheckStatus::Warning);
        assert!(check.detail.contains("unavailable_for_this_workspace"));
        assert_eq!(
            binding.availability,
            crate::client_config::WorkspaceAvailability::UnavailableForThisWorkspace
        );
        assert!(
            binding
                .action
                .contains("or use the workspace-pinned HZR CLI")
        );
    }

    #[test]
    fn acceptance_gate_global_codec_states_never_claim_host_replacement() {
        let desktop = registration(Client::ClaudeDesktop, Some("/work/app"));
        let bindings = [crate::client_config::evaluate_workspace_binding(
            &desktop,
            std::path::Path::new("/work/app"),
        )];
        let coverage = response_codec_coverage(
            &bindings,
            CodecInstructionSurfaces {
                workspace_active: true,
                claude: true,
                codex: true,
            },
            std::path::Path::new("/work/app"),
        );

        assert_eq!(coverage.len(), 3);
        assert!(
            coverage
                .iter()
                .all(|item| !item.global_response_replacement_confirmed)
        );
        assert!(
            coverage
                .iter()
                .all(|item| !item.global_response_token_credit_eligible)
        );
        assert!(coverage.iter().any(|item| {
            item.client == "claude-code"
                && item.state == hzr_codec::ResponseCodecCoverageState::Instructed
        }));
    }

    #[test]
    fn acceptance_gate_codec_instructions_are_unavailable_when_disabled_or_missing() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let missing = audited_codec_instruction_surfaces(
            hzr_core::ActivationMode::Selected,
            true,
            directory.path(),
        );
        assert!(missing.workspace_active);
        assert!(!missing.claude);
        assert!(!missing.codex);
        let missing_coverage = response_codec_coverage(&[], missing, directory.path());
        assert!(
            missing_coverage
                .iter()
                .filter(|item| item.client != "claude-desktop")
                .all(
                    |item| item.state == hzr_codec::ResponseCodecCoverageState::Unavailable
                        && item.mechanism == "missing_or_stale_managed_instruction"
                )
        );

        let disabled = audited_codec_instruction_surfaces(
            hzr_core::ActivationMode::Selected,
            false,
            directory.path(),
        );
        let coverage = response_codec_coverage(&[], disabled, directory.path());
        assert!(
            coverage
                .iter()
                .filter(|item| item.client != "claude-desktop")
                .all(
                    |item| item.state == hzr_codec::ResponseCodecCoverageState::Unavailable
                        && item.mechanism == "workspace_activation_disabled"
                )
        );
    }

    #[test]
    fn acceptance_gate_codec_instructions_require_current_audited_surfaces() {
        let directory = tempfile::tempdir().expect("temporary workspace");
        let contract = directory.path().join("HZR.md");
        fs::write(&contract, "canonical contract\n").expect("contract");
        instructions::install(
            Surface::Claude,
            &directory.path().join("CLAUDE.md"),
            &contract,
            false,
            true,
        )
        .expect("Claude instructions");
        instructions::install(
            Surface::Codex,
            &directory.path().join("AGENTS.md"),
            &contract,
            false,
            true,
        )
        .expect("Codex instructions");

        let audited = audited_codec_instruction_surfaces(
            hzr_core::ActivationMode::Selected,
            true,
            directory.path(),
        );
        assert!(audited.claude);
        assert!(audited.codex);

        fs::write(directory.path().join("AGENTS.md"), "stale\n").expect("stale surface");
        let stale = audited_codec_instruction_surfaces(
            hzr_core::ActivationMode::Selected,
            true,
            directory.path(),
        );
        assert!(stale.claude);
        assert!(!stale.codex);
    }

    #[test]
    fn project_codex_registration_takes_precedence_over_stale_global_codex_pin() {
        let workspace = std::path::Path::new("/Users/andrew/code/app");
        let statuses = effective_workspace_mcp_statuses(
            vec![
                registration(Client::Codex, Some("/Users/andrew/code/other")),
                registration(Client::ClaudeDesktop, Some("/Users/andrew/code/app")),
            ],
            Some(registration(Client::Codex, Some("/Users/andrew/code/app"))),
            None,
        );
        let check = workspace_binding_check(&statuses, workspace);
        assert_eq!(check.status, CheckStatus::Pass);
    }

    #[tokio::test]
    async fn a_source_tree_contract_is_never_written_across_the_fleet() {
        let fixture = tempfile::tempdir().expect("fixture");
        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        let checkout_contract = fixture.path().join("HZR.md");
        fs::write(&checkout_contract, "contract").expect("contract fixture");
        assert!(!contract_is_portable(&checkout_contract));

        let report = reconcile_fleet_contracts(
            &config,
            &checkout_contract,
            fixture.path(),
            /* dry_run */ false,
            false,
        )
        .await;
        assert!(
            report.refused.is_some(),
            "a checkout-local contract path is unreadable from any other workspace"
        );
        assert!(report.rewritten.is_empty());

        // The same request may still be planned: a plan writes nothing.
        let planned =
            reconcile_fleet_contracts(&config, &checkout_contract, fixture.path(), true, false)
                .await;
        assert!(planned.refused.is_none());
    }

    // 0.11.1 (heAdz0r/hzr#22): `hzr doctor --fix` undoes grepai's `.gitignore` append and
    // nothing else.
    #[test]
    fn workspace_hygiene_restores_only_the_grepai_gitignore_append() {
        let fixture = tempfile::tempdir().expect("fixture");
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).expect("repo");
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(["-c", "user.email=t@example.com", "-c", "user.name=t"])
                .args(args)
                .current_dir(&repo)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        fs::write(repo.join(".gitignore"), "target/\n").expect("gitignore");
        git(&["add", ".gitignore"]);
        git(&["commit", "-qm", "init"]);
        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };

        fs::write(repo.join(".gitignore"), "target/\n.grepai/\n").expect("grepai append");
        let plan =
            crate::diagnostics::repair_workspace_hygiene(&config, &repo, true).expect("dry run");
        assert!(plan.restored_gitignore && plan.changed());
        assert_eq!(
            fs::read_to_string(repo.join(".gitignore")).expect("read"),
            "target/\n.grepai/\n",
            "a dry run writes nothing"
        );
        let fixed =
            crate::diagnostics::repair_workspace_hygiene(&config, &repo, false).expect("fix");
        assert!(fixed.restored_gitignore);
        assert_eq!(
            fs::read_to_string(repo.join(".gitignore")).expect("read"),
            "target/\n"
        );
        let again = crate::diagnostics::repair_workspace_hygiene(&config, &repo, false)
            .expect("second fix");
        assert!(!again.restored_gitignore, "a second run changes nothing");

        // The owner's own edit is left alone.
        fs::write(repo.join(".gitignore"), "target/\ndist/\n.grepai/\n").expect("owner edit");
        let owner = crate::diagnostics::repair_workspace_hygiene(&config, &repo, false)
            .expect("owner edit run");
        assert!(!owner.restored_gitignore);
        assert_eq!(
            fs::read_to_string(repo.join(".gitignore")).expect("read"),
            "target/\ndist/\n.grepai/\n"
        );

        // A committed `.grepai/` line is a choice already made.
        fs::write(repo.join(".gitignore"), "target/\n.grepai/\n").expect("commit fixture");
        git(&["commit", "-qam", "ignore grepai"]);
        let committed = crate::diagnostics::repair_workspace_hygiene(&config, &repo, false)
            .expect("committed run");
        assert!(!committed.restored_gitignore);
    }

    // 0.11.2: `.grepai` stayed untracked and not excluded while `workspace_hygiene` passed. The
    // link points at the canonical data root, and a data_dir spelled through a symlinked alias
    // (`/tmp` vs `/private/tmp`, a moved home) never matched it textually.
    #[cfg(unix)]
    #[test]
    fn workspace_hygiene_flags_a_managed_link_through_a_non_canonical_data_dir() {
        let fixture = tempfile::tempdir().expect("fixture");
        let repo = fixture.path().join("repo");
        fs::create_dir_all(&repo).expect("repo");
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .status()
            .expect("git");
        assert!(status.success());
        let real_data = fixture.path().join("data-real");
        let store = real_data.join("workspaces/repository/worktree/index/grepai");
        fs::create_dir_all(&store).expect("managed store");
        let alias = fixture.path().join("data-alias");
        std::os::unix::fs::symlink(&real_data, &alias).expect("data alias");
        let canonical_store = fs::canonicalize(&store).expect("canonical store");
        std::os::unix::fs::symlink(&canonical_store, repo.join(".grepai")).expect("link");
        let config = Config {
            data_dir: alias,
            ..Config::default()
        };

        let plan = super::repair_workspace_hygiene(&config, &repo, true).expect("dry run");
        assert_eq!(plan.excluded, vec!["/.grepai".to_owned()]);
        let finding = super::workspace_hygiene_check(&config, &repo);
        assert_eq!(finding.status, CheckStatus::Warning, "{}", finding.detail);
        assert!(finding.detail.contains("/.grepai"), "{}", finding.detail);

        let fixed = super::repair_workspace_hygiene(&config, &repo, false).expect("fix");
        assert_eq!(fixed.excluded, vec!["/.grepai".to_owned()]);
        let exclude = repo.join(".git/info/exclude");
        let after_fix = fs::read_to_string(&exclude).expect("exclude");
        assert_eq!(
            after_fix.lines().filter(|line| *line == "/.grepai").count(),
            1
        );
        let again = super::repair_workspace_hygiene(&config, &repo, false).expect("again");
        assert!(!again.changed(), "a second fix changes nothing");
        assert_eq!(fs::read_to_string(&exclude).expect("exclude"), after_fix);
        let healthy = super::workspace_hygiene_check(&config, &repo);
        assert_eq!(healthy.status, CheckStatus::Pass, "{}", healthy.detail);
    }

    #[tokio::test]
    async fn cross_workspace_audit_preserves_tracked_shared_contracts() {
        let fixture = tempfile::tempdir().expect("fixture");
        let current = fixture.path().join("current");
        let fleet = fixture.path().join("fleet");
        fs::create_dir_all(&current).expect("current workspace");
        fs::create_dir_all(&fleet).expect("fleet workspace");
        let status = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&fleet)
            .status()
            .expect("git init");
        assert!(status.success());

        let contract = fixture.path().join("HZR.md");
        fs::write(&contract, "contract").expect("contract fixture");
        let target = fleet.join("AGENTS.md");
        instructions::install(Surface::Codex, &target, &contract, false, true)
            .expect("managed instruction fixture");
        let status = std::process::Command::new("git")
            .args(["add", "AGENTS.md"])
            .current_dir(&fleet)
            .status()
            .expect("git add");
        assert!(status.success());

        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        let workspace = Workspace::discover_managed(
            &fleet,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        .expect("workspace discovery");
        workspace.register().expect("workspace registration");

        let checks = fleet_instruction_health_checks(&config, &current);
        assert!(
            checks
                .iter()
                .all(|check| check.name != "fleet_stale_managed_contracts"),
            "repository-owned shared contracts must not poison another workspace's doctor"
        );
    }

    #[tokio::test]
    async fn fleet_reconcile_creates_all_surfaces_only_for_registered_workspaces() {
        let fixture = tempfile::tempdir().expect("fixture");
        let workspace = fixture.path().join("registered");
        let unregistered = fixture.path().join("unregistered");
        fs::create_dir_all(&workspace).expect("registered root");
        fs::create_dir_all(&unregistered).expect("unregistered root");
        let contract = fixture.path().join("current/share/hzr/HZR.md");
        fs::create_dir_all(contract.parent().expect("contract parent")).expect("bundle layout");
        fs::write(&contract, "contract").expect("contract fixture");
        let binary = fixture.path().join("bin/hzr");
        fs::create_dir_all(binary.parent().expect("binary parent")).expect("binary layout");
        fs::write(&binary, "binary").expect("binary fixture");
        let mut config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        let discovered = Workspace::discover_managed(
            &workspace,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        .expect("workspace discovery");
        discovered.register().expect("workspace registration");
        config.activation.mode = hzr_core::ActivationMode::Selected;
        config
            .activation
            .enable(crate::activation::record(&discovered));
        let deep_duplicate =
            workspace.join("vendor/deep/tree/that/default/reconcile/must/not/walk/.grepai");
        fs::create_dir_all(&deep_duplicate).expect("deep duplicate sentinel");
        fs::write(deep_duplicate.join("config.yaml"), "version: 1\n")
            .expect("deep duplicate config");

        // 0.10.1: the project Codex pin is written only where Codex is installed
        crate::client_config::CODEX_PRESENT_FOR_TEST.with(|present| present.set(Some(false)));
        let without_codex =
            reconcile_fleet_contracts(&config, &contract, &binary, true, false).await;
        assert!(
            without_codex
                .project_codex_mcp
                .iter()
                .all(|item| !item.changed)
        );
        crate::client_config::CODEX_PRESENT_FOR_TEST.with(|present| present.set(Some(true)));

        let planned = reconcile_fleet_contracts(&config, &contract, &binary, true, false).await;
        assert_eq!(planned.workspaces_scanned, 1);
        assert_eq!(planned.legacy_index_audit, "not_requested");
        assert!(planned.legacy_indexes.is_empty());
        assert_eq!(
            planned
                .project_codex_mcp
                .iter()
                .filter(|item| item.changed)
                .count(),
            1
        );
        assert_eq!(planned.completion_check().status, CheckStatus::Error);
        assert!(!workspace.join("CLAUDE.md").exists());
        assert!(!workspace.join("AGENTS.md").exists());
        assert!(!workspace.join(".codex/config.toml").exists());

        let applied = reconcile_fleet_contracts(&config, &contract, &binary, false, false).await;
        assert!(applied.refused.is_none());
        assert_eq!(applied.completion_check().status, CheckStatus::Pass);
        assert!(instructions::is_installed(&workspace.join("CLAUDE.md")).expect("Claude audit"));
        assert!(instructions::is_installed(&workspace.join("AGENTS.md")).expect("Codex audit"));
        let mcp =
            crate::client_config::status(Client::Codex, &workspace.join(".codex/config.toml"))
                .expect("project MCP status");
        assert!(mcp.registered);
        let canonical_workspace = workspace.canonicalize().expect("canonical workspace");
        assert_eq!(
            mcp.pinned_workspace.as_deref(),
            Some(canonical_workspace.to_string_lossy().as_ref())
        );
        assert!(!unregistered.join("CLAUDE.md").exists());
        assert!(!unregistered.join("AGENTS.md").exists());
        assert!(!unregistered.join(".codex/config.toml").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fleet_reconcile_rejects_a_registered_root_that_now_resolves_elsewhere() {
        let fixture = tempfile::tempdir().expect("fixture");
        let workspace = fixture.path().join("workspace");
        let moved = fixture.path().join("moved-workspace");
        let outside = fixture.path().join("outside");
        fs::create_dir_all(&workspace).expect("workspace root");
        fs::create_dir_all(&outside).expect("outside root");
        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        let discovered = Workspace::discover_managed(
            &workspace,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        .expect("workspace discovery");
        discovered.register().expect("workspace registration");
        fs::rename(&workspace, &moved).expect("move registered root");
        std::os::unix::fs::symlink(&outside, &workspace).expect("replace root with symlink");
        let contract = fixture.path().join("current/share/hzr/HZR.md");
        fs::create_dir_all(contract.parent().expect("contract parent")).expect("bundle layout");
        fs::write(&contract, "contract").expect("contract fixture");
        let binary = fixture.path().join("bin/hzr");
        fs::create_dir_all(binary.parent().expect("binary parent")).expect("binary layout");
        fs::write(&binary, "binary").expect("binary fixture");

        let report = reconcile_fleet_contracts(&config, &contract, &binary, false, false).await;

        assert_eq!(report.workspace_errors.len(), 1);
        assert!(report.workspace_errors[0].error.contains("identity"));
        assert!(!outside.join("CLAUDE.md").exists());
        assert!(!outside.join("AGENTS.md").exists());
        assert!(!outside.join(".codex/config.toml").exists());
    }

    // 0.11.4: a `Degraded` daemon check names the engine and its remedy.
    #[test]
    fn degraded_daemon_detail_names_the_engine_and_remedy() {
        let engine = |name: &str, state, detail: &str| hzr_protocol::EngineHealth {
            name: name.into(),
            version: None,
            state,
            detail: Some(detail.into()),
        };
        use super::{EngineState, degraded_engines_detail};
        let detail = degraded_engines_detail(&[
            engine(
                "grepai",
                EngineState::Degraded,
                "0 active watcher(s), 2 failed",
            ),
            engine("icm", EngineState::Ready, "ready"),
            engine("rtk", EngineState::Degraded, "Unavailable"),
        ]);
        assert_eq!(
            detail,
            "; grepai degraded: 0 active watcher(s), 2 failed; run `hzr doctor --fix` to clear failed index watchers; rtk degraded: Unavailable"
        );
        assert_eq!(
            degraded_engines_detail(&[engine("icm", EngineState::Ready, "ready")]),
            ""
        );
    }

    // 0.11.4: a temp-directory cleaner removes the repository but leaves HZR's `.grepai`
    // link. The registration used to fail reconciliation forever as an identity mismatch.
    #[cfg(unix)]
    #[tokio::test]
    async fn fleet_reconcile_prunes_a_root_vacated_down_to_the_index_link() {
        let fixture = tempfile::tempdir().expect("fixture");
        let workspace = fixture.path().join("scratch");
        fs::create_dir_all(&workspace).expect("workspace root");
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(&workspace)
                .status()
                .expect("git init")
                .success()
        );
        let config = Config {
            data_dir: fixture.path().canonicalize().expect("fixture").join("data"),
            ..Config::default()
        };
        let discovered = Workspace::discover_managed(
            &workspace,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        .expect("workspace discovery");
        discovered.register().expect("workspace registration");
        std::os::unix::fs::symlink(&discovered.index.directory, workspace.join(".grepai"))
            .expect("managed index link");
        let registry = discovered
            .index
            .directory
            .ancestors()
            .nth(2)
            .expect("registry directory")
            .to_path_buf();
        assert!(registry.join("workspace.json").is_file());
        fs::remove_dir_all(workspace.join(".git")).expect("cleaner removes the repository");
        let contract = fixture.path().join("current/share/hzr/HZR.md");
        fs::create_dir_all(contract.parent().expect("contract parent")).expect("bundle layout");
        fs::write(&contract, "contract").expect("contract fixture");
        let binary = fixture.path().join("bin/hzr");
        fs::create_dir_all(binary.parent().expect("binary parent")).expect("binary layout");
        fs::write(&binary, "binary").expect("binary fixture");

        let planned = reconcile_fleet_contracts(&config, &contract, &binary, true, false).await;
        assert!(
            planned.workspace_errors.is_empty(),
            "{:?}",
            planned.workspace_errors
        );
        assert_eq!(planned.stale_registrations.len(), 1);
        assert_eq!(planned.stale_registrations[0].state, "would_prune");
        assert!(registry.is_dir(), "a dry run prunes nothing");

        let applied = reconcile_fleet_contracts(&config, &contract, &binary, false, false).await;
        assert!(
            applied.workspace_errors.is_empty(),
            "{:?}",
            applied.workspace_errors
        );
        assert_eq!(applied.stale_registrations[0].state, "pruned");
        assert!(!registry.exists());
        assert!(fs::symlink_metadata(workspace.join(".grepai")).is_err());
        assert!(
            workspace.is_dir(),
            "the emptied root belongs to whoever created it"
        );

        let again = reconcile_fleet_contracts(&config, &contract, &binary, false, false).await;
        assert_eq!(again.completion_check().status, CheckStatus::Pass);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fleet_reconcile_refuses_symlinked_instruction_and_codex_targets() {
        let fixture = tempfile::tempdir().expect("fixture");
        let workspace = fixture.path().join("workspace");
        let outside = fixture.path().join("outside");
        fs::create_dir_all(&workspace).expect("workspace root");
        fs::create_dir_all(&outside).expect("outside root");
        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        let discovered = Workspace::discover_managed(
            &workspace,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        .expect("workspace discovery");
        discovered.register().expect("workspace registration");
        let outside_agents = outside.join("AGENTS.md");
        let outside_codex = outside.join("codex");
        fs::create_dir_all(&outside_codex).expect("outside Codex directory");
        fs::write(&outside_agents, "outside agents sentinel\n").expect("outside agents");
        fs::write(outside_codex.join("config.toml"), "outside_codex = true\n")
            .expect("outside Codex config");
        std::os::unix::fs::symlink(&outside_agents, workspace.join("AGENTS.md"))
            .expect("symlinked instruction target");
        std::os::unix::fs::symlink(&outside_codex, workspace.join(".codex"))
            .expect("symlinked Codex directory");
        let contract = fixture.path().join("current/share/hzr/HZR.md");
        fs::create_dir_all(contract.parent().expect("contract parent")).expect("bundle layout");
        fs::write(&contract, "contract").expect("contract fixture");
        let binary = fixture.path().join("bin/hzr");
        fs::create_dir_all(binary.parent().expect("binary parent")).expect("binary layout");
        fs::write(&binary, "binary").expect("binary fixture");

        let report = reconcile_fleet_contracts(&config, &contract, &binary, false, false).await;

        assert!(report.rewritten.iter().any(|entry| {
            entry.path.ends_with("AGENTS.md")
                && entry
                    .error
                    .as_deref()
                    .is_some_and(|error| error.contains("symlink"))
        }));
        assert!(report.project_codex_mcp.iter().any(|entry| {
            entry
                .error
                .as_deref()
                .is_some_and(|error| error.contains("symlink"))
        }));
        assert_eq!(
            fs::read_to_string(&outside_agents).expect("outside agents unchanged"),
            "outside agents sentinel\n"
        );
        assert_eq!(
            fs::read_to_string(outside_codex.join("config.toml")).expect("outside Codex unchanged"),
            "outside_codex = true\n"
        );
    }

    #[tokio::test]
    async fn fleet_reconcile_prunes_claude_scratch_workspace_via_ephemeral_predicate() {
        let fixture = tempfile::tempdir().expect("fixture");
        let scratch = fixture.path().join("Claude/scratch-workspaces/session-1");
        fs::create_dir_all(&scratch).expect("scratch workspace");
        let config = Config {
            data_dir: fixture.path().canonicalize().expect("fixture").join("data"),
            ..Config::default()
        };
        let discovered = Workspace::discover_managed(
            &scratch,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        .expect("scratch discovery");
        discovered.register().expect("scratch registration");
        let contract = fixture.path().join("current/share/hzr/HZR.md");
        fs::create_dir_all(contract.parent().expect("contract parent")).expect("bundle layout");
        fs::write(&contract, "contract").expect("contract fixture");
        let binary = fixture.path().join("bin/hzr");
        fs::create_dir_all(binary.parent().expect("binary parent")).expect("binary layout");
        fs::write(&binary, "binary").expect("binary fixture");

        let report = reconcile_fleet_contracts(&config, &contract, &binary, false, false).await;
        assert!(
            report.workspace_errors.is_empty(),
            "{:?}",
            report.workspace_errors
        );
        assert_eq!(report.workspaces_scanned, 0);
        assert_eq!(report.stale_registrations.len(), 1);
        assert_eq!(report.stale_registrations[0].state, "pruned");
    }

    #[tokio::test]
    async fn fleet_migration_reports_duplicates_without_mutating_them() {
        let fixture = tempfile::tempdir().expect("fixture");
        let workspace = fixture.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace root");
        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        let discovered = Workspace::discover_managed(
            &workspace,
            Path::new("git"),
            &config.data_dir,
            Deadlines::default().version,
        )
        .await
        .expect("workspace discovery");
        discovered.register().expect("workspace registration");
        let legacy = workspace.join(".grepai");
        let duplicate = workspace.join("nested/.grepai");
        fs::create_dir_all(&legacy).expect("root legacy index");
        fs::create_dir_all(&duplicate).expect("nested duplicate");
        fs::write(legacy.join("config.yaml"), "version: 1\n").expect("root config");
        fs::write(duplicate.join("config.yaml"), "version: 1\n").expect("duplicate config");
        let contract = fixture.path().join("current/share/hzr/HZR.md");
        fs::create_dir_all(contract.parent().expect("contract parent")).expect("bundle layout");
        fs::write(&contract, "contract").expect("contract fixture");
        let binary = fixture.path().join("bin/hzr");
        fs::create_dir_all(binary.parent().expect("binary parent")).expect("binary layout");
        fs::write(&binary, "binary").expect("binary fixture");

        let report = reconcile_fleet_contracts(&config, &contract, &binary, true, true).await;
        assert_eq!(report.legacy_index_audit, "full");
        let action = report.legacy_indexes.first().expect("legacy action");
        assert_eq!(action.state, "blocked_duplicates");
        assert_eq!(
            action.required_action,
            Some("archive_or_remove_confirmed_duplicates")
        );
        assert_eq!(
            action.duplicate_paths,
            vec![duplicate.canonicalize().expect("canonical duplicate")]
        );
        assert!(legacy.is_dir());
        assert!(duplicate.is_dir());
        assert_eq!(report.completion_check().status, CheckStatus::Error);
        assert!(action.resolution_commands.iter().any(|command| {
            command
                .arguments
                .iter()
                .any(|argument| argument == "archive-index")
        }));
    }

    #[test]
    fn a_bundled_contract_is_portable_across_the_fleet() {
        let fixture = tempfile::tempdir().expect("fixture");
        let bundled = fixture.path().join("current/share/hzr/HZR.md");
        fs::create_dir_all(bundled.parent().expect("parent")).expect("bundle layout");
        fs::write(&bundled, "contract").expect("contract fixture");
        assert!(contract_is_portable(&bundled));
    }

    #[test]
    fn project_claude_code_scope_takes_precedence_over_stale_global_claude_pin() {
        let workspace = std::path::Path::new("/Users/andrew/code/app");
        let statuses = effective_workspace_mcp_statuses(
            vec![
                registration(Client::ClaudeCode, Some("/Users/andrew/code/other")),
                registration(Client::Codex, Some("/Users/andrew/code/app")),
            ],
            None,
            Some(registration(
                Client::ClaudeCode,
                Some("/Users/andrew/code/app"),
            )),
        );
        let check = workspace_binding_check(&statuses, workspace);
        assert_eq!(
            check.status,
            CheckStatus::Pass,
            "the per-project Claude Code scope is what launches here: {}",
            check.detail
        );
    }

    #[test]
    fn install_journal_desired_state_fails_closed_and_names_exact_recovery() {
        let fixture = tempfile::tempdir().expect("fixture");
        let workspace = fixture.path().join("workspace");
        fs::create_dir_all(&workspace).expect("workspace");
        let config_path = fixture.path().join("config.toml");
        let config = Config {
            data_dir: fixture.path().join("data"),
            ..Config::default()
        };
        config.ensure_layout().expect("layout");
        let journal_path = config.data_dir.join("runtime/install-transaction.json");
        let journal = serde_json::json!({
            "schema_version": crate::INSTALL_JOURNAL_SCHEMA_VERSION,
            "state": "recovering",
            "config_path": config_path,
            "workspace": workspace,
            "plan_sha256": "a".repeat(64),
            "planned_stages": crate::INSTALL_STAGES,
            "completed_stages": ["config", "workspace"],
            "attempt": 2
        });
        fs::write(
            &journal_path,
            serde_json::to_vec(&journal).expect("journal JSON"),
        )
        .expect("journal fixture");
        let incomplete = install_transaction_check(&config_path, &config, &workspace);
        assert_eq!(incomplete.status, CheckStatus::Error);
        assert!(incomplete.detail.contains("install --force --workspace"));
        assert!(
            incomplete
                .detail
                .contains(workspace.to_str().expect("workspace"))
        );

        let mut corrupt = journal;
        corrupt["schema_version"] = serde_json::json!(999);
        fs::write(
            &journal_path,
            serde_json::to_vec(&corrupt).expect("journal JSON"),
        )
        .expect("corrupt journal fixture");
        let corrupt = install_transaction_check(&config_path, &config, &workspace);
        assert_eq!(corrupt.status, CheckStatus::Error);
        assert!(
            corrupt
                .detail
                .contains("invalid schema or receipt metadata")
        );

        let incomplete_complete = serde_json::json!({
            "schema_version": crate::INSTALL_JOURNAL_SCHEMA_VERSION,
            "state": "complete",
            "config_path": config_path,
            "workspace": workspace,
            "plan_sha256": "b".repeat(64),
            "planned_stages": crate::INSTALL_STAGES,
            "completed_stages": ["config"],
            "attempt": 1
        });
        fs::write(
            &journal_path,
            serde_json::to_vec(&incomplete_complete).expect("journal JSON"),
        )
        .expect("incomplete complete journal");
        let missing = install_transaction_check(&config_path, &config, &workspace);
        assert_eq!(missing.status, CheckStatus::Error);
        assert!(missing.detail.contains("missing stage receipts"));

        let wrong_workspace = fixture.path().join("other-workspace");
        let wrong_owner = serde_json::json!({
            "schema_version": crate::INSTALL_JOURNAL_SCHEMA_VERSION,
            "state": "complete",
            "config_path": config_path,
            "workspace": wrong_workspace,
            "plan_sha256": "c".repeat(64),
            "planned_stages": crate::INSTALL_STAGES,
            "completed_stages": crate::INSTALL_STAGES,
            "attempt": 1
        });
        fs::write(
            &journal_path,
            serde_json::to_vec(&wrong_owner).expect("journal JSON"),
        )
        .expect("wrong owner journal");
        let wrong = install_transaction_check(&config_path, &config, &workspace);
        assert_eq!(wrong.status, CheckStatus::Pass);
        assert!(wrong.detail.contains("complete global"));
        assert!(wrong.detail.contains("other-workspace"));

        let incomplete_wrong_owner = serde_json::json!({
            "schema_version": crate::INSTALL_JOURNAL_SCHEMA_VERSION,
            "state": "recovering",
            "config_path": config_path,
            "workspace": wrong_workspace,
            "plan_sha256": "d".repeat(64),
            "planned_stages": crate::INSTALL_STAGES,
            "completed_stages": ["config"],
            "attempt": 2
        });
        fs::write(
            &journal_path,
            serde_json::to_vec(&incomplete_wrong_owner).expect("journal JSON"),
        )
        .expect("incomplete wrong owner journal");
        let incomplete_wrong = install_transaction_check(&config_path, &config, &workspace);
        assert_eq!(incomplete_wrong.status, CheckStatus::Error);
        assert!(incomplete_wrong.detail.contains("not current config"));
    }

    /// A client with no `hzr` registration at all is not an unpinned one; reporting it here
    /// would duplicate the ownership check and bury the real signal.
    #[test]
    fn test_an_unregistered_client_is_not_reported_as_unpinned() {
        let mut status = registration(Client::Codex, None);
        status.registered = false;

        assert_eq!(
            workspace_binding_check(&[status], std::path::Path::new("/work/app")).status,
            CheckStatus::Pass,
            "only registered servers can have a workspace binding"
        );
    }

    /// Hooks alone do not register the Claude Code MCP server. `hzr mcp status` can report
    /// `claude-code registered=false` while hook ownership looks healthy, and doctor used to
    /// stay silent because the only Claude Code remediation path was the direct-ICM check.
    /// Install never writes that file, so the warning must name `claude mcp add`.
    #[test]
    fn test_doctor_warns_when_claude_code_hzr_mcp_is_absent() {
        let mut absent = registration(Client::ClaudeCode, None);
        absent.registered = false;
        absent.path = std::path::PathBuf::from("/tmp/.claude.json");

        let check = claude_code_mcp_check(&[absent]);
        assert_eq!(check.name, "claude_code_mcp");
        assert_eq!(check.status, CheckStatus::Warning);
        assert!(
            check.detail.contains("claude mcp add"),
            "must name the CLI that mutates Claude Code state, got: {}",
            check.detail
        );
        assert!(
            check.detail.contains("/tmp/.claude.json"),
            "must name the audited path, got: {}",
            check.detail
        );

        let present = claude_code_mcp_check(&[registration(
            Client::ClaudeCode,
            Some("/Users/andrew/code/app"),
        )]);
        assert_eq!(present.status, CheckStatus::Pass);
    }

    #[test]
    fn test_bounded_diagnostic_respects_utf8_boundary() {
        let value = "€".repeat(300);
        let bounded = bounded(&value);

        assert_eq!(bounded.len(), 510);
        assert_eq!(bounded.chars().count(), 170);
    }

    #[test]
    fn test_integration_layout_prefers_relocatable_bundle_engine() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let engines = directory.path().join("engines");
        let integration = engines.join("caveman-code");
        let mut config = Config {
            data_dir: directory.path().join("data"),
            ..Config::default()
        };
        config.engines.directory = Some(engines);

        assert_eq!(integration_layout(&config).root(), integration);
    }

    /// The repair instruction must be the one that actually mutates the file — and it differs
    /// by client, because HZR rewrites Codex and the desktop app but must never rewrite Claude
    /// Code's own state file. A single generic instruction was wrong for whichever client it
    /// did not fit, so each entry now carries its own and the detail line only joins them.
    #[test]
    fn test_direct_icm_repair_names_the_command_that_fits_each_client() {
        assert!(
            Client::Codex
                .direct_icm_remediation()
                .contains("`hzr install --force`")
        );
        assert!(
            Client::Codex.direct_icm_remediation().contains("--apply"),
            "writable clients must name the mcp config apply path"
        );
        assert!(
            Client::ClaudeCode
                .direct_icm_remediation()
                .contains("claude mcp remove icm"),
            "HZR never writes this file, so `hzr install` cannot be the fix"
        );

        let detail = direct_icm_registration_detail(&[
            format!(
                "codex (/x, 1 registration(s) — {})",
                Client::Codex.direct_icm_remediation()
            ),
            format!(
                "claude-code (/y, 1 registration(s) — {})",
                Client::ClaudeCode.direct_icm_remediation()
            ),
        ]);
        assert!(detail.contains("`hzr install --force`"));
        assert!(detail.contains("claude mcp remove icm"));
    }

    #[test]
    fn test_bundle_attestation_detects_tampered_runtime() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let root = directory.path().join("current");
        let artifacts = [
            "bin/hzr",
            "bin/hzrd",
            "engines/rtk",
            "engines/grepai",
            "engines/icm",
            "runtime/node/bin/node",
            "engines/caveman-code/bridge.mjs",
            "share/hzr/HZR.md",
            "share/hzr/agent-capabilities.json",
            "share/hzr/skills/hzr-tdd/SKILL.md",
            "share/hzr/skills/hzr-tdd/references/testing-patterns.md",
        ];
        let mut manifest = String::new();
        for relative in artifacts {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("artifact parent"))
                .expect("artifact directory");
            fs::write(&path, relative.as_bytes()).expect("artifact");
            let digest = hex::encode(Sha256::digest(relative.as_bytes()));
            manifest.push_str(&format!("{digest}  ./{relative}\n"));
        }
        fs::write(root.join("share/hzr/BUNDLE_MANIFEST.sha256"), manifest).expect("manifest");
        let mut config = Config::default();
        config.engines.directory = Some(root.join("engines"));

        let checks = attest_active_bundle(&config);
        assert!(checks.iter().all(|check| check.status == CheckStatus::Pass));
        assert!(
            checks
                .iter()
                .any(|check| check.name == "bundle_hzr_tdd_skill")
        );
        assert!(
            checks
                .iter()
                .any(|check| check.name == "bundle_hzr_tdd_patterns")
        );

        fs::write(root.join("engines/icm"), b"tampered").expect("tamper fixture");
        let checks = attest_active_bundle(&config);
        let icm = checks
            .iter()
            .find(|check| check.name == "bundle_icm")
            .expect("ICM attestation");
        assert_eq!(icm.status, CheckStatus::Error);
        assert!(icm.detail.contains("digest mismatch"));
    }
}

#[cfg(test)]
mod embedding_provider_tests {
    use super::{CheckStatus, EmbedderConfig, embedding_provider_check, parse_embedder_config};

    // 0.10.0: doctor reads the embedder section grepai wrote
    #[test]
    fn embedder_config_is_read_from_grepai_yaml() {
        let yaml = "version: 1\nembedder:\n    provider: ollama\n    model: nomic-embed-text\n    endpoint: http://localhost:11434\n    dimensions: 768\nstore:\n    backend: gob\n";
        assert_eq!(
            parse_embedder_config(yaml),
            Some(EmbedderConfig {
                provider: "ollama".into(),
                model: "nomic-embed-text".into(),
                endpoint: "http://localhost:11434".into(),
            })
        );
        assert_eq!(parse_embedder_config("store:\n    backend: gob\n"), None);
    }

    #[tokio::test]
    async fn unreachable_ollama_is_a_warning_naming_the_fallback() {
        let result = embedding_provider_check(&EmbedderConfig {
            provider: "ollama".into(),
            model: "nomic-embed-text".into(),
            endpoint: "http://127.0.0.1:9".into(),
        })
        .await;
        assert_eq!(result.status, CheckStatus::Warning);
        assert!(
            result.detail.contains("lexical ripgrep"),
            "{}",
            result.detail
        );
        assert!(
            result.detail.contains("ollama pull nomic-embed-text"),
            "{}",
            result.detail
        );
    }
}
