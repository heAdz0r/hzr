use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard as StdMutexGuard};
use std::time::{Duration, SystemTime};

use axum::{Json, extract::State};
use hzr_exec::{ExecJobDelivery, ExecJobSnapshot, ExecJobState};
use hzr_protocol::{ExecJobApiRequest, ExecStartApiRequest};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use crate::{AppState, api, error::ApiError};

mod output;
mod receipts;
mod retention;
pub(crate) use output::read_output;

#[cfg(all(test, unix))]
mod tests;

const MAX_JOB_MS: u64 = 30 * 60 * 1000;
const DEFAULT_JOB_MS: u64 = 30 * 60 * 1000;
const MAX_ACTIVE_JOBS: usize = 32;
const MAX_RECORD_BYTES: u64 = 8 * 1024 * 1024;
/// Live records, output and outstanding completions. Replay has a separate SQLite limit.
const MAX_STORE_BYTES: u64 = 128 * 1024 * 1024;
/// Bound directory scans independently of payload size. All workspaces share one
/// result grace window, so allow bursts of small commands within the byte budget.
const MAX_RECORDS: usize = 4_096;
const DEFAULT_OUTPUT_BYTES: u64 = 64 * 1024;
/// Файл-маркер, подтверждающий, что активные задачи отслеживаются через `<id>.running`.
const RUNNING_MARKERS_FLAG: &str = "running-markers-v1";
/// Верхняя граница размера JSON-файла в состоянии `running` (без `outcome` и `error`).
const MAX_LEGACY_RUNNING_JSON_BYTES: u64 = 8 * 1024;

/// Снимок метаданных каталога для O(1)-детектирования любых внешних изменений
/// (включая `nlink` и `ctime`, устойчивый к грубой гранулярности `mtime` на Linux `ext4`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct DirStamp {
    modified: SystemTime,
    #[cfg(unix)]
    nlink: u64,
    #[cfg(unix)]
    size: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

impl DirStamp {
    pub(super) fn modified(self) -> SystemTime {
        self.modified
    }
}

/// Кэш объёма хранилища `exec-jobs` в памяти для O(1)-проверки квоты на каждом `hzr exec run`.
#[derive(Default)]
pub(super) struct UsageCache {
    pub(super) bytes: u64,
    pub(super) record_count: usize,
    pub(super) dir_stamp: Option<DirStamp>,
    pub(super) valid: bool,
}

#[derive(Clone)]
pub(crate) struct ExecJobs {
    directory: PathBuf,
    receipts: receipts::ReceiptStore,
    active: Arc<Mutex<HashMap<String, watch::Sender<bool>>>>,
    /// Защищает кэш объёма диска и сериализует операции проверки квоты, записи и компакции.
    store_cache: Arc<StdMutex<UsageCache>>,
}

#[derive(Serialize, Deserialize)]
struct JobRecord {
    workspace: PathBuf,
    request_hash: String,
    snapshot: ExecJobSnapshot,
}

