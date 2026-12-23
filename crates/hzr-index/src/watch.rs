use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::process::{Child, Command};
use tokio::time::{Instant, sleep, timeout};

use crate::error::{IndexError, Result};
use crate::grepai::Deadlines;
use crate::owner::IndexOwner;
use crate::process;
use crate::workspace::Workspace;

static WATCH_RUNTIME_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) async fn start(
    binary: &Path,
    workspace: &Workspace,
    deadlines: &Deadlines,
    isolated_worktree: bool,
) -> Result<WatchHandle> {
    let owner = IndexOwner::acquire(workspace)?;
    // 0.11.4: existing indexes pick up the managed ignore list before the watcher reads it.
    crate::grepai::ensure_managed_ignores_in_config(&workspace.index.config)?;
    // Так как мы держим эксклюзивную блокировку владельца, любые старые каталоги в `hzr-runtime`
    // являются осиротевшими после аварийного завершения предыдущих watcher-процессов.
    prune_orphaned_runtime_dirs(&workspace.index.directory.join("hzr-runtime"));
    let runtime_dir = watch_runtime_dir(workspace);
    std::fs::create_dir_all(&runtime_dir).map_err(|source| IndexError::Io {
        operation: "create grepai watch runtime",
        path: runtime_dir.clone(),
        source,
    })?;
    let log_path = runtime_dir.join("grepai-watch.log");
    let stdout = match open_log(&log_path) {
        Ok(file) => file,
        Err(error) => {
            let _ = std::fs::remove_dir_all(&runtime_dir);
            return Err(error);
        }
    };
    let stderr = match stdout.try_clone() {
        Ok(file) => file,
        Err(source) => {
            let _ = std::fs::remove_dir_all(&runtime_dir);
            return Err(IndexError::Io {
                operation: "clone grepai watch log handle",
                path: log_path,
                source,
            });
        }
    };
    let mut command = Command::new(binary);
    command
        .args(["watch", "--no-ui", "--log-dir"])
        .arg(&runtime_dir);
    if isolated_worktree {
        command.arg(crate::grepai::SINGLE_WORKTREE_WATCH_FLAG);
    }
    command
        .current_dir(&workspace.identity.root)
        .env("GREPAI_BACKGROUND", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .kill_on_drop(true);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(source) => {
            let _ = std::fs::remove_dir_all(&runtime_dir);
            return Err(IndexError::CommandUnavailable {
                operation: "start grepai watch",
                program: binary.to_path_buf(),
                source,
            });
        }
    };
    let pid = match child.id() {
        Some(pid) => pid,
        None => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = std::fs::remove_dir_all(&runtime_dir);
            return Err(IndexError::InvalidEngineOutput {
                engine: "grepai",
                operation: "start watch",
                detail: "spawned watcher has no process id".into(),
            });
        }
    };
    if let Err(error) = wait_until_started(
        &mut child,
        pid,
        &runtime_dir,
        &log_path,
        deadlines.watch_start,
    )
    .await
    {
        let _ = child.kill().await;
        let _ = child.wait().await;
        let _ = std::fs::remove_dir_all(&runtime_dir);
        return Err(error);
    }

    Ok(WatchHandle {
        binary: binary.to_path_buf(),
        root: workspace.identity.root.clone(),
        runtime_dir,
        log_path,
        child,
        _owner: owner,
        stop_deadline: deadlines.watch_stop,
        started_at: Instant::now(),
        stopped: false,
    })
}

pub struct WatchHandle {
    binary: PathBuf,
    root: PathBuf,
    runtime_dir: PathBuf,
    log_path: PathBuf,
    child: Child,
    _owner: IndexOwner,
    stop_deadline: Duration,
    started_at: Instant,
    stopped: bool,
}

