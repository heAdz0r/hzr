#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod tests;

use std::fs::{self, File, OpenOptions};
use std::io::ErrorKind;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use fs2::FileExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

use crate::client::IcmClient;
use crate::config::IcmConfig;
use crate::error::{MemoryError, Result};
use crate::installation::verify_installation;
use crate::layout::IcmLayout;
use crate::mcp;
use crate::runtime::{ProcessIdentity, RuntimeState};
use crate::types::{IcmTransport, ServiceHealth};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceStatus {
    Stopped,
    Running { pid: u32, health: ServiceHealth },
    Attached { health: ServiceHealth },
    Unready { pid: Option<u32>, reason: String },
    Exited { code: Option<i32> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartOutcome {
    Started { pid: u32, health: ServiceHealth },
    AlreadyRunning { pid: u32, health: ServiceHealth },
    Attached { health: ServiceHealth },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    Stopped,
    AlreadyStopped,
    Detached,
}

enum ManagedProcess {
    Stopped,
    Owned { child: Child, lock: File, pid: u32 },
    Attached { lock: Option<File> },
}

enum LockAcquisition {
    Owned(File),
    Attached(ServiceHealth),
    Cancelled,
}

pub struct IcmSupervisor {
    config: IcmConfig,
    layout: IcmLayout,
    client: IcmClient,
    lifecycle: Mutex<()>,
    process: Mutex<ManagedProcess>,
}

impl std::fmt::Debug for IcmSupervisor {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("IcmSupervisor")
            .field("executable", &self.config.executable)
            .field("endpoint", &self.client.endpoint())
            .field("database", &self.layout.database)
            .finish_non_exhaustive()
    }
}

impl IcmSupervisor {
    pub fn new(mut config: IcmConfig) -> Result<Self> {
        config.validate()?;
        let layout = IcmLayout::prepare(config.data_root())?;
        if config.transport == IcmTransport::Http {
            if let Some(state) = RuntimeState::load(&layout)? {
                config.bind_addr = state.endpoint;
            }
        }
        let token = layout.load_or_create_token()?;
        let client = IcmClient::new(config.clone(), layout.clone(), token, mcp::shared())?;
        Ok(Self {
            config,
            layout,
            client,
            lifecycle: Mutex::new(()),
            process: Mutex::new(ManagedProcess::Stopped),
        })
    }

    pub fn client(&self) -> IcmClient {
        self.client.clone()
    }

    pub fn layout(&self) -> &IcmLayout {
        &self.layout
    }

    pub async fn start(&self) -> Result<StartOutcome> {
        let _lifecycle = self.lifecycle.lock().await;
        match self.start_locked(None).await? {
            Some(outcome) => Ok(outcome),
            None => Err(MemoryError::UnexpectedResponse {
                operation: "process start",
                message: "ICM startup was cancelled unexpectedly".into(),
            }),
        }
    }

    pub async fn start_unless_cancelled(
        &self,
        cancelled: &AtomicBool,
    ) -> Result<Option<StartOutcome>> {
        let _lifecycle = self.lifecycle.lock().await;
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        self.start_locked(Some(cancelled)).await
    }

    async fn start_locked(&self, cancelled: Option<&AtomicBool>) -> Result<Option<StartOutcome>> {
        let mut process = self.process.lock().await;
        match &mut *process {
            ManagedProcess::Owned { child, pid, .. } => {
                if let Some(status) = child.try_wait().map_err(process_control)? {
                    let code = status.code();
                    release_owned(&mut process, &self.layout);
                    tracing::warn!(
                        ?code,
                        "previous ICM process had exited; starting a replacement"
                    );
                } else {
                    let health = self.client.readiness().await?;
                    return Ok(Some(StartOutcome::AlreadyRunning { pid: *pid, health }));
                }
            }
            ManagedProcess::Attached { .. } => match self.client.readiness().await {
                Ok(health) => return Ok(Some(StartOutcome::Attached { health })),
                Err(error) => {
                    tracing::warn!(%error, "attached ICM process is no longer ready");
                    *process = ManagedProcess::Stopped;
                }
            },
            ManagedProcess::Stopped => {}
        }

        verify_installation(&self.config).await?;
        let lock = match self.acquire_lock(cancelled).await? {
            LockAcquisition::Owned(lock) => lock,
            LockAcquisition::Attached(health) => {
                *process = ManagedProcess::Attached { lock: None };
                return Ok(Some(StartOutcome::Attached { health }));
            }
            LockAcquisition::Cancelled => return Ok(None),
        };
        if let Some(state) = RuntimeState::load(&self.layout)? {
            let identity = state.process.as_ref().ok_or_else(|| MemoryError::OwnershipUncertain(
                "previous launch has no committed child identity; reconcile the isolated runtime before retrying".into(),
            ))?;
            if identity.is_current()? {
                if self.config.transport != IcmTransport::Http
                    || state.endpoint != self.config.bind_addr
                    || !state.matches_executable(&self.config)?
                {
                    return Err(MemoryError::OwnershipUncertain(
                        "live ICM identity belongs to a different transport or executable".into(),
                    ));
                }
                let health = self.client.readiness().await.map_err(|_| MemoryError::OwnershipUncertain(
                    "previous ICM process is alive but its authenticated endpoint is unavailable".into(),
                ))?;
                *process = ManagedProcess::Attached { lock: Some(lock) };
                return Ok(Some(StartOutcome::Attached { health }));
            }
            RuntimeState::remove(&self.layout);
            let _ = fs::remove_file(&self.layout.pid_file);
        } else if let Some(pid) = crate::runtime::legacy_pid(&self.layout)? {
            if ProcessIdentity::capture(pid)?.is_some() {
                return Err(MemoryError::OwnershipUncertain(
                    "legacy ICM PID is alive without a verified endpoint/start identity".into(),
                ));
            }
            let _ = fs::remove_file(&self.layout.pid_file);
        }
        let token = self.layout.load_or_create_token()?;
        let mut runtime = RuntimeState::starting(&self.config, &self.layout)?;
        // A crash between spawn and identity commit must never authorize a second writer.
        runtime.persist(&self.layout)?;
        let mut child = match self.spawn(&token) {
            Ok(child) => child,
            Err(error) => {
                RuntimeState::remove(&self.layout);
                let _ = fs2::FileExt::unlock(&lock);
                return Err(error);
            }
        };
        let pid = match child.id() {
            Some(pid) => pid,
            None => {
                // Дочерний процесс уже завершился — дожидаемся его и очищаем runtime-состояние.
                let _ = child.wait().await;
                RuntimeState::remove(&self.layout);
                let _ = fs2::FileExt::unlock(&lock);
                return Err(MemoryError::UnexpectedResponse {
                    operation: "process start",
                    message: "spawned ICM process did not expose a process ID".into(),
                });
            }
        };
        let identity = ProcessIdentity::spawned(pid);
        let committed = identity.and_then(|identity| {
            runtime.process = Some(identity);
            runtime.persist(&self.layout)
        });
        if let Err(error) = committed {
            let _ = terminate_child(&mut child, self.config.shutdown_timeout).await;
            RuntimeState::remove(&self.layout);
            let _ = fs2::FileExt::unlock(&lock);
            return Err(error);
        }
        if let Err(error) = fs::write(&self.layout.pid_file, pid.to_string()) {
            let _ = terminate_child(&mut child, self.config.shutdown_timeout).await;
            RuntimeState::remove(&self.layout);
            let _ = fs2::FileExt::unlock(&lock);
            return Err(MemoryError::Io {
                operation: "write ICM PID file",
                path: self.layout.pid_file.clone(),
                source: error,
            });
        }

        let health = match self.wait_ready(&mut child, cancelled).await {
            Ok(Some(health)) => health,
            Ok(None) => {
                // Отмена запуска во время ожидания готовности: корректно останавливаем и убираем дочерний процесс.
                let _ = terminate_child(&mut child, self.config.shutdown_timeout).await;
                RuntimeState::remove(&self.layout);
                let _ = fs::remove_file(&self.layout.pid_file);
                let _ = fs2::FileExt::unlock(&lock);
                return Ok(None);
            }
            Err(error) => {
                let terminate_result =
                    terminate_child(&mut child, self.config.shutdown_timeout).await;
                RuntimeState::remove(&self.layout);
                let _ = fs::remove_file(&self.layout.pid_file);
                let _ = fs2::FileExt::unlock(&lock);
                terminate_result?;
                return Err(error);
            }
        };
        *process = ManagedProcess::Owned { child, lock, pid };
        Ok(Some(StartOutcome::Started { pid, health }))
    }

    pub async fn stop(&self) -> Result<StopOutcome> {
        let _lifecycle = self.lifecycle.lock().await;
        self.stop_locked().await
    }

    async fn stop_locked(&self) -> Result<StopOutcome> {
        let managed = {
            let mut process = self.process.lock().await;
            std::mem::replace(&mut *process, ManagedProcess::Stopped)
        };
        match managed {
            ManagedProcess::Stopped => Ok(StopOutcome::AlreadyStopped),
            ManagedProcess::Attached { lock } => {
                if let Some(lock) = lock {
                    fs2::FileExt::unlock(&lock).map_err(process_control)?;
                }
                Ok(StopOutcome::Detached)
            }
            ManagedProcess::Owned {
                mut child, lock, ..
            } => {
                self.client.disconnect_mcp().await;
                terminate_child(&mut child, self.config.shutdown_timeout).await?;
                RuntimeState::remove(&self.layout);
                let _ = fs::remove_file(&self.layout.pid_file);
                let unlock = fs2::FileExt::unlock(&lock).map_err(process_control);
                unlock?;
                Ok(StopOutcome::Stopped)
            }
        }
    }

    pub async fn restart(&self) -> Result<StartOutcome> {
        let _lifecycle = self.lifecycle.lock().await;
        if matches!(&*self.process.lock().await, ManagedProcess::Attached { .. }) {
            return Err(MemoryError::NotProcessOwner);
        }
        self.stop_locked().await?;
        match self.start_locked(None).await? {
            Some(outcome) => Ok(outcome),
            None => Err(MemoryError::UnexpectedResponse {
                operation: "process restart",
                message: "ICM restart was cancelled unexpectedly".into(),
            }),
        }
    }

    /// Stops only a child owned by this supervisor after repeated readiness failures.
    pub async fn stop_unready_owned(&self) -> Result<bool> {
        let _lifecycle = self.lifecycle.lock().await;
        if !matches!(&*self.process.lock().await, ManagedProcess::Owned { .. })
            || self.client.readiness().await.is_ok()
        {
            return Ok(false);
        }
        self.stop_locked().await?;
        Ok(true)
    }

    pub async fn status(&self) -> ServiceStatus {
        let mut process = self.process.lock().await;
        match &mut *process {
            ManagedProcess::Stopped => ServiceStatus::Stopped,
            ManagedProcess::Attached { .. } => match self.client.readiness().await {
                Ok(health) => ServiceStatus::Attached { health },
                Err(error) => ServiceStatus::Unready {
                    pid: None,
                    reason: error.to_string(),
                },
            },
            ManagedProcess::Owned { child, pid, .. } => match child.try_wait() {
                Ok(Some(exit)) => {
                    let code = exit.code();
                    release_owned(&mut process, &self.layout);
                    ServiceStatus::Exited { code }
                }
                Err(error) => ServiceStatus::Unready {
                    pid: Some(*pid),
                    reason: error.to_string(),
                },
                Ok(None) => match self.client.readiness().await {
                    Ok(health) => ServiceStatus::Running { pid: *pid, health },
                    Err(error) => ServiceStatus::Unready {
                        pid: Some(*pid),
                        reason: error.to_string(),
                    },
                },
            },
        }
    }

    async fn acquire_lock(&self, cancelled: Option<&AtomicBool>) -> Result<LockAcquisition> {
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.layout.lock_file)
            .map_err(|source| MemoryError::Io {
                operation: "open ICM supervisor lock",
                path: self.layout.lock_file.clone(),
                source,
            })?;
        match lock.try_lock_exclusive() {
            Ok(()) => Ok(LockAcquisition::Owned(lock)),
            Err(source) if source.kind() == ErrorKind::WouldBlock => {
                if self.config.transport == IcmTransport::StdioMcp {
                    return Err(MemoryError::SupervisorLockHeld {
                        lock_path: self.layout.lock_file.clone(),
                    });
                }
                if let Some(state) = RuntimeState::load(&self.layout)? {
                    if state.endpoint == self.config.bind_addr
                        && state.matches_executable(&self.config)?
                        && state
                            .process
                            .as_ref()
                            .is_some_and(|identity| identity.is_current().unwrap_or(false))
                    {
                        match self.wait_external_ready(cancelled).await {
                            ExternalReady::Ready(health) => {
                                return Ok(LockAcquisition::Attached(health));
                            }
                            ExternalReady::Cancelled => return Ok(LockAcquisition::Cancelled),
                            ExternalReady::TimedOut => {}
                        }
                    }
                }
                Err(MemoryError::SupervisorLockHeld {
                    lock_path: self.layout.lock_file.clone(),
                })
            }
            Err(source) => Err(MemoryError::Io {
                operation: "lock ICM supervisor",
                path: self.layout.lock_file.clone(),
                source,
            }),
        }
    }

    async fn wait_external_ready(&self, cancelled: Option<&AtomicBool>) -> ExternalReady {
        let deadline = Instant::now() + self.config.startup_timeout;
        loop {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return ExternalReady::Cancelled;
            }
            if let Ok(health) = self.client.readiness().await {
                return ExternalReady::Ready(health);
            }
            if Instant::now() >= deadline {
                return ExternalReady::TimedOut;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn spawn(&self, token: &str) -> Result<Child> {
        let log = self.layout.open_log()?;
        let stderr = log.try_clone().map_err(|source| MemoryError::Io {
            operation: "clone ICM log handle",
            path: self.layout.log_file.clone(),
            source,
        })?;
        let mut command = Command::new(&self.config.executable);
        command
            .arg("--db")
            .arg(&self.layout.database)
            .stderr(Stdio::from(stderr))
            // 0.8.1: the patched ICM exits on its own once this supervisor's process is gone, so
            // a SIGKILLed or crashed daemon can no longer leave an orphaned memory server behind.
            .env("ICM_EXIT_WITH_PARENT_PID", std::process::id().to_string())
            .kill_on_drop(true);
        if !self.config.embeddings {
            command.arg("--no-embeddings");
        }
        match self.config.transport {
            IcmTransport::StdioMcp => {
                command
                    .arg("serve")
                    .arg("--compact")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped());
            }
            IcmTransport::Http => {
                command
                    .arg("serve")
                    .arg("--http")
                    .arg(self.config.bind_addr.to_string())
                    .arg("--token")
                    .arg(token)
                    .stdin(Stdio::null())
                    .stdout(Stdio::from(log));
            }
        }
        command
            .spawn()
            .map_err(|source| MemoryError::ProcessSpawn { source })
    }

    async fn wait_ready(
        &self,
        child: &mut Child,
        cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ServiceHealth>> {
        if self.config.transport == IcmTransport::StdioMcp {
            return mcp::attach(
                self.client.mcp(),
                child,
                self.config.startup_timeout,
                self.config.embeddings,
            )
            .await
            .map(Some);
        }
        let deadline = Instant::now() + self.config.startup_timeout;
        loop {
            if let Some(status) = child.try_wait().map_err(process_control)? {
                return Err(MemoryError::ProcessExited { status });
            }
            if let Ok(health) = self.client.readiness().await {
                return Ok(Some(health));
            }
            // Прерываем ожидание готовности при отмене, чтобы выключение демона не зависало до startup_timeout.
            if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Ok(None);
            }
            if Instant::now() >= deadline {
                return Err(MemoryError::StartupTimeout {
                    endpoint: self.client.endpoint().to_owned(),
                    timeout: self.config.startup_timeout,
                });
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

enum ExternalReady {
    Ready(ServiceHealth),
    Cancelled,
    TimedOut,
}

impl Drop for IcmSupervisor {
    fn drop(&mut self) {
        if let Ok(mut process) = self.process.try_lock() {
            if let ManagedProcess::Owned {
                child,
                lock,
                pid: _,
            } = &mut *process
            {
                let _ = child.start_kill();
                // Пытаемся сразу собрать статус завершившегося процесса, чтобы не оставлять зомби.
                let _ = child.try_wait();
                // Keep the durable identity until a later owner proves the child exited.
                let _ = fs2::FileExt::unlock(lock);
            }
            if let ManagedProcess::Attached { lock: Some(lock) } = &*process {
                let _ = fs2::FileExt::unlock(lock);
            }
            *process = ManagedProcess::Stopped;
        }
    }
}

fn release_owned(process: &mut ManagedProcess, layout: &IcmLayout) {
    if let ManagedProcess::Owned { lock, .. } = process {
        let _ = fs2::FileExt::unlock(lock);
    }
    RuntimeState::remove(layout);
    let _ = fs::remove_file(&layout.pid_file);
    *process = ManagedProcess::Stopped;
}

fn process_control(source: std::io::Error) -> MemoryError {
    MemoryError::ProcessControl { source }
}

#[cfg(unix)]
async fn terminate_child(child: &mut Child, timeout: Duration) -> Result<()> {
    use nix::sys::signal::{Signal, kill};
    use nix::unistd::Pid;

    if let Some(id) = child.id() {
        if let Err(error) = kill(Pid::from_raw(id as i32), Signal::SIGTERM) {
            tracing::debug!(%error, "SIGTERM failed; process may already be gone");
        }
    }
    match tokio::time::timeout(timeout, child.wait()).await {
        Ok(result) => result.map(|_| ()).map_err(process_control),
        Err(_) => {
            child.kill().await.map_err(process_control)?;
            child.wait().await.map(|_| ()).map_err(process_control)
        }
    }
}

#[cfg(not(unix))]
async fn terminate_child(child: &mut Child, _timeout: Duration) -> Result<()> {
    child.kill().await.map_err(process_control)?;
    child.wait().await.map(|_| ()).map_err(process_control)
}
