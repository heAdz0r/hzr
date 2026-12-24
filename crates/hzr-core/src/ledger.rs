use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use directories::BaseDirs;
use hzr_protocol::{
    AccountingAttribution, AccountingChannel as EngineAccountingChannel,
    AccountingMeasurement as EngineAccountingMeasurement, AccountingOperationKind,
    AccountingOperationMode, AccountingRoute as EngineAccountingRoute, AccountingStage,
    EnforcementTier, EngineAccountingReceipt, EvasionAttribution, EvasionClass, EvasionInterpreter,
    EvasionPathForm, FidelityReason, FidelityValidation, PolicyDecision, TraceId, Usage,
};

use crate::operation::{
    OperationChannel, OperationMeasurement, OperationRoute, ReplacementCapability,
    classify_operation, first_class_replacement, raw_route_sql_predicate,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::billing::{
    BillingError, EconomicAmount, EconomicScopeSummary, PricingCatalog, ProviderEconomicReceipt,
    ProviderReceiptRecordResult, ReceiptProvenance, SessionEconomicSummary, price_receipt,
    receipt_payload_hash, validate_receipt, validate_receipt_observed_at,
};

// 0.9.1: durable projections for the opt-in agtx Agent Observatory.
pub mod agents;
mod delivery;
mod fleet;
pub use delivery::DeliverySummary;
pub use fleet::{
    FleetDimension, FleetMetrics, FleetOperationGroup, FleetProject, FleetStatsQuery,
    FleetStatsSnapshot,
};

pub const CURRENT_ACCOUNTING_POLICY_VERSION: &str = "privacy_typed_v2";

/// How many subsequent operations of the same session can still count as a reaction to a filter.
///
/// Bounded deliberately: the same command re-issued much later is ordinary work, and an unbounded
/// window would eventually attribute every repeat in a long session to filtering.
pub const RERUN_DETECTION_WINDOW_OPERATIONS: u64 = 8;
const LEGACY_ACCOUNTING_POLICY_VERSION_V1: &str = "privacy_typed_v1";
const IDENTITY_HMAC_UUID_V1: &str = "hmac_sha256_uuid_v1";
const IDENTITY_HMAC_KEY256_V2: &str = "hmac_sha256_key256_v2";
pub const CURRENT_PRODUCER_VERSION: &str = concat!("hzr-core/", env!("CARGO_PKG_VERSION"));

pub struct Ledger {
    connection: Connection,
    /// Путь к файлу SQLite (для замера размера до/после компакции).
    db_path: Option<PathBuf>,
    /// Наличие нормализованной таблицы `project_scopes` в открытой БД.
    has_project_scopes: bool,
}

/// Отчёт о нормализации областей проектов и компакции (`VACUUM`) файла `hzr.sqlite`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LedgerCompactionReport {
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub migrated_rows: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LedgerRecord {
    pub trace_id: TraceId,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub usage: Usage,
    pub turns: u32,
    pub retries: u32,
    pub latency_ms: u64,
    pub outcome: String,
    pub policy_version: String,
    pub cost_microusd: Option<u64>,
    /// Канонический корень workspace; пустая строка — глобальный/исторический чек без атрибуции.
    pub project_path: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct LedgerSummary {
    pub tasks: u64,
    pub accepted: u64,
    pub actual_input_tokens: u64,
    pub actual_output_tokens: u64,
    pub estimated_input_tokens: u64,
    pub cost_microusd: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EfficiencySummary {
    pub operations: u64,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub gross_avoided_tokens_estimated: u64,
    pub regression_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    pub total_execution_ms: u64,
    /// Rows included in the measured reduction ratio plus explicit unmeasured bypasses.
    pub accounted_operations: u64,
    /// Every row observed across measured, unmeasured, and host-native channels **within the
    /// stages the reduction ratio measures**. Delivery and control-plane stages are counted
    /// separately in `stage_excluded_operations`, so this field never silently absorbs them.
    pub total_observed_operations: u64,
    pub native_unaccounted_operations: u64,
    pub unmeasured_bypass_operations: u64,
    /// Repeats of a command the model had already run through a filter.
    ///
    /// The re-run tax was previously assumed to be zero because nothing measured it: if a filtered
    /// result made the model re-issue the same command, the second run's tokens were booked as
    /// ordinary traffic and the reduction ratio never saw a cost. `regression_tokens_estimated`
    /// only catches an operation whose own output grew, which is a different failure.
    pub filter_induced_rerun_operations: u64,
    pub filter_induced_rerun_tokens_estimated: u64,
    /// Rows dropped from the ratio because their stage is `final_delivery` or `control_plane`.
    ///
    /// These operations are real and appear in `by_mode`; they are excluded from the ratio so a
    /// delivery stage cannot double-count the `internal_transport` row that measured it. Without
    /// this counter the two panels use different denominators and nothing reconciles them.
    pub stage_excluded_operations: u64,
    pub stage_excluded_delivered_tokens_estimated: u64,
    pub by_channel: BTreeMap<String, u64>,
    pub by_mode: Vec<OperationModeSummary>,
    pub by_command: Vec<EfficiencyOperationSummary>,
    pub read_pipeline: ReadPipelineSummary,
    pub excluded_legacy_operations: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct HostVisibleEfficiencySummary {
    pub operations: u64,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    /// Rows whose host has no validated visible-output cap. Their raw values remain in the
    /// totals, so the summary is an upper bound and cannot support a monetary claim.
    pub uncapped_operations: u64,
    /// 0.11.2: the per-operation ceiling applied to both sides; `None` when disabled.
    pub ceiling_tokens: Option<u64>,
}

/// 0.11.2: the host output ceiling the fork-core engine applies to its receipts, as tokens.
///
/// Mirrors `rtk::tracking::host_output_ceiling_chars`: `HZR_HOST_OUTPUT_CEILING`, then
/// `BASH_MAX_OUTPUT_LENGTH`, then Claude Code's 30 000-character default; `0` disables it.
/// One model for every row, so historical rows written before the engine capped its
/// receipts are bounded the same way as new ones instead of by a separate 2 KiB guess.
///
/// The ceiling is characters ÷ 4 while the engine counts bytes ÷ 4 of the visible prefix, so for
/// multi-byte output (e.g. Cyrillic) the ledger caps lower than the engine credits — it errs
/// conservative. Each process reads its own environment: a daemon started with another
/// `BASH_MAX_OUTPUT_LENGTH` caps differently, which is why both surfaces report the ceiling.
pub fn host_output_ceiling_tokens() -> Option<u64> {
    const DEFAULT_HOST_OUTPUT_CEILING_CHARS: u64 = 30_000;
    let configured = |name: &str| {
        std::env::var(name)
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
    };
    match configured("HZR_HOST_OUTPUT_CEILING").or_else(|| configured("BASH_MAX_OUTPUT_LENGTH")) {
        Some(0) => None,
        Some(chars) => Some(chars.div_ceil(4)),
        None => Some(DEFAULT_HOST_OUTPUT_CEILING_CHARS.div_ceil(4)),
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReadPipelineSummary {
    pub operations: u64,
    pub source_tokens_estimated: u64,
    pub selected_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub selection_avoided_tokens_estimated: u64,
    pub selection_overhead_tokens_estimated: u64,
    pub transform_avoided_tokens_estimated: u64,
    pub transform_overhead_tokens_estimated: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OperationModeSummary {
    pub operation: AccountingOperationKind,
    pub mode: AccountingOperationMode,
    pub stage: AccountingStage,
    pub operations: u64,
    pub delivered_tokens_estimated: u64,
}

/// Privacy-safe aggregation for auditing which operation families and routes consume output.
/// No recorded command, argument, query, path, or content is retained in this type.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OperationFamilySummary {
    pub family: String,
    pub route: OperationRoute,
    pub operations: u64,
    pub delivered_tokens_estimated: u64,
    pub replacement_capability: ReplacementCapability,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StatsQuery<'a> {
    pub project_path: Option<&'a str>,
    /// Inclusive Unix-second cutoff shared by every section of one stats snapshot.
    pub since_unix_seconds: Option<i64>,
    /// Current policy is the only scope suitable for headline efficiency claims.
    pub include_legacy_versions: bool,
    /// Project used for the per-project money row, independent of `project_path`.
    ///
    /// The default `hzr stats` view is global, but an operator still wants to see what the
    /// repository they are standing in is worth. Carrying it separately keeps the money block
    /// two-scoped without quietly re-scoping the headline underneath it.
    pub economics_project_path: Option<&'a str>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct StatsSnapshot {
    #[serde(default)]
    pub explicit_delivery: DeliverySummary,
    pub efficiency: EfficiencySummary,
    pub host_visible_efficiency: HostVisibleEfficiencySummary,
    pub bypass: BypassSummary,
    pub provider_usage: LedgerSummary,
    pub by_family: Vec<OperationFamilySummary>,
    pub evasion: EvasionSummary,
    /// Net avoided tokens for `StatsQuery::economics_project_path`, priced as the project row.
    pub project_avoided_tokens_estimated: i64,
    /// Net avoided tokens across the whole ledger, priced as the global row.
    pub global_avoided_tokens_estimated: i64,
    /// Receipts attributed to `StatsQuery::economics_project_path`, empty when unresolved.
    pub project_economics: EconomicScopeSummary,
    /// Receipts across the whole ledger, regardless of the query's project scope.
    ///
    /// Collected in the same snapshot as the project scope so the two money rows an operator
    /// compares can never come from two different reads of a moving ledger.
    pub global_economics: EconomicScopeSummary,
    /// 0.11.2: the newest attributed session of the economics project (else of `project_path`,
    /// else global), read in the same transaction as the headline. Unpriced here.
    #[serde(default)]
    pub last_session: Option<hzr_protocol::LastSession>,
}

pub const DEFAULT_FIDELITY_OPERATION_ALLOWANCE: u64 = 5;
pub const DEFAULT_FIDELITY_TOKEN_ALLOWANCE: u64 = 100_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FidelityAllowance {
    pub max_operations: u64,
    pub max_delivered_tokens: u64,
}

impl Default for FidelityAllowance {
    fn default() -> Self {
        Self {
            max_operations: DEFAULT_FIDELITY_OPERATION_ALLOWANCE,
            max_delivered_tokens: DEFAULT_FIDELITY_TOKEN_ALLOWANCE,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FidelitySessionUsage {
    pub operations: u64,
    pub delivered_tokens: u64,
    pub remaining_operations: u64,
    pub remaining_tokens: u64,
    pub exhausted: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionEvasionSummary {
    pub agent: Option<String>,
    pub agent_hash: Option<String>,
    pub session_hash: String,
    pub operations: u64,
    pub delivered_tokens: u64,
    pub avoidable_operations: u64,
    pub avoidable_tokens: u64,
    pub avoidable_share_pct: f64,
    pub top_class: Option<EvasionClass>,
    pub recoverable_tokens: u64,
    pub fidelity: FidelitySessionUsage,
    pub policy_attempts: u64,
    pub policy_asks: u64,
    pub policy_denials: u64,
    pub policy_corrections: u64,
    pub host_grant_applied_operations: u64,
}

/// The measured efficiency slice for one private session identity.
///
/// This deliberately mirrors the token arithmetic used by `hzr stats` while keeping provider
/// receipts separate. Commands are already reduced to privacy-safe families by the current
/// accounting policy before they can reach this view.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionEfficiencySummary {
    #[serde(default)]
    pub explicit_delivery: DeliverySummary,
    pub operations: u64,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub gross_avoided_tokens_estimated: u64,
    pub regression_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    pub total_observed_operations: u64,
    pub stage_excluded_operations: u64,
    pub excluded_legacy_operations: u64,
    pub top_commands: Vec<EfficiencyCommandSummary>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EvasionClassSummary {
    pub class: EvasionClass,
    pub operations: u64,
    pub delivered_tokens: u64,
    pub avoidable_operations: u64,
    pub avoidable_tokens: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct EvasionSummary {
    pub by_class: Vec<EvasionClassSummary>,
    pub fidelity_operations: u64,
    pub fidelity_delivered_tokens: u64,
    pub fidelity_invalid_operations: u64,
    pub default_allowance: FidelityAllowance,
    pub policy_attempts: u64,
    pub policy_by_class: Vec<PolicyEventSummary>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PolicyEventSummary {
    pub class: EvasionClass,
    pub decision: PolicyDecision,
    pub attempts: u64,
    pub avoidable_attempts: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct PolicyEvent<'a> {
    pub project_path: &'a str,
    pub agent: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub evasion: EvasionAttribution,
    pub decision: PolicyDecision,
    pub replacement_family: Option<&'a str>,
    pub command_identity: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub struct StatsCollection {
    pub snapshot: StatsSnapshot,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EfficiencyCommandSummary {
    pub command: String,
    pub executions: u64,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub gross_avoided_tokens_estimated: u64,
    pub regression_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    pub avg_time_ms: u64,
}

/// Stable public identity for an aggregate stats row. The family is already scrubbed before
/// persistence; the remaining dimensions are closed accounting enums rather than command text.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrivacySafeOperationKey {
    pub family: String,
    pub operation: Option<AccountingOperationKind>,
    pub mode: Option<AccountingOperationMode>,
    pub stage: AccountingStage,
    pub route: OperationRoute,
}

impl PrivacySafeOperationKey {
    /// 0.11.2: the compact route label `hzr stats` prints (`opt read:head/int`), moved here so
    /// the dashboard's last-session routes use the identical, argument-free wording.
    pub fn label(&self) -> String {
        let route = match self.route {
            OperationRoute::Optimized => "opt",
            OperationRoute::Bypassed => "raw",
            OperationRoute::NativeUnaccounted => "native",
        };
        let operation = self.operation.map(AccountingOperationKind::as_str);
        let identity = match operation {
            Some(operation) if operation != self.family => format!("{}>{operation}", self.family),
            _ => self.family.clone(),
        };
        let mode = self.mode.map_or("legacy", |mode: AccountingOperationMode| {
            let full = mode.as_str();
            operation
                .and_then(|operation| full.strip_prefix(operation))
                .and_then(|suffix| suffix.strip_prefix('_'))
                .unwrap_or(full)
        });
        let stage = match self.stage {
            AccountingStage::InternalTransport => "int",
            AccountingStage::FinalDelivery => "final",
            AccountingStage::StandaloneDelivery => "direct",
            AccountingStage::ControlPlane => "control",
        };
        format!("{route} {identity}:{mode}/{stage}")
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EfficiencyOperationSummary {
    pub key: PrivacySafeOperationKey,
    pub executions: u64,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub gross_avoided_tokens_estimated: u64,
    pub regression_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    pub avg_time_ms: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProjectActivitySummary {
    #[serde(default)]
    pub explicit_delivery: DeliverySummary,
    pub operations: u64,
    pub optimized_operations: u64,
    pub raw_operations: u64,
    pub native_unaccounted_operations: u64,
    pub unmeasured_bypass_operations: u64,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub gross_avoided_tokens_estimated: u64,
    pub regression_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    pub total_execution_ms: u64,
    pub first_record_at: Option<String>,
    pub last_record_at: Option<String>,
    pub unscoped_operations: u64,
    pub excluded_legacy_operations: u64,
    pub recent_operations: Vec<ProjectOperationSummary>,
    /// Savings grouped by the bounded command summary, for the local dashboard. // 0.9.1
    #[serde(default)]
    pub command_breakdown: Vec<ProjectCommandBreakdown>,
}

/// What one kind of command cost and saved inside a project.
///
/// A family (`other`) cannot be acted on; `cargo test --locked` can. The key is
/// the path-free summary recorded with each operation, falling back to the safe
/// recorded command for rows written before the summary existed. // 0.9.1
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProjectCommandBreakdown {
    pub command: String,
    pub executions: u64,
    pub optimized_executions: u64,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    pub avg_execution_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectOperationRoute {
    Optimized,
    Raw,
    NativeUnaccounted,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProjectOperationSummary {
    pub ledger_id: u64,
    pub timestamp: String,
    pub operation: String,
    pub route: ProjectOperationRoute,
    pub command_hash: String,
    pub project_hash: String,
    pub agent: Option<String>,
    pub session_hash: Option<String>,
    pub producer_version: Option<String>,
    pub policy_version: Option<String>,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    pub execution_ms: u64,
    pub replacement: Option<String>,
    pub rationale: Option<String>,
    /// Bounded, path-free rendering of the command (`cargo test --locked`). // 0.9.1
    #[serde(default)]
    pub command_summary: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OperationContext<'a> {
    pub project_path: &'a str,
    pub agent: Option<&'a str>,
    pub session_id: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OperationAttribution<'a> {
    pub project_path: &'a str,
    pub agent: Option<&'a str>,
    pub session_id: Option<&'a str>,
    pub channel: OperationChannel,
    pub measurement: OperationMeasurement,
    pub route: OperationRoute,
}

#[derive(Clone, Copy, Debug)]
pub struct DetailedOperationAttribution<'a> {
    pub attribution: OperationAttribution<'a>,
    pub detail: Option<&'a AccountingAttribution>,
    pub evasion: Option<&'a EvasionAttribution>,
    pub host_grant_applied: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrivacySafeFidelityOperation {
    pub reservation_id: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub execution_ms: u64,
    pub measurement: OperationMeasurement,
    pub project_hash: String,
    pub project_scope_hashes: String,
    pub session_hash: Option<String>,
    pub agent: Option<String>,
    pub agent_hash: Option<String>,
    pub evasion: EvasionAttribution,
    pub host_grant_applied: bool,
}

/// Operations that never reached the optimizer, split out of the reduction ratio they
/// would otherwise silently dilute.
///
/// A bypassed row delivers exactly as many tokens as it consumed, so it contributes
/// equally to both sides of the ratio and cancels out instead of lowering it. Reporting
/// it separately is the only way an operator sees that half the tool output skipped HZR.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BypassSummary {
    pub lifetime: BypassWindow,
    /// Bypassed tools ranked by delivered tokens — the costliest leak first.
    pub by_tool: Vec<BypassTool>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BypassWindow {
    pub operations: u64,
    pub total_operations: u64,
    pub delivered_tokens_estimated: u64,
    pub total_delivered_tokens_estimated: u64,
}

impl BypassWindow {
    pub fn operation_share_pct(&self) -> f64 {
        percentage_of(self.operations, self.total_operations)
    }

    pub fn token_share_pct(&self) -> f64 {
        percentage_of(
            self.delivered_tokens_estimated,
            self.total_delivered_tokens_estimated,
        )
    }
}

fn percentage_of(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    part as f64 * 100.0 / whole as f64
}

fn parse_operation_kind(value: &str) -> Option<AccountingOperationKind> {
    match value {
        "search" => Some(AccountingOperationKind::Search),
        "read" => Some(AccountingOperationKind::Read),
        "write" => Some(AccountingOperationKind::Write),
        "context" => Some(AccountingOperationKind::Context),
        "memory" => Some(AccountingOperationKind::Memory),
        "codec" => Some(AccountingOperationKind::Codec),
        "exec" => Some(AccountingOperationKind::Exec),
        "observability" => Some(AccountingOperationKind::Observability),
        "doctor" => Some(AccountingOperationKind::Doctor),
        _ => None,
    }
}

fn parse_operation_mode(value: &str) -> Option<AccountingOperationMode> {
    match value {
        "search_auto" => Some(AccountingOperationMode::SearchAuto),
        "search_semantic" => Some(AccountingOperationMode::SearchSemantic),
        "search_exact" => Some(AccountingOperationMode::SearchExact),
        "search_builtin" => Some(AccountingOperationMode::SearchBuiltin),
        "read_full" => Some(AccountingOperationMode::ReadFull),
        "read_filtered" => Some(AccountingOperationMode::ReadFiltered),
        "read_range" => Some(AccountingOperationMode::ReadRange),
        "read_head" => Some(AccountingOperationMode::ReadHead),
        "read_tail" => Some(AccountingOperationMode::ReadTail),
        "read_outline" => Some(AccountingOperationMode::ReadOutline),
        "read_symbols" => Some(AccountingOperationMode::ReadSymbols),
        "read_changed" => Some(AccountingOperationMode::ReadChanged),
        "read_since" => Some(AccountingOperationMode::ReadSince),
        "write" => Some(AccountingOperationMode::Write),
        "context_plan" => Some(AccountingOperationMode::ContextPlan),
        "memory_recall" => Some(AccountingOperationMode::MemoryRecall),
        "memory_store" => Some(AccountingOperationMode::MemoryStore),
        "memory_forget" => Some(AccountingOperationMode::MemoryForget),
        "memory_update" => Some(AccountingOperationMode::MemoryUpdate),
        "memory_prune" => Some(AccountingOperationMode::MemoryPrune),
        "codec_compile" => Some(AccountingOperationMode::CodecCompile),
        "exec_run" => Some(AccountingOperationMode::ExecRun),
        "observability_snapshot" => Some(AccountingOperationMode::ObservabilitySnapshot),
        "doctor_check" => Some(AccountingOperationMode::DoctorCheck),
        _ => None,
    }
}

fn parse_accounting_stage(value: &str) -> Option<AccountingStage> {
    match value {
        "internal_transport" => Some(AccountingStage::InternalTransport),
        "final_delivery" => Some(AccountingStage::FinalDelivery),
        "standalone_delivery" => Some(AccountingStage::StandaloneDelivery),
        "control_plane" => Some(AccountingStage::ControlPlane),
        _ => None,
    }
}

fn parse_operation_route(value: &str) -> Option<OperationRoute> {
    match value {
        "optimized" => Some(OperationRoute::Optimized),
        "bypassed" | "raw" => Some(OperationRoute::Bypassed),
        "native_unaccounted" => Some(OperationRoute::NativeUnaccounted),
        _ => None,
    }
}

fn savings_neutral_sql_predicate(command_column: &str) -> String {
    let legacy_raw = raw_route_sql_predicate(command_column);
    format!(
        "(route IN ('bypassed', 'raw')
          OR (route IS NULL AND ({legacy_raw}))
          OR COALESCE(operation_kind, operation_family, '') = 'write')"
    )
}

fn privacy_safe_operation_key(
    family: String,
    operation: Option<&str>,
    mode: Option<&str>,
    stage: &str,
    route: &str,
) -> PrivacySafeOperationKey {
    PrivacySafeOperationKey {
        operation: operation
            .and_then(parse_operation_kind)
            .or_else(|| parse_operation_kind(&family)),
        mode: mode.and_then(parse_operation_mode),
        stage: parse_accounting_stage(stage).unwrap_or(AccountingStage::InternalTransport),
        route: parse_operation_route(route).unwrap_or(OperationRoute::Optimized),
        family,
    }
}

fn parse_replacement_capability(value: Option<&str>) -> ReplacementCapability {
    match value {
        Some("available") => ReplacementCapability::Available,
        Some("unavailable") => ReplacementCapability::Unavailable,
        _ => ReplacementCapability::Unknown,
    }
}

/// Create `path` owner-only if it does not exist yet, so a later opener
/// inherits the tight mode rather than the umask.
fn create_private_file(path: &Path) {
    if path.exists() {
        set_owner_only(path, 0o600);
        return;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if options.open(path).is_ok() {
        set_owner_only(path, 0o600);
    }
}

/// SQLite appends `-wal`/`-shm` to the whole filename, so these are siblings
/// rather than extension swaps — concatenating on `OsString` rather than
/// pushing a path component keeps them from targeting `hzr.sqlite/-wal`.
fn restrict_db_files(path: &Path) {
    set_owner_only(path, 0o600);
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_os_string();
        name.push(suffix);
        set_owner_only(&PathBuf::from(name), 0o600);
    }
}

#[cfg(unix)]
fn set_owner_only(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_owner_only(_path: &Path, _mode: u32) {}

fn parse_evasion_class(value: &str) -> Option<EvasionClass> {
    match value {
        "e1" => Some(EvasionClass::E1QuotedCoveredCommand),
        "e2" => Some(EvasionClass::E2ShellWrapper),
        "e3" => Some(EvasionClass::E3InterpreterRead),
        "e4" => Some(EvasionClass::E4ExecutablePath),
        "e5" => Some(EvasionClass::E5PipelineOrRedirect),
        "e6" => Some(EvasionClass::E6NestedUnboundedReader),
        "e7" => Some(EvasionClass::E7FidelityHatch),
        "e8" => Some(EvasionClass::E8NativeTool),
        "e9" => Some(EvasionClass::E9DiagnosticBypass),
        "e10" => Some(EvasionClass::E10CapabilityGap),
        "e11" => Some(EvasionClass::E11PrivilegedPrefix),
        _ => None,
    }
}

fn parse_policy_decision(value: &str) -> Option<PolicyDecision> {
    match value {
        "ask" => Some(PolicyDecision::Ask),
        "deny" => Some(PolicyDecision::Deny),
        "correction" => Some(PolicyDecision::Correction),
        _ => None,
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BypassTool {
    pub tool: String,
    pub executions: u64,
    pub delivered_tokens_estimated: u64,
    /// The costliest concrete invocation seen for this tool.
    pub example_command: String,
    /// The first-class HZR command that would have replaced it, when one exists.
    pub replacement: Option<String>,
    pub replacement_capability: ReplacementCapability,
    pub rationale: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LegacyEfficiencySource {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub sha256: String,
    pub operations: u64,
    pub baseline_tokens_estimated: u64,
    pub delivered_tokens_estimated: u64,
    pub gross_avoided_tokens_estimated: u64,
    pub regression_tokens_estimated: u64,
    pub net_avoided_tokens_estimated: i64,
    pub parse_failures: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LegacyEfficiencyMigration {
    pub source: LegacyEfficiencySource,
    pub source_id: String,
    pub backup_path: PathBuf,
    pub manifest_path: PathBuf,
    pub imported_commands: usize,
    pub imported_parse_failures: usize,
    pub changed: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct PriceTable {
    pub input_microusd_per_million: u64,
    pub output_microusd_per_million: u64,
    pub cache_write_microusd_per_million: u64,
    pub cache_read_microusd_per_million: u64,
}

impl PriceTable {
    pub fn cost_microusd(self, usage: &Usage) -> Option<u64> {
        let input = usage.actual.input_tokens?;
        let output = usage.actual.output_tokens?;
        let cache_write = usage.actual.cache_write_tokens.unwrap_or_default();
        let cache_read = usage.actual.cache_read_tokens.unwrap_or_default();
        let total = [
            (input, self.input_microusd_per_million),
            (output, self.output_microusd_per_million),
            (cache_write, self.cache_write_microusd_per_million),
            (cache_read, self.cache_read_microusd_per_million),
        ]
        .into_iter()
        .try_fold(0_u128, |total, (tokens, rate)| {
            total.checked_add(u128::from(tokens).checked_mul(u128::from(rate))?)
        })?;
        u64::try_from(total.div_ceil(1_000_000)).ok()
    }
}

pub fn privacy_identity_hash(domain: &str, value: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(domain.as_bytes());
    digest.update([0]);
    digest.update(value.as_bytes());
    format!("sha256:{}", hex::encode(digest.finalize()))
}

fn keyed_identity_hash(key: &[u8], domain: &str, value: &str) -> String {
    const BLOCK: usize = 64;
    let mut normalized = [0_u8; BLOCK];
    if key.len() > BLOCK {
        normalized[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        normalized[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36_u8; BLOCK];
    let mut outer_pad = [0x5c_u8; BLOCK];
    for index in 0..BLOCK {
        inner_pad[index] ^= normalized[index];
        outer_pad[index] ^= normalized[index];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(domain.as_bytes());
    inner.update([0]);
    inner.update(value.as_bytes());
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner.finalize());
    format!("hmac-sha256:{}", hex::encode(outer.finalize()))
}

/// Build a public pseudonym with caller-owned key material.
///
/// The key must remain process- or store-private. This is exposed for sibling HZR
/// components that publish bounded observability identities without exposing raw IDs.
pub fn privacy_keyed_identity_hash(key: &[u8], domain: &str, value: &str) -> String {
    keyed_identity_hash(key, domain, value)
}

/// Store-private, restart-stable identity mapper shared by public telemetry surfaces.
///
/// The key is deliberately not exposed. Callers can join bounded identities produced by
/// independent HZR components without publishing raw workspace or session identifiers.
#[derive(Clone)]
pub struct PrivacyPseudonymizer {
    key: String,
}

impl PrivacyPseudonymizer {
    /// Construct a mapper from caller-owned private key material.
    pub fn from_key(key: impl Into<String>) -> Result<Self, LedgerError> {
        let key = key.into();
        validate_identity_hmac_key(&key, IDENTITY_HMAC_KEY256_V2)?;
        Ok(Self { key })
    }

    pub fn hash(&self, domain: &str, value: &str) -> String {
        keyed_identity_hash(self.key.as_bytes(), domain, value)
    }
}

fn ledger_identity_key(connection: &Connection) -> Result<String, LedgerError> {
    let key = connection
        .query_row(
            "SELECT value FROM ledger_privacy_meta WHERE key = 'identity_hmac_key'",
            [],
            |row| row.get::<_, String>(0),
        )
        .map_err(LedgerError::Database)?;
    let version = connection
        .query_row(
            "SELECT value FROM ledger_privacy_meta WHERE key = 'identity_hmac_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .map_err(LedgerError::Database)?;
    validate_identity_hmac_key(&key, &version)?;
    Ok(key)
}

fn validate_identity_hmac_key(key: &str, version: &str) -> Result<(), LedgerError> {
    let valid = match version {
        IDENTITY_HMAC_KEY256_V2 => {
            key.len() == 64 && key.bytes().all(|byte| byte.is_ascii_hexdigit())
        }
        IDENTITY_HMAC_UUID_V1 | "hmac_sha256_v1" => {
            key.len() == 36
                && key.bytes().enumerate().all(|(index, byte)| match index {
                    8 | 13 | 18 | 23 => byte == b'-',
                    _ => byte.is_ascii_hexdigit(),
                })
        }
        _ => false,
    };
    if valid {
        Ok(())
    } else {
        Err(LedgerError::InvalidPrivacyIdentity(format!(
            "identity_hmac_key does not match declared version {version}"
        )))
    }
}

fn new_identity_hmac_key() -> String {
    let first = TraceId::new();
    let second = TraceId::new();
    let seed = format!("{}\0{}", first.as_str(), second.as_str());
    hex::encode(Sha256::digest(seed.as_bytes()))
}

fn initialize_identity_hmac(connection: &Connection) -> Result<(), LedgerError> {
    connection
        .execute(
            "INSERT OR IGNORE INTO ledger_privacy_meta (key, value)
             VALUES ('identity_hmac_key', ?1)",
            [new_identity_hmac_key()],
        )
        .map_err(LedgerError::Database)?;
    let key: String = connection
        .query_row(
            "SELECT value FROM ledger_privacy_meta WHERE key = 'identity_hmac_key'",
            [],
            |row| row.get(0),
        )
        .map_err(LedgerError::Database)?;
    let existing_version = connection
        .query_row(
            "SELECT value FROM ledger_privacy_meta WHERE key = 'identity_hmac_version'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(LedgerError::Database)?;
    let version = existing_version.unwrap_or_else(|| {
        if key.len() == 36 {
            IDENTITY_HMAC_UUID_V1.to_owned()
        } else {
            IDENTITY_HMAC_KEY256_V2.to_owned()
        }
    });
    validate_identity_hmac_key(&key, &version)?;
    connection
        .execute(
            "INSERT OR IGNORE INTO ledger_privacy_meta (key, value)
             VALUES ('identity_hmac_version', ?1)",
            [&version],
        )
        .map_err(LedgerError::Database)?;
    Ok(())
}

fn agent_identity_hash(connection: &Connection, value: &str) -> Result<String, LedgerError> {
    let key = ledger_identity_key(connection)?;
    Ok(keyed_identity_hash(key.as_bytes(), "agent", value))
}

fn session_identity_hash(connection: &Connection, value: &str) -> Result<String, LedgerError> {
    let key = ledger_identity_key(connection)?;
    Ok(keyed_identity_hash(key.as_bytes(), "session", value))
}

fn session_identity_hashes(
    connection: &Connection,
    value: &str,
) -> Result<(String, String), LedgerError> {
    Ok((
        session_identity_hash(connection, value)?,
        privacy_identity_hash("session", value),
    ))
}

fn accounting_policy_predicate(include_legacy_versions: bool) -> String {
    if include_legacy_versions {
        "1 = 1".into()
    } else {
        // fork-core 0.44.1-fork.1 wrote fully typed aggregate measurements as v1 even after HZR
        // moved its own writer to v2. Those rows remain unsuitable for keyed session identity,
        // but their token and routing dimensions are compatible with aggregate reporting. Do not
        // erase measured savings merely because the producer lagged the identity-policy label.
        format!(
            "accounting_policy_version IN ('{CURRENT_ACCOUNTING_POLICY_VERSION}', \
             '{LEGACY_ACCOUNTING_POLICY_VERSION_V1}')"
        )
    }
}

fn privacy_safe_family(value: &str) -> String {
    match value {
        "read" | "search" | "rgai" | "write" | "memory" | "codec" | "build" | "cargo" | "git"
        | "rg" | "grep" | "sed" | "cat" | "find" | "fd" | "python" | "python3" | "sh" | "bash"
        | "zsh" | "ssh" | "gh" | "bun" | "npm" | "pnpm" | "yarn" | "go" | "rustc" | "rustup"
        | "curl" | "wget" | "docker" | "podman" | "jq" | "awk" | "tar" | "node" | "deno"
        | "dotnet" | "native" => value.to_owned(),
        _ => "other".to_owned(),
    }
}

fn safe_recorded_command(family: &str, route: OperationRoute) -> String {
    match route {
        OperationRoute::Optimized => format!("rtk {family}"),
        OperationRoute::Bypassed => format!("rtk raw {family}"),
        OperationRoute::NativeUnaccounted => format!("native {family}"),
    }
}

fn privacy_safe_agent(agent: Option<&str>) -> Option<String> {
    agent.map(|value| {
        let host = value.split_once(':').map_or(value, |(host, _)| host);
        match host {
            "codex" | "claude-code" | "cursor" | "mcp" | "cli" | "hook" | "test" => host.to_owned(),
            _ => "other".to_owned(),
        }
    })
}

/// Проверяет, является ли токен shell-присваиванием переменной окружения (`KEY=VALUE`).
fn is_env_assignment_word(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Разбивает строку команды на сегменты по незаквотированным операторам `;`, `|`, `&&`, `\n`.
fn split_legacy_command_segments(command: &str) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let bytes = command.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if escaped {
            escaped = false;
            index += 1;
            continue;
        }
        if byte == b'\\' && !in_single {
            escaped = true;
            index += 1;
            continue;
        }
        if byte == b'\'' && !in_double {
            in_single = !in_single;
            index += 1;
            continue;
        }
        if byte == b'"' && !in_single {
            in_double = !in_double;
            index += 1;
            continue;
        }
        if !in_single && !in_double {
            let sep_len = match byte {
                b';' | b'\n' => 1,
                b'|' => {
                    if bytes.get(index + 1) == Some(&b'|') {
                        2
                    } else {
                        1
                    }
                }
                b'&' if bytes.get(index + 1) == Some(&b'&') => 2,
                _ => 0,
            };
            if sep_len > 0 {
                segments.push(&command[start..index]);
                index += sep_len;
                start = index;
                continue;
            }
        }
        index += 1;
    }
    segments.push(&command[start..]);
    segments
}

/// Извлекает первый исполняемый токен сегмента (пропуская префиксы `KEY=VAL`),
/// возвращая сырой токен, разквотированное значение и хвост сегмента.
fn first_executable_word_legacy(segment: &str) -> Option<(&str, String, &str)> {
    let mut slice = segment;
    loop {
        slice = slice.trim_start();
        if slice.is_empty() {
            return None;
        }
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let mut unquoted = String::new();
        let mut end = slice.len();
        for (idx, ch) in slice.char_indices() {
            if escaped {
                unquoted.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' && !in_single {
                escaped = true;
                continue;
            }
            if ch == '\'' && !in_double {
                in_single = !in_single;
                continue;
            }
            if ch == '"' && !in_single {
                in_double = !in_double;
                continue;
            }
            if !in_single && !in_double && ch.is_ascii_whitespace() {
                end = idx;
                break;
            }
            unquoted.push(ch);
        }
        let raw_word = &slice[..end];
        let rest = &slice[end..];
        if is_env_assignment_word(raw_word) {
            slice = rest;
            continue;
        }
        return Some((raw_word, unquoted, rest));
    }
}

/// Проверяет, содержит ли первый исполняемый токен команды кавычки вокруг покрываемой команды
/// (например `'cat' file`, `"rg" pattern`, `g'i't status`), не реагируя на аргументы в кавычках.
/// Согласовано с `has_quoted_covered_command` в `fork-core/rtk`.
fn has_quoted_covered_command_legacy(command: &str) -> bool {
    for segment in split_legacy_command_segments(command) {
        let Some((raw_word, unquoted, rest)) = first_executable_word_legacy(segment) else {
            continue;
        };
        if !raw_word.contains(['\'', '"']) || unquoted.is_empty() {
            continue;
        }
        let unquoted_lower = unquoted.to_ascii_lowercase();
        let program = unquoted_lower.rsplit('/').next().unwrap_or(&unquoted_lower);
        let unquoted_cmd = format!("{unquoted}{rest}");
        if matches!(
            program,
            "cat" | "nl" | "sed" | "rg" | "grep" | "git" | "head" | "tail"
        ) || first_class_replacement(&unquoted_cmd).is_some()
        {
            return true;
        }
    }
    false
}

/// One-time compatibility recovery for sensitive legacy rows before their payload is scrubbed.
/// New producers must provide canonical typed attribution; this fallback is never used for a new
/// operation and therefore cannot become a second policy authority.
fn infer_legacy_evasion(command: &str, route: OperationRoute) -> Option<EvasionAttribution> {
    let lower = command.to_ascii_lowercase();
    let hatch_marker = lower.contains("hzr_raw_fidelity=1");
    let proven_equivalent = first_class_replacement(command).is_some();
    let shell_wrapper = [
        "sh -c", "sh -lc", "bash -c", "bash -lc", "zsh -c", "zsh -lc",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    let interpreter = if shell_wrapper {
        Some(EvasionInterpreter::Shell)
    } else if lower.contains("python -c") || lower.contains("python3 -c") {
        Some(EvasionInterpreter::Python)
    } else if lower.contains("node -e") {
        Some(EvasionInterpreter::Javascript)
    } else if lower.contains("ruby -e") {
        Some(EvasionInterpreter::Ruby)
    } else if lower.contains("perl -e") || lower.contains("perl -ne") {
        Some(EvasionInterpreter::Perl)
    } else if lower.starts_with("awk ") {
        Some(EvasionInterpreter::Awk)
    } else if lower.starts_with("sed ") {
        Some(EvasionInterpreter::Sed)
    } else {
        None
    };
    let head = lower.split_whitespace().next().unwrap_or_default();
    // A privilege-elevation prefix is the dominant fact about a command: HZR
    // deliberately stays out of an elevation the user granted to one binary, so
    // the row is a refusal to rewrite rather than an avoidable agent choice.
    let privileged_prefix = matches!(
        head.rsplit('/').next().unwrap_or(head),
        "sudo" | "doas" | "pkexec"
    );
    let path_form = if head.starts_with("/bin/") || head.starts_with("/usr/bin/") {
        EvasionPathForm::AbsoluteSystem
    } else if head.starts_with("./") || head.starts_with("../") {
        EvasionPathForm::Relative
    } else {
        EvasionPathForm::Bare
    };
    let stage_count = lower
        .matches('|')
        .count()
        .saturating_add(lower.matches(';').count())
        + 1;
    let diagnostic = lower.contains("hzr stats") && lower.contains("--all")
        || lower.contains("ledger/hzr.sqlite")
        || lower.contains("ledger.sqlite");
    let nested_reader = (lower.contains("find ") || lower.contains("xargs "))
        && [" cat", " nl", " head", " tail"]
            .iter()
            .any(|reader| lower.contains(reader));
    let quoted_covered = has_quoted_covered_command_legacy(command);
    let class = if privileged_prefix {
        EvasionClass::E11PrivilegedPrefix
    } else if hatch_marker {
        EvasionClass::E7FidelityHatch
    } else if diagnostic {
        EvasionClass::E9DiagnosticBypass
    } else if nested_reader {
        EvasionClass::E6NestedUnboundedReader
    } else if shell_wrapper {
        EvasionClass::E2ShellWrapper
    } else if interpreter.is_some() {
        EvasionClass::E3InterpreterRead
    } else if path_form != EvasionPathForm::Bare {
        EvasionClass::E4ExecutablePath
    } else if stage_count > 1 || lower.contains('>') {
        EvasionClass::E5PipelineOrRedirect
    } else if quoted_covered {
        EvasionClass::E1QuotedCoveredCommand
    } else if route == OperationRoute::Bypassed {
        EvasionClass::E10CapabilityGap
    } else {
        return None;
    };
    let avoidable = !matches!(
        class,
        EvasionClass::E5PipelineOrRedirect
            | EvasionClass::E10CapabilityGap
            | EvasionClass::E11PrivilegedPrefix
    );
    let fidelity_reason = [
        ("binary", FidelityReason::Binary),
        ("checksum", FidelityReason::Checksum),
        ("machine_protocol", FidelityReason::MachineProtocol),
        ("complete_log", FidelityReason::CompleteLog),
        ("full_patch", FidelityReason::FullPatch),
        ("verbatim_source", FidelityReason::VerbatimSource),
    ]
    .into_iter()
    .find_map(|(name, reason)| {
        lower
            .contains(&format!("hzr_raw_fidelity_reason={name}"))
            .then_some(reason)
    });
    let reason_fits = fidelity_reason.is_some_and(|reason| match reason {
        FidelityReason::Checksum => ["sha256", "sha512", "shasum", "md5sum"]
            .iter()
            .any(|needle| lower.contains(needle)),
        FidelityReason::MachineProtocol => ["--json", "--csv", "--porcelain", "-0", "--null"]
            .iter()
            .any(|needle| lower.contains(needle)),
        FidelityReason::CompleteLog => lower.contains(" log") || lower.contains("logs"),
        FidelityReason::FullPatch => lower.contains(" diff") || lower.contains(" patch"),
        FidelityReason::Binary => ["file ", "xxd ", "hexdump ", "base64 "]
            .iter()
            .any(|needle| lower.contains(needle)),
        FidelityReason::VerbatimSource => [" cat ", " read ", " sed ", "head ", "tail "]
            .iter()
            .any(|needle| format!(" {lower} ").contains(needle)),
    });
    let fidelity_validation = if !hatch_marker {
        FidelityValidation::NotRequested
    } else if proven_equivalent {
        FidelityValidation::ProvenEquivalent
    } else if fidelity_reason.is_none() {
        FidelityValidation::MissingReason
    } else if !reason_fits {
        FidelityValidation::Contradicted
    } else {
        FidelityValidation::Valid
    };
    Some(EvasionAttribution {
        class,
        wrapper_depth: u8::from(shell_wrapper),
        interpreter,
        path_form,
        stage_count: u16::try_from(stage_count).unwrap_or(u16::MAX),
        hatch_marker,
        avoidable,
        tier: if hatch_marker && fidelity_validation != FidelityValidation::Valid {
            EnforcementTier::T4HatchQuarantine
        } else if matches!(
            class,
            EvasionClass::E1QuotedCoveredCommand
                | EvasionClass::E2ShellWrapper
                | EvasionClass::E3InterpreterRead
                | EvasionClass::E4ExecutablePath
                | EvasionClass::E5PipelineOrRedirect
        ) {
            EnforcementTier::T1NamedCorrection
        } else {
            EnforcementTier::T0TransparentRewrite
        },
        fidelity_reason,
        fidelity_validation,
    })
}

fn project_hashes(project_path: &str) -> (String, String) {
    if project_path.is_empty() || project_path == "[redacted]" {
        return (String::new(), String::new());
    }
    let exact = privacy_identity_hash("project", project_path);
    let scopes = Path::new(project_path)
        .ancestors()
        .filter_map(Path::to_str)
        .filter(|value| !value.is_empty())
        .map(|value| privacy_identity_hash("project", value))
        .collect::<Vec<_>>()
        .join("|");
    (exact, scopes)
}

fn scrub_sensitive_ledger_payloads(connection: &Connection) -> Result<(), LedgerError> {
    let transaction = connection
        .unchecked_transaction()
        .map_err(LedgerError::Database)?;
    {
        let mut statement = transaction
            .prepare(
                "SELECT id, original_cmd, rtk_cmd, project_path, session_id, agent, route,
                        operation_kind, producer_version, accounting_policy_version
                   FROM commands
                  WHERE accounting_policy_version IS NULL
                     OR original_cmd NOT LIKE '[redacted:%'
                     OR project_path NOT IN ('', '[redacted]')
                     OR session_id IS NOT NULL
                     OR COALESCE(agent, '') NOT IN ('', 'codex', 'claude-code', 'cursor',
                                                    'mcp', 'cli', 'hook', 'test', 'other')",
            )
            .map_err(LedgerError::Database)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                ))
            })
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        drop(statement);
        for (
            id,
            original,
            recorded,
            project,
            session,
            agent,
            stored_route,
            stored_operation,
            producer_version,
            policy_version,
        ) in rows
        {
            let classification = classify_operation(&recorded);
            let route = route_from_ledger(stored_route.as_deref(), classification.route);
            let family = privacy_safe_family(
                stored_operation
                    .as_deref()
                    .unwrap_or(&classification.operation),
            );
            let command_hash = privacy_identity_hash("command", &format!("{original}\0{recorded}"));
            let (project_hash, scope_hashes) = project_hashes(&project);
            let session_hash = session
                .as_deref()
                .map(|value| session_identity_hash(&transaction, value))
                .transpose()?;
            let agent_hash = agent
                .as_deref()
                .map(|value| agent_identity_hash(&transaction, value))
                .transpose()?;
            let evasion = infer_legacy_evasion(&recorded, route);
            let scope_id = upsert_project_scope(&transaction, &project_hash, &scope_hashes)?;
            let stored_scope_hashes = if scope_id.is_some() {
                ""
            } else {
                scope_hashes.as_str()
            };
            transaction
                .execute(
                    "UPDATE commands
                        SET original_cmd = ?1, rtk_cmd = ?2, project_path = ?3,
                            session_id = NULL, operation_family = ?4, command_hash = ?5,
                            project_hash = ?6, project_scope_hashes = ?7, scope_id = ?25,
                            session_hash = ?8,
                            agent = ?9, producer_version = ?10, accounting_policy_version = ?11,
                            route = COALESCE(route, ?12), agent_hash = ?13,
                            evasion_class = ?14, wrapper_depth = ?15,
                            interpreter_kind = ?16, path_form = ?17, stage_count = ?18,
                            hatch_marker = ?19, avoidable = ?20, enforcement_tier = ?21,
                            fidelity_reason = ?22, fidelity_validation = ?23
                      WHERE id = ?24",
                    params![
                        format!("[redacted:{family}]"),
                        safe_recorded_command(&family, route),
                        if project.is_empty() { "" } else { "[redacted]" },
                        family,
                        command_hash,
                        project_hash,
                        stored_scope_hashes,
                        session_hash,
                        privacy_safe_agent(agent.as_deref()),
                        producer_version.as_deref().unwrap_or("legacy"),
                        policy_version.as_deref().unwrap_or("legacy_scrubbed_v1"),
                        route.as_str(),
                        agent_hash,
                        evasion.map(|value| value.class.as_str()),
                        evasion.map(|value| value.wrapper_depth),
                        evasion.and_then(|value| value.interpreter.map(|kind| kind.as_str())),
                        evasion.map(|value| value.path_form.as_str()),
                        evasion.map(|value| value.stage_count),
                        evasion.map(|value| value.hatch_marker),
                        evasion.map(|value| value.avoidable),
                        evasion.map(|value| value.tier.as_str()),
                        evasion
                            .and_then(|value| value.fidelity_reason.map(|reason| reason.as_str())),
                        evasion.map(|value| value.fidelity_validation.as_str()),
                        id,
                        scope_id,
                    ],
                )
                .map_err(LedgerError::Database)?;
        }
    }
    {
        let mut statement = transaction
            .prepare(
                "SELECT id, raw_command, error_message, producer_version,
                        accounting_policy_version
                   FROM parse_failures
                  WHERE accounting_policy_version IS NULL
                     OR raw_command != '[redacted]'
                     OR error_message != '[redacted]'",
            )
            .map_err(LedgerError::Database)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        drop(statement);
        for (id, command, error, producer, policy) in rows {
            transaction
                .execute(
                    "UPDATE parse_failures
                        SET raw_command = '[redacted]', error_message = '[redacted]',
                            command_hash = ?1, error_hash = ?2,
                            producer_version = ?3, accounting_policy_version = ?4
                      WHERE id = ?5",
                    params![
                        privacy_identity_hash("parse-command", &command),
                        privacy_identity_hash("parse-error", &error),
                        producer.as_deref().unwrap_or("legacy"),
                        policy.as_deref().unwrap_or("legacy_scrubbed_v1"),
                        id,
                    ],
                )
                .map_err(LedgerError::Database)?;
        }
    }
    {
        let mut statement = transaction
            .prepare(
                "SELECT trace_id, project_path, producer_version FROM usage_records
                  WHERE project_path NOT IN ('', '[redacted]') OR producer_version IS NULL",
            )
            .map_err(LedgerError::Database)?;
        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        drop(statement);
        for (trace_id, project, producer) in rows {
            let (project_hash, scope_hashes) = project_hashes(&project);
            transaction
                .execute(
                    "UPDATE usage_records
                        SET project_path = ?1, project_hash = ?2, project_scope_hashes = ?3,
                            producer_version = ?4
                      WHERE trace_id = ?5",
                    params![
                        if project.is_empty() { "" } else { "[redacted]" },
                        project_hash,
                        scope_hashes,
                        producer.as_deref().unwrap_or("legacy"),
                        trace_id,
                    ],
                )
                .map_err(LedgerError::Database)?;
        }
    }
    transaction.commit().map_err(LedgerError::Database)
}

/// Регистрирует или возвращает идентификатор нормализованного набора хэшей области проекта.
fn upsert_project_scope(
    connection: &Connection,
    project_hash: &str,
    scope_hashes: &str,
) -> Result<Option<i64>, LedgerError> {
    if project_hash.is_empty() || scope_hashes.is_empty() {
        return Ok(None);
    }
    connection
        .execute(
            "INSERT INTO project_scopes (project_hash, scope_hashes_json)
             VALUES (?1, ?2)
             ON CONFLICT(project_hash) DO UPDATE
             SET scope_hashes_json = excluded.scope_hashes_json
             WHERE length(excluded.scope_hashes_json) > length(project_scopes.scope_hashes_json)",
            params![project_hash, scope_hashes],
        )
        .map_err(LedgerError::Database)?;
    let id: i64 = connection
        .query_row(
            "SELECT id FROM project_scopes WHERE project_hash = ?1",
            params![project_hash],
            |row| row.get(0),
        )
        .map_err(LedgerError::Database)?;
    Ok(Some(id))
}

/// Идемпотентная миграция денормализованных `project_scope_hashes` в справочник `project_scopes`.
/// Для каждого `project_hash` гарантированно выбирается самая длинная цепочка областей.
fn normalize_project_scopes(connection: &Connection) -> Result<u64, LedgerError> {
    let transaction = connection
        .unchecked_transaction()
        .map_err(LedgerError::Database)?;
    transaction
        .execute(
            "INSERT INTO project_scopes (project_hash, scope_hashes_json)
             SELECT project_hash, project_scope_hashes
               FROM commands
              WHERE scope_id IS NULL
                AND project_hash IS NOT NULL AND project_hash != ''
                AND project_scope_hashes IS NOT NULL AND project_scope_hashes != ''
              ORDER BY length(project_scope_hashes) DESC
             ON CONFLICT(project_hash) DO UPDATE
             SET scope_hashes_json = excluded.scope_hashes_json
             WHERE length(excluded.scope_hashes_json) > length(project_scopes.scope_hashes_json)",
            [],
        )
        .map_err(LedgerError::Database)?;
    transaction
        .execute(
            "INSERT INTO project_scopes (project_hash, scope_hashes_json)
             SELECT project_hash, project_scope_hashes
               FROM policy_events
              WHERE scope_id IS NULL
                AND project_hash IS NOT NULL AND project_hash != ''
                AND project_scope_hashes IS NOT NULL AND project_scope_hashes != ''
              ORDER BY length(project_scope_hashes) DESC
             ON CONFLICT(project_hash) DO UPDATE
             SET scope_hashes_json = excluded.scope_hashes_json
             WHERE length(excluded.scope_hashes_json) > length(project_scopes.scope_hashes_json)",
            [],
        )
        .map_err(LedgerError::Database)?;
    let commands_migrated = transaction
        .execute(
            "UPDATE commands
                SET scope_id = (
                        SELECT ps.id FROM project_scopes ps
                         WHERE ps.project_hash = commands.project_hash
                    ),
                    project_scope_hashes = ''
              WHERE scope_id IS NULL
                AND project_hash IS NOT NULL AND project_hash != ''
                AND EXISTS (
                    SELECT 1 FROM project_scopes ps
                     WHERE ps.project_hash = commands.project_hash
                )",
            [],
        )
        .map_err(LedgerError::Database)?;
    let policy_migrated = transaction
        .execute(
            "UPDATE policy_events
                SET scope_id = (
                        SELECT ps.id FROM project_scopes ps
                         WHERE ps.project_hash = policy_events.project_hash
                    ),
                    project_scope_hashes = ''
              WHERE scope_id IS NULL
                AND project_hash IS NOT NULL AND project_hash != ''
                AND EXISTS (
                    SELECT 1 FROM project_scopes ps
                     WHERE ps.project_hash = policy_events.project_hash
                )",
            [],
        )
        .map_err(LedgerError::Database)?;
    // Очищаем дублирующийся текст там, где `scope_id` уже проставлен.
    let commands_cleared = transaction
        .execute(
            "UPDATE commands
                SET project_scope_hashes = ''
              WHERE scope_id IS NOT NULL
                AND COALESCE(project_scope_hashes, '') != ''",
            [],
        )
        .map_err(LedgerError::Database)?;
    let policy_cleared = transaction
        .execute(
            "UPDATE policy_events
                SET project_scope_hashes = ''
              WHERE scope_id IS NOT NULL
                AND project_scope_hashes != ''",
            [],
        )
        .map_err(LedgerError::Database)?;
    transaction.commit().map_err(LedgerError::Database)?;
    Ok((commands_migrated + policy_migrated + commands_cleared + policy_cleared) as u64)
}

/// Проверяет наличие таблицы `project_scopes` для безопасного чтения немигрированных БД.
fn has_project_scopes_schema(connection: &Connection) -> bool {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_scopes'",
            [],
            |_| Ok(()),
        )
        .optional()
        .ok()
        .flatten()
        .is_some()
}

/// Суммирует размер основного файла БД и сопутствующих WAL/SHM файлов на диске.
fn sqlite_storage_bytes(
    connection: &Connection,
    db_path: Option<&Path>,
) -> Result<u64, LedgerError> {
    if let Some(path) = db_path {
        let mut total = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        for suffix in ["-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_os_string();
            sidecar.push(suffix);
            total = total.saturating_add(
                std::fs::metadata(PathBuf::from(sidecar))
                    .map(|m| m.len())
                    .unwrap_or(0),
            );
        }
        return Ok(total);
    }
    let page_size: u64 = connection
        .pragma_query_value(None, "page_size", |row| row.get(0))
        .map_err(LedgerError::Database)?;
    let page_count: u64 = connection
        .pragma_query_value(None, "page_count", |row| row.get(0))
        .map_err(LedgerError::Database)?;
    Ok(page_size.saturating_mul(page_count))
}

impl Ledger {
    pub(super) fn from_read_only_connection(connection: Connection, path: &Path) -> Self {
        let has_project_scopes = has_project_scopes_schema(&connection);
        Self {
            connection,
            db_path: Some(path.to_path_buf()),
            has_project_scopes,
        }
    }

    /// Возвращает SQL-выражение для разрешения `project_scope_hashes` таблицы `commands`.
    pub(super) fn commands_scope_hashes_expr(&self) -> &'static str {
        if self.has_project_scopes {
            "COALESCE((SELECT ps.scope_hashes_json FROM project_scopes ps WHERE ps.id = commands.scope_id), commands.project_scope_hashes, '')"
        } else {
            "COALESCE(commands.project_scope_hashes, '')"
        }
    }

    /// Возвращает SQL-выражение для разрешения `project_scope_hashes` таблицы `policy_events`.
    fn policy_events_scope_hashes_expr(&self) -> &'static str {
        if self.has_project_scopes {
            "COALESCE((SELECT ps.scope_hashes_json FROM project_scopes ps WHERE ps.id = policy_events.scope_id), policy_events.project_scope_hashes, '')"
        } else {
            "COALESCE(policy_events.project_scope_hashes, '')"
        }
    }

    /// Нормализует оставшиеся строки областей проектов, сбрасывает WAL и сжимает БД через `VACUUM`.
    pub fn compact(&self) -> Result<LedgerCompactionReport, LedgerError> {
        let before_bytes = sqlite_storage_bytes(&self.connection, self.db_path.as_deref())?;
        let migrated_rows = if self.has_project_scopes {
            normalize_project_scopes(&self.connection)?
        } else {
            0
        };
        self.connection
            .execute_batch(
                "PRAGMA wal_checkpoint(TRUNCATE);
                 VACUUM;
                 PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .map_err(LedgerError::Database)?;
        let after_bytes = sqlite_storage_bytes(&self.connection, self.db_path.as_deref())?;
        Ok(LedgerCompactionReport {
            before_bytes,
            after_bytes,
            migrated_rows,
        })
    }

    pub fn privacy_pseudonymizer(&self) -> Result<PrivacyPseudonymizer, LedgerError> {
        Ok(PrivacyPseudonymizer {
            key: ledger_identity_key(&self.connection)?,
        })
    }

    /// Read dashboard totals without creating or migrating the ledger.
    ///
    /// The visualizer endpoint is GET-only, so a fresh installation with no ledger file
    /// returns zero totals instead of turning a read into an implicit database write.
    pub fn summaries_read_only(
        path: &Path,
    ) -> Result<(LedgerSummary, EfficiencySummary), LedgerError> {
        if !path.is_file() {
            return Ok((LedgerSummary::default(), EfficiencySummary::default()));
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(LedgerError::Database)?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(LedgerError::Database)?;
        let ledger = Self::from_read_only_connection(connection, path);
        Ok((ledger.summary()?, ledger.efficiency_summary()?))
    }

    /// Collect a complete stats snapshot without schema writes or migrations.
    /// The daemon/installer owns schema reconciliation; concurrent readers must not contend on DDL.
    pub fn stats_collection_read_only(
        path: &Path,
        query: StatsQuery<'_>,
    ) -> Result<StatsCollection, LedgerError> {
        if !path.is_file() {
            return Ok(StatsCollection {
                snapshot: StatsSnapshot::default(),
            });
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(LedgerError::Database)?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(LedgerError::Database)?;
        Self::from_read_only_connection(connection, path).stats_collection(query)
    }

    /// Read exact-path local activity without creating or migrating the ledger.
    pub fn project_activity_read_only(
        path: &Path,
        project_path: &str,
    ) -> Result<ProjectActivitySummary, LedgerError> {
        if !path.is_file() {
            return Ok(ProjectActivitySummary::default());
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(LedgerError::Database)?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(LedgerError::Database)?;
        Self::from_read_only_connection(connection, path).project_activity(project_path)
    }

    /// 0.11.2: the host-capped project totals and last session the dashboard shows beside
    /// `project_activity`, computed by the same queries as `hzr stats --workspace <root>`
    /// (lifetime window, typed v2 plus aggregate-compatible v1 rows), so both surfaces state
    /// the same host-capped net for the same project.
    pub fn project_host_accounting_read_only(
        path: &Path,
        project_path: &str,
    ) -> Result<
        (
            HostVisibleEfficiencySummary,
            Option<hzr_protocol::LastSession>,
        ),
        LedgerError,
    > {
        if !path.is_file() {
            return Ok((
                HostVisibleEfficiencySummary {
                    ceiling_tokens: host_output_ceiling_tokens(),
                    ..HostVisibleEfficiencySummary::default()
                },
                None,
            ));
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(LedgerError::Database)?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(LedgerError::Database)?;
        let ledger = Self::from_read_only_connection(connection, path);
        Ok((
            ledger.host_visible_efficiency_summary(Some(project_path), None, false)?,
            ledger.last_session_summary(Some(project_path))?,
        ))
    }

    /// Read one already-pseudonymized session selected from project-scoped dashboard activity.
    /// Raw session identifiers are never accepted or returned by this surface.
    pub fn session_roi_read_only(
        path: &Path,
        project_path: &str,
        session_hash: &str,
    ) -> Result<(SessionEfficiencySummary, SessionEconomicSummary), LedgerError> {
        if !session_hash.starts_with("hmac-sha256:") {
            return Err(LedgerError::InvalidPrivacyIdentity(
                "dashboard session identity must be an HMAC digest".into(),
            ));
        }
        if !path.is_file() {
            return Ok((
                SessionEfficiencySummary::default(),
                SessionEconomicSummary::default(),
            ));
        }
        let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(LedgerError::Database)?;
        connection
            .busy_timeout(std::time::Duration::from_secs(5))
            .map_err(LedgerError::Database)?;
        let ledger = Self::from_read_only_connection(connection, path);
        let project_hash = privacy_identity_hash("project", project_path);
        Ok((
            ledger.session_efficiency_summary_for_hashes(
                session_hash,
                session_hash,
                Some(&project_hash),
            )?,
            ledger.session_economic_summary_for_hashes(session_hash, session_hash, project_path)?,
        ))
    }

    pub fn open(path: &Path) -> Result<Self, LedgerError> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| LedgerError::Directory {
                path: parent.to_path_buf(),
                source,
            })?;
            set_owner_only(parent, 0o700);
        }
        // Own the database file before SQLite does, so it and the -wal/-shm
        // siblings inherit owner-only mode instead of the process umask. The
        // ledger records every command an agent ran in this workspace.
        create_private_file(path);
        let connection = Connection::open(path).map_err(LedgerError::Database)?;
        restrict_db_files(path);
        // Устанавливаем `busy_timeout` первой инструкцией до переключения в WAL,
        // чтобы параллельные открытия БД не падали с `SQLITE_BUSY` при смене режима журнала.
        connection
            .execute_batch(
                "PRAGMA busy_timeout=5000;
                 PRAGMA journal_mode=WAL;
                 PRAGMA wal_autocheckpoint=1000;
                 CREATE TABLE IF NOT EXISTS project_scopes (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    project_hash TEXT NOT NULL UNIQUE,
                    scope_hashes_json TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS usage_records (
                    trace_id TEXT PRIMARY KEY,
                    created_at_ms INTEGER NOT NULL,
                    provider TEXT,
                    model TEXT,
                    actual_input INTEGER,
                    actual_output INTEGER,
                    actual_reasoning INTEGER,
                    actual_cache_write INTEGER,
                    actual_cache_read INTEGER,
                    estimated_input INTEGER,
                    estimated_output INTEGER,
                    estimate_method TEXT,
                    turns INTEGER NOT NULL,
                    retries INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL,
                    outcome TEXT NOT NULL,
                    policy_version TEXT NOT NULL,
                    cost_microusd INTEGER,
                    project_path TEXT NOT NULL DEFAULT ''
                 );
                 CREATE INDEX IF NOT EXISTS idx_usage_created
                    ON usage_records(created_at_ms DESC);
                 CREATE TABLE IF NOT EXISTS commands (
                    id INTEGER PRIMARY KEY,
                    timestamp TEXT NOT NULL,
                    original_cmd TEXT NOT NULL,
                    rtk_cmd TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    saved_tokens INTEGER NOT NULL,
                    savings_pct REAL NOT NULL,
                    exec_time_ms INTEGER DEFAULT 0,
                    project_path TEXT DEFAULT '',
                    agent TEXT,
                    session_id TEXT,
                    channel TEXT NOT NULL DEFAULT 'hook_cli',
                    measurement TEXT NOT NULL DEFAULT 'estimated',
                    route TEXT,
                    operation_kind TEXT,
                    operation_mode TEXT,
                    accounting_stage TEXT,
                    requested_mode TEXT,
                    effective_mode TEXT,
                    search_strategy TEXT,
                    search_fallback_code TEXT,
                    search_include_content INTEGER,
                    result_limit INTEGER,
                    path_scope_count INTEGER,
                    filter_level TEXT,
                    range_from INTEGER,
                    range_to INTEGER,
                    source_bytes INTEGER,
                    operation_family TEXT,
                    command_hash TEXT,
                    project_hash TEXT,
                    project_scope_hashes TEXT,
                    session_hash TEXT,
                    agent_hash TEXT,
                    producer_version TEXT,
                    accounting_policy_version TEXT,
                    evasion_class TEXT,
                    wrapper_depth INTEGER,
                    interpreter_kind TEXT,
                    path_form TEXT,
                    stage_count INTEGER,
                    hatch_marker INTEGER,
                    avoidable INTEGER,
                    enforcement_tier TEXT,
                    fidelity_reason TEXT,
                    fidelity_validation TEXT,
                    replacement_capability TEXT,
                    replacement_route TEXT,
                    replacement_reason TEXT,
                    fidelity_reservation_id TEXT,
                    host_grant_applied INTEGER NOT NULL DEFAULT 0
                 );
                 CREATE INDEX IF NOT EXISTS idx_timestamp ON commands(timestamp);
                 CREATE INDEX IF NOT EXISTS idx_commands_unix_timestamp
                    ON commands(CAST(strftime('%s', timestamp) AS INTEGER));
                 CREATE INDEX IF NOT EXISTS idx_project_path_timestamp
                    ON commands(project_path, timestamp);
                 CREATE TABLE IF NOT EXISTS engine_accounting_receipts (
                    correlation_id TEXT NOT NULL,
                    sequence INTEGER NOT NULL,
                    occurred_at_ms INTEGER NOT NULL,
                    engine_version TEXT NOT NULL,
                    manifest_sha256 TEXT NOT NULL,
                    content_manifest_sha256 TEXT NOT NULL,
                    PRIMARY KEY (correlation_id, sequence)
                 );
                 CREATE TABLE IF NOT EXISTS parse_failures (
                    id INTEGER PRIMARY KEY,
                    timestamp TEXT NOT NULL,
                    raw_command TEXT NOT NULL,
                    error_message TEXT NOT NULL,
                    fallback_succeeded INTEGER NOT NULL DEFAULT 0,
                    command_hash TEXT,
                    error_hash TEXT,
                    producer_version TEXT,
                    accounting_policy_version TEXT
                 );
                 CREATE INDEX IF NOT EXISTS idx_pf_timestamp ON parse_failures(timestamp);
                 CREATE TABLE IF NOT EXISTS tracking_meta (
                    key TEXT PRIMARY KEY,
                    value INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS hzr_migrations (
                    key TEXT PRIMARY KEY,
                    completed_at_ms INTEGER NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS ledger_privacy_meta (
                    key TEXT PRIMARY KEY,
                    value TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS policy_events (
                    id INTEGER PRIMARY KEY,
                    timestamp TEXT NOT NULL,
                    project_hash TEXT NOT NULL DEFAULT '',
                    project_scope_hashes TEXT NOT NULL DEFAULT '',
                    session_hash TEXT,
                    agent TEXT,
                    agent_hash TEXT,
                    evasion_class TEXT NOT NULL,
                    wrapper_depth INTEGER NOT NULL,
                    interpreter_kind TEXT,
                    path_form TEXT NOT NULL,
                    stage_count INTEGER NOT NULL,
                    hatch_marker INTEGER NOT NULL,
                    avoidable INTEGER NOT NULL,
                    enforcement_tier TEXT NOT NULL,
                    fidelity_reason TEXT,
                    fidelity_validation TEXT NOT NULL,
                    decision TEXT NOT NULL,
                    replacement_family TEXT,
                    command_hash TEXT,
                    producer_version TEXT NOT NULL,
                    accounting_policy_version TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_policy_events_timestamp
                    ON policy_events(timestamp);
                 CREATE INDEX IF NOT EXISTS idx_policy_events_session
                    ON policy_events(session_hash, timestamp);
                 CREATE TABLE IF NOT EXISTS provider_economic_receipts (
                    receipt_hash TEXT PRIMARY KEY,
                    payload_hash TEXT NOT NULL,
                    created_at_ms INTEGER NOT NULL,
                    observed_at_ms INTEGER NOT NULL,
                    source TEXT NOT NULL,
                    harness TEXT NOT NULL,
                    provider TEXT NOT NULL,
                    model TEXT NOT NULL,
                    method TEXT NOT NULL,
                    currency TEXT NOT NULL,
                    session_hash TEXT NOT NULL,
                    project_hash TEXT NOT NULL DEFAULT '',
                    project_scope_hashes TEXT NOT NULL DEFAULT '',
                    baseline_usage_json TEXT NOT NULL,
                    delivered_usage_json TEXT NOT NULL,
                    invoice_baseline_microunits INTEGER,
                    invoice_delivered_microunits INTEGER,
                    public_baseline_microunits INTEGER,
                    public_delivered_microunits INTEGER,
                    price_table_identity TEXT,
                    price_entry_version TEXT,
                    public_estimate_enabled INTEGER NOT NULL,
                    provenance TEXT NOT NULL DEFAULT 'user_supplied',
                    externally_verified INTEGER NOT NULL DEFAULT 0,
                    result_json TEXT NOT NULL DEFAULT '',
                    producer_version TEXT NOT NULL
                 );
                 CREATE INDEX IF NOT EXISTS idx_provider_economic_session
                    ON provider_economic_receipts(session_hash, observed_at_ms);
                 CREATE INDEX IF NOT EXISTS idx_provider_economic_project
                    ON provider_economic_receipts(project_hash, observed_at_ms);
                 CREATE TABLE IF NOT EXISTS legacy_command_imports (
                    source_id TEXT NOT NULL,
                    source_row_id INTEGER NOT NULL,
                    PRIMARY KEY (source_id, source_row_id)
                 );
                 CREATE TABLE IF NOT EXISTS legacy_parse_failure_imports (
                    source_id TEXT NOT NULL,
                    source_row_id INTEGER NOT NULL,
                    PRIMARY KEY (source_id, source_row_id)
                 );",
            )
            .map_err(LedgerError::Database)?;
        agents::init_agent_schema(&connection)?; // 0.9.1
        initialize_identity_hmac(&connection)?;
        let _ = connection.execute("ALTER TABLE commands ADD COLUMN agent TEXT", []);
        let _ = connection.execute(
            "ALTER TABLE provider_economic_receipts ADD COLUMN provenance TEXT NOT NULL DEFAULT 'user_supplied'",
            [],
        );
        let _ = connection.execute(
            "ALTER TABLE provider_economic_receipts ADD COLUMN externally_verified INTEGER NOT NULL DEFAULT 0",
            [],
        );
        let _ = connection.execute(
            "ALTER TABLE provider_economic_receipts ADD COLUMN result_json TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = connection.execute("ALTER TABLE commands ADD COLUMN session_id TEXT", []);
        let _ = connection.execute("ALTER TABLE policy_events ADD COLUMN command_hash TEXT", []);
        let _ = connection.execute(
            "ALTER TABLE commands ADD COLUMN channel TEXT NOT NULL DEFAULT 'hook_cli'",
            [],
        );
        let _ = connection.execute(
            "ALTER TABLE commands ADD COLUMN measurement TEXT NOT NULL DEFAULT 'estimated'",
            [],
        );
        let _ = connection.execute("ALTER TABLE commands ADD COLUMN route TEXT", []);
        for column in [
            "operation_kind TEXT",
            "operation_mode TEXT",
            "accounting_stage TEXT",
            "requested_mode TEXT",
            "effective_mode TEXT",
            "search_strategy TEXT",
            "search_fallback_code TEXT",
            "search_include_content INTEGER",
            "result_limit INTEGER",
            "path_scope_count INTEGER",
            "filter_level TEXT",
            "range_from INTEGER",
            "range_to INTEGER",
            "source_bytes INTEGER",
            "operation_family TEXT",
            "command_hash TEXT",
            "project_hash TEXT",
            "project_scope_hashes TEXT",
            "session_hash TEXT",
            "agent_hash TEXT",
            "producer_version TEXT",
            "accounting_policy_version TEXT",
            "evasion_class TEXT",
            "wrapper_depth INTEGER",
            "interpreter_kind TEXT",
            "path_form TEXT",
            "stage_count INTEGER",
            "hatch_marker INTEGER",
            "avoidable INTEGER",
            "enforcement_tier TEXT",
            "fidelity_reason TEXT",
            "fidelity_validation TEXT",
            "replacement_capability TEXT",
            "replacement_route TEXT",
            "replacement_reason TEXT",
            "fidelity_reservation_id TEXT",
            "host_grant_applied INTEGER NOT NULL DEFAULT 0",
            "command_summary TEXT", // 0.9.1
            "scope_id INTEGER",
        ] {
            let _ = connection.execute(&format!("ALTER TABLE commands ADD COLUMN {column}"), []);
        }
        let _ = connection.execute("ALTER TABLE policy_events ADD COLUMN scope_id INTEGER", []);
        connection
            .execute(
                "CREATE INDEX IF NOT EXISTS idx_commands_scope_id ON commands(scope_id)",
                [],
            )
            .map_err(LedgerError::Database)?;
        connection
            .execute(
                "CREATE INDEX IF NOT EXISTS idx_policy_events_scope_id ON policy_events(scope_id)",
                [],
            )
            .map_err(LedgerError::Database)?;
        connection
            .execute(
                "CREATE UNIQUE INDEX IF NOT EXISTS idx_commands_fidelity_reservation
                   ON commands(fidelity_reservation_id)
                 WHERE fidelity_reservation_id IS NOT NULL",
                [],
            )
            .map_err(LedgerError::Database)?;
        connection
            .execute(
                "CREATE INDEX IF NOT EXISTS idx_commands_session_accounting_project
                   ON commands(session_hash, accounting_policy_version, project_hash)",
                [],
            )
            .map_err(LedgerError::Database)?;
        connection
            .execute(
                "CREATE INDEX IF NOT EXISTS idx_provider_economic_session_project
                   ON provider_economic_receipts(session_hash, project_hash)",
                [],
            )
            .map_err(LedgerError::Database)?;
        // Идемпотентно: существующие БД получают колонку; повторный ALTER безопасно игнорируется.
        let _ = connection.execute(
            "ALTER TABLE usage_records ADD COLUMN project_path TEXT NOT NULL DEFAULT ''",
            [],
        );
        let _ = connection.execute("ALTER TABLE usage_records ADD COLUMN project_hash TEXT", []);
        let _ = connection.execute(
            "ALTER TABLE usage_records ADD COLUMN project_scope_hashes TEXT",
            [],
        );
        let _ = connection.execute(
            "ALTER TABLE usage_records ADD COLUMN producer_version TEXT",
            [],
        );
        for column in [
            "command_hash TEXT",
            "error_hash TEXT",
            "producer_version TEXT",
            "accounting_policy_version TEXT",
        ] {
            let _ = connection.execute(
                &format!("ALTER TABLE parse_failures ADD COLUMN {column}"),
                [],
            );
        }
        migrate_legacy_ledgers(&connection, path)?;
        scrub_sensitive_ledger_payloads(&connection)?;
        // Однократная идемпотентная нормализация исторических `project_scope_hashes` в `project_scopes`.
        let scopes_migrated: bool = connection
            .query_row(
                "SELECT 1 FROM hzr_migrations WHERE key = 'project_scopes_v1'",
                [],
                |_| Ok(true),
            )
            .optional()
            .map_err(LedgerError::Database)?
            .unwrap_or(false);
        if !scopes_migrated {
            normalize_project_scopes(&connection)?;
            connection
                .execute(
                    "INSERT OR REPLACE INTO hzr_migrations (key, completed_at_ms) VALUES ('project_scopes_v1', ?1)",
                    params![now_ms()],
                )
                .map_err(LedgerError::Database)?;
        }
        Ok(Self {
            connection,
            db_path: Some(path.to_path_buf()),
            has_project_scopes: true,
        })
    }

    pub fn record(&self, record: &LedgerRecord) -> Result<(), LedgerError> {
        let (project_hash, project_scope_hashes) = project_hashes(&record.project_path);
        self.connection
            .execute(
                "INSERT INTO usage_records (
                    trace_id, created_at_ms, provider, model,
                    actual_input, actual_output, actual_reasoning,
                    actual_cache_write, actual_cache_read,
                    estimated_input, estimated_output, estimate_method,
                    turns, retries, latency_ms, outcome, policy_version, cost_microusd,
                    project_path, project_hash, project_scope_hashes, producer_version
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
                    ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22
                 ) ON CONFLICT(trace_id) DO NOTHING",
                params![
                    record.trace_id.as_str(),
                    now_ms(),
                    record.provider.as_deref(),
                    record.model.as_deref(),
                    record.usage.actual.input_tokens,
                    record.usage.actual.output_tokens,
                    record.usage.actual.reasoning_tokens,
                    record.usage.actual.cache_write_tokens,
                    record.usage.actual.cache_read_tokens,
                    record.usage.estimated.input_tokens,
                    record.usage.estimated.output_tokens,
                    record.usage.estimated.method.as_deref(),
                    record.turns,
                    record.retries,
                    record.latency_ms,
                    record.outcome.as_str(),
                    record.policy_version.as_str(),
                    record.cost_microusd,
                    if record.project_path.is_empty() {
                        ""
                    } else {
                        "[redacted]"
                    },
                    project_hash,
                    project_scope_hashes,
                    CURRENT_PRODUCER_VERSION,
                ],
            )
            .map_err(LedgerError::Database)?;
        Ok(())
    }

    pub fn record_provider_receipt(
        &self,
        receipt: &ProviderEconomicReceipt,
        catalog: Option<&PricingCatalog>,
        pricing_unavailable_reason: Option<&str>,
    ) -> Result<ProviderReceiptRecordResult, LedgerError> {
        validate_receipt(receipt).map_err(LedgerError::Billing)?;
        let key = ledger_identity_key(&self.connection)?;
        let public_payload_hash = receipt_payload_hash(receipt).map_err(LedgerError::Billing)?;
        let payload_hash = keyed_identity_hash(
            key.as_bytes(),
            "provider-receipt-payload",
            &public_payload_hash,
        );
        let receipt_hash =
            keyed_identity_hash(key.as_bytes(), "provider-receipt", &receipt.receipt_id);
        let existing = self
            .connection
            .query_row(
                "SELECT payload_hash, result_json
                   FROM provider_economic_receipts WHERE receipt_hash = ?1",
                [&receipt_hash],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(LedgerError::Database)?;
        if let Some((existing_hash, result_json)) = existing {
            if existing_hash != payload_hash {
                return Err(LedgerError::InvalidOperation(
                    "provider receipt id was already used with different content".into(),
                ));
            }
            if result_json.is_empty() {
                return Err(LedgerError::InvalidOperation(
                    "stored provider receipt predates replay-safe result snapshots".into(),
                ));
            }
            let mut result: ProviderReceiptRecordResult =
                serde_json::from_str(&result_json).map_err(LedgerError::Serialize)?;
            result.recorded = false;
            result.idempotent_replay = true;
            return Ok(result);
        }
        validate_receipt_observed_at(receipt, now_ms()).map_err(LedgerError::Billing)?;
        let reported_actual = match (
            receipt.actual_baseline_cost_microunits,
            receipt.actual_delivered_cost_microunits,
        ) {
            (Some(baseline), Some(delivered)) => Some(EconomicAmount {
                currency: receipt.currency.clone(),
                baseline_microunits: baseline,
                delivered_microunits: delivered,
                savings_microunits: signed_u64_difference(baseline, delivered)?,
            }),
            (None, None) => None,
            _ => {
                return Err(LedgerError::Billing(BillingError::InvalidReceipt(
                    "actual provider cost requires both baseline and delivered amounts".into(),
                )));
            }
        };
        let (public_estimate, unavailable_reason) = if receipt.enable_public_estimate {
            match catalog {
                Some(catalog) => match price_receipt(catalog, receipt) {
                    Ok(estimate) => (Some(estimate), None),
                    Err(BillingError::PricingUnavailable(reason)) => (None, Some(reason)),
                    Err(error) => return Err(LedgerError::Billing(error)),
                },
                None => (
                    None,
                    Some(
                        pricing_unavailable_reason
                            .unwrap_or("public pricing catalog is unavailable")
                            .to_owned(),
                    ),
                ),
            }
        } else {
            (
                None,
                Some("public pricing estimate is disabled for this receipt".into()),
            )
        };
        let result = ProviderReceiptRecordResult {
            recorded: true,
            idempotent_replay: false,
            receipt_hash: receipt_hash.clone(),
            reported_actual: reported_actual.clone(),
            provenance: ReceiptProvenance::UserSupplied,
            externally_verified: false,
            public_estimate: public_estimate.clone(),
            unavailable_reason: unavailable_reason.clone(),
        };
        let result_json = serde_json::to_string(&result).map_err(LedgerError::Serialize)?;
        let (project_hash, project_scope_hashes) = project_hashes(&receipt.project_path);
        let session_hash = session_identity_hash(&self.connection, &receipt.session_id)?;
        let baseline_json =
            serde_json::to_string(&receipt.baseline).map_err(LedgerError::Serialize)?;
        let delivered_json =
            serde_json::to_string(&receipt.delivered).map_err(LedgerError::Serialize)?;
        self.connection
            .execute(
                "INSERT INTO provider_economic_receipts (
                    receipt_hash, payload_hash, created_at_ms, observed_at_ms, source,
                    harness, provider, model, method, currency, session_hash,
                    project_hash, project_scope_hashes, baseline_usage_json, delivered_usage_json,
                    invoice_baseline_microunits, invoice_delivered_microunits,
                    public_baseline_microunits, public_delivered_microunits,
                    price_table_identity, price_entry_version, public_estimate_enabled,
                    provenance, externally_verified, result_json, producer_version
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)",
                params![
                    receipt_hash,
                    payload_hash,
                    now_ms(),
                    receipt.observed_at_ms,
                    receipt.source,
                    receipt.harness,
                    receipt.provider,
                    receipt.model,
                    receipt.method,
                    receipt.currency,
                    session_hash,
                    project_hash,
                    project_scope_hashes,
                    baseline_json,
                    delivered_json,
                    reported_actual
                        .as_ref()
                        .map(|value| value.baseline_microunits),
                    reported_actual
                        .as_ref()
                        .map(|value| value.delivered_microunits),
                    public_estimate
                        .as_ref()
                        .map(|value| value.amount.baseline_microunits),
                    public_estimate
                        .as_ref()
                        .map(|value| value.amount.delivered_microunits),
                    public_estimate
                        .as_ref()
                        .map(|value| value.price_table_identity.as_str()),
                    public_estimate
                        .as_ref()
                        .map(|value| value.entry_version.as_str()),
                    receipt.enable_public_estimate,
                    "user_supplied",
                    false,
                    result_json,
                    CURRENT_PRODUCER_VERSION,
                ],
            )
            .map_err(LedgerError::Database)?;
        Ok(result)
    }

    pub fn session_economic_summary(
        &self,
        session_id: &str,
        project_path: &str,
    ) -> Result<SessionEconomicSummary, LedgerError> {
        let (session_hash, legacy_session_hash) =
            session_identity_hashes(&self.connection, session_id)?;
        self.session_economic_summary_for_hashes(&session_hash, &legacy_session_hash, project_path)
    }

    fn session_economic_summary_for_hashes(
        &self,
        session_hash: &str,
        legacy_session_hash: &str,
        project_path: &str,
    ) -> Result<SessionEconomicSummary, LedgerError> {
        let project_hash = privacy_identity_hash("project", project_path);
        let rows = self
            .connection
            .prepare_cached(
                "SELECT currency,
                        invoice_baseline_microunits, invoice_delivered_microunits,
                        public_baseline_microunits, public_delivered_microunits,
                        price_table_identity, provenance, externally_verified
                   FROM provider_economic_receipts
                  WHERE session_hash IN (?1, ?2)
                    AND project_hash = ?3",
            )
            .map_err(LedgerError::Database)?
            .query_map(
                params![session_hash, legacy_session_hash, project_hash],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<u64>>(1)?,
                        row.get::<_, Option<u64>>(2)?,
                        row.get::<_, Option<u64>>(3)?,
                        row.get::<_, Option<u64>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, bool>(7)?,
                    ))
                },
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        aggregate_economic_rows(&rows, "this session")
    }

    /// Aggregate every provider receipt attributed to one project, or to the whole ledger.
    ///
    /// `hzr stats` needs the money view at the two scopes an operator actually reasons about —
    /// "what did this repository cost me" and "what has HZR cost me overall" — and the receipt
    /// table is already indexed by `(project_hash, observed_at_ms)` for exactly this read. The
    /// session variant above stays as it is; both share `aggregate_economic_rows`, so the
    /// single-currency, complete-pair and provenance rules cannot drift between scopes.
    pub fn economic_scope_summary(
        &self,
        project_path: Option<&str>,
    ) -> Result<EconomicScopeSummary, LedgerError> {
        let project_hash = project_path.map(|value| privacy_identity_hash("project", value));
        let rows = self
            .connection
            .prepare_cached(
                "SELECT currency,
                        invoice_baseline_microunits, invoice_delivered_microunits,
                        public_baseline_microunits, public_delivered_microunits,
                        price_table_identity, provenance, externally_verified
                   FROM provider_economic_receipts
                  WHERE ?1 IS NULL OR project_hash = ?1",
            )
            .map_err(LedgerError::Database)?
            .query_map(params![project_hash], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<u64>>(1)?,
                    row.get::<_, Option<u64>>(2)?,
                    row.get::<_, Option<u64>>(3)?,
                    row.get::<_, Option<u64>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, bool>(7)?,
                ))
            })
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        let scope_label = if project_path.is_some() {
            "this project"
        } else {
            "the global ledger"
        };
        aggregate_economic_rows(&rows, scope_label)
    }

    pub fn find(&self, trace_id: &TraceId) -> Result<Option<LedgerRecord>, LedgerError> {
        self.connection
            .query_row(
                "SELECT provider, model, actual_input, actual_output, actual_reasoning,
                        actual_cache_write, actual_cache_read, estimated_input,
                        estimated_output, estimate_method, turns, retries, latency_ms,
                        outcome, policy_version, cost_microusd, project_path
                   FROM usage_records WHERE trace_id = ?1",
                [trace_id.as_str()],
                |row| {
                    Ok(LedgerRecord {
                        trace_id: trace_id.clone(),
                        provider: row.get(0)?,
                        model: row.get(1)?,
                        usage: Usage {
                            actual: hzr_protocol::ActualUsage {
                                input_tokens: row.get(2)?,
                                output_tokens: row.get(3)?,
                                reasoning_tokens: row.get(4)?,
                                cache_write_tokens: row.get(5)?,
                                cache_read_tokens: row.get(6)?,
                            },
                            estimated: hzr_protocol::EstimatedUsage {
                                input_tokens: row.get(7)?,
                                output_tokens: row.get(8)?,
                                method: row.get(9)?,
                            },
                        },
                        turns: row.get(10)?,
                        retries: row.get(11)?,
                        latency_ms: row.get(12)?,
                        outcome: row.get(13)?,
                        policy_version: row.get(14)?,
                        cost_microusd: row.get(15)?,
                        project_path: row.get(16)?,
                    })
                },
            )
            .optional()
            .map_err(LedgerError::Database)
    }

    pub fn summary(&self) -> Result<LedgerSummary, LedgerError> {
        self.summary_scoped(None, None)
    }

    /// Суммирует только чеки с совпадающим project_path; пустые (legacy) строки не входят.
    pub fn summary_for_project(&self, project_path: &str) -> Result<LedgerSummary, LedgerError> {
        self.summary_scoped(Some(project_path), None)
    }

    /// Collect every public stats section against one immutable scope and cutoff.
    pub fn stats_snapshot(&self, query: StatsQuery<'_>) -> Result<StatsSnapshot, LedgerError> {
        Ok(self.stats_collection(query)?.snapshot)
    }

    pub fn stats_collection(&self, query: StatsQuery<'_>) -> Result<StatsCollection, LedgerError> {
        let transaction = self
            .connection
            .is_autocommit()
            .then(|| self.connection.unchecked_transaction())
            .transpose()
            .map_err(LedgerError::Database)?;
        let by_family = self.operation_family_summary(
            query.project_path,
            query.since_unix_seconds,
            query.include_legacy_versions,
        )?;
        let collection = StatsCollection {
            snapshot: StatsSnapshot {
                explicit_delivery: self.delivery_summary(query, None)?,
                efficiency: self.efficiency_summary_scoped(
                    query.project_path,
                    query.since_unix_seconds,
                    query.include_legacy_versions,
                )?,
                host_visible_efficiency: self.host_visible_efficiency_summary(
                    query.project_path,
                    query.since_unix_seconds,
                    query.include_legacy_versions,
                )?,
                bypass: self.bypass_summary_scoped(
                    query.project_path,
                    query.since_unix_seconds,
                    query.include_legacy_versions,
                )?,
                provider_usage: self
                    .summary_scoped(query.project_path, query.since_unix_seconds)?,
                by_family,
                evasion: self.evasion_summary(query)?,
                project_avoided_tokens_estimated: match query.economics_project_path {
                    Some(project) => self.net_avoided_tokens_scoped(
                        Some(project),
                        query.since_unix_seconds,
                        query.include_legacy_versions,
                    )?,
                    None => 0,
                },
                global_avoided_tokens_estimated: self.net_avoided_tokens_scoped(
                    None,
                    query.since_unix_seconds,
                    query.include_legacy_versions,
                )?,
                project_economics: self.economic_scope_summary(query.economics_project_path)?,
                global_economics: self.economic_scope_summary(None)?,
                // 0.11.2
                last_session: self
                    .last_session_summary(query.economics_project_path.or(query.project_path))?,
            },
        };
        if let Some(transaction) = transaction {
            transaction.commit().map_err(LedgerError::Database)?;
        }
        Ok(collection)
    }

    /// Aggregate evasion evidence without returning commands, paths, arguments, or identities.
    pub fn evasion_summary(&self, query: StatsQuery<'_>) -> Result<EvasionSummary, LedgerError> {
        let version_predicate = accounting_policy_predicate(query.include_legacy_versions);
        let cmd_scope_expr = self.commands_scope_hashes_expr();
        let sql = format!(
            "SELECT evasion_class, COUNT(*), COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(CASE WHEN avoidable = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN avoidable = 1 THEN output_tokens ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN hatch_marker = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN hatch_marker = 1 THEN output_tokens ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN hatch_marker = 1 AND fidelity_validation NOT IN
                        ('valid', 'not_requested') THEN 1 ELSE 0 END), 0)
               FROM commands
              WHERE evasion_class IS NOT NULL
                AND (?1 IS NULL OR instr('|' || {cmd_scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND (?2 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?2)
                AND ({version_predicate})
              GROUP BY evasion_class"
        );
        let project_hash = query
            .project_path
            .map(|value| privacy_identity_hash("project", value));
        let mut statement = self
            .connection
            .prepare(&sql)
            .map_err(LedgerError::Database)?;
        let rows = statement
            .query_map(params![project_hash, query.since_unix_seconds], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, u64>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, u64>(3)?,
                    row.get::<_, u64>(4)?,
                    row.get::<_, u64>(5)?,
                    row.get::<_, u64>(6)?,
                    row.get::<_, u64>(7)?,
                ))
            })
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        let mut summary = EvasionSummary {
            default_allowance: FidelityAllowance::default(),
            ..EvasionSummary::default()
        };
        for (
            class,
            operations,
            delivered,
            avoidable_operations,
            avoidable_tokens,
            fidelity_ops,
            fidelity_tokens,
            invalid,
        ) in rows
        {
            let Some(class) = parse_evasion_class(&class) else {
                continue;
            };
            summary.by_class.push(EvasionClassSummary {
                class,
                operations,
                delivered_tokens: delivered,
                avoidable_operations,
                avoidable_tokens,
            });
            summary.fidelity_operations = summary.fidelity_operations.saturating_add(fidelity_ops);
            summary.fidelity_delivered_tokens = summary
                .fidelity_delivered_tokens
                .saturating_add(fidelity_tokens);
            summary.fidelity_invalid_operations =
                summary.fidelity_invalid_operations.saturating_add(invalid);
        }
        summary.by_class.sort_by(|left, right| {
            right
                .delivered_tokens
                .cmp(&left.delivered_tokens)
                .then_with(|| left.class.cmp(&right.class))
        });
        let policy_scope_expr = self.policy_events_scope_hashes_expr();
        let policy_sql = format!(
            "SELECT evasion_class, decision, COUNT(*),
                    COALESCE(SUM(CASE WHEN avoidable = 1 THEN 1 ELSE 0 END), 0)
               FROM policy_events
              WHERE (?1 IS NULL OR instr('|' || {policy_scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND (?2 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?2)
                AND ({version_predicate})
              GROUP BY evasion_class, decision"
        );
        let mut policy_statement = self
            .connection
            .prepare(&policy_sql)
            .map_err(LedgerError::Database)?;
        let policy_rows = policy_statement
            .query_map(params![project_hash, query.since_unix_seconds], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, u64>(2)?,
                    row.get::<_, u64>(3)?,
                ))
            })
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        for (class, decision, attempts, avoidable_attempts) in policy_rows {
            let (Some(class), Some(decision)) = (
                parse_evasion_class(&class),
                parse_policy_decision(&decision),
            ) else {
                continue;
            };
            summary.policy_attempts = summary.policy_attempts.saturating_add(attempts);
            summary.policy_by_class.push(PolicyEventSummary {
                class,
                decision,
                attempts,
                avoidable_attempts,
            });
        }
        summary.policy_by_class.sort_by(|left, right| {
            right
                .attempts
                .cmp(&left.attempts)
                .then_with(|| left.class.cmp(&right.class))
                .then_with(|| left.decision.cmp(&right.decision))
        });
        Ok(summary)
    }

    /// Current per-session allowance state. The raw session identifier is used only to derive a
    /// domain-separated hash and is never returned or persisted by this query.
    pub fn fidelity_session_usage(
        &self,
        session_id: &str,
        allowance: FidelityAllowance,
    ) -> Result<FidelitySessionUsage, LedgerError> {
        let (session_hash, legacy_session_hash) =
            session_identity_hashes(&self.connection, session_id)?;
        let (operations, delivered_tokens) = self
            .connection
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(output_tokens), 0) FROM commands
              WHERE session_hash IN (?1, ?2) AND hatch_marker = 1
                AND accounting_policy_version IN (?3, ?4)",
                params![
                    session_hash,
                    legacy_session_hash,
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    LEGACY_ACCOUNTING_POLICY_VERSION_V1
                ],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
            )
            .map_err(LedgerError::Database)?;
        Ok(FidelitySessionUsage {
            operations,
            delivered_tokens,
            remaining_operations: allowance.max_operations.saturating_sub(operations),
            remaining_tokens: allowance
                .max_delivered_tokens
                .saturating_sub(delivered_tokens),
            exhausted: operations >= allowance.max_operations
                || delivered_tokens >= allowance.max_delivered_tokens,
        })
    }

    pub fn session_efficiency_summary(
        &self,
        session_id: &str,
    ) -> Result<SessionEfficiencySummary, LedgerError> {
        let (session_hash, legacy_session_hash) =
            session_identity_hashes(&self.connection, session_id)?;
        self.session_efficiency_summary_for_hashes(&session_hash, &legacy_session_hash, None)
    }

    fn session_efficiency_summary_for_hashes(
        &self,
        session_hash: &str,
        legacy_session_hash: &str,
        project_hash: Option<&str>,
    ) -> Result<SessionEfficiencySummary, LedgerError> {
        let neutral_predicate = savings_neutral_sql_predicate("rtk_cmd");
        let scope_expr = self.commands_scope_hashes_expr();
        let measured_scope = format!(
            "session_hash IN (?1, ?2)
               AND accounting_policy_version = ?3
               AND measurement = 'estimated'
               AND COALESCE(route, '') != 'native_unaccounted'
               AND accounting_stage = 'internal_transport'
               AND (?4 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?4 || '|') > 0)"
        );
        let totals_query = format!(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN ({neutral_predicate})
                                  THEN output_tokens ELSE input_tokens END), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(CASE WHEN NOT ({neutral_predicate}) AND input_tokens > output_tokens
                                  THEN input_tokens - output_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN NOT ({neutral_predicate}) AND output_tokens > input_tokens
                                  THEN output_tokens - input_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN ({neutral_predicate})
                                  THEN 0 ELSE input_tokens - output_tokens END), 0)
             FROM commands WHERE {measured_scope}"
        );
        let mut summary = self
            .connection
            .query_row(
                &totals_query,
                params![
                    session_hash,
                    legacy_session_hash,
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    project_hash,
                ],
                |row| {
                    Ok(SessionEfficiencySummary {
                        explicit_delivery: DeliverySummary::default(),
                        operations: row.get(0)?,
                        baseline_tokens_estimated: row.get(1)?,
                        delivered_tokens_estimated: row.get(2)?,
                        gross_avoided_tokens_estimated: row.get(3)?,
                        regression_tokens_estimated: row.get(4)?,
                        net_avoided_tokens_estimated: row.get(5)?,
                        total_observed_operations: 0,
                        stage_excluded_operations: 0,
                        excluded_legacy_operations: 0,
                        top_commands: Vec::new(),
                    })
                },
            )
            .map_err(LedgerError::Database)?;
        let observed_query = format!(
            "SELECT
                    COALESCE(SUM(accounting_policy_version = ?3), 0),
                    COALESCE(SUM(accounting_policy_version = ?3 AND
                        COALESCE(accounting_stage, 'unknown') != 'internal_transport'), 0),
                    COALESCE(SUM(COALESCE(accounting_policy_version, '') != ?3), 0)
                   FROM commands
                  WHERE session_hash IN (?1, ?2)
                    AND (?4 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?4 || '|') > 0)"
        );
        let (total_observed, stage_excluded, excluded_legacy) = self
            .connection
            .query_row(
                &observed_query,
                params![
                    session_hash,
                    legacy_session_hash,
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    project_hash,
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .map_err(LedgerError::Database)?;
        summary.explicit_delivery = self.delivery_summary_for_scope(
            project_hash,
            None,
            false,
            Some((session_hash, legacy_session_hash)),
        )?;
        summary.total_observed_operations = total_observed;
        summary.stage_excluded_operations = stage_excluded;
        summary.excluded_legacy_operations = excluded_legacy;
        let commands_query = format!(
            "SELECT
                COALESCE(operation_family, 'legacy_command'),
                COUNT(*),
                COALESCE(SUM(CASE WHEN ({neutral_predicate})
                                  THEN output_tokens ELSE input_tokens END), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(CASE WHEN NOT ({neutral_predicate}) AND input_tokens > output_tokens
                                  THEN input_tokens - output_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN NOT ({neutral_predicate}) AND output_tokens > input_tokens
                                  THEN output_tokens - input_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN ({neutral_predicate})
                                  THEN 0 ELSE input_tokens - output_tokens END), 0),
                CAST(COALESCE(AVG(exec_time_ms), 0) AS INTEGER)
             FROM commands WHERE {measured_scope}
             GROUP BY COALESCE(operation_family, 'legacy_command')
             ORDER BY COUNT(*) DESC,
                      SUM(CASE WHEN ({neutral_predicate})
                               THEN 0 ELSE input_tokens - output_tokens END) DESC,
                      COALESCE(operation_family, 'legacy_command')
             LIMIT 3"
        );
        let mut statement = self
            .connection
            .prepare_cached(&commands_query)
            .map_err(LedgerError::Database)?;
        summary.top_commands = statement
            .query_map(
                params![
                    session_hash,
                    legacy_session_hash,
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    project_hash,
                ],
                |row| {
                    Ok(EfficiencyCommandSummary {
                        command: row.get(0)?,
                        executions: row.get(1)?,
                        baseline_tokens_estimated: row.get(2)?,
                        delivered_tokens_estimated: row.get(3)?,
                        gross_avoided_tokens_estimated: row.get(4)?,
                        regression_tokens_estimated: row.get(5)?,
                        net_avoided_tokens_estimated: row.get(6)?,
                        avg_time_ms: row.get(7)?,
                    })
                },
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        Ok(summary)
    }

    /// 0.11.2: the newest attributed session in a scope, as `hzr stats` and the dashboard
    /// print it.
    ///
    /// The session is the one that wrote the newest measured current-policy row in scope;
    /// only keyed (`hmac-sha256:`) identities qualify, because earlier digests are not
    /// suitable for session identity. Every figure is restricted to that session *and* the
    /// scope, with the headline's measured-stage predicates and host ceiling.
    pub fn last_session_summary(
        &self,
        project_path: Option<&str>,
    ) -> Result<Option<hzr_protocol::LastSession>, LedgerError> {
        let project_hash = project_path.map(|value| privacy_identity_hash("project", value));
        let scope_expr = self.commands_scope_hashes_expr();
        let last_session_sql = format!(
            "SELECT session_hash FROM commands
                  WHERE session_hash LIKE 'hmac-sha256:%'
                    AND accounting_policy_version = ?1
                    AND measurement = 'estimated'
                    AND accounting_stage = 'internal_transport'
                    AND (?2 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?2 || '|') > 0)
                  ORDER BY id DESC
                  LIMIT 1"
        );
        let session_hash: Option<String> = self
            .connection
            .query_row(
                &last_session_sql,
                params![CURRENT_ACCOUNTING_POLICY_VERSION, project_hash],
                |row| row.get(0),
            )
            .optional()
            .map_err(LedgerError::Database)?;
        let Some(session_hash) = session_hash else {
            return Ok(None);
        };
        let efficiency = self.session_efficiency_summary_for_hashes(
            &session_hash,
            &session_hash,
            project_hash.as_deref(),
        )?;
        let host_visible = self.host_visible_efficiency_for(
            project_hash.clone(),
            None,
            false,
            Some(&session_hash),
        )?;
        let (rerun_tax_operations, rerun_tax_tokens_estimated) =
            self.filter_induced_reruns(project_path, None, false, Some(&session_hash))?;
        let mut routes =
            self.operation_route_summaries(project_hash.clone(), None, false, Some(&session_hash))?;
        routes.sort_by(|left, right| {
            right
                .net_avoided_tokens_estimated
                .cmp(&left.net_avoided_tokens_estimated)
                .then_with(|| right.executions.cmp(&left.executions))
        });
        let route_operations = |route: OperationRoute| {
            routes
                .iter()
                .filter(|summary| summary.key.route == route)
                .map(|summary| summary.executions)
                .sum::<u64>()
        };
        let optimized_operations = route_operations(OperationRoute::Optimized);
        let raw_operations = route_operations(OperationRoute::Bypassed);
        let window_sql = format!(
            "SELECT datetime(MIN(CAST(strftime('%s', timestamp) AS INTEGER)), 'unixepoch'),
                        datetime(MAX(CAST(strftime('%s', timestamp) AS INTEGER)), 'unixepoch'),
                        COALESCE(MAX(CAST(strftime('%s', timestamp) AS INTEGER))
                               - MIN(CAST(strftime('%s', timestamp) AS INTEGER)), 0),
                        (SELECT agent FROM commands
                          WHERE session_hash = ?1 AND agent IS NOT NULL AND agent != ''
                            AND accounting_policy_version = ?2
                          GROUP BY agent ORDER BY COUNT(*) DESC, agent LIMIT 1)
                   FROM commands
                  WHERE session_hash = ?1
                    AND accounting_policy_version = ?2
                    AND (?3 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?3 || '|') > 0)"
        );
        let (first_record_at, last_record_at, duration_seconds, agent) = self
            .connection
            .query_row(
                &window_sql,
                params![
                    session_hash,
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    project_hash
                ],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, Option<String>>(3)?,
                    ))
                },
            )
            .map_err(LedgerError::Database)?;
        Ok(Some(hzr_protocol::LastSession {
            session_hash,
            agent,
            first_record_at,
            last_record_at,
            duration_seconds: u64::try_from(duration_seconds).unwrap_or_default(),
            operations: efficiency.operations,
            optimized_operations,
            raw_operations,
            baseline_tokens_estimated: efficiency.baseline_tokens_estimated,
            delivered_tokens_estimated: efficiency.delivered_tokens_estimated,
            net_avoided_tokens_estimated: efficiency.net_avoided_tokens_estimated,
            host_visible_baseline_tokens_estimated: host_visible.baseline_tokens_estimated,
            host_visible_delivered_tokens_estimated: host_visible.delivered_tokens_estimated,
            host_visible_net_avoided_tokens_estimated: host_visible.net_avoided_tokens_estimated,
            host_visible_reduction_pct: (host_visible.baseline_tokens_estimated > 0).then(|| {
                host_visible.net_avoided_tokens_estimated as f64 * 100.0
                    / host_visible.baseline_tokens_estimated as f64
            }),
            host_ceiling_tokens: host_visible.ceiling_tokens,
            rerun_tax_operations,
            rerun_tax_tokens_estimated,
            top_routes: routes
                .into_iter()
                .take(3)
                .map(|route| hzr_protocol::LastSessionRoute {
                    route: route.key.label(),
                    operations: route.executions,
                    baseline_tokens_estimated: route.baseline_tokens_estimated,
                    delivered_tokens_estimated: route.delivered_tokens_estimated,
                    net_avoided_tokens_estimated: route.net_avoided_tokens_estimated,
                })
                .collect(),
            raw_public_estimate: None,
        }))
    }

    pub fn session_evasion_summary(
        &self,
        session_id: &str,
        allowance: FidelityAllowance,
    ) -> Result<SessionEvasionSummary, LedgerError> {
        let (session_hash, legacy_session_hash) =
            session_identity_hashes(&self.connection, session_id)?;
        let mut summary = self
            .connection
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(CASE WHEN avoidable = 1 THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN avoidable = 1 THEN output_tokens ELSE 0 END), 0),
                    MAX(agent), MAX(agent_hash),
                    COALESCE(SUM(host_grant_applied = 1), 0)
               FROM commands WHERE session_hash IN (?1, ?2) AND accounting_policy_version = ?3",
                params![
                    session_hash,
                    legacy_session_hash,
                    CURRENT_ACCOUNTING_POLICY_VERSION
                ],
                |row| {
                    Ok(SessionEvasionSummary {
                        agent: row.get(4)?,
                        agent_hash: row.get(5)?,
                        session_hash: session_hash.clone(),
                        operations: row.get(0)?,
                        delivered_tokens: row.get(1)?,
                        avoidable_operations: row.get(2)?,
                        avoidable_tokens: row.get(3)?,
                        host_grant_applied_operations: row.get(6)?,
                        ..SessionEvasionSummary::default()
                    })
                },
            )
            .map_err(LedgerError::Database)?;
        summary.avoidable_share_pct =
            percentage_of(summary.avoidable_tokens, summary.delivered_tokens);
        summary.recoverable_tokens = summary.avoidable_tokens;
        summary.fidelity = self.fidelity_session_usage(session_id, allowance)?;
        summary.top_class = self
            .connection
            .query_row(
                "SELECT evasion_class FROM commands WHERE session_hash IN (?1, ?2)
                AND evasion_class IS NOT NULL AND accounting_policy_version = ?3
              GROUP BY evasion_class ORDER BY SUM(output_tokens) DESC, evasion_class LIMIT 1",
                params![
                    session_hash,
                    legacy_session_hash,
                    CURRENT_ACCOUNTING_POLICY_VERSION
                ],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(LedgerError::Database)?
            .as_deref()
            .and_then(parse_evasion_class);
        if summary.top_class.is_none() {
            summary.top_class = self
                .connection
                .query_row(
                    "SELECT evasion_class FROM policy_events WHERE session_hash IN (?1, ?2)
                        AND accounting_policy_version = ?3
                      GROUP BY evasion_class ORDER BY COUNT(*) DESC, evasion_class LIMIT 1",
                    params![
                        session_hash,
                        legacy_session_hash,
                        CURRENT_ACCOUNTING_POLICY_VERSION
                    ],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(LedgerError::Database)?
                .as_deref()
                .and_then(parse_evasion_class);
        }
        let (attempts, asks, denials, corrections) = self
            .connection
            .query_row(
                "SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN decision = 'ask' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN decision = 'deny' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN decision = 'correction' THEN 1 ELSE 0 END), 0)
               FROM policy_events
              WHERE session_hash IN (?1, ?2) AND accounting_policy_version = ?3",
                params![
                    session_hash,
                    legacy_session_hash,
                    CURRENT_ACCOUNTING_POLICY_VERSION
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .map_err(LedgerError::Database)?;
        summary.policy_attempts = attempts;
        summary.policy_asks = asks;
        summary.policy_denials = denials;
        summary.policy_corrections = corrections;
        Ok(summary)
    }

    fn summary_scoped(
        &self,
        project_path: Option<&str>,
        since_unix_seconds: Option<i64>,
    ) -> Result<LedgerSummary, LedgerError> {
        self.connection
            .query_row(
                "SELECT
                    COUNT(*),
                    -- COALESCE is required, not cosmetic: SUM over zero rows returns
                    -- NULL, and reading that into an integer fails with an
                    -- Invalid-column-type-Null error. Without it hzr stats failed on
                    -- every fresh install, which is exactly when it is first run.
                    COALESCE(SUM(CASE WHEN outcome = 'accepted' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(actual_input), 0),
                    COALESCE(SUM(actual_output), 0),
                    COALESCE(SUM(estimated_input), 0),
                    COALESCE(SUM(cost_microusd), 0)
                 FROM usage_records
                 WHERE (?1 IS NULL OR (
                    project_hash != ''
                    AND instr('|' || project_scope_hashes || '|', '|' || ?1 || '|') > 0
                    AND length(?2) = 1
                 ))
                   AND (?3 IS NULL OR created_at_ms >= ?3 * 1000)",
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| {
                    Ok(LedgerSummary {
                        tasks: row.get(0)?,
                        accepted: row.get(1)?,
                        actual_input_tokens: row.get(2)?,
                        actual_output_tokens: row.get(3)?,
                        estimated_input_tokens: row.get(4)?,
                        cost_microusd: row.get(5)?,
                    })
                },
            )
            .map_err(LedgerError::Database)
    }

    pub fn efficiency_summary(&self) -> Result<EfficiencySummary, LedgerError> {
        self.efficiency_summary_scoped(None, None, false)
    }

    pub fn efficiency_summary_for_project(
        &self,
        project_path: &str,
    ) -> Result<EfficiencySummary, LedgerError> {
        self.efficiency_summary_scoped(Some(project_path), None, false)
    }

    /// Repeats of an already-filtered command, and what those repeats delivered.
    ///
    /// A filtered result can make the model re-issue the command it just ran. Those extra tokens
    /// are a real cost of filtering, and nothing measured them: the second run looked like
    /// ordinary traffic, so the re-run tax was reported as zero by omission rather than by
    /// evidence. `regression_tokens_estimated` does not cover this — it only catches an operation
    /// whose own output grew.
    ///
    /// A repeat counts when the same privacy-safe command identity reappears in the same session
    /// within `RERUN_DETECTION_WINDOW` subsequent operations of a filtered run. `EXISTS` rather
    /// than a join, so a command filtered twice does not count its repeat twice. The window is
    /// bounded because a command re-issued much later is ordinary work, not a reaction.
    fn filter_induced_reruns(
        &self,
        project_path: Option<&str>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
        session_hash: Option<&str>, // 0.11.2: the last-session slice measures its own tax
    ) -> Result<(u64, u64), LedgerError> {
        let version_predicate = accounting_policy_predicate(include_legacy_versions);
        let scope_expr = self.commands_scope_hashes_expr();
        let query = format!(
            "WITH scoped AS (
                SELECT command_hash, session_hash, route, input_tokens, output_tokens,
                       ROW_NUMBER() OVER (PARTITION BY session_hash ORDER BY timestamp, id) AS seq
                  FROM commands
                 WHERE command_hash IS NOT NULL
                   AND session_hash IS NOT NULL
                   AND accounting_stage = 'internal_transport'
                   AND measurement = 'estimated'
                   AND ({version_predicate})
                   AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                   AND length(?2) = 1
                   AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)
                   AND (?4 IS NULL OR session_hash = ?4)
             ),
             filtered AS (
                SELECT command_hash, session_hash, seq FROM scoped
                 WHERE COALESCE(route, '') = 'optimized' AND output_tokens < input_tokens
             )
             SELECT COUNT(*), COALESCE(SUM(repeat.output_tokens), 0)
               FROM scoped AS repeat
              WHERE EXISTS (
                    SELECT 1 FROM filtered
                     WHERE filtered.session_hash = repeat.session_hash
                       AND filtered.command_hash = repeat.command_hash
                       AND repeat.seq > filtered.seq
                       AND repeat.seq <= filtered.seq + {RERUN_DETECTION_WINDOW_OPERATIONS}
              )"
        );
        self.connection
            .query_row(
                &query,
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds,
                    session_hash
                ],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
            )
            .map_err(LedgerError::Database)
    }

    /// Net avoided tokens for one scope: the host-capped net the headline shows (0.11.2).
    ///
    /// The money block must never be able to state a different number of avoided tokens than the
    /// reduction panel a few lines below it. Sharing the SQL expression — rather than a second
    /// hand-written aggregate — is what makes that a structural guarantee instead of a habit.
    /// Only the scalar is selected: the full summary also groups every command, which is wasted
    /// work when the caller wants one total.
    fn net_avoided_tokens_scoped(
        &self,
        project_path: Option<&str>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
    ) -> Result<i64, LedgerError> {
        // 0.11.2: money is priced on what the host could have shown the model, not on the raw
        // producer input. 1 371 August rows averaging 68k-token baselines — output no host ever
        // delivered — made the priced figure four times the host-capped one.
        Ok(self
            .host_visible_efficiency_summary(
                project_path,
                since_unix_seconds,
                include_legacy_versions,
            )?
            .net_avoided_tokens_estimated)
    }

    fn efficiency_summary_scoped(
        &self,
        project_path: Option<&str>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
    ) -> Result<EfficiencySummary, LedgerError> {
        let neutral_predicate = savings_neutral_sql_predicate("rtk_cmd");
        let version_predicate = accounting_policy_predicate(include_legacy_versions);
        let scope_expr = self.commands_scope_hashes_expr();
        let totals_query = format!(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN ({neutral_predicate})
                                  THEN output_tokens ELSE input_tokens END), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(CASE WHEN NOT ({neutral_predicate}) AND input_tokens > output_tokens
                                  THEN input_tokens - output_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN NOT ({neutral_predicate}) AND output_tokens > input_tokens
                                  THEN output_tokens - input_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN ({neutral_predicate})
                                  THEN 0 ELSE input_tokens - output_tokens END), 0),
                COALESCE(SUM(exec_time_ms), 0)
             FROM commands
             WHERE measurement = 'estimated'
               AND COALESCE(route, '') != 'native_unaccounted'
               AND accounting_stage = 'internal_transport'
               AND ({version_predicate})
               AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
               AND length(?2) = 1
               AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)"
        );
        let mut summary = self
            .connection
            .query_row(
                &totals_query,
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| {
                    Ok(EfficiencySummary {
                        operations: row.get(0)?,
                        baseline_tokens_estimated: row.get(1)?,
                        delivered_tokens_estimated: row.get(2)?,
                        gross_avoided_tokens_estimated: row.get(3)?,
                        regression_tokens_estimated: row.get(4)?,
                        net_avoided_tokens_estimated: row.get(5)?,
                        total_execution_ms: row.get(6)?,
                        accounted_operations: 0,
                        total_observed_operations: 0,
                        native_unaccounted_operations: 0,
                        unmeasured_bypass_operations: 0,
                        stage_excluded_operations: 0,
                        stage_excluded_delivered_tokens_estimated: 0,
                        filter_induced_rerun_operations: 0,
                        filter_induced_rerun_tokens_estimated: 0,
                        by_channel: BTreeMap::new(),
                        by_mode: Vec::new(),
                        by_command: Vec::new(),
                        read_pipeline: ReadPipelineSummary::default(),
                        excluded_legacy_operations: 0,
                    })
                },
            )
            .map_err(LedgerError::Database)?;
        // 0.11.2: shared with the last-session slice, which filters the same rows by session.
        summary.by_command = self.operation_route_summaries(
            project_path.map(|value| privacy_identity_hash("project", value)),
            since_unix_seconds,
            include_legacy_versions,
            None,
        )?;
        let scope_separator = std::path::MAIN_SEPARATOR.to_string();
        let coverage_query = format!(
            "SELECT COUNT(*),
                    COALESCE(SUM(route = 'native_unaccounted'), 0),
                    COALESCE(SUM(measurement = 'unmeasured' AND route = 'bypassed'), 0)
               FROM commands
              WHERE (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND length(?2) = 1
                AND accounting_stage = 'internal_transport'
                AND ({version_predicate})
                AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)"
        );
        let (total, native, unmeasured) = self
            .connection
            .query_row(
                &coverage_query,
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    scope_separator,
                    since_unix_seconds
                ],
                |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, u64>(1)?,
                        row.get::<_, u64>(2)?,
                    ))
                },
            )
            .map_err(LedgerError::Database)?;
        summary.total_observed_operations = total;
        summary.native_unaccounted_operations = native;
        summary.unmeasured_bypass_operations = unmeasured;
        summary.accounted_operations = total.saturating_sub(native);
        // Count the rows the ratio drops for stage reasons under the *same* project, window and
        // version predicates. `by_mode` applies no stage filter, so without this counter the two
        // panels report different denominators and the output offers no way to reconcile them.
        let stage_excluded_query = format!(
            "SELECT COUNT(*), COALESCE(SUM(output_tokens), 0)
               FROM commands
              WHERE COALESCE(accounting_stage, 'unknown') != 'internal_transport'
                AND ({version_predicate})
                AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND length(?2) = 1
                AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)"
        );
        let (stage_excluded, stage_excluded_delivered) = self
            .connection
            .query_row(
                &stage_excluded_query,
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
            )
            .map_err(LedgerError::Database)?;
        summary.stage_excluded_operations = stage_excluded;
        summary.stage_excluded_delivered_tokens_estimated = stage_excluded_delivered;
        let (rerun_operations, rerun_tokens) = self.filter_induced_reruns(
            project_path,
            since_unix_seconds,
            include_legacy_versions,
            None, // 0.11.2
        )?;
        summary.filter_induced_rerun_operations = rerun_operations;
        summary.filter_induced_rerun_tokens_estimated = rerun_tokens;
        let channels_query = format!(
            "SELECT channel, COUNT(*) FROM commands
              WHERE (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND length(?2) = 1
                AND accounting_stage = 'internal_transport'
                AND ({version_predicate})
                AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)
              GROUP BY channel"
        );
        let mut channels = self
            .connection
            .prepare_cached(&channels_query)
            .map_err(LedgerError::Database)?;
        summary.by_channel = channels
            .query_map(
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, u64>(1)?)),
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<BTreeMap<_, _>, _>>()
            .map_err(LedgerError::Database)?;
        summary.by_mode = self.operation_modes_summary(
            project_path,
            since_unix_seconds,
            include_legacy_versions,
        )?;
        let read_pipeline_query = format!(
            "SELECT COUNT(*),
                    COALESCE(SUM((source_bytes + 3) / 4), 0),
                    COALESCE(SUM(input_tokens), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(CASE WHEN (source_bytes + 3) / 4 > input_tokens
                                      THEN (source_bytes + 3) / 4 - input_tokens ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN input_tokens > (source_bytes + 3) / 4
                                      THEN input_tokens - (source_bytes + 3) / 4 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN input_tokens > output_tokens
                                      THEN input_tokens - output_tokens ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN output_tokens > input_tokens
                                      THEN output_tokens - input_tokens ELSE 0 END), 0)
               FROM commands
              WHERE operation_kind = 'read'
                AND source_bytes IS NOT NULL
                AND measurement = 'estimated'
                AND COALESCE(route, '') = 'optimized'
                AND accounting_stage = 'internal_transport'
                AND ({version_predicate})
                AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND length(?2) = 1
                AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)"
        );
        summary.read_pipeline = self
            .connection
            .query_row(
                &read_pipeline_query,
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| {
                    Ok(ReadPipelineSummary {
                        operations: row.get(0)?,
                        source_tokens_estimated: row.get(1)?,
                        selected_tokens_estimated: row.get(2)?,
                        delivered_tokens_estimated: row.get(3)?,
                        selection_avoided_tokens_estimated: row.get(4)?,
                        selection_overhead_tokens_estimated: row.get(5)?,
                        transform_avoided_tokens_estimated: row.get(6)?,
                        transform_overhead_tokens_estimated: row.get(7)?,
                    })
                },
            )
            .map_err(LedgerError::Database)?;
        if !include_legacy_versions {
            // Deliberately unfiltered by stage. A legacy row at a delivery stage is outside this
            // view for the version reason, and it is outside `stage_excluded_operations` too —
            // that counter carries the version predicate. Keeping the stage filter here left such
            // rows in no counter at all, so the three figures could not add up to the ledger and
            // an operator had no way to prove nothing had been dropped silently.
            let excluded_query = format!(
                "SELECT COUNT(*) FROM commands
                  WHERE COALESCE(accounting_policy_version, '') NOT IN (
                        '{CURRENT_ACCOUNTING_POLICY_VERSION}',
                        '{LEGACY_ACCOUNTING_POLICY_VERSION_V1}'
                  )
                    AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                    AND length(?2) = 1
                    AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)"
            );
            summary.excluded_legacy_operations = self
                .connection
                .query_row(
                    &excluded_query,
                    params![
                        project_path.map(|value| privacy_identity_hash("project", value)),
                        std::path::MAIN_SEPARATOR.to_string(),
                        since_unix_seconds
                    ],
                    |row| row.get(0),
                )
                .map_err(LedgerError::Database)?;
        }
        Ok(summary)
    }

    /// 0.11.2: privacy-safe route aggregates for a scope, optionally one pseudonymous session.
    fn operation_route_summaries(
        &self,
        project_hash: Option<String>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
        session_hash: Option<&str>,
    ) -> Result<Vec<EfficiencyOperationSummary>, LedgerError> {
        let neutral_predicate = savings_neutral_sql_predicate("rtk_cmd");
        let version_predicate = accounting_policy_predicate(include_legacy_versions);
        let legacy_raw_predicate = raw_route_sql_predicate("rtk_cmd");
        let scope_expr = self.commands_scope_hashes_expr();
        let by_command_query = format!(
            "WITH public_rows AS (
                SELECT
                    COALESCE(NULLIF(operation_family, ''), NULLIF(operation_kind, ''), 'other') AS family,
                    CASE
                        WHEN operation_kind IN ('search', 'read', 'write', 'context', 'memory',
                                                'codec', 'exec', 'observability', 'doctor')
                            THEN operation_kind
                        WHEN operation_family IN ('search', 'read', 'write', 'context', 'memory',
                                                  'codec', 'exec', 'observability', 'doctor')
                            THEN operation_family
                        WHEN operation_family IN ('rgai', 'rg', 'grep') THEN 'search'
                        ELSE NULL
                    END AS public_operation,
                    CASE
                        WHEN operation_mode IN (
                            'search_auto', 'search_semantic', 'search_exact', 'search_builtin',
                            'read_full', 'read_filtered', 'read_range', 'read_head', 'read_tail',
                            'read_outline', 'read_symbols', 'read_changed', 'read_since', 'write',
                            'context_plan', 'memory_recall', 'memory_store', 'memory_forget',
                            'memory_update', 'memory_prune', 'codec_compile', 'exec_run',
                            'observability_snapshot', 'doctor_check'
                        ) THEN operation_mode
                        ELSE NULL
                    END AS public_mode,
                    CASE accounting_stage
                        WHEN 'final_delivery' THEN 'final_delivery'
                        WHEN 'standalone_delivery' THEN 'standalone_delivery'
                        WHEN 'control_plane' THEN 'control_plane'
                        ELSE 'internal_transport'
                    END AS public_stage,
                    CASE
                        WHEN route IN ('bypassed', 'raw') THEN 'bypassed'
                        WHEN route = 'native_unaccounted' THEN 'native_unaccounted'
                        WHEN route = 'optimized' THEN 'optimized'
                        WHEN ({legacy_raw_predicate}) THEN 'bypassed'
                        ELSE 'optimized'
                    END AS public_route,
                    CASE WHEN ({neutral_predicate}) THEN output_tokens ELSE input_tokens END AS baseline,
                    output_tokens AS delivered,
                    CASE WHEN NOT ({neutral_predicate}) AND input_tokens > output_tokens
                         THEN input_tokens - output_tokens ELSE 0 END AS gross,
                    CASE WHEN NOT ({neutral_predicate}) AND output_tokens > input_tokens
                         THEN output_tokens - input_tokens ELSE 0 END AS regression,
                    CASE WHEN ({neutral_predicate}) THEN 0 ELSE input_tokens - output_tokens END AS net,
                    exec_time_ms
                FROM commands
                WHERE measurement = 'estimated'
                  AND COALESCE(route, '') != 'native_unaccounted'
                  AND accounting_stage = 'internal_transport'
                  AND ({version_predicate})
                  AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                  AND length(?2) = 1
                  AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)
                  AND (?4 IS NULL OR session_hash = ?4)
            )
            SELECT family, public_operation, public_mode, public_stage, public_route,
                   COUNT(*), COALESCE(SUM(baseline), 0), COALESCE(SUM(delivered), 0),
                   COALESCE(SUM(gross), 0), COALESCE(SUM(regression), 0),
                   COALESCE(SUM(net), 0), COALESCE(SUM(exec_time_ms) / COUNT(*), 0)
              FROM public_rows
             GROUP BY family, public_operation, public_mode, public_stage, public_route
             ORDER BY SUM(net) DESC, family, public_operation, public_mode,
                      public_stage, public_route"
        );
        let mut statement = self
            .connection
            .prepare_cached(&by_command_query)
            .map_err(LedgerError::Database)?;
        statement
            .query_map(
                params![
                    project_hash,
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds,
                    session_hash
                ],
                |row| {
                    let family = row.get(0)?;
                    let operation = row.get::<_, Option<String>>(1)?;
                    let mode = row.get::<_, Option<String>>(2)?;
                    let stage = row.get::<_, String>(3)?;
                    let route = row.get::<_, String>(4)?;
                    Ok(EfficiencyOperationSummary {
                        key: privacy_safe_operation_key(
                            family,
                            operation.as_deref(),
                            mode.as_deref(),
                            &stage,
                            &route,
                        ),
                        executions: row.get(5)?,
                        baseline_tokens_estimated: row.get(6)?,
                        delivered_tokens_estimated: row.get(7)?,
                        gross_avoided_tokens_estimated: row.get(8)?,
                        regression_tokens_estimated: row.get(9)?,
                        net_avoided_tokens_estimated: row.get(10)?,
                        avg_time_ms: row.get(11)?,
                    })
                },
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)
    }

    fn host_visible_efficiency_summary(
        &self,
        project_path: Option<&str>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
    ) -> Result<HostVisibleEfficiencySummary, LedgerError> {
        // 0.11.2: the whole-scope view is the session view without a session filter.
        self.host_visible_efficiency_for(
            project_path.map(|value| privacy_identity_hash("project", value)),
            since_unix_seconds,
            include_legacy_versions,
            None,
        )
    }

    /// 0.11.2: host-capped totals, optionally for one pseudonymous session.
    ///
    /// The same ceiling the engine applies to its receipts, for every host. The former flat
    /// 512-token "preview" cap cut a 5 000-token output that the host shows in full down to
    /// 512, and left every non-Claude row uncapped, so the figure was neither a floor nor a
    /// ceiling. The cap is applied per row in SQL, so the dashboard, `hzr stats` and the last-
    /// session slice share one expression instead of streaming every row into Rust.
    fn host_visible_efficiency_for(
        &self,
        project_hash: Option<String>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
        session_hash: Option<&str>,
    ) -> Result<HostVisibleEfficiencySummary, LedgerError> {
        let ceiling = host_output_ceiling_tokens();
        let neutral_predicate = savings_neutral_sql_predicate("rtk_cmd");
        let version_predicate = accounting_policy_predicate(include_legacy_versions);
        let scope_expr = self.commands_scope_hashes_expr();
        let query = format!(
            "WITH scoped AS (
                SELECT CASE WHEN ({neutral_predicate}) THEN output_tokens ELSE input_tokens END
                           AS baseline,
                       output_tokens AS delivered
                  FROM commands
                 WHERE measurement = 'estimated'
                   AND COALESCE(route, '') != 'native_unaccounted'
                   AND accounting_stage = 'internal_transport'
                   AND ({version_predicate})
                   AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                   AND length(?2) = 1
                   AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)
                   AND (?4 IS NULL OR session_hash = ?4)
             )
             SELECT COUNT(*),
                    COALESCE(SUM(CASE WHEN ?5 IS NULL THEN baseline ELSE MIN(baseline, ?5) END), 0),
                    COALESCE(SUM(CASE WHEN ?5 IS NULL THEN delivered ELSE MIN(delivered, ?5) END), 0)
               FROM scoped"
        );
        let (operations, baseline, delivered) = self
            .connection
            .query_row(
                &query,
                params![
                    project_hash,
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds,
                    session_hash,
                    ceiling.map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX)),
                ],
                |row| {
                    Ok((
                        row.get::<_, u64>(0)?,
                        row.get::<_, u64>(1)?,
                        row.get::<_, u64>(2)?,
                    ))
                },
            )
            .map_err(LedgerError::Database)?;
        Ok(HostVisibleEfficiencySummary {
            operations,
            baseline_tokens_estimated: baseline,
            delivered_tokens_estimated: delivered,
            net_avoided_tokens_estimated: i64::try_from(baseline)
                .unwrap_or(i64::MAX)
                .saturating_sub(i64::try_from(delivered).unwrap_or(i64::MAX)),
            uncapped_operations: if ceiling.is_some() { 0 } else { operations },
            ceiling_tokens: ceiling,
        })
    }

    fn operation_modes_summary(
        &self,
        project_path: Option<&str>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
    ) -> Result<Vec<OperationModeSummary>, LedgerError> {
        let version_predicate = accounting_policy_predicate(include_legacy_versions);
        let scope_expr = self.commands_scope_hashes_expr();
        let query = format!(
            "SELECT operation_kind, operation_mode, accounting_stage, COUNT(*),
                    COALESCE(SUM(output_tokens), 0)
               FROM commands
              WHERE operation_kind IS NOT NULL
                AND operation_mode IS NOT NULL
                AND accounting_stage IS NOT NULL
                AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND (?2 IS NULL OR ?2 IS NOT NULL)
                AND ({version_predicate})
                AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)
              GROUP BY operation_kind, operation_mode, accounting_stage
              ORDER BY operation_kind, operation_mode, accounting_stage"
        );
        let mut statement = self
            .connection
            .prepare_cached(&query)
            .map_err(LedgerError::Database)?;
        let rows = statement
            .query_map(
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, u64>(3)?,
                        row.get::<_, u64>(4)?,
                    ))
                },
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        Ok(rows
            .into_iter()
            .filter_map(|(operation, mode, stage, operations, delivered)| {
                Some(OperationModeSummary {
                    operation: parse_operation_kind(&operation)?,
                    mode: parse_operation_mode(&mode)?,
                    stage: parse_accounting_stage(&stage)?,
                    operations,
                    delivered_tokens_estimated: delivered,
                })
            })
            .collect())
    }

    /// Record one HZR-owned operation in the same table the pinned engine writes to.
    ///
    /// Everything in the efficiency ledger used to arrive from fork-core, which is why HZR's
    /// own reductions — the density codec above all — were invisible: they saved tokens that
    /// nothing counted, so the subsystem could never appear in `hzr stats` and the capability
    /// read as dead weight. The summaries derive their figures from the token columns, so a
    /// transform that grew the text stays a regression rather than being clamped to zero.
    pub fn record_operation(
        &self,
        original_command: &str,
        recorded_command: &str,
        input_tokens: u64,
        output_tokens: u64,
        execution_ms: u64,
        project_path: &str,
    ) -> Result<(), LedgerError> {
        self.record_operation_with_context(
            original_command,
            recorded_command,
            input_tokens,
            output_tokens,
            execution_ms,
            OperationContext {
                project_path,
                agent: None,
                session_id: None,
            },
        )
    }

    pub fn record_operation_with_context(
        &self,
        original_command: &str,
        recorded_command: &str,
        input_tokens: u64,
        output_tokens: u64,
        execution_ms: u64,
        context: OperationContext<'_>,
    ) -> Result<(), LedgerError> {
        let route = classify_operation(recorded_command).route;
        self.record_operation_attributed(
            original_command,
            recorded_command,
            input_tokens,
            output_tokens,
            execution_ms,
            OperationAttribution {
                project_path: context.project_path,
                agent: context.agent,
                session_id: context.session_id,
                channel: OperationChannel::HookCli,
                measurement: OperationMeasurement::Estimated,
                route,
            },
        )
    }

    pub fn record_operation_attributed(
        &self,
        original_command: &str,
        recorded_command: &str,
        input_tokens: u64,
        output_tokens: u64,
        execution_ms: u64,
        attribution: OperationAttribution<'_>,
    ) -> Result<(), LedgerError> {
        self.record_operation_attributed_with_detail(
            original_command,
            recorded_command,
            input_tokens,
            output_tokens,
            execution_ms,
            DetailedOperationAttribution {
                attribution,
                detail: None,
                evasion: None,
                host_grant_applied: false,
            },
        )
    }

    pub fn record_operation_attributed_with_detail(
        &self,
        original_command: &str,
        recorded_command: &str,
        input_tokens: u64,
        output_tokens: u64,
        execution_ms: u64,
        accounting: DetailedOperationAttribution<'_>,
    ) -> Result<(), LedgerError> {
        let attribution = accounting.attribution;
        let detail = accounting.detail;
        let evasion = accounting
            .evasion
            .or_else(|| detail.and_then(|detail| detail.evasion.as_ref()));
        if attribution.measurement == OperationMeasurement::Unmeasured
            && (input_tokens != 0 || output_tokens != 0)
        {
            return Err(LedgerError::InvalidOperation(
                "unmeasured operations cannot carry invented token counts".into(),
            ));
        }
        if detail.is_some_and(|detail| detail.mode.operation() != detail.operation) {
            return Err(LedgerError::InvalidOperation(
                "operation mode does not match its operation family".into(),
            ));
        }
        if detail.is_some_and(|detail| {
            detail
                .requested_mode
                .is_some_and(|mode| mode.operation() != detail.operation)
                || detail
                    .effective_mode
                    .is_some_and(|mode| mode.operation() != detail.operation)
        }) {
            return Err(LedgerError::InvalidOperation(
                "requested/effective mode does not match its operation family".into(),
            ));
        }
        if detail.is_some_and(|detail| {
            detail
                .effective_mode
                .is_some_and(|effective| effective != detail.mode)
        }) {
            return Err(LedgerError::InvalidOperation(
                "canonical operation mode must equal effective mode".into(),
            ));
        }
        if detail.is_some_and(|detail| {
            detail.operation != AccountingOperationKind::Search
                && (detail.search_strategy.is_some() || detail.search_fallback_code.is_some())
        }) {
            return Err(LedgerError::InvalidOperation(
                "search attribution cannot be attached to another operation family".into(),
            ));
        }
        let saved = input_tokens.saturating_sub(output_tokens);
        let savings_pct = if input_tokens == 0 {
            0.0
        } else {
            saved as f64 * 100.0 / input_tokens as f64
        };
        let classification = classify_operation(recorded_command);
        let family = privacy_safe_family(
            detail
                .filter(|detail| detail.operation != AccountingOperationKind::Exec)
                .map(|detail| detail.operation.as_str())
                .unwrap_or(&classification.operation),
        );
        let replacement = first_class_replacement(recorded_command);
        // Определяем возможность управляемой замены:
        // - Optimized или наличие прямой замены -> Available;
        // - Bypassed с конкретной непустой/нередактированной командой без фильтра -> Unavailable ("no_managed_filter");
        // - пустые/редактированные или недостаточные данные -> Unknown.
        let trimmed_recorded = recorded_command.trim();
        let has_concrete_command = !trimmed_recorded.is_empty()
            && trimmed_recorded != "[redacted]"
            && !trimmed_recorded.starts_with("[redacted:")
            && !matches!(
                classification.operation.as_str(),
                "operation" | "unknown" | "raw" | "proxy"
            );
        let (replacement_capability, replacement_reason) =
            if attribution.route == OperationRoute::Optimized || replacement.is_some() {
                (
                    ReplacementCapability::Available,
                    replacement.as_ref().map(|value| value.rationale),
                )
            } else if attribution.route == OperationRoute::Bypassed && has_concrete_command {
                (
                    ReplacementCapability::Unavailable,
                    Some("no_managed_filter"),
                )
            } else {
                (ReplacementCapability::Unknown, None)
            };
        let replacement_route = replacement
            .as_ref()
            .map(|_| format!("hzr exec run '<{family} command>'"));
        let command_hash = privacy_identity_hash(
            "command",
            &format!("{original_command}\0{recorded_command}"),
        );
        let (project_hash, project_scope_hashes) = project_hashes(attribution.project_path);
        let scope_id =
            upsert_project_scope(&self.connection, &project_hash, &project_scope_hashes)?;
        let stored_scope_hashes = if scope_id.is_some() {
            ""
        } else {
            project_scope_hashes.as_str()
        };
        let session_hash = attribution
            .session_id
            .map(|value| session_identity_hash(&self.connection, value))
            .transpose()?;
        let agent_hash = attribution
            .agent
            .map(|value| agent_identity_hash(&self.connection, value))
            .transpose()?;
        self.connection
            .execute(
                "INSERT INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                    saved_tokens, savings_pct, exec_time_ms, project_path, agent, session_id,
                    channel, measurement, route, operation_kind, operation_mode,
                    accounting_stage, requested_mode, effective_mode, search_strategy,
                    search_fallback_code, search_include_content, result_limit, path_scope_count,
                    filter_level, range_from, range_to, source_bytes, operation_family,
                    command_hash, project_hash, project_scope_hashes, scope_id, session_hash,
                    agent_hash, producer_version, accounting_policy_version,
                    evasion_class, wrapper_depth, interpreter_kind, path_form, stage_count,
                    hatch_marker, avoidable, enforcement_tier, fidelity_reason,
                    fidelity_validation, replacement_capability, replacement_route,
                    replacement_reason, host_grant_applied, command_summary
                 ) VALUES (
                    datetime('now'), ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
                    ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27,
                    ?28, ?29, ?30, ?31, ?51, ?32, ?33, ?34, ?35, ?36, ?37, ?38, ?39, ?40,
                    ?41, ?42, ?43, ?44, ?45, ?46, ?47, ?48, ?49, ?50
                 )",
                params![
                    format!("[redacted:{family}]"),
                    safe_recorded_command(&family, attribution.route),
                    input_tokens,
                    output_tokens,
                    saved,
                    savings_pct,
                    execution_ms,
                    if attribution.project_path.is_empty() {
                        ""
                    } else {
                        "[redacted]"
                    },
                    privacy_safe_agent(attribution.agent),
                    Option::<&str>::None,
                    attribution.channel.as_str(),
                    attribution.measurement.as_str(),
                    attribution.route.as_str(),
                    detail.map(|detail| detail.operation.as_str()),
                    detail.map(|detail| detail.mode.as_str()),
                    detail.map_or("internal_transport", |detail| detail.stage.as_str()),
                    detail.and_then(|detail| detail.requested_mode.map(|mode| mode.as_str())),
                    detail.and_then(|detail| detail.effective_mode.map(|mode| mode.as_str())),
                    detail.and_then(|detail| {
                        detail.search_strategy.map(|strategy| strategy.as_str())
                    }),
                    detail.and_then(|detail| {
                        detail.search_fallback_code.map(|code| code.as_str())
                    }),
                    detail.and_then(|detail| detail.include_content),
                    detail.and_then(|detail| detail.limit),
                    detail.and_then(|detail| detail.path_scope_count),
                    detail.and_then(|detail| detail.filter_level.map(|level| level.as_str())),
                    detail.and_then(|detail| detail.from_line),
                    detail.and_then(|detail| detail.to_line),
                    detail.and_then(|detail| detail.source_bytes),
                    family,
                    command_hash,
                    project_hash,
                    stored_scope_hashes,
                    session_hash,
                    agent_hash,
                    CURRENT_PRODUCER_VERSION,
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    evasion.map(|value| value.class.as_str()),
                    evasion.map(|value| value.wrapper_depth),
                    evasion.and_then(|value| value.interpreter.map(|kind| kind.as_str())),
                    evasion.map(|value| value.path_form.as_str()),
                    evasion.map(|value| value.stage_count),
                    evasion.map(|value| value.hatch_marker),
                    evasion.map(|value| value.avoidable),
                    evasion.map(|value| value.tier.as_str()),
                    evasion.and_then(|value| value.fidelity_reason.map(|reason| reason.as_str())),
                    evasion.map(|value| value.fidelity_validation.as_str()),
                    replacement_capability.as_str(),
                    replacement_route,
                    replacement_reason,
                    accounting.host_grant_applied,
                    // 0.9.1: a placeholder original (`[engine receipt]`) is not a command;
                    // a row with no summary falls back to its family in every view.
                    (!original_command.starts_with('['))
                        .then(|| crate::operation::command_summary(original_command))
                        .flatten(),
                    scope_id,
                ],
            )
            .map_err(LedgerError::Database)?;
        Ok(())
    }

    pub fn record_engine_accounting_receipt(
        &self,
        receipt: &EngineAccountingReceipt,
        project_path: &str,
        agent: Option<&str>,
        session_id: Option<&str>,
        channel: EngineAccountingChannel,
        command_summary: Option<&str>, // 0.9.1: from the producer's registration
    ) -> Result<bool, LedgerError> {
        let measurement = match receipt.measurement {
            EngineAccountingMeasurement::Estimated => OperationMeasurement::Estimated,
            EngineAccountingMeasurement::Unmeasured => OperationMeasurement::Unmeasured,
        };
        let route = match receipt.route {
            EngineAccountingRoute::Optimized => OperationRoute::Optimized,
            EngineAccountingRoute::Bypassed => OperationRoute::Bypassed,
            EngineAccountingRoute::NativeUnaccounted => OperationRoute::NativeUnaccounted,
        };
        let channel = match channel {
            EngineAccountingChannel::HookCli => OperationChannel::HookCli,
            EngineAccountingChannel::Mcp => OperationChannel::Mcp,
            EngineAccountingChannel::NativeHost => OperationChannel::NativeHost,
        };
        if matches!(measurement, OperationMeasurement::Unmeasured)
            && (receipt.baseline_tokens != 0 || receipt.delivered_tokens != 0)
        {
            return Err(LedgerError::InvalidOperation(
                "unmeasured engine receipts cannot carry token counts".into(),
            ));
        }
        if !matches!(route, OperationRoute::Optimized)
            && receipt.baseline_tokens != receipt.delivered_tokens
        {
            return Err(LedgerError::InvalidOperation(
                "bypassed engine receipts cannot claim token savings".into(),
            ));
        }
        let sequence = i64::try_from(receipt.sequence).map_err(|_| {
            LedgerError::InvalidOperation("engine receipt sequence exceeds SQLite range".into())
        })?;

        let transaction = self
            .connection
            .unchecked_transaction()
            .map_err(LedgerError::Database)?;
        let inserted = transaction
            .execute(
                "INSERT OR IGNORE INTO engine_accounting_receipts (
                    correlation_id, sequence, occurred_at_ms, engine_version,
                    manifest_sha256, content_manifest_sha256
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    receipt.correlation_id.as_str(),
                    sequence,
                    receipt.occurred_at_unix_ms,
                    receipt.engine.engine_version.as_str(),
                    receipt.engine.manifest_sha256.as_str(),
                    receipt.engine.content_manifest_sha256.as_str(),
                ],
            )
            .map_err(LedgerError::Database)?;
        if inserted == 0 {
            return Ok(false);
        }
        let recorded_command = format!("hzr {}", receipt.attribution.mode.as_str());
        // 0.9.1: the summary is already path-free, so it can stand as the original
        // command; a receipt registered without one keeps the placeholder.
        self.record_operation_attributed_with_detail(
            command_summary.unwrap_or("[engine receipt]"),
            &recorded_command,
            receipt.baseline_tokens,
            receipt.delivered_tokens,
            receipt.execution_ms,
            DetailedOperationAttribution {
                attribution: OperationAttribution {
                    project_path,
                    agent,
                    session_id,
                    channel,
                    measurement,
                    route,
                },
                detail: Some(&receipt.attribution),
                evasion: receipt.attribution.evasion.as_ref(),
                host_grant_applied: receipt.host_grant_applied,
            },
        )?;
        transaction.commit().map_err(LedgerError::Database)?;
        Ok(true)
    }

    pub fn record_privacy_safe_fidelity_operation(
        &self,
        record: &PrivacySafeFidelityOperation,
    ) -> Result<(), LedgerError> {
        if record.reservation_id.is_empty() || record.evasion.class != EvasionClass::E7FidelityHatch
        {
            return Err(LedgerError::InvalidOperation(
                "durable fidelity record requires an E7 reservation identity".into(),
            ));
        }
        if record.measurement == OperationMeasurement::Unmeasured
            && (record.input_tokens != 0 || record.output_tokens != 0)
        {
            return Err(LedgerError::InvalidOperation(
                "unmeasured durable fidelity operations cannot carry token counts".into(),
            ));
        }
        let saved = record.input_tokens.saturating_sub(record.output_tokens);
        let savings_pct = if record.input_tokens == 0 {
            0.0
        } else {
            saved as f64 * 100.0 / record.input_tokens as f64
        };
        let scope_id = upsert_project_scope(
            &self.connection,
            record.project_hash.as_str(),
            record.project_scope_hashes.as_str(),
        )?;
        let stored_scope_hashes = if scope_id.is_some() {
            ""
        } else {
            record.project_scope_hashes.as_str()
        };
        self.connection
            .execute(
                "INSERT OR IGNORE INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                    saved_tokens, savings_pct, exec_time_ms, project_path, agent, session_id,
                    channel, measurement, route, operation_family, command_hash, project_hash,
                    project_scope_hashes, scope_id, session_hash, agent_hash, producer_version,
                    accounting_policy_version, evasion_class, wrapper_depth, interpreter_kind,
                    path_form, stage_count, hatch_marker, avoidable, enforcement_tier,
                    fidelity_reason, fidelity_validation, fidelity_reservation_id
                    , host_grant_applied
                 ) VALUES (
                    datetime('now'), '[redacted:execution]', 'rtk raw execution', ?1, ?2, ?3,
                    ?4, ?5, '[redacted]', ?6, NULL, 'hook_cli', ?14, 'bypassed',
                    'execution', ?7, ?8, ?9, ?27, ?10, ?11, ?12, ?13, ?15, ?16, ?17, ?18,
                    ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26
                 )",
                params![
                    record.input_tokens,
                    record.output_tokens,
                    saved,
                    savings_pct,
                    record.execution_ms,
                    record.agent.as_deref(),
                    privacy_identity_hash("command", &record.reservation_id),
                    record.project_hash.as_str(),
                    stored_scope_hashes,
                    record.session_hash.as_deref(),
                    record.agent_hash.as_deref(),
                    CURRENT_PRODUCER_VERSION,
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    record.measurement.as_str(),
                    record.evasion.class.as_str(),
                    record.evasion.wrapper_depth,
                    record.evasion.interpreter.map(|value| value.as_str()),
                    record.evasion.path_form.as_str(),
                    record.evasion.stage_count,
                    record.evasion.hatch_marker,
                    record.evasion.avoidable,
                    record.evasion.tier.as_str(),
                    record.evasion.fidelity_reason.map(|value| value.as_str()),
                    record.evasion.fidelity_validation.as_str(),
                    record.reservation_id.as_str(),
                    record.host_grant_applied,
                    scope_id,
                ],
            )
            .map_err(LedgerError::Database)?;
        Ok(())
    }

    /// Record a policy attempt that did not itself deliver tool output. Policy events are kept in
    /// a separate table so Ask/Deny/Correction cannot inflate operation or savings counters.
    pub fn record_policy_event(&self, event: PolicyEvent<'_>) -> Result<(), LedgerError> {
        let (project_hash, project_scope_hashes) = project_hashes(event.project_path);
        let scope_id =
            upsert_project_scope(&self.connection, &project_hash, &project_scope_hashes)?;
        let stored_scope_hashes = if scope_id.is_some() {
            ""
        } else {
            project_scope_hashes.as_str()
        };
        let session_hash = event
            .session_id
            .map(|value| session_identity_hash(&self.connection, value))
            .transpose()?;
        let agent_hash = event
            .agent
            .map(|value| agent_identity_hash(&self.connection, value))
            .transpose()?;
        let replacement_family = event.replacement_family.map(privacy_safe_family);
        let command_hash = event
            .command_identity
            .map(|command| privacy_identity_hash("command", &format!("{command}\0{command}")));
        self.connection
            .execute(
                "INSERT INTO policy_events (
                    timestamp, project_hash, project_scope_hashes, scope_id, session_hash, agent,
                    agent_hash, evasion_class, wrapper_depth, interpreter_kind, path_form,
                    stage_count, hatch_marker, avoidable, enforcement_tier, fidelity_reason,
                    fidelity_validation, decision, replacement_family, command_hash,
                    producer_version, accounting_policy_version
                 ) VALUES (
                    datetime('now'), ?1, ?2, ?21, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                    ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20
                 )",
                params![
                    project_hash,
                    stored_scope_hashes,
                    session_hash,
                    privacy_safe_agent(event.agent),
                    agent_hash,
                    event.evasion.class.as_str(),
                    event.evasion.wrapper_depth,
                    event.evasion.interpreter.map(|value| value.as_str()),
                    event.evasion.path_form.as_str(),
                    event.evasion.stage_count,
                    event.evasion.hatch_marker,
                    event.evasion.avoidable,
                    event.evasion.tier.as_str(),
                    event.evasion.fidelity_reason.map(|value| value.as_str()),
                    event.evasion.fidelity_validation.as_str(),
                    event.decision.as_str(),
                    replacement_family,
                    command_hash,
                    CURRENT_PRODUCER_VERSION,
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    scope_id,
                ],
            )
            .map_err(LedgerError::Database)?;
        Ok(())
    }

    pub fn host_permission_grant_propagation_drift(&self) -> Result<u64, LedgerError> {
        self.connection
            .query_row(
                "SELECT COUNT(*)
                   FROM policy_events AS policy
                  WHERE policy.decision = 'ask'
                    AND policy.command_hash IS NOT NULL
                    AND EXISTS (
                        SELECT 1 FROM commands AS operation
                         WHERE operation.session_hash = policy.session_hash
                           AND operation.command_hash = policy.command_hash
                           AND operation.host_grant_applied = 1
                    )",
                [],
                |row| row.get(0),
            )
            .map_err(LedgerError::Database)
    }

    /// Count the operations that reached the shell without passing through the optimizer.
    ///
    /// A bypassed row delivers exactly as many tokens as it consumed, so it cancels out of
    /// the reduction ratio instead of lowering it. Without this query a workspace can send
    /// half of its tool output straight to the model while `hzr stats` still reports a
    /// healthy percentage.
    pub fn bypass_summary(&self) -> Result<BypassSummary, LedgerError> {
        self.bypass_summary_scoped(None, None, false)
    }

    pub fn bypass_summary_for_project(
        &self,
        project_path: &str,
    ) -> Result<BypassSummary, LedgerError> {
        self.bypass_summary_scoped(Some(project_path), None, false)
    }

    fn bypass_summary_scoped(
        &self,
        project_path: Option<&str>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
    ) -> Result<BypassSummary, LedgerError> {
        let version_predicate = accounting_policy_predicate(include_legacy_versions);
        let scope_expr = self.commands_scope_hashes_expr();
        let totals_query = format!(
            "SELECT COUNT(*), COALESCE(SUM(output_tokens), 0)
               FROM commands
              WHERE (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND (?2 IS NULL OR ?2 IS NOT NULL)
                AND accounting_stage = 'internal_transport'
                AND ({version_predicate})
                AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)"
        );
        let (total_operations, total_delivered) = self
            .connection
            .query_row(
                &totals_query,
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?)),
            )
            .map_err(LedgerError::Database)?;
        let query = format!(
            "SELECT rtk_cmd, replacement_capability, replacement_route, replacement_reason,
                    COUNT(*), COALESCE(SUM(output_tokens), 0)
             FROM commands
             WHERE ({})
               AND accounting_stage = 'internal_transport'
               AND ({version_predicate})
               AND (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
               AND (?2 IS NULL OR ?2 IS NOT NULL)
               AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)
             GROUP BY rtk_cmd, replacement_capability, replacement_route, replacement_reason",
            raw_route_sql_predicate("rtk_cmd")
        );
        let mut statement = self
            .connection
            .prepare(&query)
            .map_err(LedgerError::Database)?;
        let groups = statement
            .query_map(
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, u64>(4)?,
                        row.get::<_, u64>(5)?,
                    ))
                },
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;

        let mut by_tool: BTreeMap<(String, ReplacementCapability), BypassTool> = BTreeMap::new();
        let mut heaviest: BTreeMap<(String, ReplacementCapability), u64> = BTreeMap::new();
        let mut operations = 0;
        let mut delivered = 0;
        for (
            command,
            stored_capability,
            stored_replacement,
            stored_reason,
            executions,
            delivered_tokens,
        ) in groups
        {
            let classification = classify_operation(&command);
            let inferred_replacement = classification.replacement.as_ref();
            let stored_capability = parse_replacement_capability(stored_capability.as_deref());
            let capability = if stored_capability == ReplacementCapability::Unknown
                && inferred_replacement.is_some()
            {
                ReplacementCapability::Available
            } else {
                stored_capability
            };
            let key = (classification.operation.clone(), capability);
            operations += executions;
            delivered += delivered_tokens;
            let entry = by_tool.entry(key.clone()).or_insert_with(|| BypassTool {
                tool: classification.operation.clone(),
                executions: 0,
                delivered_tokens_estimated: 0,
                example_command: command.clone(),
                replacement: stored_replacement.clone(),
                replacement_capability: capability,
                rationale: stored_reason.clone(),
            });
            entry.executions += executions;
            entry.delivered_tokens_estimated += delivered_tokens;
            // The costliest concrete invocation becomes the worked example, so the
            // suggestion an operator reads is the one that would have saved the most.
            let previous = heaviest.entry(key).or_default();
            if delivered_tokens >= *previous {
                *previous = delivered_tokens;
                entry.example_command = command.clone();
                entry.replacement = stored_replacement.clone();
                entry.rationale = stored_reason.clone();
            }
        }
        let mut by_tool = by_tool.into_values().collect::<Vec<_>>();
        by_tool.sort_by(|left, right| {
            right
                .delivered_tokens_estimated
                .cmp(&left.delivered_tokens_estimated)
                .then_with(|| left.tool.cmp(&right.tool))
        });

        Ok(BypassSummary {
            lifetime: BypassWindow {
                operations,
                total_operations,
                delivered_tokens_estimated: delivered,
                total_delivered_tokens_estimated: total_delivered,
            },
            by_tool,
        })
    }

    fn operation_family_summary(
        &self,
        project_path: Option<&str>,
        since_unix_seconds: Option<i64>,
        include_legacy_versions: bool,
    ) -> Result<Vec<OperationFamilySummary>, LedgerError> {
        let version_predicate = accounting_policy_predicate(include_legacy_versions);
        let scope_expr = self.commands_scope_hashes_expr();
        let query = format!(
            "SELECT rtk_cmd, route, COALESCE(operation_family, operation_kind),
                    replacement_capability, COUNT(*), COALESCE(SUM(output_tokens), 0)
               FROM commands
              WHERE (?1 IS NULL OR instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0)
                AND (?2 IS NULL OR ?2 IS NOT NULL)
                AND (?3 IS NULL OR CAST(strftime('%s', timestamp) AS INTEGER) >= ?3)
                AND accounting_stage = 'internal_transport'
                AND ({version_predicate})
              GROUP BY rtk_cmd, route, COALESCE(operation_family, operation_kind),
                       replacement_capability"
        );
        let mut statement = self
            .connection
            .prepare_cached(&query)
            .map_err(LedgerError::Database)?;
        let rows = statement
            .query_map(
                params![
                    project_path.map(|value| privacy_identity_hash("project", value)),
                    std::path::MAIN_SEPARATOR.to_string(),
                    since_unix_seconds
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, u64>(4)?,
                        row.get::<_, u64>(5)?,
                    ))
                },
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;

        let mut families =
            BTreeMap::<(String, String, ReplacementCapability), OperationFamilySummary>::new();
        for (command, stored_route, stored_operation, stored_capability, operations, delivered) in
            rows
        {
            let classification = classify_operation(&command);
            let route = route_from_ledger(stored_route.as_deref(), classification.route);
            let family = stored_operation
                .as_deref()
                .and_then(parse_operation_kind)
                .map(|operation| operation.as_str().to_owned())
                .unwrap_or(classification.operation);
            let stored_capability = parse_replacement_capability(stored_capability.as_deref());
            let capability = if stored_capability == ReplacementCapability::Unknown
                && (route == OperationRoute::Optimized
                    || first_class_replacement(&command).is_some())
            {
                ReplacementCapability::Available
            } else {
                stored_capability
            };
            let key = (family.clone(), route.as_str().to_owned(), capability);
            let summary = families
                .entry(key)
                .or_insert_with(|| OperationFamilySummary {
                    family,
                    route,
                    operations: 0,
                    delivered_tokens_estimated: 0,
                    replacement_capability: capability,
                });
            summary.operations = summary.operations.saturating_add(operations);
            summary.delivered_tokens_estimated =
                summary.delivered_tokens_estimated.saturating_add(delivered);
        }

        let mut summaries = families.into_values().collect::<Vec<_>>();
        summaries.sort_by(|left, right| {
            right
                .delivered_tokens_estimated
                .cmp(&left.delivered_tokens_estimated)
                .then_with(|| right.operations.cmp(&left.operations))
                .then_with(|| left.family.cmp(&right.family))
                .then_with(|| left.route.as_str().cmp(right.route.as_str()))
        });
        Ok(summaries)
    }

    pub fn project_activity(
        &self,
        project_path: &str,
    ) -> Result<ProjectActivitySummary, LedgerError> {
        let project_hash = privacy_identity_hash("project", project_path);
        let raw_predicate = raw_route_sql_predicate("rtk_cmd");
        let measured_predicate =
            "measurement = 'estimated' AND COALESCE(route, '') != 'native_unaccounted'";
        let headline_stage_predicate = "accounting_stage = 'internal_transport'";
        let scope_expr = self.commands_scope_hashes_expr();
        let activity_query = format!(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN ({measured_predicate}) AND ({raw_predicate})
                                  THEN output_tokens
                                  WHEN ({measured_predicate}) THEN input_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN ({measured_predicate}) THEN output_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN ({measured_predicate}) AND NOT ({raw_predicate}) AND input_tokens > output_tokens
                                  THEN input_tokens - output_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN ({measured_predicate}) AND NOT ({raw_predicate}) AND output_tokens > input_tokens
                                  THEN output_tokens - input_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN NOT ({measured_predicate}) OR ({raw_predicate})
                                  THEN 0 ELSE input_tokens - output_tokens END), 0),
                COALESCE(SUM(CASE WHEN ({measured_predicate}) THEN exec_time_ms ELSE 0 END), 0),
                MIN(timestamp),
                MAX(timestamp)
             FROM commands
             WHERE instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0
               AND accounting_policy_version = ?2
               AND command_hash IS NOT NULL
               AND {headline_stage_predicate}"
        );
        let mut summary = self
            .connection
            .query_row(
                &activity_query,
                params![project_hash, CURRENT_ACCOUNTING_POLICY_VERSION],
                |row| {
                    Ok(ProjectActivitySummary {
                        explicit_delivery: DeliverySummary::default(),
                        operations: row.get(0)?,
                        optimized_operations: 0,
                        raw_operations: 0,
                        native_unaccounted_operations: 0,
                        unmeasured_bypass_operations: 0,
                        baseline_tokens_estimated: row.get(1)?,
                        delivered_tokens_estimated: row.get(2)?,
                        gross_avoided_tokens_estimated: row.get(3)?,
                        regression_tokens_estimated: row.get(4)?,
                        net_avoided_tokens_estimated: row.get(5)?,
                        total_execution_ms: row.get(6)?,
                        first_record_at: row.get(7)?,
                        last_record_at: row.get(8)?,
                        unscoped_operations: 0,
                        excluded_legacy_operations: 0,
                        recent_operations: Vec::new(),
                        command_breakdown: Vec::new(), // 0.9.1
                    })
                },
            )
            .map_err(LedgerError::Database)?;
        summary.explicit_delivery =
            self.delivery_summary_for_scope(Some(&project_hash), None, false, None)?;
        summary.unscoped_operations = self
            .connection
            .query_row(
                "SELECT COUNT(*) FROM commands
                  WHERE project_path = ''
                    AND accounting_policy_version = ?1
                    AND command_hash IS NOT NULL
                    AND accounting_stage = 'internal_transport'",
                [CURRENT_ACCOUNTING_POLICY_VERSION],
                |row| row.get(0),
            )
            .map_err(LedgerError::Database)?;
        summary.raw_operations = self
            .connection
            .query_row(
                &format!(
                    "SELECT COUNT(*)
                     FROM commands
                     WHERE instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0
                       AND accounting_policy_version = ?2
                       AND measurement = 'estimated'
                       AND COALESCE(route, '') != 'native_unaccounted'
                       AND command_hash IS NOT NULL
                       AND {headline_stage_predicate}
                       AND ({})",
                    raw_route_sql_predicate("rtk_cmd")
                ),
                params![project_hash, CURRENT_ACCOUNTING_POLICY_VERSION],
                |row| row.get(0),
            )
            .map_err(LedgerError::Database)?;
        summary.optimized_operations = self
            .connection
            .query_row(
                &format!(
                    "SELECT COUNT(*)
                     FROM commands
                     WHERE instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0
                       AND accounting_policy_version = ?2
                       AND measurement = 'estimated'
                       AND COALESCE(route, '') != 'native_unaccounted'
                       AND command_hash IS NOT NULL
                       AND {headline_stage_predicate}
                       AND NOT ({})",
                    raw_route_sql_predicate("rtk_cmd")
                ),
                params![project_hash, CURRENT_ACCOUNTING_POLICY_VERSION],
                |row| row.get(0),
            )
            .map_err(LedgerError::Database)?;
        let native_and_unmeasured_sql = format!(
            "SELECT
                    COALESCE(SUM(route = 'native_unaccounted'), 0),
                    COALESCE(SUM(measurement = 'unmeasured' AND route = 'bypassed'), 0)
                 FROM commands
                 WHERE instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0
                   AND accounting_policy_version = ?2
                   AND command_hash IS NOT NULL
                   AND accounting_stage = 'internal_transport'"
        );
        (
            summary.native_unaccounted_operations,
            summary.unmeasured_bypass_operations,
        ) = self
            .connection
            .query_row(
                &native_and_unmeasured_sql,
                params![project_hash, CURRENT_ACCOUNTING_POLICY_VERSION],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .map_err(LedgerError::Database)?;
        let excluded_legacy_sql = format!(
            "SELECT COUNT(*) FROM commands
                  WHERE instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0
                    AND accounting_policy_version != ?2
                    AND command_hash IS NOT NULL
                    AND accounting_stage = 'internal_transport'"
        );
        summary.excluded_legacy_operations = self
            .connection
            .query_row(
                &excluded_legacy_sql,
                params![project_hash, CURRENT_ACCOUNTING_POLICY_VERSION],
                |row| row.get(0),
            )
            .map_err(LedgerError::Database)?;
        let recent_sql = format!(
            "SELECT id, timestamp, rtk_cmd, agent, command_hash, project_hash, session_hash,
                        input_tokens, output_tokens, input_tokens - output_tokens, exec_time_ms,
                        COALESCE(route, ''), producer_version, accounting_policy_version,
                        command_summary
                 FROM commands
                 WHERE instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0
                   AND accounting_policy_version = ?2
                   AND command_hash IS NOT NULL
                   AND accounting_stage = 'internal_transport'
                 ORDER BY id DESC
                 LIMIT 24"
        );
        let mut statement = self
            .connection
            .prepare_cached(&recent_sql)
            .map_err(LedgerError::Database)?;
        summary.recent_operations = statement
            .query_map(
                params![project_hash, CURRENT_ACCOUNTING_POLICY_VERSION],
                |row| {
                    let command: String = row.get(2)?;
                    let (mut operation, classified_route, replacement, rationale) =
                        operation_identity(&command);
                    let route = if row.get::<_, String>(11)? == "native_unaccounted" {
                        operation = command
                            .strip_prefix("native ")
                            .unwrap_or(&command)
                            .to_owned();
                        ProjectOperationRoute::NativeUnaccounted
                    } else {
                        classified_route
                    };
                    let delivered_tokens_estimated = row.get(8)?;
                    let (baseline_tokens_estimated, net_avoided_tokens_estimated) = match route {
                        ProjectOperationRoute::Optimized => (row.get(7)?, row.get(9)?),
                        ProjectOperationRoute::Raw => (delivered_tokens_estimated, 0),
                        ProjectOperationRoute::NativeUnaccounted => (delivered_tokens_estimated, 0),
                    };
                    Ok(ProjectOperationSummary {
                        ledger_id: row.get(0)?,
                        timestamp: row.get(1)?,
                        operation,
                        route,
                        command_hash: row.get(4)?,
                        project_hash: row.get(5)?,
                        agent: row.get(3)?,
                        session_hash: row.get(6)?,
                        producer_version: row.get(12)?,
                        policy_version: row.get(13)?,
                        baseline_tokens_estimated,
                        delivered_tokens_estimated,
                        net_avoided_tokens_estimated,
                        execution_ms: row.get(10)?,
                        replacement,
                        rationale,
                        command_summary: row.get(14)?, // 0.9.1
                    })
                },
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        summary.command_breakdown = self.project_command_breakdown(&project_hash)?; // 0.9.1
        Ok(summary)
    }

    /// Savings by command for one project: which commands the agents ran and
    /// what each one cost and saved, keyed by the bounded summary. // 0.9.1
    fn project_command_breakdown(
        &self,
        project_hash: &str,
    ) -> Result<Vec<ProjectCommandBreakdown>, LedgerError> {
        let raw_predicate = raw_route_sql_predicate("rtk_cmd");
        let scope_expr = self.commands_scope_hashes_expr();
        let query = format!(
            "SELECT COALESCE(command_summary, rtk_cmd) AS command,
                    COUNT(*),
                    COALESCE(SUM(CASE WHEN NOT ({raw_predicate}) THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN ({raw_predicate}) THEN output_tokens ELSE input_tokens END), 0),
                    COALESCE(SUM(output_tokens), 0),
                    COALESCE(SUM(CASE WHEN ({raw_predicate}) THEN 0 ELSE input_tokens - output_tokens END), 0),
                    CAST(COALESCE(AVG(exec_time_ms), 0) AS INTEGER)
             FROM commands
             WHERE instr('|' || {scope_expr} || '|', '|' || ?1 || '|') > 0
               AND accounting_policy_version = ?2
               AND command_hash IS NOT NULL
               AND measurement = 'estimated'
               AND COALESCE(route, '') != 'native_unaccounted'
               AND accounting_stage = 'internal_transport'
             GROUP BY command
             ORDER BY COUNT(*) DESC, command
             LIMIT 16"
        );
        let mut statement = self
            .connection
            .prepare_cached(&query)
            .map_err(LedgerError::Database)?;
        let rows = statement
            .query_map(
                params![project_hash, CURRENT_ACCOUNTING_POLICY_VERSION],
                |row| {
                    Ok(ProjectCommandBreakdown {
                        command: row.get(0)?,
                        executions: row.get(1)?,
                        optimized_executions: row.get(2)?,
                        baseline_tokens_estimated: row.get(3)?,
                        delivered_tokens_estimated: row.get(4)?,
                        net_avoided_tokens_estimated: row.get(5)?,
                        avg_execution_ms: row.get(6)?,
                    })
                },
            )
            .map_err(LedgerError::Database)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(LedgerError::Database)?;
        Ok(rows)
    }

    pub fn migrate_legacy_efficiency(
        &self,
        source_path: &Path,
        migration_root: &Path,
    ) -> Result<LegacyEfficiencyMigration, LedgerError> {
        let source_path = source_path
            .canonicalize()
            .map_err(|source| LedgerError::Io {
                operation: "resolve legacy RTK history",
                path: source_path.to_path_buf(),
                source,
            })?;
        let source_id = hex::encode(Sha256::digest(source_path.to_string_lossy().as_bytes()));
        let snapshot_directory = migration_root.join("snapshots");
        std::fs::create_dir_all(&snapshot_directory).map_err(|source| LedgerError::Io {
            operation: "create migration snapshot directory",
            path: snapshot_directory.clone(),
            source,
        })?;
        let temporary = tempfile::NamedTempFile::new_in(&snapshot_directory).map_err(|source| {
            LedgerError::Io {
                operation: "create migration snapshot",
                path: snapshot_directory.clone(),
                source,
            }
        })?;
        let source_connection = open_legacy_read_only(&source_path)?;
        let mut snapshot_connection =
            Connection::open(temporary.path()).map_err(LedgerError::Database)?;
        {
            let backup =
                rusqlite::backup::Backup::new(&source_connection, &mut snapshot_connection)
                    .map_err(LedgerError::Database)?;
            backup
                .run_to_completion(128, std::time::Duration::from_millis(1), None)
                .map_err(LedgerError::Database)?;
        }
        drop(snapshot_connection);
        drop(source_connection);
        let snapshot_bytes = std::fs::read(temporary.path()).map_err(|source| LedgerError::Io {
            operation: "read migration snapshot",
            path: temporary.path().to_path_buf(),
            source,
        })?;
        let snapshot_sha256 = hex::encode(Sha256::digest(&snapshot_bytes));
        let backup_path = snapshot_directory.join(format!("rtk-history-{snapshot_sha256}.sqlite"));
        if backup_path.exists() {
            let existing = std::fs::read(&backup_path).map_err(|source| LedgerError::Io {
                operation: "read existing migration snapshot",
                path: backup_path.clone(),
                source,
            })?;
            if hex::encode(Sha256::digest(existing)) != snapshot_sha256 {
                return Err(LedgerError::SnapshotMismatch(backup_path));
            }
        } else {
            temporary
                .persist(&backup_path)
                .map_err(|error| LedgerError::Io {
                    operation: "persist migration snapshot",
                    path: backup_path.clone(),
                    source: error.error,
                })?;
        }
        let source = inspect_legacy_efficiency(&backup_path)?;

        attach_legacy(&self.connection, &backup_path)?;
        let result = (|| {
            self.connection
                .execute_batch("BEGIN IMMEDIATE")
                .map_err(LedgerError::Database)?;
            let imported_commands = self
                .connection
                .execute(
                    "INSERT INTO commands (
                        timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                        saved_tokens, savings_pct, exec_time_ms, project_path
                     ) SELECT
                        legacy.timestamp, legacy.original_cmd, legacy.rtk_cmd,
                        legacy.input_tokens, legacy.output_tokens, legacy.saved_tokens,
                        legacy.savings_pct, COALESCE(legacy.exec_time_ms, 0),
                        COALESCE(legacy.project_path, '')
                     FROM legacy_hzr.commands AS legacy
                     WHERE NOT EXISTS (
                        SELECT 1 FROM legacy_command_imports AS imported
                        WHERE imported.source_id = ?1
                          AND imported.source_row_id = legacy.id
                     )",
                    [&source_id],
                )
                .map_err(LedgerError::Database)?;
            self.connection
                .execute(
                    "INSERT OR IGNORE INTO legacy_command_imports (source_id, source_row_id)
                     SELECT ?1, id FROM legacy_hzr.commands",
                    [&source_id],
                )
                .map_err(LedgerError::Database)?;
            let imported_parse_failures = self
                .connection
                .execute(
                    "INSERT INTO parse_failures (
                        timestamp, raw_command, error_message, fallback_succeeded
                     ) SELECT
                        legacy.timestamp, legacy.raw_command, legacy.error_message,
                        legacy.fallback_succeeded
                     FROM legacy_hzr.parse_failures AS legacy
                     WHERE NOT EXISTS (
                        SELECT 1 FROM legacy_parse_failure_imports AS imported
                        WHERE imported.source_id = ?1
                          AND imported.source_row_id = legacy.id
                     )",
                    [&source_id],
                )
                .map_err(LedgerError::Database)?;
            self.connection
                .execute(
                    "INSERT OR IGNORE INTO legacy_parse_failure_imports
                        (source_id, source_row_id)
                     SELECT ?1, id FROM legacy_hzr.parse_failures",
                    [&source_id],
                )
                .map_err(LedgerError::Database)?;
            self.connection
                .execute_batch("COMMIT")
                .map_err(LedgerError::Database)?;
            Ok((imported_commands, imported_parse_failures))
        })();
        if result.is_err() {
            let _ = self.connection.execute_batch("ROLLBACK");
        }
        let detach = detach_legacy(&self.connection);
        let (imported_commands, imported_parse_failures) = result?;
        detach?;
        scrub_sensitive_ledger_payloads(&self.connection)?;

        let manifest_directory = migration_root.join("manifests");
        std::fs::create_dir_all(&manifest_directory).map_err(|source| LedgerError::Io {
            operation: "create migration manifest directory",
            path: manifest_directory.clone(),
            source,
        })?;
        let manifest_path = manifest_directory.join(format!("rtk-history-{snapshot_sha256}.json"));
        let report = LegacyEfficiencyMigration {
            source: LegacyEfficiencySource {
                path: source_path,
                size_bytes: source.size_bytes,
                sha256: snapshot_sha256,
                operations: source.operations,
                baseline_tokens_estimated: source.baseline_tokens_estimated,
                delivered_tokens_estimated: source.delivered_tokens_estimated,
                gross_avoided_tokens_estimated: source.gross_avoided_tokens_estimated,
                regression_tokens_estimated: source.regression_tokens_estimated,
                net_avoided_tokens_estimated: source.net_avoided_tokens_estimated,
                parse_failures: source.parse_failures,
            },
            source_id,
            backup_path,
            manifest_path: manifest_path.clone(),
            imported_commands,
            imported_parse_failures,
            changed: imported_commands > 0 || imported_parse_failures > 0,
        };
        let mut manifest = serde_json::to_vec_pretty(&report).map_err(LedgerError::Serialize)?;
        manifest.push(b'\n');
        atomic_write(&manifest_path, &manifest)?;
        Ok(report)
    }
}

