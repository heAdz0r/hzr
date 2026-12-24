//! Очистка устаревших, осиротевших и эфемерных индексов grepai в `<data_dir>/workspaces/`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::error::{IndexError, Result};
use crate::owner::IndexOwner;
use crate::registry::{WorkspaceRegistration, WorkspaceRegistryWarning};
use crate::workspace::{is_ephemeral_temp_path, is_linked_agent_worktree};

const SECONDS_PER_DAY: u64 = 86_400;
const REGISTRATION_FILE: &str = "workspace.json";
const REGISTRATION_SIZE_LIMIT: u64 = 64 * 1024;
const DEFAULT_GC_OLDER_THAN_DAYS: u64 = 30;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PruneReason {
    MissingRoot,
    EphemeralRoot,
    LinkedAgentWorktree,
    StaleIndex,
    OrphanedIndex,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PrunedIndexEntry {
    pub worktree_dir: PathBuf,
    pub index_dir: PathBuf,
    pub workspace_root: Option<PathBuf>,
    pub reason: PruneReason,
    pub reclaimable_bytes: u64,
    pub age_days: u64,
    pub removed: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IndexGcOptions {
    /// Не удалять индексы, к которым обращались меньше указанного числа дней назад.
    pub older_than_days: u64,
    /// Только расчёт без фактического удаления каталогов с диска.
    pub dry_run: bool,
    /// Удалять индексы и метаданные для отсутствующих или эфемерных временных корней.
    pub prune_missing_and_ephemeral: bool,
    /// Удалять индексы эфемерных worktree агента (`/.claude/worktrees/`).
    pub prune_linked_agent_worktrees: bool,
}

impl Default for IndexGcOptions {
    fn default() -> Self {
        Self {
            older_than_days: DEFAULT_GC_OLDER_THAN_DAYS,
            dry_run: true,
            prune_missing_and_ephemeral: true,
            prune_linked_agent_worktrees: true,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct IndexGcReport {
    pub dry_run: bool,
    pub scanned_workspaces: usize,
    pub candidates: Vec<PrunedIndexEntry>,
    pub total_reclaimable_bytes: u64,
    pub total_reclaimed_bytes: u64,
    pub skipped_busy: Vec<PathBuf>,
    pub warnings: Vec<WorkspaceRegistryWarning>,
}

/// Сканирует `<data_root>/workspaces/` на предмет устаревших, осиротевших и эфемерных
/// индексов `grepai`, безопасно проверяет симлинки и блокировку владельца и (при `dry_run == false`)
/// освобождает дисковое пространство.
pub fn prune_unused_indexes(data_root: &Path, options: &IndexGcOptions) -> Result<IndexGcReport> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| IndexError::InvalidInput {
            field: "index gc clock",
            reason: error.to_string(),
        })?
        .as_secs();
    prune_unused_indexes_at(data_root, options, now_secs)
}

/// Детерминированный вариант [`prune_unused_indexes`] с явным текущим временем в секундах UNIX.
pub fn prune_unused_indexes_at(
    data_root: &Path,
    options: &IndexGcOptions,
    now_unix_secs: u64,
) -> Result<IndexGcReport> {
    let mut report = IndexGcReport {
        dry_run: options.dry_run,
        ..IndexGcReport::default()
    };
    let workspaces_root = data_root.join("workspaces");
    let root_meta = match fs::symlink_metadata(&workspaces_root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(source) => {
            return Err(IndexError::Io {
                operation: "inspect workspaces root for index gc",
                path: workspaces_root,
                source,
            });
        }
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        report.warnings.push(WorkspaceRegistryWarning {
            path: workspaces_root,
            detail: "workspaces root is not a real directory; refusing to scan".into(),
        });
        return Ok(report);
    }
    let canonical_root = workspaces_root
        .canonicalize()
        .unwrap_or_else(|_| workspaces_root.clone());

    let repo_dirs = match read_real_subdirs(&canonical_root, &mut report.warnings) {
        Ok(dirs) => dirs,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(report),
        Err(source) => {
            return Err(IndexError::Io {
                operation: "read workspaces directory for index gc",
                path: canonical_root,
                source,
            });
        }
    };

    for repo_dir in repo_dirs {
        let worktree_dirs = match read_real_subdirs(&repo_dir, &mut report.warnings) {
            Ok(dirs) => dirs,
            Err(error) => {
                report.warnings.push(WorkspaceRegistryWarning {
                    path: repo_dir.clone(),
                    detail: error.to_string(),
                });
                continue;
            }
        };
        for worktree_dir in worktree_dirs {
            report.scanned_workspaces = report.scanned_workspaces.saturating_add(1);
            process_worktree_dir(
                &canonical_root,
                &worktree_dir,
                options,
                now_unix_secs,
                &mut report,
            );
        }
        if !options.dry_run {
            let _ = remove_dir_if_empty(&repo_dir);
        }
    }

    report.candidates.sort_by(|left, right| {
        right
            .reclaimable_bytes
            .cmp(&left.reclaimable_bytes)
            .then_with(|| left.index_dir.cmp(&right.index_dir))
    });
    report.skipped_busy.sort();
    Ok(report)
}

fn process_worktree_dir(
    canonical_root: &Path,
    worktree_dir: &Path,
    options: &IndexGcOptions,
    now_unix_secs: u64,
    report: &mut IndexGcReport,
) {
    let registration_path = worktree_dir.join(REGISTRATION_FILE);
    let registration = read_registration_optional(&registration_path, &mut report.warnings);
    let workspace_root = registration.as_ref().map(|record| record.root.clone());

    let index_parent = worktree_dir.join("index");
    let index_dir = index_parent.join("grepai");
    let has_index_dir = match check_real_dir(&index_parent, &index_dir, &mut report.warnings) {
        IndexDirState::RealDir => true,
        IndexDirState::Missing => false,
        IndexDirState::Unsafe => return,
    };

    let last_activity_secs =
        compute_last_activity_secs(&index_dir, has_index_dir, registration.as_ref());
    let age_days = now_unix_secs.saturating_sub(last_activity_secs) / SECONDS_PER_DAY;

    let Some(reason) =
        classify_candidate(workspace_root.as_deref(), has_index_dir, age_days, options)
    else {
        return;
    };

    let remove_entire_worktree = matches!(
        reason,
        PruneReason::EphemeralRoot | PruneReason::MissingRoot
    );
    let target_for_size = if remove_entire_worktree {
        worktree_dir
    } else {
        &index_dir
    };
    let reclaimable_bytes = safe_directory_size(target_for_size, &mut report.warnings);

    // Если в `dry_run` режиме или каталог нечего удалять, фиксируем кандидата без мутации ФС.
    if options.dry_run {
        report.total_reclaimable_bytes = report
            .total_reclaimable_bytes
            .saturating_add(reclaimable_bytes);
        report.candidates.push(PrunedIndexEntry {
            worktree_dir: worktree_dir.to_path_buf(),
            index_dir,
            workspace_root,
            reason,
            reclaimable_bytes,
            age_days,
            removed: false,
        });
        return;
    }

    // Перед удалением активного каталога `index/grepai` проверяем блокировку владельца.
    let mut owner_guard = None;
    if has_index_dir {
        let lock_path = index_dir.join("hzr-owner.lock");
        if fs::symlink_metadata(&lock_path).is_ok_and(|meta| !meta.file_type().is_file()) {
            report.warnings.push(WorkspaceRegistryWarning {
                path: lock_path,
                detail: "owner lock is not a regular file; skipping index removal".into(),
            });
            return;
        }
        match IndexOwner::acquire_path(&index_dir, &lock_path) {
            Ok(owner) => owner_guard = Some(owner),
            Err(IndexError::IndexOwnerBusy { .. }) => {
                report.skipped_busy.push(index_dir);
                return;
            }
            Err(error) => {
                report.warnings.push(WorkspaceRegistryWarning {
                    path: index_dir,
                    detail: error.to_string(),
                });
                return;
            }
        }
    }

    // Повторная проверка, что целевой путь строго внутри `workspaces_root` и без симлинков.
    if !is_strictly_inside_root(canonical_root, worktree_dir) {
        report.warnings.push(WorkspaceRegistryWarning {
            path: worktree_dir.to_path_buf(),
            detail: "worktree directory escaped canonical workspaces root; refusing removal".into(),
        });
        return;
    }

    let mut removed = false;
    if has_index_dir {
        match safe_remove_tree(&index_dir) {
            Ok(()) => {
                removed = true;
                let _ = remove_dir_if_empty(&index_parent);
            }
            Err(error) => {
                report.warnings.push(WorkspaceRegistryWarning {
                    path: index_dir.clone(),
                    detail: format!("failed to remove index directory: {error}"),
                });
            }
        }
    }
    // Освобождаем блокировку владельца до очистки родительского `worktree_dir`.
    drop(owner_guard);

    if remove_entire_worktree {
        match safe_remove_tree(worktree_dir) {
            Ok(()) => removed = true,
            Err(error) => {
                report.warnings.push(WorkspaceRegistryWarning {
                    path: worktree_dir.to_path_buf(),
                    detail: format!("failed to remove stale workspace directory: {error}"),
                });
            }
        }
    }

    report.total_reclaimable_bytes = report
        .total_reclaimable_bytes
        .saturating_add(reclaimable_bytes);
    if removed {
        report.total_reclaimed_bytes = report
            .total_reclaimed_bytes
            .saturating_add(reclaimable_bytes);
    }
    report.candidates.push(PrunedIndexEntry {
        worktree_dir: worktree_dir.to_path_buf(),
        index_dir,
        workspace_root,
        reason,
        reclaimable_bytes,
        age_days,
        removed,
    });
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum IndexDirState {
    RealDir,
    Missing,
    Unsafe,
}

fn check_real_dir(
    index_parent: &Path,
    index_dir: &Path,
    warnings: &mut Vec<WorkspaceRegistryWarning>,
) -> IndexDirState {
    match fs::symlink_metadata(index_parent) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            warnings.push(WorkspaceRegistryWarning {
                path: index_parent.to_path_buf(),
                detail: "index parent is a symlink or non-directory; skipping".into(),
            });
            return IndexDirState::Unsafe;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return IndexDirState::Missing;
        }
        Err(error) => {
            warnings.push(WorkspaceRegistryWarning {
                path: index_parent.to_path_buf(),
                detail: error.to_string(),
            });
            return IndexDirState::Unsafe;
        }
        Ok(_) => {}
    }
    match fs::symlink_metadata(index_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            warnings.push(WorkspaceRegistryWarning {
                path: index_dir.to_path_buf(),
                detail: "index directory is a symlink or non-directory; skipping".into(),
            });
            IndexDirState::Unsafe
        }
        Ok(_) => IndexDirState::RealDir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => IndexDirState::Missing,
        Err(error) => {
            warnings.push(WorkspaceRegistryWarning {
                path: index_dir.to_path_buf(),
                detail: error.to_string(),
            });
            IndexDirState::Unsafe
        }
    }
}

fn classify_candidate(
    workspace_root: Option<&Path>,
    has_index_dir: bool,
    age_days: u64,
    options: &IndexGcOptions,
) -> Option<PruneReason> {
    if let Some(root) = workspace_root {
        if options.prune_missing_and_ephemeral && is_ephemeral_temp_path(root) {
            return Some(PruneReason::EphemeralRoot);
        }
        if options.prune_linked_agent_worktrees
            && has_index_dir
            && is_linked_agent_worktree(root)
            && (age_days >= options.older_than_days || !root.exists())
        {
            return Some(PruneReason::LinkedAgentWorktree);
        }
        if options.prune_missing_and_ephemeral && !is_external_volume_path(root) && !root.exists() {
            return Some(PruneReason::MissingRoot);
        }
        if has_index_dir && age_days >= options.older_than_days {
            return Some(PruneReason::StaleIndex);
        }
        return None;
    }
    if has_index_dir && age_days >= options.older_than_days {
        return Some(PruneReason::OrphanedIndex);
    }
    None
}

/// На macOS (`/Volumes`) и Linux (`/mnt`, `/media`, `/run/media`) каталоги могут находиться
/// на временно отмонтированном внешнем диске — не считаем их удалёнными корнями при очистке.
fn is_external_volume_path(path: &Path) -> bool {
    path.starts_with(Path::new("/Volumes"))
        || path.starts_with(Path::new("/mnt"))
        || path.starts_with(Path::new("/media"))
        || path.starts_with(Path::new("/run/media"))
}

fn read_real_subdirs(
    dir: &Path,
    warnings: &mut Vec<WorkspaceRegistryWarning>,
) -> std::io::Result<Vec<PathBuf>> {
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            warnings.push(WorkspaceRegistryWarning {
                path: entry.path(),
                detail: "ignoring symlink inside workspaces store".into(),
            });
            continue;
        }
        if file_type.is_dir() {
            subdirs.push(entry.path());
        }
    }
    subdirs.sort();
    Ok(subdirs)
}

