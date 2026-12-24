mod accounting_coverage;
mod billing;
mod bounded_file;
mod budget;
mod config;
mod engines;
mod host_grant;
mod ledger;
mod operation;

pub use accounting_coverage::{
    AccountingCoverageError, AccountingCoverageSnapshot, AccountingCoverageStore,
    AccountingGapEvent, AccountingGapInterval, AccountingGapSurface, AccountingReceiptContext,
    AccountingReceiptContextStore, DAEMON_UNREACHABLE_SURFACES, FORK_PRODUCER_ABANDONED_TTL_SECS,
    FORK_PRODUCER_PENDING_GRACE_SECS,
};
pub use billing::{
    BUILTIN_PRICING_CATALOG_IDENTITY, BillingError, CatalogFreshness, EconomicAmount,
    EconomicScopeSummary, PricingCatalog, PricingEntry, ProviderEconomicReceipt,
    ProviderReceiptRecordResult, ProviderTokenUsage, PublicEstimate, RawPublicEstimate,
    RawPublicEstimateRequest, ReceiptProvenance, SessionEconomicSummary, SingleUsagePrice,
    SingleUsageRequest, TokenRates, UpcomingExpiration, builtin_pricing_catalog, catalog_freshness,
    catalog_freshness_at, load_pricing_catalog, load_pricing_catalog_layered,
    local_updated_catalog_path, price_avoided_input_tokens, price_receipt, price_single_usage,
    receipt_payload_hash, validate_catalog_json, validate_receipt,
};
pub use bounded_file::{BoundedFileError, read_bounded_regular_file};
pub use budget::{BudgetPlanner, FusionInput};
pub use config::{
    ActivationConfig, ActivationMode, AgtxConfig, AgtxProject, BillingConfig, Config, ConfigError,
    ConfigPaths, DaemonConfig, DelegationConfig, EnabledWorkspace, EngineConfig, InstructionConfig,
    InstructionScope, IntegrationsConfig, PrivacyConfig,
};
pub use engines::{EngineManifest, EnginePin, locked_engines};
pub use host_grant::{
    ambient_host_grants_execution, ambient_session_id, inspect_ambient_host_grant,
    normalize_session_id,
};
pub use ledger::agents::{
    AgentApplyContext, AgentCoverageCounts, AgentEconomicsQuery, AgentEdgeRow, AgentEventRow,
    AgentGap, AgentSessionLinkRow, AgentSnapshotApplied, AgentSourceIdentity, AgentSourceRow,
    AgentTaskRow, AgentUsageAggregate, AgentUsageImportOutcome, AgentUsageRow,
    MAX_USAGE_RECEIPTS_PER_IMPORT, SUPPORTED_USAGE_KIND, TOMBSTONE_COMPLETE_SCANS,
    agent_task_label,
};
pub use ledger::host_output_ceiling_tokens; // 0.11.2: stats/dashboard tests follow the same ceiling
pub use ledger::{
    BypassSummary, BypassTool, BypassWindow, CURRENT_ACCOUNTING_POLICY_VERSION,
    CURRENT_PRODUCER_VERSION, DEFAULT_FIDELITY_OPERATION_ALLOWANCE,
    DEFAULT_FIDELITY_TOKEN_ALLOWANCE, DeliverySummary, DetailedOperationAttribution,
    EfficiencyCommandSummary, EfficiencyOperationSummary, EfficiencySummary, EvasionClassSummary,
    EvasionSummary, FidelityAllowance, FidelitySessionUsage, FleetDimension, FleetMetrics,
    FleetOperationGroup, FleetProject, FleetStatsQuery, FleetStatsSnapshot,
    HostVisibleEfficiencySummary, Ledger, LedgerCompactionReport, LedgerError, LedgerRecord,
    LedgerSummary, LegacyEfficiencyMigration, LegacyEfficiencySource, OperationAttribution,
    OperationContext, OperationFamilySummary, OperationModeSummary, PolicyEvent,
    PolicyEventSummary, PriceTable, PrivacyPseudonymizer, PrivacySafeFidelityOperation,
    PrivacySafeOperationKey, ProjectActivitySummary, ProjectCommandBreakdown,
    ProjectOperationRoute, ProjectOperationSummary, RERUN_DETECTION_WINDOW_OPERATIONS,
    ReadPipelineSummary, SessionEfficiencySummary, SessionEvasionSummary, StatsCollection,
    StatsQuery, StatsSnapshot, discover_legacy_rtk_history, inspect_legacy_efficiency,
    privacy_identity_hash, privacy_keyed_identity_hash,
};
pub use operation::{
    FidelityBudget, FidelityPreflight, OperationChannel, OperationClassification,
    OperationMeasurement, OperationRoute, OperationSubsystem, RawFidelityReason,
    RawFidelityRequest, RawReplacement, ReplacementCapability, classify_operation, command_summary,
    explicit_raw_fidelity, fidelity_preflight, fidelity_preflight_required,
    first_class_replacement, is_direct_hzr_command, managed_raw_payload, raw_fidelity_request,
    raw_route_sql_predicate,
}; // 0.9.1: command_summary