pub fn discover_legacy_rtk_history() -> Vec<PathBuf> {
    let Some(base) = BaseDirs::new() else {
        return Vec::new();
    };
    let candidates = [
        base.data_dir().join("rtk/history.db"),
        base.home_dir()
            .join("Library/Application Support/rtk/history.db"),
        base.home_dir().join(".local/share/rtk/history.db"),
    ];
    let mut found = Vec::new();
    for candidate in candidates {
        if candidate.is_file() && !found.contains(&candidate) {
            found.push(candidate);
        }
    }
    found
}

pub fn inspect_legacy_efficiency(path: &Path) -> Result<LegacyEfficiencySource, LedgerError> {
    let connection = open_legacy_read_only(path)?;
    let (
        operations,
        baseline_tokens_estimated,
        delivered_tokens_estimated,
        gross_avoided_tokens_estimated,
        regression_tokens_estimated,
        net_avoided_tokens_estimated,
    ) = connection
        .query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(CASE WHEN input_tokens > output_tokens
                                  THEN input_tokens - output_tokens ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN output_tokens > input_tokens
                                  THEN output_tokens - input_tokens ELSE 0 END), 0),
                COALESCE(SUM(input_tokens - output_tokens), 0)
             FROM commands",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .map_err(LedgerError::Database)?;
    let parse_failures = connection
        .query_row("SELECT COUNT(*) FROM parse_failures", [], |row| row.get(0))
        .map_err(LedgerError::Database)?;
    let bytes = std::fs::read(path).map_err(|source| LedgerError::Io {
        operation: "read legacy RTK history",
        path: path.to_path_buf(),
        source,
    })?;
    Ok(LegacyEfficiencySource {
        path: path.to_path_buf(),
        size_bytes: bytes.len() as u64,
        sha256: hex::encode(Sha256::digest(bytes)),
        operations,
        baseline_tokens_estimated,
        delivered_tokens_estimated,
        gross_avoided_tokens_estimated,
        regression_tokens_estimated,
        net_avoided_tokens_estimated,
        parse_failures,
    })
}

