use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{IndexError, Result};
use crate::generation::IndexGeneration;
use crate::owner::IndexOwner;
use crate::process;
use crate::watch::{self, WatchHandle};
use crate::workspace::{IndexPlacement, Workspace};

pub const SUPPORTED_GREPAI_VERSION: &str = "1.2.0"; // 1.1.0: grepai 0.38-1.2 fixes (watcher, crash safety, index meta)
pub const SINGLE_WORKTREE_WATCH_FLAG: &str = "--no-worktree-discovery";
/// Directories HZR always keeps out of a managed index. Claude Code creates agent worktrees
/// under `.claude/worktrees/` inside the repository: each is a full checkout of the same
/// code, so indexing it duplicates every file, and creating one is a burst of thousands of
/// file events that used to kill the grepai watcher. (0.11.4)
pub const MANAGED_INDEX_IGNORES: &[&str] = &[".claude/worktrees"];
static CONFIG_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug)]
pub struct Deadlines {
    pub version: Duration,
    pub initialize: Duration,
    pub watch_start: Duration,
    pub watch_stop: Duration,
}

impl Default for Deadlines {
    fn default() -> Self {
        Self {
            // Process launch can exceed three seconds on a loaded CI/macOS host even
            // though the pinned binary returns immediately once scheduled.
            version: Duration::from_secs(10),
            initialize: Duration::from_secs(30),
            watch_start: Duration::from_secs(120),
            watch_stop: Duration::from_secs(35),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EmbeddingProvider {
    #[default]
    Ollama,
    LmStudio,
    OpenAi,
    Synthetic,
    OpenRouter,
}

impl EmbeddingProvider {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::LmStudio => "lmstudio",
            Self::OpenAi => "openai",
            Self::Synthetic => "synthetic",
            Self::OpenRouter => "openrouter",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreBackend {
    #[default]
    Gob,
    Postgres,
    Qdrant,
}

impl StoreBackend {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Gob => "gob",
            Self::Postgres => "postgres",
            Self::Qdrant => "qdrant",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InitOptions {
    pub provider: EmbeddingProvider,
    pub model: Option<String>,
    pub backend: StoreBackend,
    pub repository_graph: bool,
}

impl Default for InitOptions {
    fn default() -> Self {
        Self {
            provider: EmbeddingProvider::default(),
            model: None,
            backend: StoreBackend::default(),
            repository_graph: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InitOutcome {
    Initialized,
    AlreadyInitialized,
    RepositoryGraphEnabled,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct IndexStatus {
    pub placement: IndexPlacement,
    pub initialized: bool,
    pub vectors_present: bool,
    pub symbols_present: bool,
    pub repository_graph_present: bool,
    pub duplicate_index_dirs: Vec<PathBuf>,
    #[serde(default)]
    pub unreadable_index_paths: Vec<PathBuf>,
    pub generation: Option<IndexGeneration>,
}

#[derive(Clone, Debug)]
pub struct GrepAi {
    binary: PathBuf,
    workspace: Workspace,
    deadlines: Deadlines,
    version: String,
}

impl GrepAi {
    pub async fn connect(
        binary: PathBuf,
        workspace: Workspace,
        deadlines: Deadlines,
    ) -> Result<Self> {
        let version = verify_version(&binary, &workspace.identity.root, deadlines.version).await?;
        Ok(Self {
            binary,
            workspace,
            deadlines,
            version,
        })
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    pub fn status(&self) -> Result<IndexStatus> {
        let initialized = self.workspace.index.config.is_file();
        Ok(IndexStatus {
            placement: self.workspace.placement()?,
            initialized,
            vectors_present: self.workspace.index.vectors.is_file(),
            symbols_present: self.workspace.index.symbols.is_file(),
            repository_graph_present: self.workspace.index.repository_graph.is_file(),
            duplicate_index_dirs: self.workspace.duplicate_index_dirs.clone(),
            unreadable_index_paths: self.workspace.unreadable_index_paths.clone(),
            generation: initialized
                .then(|| IndexGeneration::read(&self.workspace))
                .transpose()?,
        })
    }

    pub async fn initialize(&self, options: &InitOptions) -> Result<InitOutcome> {
        self.workspace.require_single_index()?;
        self.workspace.prepare_index_location()?;
        if self.workspace.index.config.is_file() {
            if options.repository_graph && self.enable_repository_graph()? {
                return Ok(InitOutcome::RepositoryGraphEnabled);
            }
            return Ok(InitOutcome::AlreadyInitialized);
        }
        let _owner = IndexOwner::acquire(&self.workspace)?;
        if options.model.as_deref().is_some_and(str::is_empty) {
            return Err(IndexError::InvalidInput {
                field: "embedding model",
                reason: "model must not be empty".into(),
            });
        }

        let mut args = vec![
            OsString::from("init"),
            OsString::from("--yes"),
            OsString::from("--provider"),
            OsString::from(options.provider.as_str()),
            OsString::from("--backend"),
            OsString::from(options.backend.as_str()),
        ];
        if let Some(model) = &options.model {
            args.push(OsString::from("--model"));
            args.push(OsString::from(model));
        }
        // 0.11.0 (heAdz0r/hzr#22): `grepai init` appends `.grepai/` to a present
        // `.gitignore` — a tracked file of the user's repository, dirtied in every
        // workspace and worktree even when git already ignores `.grepai`. HZR keeps
        // its link out of `git status` through the local `info/exclude` instead
        // (coordinator, `hzr doctor --fix`), so grepai's append is undone.
        let gitignore = self.workspace.identity.root.join(".gitignore");
        let gitignore_before = fs::read(&gitignore).ok();
        let output = process::output(
            &self.binary,
            &args,
            &self.workspace.identity.root,
            self.deadlines.initialize,
            "initialize grepai",
        )
        .await;
        if let Some(before) = &gitignore_before {
            restore_gitignore_if_only_grepai_added(&gitignore, before);
        }
        let output = output?;
        process::require_success(output, "initialize grepai")?;
        self.workspace.require_initialized()?;
        disable_search_dedup_in_config(&self.workspace.index.config)?; // 0.11.1 (grepai 0.37.0)
        ensure_managed_ignores_in_config(&self.workspace.index.config)?; // 0.11.4
        if options.repository_graph {
            enable_repository_graph_in_config(&self.workspace.index.config)?;
        }
        Ok(InitOutcome::Initialized)
    }

    /// Keep the managed `.grepai` link out of `git status` via the local `info/exclude`.
    /// For callers outside a CLI lifecycle transaction. (0.11.0, heAdz0r/hzr#22)
    pub fn exclude_managed_entry(&self) {
        self.workspace.exclude_managed_entry();
    }

    fn enable_repository_graph(&self) -> Result<bool> {
        let config = read_managed_config(&self.workspace.index.config)?;
        if repository_graph_enabled(&config)? {
            return Ok(false);
        }
        let _owner = IndexOwner::acquire(&self.workspace)?;
        enable_repository_graph_in_config(&self.workspace.index.config)?;
        Ok(true)
    }

    pub async fn start_watch(&self) -> Result<WatchHandle> {
        self.workspace.require_single_index()?;
        self.workspace.require_initialized()?;
        let isolated_watch = self.supports_isolated_watch().await?;
        let worktrees = self
            .workspace
            .git_worktree_count(self.deadlines.version)
            .await?;
        if worktrees > 1 && !isolated_watch {
            return Err(IndexError::UnsupportedWatchTopology {
                worktrees,
                required_flag: SINGLE_WORKTREE_WATCH_FLAG,
            });
        }
        watch::start(
            &self.binary,
            &self.workspace,
            &self.deadlines,
            isolated_watch,
        )
        .await
    }

    async fn supports_isolated_watch(&self) -> Result<bool> {
        let output = process::output(
            &self.binary,
            &[OsString::from("watch"), OsString::from("--help")],
            &self.workspace.identity.root,
            self.deadlines.version,
            "probe grepai watch capabilities",
        )
        .await?;
        let stdout = process::require_success(output, "probe grepai watch capabilities")?;
        Ok(stdout
            .windows(SINGLE_WORKTREE_WATCH_FLAG.len())
            .any(|window| window == SINGLE_WORKTREE_WATCH_FLAG.as_bytes()))
    }
}

/// Undo `grepai init`'s `.gitignore` append — and only that. The file is restored
/// when its new content is exactly the old content plus an optional separating
/// newline and a `.grepai/` line; any other change is someone else's and is left
/// alone. (0.11.0, heAdz0r/hzr#22)
pub fn restore_gitignore_if_only_grepai_added(path: &Path, before: &[u8]) {
    let Ok(after) = fs::read(path) else {
        return;
    };
    if is_only_grepai_gitignore_append(before, &after) {
        let _ = fs::write(path, before);
    }
}

/// Whether `after` is `before` plus exactly what `grepai init` appends: an optional
/// separating newline and a `.grepai/` line. Also used by `hzr doctor --fix` to undo the
/// append in repositories dirtied before 0.11.0. (heAdz0r/hzr#22)
#[must_use]
pub fn is_only_grepai_gitignore_append(before: &[u8], after: &[u8]) -> bool {
    let Some(added) = after.strip_prefix(before) else {
        return false;
    };
    let added = added.strip_prefix(b"\n").unwrap_or(added);
    added == b".grepai/\n" || added == b".grepai/"
}

fn enable_repository_graph_in_config(path: &Path) -> Result<()> {
    let config = read_managed_config(path)?;
    if repository_graph_enabled(&config)? {
        return Ok(());
    }

    let mut lines = config
        .split_inclusive('\n')
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if !config.ends_with('\n') && config.rsplit_once('\n').is_none() {
        lines = vec![config.clone()];
    }
    let rpg = lines.iter().position(|line| line.trim_end() == "rpg:");
    match rpg {
        Some(section) => {
            let end = lines
                .iter()
                .enumerate()
                .skip(section + 1)
                .find_map(|(index, line)| {
                    (!line.starts_with(' ') && !line.starts_with('\t') && !line.trim().is_empty())
                        .then_some(index)
                })
                .unwrap_or(lines.len());
            if let Some(enabled) = lines[section + 1..end]
                .iter()
                .position(|line| line.trim_start().starts_with("enabled:"))
                .map(|offset| section + 1 + offset)
            {
                let newline = if lines[enabled].ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                lines[enabled] = format!("    enabled: true{newline}");
            } else {
                lines.insert(section + 1, "    enabled: true\n".to_owned());
            }
        }
        None => {
            if !config.is_empty() && !config.ends_with('\n') {
                lines.push("\n".to_owned());
            }
            lines.push("rpg:\n".to_owned());
            lines.push("    enabled: true\n".to_owned());
        }
    }

    write_managed_config(path, &lines.concat())
}

/// Replace the managed grepai config atomically (temp file + rename, mode 0600).
fn write_managed_config(path: &Path, updated: &str) -> Result<()> {
    // Запрещаем перезапись, если целевой файл подменён симлинком или каталогом.
    if fs::symlink_metadata(path).is_ok_and(|metadata| !metadata.file_type().is_file()) {
        return Err(IndexError::InvalidInput {
            field: "grepai config",
            reason: format!("{} is not a regular file", path.display()),
        });
    }
    let sequence = CONFIG_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temporary = path.with_extension(format!("yaml.hzr-{}-{sequence}.tmp", std::process::id()));
    let write_result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary).map_err(|source| IndexError::Io {
            operation: "create grepai config temporary",
            path: temporary.clone(),
            source,
        })?;
        file.write_all(updated.as_bytes())
            .and_then(|()| file.sync_all())
            .map_err(|source| IndexError::Io {
                operation: "write grepai config temporary",
                path: temporary.clone(),
                source,
            })?;
        fs::rename(&temporary, path).map_err(|source| IndexError::Io {
            operation: "replace grepai config",
            path: path.to_path_buf(),
            source,
        })?;
        if let Some(parent) = path.parent() {
            let _ = fs::File::open(parent).and_then(|dir| dir.sync_all());
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

/// Add every [`MANAGED_INDEX_IGNORES`] entry missing from the top-level `ignore:` list,
/// keeping the user's own entries and their order. Returns whether the file changed.
/// Callers hold the index owner lock; a running watcher reads the list at its next start.
/// (0.11.4)
pub fn ensure_managed_ignores_in_config(path: &Path) -> Result<bool> {
    let config = read_managed_config(path)?;
    let Some(updated) = config_with_managed_ignores(&config) else {
        return Ok(false);
    };
    write_managed_config(path, &updated)?;
    Ok(true)
}

fn config_with_managed_ignores(config: &str) -> Option<String> {
    let mut lines: Vec<String> = config.split_inclusive('\n').map(str::to_owned).collect();
    if lines.last().is_some_and(|line| !line.ends_with('\n')) {
        lines.last_mut().expect("last line").push('\n');
    }
    let top_level = |line: &str| !line.starts_with([' ', '\t']) && !line.trim().is_empty();
    let section = lines
        .iter()
        .position(|line| top_level(line) && line.trim_end().starts_with("ignore:"));
    let mut header_rewritten = false;
    let (insert_at, indent, present) = match section {
        Some(start) => {
            // An inline list (`ignore: [a, b]`) becomes a block list with the same entries.
            let inline = lines[start].trim_end()["ignore:".len()..].trim().to_owned();
            if !inline.is_empty() {
                let entries = inline
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .split(',')
                    .map(str::trim)
                    .filter(|entry| !entry.is_empty())
                    .map(|entry| format!("    - {entry}\n"));
                let block = std::iter::once("ignore:\n".to_owned()).chain(entries);
                lines.splice(start..=start, block);
                header_rewritten = true;
            }
            let end = lines
                .iter()
                .enumerate()
                .skip(start + 1)
                .find_map(|(index, line)| top_level(line).then_some(index))
                .unwrap_or(lines.len());
            let items: Vec<&String> = lines[start + 1..end]
                .iter()
                .filter(|line| line.trim_start().starts_with("- "))
                .collect();
            let indent = items.first().map_or_else(
                || "    ".to_owned(),
                |line| line[..line.len() - line.trim_start().len()].to_owned(),
            );
            let present = items
                .iter()
                .map(|line| {
                    line.trim()
                        .trim_start_matches("- ")
                        .trim()
                        .trim_matches(['\'', '"'])
                        .trim_end_matches('/')
                        .to_owned()
                })
                .collect::<Vec<_>>();
            (end, indent, present)
        }
        None => {
            lines.push("ignore:\n".to_owned());
            header_rewritten = true;
            (lines.len(), "    ".to_owned(), Vec::new())
        }
    };
    let missing: Vec<String> = MANAGED_INDEX_IGNORES
        .iter()
        .filter(|entry| !present.iter().any(|item| item == *entry))
        .map(|entry| format!("{indent}- {entry}\n"))
        .collect();
    if missing.is_empty() && !header_rewritten {
        return None;
    }
    lines.splice(insert_at..insert_at, missing);
    Some(lines.concat())
}

/// grepai 0.36+ writes `search.dedup.enabled: true` into a fresh config, which keeps
/// one chunk per file. Indexes created by earlier grepai have no such key and keep
/// every chunk. HZR pins the earlier behaviour so every workspace — new or existing —
/// answers `rgai` the same way. Only an existing `enabled` under `search.dedup` is
/// flipped; an absent key already means disabled. (0.11.1, grepai 0.37.0 upgrade)
fn disable_search_dedup_in_config(path: &Path) -> Result<()> {
    let config = read_managed_config(path)?;
    let mut lines: Vec<String> = config.split_inclusive('\n').map(str::to_owned).collect();
    let mut section = "";
    let mut in_dedup = false;
    let mut changed = false;
    for line in &mut lines {
        let indent = line.len() - line.trim_start().len();
        let key = line.trim();
        if indent == 0 && !key.is_empty() {
            section = if key == "search:" { "search" } else { "" };
            in_dedup = false;
        } else if section == "search" && indent == 4 {
            in_dedup = key == "dedup:";
        } else if in_dedup && indent == 8 && key == "enabled: true" {
            let newline = if line.ends_with('\n') { "\n" } else { "" };
            *line = format!("        enabled: false{newline}");
            changed = true;
        }
    }
    if changed {
        write_managed_config(path, &lines.concat())?;
    }
    Ok(())
}

fn read_managed_config(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path).map_err(|source| IndexError::Io {
        operation: "inspect grepai config",
        path: path.to_path_buf(),
        source,
    })?;
    if !metadata.file_type().is_file() {
        return Err(IndexError::InvalidInput {
            field: "grepai config",
            reason: format!("{} is not a regular file", path.display()),
        });
    }
    fs::read_to_string(path).map_err(|source| IndexError::Io {
        operation: "read grepai config",
        path: path.to_path_buf(),
        source,
    })
}

fn repository_graph_enabled(config: &str) -> Result<bool> {
    let mut in_rpg = false;
    for line in config.lines() {
        let trimmed = line.trim();
        if !(line.starts_with(' ') || line.starts_with('\t')) {
            in_rpg = trimmed == "rpg:";
            continue;
        }
        if in_rpg && trimmed.starts_with("enabled:") {
            return match trimmed.trim_start_matches("enabled:").trim() {
                "true" => Ok(true),
                "false" => Ok(false),
                value => Err(IndexError::InvalidInput {
                    field: "rpg.enabled",
                    reason: format!("expected true or false, got {value:?}"),
                }),
            };
        }
    }
    Ok(false)
}

async fn verify_version(binary: &Path, root: &Path, deadline: Duration) -> Result<String> {
    let output = process::output(
        binary,
        &[OsString::from("version")],
        root,
        deadline,
        "verify grepai version",
    )
    .await?;
    let stdout = process::require_success(output, "verify grepai version")?;
    let output = std::str::from_utf8(&stdout)
        .map_err(|error| IndexError::InvalidEngineOutput {
            engine: "grepai",
            operation: "verify version",
            detail: error.to_string(),
        })?
        .trim();
    let found = output
        .strip_prefix("grepai version ")
        .filter(|version| !version.is_empty() && !version.contains(char::is_whitespace))
        .ok_or_else(|| IndexError::InvalidEngineOutput {
            engine: "grepai",
            operation: "verify version",
            detail: format!("unexpected version output {output:?}"),
        })?;
    if found != SUPPORTED_GREPAI_VERSION {
        return Err(IndexError::UnsupportedVersion {
            expected: SUPPORTED_GREPAI_VERSION,
            found: found.to_owned(),
        });
    }
    Ok(found.to_owned())
}

#[cfg(test)]
mod tests {
    use super::config_with_managed_ignores;

    // 0.11.4: agent worktrees under `.claude/worktrees/` stay out of every managed index.
    #[test]
    fn managed_ignores_are_appended_to_the_existing_block() {
        let config =
            "version: 1\nignore:\n    - .git\n    - target\nupdate:\n    check_on_startup: false\n";
        let updated = config_with_managed_ignores(config).expect("entry added");
        assert_eq!(
            updated,
            "version: 1\nignore:\n    - .git\n    - target\n    - .claude/worktrees\nupdate:\n    check_on_startup: false\n"
        );
        assert_eq!(config_with_managed_ignores(&updated), None, "idempotent");
    }

    #[test]
    fn managed_ignores_respect_an_equivalent_user_entry() {
        assert_eq!(
            config_with_managed_ignores("ignore:\n  - \".claude/worktrees/\"\n"),
            None
        );
    }

    #[test]
    fn managed_ignores_create_a_missing_section() {
        assert_eq!(
            config_with_managed_ignores("version: 1").as_deref(),
            Some("version: 1\nignore:\n    - .claude/worktrees\n")
        );
    }

    #[test]
    fn managed_ignores_keep_inline_entries() {
        assert_eq!(
            config_with_managed_ignores("ignore: [.git, target]\nrpg:\n    enabled: true\n")
                .as_deref(),
            Some(
                "ignore:\n    - .git\n    - target\n    - .claude/worktrees\nrpg:\n    enabled: true\n"
            )
        );
        assert_eq!(
            config_with_managed_ignores("ignore: []\n").as_deref(),
            Some("ignore:\n    - .claude/worktrees\n")
        );
    }
}