fn read_registration_optional(
    path: &Path,
    warnings: &mut Vec<WorkspaceRegistryWarning>,
) -> Option<WorkspaceRegistration> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => {
            warnings.push(WorkspaceRegistryWarning {
                path: path.to_path_buf(),
                detail: error.to_string(),
            });
            return None;
        }
    };
    if !metadata.file_type().is_file() || metadata.len() > REGISTRATION_SIZE_LIMIT {
        warnings.push(WorkspaceRegistryWarning {
            path: path.to_path_buf(),
            detail: "workspace registration is not a bounded regular file".into(),
        });
        return None;
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            warnings.push(WorkspaceRegistryWarning {
                path: path.to_path_buf(),
                detail: error.to_string(),
            });
            return None;
        }
    };
    match serde_json::from_slice::<WorkspaceRegistration>(&bytes) {
        Ok(record) => Some(record),
        Err(error) => {
            warnings.push(WorkspaceRegistryWarning {
                path: path.to_path_buf(),
                detail: format!("invalid workspace registration JSON: {error}"),
            });
            None
        }
    }
}

fn compute_last_activity_secs(
    index_dir: &Path,
    has_index_dir: bool,
    registration: Option<&WorkspaceRegistration>,
) -> u64 {
    let mut newest = registration.map_or(0, |record| record.last_seen_at_ms / 1000);
    if !has_index_dir {
        return newest;
    }
    for entry in WalkDir::new(index_dir)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if entry.file_type().is_symlink() {
            continue;
        }
        if let Ok(metadata) = entry.metadata() {
            if let Ok(modified) = metadata.modified() {
                if let Ok(duration) = modified.duration_since(UNIX_EPOCH) {
                    newest = newest.max(duration.as_secs());
                }
            }
        }
    }
    newest
}