fn operation_identity(
    command: &str,
) -> (
    String,
    ProjectOperationRoute,
    Option<String>,
    Option<String>,
) {
    let classification = classify_operation(command);
    let route = match classification.route {
        OperationRoute::Optimized => ProjectOperationRoute::Optimized,
        OperationRoute::Bypassed => ProjectOperationRoute::Raw,
        OperationRoute::NativeUnaccounted => ProjectOperationRoute::NativeUnaccounted,
    };
    let replacement = classification
        .replacement
        .as_ref()
        .map(|value| value.suggestion.clone());
    let rationale = classification
        .replacement
        .map(|value| value.rationale.to_owned());
    (classification.operation, route, replacement, rationale)
}

fn route_from_ledger(stored: Option<&str>, legacy: OperationRoute) -> OperationRoute {
    match stored {
        Some("optimized") => OperationRoute::Optimized,
        Some("bypassed" | "raw") => OperationRoute::Bypassed,
        Some("native_unaccounted") => OperationRoute::NativeUnaccounted,
        _ => legacy,
    }
}

fn open_legacy_read_only(path: &Path) -> Result<Connection, LedgerError> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(LedgerError::Database)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), LedgerError> {
    let parent = path
        .parent()
        .ok_or_else(|| LedgerError::InvalidPath(path.to_path_buf()))?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|source| LedgerError::Io {
            operation: "create temporary migration manifest",
            path: parent.to_path_buf(),
            source,
        })?;
    use std::io::Write;
    temporary
        .write_all(bytes)
        .map_err(|source| LedgerError::Io {
            operation: "write migration manifest",
            path: path.to_path_buf(),
            source,
        })?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|source| LedgerError::Io {
            operation: "sync migration manifest",
            path: path.to_path_buf(),
            source,
        })?;
    temporary.persist(path).map_err(|error| LedgerError::Io {
        operation: "persist migration manifest",
        path: path.to_path_buf(),
        source: error.error,
    })?;
    Ok(())
}

