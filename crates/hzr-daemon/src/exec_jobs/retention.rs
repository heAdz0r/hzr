use std::fs;
use std::io;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use super::{
    DirStamp, ExecJobState, ExecJobs, JobRecord, MAX_RECORD_BYTES, MAX_RECORDS, MAX_STORE_BYTES,
    UsageCache, dir_stamp,
};
use crate::approval::ApprovalStore;
use crate::error::ApiError;

#[cfg(all(test, unix))]
mod tests;

/// Число недавних завершённых записей, сохраняемых на диске при компакции по количеству.
const KEEP_RECENT_RECORDS: usize = 200;
// Approval capabilities expire after five minutes. Also leave slow result consumers a grace period.
const RESULT_GRACE: Duration = Duration::from_secs(60 * 60);
const COMPACTION_BATCH: usize = 256;

struct Usage {
    bytes: u64,
    records: Vec<(SystemTime, PathBuf)>,
}

impl Usage {
    fn fits(&self, reserved: u64) -> bool {
        self.records.len() < MAX_RECORDS && self.bytes.saturating_add(reserved) <= MAX_STORE_BYTES
    }
}

impl UsageCache {
    fn fits(&self, reserved: u64) -> bool {
        self.record_count < MAX_RECORDS && self.bytes.saturating_add(reserved) <= MAX_STORE_BYTES
    }
}

/// Окно «racily clean» (как в Git): если `mtime` каталога свежее 50 мс относительно текущего
/// времени, внешняя правка (например, создание симлинка в тесте на Linux `ext4` с тиком ~4 мс)
/// могла попасть в тот же тик ФС без изменения `mtime`/`ctime`, поэтому кэшу доверять нельзя.
const RACY_FS_WINDOW: Duration = Duration::from_millis(50);

/// Проверяет, что `mtime` каталога вышел за пределы окна `RACY_FS_WINDOW`,
/// поэтому кэшированный `DirStamp` не может скрывать внешнюю правку в том же тике ФС.
pub(super) fn stamp_not_racily_clean(stamp: Option<DirStamp>) -> bool {
    stamp.is_some_and(|value| {
        SystemTime::now()
            .duration_since(value.modified())
            .is_ok_and(|age| age >= RACY_FS_WINDOW)
    })
}

impl ExecJobs {
    /// Инициализирует или обновляет кэш объёма диска однократным проходом по каталогу.
    pub(super) fn refresh_usage_cache(&self) -> io::Result<()> {
        let mut cache = self.lock_cache();
        let usage = self.usage()?;
        cache.bytes = usage.bytes;
        cache.record_count = usage.records.len();
        cache.dir_stamp = dir_stamp(&self.directory);
        cache.valid = true;
        Ok(())
    }

    /// Сбрасывает кэш объёма диска при появлении каталога сброшенного вывода `<id>.output`,
    /// исключая двойной учёт байтов и благословение внешнего `dir_stamp`.
    pub(super) fn note_output_directory(&self, id: &str) {
        let output_dir = self.directory.join(format!("{id}.output"));
        if fs::symlink_metadata(&output_dir).is_ok() {
            let mut cache = self.lock_cache();
            cache.valid = false;
        }
    }