fn safe_directory_size(root: &Path, warnings: &mut Vec<WorkspaceRegistryWarning>) -> u64 {
    let mut total = 0u64;
    for entry in WalkDir::new(root).follow_links(false) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                warnings.push(WorkspaceRegistryWarning {
                    path: error
                        .path()
                        .map(Path::to_path_buf)
                        .unwrap_or_else(|| root.to_path_buf()),
                    detail: error.to_string(),
                });
                continue;
            }
        };
        if entry.file_type().is_symlink() {
            continue;
        }
        if entry.file_type().is_file() {
            if let Ok(metadata) = entry.metadata() {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

fn is_strictly_inside_root(canonical_root: &Path, target: &Path) -> bool {
    let Ok(canonical_target) = target.canonicalize() else {
        return false;
    };
    canonical_target != canonical_root && canonical_target.starts_with(canonical_root)
}

/// Безопасное рекурсивное удаление дерева без переходов по симлинкам.
fn safe_remove_tree(root: &Path) -> std::io::Result<()> {
    let metadata = fs::symlink_metadata(root)?;
    if metadata.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing to traverse symlink during index gc",
        ));
    }
    if !metadata.is_dir() {
        return fs::remove_file(root);
    }
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() || !file_type.is_dir() {
            fs::remove_file(&path)?;
        } else {
            safe_remove_tree(&path)?;
        }
    }
    fs::remove_dir(root)
}