fn migrate_legacy_ledgers(
    connection: &Connection,
    canonical_path: &Path,
) -> Result<(), LedgerError> {
    if canonical_path.file_name().and_then(|name| name.to_str()) != Some("hzr.sqlite") {
        return Ok(());
    }
    let Some(ledger_directory) = canonical_path.parent() else {
        return Ok(());
    };
    if ledger_directory.file_name().and_then(|name| name.to_str()) != Some("ledger") {
        return Ok(());
    }
    let Some(data_root) = ledger_directory.parent() else {
        return Ok(());
    };
    import_legacy_usage(connection, &ledger_directory.join("usage.sqlite"))?;
    import_legacy_efficiency(connection, &data_root.join("fork/history.db"))
}

fn migration_complete(connection: &Connection, key: &str) -> Result<bool, LedgerError> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM hzr_migrations WHERE key = ?1)",
            [key],
            |row| row.get(0),
        )
        .map_err(LedgerError::Database)
}

fn attach_legacy(connection: &Connection, path: &Path) -> Result<(), LedgerError> {
    connection
        .execute(
            "ATTACH DATABASE ?1 AS legacy_hzr",
            [path.to_string_lossy().as_ref()],
        )
        .map(|_| ())
        .map_err(LedgerError::Database)
}

fn detach_legacy(connection: &Connection) -> Result<(), LedgerError> {
    connection
        .execute_batch("DETACH DATABASE legacy_hzr")
        .map_err(LedgerError::Database)
}