    fn usage(&self) -> io::Result<Usage> {
        let mut usage = Usage {
            bytes: 0,
            records: Vec::new(),
        };
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() || (!metadata.is_file() && !metadata.is_dir()) {
                return Err(io::Error::other(
                    "execution store contains an invalid entry",
                ));
            }
            if metadata.is_dir() {
                for child in fs::read_dir(&path)? {
                    let metadata = fs::symlink_metadata(child?.path())?;
                    if !metadata.file_type().is_file() {
                        return Err(io::Error::other("invalid execution output storage"));
                    }
                    usage.bytes = usage.bytes.saturating_add(metadata.len());
                }
            } else if path.file_name().is_none_or(|name| name != "replay.sqlite") {
                // The permanent database is bounded by ReceiptStore::open_unvalidated.
                // Counting its pages here would eventually stop even an empty job store.
                // Keep unknown files and journal sidecars charged to the live budget.
                usage.bytes = usage.bytes.saturating_add(metadata.len());
                if path
                    .extension()
                    .is_some_and(|extension| extension == "json")
                {
                    usage.records.push((metadata.modified()?, path));
                }
            }
        }
        Ok(usage)
    }

    pub(super) fn reserve_record_capacity(
        &self,
        active_count: usize,
        approvals: &ApprovalStore,
    ) -> Result<(), ApiError> {
        // Резервируем худший размер записи на каждую активную задачу под 128 МиБ квотой.
        let reserved = (active_count as u64 + 1).saturating_mul(MAX_RECORD_BYTES);
        let mut cache = self.lock_cache();
        let current_stamp = dir_stamp(&self.directory);
        let not_racily_clean = stamp_not_racily_clean(current_stamp);
        // Быстрый путь O(1): каталог не менялся извне, прошёл окно racily-clean и квота свободна.
        if cache.valid
            && not_racily_clean
            && cache.dir_stamp.is_some()
            && cache.dir_stamp == current_stamp
            && cache.fits(reserved)
        {
            return Ok(());
        }
        let mut usage = self
            .usage()
            .map_err(|error| ApiError::internal(error.to_string()))?;
        cache.bytes = usage.bytes;
        cache.record_count = usage.records.len();
        cache.dir_stamp = dir_stamp(&self.directory);
        cache.valid = true;
        if usage.fits(reserved) {
            return Ok(());
        }
        usage.records.sort_unstable();
        let byte_pressure = usage.bytes.saturating_add(reserved) > MAX_STORE_BYTES;
        let retain = if byte_pressure {
            usage.records.len()
        } else {
            usage.records.len().saturating_sub(KEEP_RECENT_RECORDS)
        };
        let oldest = SystemTime::now()
            .checked_sub(RESULT_GRACE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        let mut batch = Vec::new();
        for (modified, path) in usage.records.iter().take(retain) {
            if *modified > oldest {
                break;
            }
            let mut record = self
                .read_full_record(path)
                .map_err(|error| ApiError::internal(error.to_string()))?;
            if record.snapshot.state == ExecJobState::Running {
                continue;
            }
            if let Some(hzr_exec::ExecutionOutcome::NotStarted {
                disposition:
                    hzr_exec::NotStarted::ApprovalRequired {
                        decision_id: Some(id),
                        ..
                    },
            }) = record.snapshot.outcome.as_ref()
            {
                if approvals.is_pending(id) {
                    continue;
                }
            }
            record.snapshot.outcome = None;
            record.snapshot.delivery = None;
            record.snapshot.revision = record.snapshot.revision.saturating_add(1);
            record.snapshot.error = Some(ApiError::service(
                "execution_result_expired",
                "old execution result was reclaimed; this operation ID remains bound and will not execute again",
                false,
            ).payload());
            batch.push(record);
            if batch.len() == COMPACTION_BATCH {
                self.compact_unlocked(&batch).map_err(|error| {
                    ApiError::service(
                        "execution_receipt_storage",
                        format!("execution receipts could not be retained safely: {error}"),
                        false,
                    )
                })?;
                batch.clear();
                let refreshed = self
                    .usage()
                    .map_err(|error| ApiError::internal(error.to_string()))?;
                cache.bytes = refreshed.bytes;
                cache.record_count = refreshed.records.len();
                cache.dir_stamp = dir_stamp(&self.directory);
                if byte_pressure && refreshed.fits(reserved) {
                    break;
                }
            }
        }
        if !batch.is_empty() {
            self.compact_unlocked(&batch).map_err(|error| {
                ApiError::service(
                    "execution_receipt_storage",
                    format!("execution receipts could not be retained safely: {error}"),
                    false,
                )
            })?;
        }
        let final_usage = self
            .usage()
            .map_err(|error| ApiError::internal(error.to_string()))?;
        cache.bytes = final_usage.bytes;
        cache.record_count = final_usage.records.len();
        cache.dir_stamp = dir_stamp(&self.directory);
        cache.valid = true;
        if !final_usage.fits(reserved) {
            return Err(ApiError::service(
                "execution_store_capacity",
                format!(
                    "execution storage full ({}/{MAX_RECORDS} records, {} bytes + {reserved} reserved, {MAX_STORE_BYTES} limit). Retry when jobs finish or results age past one hour. Replay receipts are retained separately.",
                    final_usage.records.len(),
                    final_usage.bytes,
                ),
                true,
            ));
        }
        Ok(())
    }

    /// Фоновая периодическая компакция всех завершённых задач старше `RESULT_GRACE` (1 ч)
    /// в `replay.sqlite`, выполняемая порциями без длительной блокировки новых команд.
    pub(crate) async fn compact_expired(
        &self,
        approvals: &ApprovalStore,
    ) -> Result<usize, ApiError> {
        let mut total_compacted = 0_usize;
        let oldest = SystemTime::now()
            .checked_sub(RESULT_GRACE)
            .unwrap_or(SystemTime::UNIX_EPOCH);
        loop {
            let compacted_in_batch = {
                // Строгий порядок блокировок: `active` -> `store_cache`, чтобы исключить deadlock
                // и не удалить `.output` во время чтения `read_output`.
                let active = self.active.lock().await;
                let mut cache = self.lock_cache();
                let mut usage = self
                    .usage()
                    .map_err(|error| ApiError::internal(error.to_string()))?;
                usage.records.sort_unstable();
                let mut batch = Vec::new();
                for (modified, path) in &usage.records {
                    if *modified > oldest {
                        break;
                    }
                    let mut record = match self.read_full_record(path) {
                        Ok(record) => record,
                        Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(ApiError::internal(error.to_string())),
                    };
                    if record.snapshot.state == ExecJobState::Running
                        || active.contains_key(&record.snapshot.operation_id)
                    {
                        continue;
                    }
                    if let Some(hzr_exec::ExecutionOutcome::NotStarted {
                        disposition:
                            hzr_exec::NotStarted::ApprovalRequired {
                                decision_id: Some(id),
                                ..
                            },
                    }) = record.snapshot.outcome.as_ref()
                    {
                        if approvals.is_pending(id) {
                            continue;
                        }
                    }
                    record.snapshot.outcome = None;
                    record.snapshot.delivery = None;
                    record.snapshot.revision = record.snapshot.revision.saturating_add(1);
                    record.snapshot.error = Some(
                        ApiError::service(
                            "execution_result_expired",
                            "old execution result was reclaimed; this operation ID remains bound and will not execute again",
                            false,
                        )
                        .payload(),
                    );
                    batch.push(record);
                    if batch.len() == COMPACTION_BATCH {
                        break;
                    }
                }
                let batch_len = batch.len();
                if batch_len > 0 {
                    self.compact_unlocked(&batch).map_err(|error| {
                        ApiError::service(
                            "execution_receipt_storage",
                            format!("execution receipts could not be retained safely: {error}"),
                            false,
                        )
                    })?;
                    let refreshed = self
                        .usage()
                        .map_err(|error| ApiError::internal(error.to_string()))?;
                    cache.bytes = refreshed.bytes;
                    cache.record_count = refreshed.records.len();
                    cache.dir_stamp = dir_stamp(&self.directory);
                    cache.valid = true;
                } else {
                    cache.bytes = usage.bytes;
                    cache.record_count = usage.records.len();
                    cache.dir_stamp = dir_stamp(&self.directory);
                    cache.valid = true;
                }
                batch_len
            };
            total_compacted = total_compacted.saturating_add(compacted_in_batch);
            if compacted_in_batch < COMPACTION_BATCH {
                break;
            }
            tokio::task::yield_now().await;
        }
        Ok(total_compacted)
    }

    #[cfg(test)]
    fn compact(&self, records: &[JobRecord]) -> io::Result<()> {
        let mut cache = self.lock_cache();
        self.compact_unlocked(records)?;
        cache.valid = false;
        Ok(())
    }

    fn compact_unlocked(&self, records: &[JobRecord]) -> io::Result<()> {
        // The SQLite EXTRA-synchronous commit must precede every payload unlink.
        self.receipts.store(records)?;
        for record in records {
            let path = self
                .path(&record.snapshot.operation_id)
                .map_err(|_| io::Error::other("invalid execution operation identity"))?;
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            let _ = fs::remove_file(self.running_marker_path(&record.snapshot.operation_id));
            self.remove_output(&record.snapshot.operation_id)?;
        }
        #[cfg(unix)]
        fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
    }

    pub(super) fn recover_compaction(&self) -> io::Result<()> {
        for entry in fs::read_dir(&self.directory)? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "output")
            {
                let id = path
                    .file_stem()
                    .and_then(|id| id.to_str())
                    .ok_or_else(|| io::Error::other("invalid output identity"))?;
                let record_path = self
                    .path(id)
                    .map_err(|_| io::Error::other("invalid execution operation identity"))?;
                match fs::symlink_metadata(record_path) {
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        if self.receipts.read(id)?.is_some() {
                            self.remove_output(id)?;
                        }
                    }
                    Err(error) => return Err(error),
                    Ok(_) => {}
                }
            }
        }
        Ok(())
    }

    fn remove_output(&self, id: &str) -> io::Result<()> {
        let path = self.directory.join(format!("{id}.output"));
        match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
            Ok(metadata) if !metadata.file_type().is_dir() => {
                return Err(io::Error::other("invalid execution output directory"));
            }
            Ok(_) => {}
        }
        for entry in fs::read_dir(&path)? {
            let child = entry?.path();
            if !fs::symlink_metadata(&child)?.file_type().is_file() {
                return Err(io::Error::other("invalid execution output storage"));
            }
            fs::remove_file(child)?;
        }
        fs::remove_dir(path)
    }
}