fn remove_dir_if_empty(dir: &Path) -> std::io::Result<()> {
    let mut entries = fs::read_dir(dir)?;
    if entries.next().is_none() {
        fs::remove_dir(dir)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use tempfile::tempdir;

    use super::{IndexGcOptions, PruneReason, SECONDS_PER_DAY, prune_unused_indexes_at};
    use crate::owner::IndexOwner;
    use crate::registry::{WORKSPACE_REGISTRATION_SCHEMA_VERSION, WorkspaceRegistration};

    fn write_fake_worktree(
        data_root: &Path,
        repo_id: &str,
        worktree_id: &str,
        workspace_root: Option<&Path>,
        last_seen_secs: u64,
        index_payload: Option<&[u8]>,
    ) -> (PathBuf, PathBuf) {
        let worktree_dir = data_root.join("workspaces").join(repo_id).join(worktree_id);
        let index_dir = worktree_dir.join("index/grepai");
        fs::create_dir_all(&worktree_dir).expect("worktree dir");
        if let Some(payload) = index_payload {
            fs::create_dir_all(&index_dir).expect("index dir");
            fs::write(index_dir.join("index.gob"), payload).expect("index payload");
        }
        if let Some(root) = workspace_root {
            let record = WorkspaceRegistration {
                schema_version: WORKSPACE_REGISTRATION_SCHEMA_VERSION,
                root: root.to_path_buf(),
                repository_id: repo_id.to_owned(),
                worktree_id: worktree_id.to_owned(),
                git_backed: true,
                linked_worktree: false,
                index_directory: index_dir.clone(),
                registered_at_ms: last_seen_secs * 1000,
                last_seen_at_ms: last_seen_secs * 1000,
            };
            fs::write(
                worktree_dir.join("workspace.json"),
                serde_json::to_vec(&record).expect("registration json"),
            )
            .expect("write registration");
        }
        (worktree_dir, index_dir)
    }

    #[test]
    fn gc_dry_run_and_apply_prune_stale_ephemeral_and_worktree_indexes() {
        let temp = tempdir().expect("temp dir");
        let data_root = temp.path().join("data");
        // Реальный путь вне системного temp имитируем через несуществующий/существующий каталог,
        // а для проверки свежести и устаревания используем фиксированное время `now_secs`.
        let now_secs = 2_000_000_000u64;
        let fresh_secs = now_secs - 2 * SECONDS_PER_DAY;
        let stale_secs = now_secs - 45 * SECONDS_PER_DAY;

        // 1. Эфемерный scratch-воркспейс Claude
        let (ephemeral_wt, ephemeral_idx) = write_fake_worktree(
            &data_root,
            &"1".repeat(64),
            &"a".repeat(64),
            Some(Path::new(
                "/Users/test/Library/Application Support/Claude/scratch-workspaces/s1",
            )),
            fresh_secs,
            Some(&vec![b'e'; 4096]),
        );

        // 2. Связанный эфемерный worktree агента
        let (agent_wt, agent_idx) = write_fake_worktree(
            &data_root,
            &"2".repeat(64),
            &"b".repeat(64),
            Some(Path::new("/Users/test/repo/.claude/worktrees/agent-1")),
            fresh_secs,
            Some(&vec![b'w'; 8192]),
        );

        // 3. Осиротевший устаревший индекс без workspace.json (проверяем через будущее `now_secs`)
        let (_, orphan_idx) = write_fake_worktree(
            &data_root,
            &"3".repeat(64),
            &"c".repeat(64),
            None,
            stale_secs,
            Some(&vec![b'o'; 2048]),
        );

        // 4. Отсутствующий корень проекта
        let (missing_wt, missing_idx) = write_fake_worktree(
            &data_root,
            &"4".repeat(64),
            &"d".repeat(64),
            Some(Path::new("/Users/test/nonexistent-project-xyz-99999")),
            fresh_secs,
            Some(&vec![b'm'; 1024]),
        );

        // Используем `future_now` (+60 дней от текущего системного времени), чтобы mtime файлов
        // в `orphan_idx` был гарантированно старше 30 дней.
        let future_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs()
            + 60 * SECONDS_PER_DAY;

        let dry = prune_unused_indexes_at(
            &data_root,
            &IndexGcOptions {
                older_than_days: 30,
                dry_run: true,
                prune_missing_and_ephemeral: true,
                prune_linked_agent_worktrees: true,
            },
            future_now,
        )
        .expect("dry run succeeds");
        assert!(dry.dry_run);
        assert_eq!(dry.scanned_workspaces, 4);
        assert_eq!(dry.candidates.len(), 4);
        assert_eq!(dry.total_reclaimed_bytes, 0);
        assert!(dry.total_reclaimable_bytes >= 4096 + 8192 + 2048 + 1024);
        assert!(ephemeral_idx.exists());
        assert!(agent_idx.exists());
        assert!(orphan_idx.exists());
        assert!(missing_idx.exists());

        let applied = prune_unused_indexes_at(
            &data_root,
            &IndexGcOptions {
                older_than_days: 30,
                dry_run: false,
                prune_missing_and_ephemeral: true,
                prune_linked_agent_worktrees: true,
            },
            future_now,
        )
        .expect("apply succeeds");
        assert!(!applied.dry_run);
        assert_eq!(applied.candidates.len(), 4);
        assert!(applied.candidates.iter().all(|entry| entry.removed));
        assert!(applied.total_reclaimed_bytes >= 4096 + 8192 + 2048 + 1024);
        assert!(!ephemeral_wt.exists());
        assert!(!missing_wt.exists());
        assert!(!agent_idx.exists());
        assert!(agent_wt.join("workspace.json").is_file());
        assert!(!orphan_idx.exists());
        assert!(
            applied
                .candidates
                .iter()
                .any(|entry| entry.reason == PruneReason::EphemeralRoot)
        );
        assert!(
            applied
                .candidates
                .iter()
                .any(|entry| entry.reason == PruneReason::LinkedAgentWorktree)
        );
        assert!(
            applied
                .candidates
                .iter()
                .any(|entry| entry.reason == PruneReason::MissingRoot)
        );
        assert!(
            applied
                .candidates
                .iter()
                .any(|entry| entry.reason == PruneReason::OrphanedIndex)
        );
    }

    #[test]
    fn gc_skips_busy_owner_lock_and_refuses_symlinks() {
        let temp = tempdir().expect("temp dir");
        let data_root = temp.path().join("data");
        let (_, busy_idx) = write_fake_worktree(
            &data_root,
            &"5".repeat(64),
            &"e".repeat(64),
            Some(Path::new("/Users/test/nonexistent-busy-root-99999")),
            1_000,
            Some(&vec![b'b'; 2048]),
        );
        let _owner = IndexOwner::acquire_path(&busy_idx, &busy_idx.join("hzr-owner.lock"))
            .expect("hold owner lock");

        #[cfg(unix)]
        let victim = {
            let victim = temp.path().join("victim");
            fs::create_dir_all(&victim).expect("victim dir");
            fs::write(victim.join("keep.txt"), b"important").expect("victim file");
            let symlinked_wt = data_root
                .join("workspaces")
                .join("6".repeat(64))
                .join("f".repeat(64));
            fs::create_dir_all(symlinked_wt.join("index")).expect("symlink parent");
            std::os::unix::fs::symlink(&victim, symlinked_wt.join("index/grepai"))
                .expect("index symlink");
            victim
        };

        let future_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock")
            .as_secs()
            + 60 * SECONDS_PER_DAY;

        let report = prune_unused_indexes_at(
            &data_root,
            &IndexGcOptions {
                older_than_days: 30,
                dry_run: false,
                prune_missing_and_ephemeral: true,
                prune_linked_agent_worktrees: true,
            },
            future_now,
        )
        .expect("gc handles busy and symlink safely");

        assert_eq!(
            report.skipped_busy,
            vec![busy_idx.canonicalize().expect("canonical busy index")]
        );
        assert!(busy_idx.exists(), "busy index must never be removed");
        #[cfg(unix)]
        {
            assert!(
                victim.join("keep.txt").is_file(),
                "symlink target must never be traversed or deleted"
            );
            assert!(!report.warnings.is_empty());
        }
    }

    #[test]
    fn external_volume_paths_cover_macos_and_linux_mount_prefixes() {
        for external in [
            "/Volumes/ExternalDrive/repo",
            "/mnt/usb/project",
            "/media/alice/ssd/project",
            "/run/media/alice/ssd/project",
        ] {
            assert!(
                super::is_external_volume_path(Path::new(external)),
                "{external} must be recognized as external volume"
            );
        }
        for local in [
            "/Users/alice/project",
            "/home/alice/project",
            "/mnt_custom/project",
            "/run/user/1000/project",
        ] {
            assert!(
                !super::is_external_volume_path(Path::new(local)),
                "{local} must not be treated as external volume"
            );
        }
    }

    #[test]
    fn linked_agent_worktree_respects_older_than_days_while_root_exists() {
        let temp = tempdir().expect("temp dir");
        // Существующий каталог связанного worktree агента.
        let existing_worktree = temp.path().join("repo/.claude/worktrees/active-agent");
        fs::create_dir_all(&existing_worktree).expect("create active worktree");
        let missing_worktree = Path::new("/Users/test/repo/.claude/worktrees/deleted-agent");

        let options = IndexGcOptions {
            older_than_days: 7,
            dry_run: true,
            // Отключаем эфемерный фильтр, т.к. tempdir лежит в системном `/tmp`/`/var/folders`.
            prune_missing_and_ephemeral: false,
            prune_linked_agent_worktrees: true,
        };

        // Свежий существующий worktree (age_days = 2 < 7) не должен попадать под очистку.
        assert_eq!(
            super::classify_candidate(Some(&existing_worktree), true, 2, &options),
            None
        );
        // Устаревший существующий worktree (age_days = 7 >= 7) подлежит очистке.
        assert_eq!(
            super::classify_candidate(Some(&existing_worktree), true, 7, &options),
            Some(PruneReason::LinkedAgentWorktree)
        );
        // Удалённый с диска worktree очищается сразу независимо от возраста.
        assert_eq!(
            super::classify_candidate(Some(missing_worktree), true, 0, &options),
            Some(PruneReason::LinkedAgentWorktree)
        );
    }
}