impl ExecJobs {
    pub(crate) fn new(data_root: &Path) -> io::Result<Self> {
        let directory = data_root.join("runtime/exec-jobs");
        fs::create_dir_all(&directory)?;
        if !fs::symlink_metadata(&directory)?.file_type().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "execution store must be a real directory",
            ));
        }
        // SQLite NOFOLLOW also rejects macOS's /var -> /private/var ancestor alias.
        let directory = fs::canonicalize(directory)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        }
        let receipts = receipts::ReceiptStore::new(&directory)?;
        let jobs = Self {
            directory,
            receipts,
            active: Arc::default(),
            store_cache: Arc::new(StdMutex::new(UsageCache::default())),
        };
        // На старте не десериализуем тысячи завершённых JSON-файлов:
        // если маркеры `<id>.running` активны, проверяем только помеченные задачи;
        // при первом запуске после обновления быстро фильтруем кандидатов по размеру и сырому паттерну.
        let markers_flag = jobs.directory.join(RUNNING_MARKERS_FLAG);
        let markers_active = markers_flag.is_file();
        let mut running_marker_ids = Vec::new();
        let mut legacy_running_candidates = Vec::new();
        for entry in fs::read_dir(&jobs.directory)? {
            let path = entry?.path();
            match path.extension().and_then(|ext| ext.to_str()) {
                Some("running") => {
                    if let Some(id) = path.file_stem().and_then(|stem| stem.to_str()) {
                        running_marker_ids.push(id.to_owned());
                    }
                }
                Some("json") if !markers_active => {
                    let metadata = fs::symlink_metadata(&path)?;
                    if metadata.file_type().is_file()
                        && metadata.len() <= MAX_LEGACY_RUNNING_JSON_BYTES
                    {
                        legacy_running_candidates.push(path);
                    }
                }
                _ => {}
            }
        }
        for id in running_marker_ids {
            let marker_path = jobs.running_marker_path(&id);
            if let Ok(record_path) = jobs.path(&id) {
                match jobs.read_full_record(&record_path) {
                    Ok(mut record) if record.snapshot.state == ExecJobState::Running => {
                        record.snapshot.state = ExecJobState::Interrupted;
                        record.snapshot.revision += 1;
                        jobs.write_record(&record)?;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            let _ = fs::remove_file(marker_path);
        }
        for path in legacy_running_candidates {
            if file_contains_running_state(&path)? {
                let mut record = jobs.read_full_record(&path)?;
                if record.snapshot.state == ExecJobState::Running {
                    record.snapshot.state = ExecJobState::Interrupted;
                    record.snapshot.revision += 1;
                    jobs.write_record(&record)?;
                }
            }
        }
        if !markers_active {
            write_private_marker(&markers_flag)?;
            #[cfg(unix)]
            fs::File::open(&jobs.directory)?.sync_all()?;
        }
        jobs.recover_compaction()?;
        jobs.refresh_usage_cache()?;
        Ok(jobs)
    }

    pub(super) fn lock_cache(&self) -> StdMutexGuard<'_, UsageCache> {
        self.store_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn running_marker_path(&self, id: &str) -> PathBuf {
        self.directory.join(format!("{id}.running"))
    }

    fn path(&self, id: &str) -> Result<PathBuf, ApiError> {
        let uuid = Uuid::parse_str(id)
            .map_err(|_| ApiError::bad_request("operation_id must be a canonical UUID"))?;
        if uuid.to_string() != id {
            return Err(ApiError::bad_request(
                "operation_id must be a canonical UUID",
            ));
        }
        Ok(self.directory.join(format!("{id}.json")))
    }

    fn read_record(&self, path: &Path) -> io::Result<JobRecord> {
        match self.read_full_record(path) {
            Ok(record) => {
                if let Some(receipt) = self.receipts.read(&record.snapshot.operation_id)? {
                    if record.workspace != receipt.workspace
                        || record.request_hash != receipt.request_hash
                    {
                        return Err(io::Error::other(
                            "execution record conflicts with its replay receipt",
                        ));
                    }
                }
                Ok(record)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let id = path.file_stem().and_then(|id| id.to_str()).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid execution identity")
                })?;
                self.path(id)
                    .map_err(|_| io::Error::other("invalid execution operation identity"))?;
                self.receipts.read(id)?.ok_or(error)
            }
            Err(error) => Err(error),
        }
    }

    fn read_full_record(&self, path: &Path) -> io::Result<JobRecord> {
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid execution record",
            ));
        }
        let mut bytes = Vec::new();
        file.take(MAX_RECORD_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "execution record grew beyond limit",
            ));
        }
        let record: JobRecord = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let expected = self.path(&record.snapshot.operation_id).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "invalid operation identity")
        })?;
        if expected != path {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "operation identity does not match path",
            ));
        }
        Ok(record)
    }

    fn write_record(&self, record: &JobRecord) -> io::Result<()> {
        let bytes = serde_json::to_vec(record).map_err(io::Error::other)?;
        if bytes.len() as u64 >= MAX_RECORD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "execution record exceeds durable limit",
            ));
        }
        let target = self
            .directory
            .join(format!("{}.json", record.snapshot.operation_id));
        let marker = self.running_marker_path(&record.snapshot.operation_id);
        let new_len = bytes.len() as u64 + 1;
        let mut cache = self.lock_cache();
        let old_len = match fs::symlink_metadata(&target) {
            Ok(metadata) => Some(metadata.len()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let before_stamp = dir_stamp(&self.directory);
        let mut temporary = NamedTempFile::new_in(&self.directory)?;
        temporary.write_all(&bytes)?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        temporary.persist(&target).map_err(|error| error.error)?;
        // Поддерживаем лёгкий маркер `<id>.running` для мгновенного старта демона.
        if record.snapshot.state == ExecJobState::Running {
            write_private_marker(&marker)?;
        } else {
            let _ = fs::remove_file(&marker);
        }
        #[cfg(unix)]
        fs::File::open(&self.directory)?.sync_all()?;
        if cache.valid {
            // Требуем проверку окна racily-clean, как в `reserve_record_capacity`:
            // иначе запись может «благословить» внешнее изменение в том же тике ФС.
            if retention::stamp_not_racily_clean(before_stamp)
                && cache.dir_stamp.is_some()
                && cache.dir_stamp == before_stamp
            {
                if old_len.is_none() {
                    cache.record_count = cache.record_count.saturating_add(1);
                }
                cache.bytes = cache
                    .bytes
                    .saturating_sub(old_len.unwrap_or(0))
                    .saturating_add(new_len);
                cache.dir_stamp = dir_stamp(&self.directory);
            } else {
                // Если каталог менялся извне или попал в окно racily-clean, сбрасываем кэш.
                cache.valid = false;
            }
        }
        Ok(())
    }

    fn scoped_record(&self, request: &ExecJobApiRequest) -> Result<JobRecord, ApiError> {
        let workspace = fs::canonicalize(&request.cwd)
            .map_err(|error| ApiError::bad_request(format!("invalid workspace: {error}")))?;
        let path = self.path(&request.operation_id)?;
        let record = self.read_record(&path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                ApiError::not_found("execution_not_found", "execution operation is unknown")
            } else {
                ApiError::internal(format!("read execution record: {error}"))
            }
        })?;
        if record.workspace != workspace {
            return Err(ApiError::not_found(
                "execution_not_found",
                "execution operation is unknown",
            ));
        }
        Ok(record)
    }

    fn inactive_snapshot(&self, mut record: JobRecord, active: bool) -> ExecJobSnapshot {
        if record.snapshot.state == ExecJobState::Running && !active {
            record.snapshot.state = ExecJobState::Interrupted;
            record.snapshot.revision += 1;
            record.snapshot.error = Some(ApiError::service("execution_completion_unknown",
                "execution stopped without a durable completion; inspect side effects before any new operation", false).payload());
            if let Err(error) = self.write_record(&record) {
                tracing::error!(%error, "cannot persist interrupted execution");
            }
        }
        record.snapshot
    }

    pub(crate) async fn shutdown(&self) {
        let active = self.active.lock().await;
        for cancellation in active.values() {
            let _ = cancellation.send(true);
        }
        drop(active);
        let drained = tokio::time::timeout(Duration::from_secs(5), async {
            while !self.active.lock().await.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if drained.is_err() {
            tracing::warn!("execution jobs did not finish within shutdown grace");
        }
    }
}

pub(crate) async fn start(
    State(state): State<AppState>,
    Json(request): Json<ExecStartApiRequest>,
) -> Result<Json<ExecJobSnapshot>, ApiError> {
    let jobs = state.exec_jobs.clone();
    let path = jobs.path(&request.operation_id)?;
    let workspace = fs::canonicalize(&request.request.cwd)
        .map_err(|error| ApiError::bad_request(format!("invalid workspace: {error}")))?;
    if !workspace.is_dir() || request.request.command.trim().is_empty() {
        return Err(ApiError::bad_request(
            "execution requires a workspace directory and command",
        ));
    }
    let timeout = request.request.timeout_ms.unwrap_or(DEFAULT_JOB_MS);
    if timeout == 0 || timeout > MAX_JOB_MS {
        return Err(ApiError::bad_request(
            "execution timeout must be between 1 and 1800000 milliseconds",
        ));
    }
    let request_hash = hzr_core::privacy_identity_hash(
        "exec_job",
        &serde_json::to_string(&request.request)
            .map_err(|error| ApiError::internal(error.to_string()))?,
    );
    let mut active = jobs.active.lock().await;
    match jobs.read_record(&path) {
        Ok(record) => {
            if record.workspace != workspace
                || (!record.request_hash.is_empty() && record.request_hash != request_hash)
            {
                return Err(ApiError::bad_request(
                    "operation_id is already bound to a different request",
                ));
            }
            let snapshot =
                jobs.inactive_snapshot(record, active.contains_key(&request.operation_id));
            return Ok(Json(deliver(snapshot, None, None)?));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ApiError::internal(format!(
                "read execution record: {error}"
            )));
        }
    }
    if active.len() >= MAX_ACTIVE_JOBS {
        return Err(ApiError::service(
            "execution_capacity",
            "32 execution jobs are already active",
            true,
        ));
    }
    jobs.reserve_record_capacity(active.len(), &state.approvals)?;
    let record = JobRecord {
        workspace,
        request_hash,
        snapshot: ExecJobSnapshot {
            delivery: None,
            operation_id: request.operation_id.clone(),
            state: ExecJobState::Running,
            revision: 1,
            outcome: None,
            error: None,
        },
    };
    jobs.write_record(&record).map_err(|error| {
        ApiError::internal(format!("persist execution before dispatch: {error}"))
    })?;
    let snapshot = record.snapshot.clone();
    let (cancellation, receiver) = watch::channel(false);
    active.insert(request.operation_id.clone(), cancellation);
    let executing_jobs = jobs.clone();
    let output_directory = jobs
        .directory
        .join(format!("{}.output", request.operation_id));
    tokio::spawn(async move {
        let outcome = tokio::spawn(api::execute_command(
            state,
            request.request,
            Some(timeout),
            Some(receiver),
            Some(output_directory),
        ))
        .await
        .map_err(|error| ApiError::internal(format!("execution task interrupted: {error}")))
        .and_then(|result| result);
        let mut record = record;
        let mut active = executing_jobs.active.lock().await;
        let cancelled = active
            .get(&request.operation_id)
            .is_some_and(|sender| *sender.borrow());
        record.snapshot.revision += 1;
        match outcome {
            Ok(Json(outcome)) => {
                record.snapshot.state = if cancelled {
                    ExecJobState::Cancelled
                } else {
                    ExecJobState::Completed
                };
                record.snapshot.outcome = Some(outcome);
            }
            Err(error) => {
                record.snapshot.state = ExecJobState::Failed;
                record.snapshot.error = Some(error.payload());
            }
        }
        if let Err(error) = executing_jobs.write_record(&record) {
            // The previous running record remains durable and must not be replayed.
            tracing::error!(%error, operation_id = %request.operation_id, "execution completion persistence failed");
        }
        executing_jobs.note_output_directory(&request.operation_id);
        active.remove(&request.operation_id);
    });
    Ok(Json(snapshot))
}

