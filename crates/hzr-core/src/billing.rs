use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::bounded_file::{BoundedFileError, read_bounded_regular_file};

// Актуальный встроенный каталог публичных цен API на 2026-12-24 (TTL 90 дней, мягкое устаревание).
pub const BUILTIN_PRICING_CATALOG_IDENTITY: &str = "hzr-public-api-pricing-2026-12-24-v1";
pub const PRICING_CATALOG_SCHEMA_VERSION: u16 = 1;
pub const PRICING_OVERRIDE_MAX_BYTES: u64 = 1_048_576;
pub const PROVIDER_RECEIPT_MAX_AGE_MS: u64 = 366 * 24 * 60 * 60 * 1_000;
pub const PROVIDER_RECEIPT_MAX_FUTURE_SKEW_MS: u64 = 5 * 60 * 1_000;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PricingCatalog {
    pub schema_version: u16,
    pub identity: String,
    pub retrieved_at: String,
    #[serde(default)]
    pub max_age_days: Option<u64>,
    pub entries: Vec<PricingEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PricingEntry {
    pub version: String,
    pub harness: String,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub method: String,
    pub currency: String,
    pub effective_at: String,
    #[serde(default)]
    pub retrieved_at: Option<String>,
    #[serde(default)]
    pub max_age_days: Option<u64>,
    #[serde(default)]
    pub valid_until: Option<String>,
    #[serde(default)]
    pub min_context_tokens: Option<u64>,
    #[serde(default)]
    pub max_context_tokens_exclusive: Option<u64>,
    pub source_url: String,
    pub unit: String,
    pub rates: TokenRates,
    pub note: String,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenRates {
    pub input_microunits_per_million: Option<u64>,
    pub output_microunits_per_million: Option<u64>,
    pub cache_read_microunits_per_million: Option<u64>,
    #[serde(default)]
    pub cache_write_microunits_per_million: Option<u64>,
    pub cache_write_5m_microunits_per_million: Option<u64>,
    pub cache_write_1h_microunits_per_million: Option<u64>,
    // Раздельные тарифы записи кэша OpenAI (30 минут и 12 часов).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_30m_microunits_per_million: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_12h_microunits_per_million: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderTokenUsage {
    /// Provider-reported non-cached input tokens. Adapters must not include cache reads/writes here.
    pub input_tokens: u64,
    /// Provider-reported output total. Reasoning tokens are informational and already included here.
    pub output_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub cache_write_5m_tokens: u64,
    #[serde(default)]
    pub cache_write_1h_tokens: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderEconomicReceipt {
    pub receipt_id: String,
    pub source: String,
    pub observed_at_ms: u64,
    pub harness: String,
    pub provider: String,
    pub model: String,
    pub method: String,
    pub currency: String,
    #[serde(default)]
    #[serde(alias = "context_window_tokens")]
    pub request_input_tokens: Option<u64>,
    pub session_id: String,
    pub project_path: String,
    pub baseline: ProviderTokenUsage,
    pub delivered: ProviderTokenUsage,
    #[serde(default)]
    pub actual_baseline_cost_microunits: Option<u64>,
    #[serde(default)]
    pub actual_delivered_cost_microunits: Option<u64>,
    #[serde(default)]
    pub enable_public_estimate: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProviderReceiptRecordResult {
    pub recorded: bool,
    pub idempotent_replay: bool,
    pub receipt_hash: String,
    pub reported_actual: Option<EconomicAmount>,
    pub provenance: ReceiptProvenance,
    pub externally_verified: bool,
    pub public_estimate: Option<PublicEstimate>,
    pub unavailable_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptProvenance {
    #[default]
    UserSupplied,
}

impl ReceiptProvenance {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UserSupplied => "user_supplied",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EconomicAmount {
    pub currency: String,
    pub baseline_microunits: u64,
    pub delivered_microunits: u64,
    pub savings_microunits: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PublicEstimate {
    pub classification: String,
    pub preliminary: bool,
    pub amount: EconomicAmount,
    pub price_table_identity: String,
    pub entry_version: String,
    pub source_url: String,
    pub retrieved_at: String,
    pub disclaimer: String,
    // Признак мягкого устаревания справочной цены (старше max_age_days, но без истёкшего valid_until).
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_age_days: Option<u32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RawPublicEstimate {
    pub classification: String,
    pub preliminary: bool,
    pub potential: bool,
    pub avoided_input_tokens_estimated: u64,
    pub pricing_basis: String,
    pub harness: String,
    pub provider: String,
    pub model: String,
    pub method: String,
    pub currency: String,
    pub savings_microunits: u64,
    pub price_table_identity: String,
    pub entry_version: String,
    pub source_url: String,
    pub retrieved_at: String,
    pub disclaimer: String,
    #[serde(default)]
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_age_days: Option<u32>,
}

/// Запись каталога, срок действия (`valid_until`) которой истекает в ближайшем окне предупреждения.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct UpcomingExpiration {
    pub version: String,
    pub model: String,
    pub method: String,
    pub valid_until: String,
    pub days_remaining: i64,
}

/// Состояние свежести справочного каталога цен для `hzr doctor` и `hzr billing catalog`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CatalogFreshness {
    pub identity: String,
    pub retrieved_at: String,
    pub max_age_days: Option<u64>,
    pub age_days: Option<u32>,
    pub stale: bool,
    pub active_entries: usize,
    pub expired_entries: usize,
    pub upcoming_expirations: Vec<UpcomingExpiration>,
}

#[derive(Clone, Copy, Debug)]
pub struct RawPublicEstimateRequest<'a> {
    pub harness: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub method: &'a str,
    pub request_input_tokens: Option<u64>,
    pub basis: &'a str,
    pub avoided_tokens: u64,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SessionEconomicSummary {
    pub paired_receipts: u64,
    pub reported_actual: Option<EconomicAmount>,
    pub provenance: Option<ReceiptProvenance>,
    pub externally_verified: bool,
    pub public_estimate: Option<EconomicAmount>,
    pub public_estimate_preliminary: bool,
    pub price_table_identities: Vec<String>,
    pub unavailable_reasons: Vec<String>,
}

/// Receipt aggregation for a project or for the whole ledger.
///
/// `SessionEconomicSummary` predates the project/global scopes and carries exactly the fields a
/// scope needs, so it is aliased rather than copied: the single-currency rule, the complete-pair
/// rule and the provenance rule must be the same number wherever money is shown, and two structs
/// would eventually disagree.
pub type EconomicScopeSummary = SessionEconomicSummary;

#[derive(Debug, Error)]
pub enum BillingError {
    #[error("invalid pricing catalog: {0}")]
    InvalidCatalog(String),
    #[error("failed to read pricing catalog {path}: {source}")]
    CatalogRead {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
    #[error("pricing catalog {path} must be a regular non-symlink file")]
    InvalidCatalogFile { path: std::path::PathBuf },
    #[error("pricing catalog {path} exceeds the {max_bytes}-byte size limit")]
    CatalogTooLarge {
        path: std::path::PathBuf,
        max_bytes: u64,
    },
    #[error("failed to parse pricing catalog {path}: {source}")]
    CatalogParse {
        path: std::path::PathBuf,
        source: serde_json::Error,
    },
    #[error("invalid provider receipt: {0}")]
    InvalidReceipt(String),
    #[error("pricing unavailable: {0}")]
    PricingUnavailable(String),
    #[error("economic arithmetic overflow")]
    ArithmeticOverflow,
}

impl PricingCatalog {
    /// Возвращает путь к локально обновлённому каталогу цен в `data_dir`.
    pub fn local_updated_path(data_dir: &Path) -> PathBuf {
        local_updated_catalog_path(data_dir)
    }

    /// Проверяет и парсит сырой JSON каталога цен перед атомарной установкой.
    pub fn validate_json(raw: &str) -> Result<Self, BillingError> {
        validate_catalog_json(raw)
    }

    /// Загружает каталог по слоям: встроенный < `<data_dir>/pricing/catalog.json` < `[billing].pricing_file`.
    pub fn load_layered(
        data_dir: &Path,
        user_override: Option<&Path>,
    ) -> Result<Self, BillingError> {
        load_pricing_catalog_layered(data_dir, user_override)
    }

    /// Вычисляет состояние свежести каталога на текущую дату.
    pub fn freshness(&self) -> CatalogFreshness {
        catalog_freshness(self)
    }

    /// Вычисляет состояние свежести каталога на указанную календарную дату (`YYYY-MM-DD`).
    pub fn freshness_at(&self, date: &str) -> Result<CatalogFreshness, BillingError> {
        let days = date_to_unix_days(date).ok_or_else(|| {
            BillingError::InvalidCatalog(format!("invalid freshness reference date: {date}"))
        })?;
        Ok(catalog_freshness_at(self, days))
    }
}

/// Возвращает путь к локально обновлённому каталогу цен (`<data_dir>/pricing/catalog.json`).
pub fn local_updated_catalog_path(data_dir: &Path) -> PathBuf {
    data_dir.join("pricing").join("catalog.json")
}

/// Валидирует JSON каталога цен с ограничением размера до `PRICING_OVERRIDE_MAX_BYTES`.
pub fn validate_catalog_json(raw: &str) -> Result<PricingCatalog, BillingError> {
    if raw.len() as u64 > PRICING_OVERRIDE_MAX_BYTES {
        return Err(BillingError::CatalogTooLarge {
            path: Path::new("<pricing-catalog-json>").to_path_buf(),
            max_bytes: PRICING_OVERRIDE_MAX_BYTES,
        });
    }
    let mut catalog: PricingCatalog =
        serde_json::from_str(raw).map_err(|source| BillingError::CatalogParse {
            path: Path::new("<pricing-catalog-json>").to_path_buf(),
            source,
        })?;
    normalize_catalog_entries(&mut catalog);
    validate_catalog(&catalog)?;
    Ok(catalog)
}

/// Вычисляет состояние свежести каталога на текущую дату.
pub fn catalog_freshness(catalog: &PricingCatalog) -> CatalogFreshness {
    catalog_freshness_at(catalog, current_unix_days())
}

/// Вычисляет состояние свежести каталога на заданный день Unix-эпохи.
pub fn catalog_freshness_at(catalog: &PricingCatalog, current_days: i64) -> CatalogFreshness {
    const EXPIRATION_WARNING_WINDOW_DAYS: i64 = 30;
    let retrieved_days = date_to_unix_days(&catalog.retrieved_at);
    let age_days = retrieved_days
        .and_then(|retrieved| u32::try_from(current_days.saturating_sub(retrieved).max(0)).ok());
    let stale = catalog.max_age_days.is_some_and(|max_age| {
        retrieved_days.is_none_or(|retrieved| {
            current_days > retrieved.saturating_add(i64::try_from(max_age).unwrap_or(i64::MAX))
        })
    });

    let mut active_entries = 0_usize;
    let mut expired_entries = 0_usize;
    let mut upcoming_expirations = Vec::new();

    for entry in &catalog.entries {
        let Some(effective_days) = date_to_unix_days(&entry.effective_at) else {
            continue;
        };
        let expiry_days = entry.valid_until.as_deref().and_then(date_to_unix_days);
        if expiry_days.is_some_and(|expiry| current_days > expiry) {
            expired_entries += 1;
            continue;
        }
        if current_days >= effective_days {
            active_entries += 1;
            if let (Some(valid_until), Some(expiry)) = (entry.valid_until.as_deref(), expiry_days) {
                let remaining = expiry - current_days;
                if (0..=EXPIRATION_WARNING_WINDOW_DAYS).contains(&remaining) {
                    upcoming_expirations.push(UpcomingExpiration {
                        version: entry.version.clone(),
                        model: entry.model.clone(),
                        method: entry.method.clone(),
                        valid_until: valid_until.to_owned(),
                        days_remaining: remaining,
                    });
                }
            }
        }
    }

    upcoming_expirations.sort_by(|left, right| {
        left.days_remaining
            .cmp(&right.days_remaining)
            .then_with(|| left.version.cmp(&right.version))
    });

    CatalogFreshness {
        identity: catalog.identity.clone(),
        retrieved_at: catalog.retrieved_at.clone(),
        max_age_days: catalog.max_age_days,
        age_days,
        stale,
        active_entries,
        expired_entries,
        upcoming_expirations,
    }
}

pub fn builtin_pricing_catalog() -> Result<PricingCatalog, BillingError> {
    // Вкомпилированный базовый каталог публичных цен API на 2026-12-24.
    let mut catalog: PricingCatalog = serde_json::from_str(include_str!(
        "../../../data/pricing/public-api-pricing-2026-12-24-v1.json"
    ))
    .map_err(|source| BillingError::CatalogParse {
        path: Path::new("<embedded-public-pricing>").to_path_buf(),
        source,
    })?;
    normalize_catalog_entries(&mut catalog);
    validate_catalog(&catalog)?;
    Ok(catalog)
}

/// Загружает встроенный каталог с необязательным пользовательским переопределением.
pub fn load_pricing_catalog(user_override: Option<&Path>) -> Result<PricingCatalog, BillingError> {
    let catalog = builtin_pricing_catalog()?;
    let Some(path) = user_override else {
        return Ok(catalog);
    };
    merge_override_file(catalog, path)
}

/// Загружает каталог по слоям: встроенный < `<data_dir>/pricing/catalog.json` (если валиден и не старее) < `user_override`.
pub fn load_pricing_catalog_layered(
    data_dir: &Path,
    user_override: Option<&Path>,
) -> Result<PricingCatalog, BillingError> {
    let mut catalog = builtin_pricing_catalog()?;
    let local_path = local_updated_catalog_path(data_dir);
    if std::fs::symlink_metadata(&local_path).is_ok() {
        if let Ok(bytes) = read_pricing_override(&local_path) {
            if let Ok(mut local_catalog) = serde_json::from_slice::<PricingCatalog>(&bytes) {
                normalize_catalog_entries(&mut local_catalog);
                let is_not_older = date_to_unix_days(&local_catalog.retrieved_at)
                    .zip(date_to_unix_days(&catalog.retrieved_at))
                    .is_some_and(|(local_days, builtin_days)| local_days >= builtin_days);
                if is_not_older && validate_catalog(&local_catalog).is_ok() {
                    if let Ok(merged) = merge_catalog_layer(catalog.clone(), local_catalog, &bytes)
                    {
                        catalog = merged;
                    }
                }
            }
        }
    }
    let Some(path) = user_override else {
        return Ok(catalog);
    };
    merge_override_file(catalog, path)
}

fn merge_override_file(base: PricingCatalog, path: &Path) -> Result<PricingCatalog, BillingError> {
    let bytes = read_pricing_override(path)?;
    let mut override_catalog: PricingCatalog =
        serde_json::from_slice(&bytes).map_err(|source| BillingError::CatalogParse {
            path: path.to_path_buf(),
            source,
        })?;
    normalize_catalog_entries(&mut override_catalog);
    validate_catalog(&override_catalog)?;
    merge_catalog_layer(base, override_catalog, &bytes)
}

/// Накладывает слой каталога поверх базового, заменяя пересекающиеся по датам записи
/// с тем же ключом модели и корректно обрабатывая повышение алиаса до канонического имени.
fn merge_catalog_layer(
    mut base: PricingCatalog,
    overlay: PricingCatalog,
    overlay_bytes: &[u8],
) -> Result<PricingCatalog, BillingError> {
    let mut entries = base.entries;
    for overlay_entry in overlay.entries {
        let overlay_window = entry_date_window(&overlay_entry);
        let mut retained = Vec::with_capacity(entries.len() + 1);
        for mut existing in entries {
            let same_scope = existing.harness == overlay_entry.harness
                && existing.provider == overlay_entry.provider
                && existing.method == overlay_entry.method;
            let overlaps = same_scope
                && match (entry_date_window(&existing), overlay_window) {
                    (Some((s1, e1)), Some((s2, e2))) => windows_overlap(s1, e1, s2, e2),
                    _ => true,
                };
            if !overlaps {
                retained.push(existing);
                continue;
            }
            // Прямое переопределение канонической модели.
            if existing.model.eq_ignore_ascii_case(&overlay_entry.model) {
                continue;
            }
            // Слой повысил существующий алиас базовой записи до канонического имени модели.
            let promoted_alias = existing
                .aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(&overlay_entry.model));
            if promoted_alias {
                // Если слой одновременно перенёс прежнее каноническое имя в свои алиасы,
                // заменяем базовую запись целиком; иначе снимаем повышенный алиас с базовой.
                let demoted_canonical = overlay_entry
                    .aliases
                    .iter()
                    .any(|alias| alias.eq_ignore_ascii_case(&existing.model));
                if demoted_canonical {
                    continue;
                }
                existing.aliases.retain(|alias| {
                    !alias.eq_ignore_ascii_case(&overlay_entry.model)
                        && !overlay_entry
                            .aliases
                            .iter()
                            .any(|overlay_alias| alias.eq_ignore_ascii_case(overlay_alias))
                });
            }
            retained.push(existing);
        }
        retained.push(overlay_entry);
        entries = retained;
    }
    let overlay_sha256 = hex::encode(Sha256::digest(overlay_bytes));
    base.identity = format!(
        "{}+{}@sha256:{}",
        base.identity, overlay.identity, overlay_sha256
    );
    // Сравниваем даты извлечения численно через `date_to_unix_days`, а не лексикографически.
    if date_to_unix_days(&overlay.retrieved_at)
        .zip(date_to_unix_days(&base.retrieved_at))
        .is_some_and(|(overlay_days, base_days)| overlay_days > base_days)
    {
        base.retrieved_at = overlay.retrieved_at;
    }
    if overlay.max_age_days.is_some() {
        base.max_age_days = overlay.max_age_days;
    }
    base.entries = entries;
    validate_catalog(&base)?;
    Ok(base)
}

fn read_pricing_override(path: &Path) -> Result<Vec<u8>, BillingError> {
    read_bounded_regular_file(path, PRICING_OVERRIDE_MAX_BYTES).map_err(|error| match error {
        BoundedFileError::Open { path, source } | BoundedFileError::Read { path, source } => {
            BillingError::CatalogRead { path, source }
        }
        BoundedFileError::NotRegular { path } => BillingError::InvalidCatalogFile { path },
        BoundedFileError::TooLarge { path, max_bytes } => {
            BillingError::CatalogTooLarge { path, max_bytes }
        }
    })
}

fn normalize_catalog_entries(catalog: &mut PricingCatalog) {
    for entry in &mut catalog.entries {
        if entry.retrieved_at.is_none() {
            entry.retrieved_at = Some(catalog.retrieved_at.clone());
        }
        if entry.max_age_days.is_none() {
            entry.max_age_days = catalog.max_age_days;
        }
    }
}

pub fn validate_receipt(receipt: &ProviderEconomicReceipt) -> Result<(), BillingError> {
    for (name, value, limit) in [
        ("receipt_id", receipt.receipt_id.as_str(), 256),
        ("source", receipt.source.as_str(), 128),
        ("harness", receipt.harness.as_str(), 64),
        ("provider", receipt.provider.as_str(), 64),
        ("model", receipt.model.as_str(), 128),
        ("method", receipt.method.as_str(), 64),
        ("currency", receipt.currency.as_str(), 8),
        ("session_id", receipt.session_id.as_str(), 512),
    ] {
        if value.is_empty()
            || value.len() > limit
            || !value.is_ascii()
            || value.chars().any(char::is_control)
        {
            return Err(BillingError::InvalidReceipt(format!("invalid {name}")));
        }
    }
    if receipt.project_path.len() > 4096 || receipt.project_path.contains('\0') {
        return Err(BillingError::InvalidReceipt("invalid project_path".into()));
    }
    if receipt
        .request_input_tokens
        .is_some_and(|tokens| tokens == 0)
    {
        return Err(BillingError::InvalidReceipt(
            "request_input_tokens must be positive when supplied".into(),
        ));
    }
    if receipt.baseline.reasoning_tokens > receipt.baseline.output_tokens
        || receipt.delivered.reasoning_tokens > receipt.delivered.output_tokens
    {
        return Err(BillingError::InvalidReceipt(
            "reasoning_tokens must be included in output_tokens".into(),
        ));
    }
    if receipt.actual_baseline_cost_microunits.is_some()
        != receipt.actual_delivered_cost_microunits.is_some()
    {
        return Err(BillingError::InvalidReceipt(
            "actual provider cost requires both baseline and delivered amounts".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate_receipt_observed_at(
    receipt: &ProviderEconomicReceipt,
    now_ms: u64,
) -> Result<(), BillingError> {
    if receipt.observed_at_ms == 0 {
        return Err(BillingError::InvalidReceipt(
            "observed_at_ms must be a positive Unix timestamp in milliseconds".into(),
        ));
    }
    if receipt.observed_at_ms > now_ms.saturating_add(PROVIDER_RECEIPT_MAX_FUTURE_SKEW_MS) {
        return Err(BillingError::InvalidReceipt(format!(
            "observed_at_ms exceeds the allowed {} ms future clock skew",
            PROVIDER_RECEIPT_MAX_FUTURE_SKEW_MS
        )));
    }
    if receipt.observed_at_ms < now_ms.saturating_sub(PROVIDER_RECEIPT_MAX_AGE_MS) {
        return Err(BillingError::InvalidReceipt(format!(
            "observed_at_ms is older than the allowed {} ms receipt age",
            PROVIDER_RECEIPT_MAX_AGE_MS
        )));
    }
    Ok(())
}

pub fn price_receipt(
    catalog: &PricingCatalog,
    receipt: &ProviderEconomicReceipt,
) -> Result<PublicEstimate, BillingError> {
    validate_receipt(receipt)?;
    let matched = find_entry(
        catalog,
        &receipt.harness,
        &receipt.provider,
        &receipt.model,
        &receipt.method,
        receipt.request_input_tokens,
    )?;
    let entry = matched.entry;
    if entry.currency != receipt.currency {
        return Err(BillingError::PricingUnavailable(format!(
            "catalog currency {} does not match receipt currency {}",
            entry.currency, receipt.currency
        )));
    }
    let baseline = price_usage(receipt.baseline, entry.rates)?;
    let delivered = price_usage(receipt.delivered, entry.rates)?;
    Ok(PublicEstimate {
        classification: "public_estimate".into(),
        preliminary: true,
        amount: EconomicAmount {
            currency: entry.currency.clone(),
            baseline_microunits: baseline,
            delivered_microunits: delivered,
            savings_microunits: signed_difference(baseline, delivered)?,
        },
        price_table_identity: catalog.identity.clone(),
        entry_version: entry.version.clone(),
        source_url: entry.source_url.clone(),
        retrieved_at: entry.retrieved_at.clone().unwrap_or_default(),
        disclaimer: "Preliminary public-list-price estimate; not a provider invoice or billed amount. Contract, region, tier, discounts, taxes, and tool fees may differ.".into(),
        stale: matched.stale,
        catalog_age_days: matched.catalog_age_days,
    })
}

pub fn price_avoided_input_tokens(
    catalog: &PricingCatalog,
    request: RawPublicEstimateRequest<'_>,
) -> Result<RawPublicEstimate, BillingError> {
    let matched = find_entry(
        catalog,
        request.harness,
        request.provider,
        request.model,
        request.method,
        request.request_input_tokens,
    )?;
    let entry = matched.entry;
    let rate = match request.basis {
        "input" => entry.rates.input_microunits_per_million,
        "cache_read" => entry.rates.cache_read_microunits_per_million,
        _ => {
            return Err(BillingError::PricingUnavailable(
                "pricing basis must be input or cache_read".into(),
            ));
        }
    }
    .ok_or_else(|| {
        BillingError::PricingUnavailable(format!("catalog has no {} rate", request.basis))
    })?;
    let numerator = u128::from(request.avoided_tokens)
        .checked_mul(u128::from(rate))
        .ok_or(BillingError::ArithmeticOverflow)?;
    let savings_microunits = u64::try_from(numerator.div_ceil(1_000_000))
        .map_err(|_| BillingError::ArithmeticOverflow)?;
    Ok(RawPublicEstimate {
        classification: "raw_public_estimate".into(),
        preliminary: true,
        potential: true,
        avoided_input_tokens_estimated: request.avoided_tokens,
        pricing_basis: request.basis.into(),
        harness: request.harness.into(),
        provider: request.provider.into(),
        model: request.model.into(),
        method: request.method.into(),
        currency: entry.currency.clone(),
        savings_microunits,
        price_table_identity: catalog.identity.clone(),
        entry_version: entry.version.clone(),
        source_url: entry.source_url.clone(),
        retrieved_at: entry.retrieved_at.clone().unwrap_or_default(),
        disclaimer: "Preliminary potential savings from estimated avoided tool-output tokens priced as future model input; not usage, an invoice, or a billed amount.".into(),
        stale: matched.stale,
        catalog_age_days: matched.catalog_age_days,
    })
}

/// Identity and price of one *single-sided* usage observation.
///
/// [`price_receipt`] prices a baseline/delivered pair and reports a saving.
/// An imported provider request has no baseline, and inventing a zero one
/// would turn "we observed one request" into "we saved its whole cost". This
/// returns the amount alone, with the catalog identity that produced it, so an
/// estimate stays reproducible after the catalog moves on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SingleUsagePrice {
    pub currency: String,
    pub microunits: u64,
    pub price_table_identity: String,
    pub entry_version: String,
    pub stale: bool,
    pub catalog_age_days: Option<u32>,
}

/// The catalog coordinates of one usage observation.
#[derive(Clone, Copy, Debug)]
pub struct SingleUsageRequest<'a> {
    pub harness: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub method: &'a str,
    /// Actual priced-request input, not the model's context capacity.
    pub request_input_tokens: Option<u64>,
    pub usage: ProviderTokenUsage,
    pub currency: &'a str,
}

/// Price one normalized usage observation against the catalog.
///
/// Every hard failure mode — unknown model, unknown method, a nonzero dimension
/// with no rate, a missing context tier, an expired `valid_until`, arithmetic
/// overflow — comes back as a [`BillingError`] with its reason. Soft catalog
/// staleness past `max_age_days` succeeds with `stale = true`.
pub fn price_single_usage(
    catalog: &PricingCatalog,
    request: SingleUsageRequest<'_>,
) -> Result<SingleUsagePrice, BillingError> {
    let matched = find_entry(
        catalog,
        request.harness,
        request.provider,
        request.model,
        request.method,
        request.request_input_tokens,
    )?;
    let entry = matched.entry;
    if entry.currency != request.currency {
        return Err(BillingError::PricingUnavailable(format!(
            "catalog currency {} does not match reported currency {}",
            entry.currency, request.currency
        )));
    }
    Ok(SingleUsagePrice {
        currency: entry.currency.clone(),
        microunits: price_usage(request.usage, entry.rates)?,
        price_table_identity: catalog.identity.clone(),
        entry_version: entry.version.clone(),
        stale: matched.stale,
        catalog_age_days: matched.catalog_age_days,
    })
}

pub fn receipt_payload_hash(receipt: &ProviderEconomicReceipt) -> Result<String, BillingError> {
    let bytes = serde_json::to_vec(receipt)
        .map_err(|error| BillingError::InvalidReceipt(error.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

/// Результат поиска активной записи каталога с флагом мягкого устаревания.
struct MatchedEntry<'a> {
    entry: &'a PricingEntry,
    stale: bool,
    catalog_age_days: Option<u32>,
}

/// Проверяет, пересекаются ли два включительных интервала дат `[s1, e1]` и `[s2, e2]`.
fn windows_overlap(s1: i64, e1: Option<i64>, s2: i64, e2: Option<i64>) -> bool {
    let end1 = e1.unwrap_or(i64::MAX);
    let end2 = e2.unwrap_or(i64::MAX);
    s1 <= end2 && s2 <= end1
}

fn entry_date_window(entry: &PricingEntry) -> Option<(i64, Option<i64>)> {
    let start = date_to_unix_days(&entry.effective_at)?;
    let end = match entry.valid_until.as_deref() {
        Some(value) => Some(date_to_unix_days(value)?),
        None => None,
    };
    Some((start, end))
}

type ResolvableNameKey = (String, String, String, String);
type DateWindow = (i64, Option<i64>);

fn validate_catalog(catalog: &PricingCatalog) -> Result<(), BillingError> {
    if catalog.schema_version != PRICING_CATALOG_SCHEMA_VERSION {
        return Err(BillingError::InvalidCatalog(format!(
            "schema_version must be {PRICING_CATALOG_SCHEMA_VERSION}"
        )));
    }
    // Допускаем до 384 символов для составного идентификатора слоёв (builtin + local@sha256 + override@sha256).
    if !valid_identifier(&catalog.identity, 384)
        || date_to_unix_days(&catalog.retrieved_at).is_none()
        || catalog.entries.len() > 2048
    {
        return Err(BillingError::InvalidCatalog(
            "invalid identity or too many entries".into(),
        ));
    }
    let mut seen_versions = BTreeSet::new();
    // Карта активных окон по нормализованному имени модели/алиаса для проверки непересечения дат.
    let mut name_windows: BTreeMap<ResolvableNameKey, Vec<DateWindow>> = BTreeMap::new();
    for entry in &catalog.entries {
        let Some((effective_days, valid_until_days)) = entry_date_window(entry) else {
            return Err(BillingError::InvalidCatalog(format!(
                "invalid entry {}",
                entry.version
            )));
        };
        if !valid_identifier(&entry.version, 128)
            || !valid_identifier(&entry.harness, 64)
            || !valid_identifier(&entry.provider, 64)
            || !valid_identifier(&entry.model, 128)
            || !valid_identifier(&entry.method, 64)
            || !valid_identifier(&entry.currency, 8)
            || entry
                .retrieved_at
                .as_deref()
                .is_none_or(|date| date_to_unix_days(date).is_none())
            || entry.max_age_days.is_some_and(|days| days == 0)
            || valid_until_days.is_some_and(|end| effective_days > end)
            || entry
                .min_context_tokens
                .zip(entry.max_context_tokens_exclusive)
                .is_some_and(|(minimum, maximum)| minimum >= maximum)
            || entry.unit != "per_1m_tokens"
            || !entry.source_url.starts_with("https://")
        {
            return Err(BillingError::InvalidCatalog(format!(
                "invalid entry {}",
                entry.version
            )));
        }
        if !entry
            .aliases
            .iter()
            .all(|alias| valid_identifier(alias, 128))
        {
            return Err(BillingError::InvalidCatalog(format!(
                "invalid alias in {}",
                entry.version
            )));
        }
        if !seen_versions.insert(entry.version.clone()) {
            return Err(BillingError::InvalidCatalog(format!(
                "duplicate pricing entry version {}",
                entry.version
            )));
        }
        // Дедуплицируем регистровые варианты имени внутри одной записи перед межзаписной проверкой.
        let entry_names = std::iter::once(&entry.model)
            .chain(entry.aliases.iter())
            .map(|name| name.to_ascii_lowercase())
            .collect::<BTreeSet<_>>();
        for name_lower in entry_names {
            let bucket = name_windows
                .entry((
                    entry.harness.clone(),
                    entry.provider.clone(),
                    entry.method.clone(),
                    name_lower.clone(),
                ))
                .or_default();
            if bucket.iter().any(|&(prev_start, prev_end)| {
                windows_overlap(effective_days, valid_until_days, prev_start, prev_end)
            }) {
                return Err(BillingError::InvalidCatalog(format!(
                    "overlapping model or alias {name_lower} for {}/{}/{}",
                    entry.harness, entry.provider, entry.method
                )));
            }
            bucket.push((effective_days, valid_until_days));
        }
    }
    Ok(())
}

fn price_usage(usage: ProviderTokenUsage, rates: TokenRates) -> Result<u64, BillingError> {
    let categories = [
        (
            "input",
            usage.input_tokens,
            rates.input_microunits_per_million,
        ),
        (
            "output",
            usage.output_tokens,
            rates.output_microunits_per_million,
        ),
        (
            "cache_read",
            usage.cache_read_tokens,
            rates.cache_read_microunits_per_million,
        ),
        (
            "cache_write",
            usage.cache_write_tokens,
            rates
                .cache_write_microunits_per_million
                .or(rates.cache_write_30m_microunits_per_million),
        ),
        (
            "cache_write_5m",
            usage.cache_write_5m_tokens,
            rates.cache_write_5m_microunits_per_million,
        ),
        (
            "cache_write_1h",
            usage.cache_write_1h_tokens,
            rates.cache_write_1h_microunits_per_million,
        ),
    ];
    categories
        .into_iter()
        .try_fold(0_u64, |total, (name, tokens, rate)| {
            if tokens == 0 {
                return Ok(total);
            }
            let rate = rate.ok_or_else(|| {
                BillingError::PricingUnavailable(format!("catalog has no {name} rate"))
            })?;
            let numerator = u128::from(tokens)
                .checked_mul(u128::from(rate))
                .ok_or(BillingError::ArithmeticOverflow)?;
            let rounded = numerator.div_ceil(1_000_000);
            let amount = u64::try_from(rounded).map_err(|_| BillingError::ArithmeticOverflow)?;
            total
                .checked_add(amount)
                .ok_or(BillingError::ArithmeticOverflow)
        })
}

fn signed_difference(baseline: u64, delivered: u64) -> Result<i64, BillingError> {
    let baseline = i128::from(baseline);
    let delivered = i128::from(delivered);
    i64::try_from(baseline - delivered).map_err(|_| BillingError::ArithmeticOverflow)
}

/// Регистронезависимое сопоставление имени модели или её документированного алиаса.
fn model_matches(entry: &PricingEntry, model: &str) -> bool {
    entry.model.eq_ignore_ascii_case(model)
        || entry
            .aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(model))
}

fn entry_staleness(entry: &PricingEntry, current_days: i64) -> (bool, Option<u32>) {
    let retrieved_days = entry.retrieved_at.as_deref().and_then(date_to_unix_days);
    let age_days = retrieved_days
        .and_then(|retrieved| u32::try_from(current_days.saturating_sub(retrieved).max(0)).ok());
    let stale = entry.max_age_days.is_some_and(|max_age| {
        retrieved_days.is_none_or(|retrieved| {
            current_days > retrieved.saturating_add(i64::try_from(max_age).unwrap_or(i64::MAX))
        })
    });
    (stale, age_days)
}

fn find_entry<'a>(
    catalog: &'a PricingCatalog,
    harness: &str,
    provider: &str,
    model: &str,
    method: &str,
    request_input_tokens: Option<u64>,
) -> Result<MatchedEntry<'a>, BillingError> {
    find_entry_at(
        catalog,
        harness,
        provider,
        model,
        method,
        request_input_tokens,
        current_unix_days(),
    )
}

/// Подбирает единственную активную запись каталога на конкретный день `current_days`.
fn find_entry_at<'a>(
    catalog: &'a PricingCatalog,
    harness: &str,
    provider: &str,
    model: &str,
    method: &str,
    request_input_tokens: Option<u64>,
    current_days: i64,
) -> Result<MatchedEntry<'a>, BillingError> {
    let matches = catalog
        .entries
        .iter()
        .filter(|entry| {
            entry.harness == harness
                && entry.provider == provider
                && entry.method == method
                && model_matches(entry, model)
        })
        .collect::<Vec<_>>();
    if matches.is_empty() {
        return Err(BillingError::PricingUnavailable(format!(
            "no exact catalog entry for harness={harness} provider={provider} model={model} method={method}"
        )));
    }

    let mut active = Vec::new();
    let mut expired: Vec<(&PricingEntry, i64)> = Vec::new();
    let mut future: Vec<(&PricingEntry, i64)> = Vec::new();

    for entry in matches {
        let Some((effective_days, valid_until_days)) = entry_date_window(entry) else {
            return Err(BillingError::PricingUnavailable(format!(
                "catalog entry {} has invalid effective date metadata",
                entry.version
            )));
        };
        if let Some(expiry_days) =
            valid_until_days.filter(|&expiry_days| current_days > expiry_days)
        {
            expired.push((entry, expiry_days));
        } else if current_days < effective_days {
            future.push((entry, effective_days));
        } else {
            active.push(entry);
        }
    }

    let entry = match active.as_slice() {
        [entry] => *entry,
        [] => {
            if let Some((latest_expired, _)) = expired.iter().max_by_key(|(_, day)| *day) {
                return Err(BillingError::PricingUnavailable(format!(
                    "catalog entry {} expired on {}",
                    latest_expired.version,
                    latest_expired.valid_until.as_deref().unwrap_or_default()
                )));
            }
            if let Some((earliest_future, _)) = future.iter().min_by_key(|(_, day)| *day) {
                return Err(BillingError::PricingUnavailable(format!(
                    "catalog entry {} is not effective until {}",
                    earliest_future.version, earliest_future.effective_at
                )));
            }
            return Err(BillingError::PricingUnavailable(format!(
                "no active catalog entry for harness={harness} provider={provider} model={model} method={method}"
            )));
        }
        _ => {
            return Err(BillingError::PricingUnavailable(
                "model alias resolves to multiple active catalog entries".into(),
            ));
        }
    };

    if entry.min_context_tokens.is_some() || entry.max_context_tokens_exclusive.is_some() {
        let context = request_input_tokens.ok_or_else(|| {
            BillingError::PricingUnavailable(format!(
                "catalog entry {} requires explicit request_input_tokens (actual priced-request input, not model capacity)",
                entry.version
            ))
        })?;
        if entry
            .min_context_tokens
            .is_some_and(|minimum| context < minimum)
            || entry
                .max_context_tokens_exclusive
                .is_some_and(|maximum| context >= maximum)
        {
            return Err(BillingError::PricingUnavailable(format!(
                "request_input_tokens={context} does not match catalog entry {}",
                entry.version
            )));
        }
    }

    let (stale, catalog_age_days) = entry_staleness(entry, current_days);
    Ok(MatchedEntry {
        entry,
        stale,
        catalog_age_days,
    })
}

/// Дата верификации встроенного каталога; тестовые сборки фиксируют часы на этом дне.
#[cfg(any(test, feature = "pricing-test-clock"))]
const BUILTIN_CATALOG_RETRIEVED_AT: &str = "2026-12-24";

fn current_unix_days() -> i64 {
    // В тестах время фиксируется на дате каталога, чтобы CI оставался детерминированным;
    // в продакшене используется системное время с мягкой пометкой `stale`.
    #[cfg(any(test, feature = "pricing-test-clock"))]
    {
        date_to_unix_days(BUILTIN_CATALOG_RETRIEVED_AT).unwrap_or(0)
    }
    #[cfg(not(any(test, feature = "pricing-test-clock")))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |duration| {
                i64::try_from(duration.as_secs() / 86_400).unwrap_or(i64::MAX)
            })
    }
}

fn date_to_unix_days(value: &str) -> Option<i64> {
    // Строго требуем формат `YYYY-MM-DD`: ровно 10 ASCII-байт с дефисами на позициях 4 и 7.
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes[..4].iter().all(u8::is_ascii_digit)
        || !bytes[5..7].iter().all(u8::is_ascii_digit)
        || !bytes[8..10].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let year = value[..4].parse::<i64>().ok()?;
    let month = value[5..7].parse::<i64>().ok()?;
    let day = value[8..10].parse::<i64>().ok()?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let leap_year =
        year.rem_euclid(4) == 0 && (year.rem_euclid(100) != 0 || year.rem_euclid(400) == 0);
    let days_in_month = match month {
        2 if leap_year => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if !(1..=days_in_month).contains(&day) {
        return None;
    }
    let adjusted_year = year - i64::from(month <= 2);
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year - era * 400;
    let shifted_month = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}

fn valid_identifier(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value.is_ascii()
        && !value.chars().any(char::is_control)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt(model: &str) -> ProviderEconomicReceipt {
        ProviderEconomicReceipt {
            receipt_id: "provider-receipt-1".into(),
            source: "provider-api".into(),
            observed_at_ms: 1,
            harness: "codex".into(),
            provider: "openai".into(),
            model: model.into(),
            method: "standard_short_context_lte_272k".into(),
            currency: "USD".into(),
            request_input_tokens: Some(100_000),
            session_id: "private-session".into(),
            project_path: "/work/project".into(),
            baseline: ProviderTokenUsage {
                input_tokens: 1_000_000,
                output_tokens: 100_000,
                ..ProviderTokenUsage::default()
            },
            delivered: ProviderTokenUsage {
                input_tokens: 500_000,
                output_tokens: 50_000,
                ..ProviderTokenUsage::default()
            },
            actual_baseline_cost_microunits: None,
            actual_delivered_cost_microunits: None,
            enable_public_estimate: true,
        }
    }

    #[test]
    fn public_catalog_prices_exact_and_documented_aliases() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let exact = price_receipt(&catalog, &receipt("gpt-5.6-sol")).expect("exact price");
        let alias = price_receipt(&catalog, &receipt("gpt-5.6")).expect("documented alias");

        assert_eq!(exact.amount, alias.amount);
        // Пост-промо тариф gpt-5.6-sol с 2026-12-01: $5 input + $30 output (1M in + 100K out = $8.00).
        assert_eq!(exact.amount.baseline_microunits, 8_000_000);
        assert_eq!(exact.classification, "public_estimate");
        assert!(exact.preliminary);
        assert!(!exact.stale);
        assert_eq!(exact.catalog_age_days, Some(0));
        assert!(exact.disclaimer.contains("not a provider invoice"));
    }

    #[test]
    fn fable_versions_price_cache_reads_independently() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let mut request = receipt("claude-fable-5");
        request.harness = "claude_code".into();
        request.provider = "anthropic".into();
        request.method = "standard".into();
        request.baseline = ProviderTokenUsage {
            cache_read_tokens: 1_000_000,
            ..ProviderTokenUsage::default()
        };
        request.delivered = ProviderTokenUsage::default();
        let original = price_receipt(&catalog, &request).expect("Fable 5");
        request.model = "claude-fable-5-1".into();
        let updated = price_receipt(&catalog, &request).expect("Fable 5.1");
        assert_eq!(original.amount.baseline_microunits, 1_000_000);
        assert_eq!(updated.amount.baseline_microunits, 250_000);
        assert_eq!(original.classification, "public_estimate");
    }

    // 0.11.2: every current OpenAI Codex model prices in both context tiers, and the GPT-5.x
    // rows no longer invent a cache-write rate the official pages do not publish.
    #[test]
    fn current_codex_models_price_in_both_tiers_without_invented_cache_writes() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        for model in [
            "gpt-6-sol",
            "gpt-6-luna",
            "gpt-6-astra",
            "gpt-6",
            "gpt-5.6-sol",
            "gpt-5.6-terra",
            "gpt-5.6-luna",
            "gpt-5.5",
            "gpt-5.4",
        ] {
            let mut short = receipt(model);
            let priced = price_receipt(&catalog, &short)
                .map_err(|error| format!("{model} short context: {error}"))
                .expect("short-context price");
            assert!(priced.amount.baseline_microunits > 0, "{model}");
            short.method = "standard_long_context_gt_272k".into();
            short.request_input_tokens = Some(300_000);
            price_receipt(&catalog, &short)
                .map_err(|error| format!("{model} long context: {error}"))
                .expect("long-context price");
        }
        let mut mini = receipt("gpt-5.4-mini");
        mini.method = "standard".into();
        mini.request_input_tokens = None;
        price_receipt(&catalog, &mini).expect("gpt-5.4-mini");

        for model in ["gpt-5.5", "gpt-5.4", "gpt-5.4-mini"] {
            let rows = catalog
                .entries
                .iter()
                .filter(|entry| entry.model == model)
                .collect::<Vec<_>>();
            assert!(!rows.is_empty(), "{model}");
            assert!(
                rows.iter()
                    .all(|entry| entry.rates.cache_write_microunits_per_million.is_none()),
                "{model} must not carry an unpublished cache-write rate"
            );
        }
    }

    // 0.11.2: the embedded catalog carries the identity the constant advertises.
    #[test]
    fn builtin_catalog_identity_matches_the_advertised_constant() {
        let catalog = builtin_pricing_catalog().expect("catalog"); // 0.11.2
        assert_eq!(catalog.identity, BUILTIN_PRICING_CATALOG_IDENTITY); // 0.11.2
    }

    // 0.11.2: a config selecting claude-opus-5-5 prices at Opus 5.5 rates, never Opus 5.
    #[test]
    fn opus_5_5_config_model_resolves_to_its_own_row() {
        let catalog = builtin_pricing_catalog().expect("catalog"); // 0.11.2
        let estimate = |model, basis| {
            // 0.11.2: same request shape as `hzr stats` price_scope
            price_avoided_input_tokens(
                &catalog,
                RawPublicEstimateRequest {
                    harness: "claude_code",
                    provider: "anthropic",
                    model,
                    method: "standard",
                    request_input_tokens: None,
                    basis,
                    avoided_tokens: 1_000_000,
                },
            )
        };
        let opus_5_5 = estimate("claude-opus-5-5", "input").expect("Opus 5.5"); // 0.11.2
        assert_eq!(opus_5_5.savings_microunits, 4_000_000); // 0.11.2: $4 / MTok input
        assert_eq!(
            opus_5_5.entry_version,
            "anthropic-claude-opus-5.5-standard-2026-09-26"
        );
        assert_eq!(opus_5_5.retrieved_at, "2026-12-24");
        assert_eq!(
            opus_5_5.source_url,
            "https://platform.claude.com/docs/en/about-claude/pricing"
        ); // 0.11.2
        let cached = estimate("claude-opus-5-5", "cache_read").expect("Opus 5.5 cache"); // 0.11.2
        assert_eq!(cached.savings_microunits, 200_000); // 0.11.2: 0.05x input
        let dotted = estimate("claude-opus-5.5", "input").expect("dotted alias"); // 0.11.2
        assert_eq!(dotted.entry_version, opus_5_5.entry_version); // 0.11.2
        let opus_5 = estimate("claude-opus-5", "input").expect("Opus 5"); // 0.11.2
        assert_eq!(opus_5.savings_microunits, 5_000_000); // 0.11.2
    }

    // Документированные API ID и алиасы разрешаются в активные записи; выведенные модели отклоняются.
    #[test]
    fn documented_api_ids_resolve_to_current_rows() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let entry = |harness, provider, model, method| {
            find_entry(&catalog, harness, provider, model, method, None)
                .map(|matched| matched.entry.version.clone())
        };
        assert_eq!(
            entry(
                "claude_code",
                "anthropic",
                "claude-haiku-4-5-20251001",
                "standard"
            )
            .expect("dated Haiku 4.5 ID"),
            entry("claude_code", "anthropic", "claude-haiku-4-5", "standard").expect("Haiku 4.5")
        );
        for model in [
            "claude-sonnet-5",
            "claude-fable-5-1",
            "claude-opus-4-8",
            "claude-opus-4-5-20251101",
        ] {
            assert!(
                entry("claude_code", "anthropic", model, "standard").is_ok(),
                "{model}"
            );
        }
        // Claude Sonnet 4.5 выведена из эксплуатации 2026-11-30 и должна закрываться с ошибкой.
        assert!(
            entry(
                "claude_code",
                "anthropic",
                "claude-sonnet-4-5-20250929",
                "standard"
            )
            .expect_err("retired Sonnet 4.5")
            .to_string()
            .contains("expired on 2026-11-30")
        );
        assert_eq!(
            entry("openai_compatible", "deepseek", "deepseek-v4-flash", "peak")
                .expect("legacy DeepSeek Flash name"),
            "deepseek-flash-peak-2026-09-26"
        );
    }

    #[test]
    fn unknown_model_or_method_never_falls_back() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        assert!(matches!(
            price_receipt(&catalog, &receipt("unknown-model")),
            Err(BillingError::PricingUnavailable(_))
        ));
        assert!(price_receipt(&catalog, &receipt("gpt-5.6-sol-2099-01-01")).is_err());
        let mut unknown_method = receipt("gpt-5.6-sol");
        unknown_method.method = "subscription".into();
        assert!(price_receipt(&catalog, &unknown_method).is_err());
    }

    #[test]
    fn user_catalog_replaces_only_an_exact_pricing_key() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("pricing.json");
        let mut override_catalog = PricingCatalog {
            schema_version: 1,
            identity: "customer-contract-2026-v1".into(),
            retrieved_at: "2026-09-05".into(),
            max_age_days: Some(30),
            entries: vec![builtin_pricing_catalog().expect("builtin").entries[0].clone()],
        };
        override_catalog.entries[0]
            .rates
            .input_microunits_per_million = Some(1);
        std::fs::write(&path, serde_json::to_vec(&override_catalog).expect("json"))
            .expect("write override");

        let merged = load_pricing_catalog(Some(&path)).expect("merged");
        let estimate = price_receipt(&merged, &receipt("gpt-5.6-sol")).expect("override price");

        assert!(
            estimate
                .price_table_identity
                .contains("customer-contract-2026-v1")
        );
        // 1M input по 1 microunit + 100K output по $30/1M = 3_000_001 microunits.
        assert_eq!(estimate.amount.baseline_microunits, 3_000_001);
    }

    #[test]
    fn explicit_missing_override_is_an_error() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("missing-pricing.json");

        assert!(matches!(
            load_pricing_catalog(Some(&path)),
            Err(BillingError::CatalogRead { .. })
        ));
    }

    #[test]
    fn pricing_override_read_is_size_bounded_before_parsing() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("oversized-pricing.json");
        std::fs::write(&path, vec![b' '; PRICING_OVERRIDE_MAX_BYTES as usize + 1])
            .expect("oversized override");

        assert!(matches!(
            load_pricing_catalog(Some(&path)),
            Err(BillingError::CatalogTooLarge { max_bytes, .. })
                if max_bytes == PRICING_OVERRIDE_MAX_BYTES
        ));
    }

    #[test]
    fn raw_estimate_uses_selected_input_basis_and_native_currency() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let estimate = price_avoided_input_tokens(
            &catalog,
            RawPublicEstimateRequest {
                harness: "openai_compatible",
                provider: "alibaba_model_studio",
                model: "qwen3.5-plus",
                method: "global_standard_0_128k",
                request_input_tokens: Some(100_000),
                basis: "input",
                avoided_tokens: 1_000_000,
            },
        )
        .expect("raw estimate");

        assert_eq!(estimate.classification, "raw_public_estimate");
        assert_eq!(estimate.currency, "CNY");
        assert_eq!(estimate.savings_microunits, 800_000);
        assert!(estimate.disclaimer.contains("not usage"));
    }

    #[test]
    fn xai_context_tiers_require_explicit_matching_evidence() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let estimate = |method, context| {
            price_avoided_input_tokens(
                &catalog,
                RawPublicEstimateRequest {
                    harness: "openai_compatible",
                    provider: "xai",
                    model: "grok-4.6",
                    method,
                    request_input_tokens: context,
                    basis: "input",
                    avoided_tokens: 1_000_000,
                },
            )
        };

        assert!(estimate("standard_short_context_lt_200k", None).is_err());
        assert_eq!(
            estimate("standard_short_context_lt_200k", Some(199_999))
                .expect("short tier")
                .savings_microunits,
            2_000_000
        );
        assert_eq!(
            estimate("standard_short_context_lt_200k", Some(199_999))
                .expect("short tier source")
                .source_url,
            "https://docs.x.ai/developers/pricing"
        );
        assert!(estimate("standard_short_context_lt_200k", Some(200_000)).is_err());
        assert_eq!(
            estimate("standard_long_context_gte_200k", Some(200_000))
                .expect("long tier")
                .savings_microunits,
            4_000_000
        );
    }

    #[test]
    fn openai_long_context_multiplier_is_explicit_and_bounded() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let mut short = receipt("gpt-5.6-sol");
        short.request_input_tokens = None;
        assert!(price_receipt(&catalog, &short).is_err());
        short.request_input_tokens = Some(272_000);
        assert_eq!(
            price_receipt(&catalog, &short)
                .expect("short tier")
                .amount
                .baseline_microunits,
            8_000_000
        );
        short.request_input_tokens = Some(272_001);
        assert!(price_receipt(&catalog, &short).is_err());

        let mut long = short;
        long.method = "standard_long_context_gt_272k".into();
        assert_eq!(
            price_receipt(&catalog, &long)
                .expect("long tier")
                .amount
                .baseline_microunits,
            14_500_000
        );
    }

    #[test]
    fn missing_cache_rate_is_unavailable_instead_of_zero() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let mut value = receipt("gpt-5.3-codex");
        value.method = "standard".into();
        value.request_input_tokens = None;
        assert_eq!(
            price_receipt(&catalog, &value)
                .expect("GPT-5.3 Codex source")
                .source_url,
            "https://developers.openai.com/api/docs/models/gpt-5.3-codex"
        );
        value.baseline.cache_write_5m_tokens = 10;

        let error = price_receipt(&catalog, &value).expect_err("missing rate");

        assert!(error.to_string().contains("cache_write_5m"));
    }

    #[test]
    fn generic_cache_write_is_distinct_from_anthropic_ttl_dimensions() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let mut openai = receipt("gpt-5.6-sol");
        openai.baseline = ProviderTokenUsage {
            cache_write_tokens: 1_000_000,
            ..ProviderTokenUsage::default()
        };
        openai.delivered = ProviderTokenUsage::default();
        assert_eq!(
            price_receipt(&catalog, &openai)
                .expect("OpenAI generic cache write")
                .amount
                .baseline_microunits,
            6_250_000
        );

        openai.baseline.cache_write_tokens = 0;
        openai.baseline.cache_write_5m_tokens = 1;
        assert!(
            price_receipt(&catalog, &openai)
                .expect_err("OpenAI has no Anthropic 5m cache-write dimension")
                .to_string()
                .contains("cache_write_5m")
        );
    }

    #[test]
    fn qwen_input_band_prices_explicit_cache_create_and_read() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let mut qwen = receipt("qwen3.5-plus");
        qwen.harness = "openai_compatible".into();
        qwen.provider = "alibaba_model_studio".into();
        qwen.method = "global_standard_0_128k".into();
        qwen.currency = "CNY".into();
        qwen.baseline = ProviderTokenUsage {
            cache_read_tokens: 1_000_000,
            cache_write_tokens: 1_000_000,
            ..ProviderTokenUsage::default()
        };
        qwen.delivered = ProviderTokenUsage::default();

        let estimate = price_receipt(&catalog, &qwen).expect("Qwen cache rates");
        assert_eq!(estimate.amount.baseline_microunits, 1_080_000);
        assert_eq!(
            estimate.source_url,
            "https://help.aliyun.com/en/model-studio/qwen3-5-plus"
        );
    }

    #[test]
    fn receipt_hash_is_stable_and_excludes_plaintext_from_result() {
        let value = receipt("gpt-5.6-sol");
        let first = receipt_payload_hash(&value).expect("hash");
        let second = receipt_payload_hash(&value).expect("hash");

        assert_eq!(first, second);
        assert_eq!(first.len(), 64);
        assert!(!first.contains("private-session"));
    }

    #[test]
    fn receipt_observation_time_has_bounded_past_and_future_skew() {
        let now_ms = 2_000_000_000_000;
        let mut value = receipt("gpt-5.6-sol");
        value.observed_at_ms = now_ms;
        validate_receipt_observed_at(&value, now_ms).expect("current receipt");

        value.observed_at_ms = now_ms + PROVIDER_RECEIPT_MAX_FUTURE_SKEW_MS;
        validate_receipt_observed_at(&value, now_ms).expect("boundary future skew");
        value.observed_at_ms += 1;
        assert!(
            validate_receipt_observed_at(&value, now_ms)
                .expect_err("excessive future skew")
                .to_string()
                .contains("future clock skew")
        );

        value.observed_at_ms = now_ms - PROVIDER_RECEIPT_MAX_AGE_MS;
        validate_receipt_observed_at(&value, now_ms).expect("boundary receipt age");
        value.observed_at_ms -= 1;
        assert!(
            validate_receipt_observed_at(&value, now_ms)
                .expect_err("excessive receipt age")
                .to_string()
                .contains("older than")
        );

        value.observed_at_ms = 0;
        assert!(validate_receipt_observed_at(&value, now_ms).is_err());
    }

    #[test]
    fn expired_promotional_price_fails_closed() {
        let mut catalog = builtin_pricing_catalog().expect("catalog");
        // Оставляем только истёкшую запись для модели, чтобы проверить отказ без преемника.
        catalog.entries.retain(|entry| entry.model != "gpt-5.6-sol");
        let mut expired = builtin_pricing_catalog().expect("catalog").entries[0].clone();
        expired.effective_at = "2019-01-01".into();
        expired.valid_until = Some("2020-01-01".into());
        catalog.entries.insert(0, expired);

        let error = price_receipt(&catalog, &receipt("gpt-5.6-sol"))
            .expect_err("expired entry must not price usage");

        assert!(error.to_string().contains("expired on 2020-01-01"));
    }

    #[test]
    fn future_prices_fail_closed_and_stale_prices_degrade_gracefully() {
        let mut future = builtin_pricing_catalog().expect("catalog");
        future.entries.retain(|entry| entry.model != "gpt-5.6-sol");
        let mut upcoming = builtin_pricing_catalog().expect("catalog").entries[0].clone();
        upcoming.effective_at = "2099-01-01".into();
        future.entries.insert(0, upcoming);
        assert!(
            price_receipt(&future, &receipt("gpt-5.6-sol"))
                .expect_err("future price")
                .to_string()
                .contains("not effective")
        );

        // Устаревший по max_age_days, но не истёкший по valid_until тариф оценивается мягко с stale=true.
        let mut stale = builtin_pricing_catalog().expect("catalog");
        stale.entries[0].retrieved_at = Some("2020-01-01".into());
        stale.entries[0].max_age_days = Some(1);
        let estimate = price_receipt(&stale, &receipt("gpt-5.6-sol"))
            .expect("stale price must succeed gracefully");
        assert!(estimate.stale);
        assert!(estimate.catalog_age_days.is_some_and(|days| days > 1_000));
        assert_eq!(estimate.amount.baseline_microunits, 8_000_000);
    }

    #[test]
    fn merged_override_revalidates_aliases_against_builtins() {
        let directory = tempfile::tempdir().expect("temp directory");
        let path = directory.path().join("pricing.json");
        let builtin = builtin_pricing_catalog().expect("builtin");
        let mut colliding = builtin.entries[0].clone();
        colliding.model = "customer-model".into();
        colliding.aliases = vec!["gpt-5.6-sol".into()];
        let override_catalog = PricingCatalog {
            schema_version: PRICING_CATALOG_SCHEMA_VERSION,
            identity: "customer-collision-v1".into(),
            retrieved_at: "2026-09-05".into(),
            max_age_days: Some(30),
            entries: vec![colliding],
        };
        std::fs::write(
            &path,
            serde_json::to_vec(&override_catalog).expect("override JSON"),
        )
        .expect("write override");

        assert!(matches!(
            load_pricing_catalog(Some(&path)),
            Err(BillingError::InvalidCatalog(_))
        ));
    }

    // 1.1.0: the test clock follows the catalog it was pinned to.
    #[test]
    fn test_clock_is_the_builtin_catalog_retrieval_day() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        assert_eq!(catalog.retrieved_at, BUILTIN_CATALOG_RETRIEVED_AT);
    }

    // 0.12.2: rows added when the catalog was re-verified on 2026-11-05.
    #[test]
    fn catalog_2026_11_05_prices_new_models_and_drops_unverifiable_rows() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let estimate = |harness: &str,
                        provider: &str,
                        model: &str,
                        method: &str,
                        input: Option<u64>,
                        basis: &str| {
            price_avoided_input_tokens(
                &catalog,
                RawPublicEstimateRequest {
                    harness,
                    provider,
                    model,
                    method,
                    request_input_tokens: input,
                    basis,
                    avoided_tokens: 1_000_000,
                },
            )
        };
        let sonnet = |basis| {
            estimate(
                "claude_code",
                "anthropic",
                "claude-sonnet-5.5",
                "standard",
                None,
                basis,
            )
            .expect("Sonnet 5.5")
            .savings_microunits
        };
        assert_eq!(sonnet("input"), 2_000_000);
        assert_eq!(
            sonnet("cache_read"),
            100_000,
            "Sonnet 5.5 cache hits are 0.05x input"
        );

        let haiku = |method, input| {
            estimate(
                "claude_code",
                "anthropic",
                "claude-haiku-5-5",
                method,
                Some(input),
                "input",
            )
        };
        assert_eq!(
            haiku("standard_prompt_lte_100k", 100_000)
                .expect("Haiku 5.5 up to 100K")
                .savings_microunits,
            100_000
        );
        assert_eq!(
            haiku("standard_prompt_gt_100k", 100_001)
                .expect("Haiku 5.5 over 100K")
                .savings_microunits,
            500_000
        );
        assert!(haiku("standard_prompt_lte_100k", 100_001).is_err());

        let gpt = estimate(
            "codex",
            "openai",
            "gpt-6.1-sol",
            "standard_long_context_gt_272k",
            Some(300_000),
            "input",
        )
        .expect("GPT-6.1 Sol long context");
        assert_eq!(gpt.savings_microunits, 4_000_000);

        // Устаревший дата-суффиксный метод gemini-4-argon выведен 2026-12-15; активен через gemini-4-carbon/standard_paid.
        assert!(
            estimate(
                "gemini_cli",
                "google",
                "gemini-4-argon",
                "standard_paid_from_2026-12-01",
                None,
                "input"
            )
            .is_err()
        );
        // Deprecated with no verifiable list price: never estimated.
        for model in ["mistral-large-3", "mistral-medium-3.5"] {
            assert!(
                estimate(
                    "openai_compatible",
                    "mistral",
                    model,
                    "standard_usd_non_regional",
                    None,
                    "input"
                )
                .is_err(),
                "{model}"
            );
        }
    }

    // Проверка моделей и тарифов, верифицированных и добавленных в каталог 2026-12-24.
    #[test]
    fn catalog_2026_12_24_prices_verified_models_and_delegation_providers() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        assert_eq!(catalog.max_age_days, Some(90));

        let raw = |harness: &str,
                   provider: &str,
                   model: &str,
                   method: &str,
                   input: Option<u64>,
                   basis: &str| {
            price_avoided_input_tokens(
                &catalog,
                RawPublicEstimateRequest {
                    harness,
                    provider,
                    model,
                    method,
                    request_input_tokens: input,
                    basis,
                    avoided_tokens: 1_000_000,
                },
            )
        };

        // OpenAI GPT-6.3/6.2 Astra, Sol, Cyber и раздельные TTL записи кэша 30m/12h.
        assert_eq!(
            raw(
                "codex",
                "openai",
                "gpt-6.3-astra",
                "standard_short_context_lte_272k",
                Some(100_000),
                "input"
            )
            .expect("gpt-6.3-astra short")
            .savings_microunits,
            8_000_000
        );
        assert_eq!(
            raw(
                "codex",
                "openai",
                "gpt-6.3-astra",
                "standard_long_context_gt_272k",
                Some(300_000),
                "cache_read"
            )
            .expect("gpt-6.3-astra long cache_read")
            .savings_microunits,
            800_000
        );
        assert_eq!(
            raw(
                "codex",
                "openai",
                "gpt-6.2-sol",
                "standard_short_context_lte_272k",
                Some(50_000),
                "input"
            )
            .expect("gpt-6.2-sol short")
            .savings_microunits,
            2_000_000
        );
        assert_eq!(
            raw(
                "codex",
                "openai",
                "gpt-6.2-cyber",
                "standard_short_context_lte_272k",
                Some(50_000),
                "input"
            )
            .expect("gpt-6.2-cyber short")
            .savings_microunits,
            40_000_000
        );
        let astra_entry = find_entry(
            &catalog,
            "codex",
            "openai",
            "gpt-6.3-astra",
            "standard_short_context_lte_272k",
            Some(100_000),
        )
        .expect("gpt-6.3-astra entry")
        .entry;
        assert_eq!(
            astra_entry.rates.cache_write_30m_microunits_per_million,
            Some(10_000_000)
        );
        assert_eq!(
            astra_entry.rates.cache_write_12h_microunits_per_million,
            Some(20_000_000)
        );

        // Anthropic Opus/Sonnet 5.6, Fable/Mythos 5.2 и жизненный цикл 4.5.
        assert_eq!(
            raw(
                "claude_code",
                "anthropic",
                "claude-opus-5-6",
                "standard",
                None,
                "input"
            )
            .expect("Opus 5.6")
            .savings_microunits,
            4_000_000
        );
        assert_eq!(
            raw(
                "claude_code",
                "anthropic",
                "claude-sonnet-5.6",
                "standard",
                None,
                "cache_read"
            )
            .expect("Sonnet 5.6 dotted alias")
            .savings_microunits,
            100_000
        );
        assert_eq!(
            raw(
                "claude_code",
                "anthropic",
                "claude-fable-5-2",
                "standard",
                None,
                "input"
            )
            .expect("Fable 5.2")
            .savings_microunits,
            8_000_000
        );
        assert_eq!(
            raw(
                "claude_code",
                "anthropic",
                "claude-mythos-5-2",
                "standard",
                None,
                "cache_read"
            )
            .expect("Mythos 5.2")
            .savings_microunits,
            200_000
        );
        assert!(
            raw(
                "claude_code",
                "anthropic",
                "claude-sonnet-4-5",
                "standard",
                None,
                "input"
            )
            .is_err()
        );
        assert!(
            raw(
                "claude_code",
                "anthropic",
                "claude-opus-4-5",
                "standard",
                None,
                "input"
            )
            .is_ok()
        );

        // Google Gemini 4 (включая автороутинг gemini-4-argon -> gemini-4-carbon) и 3.5 Flash-Lite.
        assert_eq!(
            raw(
                "gemini_cli",
                "google",
                "gemini-4-argon",
                "standard_paid",
                None,
                "input"
            )
            .expect("Argon alias on Carbon")
            .savings_microunits,
            4_000_000
        );
        assert_eq!(
            raw(
                "gemini_cli",
                "google",
                "gemini-4-neon",
                "batch_paid",
                None,
                "input"
            )
            .expect("Neon batch")
            .savings_microunits,
            1_500_000
        );
        assert_eq!(
            raw(
                "gemini_cli",
                "google",
                "gemini-4-hydrogen",
                "standard_paid",
                None,
                "cache_read"
            )
            .expect("Hydrogen cache_read")
            .savings_microunits,
            75_000
        );
        assert_eq!(
            raw(
                "gemini_cli",
                "google",
                "gemini-3.5-flash-lite",
                "standard_paid",
                None,
                "input"
            )
            .expect("Flash-Lite")
            .savings_microunits,
            300_000
        );

        // DeepSeek: регистронезависимый поиск алиасов V4.1-Flash-1214 и deepseek-v4.1-flash.
        for alias in [
            "deepseek-v4.1-flash",
            "DEEPSEEK-V4.1-FLASH",
            "DeepSeek-V4.1-Flash-1214",
            "deepseek-v4.1-flash-1214",
        ] {
            assert_eq!(
                raw(
                    "openai_compatible",
                    "deepseek",
                    alias,
                    "peak",
                    None,
                    "input"
                )
                .expect("DeepSeek case-insensitive alias")
                .savings_microunits,
                300_000,
                "{alias}"
            );
        }

        // Alibaba / Qwen CNY и International USD.
        let qwen4_cny = raw(
            "openai_compatible",
            "alibaba_model_studio",
            "qwen4-max",
            "global_standard",
            None,
            "input",
        )
        .expect("qwen4-max CNY");
        assert_eq!(qwen4_cny.currency, "CNY");
        assert_eq!(qwen4_cny.savings_microunits, 10_000_000);

        let qwen4_usd = raw(
            "openai_compatible",
            "alibaba_model_studio",
            "qwen4-max",
            "international_standard",
            None,
            "input",
        )
        .expect("qwen4-max USD");
        assert_eq!(qwen4_usd.currency, "USD");
        assert_eq!(qwen4_usd.savings_microunits, 1_500_000);

        assert_eq!(
            raw(
                "openai_compatible",
                "alibaba_model_studio",
                "qwen3.7-flash",
                "international_standard_0_32k",
                Some(16_000),
                "input"
            )
            .expect("qwen3.7-flash USD 0..32k")
            .savings_microunits,
            30_000
        );

        // Mistral Magistral и провайдеры делегирования (Z.AI, Moonshot, MiniMax).
        assert_eq!(
            raw(
                "openai_compatible",
                "mistral",
                "magistral-medium",
                "standard_usd_non_regional",
                None,
                "input"
            )
            .expect("Magistral Medium")
            .savings_microunits,
            2_000_000
        );
        assert_eq!(
            raw(
                "openai_compatible",
                "z_ai",
                "glm-5.4",
                "standard",
                None,
                "input"
            )
            .expect("GLM-5.4")
            .savings_microunits,
            1_400_000
        );
        assert_eq!(
            raw(
                "openai_compatible",
                "moonshot",
                "kimi-k3.1-pro",
                "standard",
                None,
                "input"
            )
            .expect("Kimi K3.1 Pro")
            .savings_microunits,
            2_000_000
        );
        assert_eq!(
            raw(
                "openai_compatible",
                "minimax",
                "MiniMax-M4",
                "standard",
                None,
                "cache_read"
            )
            .expect("MiniMax-M4 case-insensitive")
            .savings_microunits,
            50_000
        );
    }

    // Автоматический переход непересекающихся окон дат для Gemini 3.8/3.7 Flash 2026-12-31 -> 2027-01-01.
    #[test]
    fn date_windowed_rows_transition_cleanly_across_promo_boundary() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let dec_31 = date_to_unix_days("2026-12-31").expect("valid date");
        let jan_01 = date_to_unix_days("2027-01-01").expect("valid date");

        for model in ["gemini-3.8-flash", "gemini-3.7-flash"] {
            let promo_std = find_entry_at(
                &catalog,
                "gemini_cli",
                "google",
                model,
                "standard_paid",
                None,
                dec_31,
            )
            .expect("promo standard on Dec 31");
            assert_eq!(
                promo_std.entry.rates.input_microunits_per_million,
                Some(750_000)
            );
            assert!(!promo_std.stale);

            let post_std = find_entry_at(
                &catalog,
                "gemini_cli",
                "google",
                model,
                "standard_paid",
                None,
                jan_01,
            )
            .expect("post-promo standard on Jan 1");
            assert_eq!(
                post_std.entry.rates.input_microunits_per_million,
                Some(1_500_000)
            );
            assert_eq!(
                post_std.entry.rates.output_microunits_per_million,
                Some(7_500_000)
            );

            let post_batch = find_entry_at(
                &catalog,
                "gemini_cli",
                "google",
                model,
                "batch_paid",
                None,
                jan_01,
            )
            .expect("post-promo batch on Jan 1");
            assert_eq!(
                post_batch.entry.rates.input_microunits_per_million,
                Some(750_000)
            );
            assert_eq!(
                post_batch.entry.rates.output_microunits_per_million,
                Some(3_750_000)
            );
        }
    }

    // Валидатор допускает строго непересекающиеся окна дат и отклоняет пересекающиеся.
    #[test]
    fn validator_accepts_disjoint_windows_and_rejects_overlaps() {
        let builtin = builtin_pricing_catalog().expect("catalog");
        let base = builtin.entries[0].clone();

        let mut first = base.clone();
        first.version = "test-model-window-1".into();
        first.model = "test-windowed".into();
        first.aliases = vec![];
        first.effective_at = "2026-01-01".into();
        first.valid_until = Some("2026-06-30".into());

        let mut second = first.clone();
        second.version = "test-model-window-2".into();
        second.effective_at = "2026-07-01".into();
        second.valid_until = None;

        let valid = PricingCatalog {
            schema_version: PRICING_CATALOG_SCHEMA_VERSION,
            identity: "disjoint-windows-test".into(),
            retrieved_at: "2026-12-24".into(),
            max_age_days: Some(90),
            entries: vec![first.clone(), second.clone()],
        };
        assert!(validate_catalog(&valid).is_ok());

        // Пересечение на один граничный день 2026-06-30 должно отклоняться.
        second.effective_at = "2026-06-30".into();
        let overlapping = PricingCatalog {
            entries: vec![first, second],
            ..valid
        };
        assert!(matches!(
            validate_catalog(&overlapping),
            Err(BillingError::InvalidCatalog(_))
        ));
    }

    // Проверка CatalogFreshness: свежесть, мягкое устаревание и скорые истечения сроков.
    #[test]
    fn catalog_freshness_reports_fresh_stale_and_upcoming_expirations() {
        let catalog = builtin_pricing_catalog().expect("catalog");
        let fresh = catalog.freshness();
        assert!(!fresh.stale);
        assert_eq!(fresh.age_days, Some(0));
        assert!(fresh.active_entries > 0);
        // На 2026-12-24 должны подсветиться промо Gemini 3.8 Flash (7 дней) и Claude Opus 4.5 (29 дней).
        assert!(
            fresh
                .upcoming_expirations
                .iter()
                .any(|item| item.model == "gemini-3.8-flash" && item.days_remaining == 7)
        );
        assert!(
            fresh
                .upcoming_expirations
                .iter()
                .any(|item| item.model == "claude-opus-4-5" && item.days_remaining == 29)
        );

        let stale = catalog
            .freshness_at("2027-06-01")
            .expect("freshness at future date");
        assert!(stale.stale);
        assert_eq!(stale.age_days, Some(159));
    }

    // Слоистая загрузка каталога: встроенный < data_dir/pricing/catalog.json < user override.
    #[test]
    fn layered_catalog_loader_respects_priority_and_validates_json() {
        let directory = tempfile::tempdir().expect("temp directory");
        let data_dir = directory.path().join("data");
        let local_path = PricingCatalog::local_updated_path(&data_dir);
        std::fs::create_dir_all(local_path.parent().expect("parent")).expect("mkdir");

        let mut local_entry = builtin_pricing_catalog().expect("builtin").entries[0].clone();
        local_entry.rates.input_microunits_per_million = Some(4_500_000);
        let local_catalog = PricingCatalog {
            schema_version: PRICING_CATALOG_SCHEMA_VERSION,
            identity: "downloaded-catalog-2026-12-25".into(),
            retrieved_at: "2026-12-25".into(),
            max_age_days: Some(90),
            entries: vec![local_entry.clone()],
        };
        let local_json = serde_json::to_string(&local_catalog).expect("json");
        assert!(PricingCatalog::validate_json(&local_json).is_ok());
        std::fs::write(&local_path, &local_json).expect("write local catalog");

        let from_local = PricingCatalog::load_layered(&data_dir, None).expect("layered local");
        assert_eq!(
            price_avoided_input_tokens(
                &from_local,
                RawPublicEstimateRequest {
                    harness: "codex",
                    provider: "openai",
                    model: "gpt-5.6-sol",
                    method: "standard_short_context_lte_272k",
                    request_input_tokens: Some(100_000),
                    basis: "input",
                    avoided_tokens: 1_000_000,
                }
            )
            .expect("local layer rate")
            .savings_microunits,
            4_500_000
        );

        // Пользовательский override имеет приоритет выше локально загруженного каталога.
        let override_path = directory.path().join("user-override.json");
        let mut user_entry = local_entry;
        user_entry.rates.input_microunits_per_million = Some(3_250_000);
        let user_catalog = PricingCatalog {
            identity: "user-override-v1".into(),
            entries: vec![user_entry],
            ..local_catalog
        };
        std::fs::write(
            &override_path,
            serde_json::to_vec(&user_catalog).expect("user json"),
        )
        .expect("write user override");

        let from_override = PricingCatalog::load_layered(&data_dir, Some(&override_path))
            .expect("layered override");
        assert_eq!(
            price_avoided_input_tokens(
                &from_override,
                RawPublicEstimateRequest {
                    harness: "codex",
                    provider: "openai",
                    model: "gpt-5.6-sol",
                    method: "standard_short_context_lte_272k",
                    request_input_tokens: Some(100_000),
                    basis: "input",
                    avoided_tokens: 1_000_000,
                }
            )
            .expect("user override rate")
            .savings_microunits,
            3_250_000
        );

        // Повреждённый локальный каталог безопасно игнорируется с откатом к встроенному.
        std::fs::write(&local_path, "{corrupt json").expect("write corrupt");
        let fallback = PricingCatalog::load_layered(&data_dir, None).expect("fallback builtin");
        assert_eq!(fallback.identity, BUILTIN_PRICING_CATALOG_IDENTITY);
    }

    // `data/pricing/latest.json` обязан совпадать байт-в-байт со встроенным каталогом цен.
    #[test]
    fn latest_pricing_catalog_matches_builtin_byte_for_byte() {
        let builtin_bytes =
            include_bytes!("../../../data/pricing/public-api-pricing-2026-12-24-v1.json");
        let latest_bytes = include_bytes!("../../../data/pricing/latest.json");
        assert_eq!(
            latest_bytes.as_slice(),
            builtin_bytes.as_slice(),
            "data/pricing/latest.json must match the embedded pricing catalog byte-for-byte"
        );
    }

    // `date_to_unix_days` принимает только строгий формат `YYYY-MM-DD`.
    #[test]
    fn date_to_unix_days_enforces_strict_iso_format() {
        assert!(date_to_unix_days("2026-12-24").is_some());
        assert!(date_to_unix_days("2024-02-29").is_some());
        assert!(date_to_unix_days("2026-02-29").is_none());
        for malformed in [
            "2026-1-5",
            "2026-01-5",
            "2026-1-05",
            "+2026-01-05",
            "2026-+1-05",
            "2026-01-+5",
            "20260-01-05",
            "2026/01/05",
            " 2026-01-05",
            "2026-01-05 ",
        ] {
            assert!(
                date_to_unix_days(malformed).is_none(),
                "must reject non-strict date {malformed:?}"
            );
        }
    }

    // Наложение слоя корректно сравнивает `retrieved_at` как даты и позволяет повысить
    // существующий алиас до канонического имени модели без отказа `validate_catalog`.
    #[test]
    fn merge_catalog_layer_handles_alias_promotion_and_numeric_retrieved_at() {
        let directory = tempfile::tempdir().expect("temp directory");
        let builtin = builtin_pricing_catalog().expect("builtin");

        // 1. Повышение алиаса `gpt-5.6` до отдельной канонической модели (без конфликта с `gpt-5.6-sol`).
        let mut promoted = builtin.entries[0].clone();
        promoted.version = "openai-gpt-5.6-promoted-2026-12-25".into();
        promoted.model = "GPT-5.6".into();
        promoted.aliases = vec![];
        promoted.rates.input_microunits_per_million = Some(4_200_000);
        let promoted_catalog = PricingCatalog {
            schema_version: PRICING_CATALOG_SCHEMA_VERSION,
            identity: "alias-promotion-v1".into(),
            retrieved_at: "2026-12-25".into(),
            max_age_days: Some(90),
            entries: vec![promoted],
        };
        let promoted_path = directory.path().join("promoted.json");
        std::fs::write(
            &promoted_path,
            serde_json::to_vec(&promoted_catalog).expect("json"),
        )
        .expect("write promoted");

        let merged = load_pricing_catalog(Some(&promoted_path)).expect("alias promotion merges");
        assert_eq!(merged.retrieved_at, "2026-12-25");
        let promoted_price = price_avoided_input_tokens(
            &merged,
            RawPublicEstimateRequest {
                harness: "codex",
                provider: "openai",
                model: "gpt-5.6",
                method: "standard_short_context_lte_272k",
                request_input_tokens: Some(100_000),
                basis: "input",
                avoided_tokens: 1_000_000,
            },
        )
        .expect("promoted canonical model prices");
        assert_eq!(promoted_price.savings_microunits, 4_200_000);
        // Исходная каноническая модель `gpt-5.6-sol` остаётся доступной.
        let base_price = price_avoided_input_tokens(
            &merged,
            RawPublicEstimateRequest {
                harness: "codex",
                provider: "openai",
                model: "gpt-5.6-sol",
                method: "standard_short_context_lte_272k",
                request_input_tokens: Some(100_000),
                basis: "input",
                avoided_tokens: 1_000_000,
            },
        )
        .expect("original canonical model remains valid");
        assert_eq!(base_price.savings_microunits, 5_000_000);

        // 2. Повышение алиаса с переносом старого канонического имени в алиасы (переименование).
        let mut renamed = builtin.entries[0].clone();
        renamed.version = "openai-gpt-5.6-renamed-2026-12-26".into();
        renamed.model = "gpt-5.6".into();
        renamed.aliases = vec!["gpt-5.6-sol".into()];
        renamed.rates.input_microunits_per_million = Some(3_900_000);
        let renamed_catalog = PricingCatalog {
            schema_version: PRICING_CATALOG_SCHEMA_VERSION,
            identity: "alias-swap-v1".into(),
            retrieved_at: "2026-12-20".into(),
            max_age_days: Some(90),
            entries: vec![renamed],
        };
        let renamed_path = directory.path().join("renamed.json");
        std::fs::write(
            &renamed_path,
            serde_json::to_vec(&renamed_catalog).expect("json"),
        )
        .expect("write renamed");

        let merged_swap = load_pricing_catalog(Some(&renamed_path)).expect("alias swap merges");
        // Более ранняя дата слоя не должна перезаписывать более свежую дату базового каталога.
        assert_eq!(merged_swap.retrieved_at, builtin.retrieved_at);
        for name in ["gpt-5.6", "gpt-5.6-sol"] {
            assert_eq!(
                price_avoided_input_tokens(
                    &merged_swap,
                    RawPublicEstimateRequest {
                        harness: "codex",
                        provider: "openai",
                        model: name,
                        method: "standard_short_context_lte_272k",
                        request_input_tokens: Some(100_000),
                        basis: "input",
                        avoided_tokens: 1_000_000,
                    },
                )
                .expect("swapped name prices")
                .savings_microunits,
                3_900_000
            );
        }
    }
}