impl WatchHandle {
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }

    pub fn log_path(&self) -> &Path {
        &self.log_path
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    pub fn uptime(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn is_running(&mut self) -> Result<bool> {
        self.child
            .try_wait()
            .map(|status| status.is_none())
            .map_err(|source| IndexError::Io {
                operation: "check grepai watch process",
                path: self.binary.clone(),
                source,
            })
    }

    pub fn ready_marker_observed(&self) -> Result<bool> {
        Ok(ready_pid(&self.runtime_dir)? == self.pid())
    }

    pub async fn shutdown(mut self) -> Result<()> {
        // 0.11.4: a watcher that already exited has nothing to stop. Asking grepai to stop
        // it fails (no process, and its workspace may be gone), which turned every reap of a
        // failed tombstone into a `watcher_maintenance_failed` event.
        if matches!(self.child.try_wait(), Ok(Some(_))) {
            self.stopped = true;
            return remove_runtime_dir(&self.runtime_dir);
        }
        let args = [
            OsString::from("watch"),
            OsString::from("--stop"),
            OsString::from("--log-dir"),
            self.runtime_dir.as_os_str().to_owned(),
        ];
        let stop_result = process::output(
            &self.binary,
            &args,
            &self.root,
            self.stop_deadline,
            "stop grepai watch",
        )
        .await
        .and_then(|output| process::require_success(output, "stop grepai watch"));

        if stop_result.is_ok() {
            match timeout(self.stop_deadline, self.child.wait()).await {
                Ok(Ok(_)) => {
                    self.stopped = true;
                    return remove_runtime_dir(&self.runtime_dir);
                }
                Ok(Err(source)) => {
                    let _ = self.child.kill().await;
                    self.stopped = true;
                    let _ = std::fs::remove_dir_all(&self.runtime_dir);
                    return Err(IndexError::Io {
                        operation: "wait for grepai watch shutdown",
                        path: self.binary.clone(),
                        source,
                    });
                }
                Err(_) => {
                    let _ = self.child.kill().await;
                    let _ = self.child.wait().await;
                    self.stopped = true;
                    let _ = std::fs::remove_dir_all(&self.runtime_dir);
                    return Err(IndexError::DeadlineExceeded {
                        operation: "stop grepai watch",
                        duration: self.stop_deadline,
                    });
                }
            }
        }

        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
        self.stopped = true;
        let cleanup_result = remove_runtime_dir(&self.runtime_dir);
        stop_result.and(cleanup_result)
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.child.start_kill();
            // Пытаемся сразу собрать уже завершившийся процесс без блокировки.
            let _ = self.child.try_wait();
            let _ = std::fs::remove_dir_all(&self.runtime_dir);
        }
    }
}

fn prune_orphaned_runtime_dirs(runtime_root: &Path) {
    let Ok(entries) = std::fs::read_dir(runtime_root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn remove_runtime_dir(path: &Path) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(source) => Err(IndexError::Io {
            operation: "remove grepai watch runtime",
            path: path.to_path_buf(),
            source,
        }),
    }
}

fn open_log(path: &Path) -> Result<File> {
    OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .map_err(|source| IndexError::Io {
            operation: "create grepai watch log",
            path: path.to_path_buf(),
            source,
        })
}

fn watch_runtime_dir(workspace: &Workspace) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = WATCH_RUNTIME_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    workspace.index.directory.join("hzr-runtime").join(format!(
        "{}-{}-{nanos}-{sequence}",
        &workspace.identity.worktree_id[..12],
        std::process::id()
    ))
}

async fn wait_until_started(
    child: &mut Child,
    pid: u32,
    runtime_dir: &Path,
    log_path: &Path,
    deadline: Duration,
) -> Result<()> {
    // A grepai watch can spend substantially longer than the startup deadline
    // building its first index. Its ready marker describes index readiness, not
    // process liveness, so waiting for that marker here kills healthy initial
    // scans. Keep only a short stability probe that catches immediate exits.
    let stability_window = deadline.min(Duration::from_millis(250));
    let expires = Instant::now() + stability_window;
    loop {
        if ready_pid(runtime_dir)? == Some(pid) {
            return Ok(());
        }
        if let Some(status) = child.try_wait().map_err(|source| IndexError::Io {
            operation: "check grepai watch startup",
            path: log_path.to_path_buf(),
            source,
        })? {
            return Err(IndexError::WatchExited {
                code: status.code(),
                log_path: log_path.to_path_buf(),
            });
        }
        if Instant::now() >= expires {
            return Ok(());
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn ready_pid(runtime_dir: &Path) -> Result<Option<u32>> {
    let entries = std::fs::read_dir(runtime_dir).map_err(|source| IndexError::Io {
        operation: "read grepai watch runtime",
        path: runtime_dir.to_path_buf(),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| IndexError::Io {
            operation: "read grepai watch runtime entry",
            path: runtime_dir.to_path_buf(),
            source,
        })?;
        if entry.path().extension().and_then(|value| value.to_str()) != Some("ready") {
            continue;
        }
        let content = std::fs::read_to_string(entry.path()).map_err(|source| IndexError::Io {
            operation: "read grepai ready marker",
            path: entry.path(),
            source,
        })?;
        let mut lines = content.lines();
        if lines.next() != Some("ready") {
            return Err(IndexError::InvalidEngineOutput {
                engine: "grepai",
                operation: "read watch ready marker",
                detail: format!("invalid marker at {}", entry.path().display()),
            });
        }
        let pid = lines
            .next()
            .ok_or_else(|| IndexError::InvalidEngineOutput {
                engine: "grepai",
                operation: "read watch ready marker",
                detail: format!("missing pid at {}", entry.path().display()),
            })?
            .parse::<u32>()
            .map_err(|error| IndexError::InvalidEngineOutput {
                engine: "grepai",
                operation: "read watch ready marker",
                detail: error.to_string(),
            })?;
        return Ok(Some(pid));
    }
    Ok(None)
}