type EconomicRow = (
    String,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<u64>,
    Option<String>,
    String,
    bool,
);

/// Aggregate receipt rows for one scope.
///
/// `scope_label` names what the caller asked about — a session, a project, or the global
/// ledger — because an "unavailable" reason that always says "this session" is wrong on every
/// other scope, and an operator reading `hzr stats` would take it as evidence about the wrong
/// thing. The arithmetic itself is scope-agnostic and must stay identical everywhere.
fn aggregate_economic_rows(
    rows: &[EconomicRow],
    scope_label: &str,
) -> Result<SessionEconomicSummary, LedgerError> {
    let mut summary = SessionEconomicSummary {
        paired_receipts: u64::try_from(rows.len()).unwrap_or(u64::MAX),
        public_estimate_preliminary: true,
        ..SessionEconomicSummary::default()
    };
    if rows.is_empty() {
        summary.unavailable_reasons.push(format!(
            "no paired provider receipt is attributed to {scope_label}"
        ));
        return Ok(summary);
    }
    let currencies = rows
        .iter()
        .map(|row| row.0.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if currencies.len() != 1 {
        summary.unavailable_reasons.push(format!(
            "receipts for {scope_label} contain multiple currencies; no hidden FX conversion was applied"
        ));
        return Ok(summary);
    }
    let currency = currencies.first().ok_or_else(|| {
        LedgerError::Billing(BillingError::InvalidReceipt(
            "provider receipt currency is missing".into(),
        ))
    })?;
    let invoice_pairs = rows
        .iter()
        .filter_map(|row| row.1.zip(row.2))
        .collect::<Vec<_>>();
    let provenances = rows
        .iter()
        .map(|row| row.6.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if provenances.len() == 1 && provenances.contains("user_supplied") {
        summary.provenance = Some(ReceiptProvenance::UserSupplied);
    }
    summary.externally_verified = rows.iter().all(|row| row.7);
    if invoice_pairs.len() == rows.len() {
        summary.reported_actual = Some(sum_economic_pairs(currency, &invoice_pairs)?);
    } else {
        summary.unavailable_reasons.push(
            "reported actual savings require baseline and delivered amounts on every imported receipt"
                .into(),
        );
    }
    let public_pairs = rows
        .iter()
        .filter_map(|row| row.3.zip(row.4))
        .collect::<Vec<_>>();
    if public_pairs.len() == rows.len() {
        summary.public_estimate = Some(sum_economic_pairs(currency, &public_pairs)?);
        summary.price_table_identities = rows
            .iter()
            .filter_map(|row| row.5.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
    } else {
        summary.unavailable_reasons.push(
            "public estimate requires an opted-in exact pricing match for every receipt".into(),
        );
    }
    Ok(summary)
}

fn sum_economic_pairs(currency: &str, pairs: &[(u64, u64)]) -> Result<EconomicAmount, LedgerError> {
    let (baseline, delivered) = pairs
        .iter()
        .try_fold(
            (0_u64, 0_u64),
            |(baseline_total, delivered_total), (baseline, delivered)| {
                Some((
                    baseline_total.checked_add(*baseline)?,
                    delivered_total.checked_add(*delivered)?,
                ))
            },
        )
        .ok_or_else(|| LedgerError::Billing(BillingError::ArithmeticOverflow))?;
    Ok(EconomicAmount {
        currency: currency.into(),
        baseline_microunits: baseline,
        delivered_microunits: delivered,
        savings_microunits: signed_u64_difference(baseline, delivered)?,
    })
}

fn signed_u64_difference(baseline: u64, delivered: u64) -> Result<i64, LedgerError> {
    i64::try_from(i128::from(baseline) - i128::from(delivered))
        .map_err(|_| LedgerError::Billing(BillingError::ArithmeticOverflow))
}

fn import_legacy_usage(connection: &Connection, path: &Path) -> Result<(), LedgerError> {
    const KEY: &str = "usage_sqlite_v1";
    if !path.is_file() || migration_complete(connection, KEY)? {
        return Ok(());
    }
    attach_legacy(connection, path)?;
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         INSERT OR IGNORE INTO usage_records (
            trace_id, created_at_ms, provider, model,
            actual_input, actual_output, actual_reasoning,
            actual_cache_write, actual_cache_read,
            estimated_input, estimated_output, estimate_method,
            turns, retries, latency_ms, outcome, policy_version, cost_microusd
         ) SELECT
            trace_id, created_at_ms, provider, model,
            actual_input, actual_output, actual_reasoning,
            actual_cache_write, actual_cache_read,
            estimated_input, estimated_output, estimate_method,
            turns, retries, latency_ms, outcome, policy_version, cost_microusd
         FROM legacy_hzr.usage_records;
         INSERT INTO hzr_migrations(key, completed_at_ms)
            VALUES ('usage_sqlite_v1', CAST(unixepoch('subsec') * 1000 AS INTEGER));
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK");
    }
    let detach = detach_legacy(connection);
    result.map_err(LedgerError::Database)?;
    detach
}

fn import_legacy_efficiency(connection: &Connection, path: &Path) -> Result<(), LedgerError> {
    const KEY: &str = "fork_history_v1";
    if !path.is_file() || migration_complete(connection, KEY)? {
        return Ok(());
    }
    attach_legacy(connection, path)?;
    let result = connection.execute_batch(
        "BEGIN IMMEDIATE;
         INSERT INTO commands (
            timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
            saved_tokens, savings_pct, exec_time_ms, project_path
         ) SELECT
            timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
            saved_tokens, savings_pct, COALESCE(exec_time_ms, 0), COALESCE(project_path, '')
         FROM legacy_hzr.commands;
         INSERT INTO parse_failures (
            timestamp, raw_command, error_message, fallback_succeeded
         ) SELECT timestamp, raw_command, error_message, fallback_succeeded
         FROM legacy_hzr.parse_failures;
         INSERT INTO hzr_migrations(key, completed_at_ms)
            VALUES ('fork_history_v1', CAST(unixepoch('subsec') * 1000 AS INTEGER));
         COMMIT;",
    );
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK");
    }
    let detach = detach_legacy(connection);
    result.map_err(LedgerError::Database)?;
    detach
}

#[derive(Debug, Error)]
pub enum LedgerError {
    #[error("invalid operation accounting: {0}")]
    InvalidOperation(String),
    #[error("invalid ledger privacy identity: {0}")]
    InvalidPrivacyIdentity(String),
    #[error("failed to create ledger directory {path}: {source}")]
    Directory {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("ledger database error: {0}")]
    Database(rusqlite::Error),
    #[error("{operation} failed for {path}: {source}")]
    Io {
        operation: &'static str,
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("migration snapshot digest does not match its content-addressed name: {0}")]
    SnapshotMismatch(PathBuf),
    #[error("migration path has no parent: {0}")]
    InvalidPath(PathBuf),
    #[error("failed to serialize migration manifest: {0}")]
    Serialize(serde_json::Error),
    #[error(transparent)]
    Billing(BillingError),
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::{FidelityAllowance, PolicyEvent};
    use crate::operation::{OperationChannel, OperationMeasurement, OperationRoute};
    use hzr_protocol::{
        AccountingAttribution, AccountingOperationKind, AccountingOperationMode,
        AccountingSearchStrategy, AccountingStage, ActualUsage, EnforcementTier, EstimatedUsage,
        EvasionAttribution, EvasionClass, EvasionPathForm, FidelityReason, FidelityValidation,
        PolicyDecision, SearchFallbackCode, TraceId, Usage,
    };
    use rusqlite::{Connection, params};
    use tempfile::tempdir;

    #[test]
    fn every_evasion_class_survives_the_ledger_round_trip() {
        // A class the parser does not know is dropped from the summary by the
        // `continue` in the aggregation loop — silently, and only for the rows
        // that class covers. Growing the taxonomy must therefore fail here
        // rather than in production.
        for class in [
            EvasionClass::E1QuotedCoveredCommand,
            EvasionClass::E2ShellWrapper,
            EvasionClass::E3InterpreterRead,
            EvasionClass::E4ExecutablePath,
            EvasionClass::E5PipelineOrRedirect,
            EvasionClass::E6NestedUnboundedReader,
            EvasionClass::E7FidelityHatch,
            EvasionClass::E8NativeTool,
            EvasionClass::E9DiagnosticBypass,
            EvasionClass::E10CapabilityGap,
            EvasionClass::E11PrivilegedPrefix,
        ] {
            assert_eq!(
                super::parse_evasion_class(class.as_str()),
                Some(class),
                "{} has no parser entry",
                class.as_str()
            );
            assert!(
                !class.construct().is_empty() && !class.prescription().is_empty(),
                "{} must carry an agent-facing construct and prescription",
                class.as_str()
            );
        }
    }

    use super::{
        CURRENT_ACCOUNTING_POLICY_VERSION, CURRENT_PRODUCER_VERSION, DetailedOperationAttribution,
        Ledger, LedgerRecord, OperationAttribution, PriceTable, ProjectOperationRoute, StatsQuery,
        operation_identity,
    };
    use crate::operation::ReplacementCapability;

    fn insert_family_row(
        ledger: &Ledger,
        timestamp: i64,
        command: &str,
        delivered: u64,
        route: Option<&str>,
        operation_kind: Option<&str>,
    ) {
        ledger
            .connection
            .execute(
                "INSERT INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                    saved_tokens, savings_pct, exec_time_ms, project_path, channel,
                    measurement, route, operation_kind, producer_version,
                    accounting_policy_version, accounting_stage
                 ) VALUES (datetime(?1, 'unixepoch'), '', ?2, ?3, ?3, 0, 0, 0, '',
                           'hook_cli', 'estimated', ?4, ?5, 'test', ?6, 'internal_transport')",
                params![
                    timestamp,
                    command,
                    delivered,
                    route,
                    operation_kind,
                    CURRENT_ACCOUNTING_POLICY_VERSION
                ],
            )
            .expect("family fixture row");
    }

    #[test]
    fn acceptance_gate_stats_cutoff_is_inclusive_and_shared_by_snapshot_sections() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let cutoff = 2_000_000_000;
        insert_family_row(&ledger, cutoff - 1, "rtk raw rg old-value", 90, None, None);
        insert_family_row(&ledger, cutoff, "rtk raw rg boundary-value", 10, None, None);
        for (trace_id, created_at_seconds) in [("old", cutoff - 1), ("boundary", cutoff)] {
            ledger
                .connection
                .execute(
                    "INSERT INTO usage_records (
                        trace_id, created_at_ms, turns, retries, latency_ms, outcome,
                        policy_version, project_path
                     ) VALUES (?1, ?2 * 1000, 1, 0, 0, 'accepted', 'test', '')",
                    params![trace_id, created_at_seconds],
                )
                .expect("provider usage fixture row");
        }

        let snapshot = ledger
            .stats_snapshot(StatsQuery {
                project_path: None,
                since_unix_seconds: Some(cutoff),
                include_legacy_versions: true,
                economics_project_path: None,
            })
            .expect("windowed snapshot");

        assert_eq!(snapshot.efficiency.operations, 1);
        assert_eq!(snapshot.bypass.lifetime.operations, 1);
        assert_eq!(snapshot.provider_usage.tasks, 1);
        assert_eq!(snapshot.by_family.len(), 1);
        assert_eq!(snapshot.by_family[0].delivered_tokens_estimated, 10);
    }

    #[test]
    fn acceptance_gate_family_summary_prefers_typed_route_and_classifies_legacy_rows() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        insert_family_row(
            &ledger,
            2_000_000_000,
            "rtk raw rg legacy-pattern",
            11,
            None,
            None,
        );
        insert_family_row(
            &ledger,
            2_000_000_001,
            "rtk raw rg typed-route-must-win",
            7,
            Some("optimized"),
            Some("search"),
        );

        let families = ledger
            .stats_snapshot(StatsQuery::default())
            .expect("snapshot")
            .by_family;

        assert!(families.iter().any(|family| {
            family.family == "rg"
                && family.route == OperationRoute::Bypassed
                && family.operations == 1
        }));
        assert!(families.iter().any(|family| {
            family.family == "search"
                && family.route == OperationRoute::Optimized
                && family.operations == 1
        }));
    }

    #[test]
    fn acceptance_gate_stored_capability_reconciles_family_and_tool_views() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        insert_family_row(
            &ledger,
            2_000_000_000,
            "rtk raw other",
            11,
            Some("bypassed"),
            Some("other"),
        );
        ledger
            .connection
            .execute(
                "UPDATE commands
                    SET replacement_capability = 'unavailable'
                  WHERE rtk_cmd = 'rtk raw other'",
                [],
            )
            .expect("persist capability evidence");
        let collection = ledger
            .stats_collection(StatsQuery::default())
            .expect("stats collection");
        let family = collection
            .snapshot
            .by_family
            .iter()
            .find(|family| family.family == "other")
            .expect("family");
        let tool = collection
            .snapshot
            .bypass
            .by_tool
            .iter()
            .find(|tool| tool.tool == "other")
            .expect("bypass tool");
        assert_eq!(
            family.replacement_capability,
            ReplacementCapability::Unavailable
        );
        assert_eq!(
            tool.replacement_capability,
            ReplacementCapability::Unavailable
        );
    }

    #[test]
    fn acceptance_gate_family_summary_redacts_recorded_payloads() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let sensitive = "secret=value /private/customer/query";
        insert_family_row(
            &ledger,
            2_000_000_000,
            &format!("rtk raw rg {sensitive}"),
            5,
            None,
            None,
        );

        let families = ledger
            .stats_snapshot(StatsQuery::default())
            .expect("snapshot")
            .by_family;
        let encoded = serde_json::to_string(&families).expect("family JSON");

        assert!(!encoded.contains("secret=value"));
        assert!(!encoded.contains("/private/customer/query"));
        assert_eq!(families[0].family, "rg");
    }

    #[test]
    fn acceptance_gate_family_summary_groups_and_orders_stably() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        insert_family_row(&ledger, 2_000_000_000, "rtk raw rg one", 10, None, None);
        insert_family_row(&ledger, 2_000_000_001, "rtk raw rg two", 20, None, None);
        insert_family_row(&ledger, 2_000_000_002, "rtk raw cat file", 40, None, None);

        let families = ledger
            .stats_snapshot(StatsQuery::default())
            .expect("snapshot")
            .by_family;

        assert_eq!(families.len(), 2);
        assert_eq!(
            (families[0].family.as_str(), families[0].operations),
            ("cat", 1)
        );
        assert_eq!(
            (families[1].family.as_str(), families[1].operations),
            ("rg", 2)
        );
        assert_eq!(families[1].delivered_tokens_estimated, 30);
        assert_eq!(
            families[1].replacement_capability,
            ReplacementCapability::Unknown,
            "historical rows without evidence must remain unknown"
        );
    }

    #[test]
    fn acceptance_gate_seven_day_legacy_raw_families_report_route_capability() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let now = 2_000_000_000;
        let cutoff = now - 7 * 24 * 60 * 60;
        for (offset, family) in ["bun", "git", "ssh", "gh", "cargo"].into_iter().enumerate() {
            insert_family_row(
                &ledger,
                cutoff + i64::try_from(offset).expect("small fixture offset"),
                &format!("rtk raw {family} sensitive-argument"),
                10,
                None,
                None,
            );
        }
        insert_family_row(
            &ledger,
            now,
            "rtk raw unknown-tool sensitive-argument",
            10,
            None,
            None,
        );
        insert_family_row(
            &ledger,
            cutoff - 1,
            "rtk raw terraform plan stale",
            10,
            None,
            None,
        );

        ledger
            .connection
            .execute(
                "UPDATE commands
                    SET replacement_capability = 'available'
                  WHERE rtk_cmd GLOB 'rtk raw bun *'
                     OR rtk_cmd GLOB 'rtk raw git *'
                     OR rtk_cmd GLOB 'rtk raw ssh *'
                     OR rtk_cmd GLOB 'rtk raw gh *'
                     OR rtk_cmd GLOB 'rtk raw cargo *'",
                [],
            )
            .expect("persist canonical registry evidence");
        let collection = ledger
            .stats_collection(StatsQuery {
                project_path: None,
                since_unix_seconds: Some(cutoff),
                include_legacy_versions: true,
                economics_project_path: None,
            })
            .expect("seven-day snapshot");
        let families = collection.snapshot.by_family;

        for family in ["bun", "git", "ssh", "gh", "cargo"] {
            let summary = families
                .iter()
                .find(|summary| summary.family == family)
                .expect("dedicated legacy family");
            assert_eq!(
                summary.replacement_capability,
                ReplacementCapability::Available,
                "{family}"
            );
        }
        assert!(families.iter().any(|summary| {
            summary.family == "unknown-tool"
                && summary.replacement_capability == ReplacementCapability::Unknown
        }));
        assert!(!families.iter().any(|summary| summary.family == "terraform"));
        let encoded = serde_json::to_string(&families).expect("family JSON");
        assert!(!encoded.contains("sensitive-argument"));
    }

    #[test]
    fn acceptance_gate_operation_attribution_migrates_without_sensitive_payloads() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("ledger.sqlite");
        let legacy = Connection::open(&path).expect("legacy database");
        legacy
            .execute_batch(
                "CREATE TABLE commands (
                    id INTEGER PRIMARY KEY, timestamp TEXT NOT NULL, original_cmd TEXT NOT NULL,
                    rtk_cmd TEXT NOT NULL, input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL, saved_tokens INTEGER NOT NULL,
                    savings_pct REAL NOT NULL, exec_time_ms INTEGER DEFAULT 0,
                    project_path TEXT DEFAULT '', agent TEXT, session_id TEXT,
                    channel TEXT NOT NULL DEFAULT 'hook_cli',
                    measurement TEXT NOT NULL DEFAULT 'estimated', route TEXT
                 );",
            )
            .expect("legacy schema");
        drop(legacy);

        let ledger = Ledger::open(&path).expect("migrated ledger");
        let detail = AccountingAttribution {
            operation: AccountingOperationKind::Search,
            mode: AccountingOperationMode::SearchExact,
            stage: AccountingStage::FinalDelivery,
            requested_mode: Some(AccountingOperationMode::SearchAuto),
            effective_mode: Some(AccountingOperationMode::SearchExact),
            search_strategy: Some(AccountingSearchStrategy::ForkRgaiBuiltin),
            search_fallback_code: Some(SearchFallbackCode::SemanticIndexUnavailable),
            include_content: Some(false),
            limit: Some(7),
            path_scope_count: Some(1),
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: None,
            evasion: None,
        };
        ledger
            .record_operation_attributed_with_detail(
                "hzr search <query omitted>",
                "hzr search",
                12,
                8,
                2,
                DetailedOperationAttribution {
                    attribution: OperationAttribution {
                        project_path: "/work",
                        agent: Some("mcp"),
                        session_id: Some("session"),
                        channel: OperationChannel::Mcp,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Optimized,
                    },
                    detail: Some(&detail),
                    evasion: None,
                    host_grant_applied: false,
                },
            )
            .expect("attributed operation");

        let persisted: (
            String,
            String,
            String,
            String,
            String,
            String,
            String,
            bool,
            u64,
            u64,
        ) = ledger
            .connection
            .query_row(
                "SELECT operation_kind, operation_mode, accounting_stage, requested_mode,
                        effective_mode, search_strategy, search_fallback_code,
                        search_include_content, result_limit, path_scope_count FROM commands",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                        row.get(9)?,
                    ))
                },
            )
            .expect("persisted dimensions");
        assert_eq!(
            persisted,
            (
                "search".into(),
                "search_exact".into(),
                "final_delivery".into(),
                "search_auto".into(),
                "search_exact".into(),
                "fork_rgai_builtin".into(),
                "semantic_index_unavailable".into(),
                false,
                7,
                1,
            )
        );
        let versions: (String, String) = ledger
            .connection
            .query_row(
                "SELECT producer_version, accounting_policy_version FROM commands",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("accounting versions");
        assert_eq!(versions.0, CURRENT_PRODUCER_VERSION);
        assert_eq!(versions.1, CURRENT_ACCOUNTING_POLICY_VERSION);
        let summary = ledger.efficiency_summary().expect("efficiency summary");
        assert_eq!(summary.by_mode.len(), 1);
        assert_eq!(
            summary.by_mode[0].mode,
            AccountingOperationMode::SearchExact
        );
        assert_eq!(summary.by_mode[0].delivered_tokens_estimated, 8);
    }

    #[test]
    fn acceptance_gate_existing_payloads_are_scrubbed_without_losing_aggregates() {
        for sentinel in [
            "secret=value",
            "/private/customer/file.rs",
            "SELECT * FROM customer_secrets",
            "python3 -c 'print(credential)'",
            "<<HEREDOC private-body HEREDOC",
        ] {
            let directory = tempdir().expect("temporary directory");
            let path = directory.path().join("ledger.sqlite");
            drop(Ledger::open(&path).expect("initial ledger"));
            let connection = Connection::open(&path).expect("fixture connection");
            connection
                .execute(
                    "INSERT INTO commands (
                        timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                        saved_tokens, savings_pct, exec_time_ms, project_path, session_id
                     ) VALUES (datetime('now'), ?1, ?2, 100, 25, 75, 75, 3, ?3, ?4)",
                    params![
                        format!("run {sentinel}"),
                        format!("rtk raw python3 {sentinel}"),
                        format!("/workspace/{sentinel}"),
                        sentinel,
                    ],
                )
                .expect("legacy command");
            connection
                .execute(
                    "INSERT INTO parse_failures (
                        timestamp, raw_command, error_message, fallback_succeeded
                     ) VALUES (datetime('now'), ?1, ?1, 0)",
                    [sentinel],
                )
                .expect("legacy parse failure");
            drop(connection);

            let ledger = Ledger::open(&path).expect("scrubbed ledger");
            let serialized: String = ledger
                .connection
                .query_row(
                    "SELECT original_cmd || rtk_cmd || project_path ||
                            COALESCE(session_id, '') || COALESCE(command_hash, '')
                       FROM commands",
                    [],
                    |row| row.get(0),
                )
                .expect("scrubbed command");
            let parse_payload: String = ledger
                .connection
                .query_row(
                    "SELECT raw_command || error_message || COALESCE(command_hash, '') ||
                            COALESCE(error_hash, '') FROM parse_failures",
                    [],
                    |row| row.get(0),
                )
                .expect("scrubbed failure");
            assert!(!serialized.contains(sentinel), "command leaked {sentinel}");
            assert!(!parse_payload.contains(sentinel), "error leaked {sentinel}");
            assert!(serialized.contains("sha256:"));
            let compatibility = ledger
                .efficiency_summary_scoped(None, None, true)
                .expect("compatibility aggregates");
            // Privacy migration preserves history, but cannot invent its accounting stage.
            assert_eq!(compatibility.operations, 0);
            assert_eq!(compatibility.baseline_tokens_estimated, 0);
            assert_eq!(compatibility.delivered_tokens_estimated, 0);
            assert_eq!(compatibility.stage_excluded_operations, 1);
            assert_eq!(compatibility.stage_excluded_delivered_tokens_estimated, 25);
            let delivery = ledger
                .delivery_summary(
                    StatsQuery {
                        include_legacy_versions: true,
                        ..StatsQuery::default()
                    },
                    None,
                )
                .expect("historical stage evidence");
            assert_eq!(delivery.legacy_unknown_stage_operations, 1);
            assert_eq!(delivery.tokens_estimated, None);
            let current = ledger.efficiency_summary().expect("current aggregates");
            assert_eq!(current.operations, 0);
            assert_eq!(current.excluded_legacy_operations, 1);
        }
    }

    #[test]
    fn typed_exec_keeps_safe_executable_family_without_retaining_arguments() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let detail = AccountingAttribution {
            operation: AccountingOperationKind::Exec,
            mode: AccountingOperationMode::ExecRun,
            stage: AccountingStage::FinalDelivery,
            requested_mode: None,
            effective_mode: None,
            search_strategy: None,
            search_fallback_code: None,
            include_content: None,
            limit: None,
            path_scope_count: None,
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: None,
            evasion: None,
        };
        ledger
            .record_operation_attributed_with_detail(
                "git log --author=private-person",
                "rtk git log --author=private-person",
                100,
                20,
                1,
                DetailedOperationAttribution {
                    attribution: OperationAttribution {
                        project_path: "/work",
                        agent: Some("test"),
                        session_id: Some("session"),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Optimized,
                    },
                    detail: Some(&detail),
                    evasion: None,
                    host_grant_applied: false,
                },
            )
            .expect("record typed exec");
        let (family, command, kind): (String, String, String) = ledger
            .connection
            .query_row(
                "SELECT operation_family, rtk_cmd, operation_kind FROM commands",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("record");
        assert_eq!(family, "git");
        assert_eq!(kind, "exec");
        assert!(!command.contains("private-person"));
    }

    #[test]
    fn acceptance_gate_read_pipeline_splits_selection_from_transform() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let detail = AccountingAttribution {
            operation: AccountingOperationKind::Read,
            mode: AccountingOperationMode::ReadRange,
            stage: AccountingStage::InternalTransport,
            requested_mode: Some(AccountingOperationMode::ReadRange),
            effective_mode: Some(AccountingOperationMode::ReadRange),
            search_strategy: None,
            search_fallback_code: None,
            include_content: None,
            limit: None,
            path_scope_count: Some(1),
            filter_level: None,
            from_line: Some(10),
            to_line: Some(30),
            source_bytes: Some(4_000),
            evasion: None,
        };
        ledger
            .record_operation_attributed_with_detail(
                "read private.rs --from 10 --to 30",
                "rtk read",
                200,
                100,
                2,
                DetailedOperationAttribution {
                    attribution: OperationAttribution {
                        project_path: "/work",
                        agent: Some("test"),
                        session_id: Some("session"),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Optimized,
                    },
                    detail: Some(&detail),
                    evasion: None,
                    host_grant_applied: false,
                },
            )
            .expect("read operation");

        let pipeline = ledger
            .efficiency_summary()
            .expect("efficiency")
            .read_pipeline;
        assert_eq!(pipeline.operations, 1);
        assert_eq!(pipeline.source_tokens_estimated, 1_000);
        assert_eq!(pipeline.selected_tokens_estimated, 200);
        assert_eq!(pipeline.delivered_tokens_estimated, 100);
        assert_eq!(pipeline.selection_avoided_tokens_estimated, 800);
        assert_eq!(pipeline.selection_overhead_tokens_estimated, 0);
        assert_eq!(pipeline.transform_avoided_tokens_estimated, 100);
        assert_eq!(pipeline.transform_overhead_tokens_estimated, 0);
    }

    #[test]
    fn acceptance_gate_mcp_read_delivery_is_visible_but_not_double_counted() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let internal = AccountingAttribution {
            operation: AccountingOperationKind::Read,
            mode: AccountingOperationMode::ReadFiltered,
            stage: AccountingStage::InternalTransport,
            requested_mode: Some(AccountingOperationMode::ReadFull),
            effective_mode: Some(AccountingOperationMode::ReadFiltered),
            search_strategy: None,
            search_fallback_code: None,
            include_content: None,
            limit: None,
            path_scope_count: None,
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: None,
            evasion: None,
        };
        let final_delivery = AccountingAttribution {
            stage: AccountingStage::StandaloneDelivery,
            ..internal
        };
        for (baseline, delivered, detail) in [(100, 20, &internal), (30, 30, &final_delivery)] {
            ledger
                .record_operation_attributed_with_detail(
                    "hzr read",
                    "hzr read",
                    baseline,
                    delivered,
                    1,
                    DetailedOperationAttribution {
                        attribution: OperationAttribution {
                            project_path: "/work",
                            agent: Some("cli"),
                            session_id: Some("session"),
                            channel: OperationChannel::Mcp,
                            measurement: OperationMeasurement::Estimated,
                            route: OperationRoute::Optimized,
                        },
                        detail: Some(detail),
                        evasion: None,
                        host_grant_applied: false,
                    },
                )
                .expect("record stage");
        }
        let control_plane = AccountingAttribution {
            operation: AccountingOperationKind::Doctor,
            mode: AccountingOperationMode::DoctorCheck,
            stage: AccountingStage::ControlPlane,
            requested_mode: None,
            effective_mode: Some(AccountingOperationMode::DoctorCheck),
            search_strategy: None,
            search_fallback_code: None,
            include_content: None,
            limit: None,
            path_scope_count: None,
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: None,
            evasion: None,
        };
        ledger
            .record_operation_attributed_with_detail(
                "hzr doctor",
                "hzr doctor",
                10,
                10,
                1,
                DetailedOperationAttribution {
                    attribution: OperationAttribution {
                        project_path: "/work",
                        agent: Some("cli"),
                        session_id: Some("session"),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Optimized,
                    },
                    detail: Some(&control_plane),
                    evasion: None,
                    host_grant_applied: false,
                },
            )
            .expect("record control plane stage");

        let summary = ledger.efficiency_summary().expect("efficiency summary");
        assert_eq!(summary.operations, 1);
        assert_eq!(summary.baseline_tokens_estimated, 100);
        assert_eq!(summary.delivered_tokens_estimated, 20);
        assert_eq!(summary.total_observed_operations, 1);
        assert_eq!(summary.by_channel.get("mcp"), Some(&1));
        assert_eq!(summary.by_mode.len(), 3);
        assert!(
            summary
                .by_mode
                .iter()
                .any(|mode| mode.stage == AccountingStage::StandaloneDelivery
                    && mode.operations == 1)
        );
        let bypass = ledger.bypass_summary().expect("bypass summary");
        assert_eq!(bypass.lifetime.operations, 0);
        assert_eq!(bypass.lifetime.total_operations, 1);
        assert_eq!(bypass.lifetime.total_delivered_tokens_estimated, 20);
        let project = ledger.project_activity("/work").expect("project activity");
        assert_eq!(project.operations, 1);
        assert_eq!(project.recent_operations.len(), 1);
        assert_eq!(project.delivered_tokens_estimated, 20);

        // The delivery and control-plane rows are excluded from the ratio, not from existence.
        // Counting them is what lets the two panels be reconciled instead of merely disagreeing.
        assert_eq!(summary.stage_excluded_operations, 2);
        assert_eq!(summary.stage_excluded_delivered_tokens_estimated, 40);
        assert_eq!(project.explicit_delivery.tokens_estimated, Some(30));
        let stats = ledger
            .stats_snapshot(StatsQuery::default())
            .expect("stats snapshot");
        assert_eq!(stats.efficiency.baseline_tokens_estimated, 100);
        assert_eq!(stats.efficiency.delivered_tokens_estimated, 20);
        assert_eq!(stats.explicit_delivery.operations, 1);
        assert_eq!(stats.explicit_delivery.tokens_estimated, Some(30));
        assert!(!stats.explicit_delivery.complete);
        let session = ledger
            .session_efficiency_summary("session")
            .expect("session");
        assert_eq!(session.baseline_tokens_estimated, 100);
        assert_eq!(session.delivered_tokens_estimated, 20);
        assert_eq!(session.explicit_delivery.tokens_estimated, Some(30));
        let fleet = Ledger::fleet_stats_read_only(
            &directory.path().join("ledger.sqlite"),
            super::FleetStatsQuery {
                since_unix_seconds: 0,
                until_unix_seconds: 4_000_000_000,
                project_id: None,
                include_legacy_versions: false,
            },
        )
        .expect("fleet");
        assert_eq!(fleet.totals.baseline_tokens_estimated, 100);
        assert_eq!(fleet.totals.delivered_tokens_estimated, 20);
        assert_eq!(fleet.totals.explicit_delivery_tokens_estimated, 30);
        assert!(!fleet.economic_claim_ready);
    }

    /// The re-run tax must be bounded, de-duplicated, and blind to unfiltered repeats.
    ///
    /// Three properties, each closing a way the number could lie: a repeat far later in the
    /// session is ordinary work and must not be attributed to filtering; a command filtered twice
    /// must not count one repeat twice; and a repeat of a command that was never filtered is not
    /// a cost of filtering at all.
    #[test]
    fn acceptance_gate_rerun_tax_is_bounded_deduplicated_and_filter_scoped() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let record = |command: &str, baseline: u64, delivered: u64| {
            ledger
                .record_operation_attributed(
                    command,
                    command,
                    baseline,
                    delivered,
                    1,
                    OperationAttribution {
                        project_path: "/work",
                        agent: Some("cli"),
                        session_id: Some("rerun-session"),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Optimized,
                    },
                )
                .expect("record operation");
        };

        // A filtered run, then the same command again inside the window: one taxed repeat.
        record("rtk read a", 100, 20);
        record("rtk read a", 100, 20);
        let summary = ledger
            .efficiency_summary_for_project("/work")
            .expect("summary");
        assert_eq!(summary.filter_induced_rerun_operations, 1);
        assert_eq!(summary.filter_induced_rerun_tokens_estimated, 20);

        // A command that was never filtered contributes nothing, however often it repeats.
        for _ in 0..3 {
            record("rtk write b", 40, 40);
        }
        let summary = ledger
            .efficiency_summary_for_project("/work")
            .expect("summary");
        assert_eq!(
            summary.filter_induced_rerun_operations, 1,
            "a repeat of an unfiltered command is not a cost of filtering"
        );

        // Push the next repeat of `rtk read a` past the detection window with unrelated work.
        for index in 0..super::RERUN_DETECTION_WINDOW_OPERATIONS {
            record(&format!("rtk read filler{index}"), 30, 30);
        }
        record("rtk read a", 100, 20);
        let summary = ledger
            .efficiency_summary_for_project("/work")
            .expect("summary");
        assert_eq!(
            summary.filter_induced_rerun_operations, 1,
            "a repeat beyond the window is ordinary work, not a reaction to a filter"
        );
    }

    /// Nothing may vanish between the ledger and the report.
    ///
    /// The three counters partition every row in scope: measured stages under the current policy,
    /// stages the ratio deliberately drops, and rows written by an earlier policy. If a future
    /// predicate narrows one of them without widening another, some rows would belong to no
    /// counter and `hzr stats` would once again under-report without saying so.
    #[test]
    fn acceptance_gate_every_recorded_row_belongs_to_exactly_one_counter() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("ledger.sqlite");
        let ledger = Ledger::open(&path).expect("ledger");
        let delivery = AccountingAttribution {
            operation: AccountingOperationKind::Search,
            mode: AccountingOperationMode::SearchExact,
            stage: AccountingStage::FinalDelivery,
            requested_mode: None,
            effective_mode: Some(AccountingOperationMode::SearchExact),
            search_strategy: None,
            search_fallback_code: None,
            include_content: Some(false),
            limit: Some(10),
            path_scope_count: Some(1),
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: None,
            evasion: None,
        };
        let measured = AccountingAttribution {
            stage: AccountingStage::InternalTransport,
            ..delivery
        };
        for detail in [&measured, &delivery] {
            ledger
                .record_operation_attributed_with_detail(
                    "hzr search",
                    "hzr search",
                    100,
                    20,
                    1,
                    DetailedOperationAttribution {
                        attribution: OperationAttribution {
                            project_path: "/work",
                            agent: Some("cli"),
                            session_id: Some("session"),
                            channel: OperationChannel::HookCli,
                            measurement: OperationMeasurement::Estimated,
                            route: OperationRoute::Optimized,
                        },
                        detail: Some(detail),
                        evasion: None,
                        host_grant_applied: false,
                    },
                )
                .expect("record row");
        }
        // Two rows from an earlier producer, one of them at an excluded stage — the combination
        // that previously belonged to no counter at all.
        for stage in ["internal_transport", "final_delivery"] {
            ledger
                .connection
                .execute(
                    "INSERT INTO commands (
                        timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                        saved_tokens, savings_pct, project_path, project_scope_hashes,
                        channel, measurement, route, accounting_stage,
                        accounting_policy_version
                     ) VALUES (datetime('now'), 'legacy', 'rtk legacy', 50, 10, 40, 80.0,
                               '[redacted]', ?1, 'hook_cli', 'estimated', 'optimized', ?2,
                               'privacy_typed_v0')",
                    params![crate::privacy_identity_hash("project", "/work"), stage],
                )
                .expect("legacy row");
        }

        let summary = ledger
            .efficiency_summary_for_project("/work")
            .expect("project summary");
        let recorded: u64 = ledger
            .connection
            .query_row("SELECT COUNT(*) FROM commands", [], |row| row.get(0))
            .expect("row count");

        assert_eq!(recorded, 4);
        assert_eq!(summary.total_observed_operations, 1);
        assert_eq!(summary.stage_excluded_operations, 1);
        assert_eq!(summary.excluded_legacy_operations, 2);
        assert_eq!(
            summary.total_observed_operations
                + summary.stage_excluded_operations
                + summary.excluded_legacy_operations,
            recorded,
            "every recorded row must be accounted for by exactly one counter"
        );
    }

    #[test]
    fn acceptance_gate_fork_v1_rows_cannot_collapse_44_189_saved_tokens_to_zero() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        ledger
            .connection
            .execute_batch(
                "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM seq WHERE n < 64)
                 INSERT INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens, saved_tokens,
                    savings_pct, source_bytes, channel, measurement, route, operation_kind,
                    operation_mode, accounting_stage, producer_version, accounting_policy_version
                 )
                 SELECT datetime('now'), '[redacted]', 'rtk read',
                        CASE WHEN n = 1 THEN 27272 ELSE 2 END, 1,
                        CASE WHEN n = 1 THEN 27271 ELSE 1 END, 50.0,
                        CASE WHEN n = 1 THEN 109088 ELSE 8 END,
                        'hook_cli', 'estimated', 'optimized', 'read', 'read_smart',
                        'internal_transport', 'rtk/0.44.1-fork.1', 'privacy_typed_v1'
                   FROM seq;
                 WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM seq WHERE n < 371)
                 INSERT INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens, saved_tokens,
                    savings_pct, channel, measurement, route, operation_kind, operation_mode,
                    accounting_stage, producer_version, accounting_policy_version
                 )
                 SELECT datetime('now'), '[redacted]', 'rtk cargo',
                        CASE WHEN n = 1 THEN 16486 ELSE 2 END, 1,
                        CASE WHEN n = 1 THEN 16485 ELSE 1 END, 50.0,
                        'hook_cli', 'estimated', 'optimized', 'exec', 'exec_filtered',
                        'internal_transport', 'rtk/0.44.1-fork.1', 'privacy_typed_v1'
                   FROM seq;",
            )
            .expect("production-shaped fork rows");

        let summary = ledger.efficiency_summary().expect("efficiency summary");
        assert_eq!(summary.operations, 435);
        assert_eq!(summary.net_avoided_tokens_estimated, 44_189);
        assert_eq!(summary.read_pipeline.operations, 64);
        assert_eq!(
            summary.read_pipeline.transform_avoided_tokens_estimated,
            27_334
        );
        assert_eq!(summary.excluded_legacy_operations, 0);
    }

    #[test]
    fn test_accounting_dimensions_are_migrated_and_reported_without_faking_zero_output() {
        let directory = tempdir().expect("temp directory");
        let path = directory.path().join("usage.sqlite");
        let legacy = Connection::open(&path).expect("legacy database");
        legacy
            .execute_batch(
                "CREATE TABLE commands (
                    id INTEGER PRIMARY KEY,
                    timestamp TEXT NOT NULL,
                    original_cmd TEXT NOT NULL,
                    rtk_cmd TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    saved_tokens INTEGER NOT NULL,
                    savings_pct REAL NOT NULL,
                    exec_time_ms INTEGER DEFAULT 0,
                    project_path TEXT DEFAULT '',
                    agent TEXT,
                    session_id TEXT
                 );
                 INSERT INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                    saved_tokens, savings_pct, exec_time_ms, project_path
                 ) VALUES ('2026-08-05', 'cat old', 'rtk read old', 100, 20, 80, 80, 1, '/work');",
            )
            .expect("legacy schema");
        drop(legacy);

        let ledger = Ledger::open(&path).expect("ledger migration");
        ledger
            .record_operation_attributed(
                "native Read",
                "native Read",
                40,
                40,
                2,
                OperationAttribution {
                    project_path: "/work",
                    agent: Some("claude"),
                    session_id: Some("session"),
                    channel: OperationChannel::NativeHost,
                    measurement: OperationMeasurement::Estimated,
                    route: OperationRoute::NativeUnaccounted,
                },
            )
            .expect("native observation");
        ledger
            .record_operation_attributed(
                "npx package",
                "rtk proxy npx package",
                0,
                0,
                3,
                OperationAttribution {
                    project_path: "/work",
                    agent: None,
                    session_id: None,
                    channel: OperationChannel::HookCli,
                    measurement: OperationMeasurement::Unmeasured,
                    route: OperationRoute::Bypassed,
                },
            )
            .expect("unmeasured bypass");

        let summary = ledger.efficiency_summary().expect("efficiency summary");
        assert_eq!(
            summary.operations, 0,
            "legacy rows leave the current-policy ratio"
        );
        assert_eq!(summary.native_unaccounted_operations, 1);
        assert_eq!(summary.unmeasured_bypass_operations, 1);
        assert_eq!(summary.accounted_operations, 1);
        assert_eq!(summary.total_observed_operations, 2);
        assert_eq!(summary.by_channel.get("hook_cli"), Some(&1));
        assert_eq!(summary.by_channel.get("native_host"), Some(&1));
        assert_eq!(summary.excluded_legacy_operations, 1);
    }

    #[test]
    fn test_unobserved_write_counterfactual_is_neutral_in_summary() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("usage.sqlite")).expect("ledger");
        ledger
            .record_operation("write patch file", "rtk write", 1_000, 10, 1, "/work")
            .expect("write operation");

        let summary = ledger
            .efficiency_summary_for_project("/work")
            .expect("efficiency summary");
        assert_eq!(summary.baseline_tokens_estimated, 10);
        assert_eq!(summary.delivered_tokens_estimated, 10);
        assert_eq!(summary.gross_avoided_tokens_estimated, 0);
        assert_eq!(summary.regression_tokens_estimated, 0);
        assert_eq!(summary.net_avoided_tokens_estimated, 0);
        assert_eq!(summary.by_command.len(), 1);
        assert_eq!(summary.by_command[0].baseline_tokens_estimated, 10);
        assert_eq!(summary.by_command[0].net_avoided_tokens_estimated, 0);
    }

    #[test]
    fn public_stats_key_coalesces_private_commands_and_compatible_versions() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("usage.sqlite")).expect("ledger");
        let detail = AccountingAttribution {
            operation: AccountingOperationKind::Search,
            mode: AccountingOperationMode::SearchAuto,
            stage: AccountingStage::InternalTransport,
            requested_mode: Some(AccountingOperationMode::SearchAuto),
            effective_mode: Some(AccountingOperationMode::SearchAuto),
            search_strategy: Some(AccountingSearchStrategy::ForkRgaiAdaptive),
            search_fallback_code: None,
            include_content: None,
            limit: None,
            path_scope_count: None,
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: None,
            evasion: None,
        };
        for (command, input, output, execution_ms) in
            [("private-a", 100, 20, 10), ("private-b", 50, 10, 30)]
        {
            ledger
                .record_operation_attributed_with_detail(
                    command,
                    "rtk search",
                    input,
                    output,
                    execution_ms,
                    DetailedOperationAttribution {
                        attribution: OperationAttribution {
                            project_path: "/work",
                            agent: Some("test"),
                            session_id: None,
                            channel: OperationChannel::HookCli,
                            measurement: OperationMeasurement::Estimated,
                            route: OperationRoute::Optimized,
                        },
                        detail: Some(&detail),
                        evasion: None,
                        host_grant_applied: false,
                    },
                )
                .expect("search operation");
        }
        ledger
            .connection
            .execute(
                "UPDATE commands
                    SET rtk_cmd = CASE id WHEN 1 THEN 'rtk search private-a'
                                             ELSE 'rtk search private-b' END,
                        accounting_policy_version = CASE id WHEN 1 THEN ?1 ELSE ?2 END",
                params![
                    CURRENT_ACCOUNTING_POLICY_VERSION,
                    super::LEGACY_ACCOUNTING_POLICY_VERSION_V1
                ],
            )
            .expect("distinct private compatibility fixtures");

        let summary = ledger.efficiency_summary().expect("efficiency summary");
        assert_eq!(summary.by_command.len(), 1);
        assert_eq!(summary.operations, 2);
        assert_eq!(summary.baseline_tokens_estimated, 150);
        assert_eq!(summary.delivered_tokens_estimated, 30);
        assert_eq!(summary.gross_avoided_tokens_estimated, 120);
        assert_eq!(summary.regression_tokens_estimated, 0);
        assert_eq!(summary.net_avoided_tokens_estimated, 120);
        let aggregate = &summary.by_command[0];
        assert_eq!(aggregate.executions, 2);
        assert_eq!(aggregate.baseline_tokens_estimated, 150);
        assert_eq!(aggregate.delivered_tokens_estimated, 30);
        assert_eq!(aggregate.gross_avoided_tokens_estimated, 120);
        assert_eq!(aggregate.regression_tokens_estimated, 0);
        assert_eq!(aggregate.net_avoided_tokens_estimated, 120);
        assert_eq!(aggregate.avg_time_ms, 20);
        assert_eq!(
            aggregate.key.operation,
            Some(AccountingOperationKind::Search)
        );
        assert_eq!(
            aggregate.key.mode,
            Some(AccountingOperationMode::SearchAuto)
        );
    }

    #[test]
    fn typed_bypass_route_is_neutral_even_when_command_text_looks_optimized() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("usage.sqlite")).expect("ledger");
        let detail = AccountingAttribution {
            operation: AccountingOperationKind::Search,
            mode: AccountingOperationMode::SearchExact,
            stage: AccountingStage::InternalTransport,
            requested_mode: Some(AccountingOperationMode::SearchExact),
            effective_mode: Some(AccountingOperationMode::SearchExact),
            search_strategy: Some(AccountingSearchStrategy::ForkRgaiRipgrep),
            search_fallback_code: None,
            include_content: None,
            limit: None,
            path_scope_count: None,
            filter_level: None,
            from_line: None,
            to_line: None,
            source_bytes: None,
            evasion: None,
        };
        ledger
            .record_operation_attributed_with_detail(
                "private search",
                "rtk raw search",
                100,
                20,
                5,
                DetailedOperationAttribution {
                    attribution: OperationAttribution {
                        project_path: "/work",
                        agent: Some("test"),
                        session_id: None,
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Bypassed,
                    },
                    detail: Some(&detail),
                    evasion: None,
                    host_grant_applied: false,
                },
            )
            .expect("bypassed search");
        ledger
            .connection
            .execute("UPDATE commands SET rtk_cmd = 'rtk search'", [])
            .expect("contradictory legacy text fixture");

        let summary = ledger.efficiency_summary().expect("efficiency summary");
        assert_eq!(summary.baseline_tokens_estimated, 20);
        assert_eq!(summary.delivered_tokens_estimated, 20);
        assert_eq!(summary.gross_avoided_tokens_estimated, 0);
        assert_eq!(summary.net_avoided_tokens_estimated, 0);
        assert_eq!(summary.by_command[0].key.route, OperationRoute::Bypassed);
        assert_eq!(summary.by_command[0].net_avoided_tokens_estimated, 0);
    }

    #[test]
    fn project_activity_separates_current_policy_from_legacy_rows() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("usage.sqlite")).expect("ledger");
        for command in ["cargo test current", "cargo test legacy"] {
            ledger
                .record_operation_attributed(
                    command,
                    "rtk cargo test",
                    100,
                    20,
                    1,
                    OperationAttribution {
                        project_path: "/work/project",
                        agent: Some("test"),
                        session_id: Some("session"),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Optimized,
                    },
                )
                .expect("operation");
        }
        ledger
            .connection
            .execute(
                "UPDATE commands SET accounting_policy_version = ?1 WHERE id = (SELECT MAX(id) FROM commands)",
                ["privacy_typed_v0"],
            )
            .expect("legacy fixture");

        let activity = ledger
            .project_activity("/work/project")
            .expect("current project activity");
        assert_eq!(activity.operations, 1);
        assert_eq!(activity.excluded_legacy_operations, 1);
        assert_eq!(activity.recent_operations.len(), 1);
        assert!(activity.recent_operations.iter().all(|operation| {
            operation.policy_version.as_deref() == Some(CURRENT_ACCOUNTING_POLICY_VERSION)
        }));
    }

    #[test]
    fn test_proxy_ledger_rows_are_classified_as_raw() {
        assert_eq!(
            operation_identity("rtk proxy sed -n 1,20p file"),
            ("sed".into(), ProjectOperationRoute::Raw, None, None)
        );
    }

    /// Regression for the empty-ledger crash: `SUM(...)` over zero rows yields NULL, so
    /// a fresh install — the very first `hzr stats` anyone runs — failed instead of
    /// reporting zeros.
    #[test]
    fn test_summary_on_empty_database_reports_zero_totals_without_error() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("empty.sqlite")).expect("ledger open");
        let summary = ledger
            .summary()
            .expect("an empty ledger must summarize, not error");
        assert_eq!(summary.tasks, 0);
        assert_eq!(summary.accepted, 0, "NULL accepted must read as zero");
        assert_eq!(summary.actual_input_tokens, 0);
        assert_eq!(summary.actual_output_tokens, 0);
        assert_eq!(summary.estimated_input_tokens, 0);
    }

    #[test]
    fn test_read_only_dashboard_summary_does_not_create_a_fresh_ledger() {
        let directory = tempdir().expect("temp directory");
        let path = directory.path().join("absent.sqlite");
        let (usage, efficiency) =
            Ledger::summaries_read_only(&path).expect("absent ledger has zero dashboard totals");

        assert_eq!(usage.tasks, 0);
        assert_eq!(efficiency.operations, 0);
        assert!(
            !path.exists(),
            "a GET-style summary must not create the ledger"
        );
    }

    #[test]
    fn test_project_activity_is_exactly_scoped_and_reports_unscoped_rows() {
        let directory = tempdir().expect("temp directory");
        let path = directory.path().join("usage.sqlite");
        let ledger = Ledger::open(&path).expect("ledger open");
        ledger
            .connection
            .execute_batch(
                "INSERT INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                    saved_tokens, savings_pct, exec_time_ms, project_path
                 ) VALUES
                    ('2026-08-01T10:00:00Z', 'cat a', 'read', 100, 20, 80, 80.0, 5, '/work/a'),
                    ('2026-08-01T10:01:00Z', 'cat b', 'read', 70, 10, 60, 85.7, 7, '/work/b'),
                    ('2026-08-01T10:02:00Z', 'cat x', 'read', 50, 10, 40, 80.0, 3, ''),
                    ('2026-08-01T10:03:00Z', 'sed a', 'rtk proxy sed', 40, 5, 35, 87.5, 4, '/work/a'),
                    ('2026-08-01T10:04:00Z', 'read nested', 'read', 30, 10, 20, 66.7, 2, '/work/a/sub'),
                    ('2026-08-01T10:05:00Z', 'read sibling', 'read', 100, 0, 100, 100.0, 1, '/work/ab');",
            )
            .expect("activity fixture");
        drop(ledger);
        let ledger = Ledger::open(&path).expect("scrubbed ledger");
        ledger
            .connection
            .execute(
                "UPDATE commands SET accounting_policy_version = ?1, accounting_stage = 'internal_transport'",
                [CURRENT_ACCOUNTING_POLICY_VERSION],
            )
            .expect("current-policy producer scope fixture");

        let activity = ledger
            .project_activity("/work/a")
            .expect("project activity");

        assert_eq!(activity.operations, 3);
        assert_eq!(activity.optimized_operations, 2);
        assert_eq!(activity.raw_operations, 1);
        assert_eq!(activity.baseline_tokens_estimated, 135);
        assert_eq!(activity.delivered_tokens_estimated, 35);
        assert_eq!(activity.net_avoided_tokens_estimated, 100);
        assert_eq!(activity.total_execution_ms, 11);
        assert_eq!(activity.unscoped_operations, 1);
        assert_eq!(activity.recent_operations.len(), 3);
        assert_eq!(
            activity.recent_operations[1].route,
            ProjectOperationRoute::Raw
        );
        assert_eq!(activity.recent_operations[1].baseline_tokens_estimated, 5);
        assert_eq!(activity.recent_operations[1].delivered_tokens_estimated, 5);
        assert_eq!(
            activity.recent_operations[1].net_avoided_tokens_estimated,
            0
        );
        assert_eq!(
            activity.first_record_at.as_deref(),
            Some("2026-08-01T10:00:00Z")
        );
        assert_eq!(
            activity.last_record_at.as_deref(),
            Some("2026-08-01T10:04:00Z")
        );
    }

    #[test]
    fn test_efficiency_and_bypass_summaries_can_be_scoped_to_one_project() {
        let directory = tempdir().expect("temp directory");
        let path = directory.path().join("usage.sqlite");
        let ledger = Ledger::open(&path).expect("ledger open");
        ledger
            .connection
            .execute_batch(
                "INSERT INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                    saved_tokens, savings_pct, exec_time_ms, project_path
                 ) VALUES
                    ('2026-08-01T10:00:00Z', 'cat a', 'read', 100, 20, 80, 80.0, 5, '/work/a'),
                    ('2026-08-01T10:01:00Z', 'cat nested', 'read', 50, 10, 40, 80.0, 3, '/work/a/sub'),
                    ('2026-08-01T10:02:00Z', 'sed a', 'rtk proxy sed', 30, 30, 0, 0.0, 2, '/work/a'),
                    ('2026-08-01T10:03:00Z', 'cat b', 'read', 500, 5, 495, 99.0, 7, '/work/b');",
            )
            .expect("summary fixture");
        ledger
            .connection
            .execute(
                "UPDATE commands SET accounting_stage = 'internal_transport'",
                [],
            )
            .expect("known producer stages for the project-scope fixture");
        drop(ledger);
        let ledger = Ledger::open(&path).expect("scrubbed ledger");

        let gain = ledger
            .efficiency_summary_scoped(Some("/work/a"), None, true)
            .expect("project efficiency");
        let bypass = ledger
            .bypass_summary_scoped(Some("/work/a"), None, true)
            .expect("project bypass");

        assert_eq!(gain.operations, 3);
        assert_eq!(gain.baseline_tokens_estimated, 180);
        assert_eq!(gain.delivered_tokens_estimated, 60);
        assert_eq!(gain.net_avoided_tokens_estimated, 120);
        assert_eq!(bypass.lifetime.operations, 1);
        assert_eq!(bypass.lifetime.total_operations, 3);
        assert_eq!(bypass.lifetime.total_delivered_tokens_estimated, 60);
    }

    #[test]
    fn test_legacy_named_database_is_not_migrated_into_itself() {
        let directory = tempdir().expect("temp directory");
        let ledger_directory = directory.path().join("ledger");
        std::fs::create_dir_all(&ledger_directory).expect("ledger directory");
        let ledger = Ledger::open(&ledger_directory.join("usage.sqlite"))
            .expect("legacy-named database opens without self-attach");

        assert_eq!(ledger.summary().expect("summary").tasks, 0);
    }

    #[test]
    fn test_platform_history_migration_snapshots_and_imports_each_row_once() {
        let directory = tempdir().expect("temp directory");
        let source_path = directory.path().join("legacy/history.db");
        std::fs::create_dir_all(source_path.parent().expect("source parent"))
            .expect("source directory");
        let source = Connection::open(&source_path).expect("legacy database");
        source
            .execute_batch(
                "CREATE TABLE commands (
                    id INTEGER PRIMARY KEY,
                    timestamp TEXT NOT NULL,
                    original_cmd TEXT NOT NULL,
                    rtk_cmd TEXT NOT NULL,
                    input_tokens INTEGER NOT NULL,
                    output_tokens INTEGER NOT NULL,
                    saved_tokens INTEGER NOT NULL,
                    savings_pct REAL NOT NULL,
                    exec_time_ms INTEGER DEFAULT 0,
                    project_path TEXT
                 );
                 CREATE TABLE parse_failures (
                    id INTEGER PRIMARY KEY,
                    timestamp TEXT NOT NULL,
                    raw_command TEXT NOT NULL,
                    error_message TEXT NOT NULL,
                    fallback_succeeded INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT INTO commands VALUES
                    (1, '2026-01-01', 'cat a', 'rtk read a', 100, 20, 80, 80.0, 5, '/a'),
                    (2, '2026-01-02', 'cat b', 'rtk read b', 10, 30, -20, -200.0, 7, '/b');
                 INSERT INTO parse_failures VALUES
                    (1, '2026-01-03', 'bad', 'parse', 1);",
            )
            .expect("legacy fixture");
        drop(source);
        let source_before = std::fs::read(&source_path).expect("source bytes");

        let data_root = directory.path().join("data");
        let ledger = Ledger::open(&data_root.join("ledger/hzr.sqlite")).expect("canonical ledger");
        let first = ledger
            .migrate_legacy_efficiency(&source_path, &data_root.join("migrations"))
            .expect("first migration");
        let second = ledger
            .migrate_legacy_efficiency(&source_path, &data_root.join("migrations"))
            .expect("idempotent migration");
        let summary = ledger
            .efficiency_summary_scoped(None, None, true)
            .expect("efficiency summary");

        assert_eq!(first.imported_commands, 2);
        assert_eq!(first.imported_parse_failures, 1);
        assert!(first.changed);
        assert!(first.backup_path.is_file());
        assert!(first.manifest_path.is_file());
        assert_eq!(first.source.operations, 2);
        assert_eq!(first.source.gross_avoided_tokens_estimated, 80);
        assert_eq!(first.source.regression_tokens_estimated, 20);
        assert_eq!(first.source.net_avoided_tokens_estimated, 60);
        assert_eq!(second.imported_commands, 0);
        assert_eq!(second.imported_parse_failures, 0);
        assert!(!second.changed);
        // Imported rows survive, but their missing stage is not evidence of production.
        assert_eq!(summary.operations, 0);
        assert_eq!(summary.net_avoided_tokens_estimated, 0);
        assert_eq!(summary.stage_excluded_operations, 2);
        let delivery = ledger
            .delivery_summary(
                StatsQuery {
                    include_legacy_versions: true,
                    ..StatsQuery::default()
                },
                None,
            )
            .expect("imported stage evidence");
        assert_eq!(delivery.legacy_unknown_stage_operations, 2);
        assert_eq!(delivery.tokens_estimated, None);
        let retained: (u64, i64) = ledger
            .connection
            .query_row(
                "SELECT COUNT(*), SUM(input_tokens - output_tokens) FROM commands",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("retained imported aggregates");
        assert_eq!(retained, (2, 60));
        assert_eq!(
            std::fs::read(&source_path).expect("source after migration"),
            source_before,
            "migration must never mutate the legacy database"
        );
    }

    #[test]
    fn test_ledger_keeps_estimates_out_of_actual_totals() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("usage.sqlite")).expect("ledger open");
        let trace_id = TraceId::new();
        let record = LedgerRecord {
            trace_id: trace_id.clone(),
            provider: Some("test".into()),
            model: Some("model".into()),
            usage: Usage {
                actual: ActualUsage {
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    ..ActualUsage::default()
                },
                estimated: EstimatedUsage {
                    input_tokens: Some(900),
                    method: Some("estimate".into()),
                    ..EstimatedUsage::default()
                },
            },
            turns: 1,
            retries: 0,
            latency_ms: 10,
            outcome: "accepted".into(),
            policy_version: "0.4.6".into(),
            cost_microusd: Some(50),
            project_path: String::new(),
        };

        ledger.record(&record).expect("record");
        let summary = ledger.summary().expect("summary");
        let loaded = ledger
            .find(&trace_id)
            .expect("find")
            .expect("record exists");

        assert_eq!(summary.actual_input_tokens, 100);
        assert_eq!(summary.estimated_input_tokens, 900);
        assert_eq!(loaded.trace_id, trace_id);
    }

    /// Старые чеки без project_path остаются глобальными; scoped summary считает только
    /// строки с совпадающей workspace-идентичностью и не смешивает их с соседним проектом.
    #[test]
    fn test_provider_summary_scopes_to_matching_workspace_and_skips_unscoped_rows() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("usage.sqlite")).expect("ledger open");

        let scoped = |trace: &str, path: &str, input: u64| LedgerRecord {
            trace_id: TraceId::from_string(trace.to_owned()),
            provider: Some("test".into()),
            model: Some("model".into()),
            usage: Usage {
                actual: ActualUsage {
                    input_tokens: Some(input),
                    output_tokens: Some(1),
                    ..ActualUsage::default()
                },
                ..Usage::default()
            },
            turns: 1,
            retries: 0,
            latency_ms: 1,
            outcome: "completed".into(),
            policy_version: "0.4.6".into(),
            cost_microusd: Some(10),
            project_path: path.to_owned(),
        };

        ledger
            .record(&scoped("legacy-unscoped", "", 1_000))
            .expect("unscoped");
        ledger
            .record(&scoped("project-a", "/work/a", 100))
            .expect("project a");
        ledger
            .record(&scoped("project-a-child", "/work/a/pkg", 50))
            .expect("project a child");
        ledger
            .record(&scoped("project-ab-prefix", "/work/ab", 900))
            .expect("prefix sibling");

        let global = ledger.summary().expect("global");
        let scoped_a = ledger
            .summary_for_project("/work/a")
            .expect("scoped summary");
        let loaded = ledger
            .find(&TraceId::from_string("project-a".into()))
            .expect("find")
            .expect("exists");

        assert_eq!(global.actual_input_tokens, 2_050);
        assert_eq!(scoped_a.tasks, 2);
        assert_eq!(scoped_a.actual_input_tokens, 150);
        assert_eq!(scoped_a.actual_output_tokens, 2);
        assert_eq!(scoped_a.cost_microusd, 20);
        assert_eq!(loaded.project_path, "[redacted]");
    }

    #[test]
    fn test_usage_project_path_column_migrates_idempotently_on_legacy_schema() {
        let directory = tempdir().expect("temp directory");
        let path = directory.path().join("usage.sqlite");
        let legacy = Connection::open(&path).expect("legacy database");
        legacy
            .execute_batch(
                "CREATE TABLE usage_records (
                    trace_id TEXT PRIMARY KEY,
                    created_at_ms INTEGER NOT NULL,
                    provider TEXT,
                    model TEXT,
                    actual_input INTEGER,
                    actual_output INTEGER,
                    actual_reasoning INTEGER,
                    actual_cache_write INTEGER,
                    actual_cache_read INTEGER,
                    estimated_input INTEGER,
                    estimated_output INTEGER,
                    estimate_method TEXT,
                    turns INTEGER NOT NULL,
                    retries INTEGER NOT NULL,
                    latency_ms INTEGER NOT NULL,
                    outcome TEXT NOT NULL,
                    policy_version TEXT NOT NULL,
                    cost_microusd INTEGER
                 );
                 INSERT INTO usage_records (
                    trace_id, created_at_ms, provider, model,
                    actual_input, actual_output, actual_reasoning,
                    actual_cache_write, actual_cache_read,
                    estimated_input, estimated_output, estimate_method,
                    turns, retries, latency_ms, outcome, policy_version, cost_microusd
                 ) VALUES (
                    'legacy', 1, 'test', 'model',
                    40, 2, NULL, NULL, NULL,
                    NULL, NULL, NULL,
                    1, 0, 1, 'completed', '0.3.6', 5
                 );",
            )
            .expect("legacy usage schema");
        drop(legacy);

        let ledger = Ledger::open(&path).expect("first open migrates");
        let _ = Ledger::open(&path).expect("second open stays idempotent");
        ledger
            .record(&LedgerRecord {
                trace_id: TraceId::from_string("scoped".into()),
                provider: Some("test".into()),
                model: Some("model".into()),
                usage: Usage {
                    actual: ActualUsage {
                        input_tokens: Some(10),
                        output_tokens: Some(1),
                        ..ActualUsage::default()
                    },
                    ..Usage::default()
                },
                turns: 1,
                retries: 0,
                latency_ms: 1,
                outcome: "completed".into(),
                policy_version: "0.4.6".into(),
                cost_microusd: Some(1),
                project_path: "/work/a".into(),
            })
            .expect("scoped insert");

        assert_eq!(ledger.summary().expect("global").actual_input_tokens, 50);
        assert_eq!(
            ledger
                .summary_for_project("/work/a")
                .expect("scoped")
                .actual_input_tokens,
            10
        );
        assert_eq!(
            ledger
                .find(&TraceId::from_string("legacy".into()))
                .expect("find")
                .expect("legacy row")
                .project_path,
            ""
        );
    }

    #[test]
    fn acceptance_gate_evasion_and_fidelity_are_payload_free_and_session_bounded() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let sentinel = "SENTINEL_SELECT_secret_path=/private/customer.sql";
        let evasion = EvasionAttribution {
            class: EvasionClass::E7FidelityHatch,
            wrapper_depth: 0,
            interpreter: None,
            path_form: EvasionPathForm::Bare,
            stage_count: 1,
            hatch_marker: true,
            avoidable: true,
            tier: EnforcementTier::T0TransparentRewrite,
            fidelity_reason: Some(FidelityReason::MachineProtocol),
            fidelity_validation: FidelityValidation::Valid,
        };
        for _ in 0..5 {
            ledger
                .record_operation_attributed_with_detail(
                    sentinel,
                    &format!(
                        "HZR_RAW_FIDELITY=1 HZR_RAW_FIDELITY_REASON=machine_protocol hzr rtk -- raw proto-dumper --json {sentinel}"
                    ),
                    25_000,
                    25_000,
                    1,
                    DetailedOperationAttribution {
                        attribution: OperationAttribution {
                            project_path: "/private/workspace",
                            agent: Some("claude-code:subagent-private-id"),
                            session_id: Some("session-private-id"),
                            channel: OperationChannel::HookCli,
                            measurement: OperationMeasurement::Estimated,
                            route: OperationRoute::Bypassed,
                        },
                        detail: None,
                        evasion: Some(&evasion),
                        host_grant_applied: false,
                    },
                )
                .expect("record fidelity operation");
        }

        let evasion = ledger
            .evasion_summary(StatsQuery::default())
            .expect("evasion summary");
        assert_eq!(evasion.fidelity_operations, 5);
        assert_eq!(evasion.fidelity_delivered_tokens, 125_000);
        assert_eq!(evasion.fidelity_invalid_operations, 0);
        let usage = ledger
            .fidelity_session_usage("session-private-id", super::FidelityAllowance::default())
            .expect("fidelity usage");
        assert!(usage.exhausted);
        assert_eq!(usage.remaining_operations, 0);
        assert_eq!(usage.remaining_tokens, 0);
        let score = ledger
            .session_evasion_summary("session-private-id", super::FidelityAllowance::default())
            .expect("scorecard");
        assert_eq!(score.operations, 5);
        assert_eq!(score.agent.as_deref(), Some("claude-code"));
        assert!(
            score
                .agent_hash
                .as_deref()
                .is_some_and(|hash| hash.starts_with("hmac-sha256:"))
        );
        let json = serde_json::to_string(&(evasion, usage, score)).expect("aggregate JSON");
        for private in [
            sentinel,
            "/private/workspace",
            "session-private-id",
            "subagent-private-id",
        ] {
            assert!(!json.contains(private), "aggregate leaked {private}");
        }
        let stored: (
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = ledger
            .connection
            .query_row(
                "SELECT original_cmd, rtk_cmd, project_path, session_id, fidelity_reason
                   FROM commands LIMIT 1",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("stored row");
        let stored_json = serde_json::to_string(&stored).expect("stored JSON");
        assert!(!stored_json.contains(sentinel));
        assert_eq!(stored.4.as_deref(), Some("machine_protocol"));

        let keyed_session_hash: String = ledger
            .connection
            .query_row("SELECT session_hash FROM commands LIMIT 1", [], |row| {
                row.get(0)
            })
            .expect("stored session pseudonym");
        assert!(keyed_session_hash.starts_with("hmac-sha256:"));
        assert_ne!(
            keyed_session_hash,
            super::privacy_identity_hash("session", "session-private-id")
        );
        let identity_version: String = ledger
            .connection
            .query_row(
                "SELECT value FROM ledger_privacy_meta WHERE key = 'identity_hmac_version'",
                [],
                |row| row.get(0),
            )
            .expect("identity HMAC version");
        assert_eq!(identity_version, super::IDENTITY_HMAC_KEY256_V2);

        // Rows written before the keyed-session migration cannot be rewritten because their
        // raw session IDs were intentionally scrubbed. Budget reads therefore match both the
        // current keyed pseudonym and the legacy domain-separated SHA-256 pseudonym.
        ledger
            .connection
            .execute(
                "UPDATE commands SET session_hash = ?1, accounting_policy_version = ?2
                  WHERE id = (SELECT MIN(id) FROM commands)",
                params![
                    super::privacy_identity_hash("session", "session-private-id"),
                    super::LEGACY_ACCOUNTING_POLICY_VERSION_V1,
                ],
            )
            .expect("legacy session fixture");
        let migrated_usage = ledger
            .fidelity_session_usage("session-private-id", super::FidelityAllowance::default())
            .expect("legacy-compatible fidelity usage");
        assert_eq!(migrated_usage.operations, 5);
        let current = ledger
            .efficiency_summary()
            .expect("typed aggregate-compatible claims");
        assert_eq!(current.operations, 5);
        assert_eq!(current.excluded_legacy_operations, 0);
        let current_stats = ledger
            .stats_collection(StatsQuery::default())
            .expect("current stats");
        assert_eq!(current_stats.snapshot.efficiency.operations, 5);
        assert_eq!(current_stats.snapshot.bypass.lifetime.total_operations, 5);
        assert_eq!(current_stats.snapshot.evasion.fidelity_operations, 5);
        assert_eq!(
            current_stats
                .snapshot
                .by_family
                .iter()
                .map(|family| family.operations)
                .sum::<u64>(),
            5
        );
        let compatibility_stats = ledger
            .stats_collection(StatsQuery {
                include_legacy_versions: true,
                ..StatsQuery::default()
            })
            .expect("legacy-inclusive stats");
        assert_eq!(compatibility_stats.snapshot.efficiency.operations, 5);
        assert_eq!(
            compatibility_stats
                .snapshot
                .bypass
                .lifetime
                .total_operations,
            5
        );
        assert_eq!(compatibility_stats.snapshot.evasion.fidelity_operations, 5);

        drop(ledger);
        let reopened = Ledger::open(&directory.path().join("ledger.sqlite")).expect("reopen");
        let reopened_usage = reopened
            .fidelity_session_usage("session-private-id", super::FidelityAllowance::default())
            .expect("stable keyed identity after restart");
        assert_eq!(reopened_usage.operations, 5);
    }

    #[test]
    fn identity_hmac_key_integrity_is_versioned_and_fail_closed() {
        assert!(super::PrivacyPseudonymizer::from_key("").is_err());
        assert!(super::PrivacyPseudonymizer::from_key("not-a-key").is_err());

        for (key, version) in [
            (String::new(), super::IDENTITY_HMAC_KEY256_V2),
            ("ab".repeat(32), "unknown_hmac_v9"),
            (
                "00000000-0000-4000-8000-000000000000".into(),
                super::IDENTITY_HMAC_KEY256_V2,
            ),
        ] {
            let directory = tempdir().expect("temporary directory");
            let path = directory.path().join("ledger.sqlite");
            drop(Ledger::open(&path).expect("initial ledger"));
            let connection = Connection::open(&path).expect("fixture connection");
            connection
                .execute(
                    "UPDATE ledger_privacy_meta SET value = ?1 WHERE key = 'identity_hmac_key'",
                    [key.as_str()],
                )
                .expect("corrupt key fixture");
            connection
                .execute(
                    "UPDATE ledger_privacy_meta SET value = ?1 WHERE key = 'identity_hmac_version'",
                    [version],
                )
                .expect("corrupt version fixture");
            drop(connection);
            assert!(
                matches!(
                    Ledger::open(&path),
                    Err(super::LedgerError::InvalidPrivacyIdentity(_))
                ),
                "key/version corruption must fail closed"
            );
        }

        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("legacy.sqlite");
        drop(Ledger::open(&path).expect("initial ledger"));
        let connection = Connection::open(&path).expect("fixture connection");
        let legacy_key = "00000000-0000-4000-8000-000000000000";
        connection
            .execute(
                "UPDATE ledger_privacy_meta SET value = ?1 WHERE key = 'identity_hmac_key'",
                [legacy_key],
            )
            .expect("legacy UUID key");
        connection
            .execute(
                "DELETE FROM ledger_privacy_meta WHERE key = 'identity_hmac_version'",
                [],
            )
            .expect("unversioned legacy fixture");
        drop(connection);
        let ledger = Ledger::open(&path).expect("legacy UUID key remains supported");
        let persisted: (String, String) = ledger
            .connection
            .query_row(
                "SELECT
                    (SELECT value FROM ledger_privacy_meta WHERE key = 'identity_hmac_key'),
                    (SELECT value FROM ledger_privacy_meta WHERE key = 'identity_hmac_version')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("persisted legacy key metadata");
        assert_eq!(persisted.0, legacy_key);
        assert_eq!(persisted.1, super::IDENTITY_HMAC_UUID_V1);
    }

    #[test]
    fn fidelity_reason_contradiction_is_typed_without_payload() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let evasion = EvasionAttribution {
            class: EvasionClass::E7FidelityHatch,
            wrapper_depth: 0,
            interpreter: None,
            path_form: EvasionPathForm::Bare,
            stage_count: 1,
            hatch_marker: true,
            avoidable: true,
            tier: EnforcementTier::T4HatchQuarantine,
            fidelity_reason: Some(FidelityReason::Checksum),
            fidelity_validation: FidelityValidation::Contradicted,
        };
        ledger
            .record_operation_attributed_with_detail(
                "secret",
                "HZR_RAW_FIDELITY=1 HZR_RAW_FIDELITY_REASON=checksum hzr rtk -- raw proto-dumper secret",
                4,
                4,
                1,
                DetailedOperationAttribution {
                    attribution: OperationAttribution {
                        project_path: "",
                        agent: Some("codex"),
                        session_id: Some("s"),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Bypassed,
                    },
                    detail: None,
                    evasion: Some(&evasion),
                    host_grant_applied: false,
                },
            )
            .expect("record");
        let validation: String = ledger
            .connection
            .query_row("SELECT fidelity_validation FROM commands", [], |row| {
                row.get(0)
            })
            .expect("validation");
        assert_eq!(validation, "contradicted");
    }

    #[test]
    fn acceptance_gate_policy_events_are_private_and_never_inflate_execution_accounting() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let sentinel = "SENTINEL /private/path SELECT secret=value <<HEREDOC";
        let evasion = EvasionAttribution {
            class: EvasionClass::E7FidelityHatch,
            wrapper_depth: 1,
            interpreter: None,
            path_form: EvasionPathForm::AbsoluteSystem,
            stage_count: 2,
            hatch_marker: true,
            avoidable: true,
            tier: EnforcementTier::T4HatchQuarantine,
            fidelity_reason: None,
            fidelity_validation: FidelityValidation::MissingReason,
        };
        ledger
            .record_policy_event(super::PolicyEvent {
                project_path: sentinel,
                agent: Some(&format!("claude-code:{sentinel}")),
                session_id: Some(sentinel),
                evasion,
                decision: hzr_protocol::PolicyDecision::Ask,
                replacement_family: Some(sentinel),
                command_identity: Some(sentinel),
            })
            .expect("policy event");

        let efficiency = ledger.efficiency_summary().expect("efficiency");
        assert_eq!(efficiency.operations, 0);
        assert_eq!(efficiency.total_observed_operations, 0);
        let evasion_summary = ledger
            .evasion_summary(StatsQuery::default())
            .expect("evasion summary");
        assert_eq!(evasion_summary.policy_attempts, 1);
        assert_eq!(evasion_summary.policy_by_class[0].attempts, 1);
        let session = ledger
            .session_evasion_summary(sentinel, super::FidelityAllowance::default())
            .expect("session score");
        assert_eq!(session.operations, 0);
        assert_eq!(session.policy_attempts, 1);
        assert_eq!(session.policy_asks, 1);
        let serialized = serde_json::to_string(&(evasion_summary, session)).expect("JSON");
        assert!(!serialized.contains(sentinel));
        let stored: (String, Option<String>, Option<String>, String, String) = ledger
            .connection
            .query_row(
                "SELECT project_hash, replacement_family, agent, producer_version,
                        accounting_policy_version FROM policy_events",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .expect("stored event");
        assert!(stored.0.starts_with("sha256:"));
        assert_eq!(stored.1.as_deref(), Some("other"));
        assert_eq!(stored.2.as_deref(), Some("claude-code"));
        assert_eq!(stored.3, CURRENT_PRODUCER_VERSION);
        assert_eq!(stored.4, CURRENT_ACCOUNTING_POLICY_VERSION);
    }

    #[test]
    fn acceptance_gate_host_grant_keeps_bypass_visible_and_detects_re_refusal() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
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
                2_048,
                2_048,
                1,
                DetailedOperationAttribution {
                    attribution: OperationAttribution {
                        project_path: "/tmp/project",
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
            .expect("grant-approved operation");

        let efficiency = ledger
            .session_efficiency_summary("granted-session")
            .expect("session efficiency");
        assert_eq!(efficiency.net_avoided_tokens_estimated, 0);
        let leakage = ledger
            .session_evasion_summary("granted-session", FidelityAllowance::default())
            .expect("session evasion");
        assert_eq!(leakage.avoidable_operations, 1);
        assert_eq!(leakage.avoidable_tokens, 2_048);
        assert_eq!(leakage.host_grant_applied_operations, 1);
        let stored: bool = ledger
            .connection
            .query_row("SELECT host_grant_applied FROM commands", [], |row| {
                row.get(0)
            })
            .expect("stored host grant marker");
        assert!(stored);
        assert_eq!(
            ledger
                .host_permission_grant_propagation_drift()
                .expect("drift query"),
            0
        );

        ledger
            .record_policy_event(PolicyEvent {
                project_path: "/tmp/project",
                agent: Some("claude-code"),
                session_id: Some("granted-session"),
                evasion,
                decision: PolicyDecision::Ask,
                replacement_family: Some("stats"),
                command_identity: Some(command),
            })
            .expect("contradictory approval refusal");
        assert_eq!(
            ledger
                .host_permission_grant_propagation_drift()
                .expect("drift query"),
            1
        );
    }

    /// 0.11.2: the last-session slice picks the newest attributed session *in scope*, bounds
    /// it by the host ceiling, measures its own rerun tax, and the dashboard's read-only
    /// helper returns exactly what `hzr stats` computes for the same project.
    #[test]
    fn last_session_is_scoped_host_capped_and_shared_with_the_dashboard() {
        let directory = tempdir().expect("temporary directory");
        let path = directory.path().join("ledger.sqlite");
        let ledger = Ledger::open(&path).expect("ledger");
        let record = |project: &str, session: &str, command: &str, input: u64, output: u64| {
            ledger
                .record_operation_attributed(
                    command,
                    &format!("rtk {command}"),
                    input,
                    output,
                    1,
                    OperationAttribution {
                        project_path: project,
                        agent: Some("claude-code"),
                        session_id: Some(session),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Optimized,
                    },
                )
                .expect("operation");
        };
        record("/work/app", "older-session", "cargo test", 1_000, 100);
        record("/work/app", "newest-session", "cargo test", 40_000, 1_000);
        record("/work/app", "newest-session", "cargo test", 2_000, 2_000);
        record("/work/app", "newest-session", "git status", 500, 100);
        // Newer, but another project: must not be the app's last session.
        record("/work/other", "foreign-session", "cargo build", 9_000, 10);

        let session = ledger
            .last_session_summary(Some("/work/app"))
            .expect("last session")
            .expect("an attributed session exists");
        let ceiling = super::host_output_ceiling_tokens();
        let cap = |tokens: u64| ceiling.map_or(tokens, |limit| tokens.min(limit));

        assert!(session.session_hash.starts_with("hmac-sha256:"));
        assert!(!session.session_hash.contains("newest-session"));
        assert_eq!(session.agent.as_deref(), Some("claude-code"));
        assert_eq!(session.operations, 3);
        assert_eq!(session.optimized_operations + session.raw_operations, 3);
        assert_eq!(session.baseline_tokens_estimated, 42_500);
        assert_eq!(session.delivered_tokens_estimated, 3_100);
        assert_eq!(
            session.host_visible_baseline_tokens_estimated,
            cap(40_000) + cap(2_000) + cap(500)
        );
        assert_eq!(
            session.host_visible_net_avoided_tokens_estimated,
            (cap(40_000) + cap(2_000) + cap(500)) as i64
                - (cap(1_000) + cap(2_000) + cap(100)) as i64
        );
        assert_eq!(session.host_ceiling_tokens, ceiling);
        // The second `cargo test` repeats a filtered run within the window.
        assert_eq!(session.rerun_tax_operations, 1);
        assert_eq!(session.rerun_tax_tokens_estimated, 2_000);
        assert!(!session.top_routes.is_empty() && session.top_routes.len() <= 3);
        assert!(
            session
                .top_routes
                .iter()
                .all(|route| route.route.starts_with("opt ") && !route.route.contains("status"))
        );
        assert!(
            session.raw_public_estimate.is_none(),
            "the ledger never prices"
        );

        // Globally, the foreign project's newer session is the last one.
        let global = ledger
            .last_session_summary(None)
            .expect("global last session")
            .expect("session");
        assert_ne!(global.session_hash, session.session_hash);

        let (host_visible, dashboard_session) =
            Ledger::project_host_accounting_read_only(&path, "/work/app").expect("read-only");
        assert_eq!(
            host_visible,
            ledger
                .host_visible_efficiency_summary(Some("/work/app"), None, false)
                .expect("stats host-visible")
        );
        assert_eq!(dashboard_session.as_ref(), Some(&session));
    }

    #[test]
    fn host_visible_summary_applies_the_engine_ceiling_to_every_host() {
        let directory = tempdir().expect("temporary directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        for (agent, baseline, delivered) in [("claude-code", 10_000, 2_000), ("codex", 1_000, 100)]
        {
            ledger
                .record_operation_attributed_with_detail(
                    "cargo test",
                    "rtk cargo test",
                    baseline,
                    delivered,
                    1,
                    DetailedOperationAttribution {
                        attribution: OperationAttribution {
                            project_path: "/tmp/project",
                            agent: Some(agent),
                            session_id: Some("host-cap-session"),
                            channel: OperationChannel::HookCli,
                            measurement: OperationMeasurement::Estimated,
                            route: OperationRoute::Optimized,
                        },
                        detail: None,
                        evasion: None,
                        host_grant_applied: false,
                    },
                )
                .expect("operation");
        }

        let summary = ledger
            .host_visible_efficiency_summary(None, None, false)
            .expect("host-visible summary");

        // 0.11.2: every host is bounded by the engine's ceiling (7 500 tokens by default); the
        // expectation follows the environment so a host-set BASH_MAX_OUTPUT_LENGTH cannot flake it.
        let ceiling = crate::ledger::host_output_ceiling_tokens();
        let cap = |tokens: u64| ceiling.map_or(tokens, |limit| tokens.min(limit));
        assert_eq!(summary.operations, 2);
        assert_eq!(summary.ceiling_tokens, ceiling);
        assert_eq!(summary.baseline_tokens_estimated, cap(10_000) + cap(1_000));
        assert_eq!(summary.delivered_tokens_estimated, cap(2_000) + cap(100));
        assert_eq!(
            summary.net_avoided_tokens_estimated,
            (cap(10_000) + cap(1_000)) as i64 - (cap(2_000) + cap(100)) as i64
        );
        assert_eq!(
            summary.uncapped_operations,
            if ceiling.is_some() { 0 } else { 2 }
        );
    }

    #[test]
    fn test_price_requires_actual_input_and_output() {
        let prices = PriceTable {
            input_microusd_per_million: 10_000_000,
            output_microusd_per_million: 20_000_000,
            cache_write_microusd_per_million: 0,
            cache_read_microusd_per_million: 0,
        };
        let usage = Usage {
            actual: ActualUsage {
                input_tokens: Some(1_000),
                output_tokens: Some(500),
                ..ActualUsage::default()
            },
            ..Usage::default()
        };

        assert_eq!(prices.cost_microusd(&usage), Some(20_000));
        assert_eq!(prices.cost_microusd(&Usage::default()), None);
    }

    #[test]
    fn provider_receipts_are_private_idempotent_and_session_scoped() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");
        let catalog = crate::builtin_pricing_catalog().expect("catalog");
        let mut receipt = crate::ProviderEconomicReceipt {
            receipt_id: "external-receipt-private".into(),
            source: "provider-api".into(),
            observed_at_ms: super::now_ms(),
            harness: "codex".into(),
            provider: "openai".into(),
            model: "gpt-5.6-sol".into(),
            method: "standard_short_context_lte_272k".into(),
            currency: "USD".into(),
            request_input_tokens: Some(100_000),
            session_id: "session-private".into(),
            project_path: "/private/project".into(),
            baseline: crate::ProviderTokenUsage {
                input_tokens: 1_000_000,
                output_tokens: 100_000,
                ..crate::ProviderTokenUsage::default()
            },
            delivered: crate::ProviderTokenUsage {
                input_tokens: 500_000,
                output_tokens: 50_000,
                ..crate::ProviderTokenUsage::default()
            },
            actual_baseline_cost_microunits: Some(8_000_000),
            actual_delivered_cost_microunits: Some(4_000_000),
            enable_public_estimate: true,
        };

        let first = ledger
            .record_provider_receipt(&receipt, Some(&catalog), None)
            .expect("first receipt");
        let replay = ledger
            .record_provider_receipt(&receipt, None, Some("catalog now unavailable"))
            .expect("idempotent replay");
        let summary = ledger
            .session_economic_summary("session-private", "/private/project")
            .expect("session summary");
        let other = ledger
            .session_economic_summary("other-session", "/private/project")
            .expect("other summary");

        assert!(first.recorded);
        assert!(!first.receipt_hash.contains("external-receipt-private"));
        assert!(replay.idempotent_replay);
        assert_eq!(replay.public_estimate, first.public_estimate);
        assert_eq!(replay.provenance, crate::ReceiptProvenance::UserSupplied);
        assert!(!replay.externally_verified);
        assert_eq!(summary.paired_receipts, 1);
        assert_eq!(
            summary
                .reported_actual
                .expect("actual pair")
                .savings_microunits,
            4_000_000
        );
        assert_eq!(other.paired_receipts, 0);
        let stored: (String, String, String) = ledger
            .connection
            .query_row(
                "SELECT receipt_hash, session_hash, project_hash FROM provider_economic_receipts",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("stored receipt");
        assert!(stored.0.starts_with("hmac-sha256:"));
        assert!(stored.1.starts_with("hmac-sha256:"));
        assert!(stored.2.starts_with("sha256:"));

        receipt.delivered.input_tokens += 1;
        let conflict = ledger
            .record_provider_receipt(&receipt, None, Some("catalog now unavailable"))
            .expect_err("conflicting replay");
        assert!(conflict.to_string().contains("different content"));
    }

    #[test]
    fn session_roi_hot_queries_use_composite_indexes() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");

        let command_plan = ledger
            .connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT id FROM commands
                  WHERE session_hash = ?1
                    AND accounting_policy_version = ?2
                    AND project_hash = ?3",
            )
            .expect("command query plan")
            .query_map(["session", "policy", "project"], |row| {
                row.get::<_, String>(3)
            })
            .expect("command plan rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("command plan details")
            .join("\n");
        assert!(command_plan.contains("idx_commands_session_accounting_project"));

        let receipt_plan = ledger
            .connection
            .prepare(
                "EXPLAIN QUERY PLAN
                 SELECT receipt_hash FROM provider_economic_receipts
                  WHERE session_hash = ?1 AND project_hash = ?2",
            )
            .expect("receipt query plan")
            .query_map(["session", "project"], |row| row.get::<_, String>(3))
            .expect("receipt plan rows")
            .collect::<Result<Vec<_>, _>>()
            .expect("receipt plan details")
            .join("\n");
        assert!(receipt_plan.contains("idx_provider_economic_session_project"));
    }

    #[test]
    fn replacement_capability_distinguishes_available_unavailable_and_unknown() {
        let directory = tempdir().expect("temp directory");
        let ledger = Ledger::open(&directory.path().join("ledger.sqlite")).expect("ledger");

        // 1. Оптимизированная команда -> Available.
        ledger
            .record_operation_attributed(
                "git status",
                "hzr git status",
                200,
                40,
                5,
                OperationAttribution {
                    project_path: "/work/repo",
                    agent: Some("codex"),
                    session_id: Some("cap-session"),
                    channel: OperationChannel::HookCli,
                    measurement: OperationMeasurement::Estimated,
                    route: OperationRoute::Optimized,
                },
            )
            .expect("optimized row");

        // 2. Bypassed с прямой заменой на HZR -> Available + replacement_route.
        ledger
            .record_operation_attributed(
                "rtk raw hzr read src/lib.rs",
                "rtk raw hzr read src/lib.rs",
                100,
                100,
                3,
                OperationAttribution {
                    project_path: "/work/repo",
                    agent: Some("codex"),
                    session_id: Some("cap-session"),
                    channel: OperationChannel::HookCli,
                    measurement: OperationMeasurement::Estimated,
                    route: OperationRoute::Bypassed,
                },
            )
            .expect("bypassed with hzr replacement");

        // 3. Реальная bypassed-команда без фильтра -> Unavailable + no_managed_filter.
        ledger
            .record_operation_attributed(
                "python3 script.py",
                "rtk raw python3 script.py",
                120,
                120,
                4,
                OperationAttribution {
                    project_path: "/work/repo",
                    agent: Some("codex"),
                    session_id: Some("cap-session"),
                    channel: OperationChannel::HookCli,
                    measurement: OperationMeasurement::Estimated,
                    route: OperationRoute::Bypassed,
                },
            )
            .expect("bypassed without managed filter");

        // 4. Редактированная/пустая bypassed-команда без контекста -> Unknown.
        for empty_cmd in ["", "[redacted]", "rtk raw"] {
            ledger
                .record_operation_attributed(
                    empty_cmd,
                    empty_cmd,
                    10,
                    10,
                    1,
                    OperationAttribution {
                        project_path: "/work/repo",
                        agent: Some("codex"),
                        session_id: Some("cap-session"),
                        channel: OperationChannel::HookCli,
                        measurement: OperationMeasurement::Estimated,
                        route: OperationRoute::Bypassed,
                    },
                )
                .expect("unknown capability row");
        }

        let rows: Vec<(Option<String>, Option<String>, Option<String>)> = ledger
            .connection
            .prepare(
                "SELECT replacement_capability, replacement_route, replacement_reason
                   FROM commands
                  ORDER BY id ASC",
            )
            .expect("prepare")
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");

        assert_eq!(rows.len(), 6);
        assert_eq!(rows[0].0.as_deref(), Some("available"));
        assert_eq!(rows[1].0.as_deref(), Some("available"));
        assert!(rows[1].1.is_some());
        assert_eq!(rows[2].0.as_deref(), Some("unavailable"));
        assert_eq!(rows[2].2.as_deref(), Some("no_managed_filter"));
        for row in &rows[3..] {
            assert_eq!(row.0.as_deref(), Some("unknown"));
            assert!(row.2.is_none());
        }
    }

    #[test]
    fn project_scopes_normalization_and_compaction_preserve_aggregates_and_shrink_storage() {
        let directory = tempdir().expect("temp directory");
        let path = directory.path().join("ledger.sqlite");
        let project = "/Users/dev/org/team/monorepo/services/payments/api";
        let parent_scope = "/Users/dev/org/team/monorepo";
        let (project_hash, scope_hashes) = super::project_hashes(project);

        {
            let ledger = Ledger::open(&path).expect("ledger");
            // Вставляем новые строки — они сразу должны идти через `project_scopes`.
            for idx in 0..5 {
                ledger
                    .record_operation_attributed(
                        &format!("git status {idx}"),
                        "hzr git status",
                        500,
                        100,
                        10,
                        OperationAttribution {
                            project_path: project,
                            agent: Some("codex"),
                            session_id: Some("norm-session"),
                            channel: OperationChannel::HookCli,
                            measurement: OperationMeasurement::Estimated,
                            route: OperationRoute::Optimized,
                        },
                    )
                    .expect("record operation");
            }
            ledger
                .record_policy_event(PolicyEvent {
                    project_path: project,
                    agent: Some("codex"),
                    session_id: Some("norm-session"),
                    evasion: EvasionAttribution {
                        class: EvasionClass::E5PipelineOrRedirect,
                        wrapper_depth: 0,
                        interpreter: None,
                        path_form: EvasionPathForm::Bare,
                        stage_count: 2,
                        hatch_marker: false,
                        avoidable: true,
                        tier: EnforcementTier::T1NamedCorrection,
                        fidelity_reason: None,
                        fidelity_validation: FidelityValidation::NotRequested,
                    },
                    decision: PolicyDecision::Ask,
                    replacement_family: Some("git"),
                    command_identity: Some("git log | head"),
                })
                .expect("record policy event");

            // Проверяем, что для новых строк `scope_id` заполнен, а дублирующий текст пуст.
            let unnormalized_new: i64 = ledger
                .connection
                .query_row(
                    "SELECT COUNT(*) FROM commands
                      WHERE scope_id IS NULL OR project_scope_hashes != ''",
                    [],
                    |row| row.get(0),
                )
                .expect("count unnormalized");
            assert_eq!(unnormalized_new, 0);

            // Имитируем исторические денормализованные строки с большим повторяющимся `project_scope_hashes`.
            let long_scopes = format!("{scope_hashes}|{}", "sha256:pad".repeat(40));
            for i in 0..400 {
                ledger
                    .connection
                    .execute(
                        "INSERT INTO commands (
                            timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                            saved_tokens, savings_pct, exec_time_ms, project_path, agent,
                            channel, measurement, route, accounting_stage, operation_family,
                            command_hash, project_hash, project_scope_hashes, scope_id,
                            producer_version, accounting_policy_version
                         ) VALUES (
                            datetime('now'), '[redacted:git]', 'hzr git', 300, 60, 240, 80.0, 4,
                            '[redacted]', 'codex', 'hook_cli', 'estimated', 'optimized',
                            'internal_transport', 'git', ?1, ?2, ?3, NULL,
                            'hzr-core/0.12.2', ?4
                         )",
                        params![
                            format!("cmd-{i}"),
                            project_hash,
                            long_scopes,
                            CURRENT_ACCOUNTING_POLICY_VERSION,
                        ],
                    )
                    .expect("insert legacy row");
            }
            // Сбрасываем маркер миграции, чтобы проверить повторную миграцию при открытии и compact().
            ledger
                .connection
                .execute(
                    "DELETE FROM hzr_migrations WHERE key = 'project_scopes_v1'",
                    [],
                )
                .expect("reset migration flag");
        }

        // Снимаем агрегаты до миграции/компакции через read-only (таблица project_scopes уже есть,
        // а у 400 строк scope_id IS NULL — работает fallback на commands.project_scope_hashes).
        let before_stats = Ledger::stats_collection_read_only(
            &path,
            StatsQuery {
                project_path: Some(parent_scope),
                ..StatsQuery::default()
            },
        )
        .expect("before stats");
        let before_activity =
            Ledger::project_activity_read_only(&path, parent_scope).expect("before activity");

        // Открытие выполняет идемпотентную миграцию, compact() запускает WAL checkpoint + VACUUM.
        let ledger = Ledger::open(&path).expect("reopen migrated ledger");
        let report = ledger.compact().expect("compact ledger");
        assert!(report.after_bytes > 0);

        let after_stats = ledger
            .stats_collection(StatsQuery {
                project_path: Some(parent_scope),
                ..StatsQuery::default()
            })
            .expect("after stats");
        let after_activity = ledger
            .project_activity(parent_scope)
            .expect("after activity");

        assert_eq!(before_stats.snapshot.efficiency.operations, 405);
        assert_eq!(
            after_stats.snapshot.efficiency.operations,
            before_stats.snapshot.efficiency.operations
        );
        assert_eq!(
            after_stats.snapshot.efficiency.baseline_tokens_estimated,
            before_stats.snapshot.efficiency.baseline_tokens_estimated
        );
        assert_eq!(
            after_stats.snapshot.efficiency.delivered_tokens_estimated,
            before_stats.snapshot.efficiency.delivered_tokens_estimated
        );
        assert_eq!(
            after_stats.snapshot.evasion.policy_attempts,
            before_stats.snapshot.evasion.policy_attempts
        );
        assert_eq!(after_activity.operations, before_activity.operations);
        assert_eq!(
            after_activity.net_avoided_tokens_estimated,
            before_activity.net_avoided_tokens_estimated
        );

        let remaining_denorm: i64 = ledger
            .connection
            .query_row(
                "SELECT COUNT(*) FROM commands WHERE project_scope_hashes != ''",
                [],
                |row| row.get(0),
            )
            .expect("remaining denormalized");
        assert_eq!(remaining_denorm, 0);

        // Проверяем прямой вызов compact() при наличии новых немигрированных строк.
        let other_project = "/Users/dev/org/other-service";
        let (other_hash, other_scopes) = super::project_hashes(other_project);
        ledger
            .connection
            .execute(
                "INSERT INTO commands (
                    timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                    saved_tokens, savings_pct, exec_time_ms, project_path, agent,
                    channel, measurement, route, accounting_stage, operation_family,
                    command_hash, project_hash, project_scope_hashes, scope_id,
                    producer_version, accounting_policy_version
                 ) VALUES (
                    datetime('now'), '[redacted:git]', 'hzr git', 200, 50, 150, 75.0, 2,
                    '[redacted]', 'codex', 'hook_cli', 'estimated', 'optimized',
                    'internal_transport', 'git', 'cmd-extra', ?1, ?2, NULL,
                    'hzr-core/0.12.2', ?3
                 )",
                params![other_hash, other_scopes, CURRENT_ACCOUNTING_POLICY_VERSION],
            )
            .expect("insert extra unmigrated row");
        let second_report = ledger.compact().expect("second compact");
        assert_eq!(second_report.migrated_rows, 1);
    }

    // При нормализации `project_scopes` для одного `project_hash` всегда побеждает
    // самая длинная цепочка `project_scope_hashes`, а не произвольная строка `GROUP BY`.
    #[test]
    fn normalize_project_scopes_selects_longest_scope_chain_per_project() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = directory.path().join("longest-scope.sqlite");
        let ledger = Ledger::open(&path).expect("open ledger");
        let project_hash = super::privacy_identity_hash("project", "/Users/dev/org/deep/service");
        let short_chain = project_hash.clone();
        let medium_chain = format!(
            "{project_hash}|{}",
            super::privacy_identity_hash("project", "/Users/dev/org/deep")
        );
        let full_chain = format!(
            "{medium_chain}|{}|{}",
            super::privacy_identity_hash("project", "/Users/dev/org"),
            super::privacy_identity_hash("project", "/Users/dev")
        );

        // Вставляем сначала короткую, потом полную, потом среднюю цепочку.
        for (idx, scopes) in [&short_chain, &full_chain, &medium_chain]
            .iter()
            .enumerate()
        {
            ledger
                .connection
                .execute(
                    "INSERT INTO commands (
                        timestamp, original_cmd, rtk_cmd, input_tokens, output_tokens,
                        saved_tokens, savings_pct, exec_time_ms, project_path, agent,
                        channel, measurement, route, accounting_stage, operation_family,
                        command_hash, project_hash, project_scope_hashes, scope_id,
                        producer_version, accounting_policy_version
                     ) VALUES (
                        datetime('now'), '[redacted:git]', 'hzr git', 100, 20, 80, 80.0, 2,
                        '[redacted]', 'codex', 'hook_cli', 'estimated', 'optimized',
                        'internal_transport', 'git', ?1, ?2, ?3, NULL,
                        'hzr-core/0.13.0', ?4
                     )",
                    params![
                        format!("cmd-scope-{idx}"),
                        project_hash,
                        scopes,
                        CURRENT_ACCOUNTING_POLICY_VERSION,
                    ],
                )
                .expect("insert command row");
        }

        // Проверяем также обновление существующей более короткой записи в `project_scopes`
        // из таблицы `policy_events`.
        let policy_project_hash =
            super::privacy_identity_hash("project", "/Users/dev/org/policy-only");
        let policy_short = policy_project_hash.clone();
        let policy_long = format!(
            "{policy_project_hash}|{}",
            super::privacy_identity_hash("project", "/Users/dev/org")
        );
        ledger
            .connection
            .execute(
                "INSERT INTO project_scopes (project_hash, scope_hashes_json) VALUES (?1, ?2)",
                params![policy_project_hash, policy_short],
            )
            .expect("seed shorter scope");
        ledger
            .connection
            .execute(
                "INSERT INTO policy_events (
                    timestamp, project_hash, project_scope_hashes, scope_id,
                    evasion_class, wrapper_depth, path_form, stage_count,
                    hatch_marker, avoidable, enforcement_tier, fidelity_validation,
                    decision, producer_version, accounting_policy_version
                 ) VALUES (
                    datetime('now'), ?1, ?2, NULL, 'E1', 0, 'bare', 1,
                    0, 1, 'T1', 'not_requested', 'deny', 'hzr-core/0.13.0', ?3
                 )",
                params![
                    policy_project_hash,
                    policy_long,
                    CURRENT_ACCOUNTING_POLICY_VERSION
                ],
            )
            .expect("insert policy event");

        super::normalize_project_scopes(&ledger.connection).expect("normalize scopes");

        let stored_cmd_scope: String = ledger
            .connection
            .query_row(
                "SELECT scope_hashes_json FROM project_scopes WHERE project_hash = ?1",
                params![project_hash],
                |row| row.get(0),
            )
            .expect("stored command scope");
        assert_eq!(stored_cmd_scope, full_chain);

        let stored_policy_scope: String = ledger
            .connection
            .query_row(
                "SELECT scope_hashes_json FROM project_scopes WHERE project_hash = ?1",
                params![policy_project_hash],
                |row| row.get(0),
            )
            .expect("stored policy scope");
        assert_eq!(stored_policy_scope, policy_long);
    }

    // Эвристика E1 должна срабатывать только на кавычки в первом токене покрываемой команды,
    // а не на обычные аргументы в кавычках (`rg -n "foo bar"`).
    #[test]
    fn infer_legacy_evasion_e1_matches_quoted_command_token_only() {
        for quoted_cmd in [
            "'cat' Cargo.toml",
            "\"rg\" -n \"foo bar\" src/",
            "g'i't status",
            "c\"a\"t README.md",
            "FOO=1 'grep' pattern file.txt",
            "cd /tmp && \"git\" log",
        ] {
            let inferred = super::infer_legacy_evasion(quoted_cmd, OperationRoute::Bypassed)
                .expect("expected evasion attribution");
            assert_eq!(
                inferred.class,
                EvasionClass::E1QuotedCoveredCommand,
                "command {quoted_cmd:?} must be classified as E1"
            );
        }

        // Обычные команды с аргументами в кавычках не должны классифицироваться как E1.
        for normal_cmd in [
            "rg -n \"foo bar\" src/",
            "grep 'hello world' Cargo.toml",
            "cat \"file with spaces.txt\"",
            "FOO='bar' cat README.md",
            "'echo' \"hello world\"",
        ] {
            let inferred = super::infer_legacy_evasion(normal_cmd, OperationRoute::Bypassed);
            assert_ne!(
                inferred.map(|value| value.class),
                Some(EvasionClass::E1QuotedCoveredCommand),
                "command {normal_cmd:?} must NOT false-positive as E1"
            );
        }
    }
}