fn deliver(
    mut snapshot: ExecJobSnapshot,
    after_revision: Option<u64>,
    max_output_bytes: Option<u64>,
) -> Result<ExecJobSnapshot, ApiError> {
    let limit = max_output_bytes.unwrap_or(DEFAULT_OUTPUT_BYTES);
    if !(1024..=MAX_RECORD_BYTES).contains(&limit) {
        return Err(ApiError::bad_request(
            "max_output_bytes must be between 1024 and 8388608",
        ));
    }
    if after_revision.is_some_and(|revision| revision > snapshot.revision) {
        return Err(ApiError::bad_request(
            "after_revision exceeds the current revision",
        ));
    }
    let required_bytes = snapshot
        .outcome
        .as_ref()
        .map(serde_json::to_vec)
        .transpose()
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_or(0, |bytes| bytes.len() as u64);
    let unchanged = after_revision == Some(snapshot.revision);
    let output_omitted = snapshot.outcome.is_some() && (unchanged || required_bytes > limit);
    if output_omitted {
        snapshot.outcome = None;
    }
    snapshot.delivery = Some(ExecJobDelivery {
        unchanged,
        output_omitted,
        required_bytes,
    });
    Ok(snapshot)
}

pub(crate) async fn wait(
    State(state): State<AppState>,
    Json(request): Json<ExecJobApiRequest>,
) -> Result<Json<ExecJobSnapshot>, ApiError> {
    let wait_ms = request.wait_ms.unwrap_or(0);
    if wait_ms > 10_000 {
        return Err(ApiError::bad_request("wait_ms must not exceed 10000"));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    loop {
        let jobs = &state.exec_jobs;
        let active = jobs.active.lock().await;
        let record = jobs.scoped_record(&request)?;
        let snapshot = jobs.inactive_snapshot(record, active.contains_key(&request.operation_id));
        drop(active);
        if snapshot.state != ExecJobState::Running || tokio::time::Instant::now() >= deadline {
            return Ok(Json(deliver(
                snapshot,
                request.after_revision,
                request.max_output_bytes,
            )?));
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub(crate) async fn cancel(
    State(state): State<AppState>,
    Json(request): Json<ExecJobApiRequest>,
) -> Result<Json<ExecJobSnapshot>, ApiError> {
    let jobs = &state.exec_jobs;
    let path = jobs.path(&request.operation_id)?;
    let workspace = fs::canonicalize(&request.cwd)
        .map_err(|error| ApiError::bad_request(format!("invalid workspace: {error}")))?;
    if !workspace.is_dir() {
        return Err(ApiError::bad_request("workspace must be a directory"));
    }
    let active = jobs.active.lock().await;
    match jobs.read_record(&path) {
        Ok(record) => {
            if record.workspace != workspace {
                return Err(ApiError::not_found(
                    "execution_not_found",
                    "execution operation is unknown",
                ));
            }
            if let Some(cancellation) = active.get(&request.operation_id) {
                let _ = cancellation.send(true);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // A cancelled HTTP start may still arrive later. Its ID must never execute.
            jobs.reserve_record_capacity(active.len(), &state.approvals)?;
            let record = JobRecord {
                workspace,
                request_hash: String::new(),
                snapshot: ExecJobSnapshot {
                    delivery: None,
                    operation_id: request.operation_id.clone(),
                    state: ExecJobState::Cancelled,
                    revision: 1,
                    outcome: None,
                    error: Some(
                        ApiError::service(
                            "execution_cancelled_before_dispatch",
                            "operation was cancelled before dispatch; no command was started",
                            false,
                        )
                        .payload(),
                    ),
                },
            };
            jobs.write_record(&record)
                .map_err(|error| ApiError::internal(error.to_string()))?;
        }
        Err(error) => return Err(ApiError::internal(error.to_string())),
    }
    drop(active);
    wait(
        State(state),
        Json(ExecJobApiRequest {
            wait_ms: Some(5000),
            ..request
        }),
    )
    .await
}

/// Читает `DirStamp` каталога для быстрой O(1)-проверки отсутствия внешних изменений.
pub(super) fn dir_stamp(directory: &Path) -> Option<DirStamp> {
    let metadata = fs::symlink_metadata(directory).ok()?;
    let modified = metadata.modified().ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(DirStamp {
            modified,
            nlink: metadata.nlink(),
            size: metadata.size(),
            ctime: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        })
    }
    #[cfg(not(unix))]
    {
        Some(DirStamp { modified })
    }
}

/// Быстро проверяет, содержит ли небольшой legacy JSON-файл маркер `"state":"running"`.
fn file_contains_running_state(path: &Path) -> io::Result<bool> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_LEGACY_RUNNING_JSON_BYTES + 1)
        .read_to_end(&mut bytes)?;
    Ok(bytes
        .windows(17)
        .any(|window| window == br#""state":"running""#))
}

/// Атомарно создаёт приватный маркерный файл (0600 на Unix).
fn write_private_marker(path: &Path) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    file.sync_all()
}
