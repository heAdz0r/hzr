use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use directories::BaseDirs;
use serde::Serialize;

use crate::adoption::atomic_write_with_mode;
use crate::cli::ServiceCommand;

const LABEL: &str = "dev.headz0r.hzr.hzrd";
/// Интервал опроса `launchctl print` после `bootout` до полного завершения старого процесса.
const BOOTOUT_POLL_INTERVAL: Duration = Duration::from_millis(75);
/// Максимальное число опросов после `bootout` (~10 секунд суммарно).
const BOOTOUT_MAX_POLLS: usize = 134;
/// Задержки повторов `launchctl bootstrap` при временной ошибке I/O (exit 5).
const BOOTSTRAP_RETRY_BACKOFF_MS: [u64; 5] = [150, 300, 500, 800, 1200];
/// Права доступа для файлов описаний LaunchAgent и пользовательского unit systemd.
const SERVICE_DEFINITION_MODE: u32 = 0o644;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceManager {
    Launchd,
    SystemdUser,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ServiceReport {
    pub manager: ServiceManager,
    pub action: String,
    pub definition: PathBuf,
    pub binary: PathBuf,
    pub active: bool,
    pub changed: bool,
}

pub fn execute(action: ServiceCommand) -> Result<ServiceReport> {
    let base = BaseDirs::new().context("cannot determine the user home directory")?;
    let home = base.home_dir();
    let binary = service_binary()?;
    if cfg!(target_os = "macos") {
        launchd(action, home, &binary)
    } else if cfg!(target_os = "linux") {
        systemd(action, home, &binary)
    } else {
        bail!("production daemon service is supported only on macOS and Linux")
    }
}

/// Ensure the production daemon (and therefore the bundled visualizer) is running.
/// Source/debug binaries return `None`; they must use `hzr daemon serve` and must never
/// write a production user-service definition implicitly.
pub fn ensure_running_if_installed() -> Result<Option<ServiceReport>> {
    let executable = std::env::current_exe().context("cannot resolve the HZR executable")?;
    let physical = executable.canonicalize().unwrap_or(executable);
    if !is_versioned_install(&physical) {
        return Ok(None);
    }
    let status = execute(ServiceCommand::Status)?;
    let base = BaseDirs::new().context("cannot determine the user home directory")?;
    let binary = service_binary()?;
    if service_needs_reinstall(base.home_dir(), &binary, &status.definition)? {
        return execute(ServiceCommand::Install).map(Some);
    }
    if status.active {
        return Ok(Some(status));
    }
    let action = if status.definition.is_file() {
        ServiceCommand::Start
    } else {
        ServiceCommand::Install
    };
    execute(action).map(Some)
}

/// Возвращает путь к локальной копии бинарника демона (`service/hzrd`) на macOS,
/// если текущий запуск относится к версионированной установке HZR.
pub fn owned_runtime_binary_path() -> Result<Option<PathBuf>> {
    if !cfg!(target_os = "macos") {
        return Ok(None);
    }
    let executable = std::env::current_exe().context("cannot resolve the HZR executable")?;
    let physical = executable.canonicalize().unwrap_or(executable);
    if !is_versioned_install(&physical) && std::env::var_os("HZR_SERVICE_BINARY").is_none() {
        return Ok(None);
    }
    let Ok(binary) = service_binary() else {
        return Ok(None);
    };
    match launchd_runtime_binary(&binary) {
        Ok(runtime) => Ok(Some(runtime)),
        Err(_) => Ok(None),
    }
}

/// Проверяет расхождение файла сервиса (на macOS и Linux) и копии `service/hzrd` на macOS.
fn service_needs_reinstall(home: &Path, binary: &Path, definition_path: &Path) -> Result<bool> {
    let expected = if cfg!(target_os = "macos") {
        launchd_definition(home, binary)?
    } else if cfg!(target_os = "linux") {
        systemd_definition(home, binary)
    } else {
        return Ok(false);
    };
    if definition_has_drifted(definition_path, expected.as_bytes()) {
        return Ok(true);
    }
    if definition_mode_differs(definition_path, SERVICE_DEFINITION_MODE) {
        return Ok(true);
    }
    if cfg!(target_os = "macos") {
        let runtime_binary = launchd_runtime_binary(binary)?;
        let expected_bin = std::fs::read(binary).ok();
        let installed_bin = std::fs::read(&runtime_binary).ok();
        if expected_bin.is_some() && installed_bin != expected_bin {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Сравнивает содержимое файла сервиса на диске с ожидаемым шаблоном.
fn definition_has_drifted(definition_path: &Path, expected: &[u8]) -> bool {
    std::fs::read(definition_path).ok().as_deref() != Some(expected)
}

#[cfg(unix)]
fn definition_mode_differs(definition_path: &Path, expected_mode: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::symlink_metadata(definition_path)
        .ok()
        .is_some_and(|meta| {
            meta.is_file() && (meta.permissions().mode() & 0o777) != (expected_mode & 0o777)
        })
}

#[cfg(not(unix))]
fn definition_mode_differs(_definition_path: &Path, _expected_mode: u32) -> bool {
    false
}

pub fn owned_definition_path() -> Result<Option<PathBuf>> {
    let base = BaseDirs::new().context("cannot determine the user home directory")?;
    let home = base.home_dir();
    if cfg!(target_os = "macos") {
        Ok(Some(
            home.join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist")),
        ))
    } else if cfg!(target_os = "linux") {
        Ok(Some(
            home.join(".config/systemd/user")
                .join(format!("{LABEL}.service")),
        ))
    } else {
        Ok(None)
    }
}

pub fn uninstall_owned(dry_run: bool, confirmed: bool) -> Result<Option<ServiceReport>> {
    let base = BaseDirs::new().context("cannot determine the user home directory")?;
    let home = base.home_dir();
    let (manager, definition) = if cfg!(target_os = "macos") {
        (
            ServiceManager::Launchd,
            home.join("Library/LaunchAgents")
                .join(format!("{LABEL}.plist")),
        )
    } else if cfg!(target_os = "linux") {
        (
            ServiceManager::SystemdUser,
            home.join(".config/systemd/user")
                .join(format!("{LABEL}.service")),
        )
    } else {
        bail!("production daemon service is supported only on macOS and Linux")
    };
    crate::adoption::validate_lifecycle_target(&definition)?;
    let existing = match std::fs::read(&definition) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("cannot read service definition"),
    };
    let binary = service_binary()?;
    let rendered = match manager {
        ServiceManager::Launchd => launchd_definition(home, &binary)?,
        ServiceManager::SystemdUser => systemd_definition(home, &binary),
    };
    if existing != rendered.as_bytes() {
        bail!(
            "refusing to remove foreign service definition: {}",
            definition.display()
        );
    }
    if dry_run {
        return Ok(Some(ServiceReport {
            manager,
            action: "uninstall".to_owned(),
            definition,
            binary,
            active: false,
            changed: true,
        }));
    }
    if !confirmed {
        bail!("service removal requires confirmed uninstallation");
    }
    match manager {
        ServiceManager::Launchd => {
            let command = manager_command("HZR_LAUNCHCTL", "launchctl");
            let domain = format!("gui/{}", user_id()?);
            let service = format!("{domain}/{LABEL}");
            if run_status(&command, ["print", &service]).success() {
                run(&command, ["bootout", &service])?;
            }
        }
        ServiceManager::SystemdUser => {
            let command = manager_command("HZR_SYSTEMCTL", "systemctl");
            let _ = run_status(&command, ["--user", "stop", LABEL]);
            let _ = run_status(&command, ["--user", "disable", LABEL]);
        }
    }
    std::fs::remove_file(&definition)
        .with_context(|| format!("remove owned service definition {}", definition.display()))?;
    if manager == ServiceManager::SystemdUser {
        let command = manager_command("HZR_SYSTEMCTL", "systemctl");
        run(&command, ["--user", "daemon-reload"])?;
    }
    Ok(Some(ServiceReport {
        manager,
        action: "uninstall".to_owned(),
        definition,
        binary,
        active: false,
        changed: true,
    }))
}

fn service_binary() -> Result<PathBuf> {
    if let Some(binary) = std::env::var_os("HZR_SERVICE_BINARY") {
        return validate_service_binary(PathBuf::from(binary));
    }
    let current = std::env::current_exe().context("cannot resolve the HZR executable")?;
    let physical = current.canonicalize().unwrap_or(current);
    stable_service_binary(&physical).and_then(validate_service_binary)
}

fn validate_service_binary(binary: PathBuf) -> Result<PathBuf> {
    if !binary.is_file() {
        bail!("production daemon binary is missing: {}", binary.display());
    }
    let rendered = binary.to_string_lossy();
    if rendered.contains("/target/debug/") || rendered.contains("/target/release/") {
        bail!(
            "refusing production service binary in a build directory: {}",
            binary.display()
        );
    }
    Ok(binary)
}

fn stable_service_binary(executable: &Path) -> Result<PathBuf> {
    let bin = executable
        .parent()
        .context("HZR executable has no bin directory")?;
    let release = bin
        .parent()
        .context("HZR executable has no release directory")?;
    if release.file_name().and_then(|name| name.to_str()) == Some("current") {
        let install_root = release
            .parent()
            .context("HZR current link has no installation root")?;
        return Ok(install_root.join("current/bin/hzrd"));
    }
    let versions = release
        .parent()
        .context("HZR executable has no versions directory")?;
    if versions.file_name().and_then(|name| name.to_str()) != Some("versions") {
        bail!(
            "{} is not inside a versioned HZR bundle; install a release archive first",
            executable.display()
        );
    }
    let install_root = versions
        .parent()
        .context("HZR versions directory has no installation root")?;
    Ok(install_root.join("current/bin/hzrd"))
}

fn is_versioned_install(executable: &Path) -> bool {
    let Some(release) = executable.parent().and_then(Path::parent) else {
        return false;
    };
    release.file_name().is_some_and(|name| name == "current")
        || release
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "versions")
}

fn launchd(action: ServiceCommand, home: &Path, binary: &Path) -> Result<ServiceReport> {
    let domain = format!("gui/{}", user_id()?);
    let manager = manager_command("HZR_LAUNCHCTL", "launchctl");
    let mut runner = SystemRunner;
    launchd_with_runner(action, home, binary, &domain, &manager, &mut runner)
}

/// Внутренняя реализация управления LaunchAgent с инъекцией исполнителя команд для тестов.
fn launchd_with_runner(
    action: ServiceCommand,
    home: &Path,
    binary: &Path,
    domain: &str,
    manager: &str,
    runner: &mut impl CommandRunner,
) -> Result<ServiceReport> {
    let runtime_binary = launchd_runtime_binary(binary)?;
    let definition = home
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"));
    let rendered = launchd_definition(home, binary)?;
    let service = format!("{domain}/{LABEL}");

    match action {
        ServiceCommand::Install => {
            crate::adoption::validate_lifecycle_target(&definition)?;
            let content_changed = definition_has_drifted(&definition, rendered.as_bytes());
            let loaded = runner.status(manager, &["print", &service]).success();
            let needs_rebootstrap = content_changed || !loaded;

            // Перезагрузка в launchd: выгружаем существующую службу и дожидаемся полного
            // завершения старого `hzrd` ДО перезаписи plist и `service/hzrd`, чтобы избежать
            // ошибки `launchctl bootstrap` exit 5 (I/O error) из-за гонки освобождения задания.
            if needs_rebootstrap && loaded {
                let _ = runner.status(manager, &["bootout", &service]);
                wait_for_launchd_unload(runner, manager, &service);
            }

            let binary_changed = install_runtime_binary(binary, &runtime_binary)?;
            let changed = install_definition(
                action,
                &definition,
                rendered.as_bytes(),
                Some(SERVICE_DEFINITION_MODE),
            )?;
            std::fs::create_dir_all(home.join("Library/Logs/HZR"))
                .context("failed to create HZR launchd log directory")?;

            if needs_rebootstrap {
                bootstrap_with_retry(runner, manager, domain, &service, path_str(&definition)?)?;
            }
            runner_run(runner, manager, &["kickstart", "-k", &service])?;

            let active = runner.status(manager, &["print", &service]).success();
            Ok(ServiceReport {
                manager: ServiceManager::Launchd,
                action: action_name(action).to_owned(),
                definition,
                binary: runtime_binary,
                active,
                changed: changed || binary_changed,
            })
        }
        ServiceCommand::Start | ServiceCommand::Restart => {
            let binary_changed = install_runtime_binary(binary, &runtime_binary)?;
            let changed = install_definition(
                action,
                &definition,
                rendered.as_bytes(),
                Some(SERVICE_DEFINITION_MODE),
            )?;
            if !runner.status(manager, &["print", &service]).success() {
                bootstrap_with_retry(runner, manager, domain, &service, path_str(&definition)?)?;
            }
            if action == ServiceCommand::Restart {
                runner_run(runner, manager, &["kickstart", "-k", &service])?;
            } else {
                runner_run(runner, manager, &["kickstart", &service])?;
            }
            let active = runner.status(manager, &["print", &service]).success();
            Ok(ServiceReport {
                manager: ServiceManager::Launchd,
                action: action_name(action).to_owned(),
                definition,
                binary: runtime_binary,
                active,
                changed: changed || binary_changed,
            })
        }
        ServiceCommand::Stop => {
            let changed = install_definition(
                action,
                &definition,
                rendered.as_bytes(),
                Some(SERVICE_DEFINITION_MODE),
            )?;
            if runner.status(manager, &["print", &service]).success() {
                runner_run(runner, manager, &["bootout", &service])?;
                wait_for_launchd_unload(runner, manager, &service);
            }
            let active = runner.status(manager, &["print", &service]).success();
            Ok(ServiceReport {
                manager: ServiceManager::Launchd,
                action: action_name(action).to_owned(),
                definition,
                binary: runtime_binary,
                active,
                changed,
            })
        }
        ServiceCommand::Status => {
            let changed = install_definition(
                action,
                &definition,
                rendered.as_bytes(),
                Some(SERVICE_DEFINITION_MODE),
            )?;
            let active = runner.status(manager, &["print", &service]).success();
            Ok(ServiceReport {
                manager: ServiceManager::Launchd,
                action: action_name(action).to_owned(),
                definition,
                binary: runtime_binary,
                active,
                changed,
            })
        }
    }
}

/// Ожидает, пока `launchctl print <service>` начнёт возвращать ненулевой код после `bootout`.
fn wait_for_launchd_unload(runner: &mut impl CommandRunner, manager: &str, service: &str) {
    for _ in 0..BOOTOUT_MAX_POLLS {
        if !runner.status(manager, &["print", service]).success() {
            return;
        }
        runner.sleep(BOOTOUT_POLL_INTERVAL);
    }
}

/// Определяет временную ошибку `launchctl bootstrap` (exit 5 / Input/output error).
fn is_transient_bootstrap_failure(result: &CommandResult) -> bool {
    if result.status.code() == Some(5) {
        return true;
    }
    let lower = result.stderr.to_ascii_lowercase();
    lower.contains("input/output error")
        || lower.contains("bootstrap failed: 5")
        || lower.contains("service already loaded")
}

/// Выполняет `launchctl bootstrap` с ограниченными повторами при временной ошибке exit 5,
/// проверяя `launchctl print` между попытками.
fn bootstrap_with_retry(
    runner: &mut impl CommandRunner,
    manager: &str,
    domain: &str,
    service: &str,
    definition: &str,
) -> Result<()> {
    let mut last_error: Option<anyhow::Error> = None;
    for attempt in 0..=BOOTSTRAP_RETRY_BACKOFF_MS.len() {
        let result = runner.output(manager, &["bootstrap", domain, definition])?;
        if result.status.success() {
            return Ok(());
        }
        let error = anyhow::anyhow!(
            "{} exited with {}: {}",
            manager,
            result.status,
            result.stderr.trim()
        );
        if !is_transient_bootstrap_failure(&result) {
            return Err(error);
        }
        if runner.status(manager, &["print", service]).success() {
            return Ok(());
        }
        last_error = Some(error);
        if let Some(&delay_ms) = BOOTSTRAP_RETRY_BACKOFF_MS.get(attempt) {
            runner.sleep(Duration::from_millis(delay_ms));
            if runner.status(manager, &["print", service]).success() {
                return Ok(());
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("launchctl bootstrap failed")))
}

fn launchd_runtime_binary(bundle_binary: &Path) -> Result<PathBuf> {
    if !bundle_binary.ends_with("current/bin/hzrd") {
        bail!("macOS service binary must use current/bin/hzrd inside an HZR installation");
    }
    let root = bundle_binary
        .ancestors()
        .nth(3)
        .context("macOS service binary has no installation root")?;
    Ok(root.join("service/hzrd"))
}

fn install_runtime_binary(source: &Path, target: &Path) -> Result<bool> {
    use std::io::Write;

    crate::adoption::validate_lifecycle_target(target)?;
    let bytes = std::fs::read(source)
        .with_context(|| format!("read bundled daemon {}", source.display()))?;
    match std::fs::read(target) {
        Ok(existing) if existing == bytes => return Ok(false),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("read installed service daemon"),
    }
    // A symlink through `current` still has a different physical path on every upgrade.
    // TCC keys command-line clients by that path, so keep a real executable here.
    let parent = target.parent().context("service daemon has no directory")?;
    std::fs::create_dir_all(parent)?;
    crate::adoption::validate_lifecycle_target(target)?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.write_all(&bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o755))?;
    }
    temporary.as_file().sync_all()?;
    temporary.persist(target).map_err(|error| error.error)?;
    #[cfg(unix)]
    std::fs::File::open(parent)?.sync_all()?;
    Ok(true)
}

fn systemd(action: ServiceCommand, home: &Path, binary: &Path) -> Result<ServiceReport> {
    let manager = manager_command("HZR_SYSTEMCTL", "systemctl");
    let mut runner = SystemRunner;
    systemd_with_runner(action, home, binary, &manager, &mut runner)
}

/// Внутренняя реализация управления пользовательским unit systemd с инъекцией исполнителя команд.
fn systemd_with_runner(
    action: ServiceCommand,
    home: &Path,
    binary: &Path,
    manager: &str,
    runner: &mut impl CommandRunner,
) -> Result<ServiceReport> {
    let definition = home
        .join(".config/systemd/user")
        .join(format!("{LABEL}.service"));
    let rendered = systemd_definition(home, binary);
    let changed = install_definition(
        action,
        &definition,
        rendered.as_bytes(),
        Some(SERVICE_DEFINITION_MODE),
    )?;

    match action {
        ServiceCommand::Install => {
            // Перезагружаем конфигурацию, включаем автозапуск и явно перезапускаем unit,
            // чтобы при обновлении уже активный `hzrd` перешёл на новый бинарник.
            runner_run(runner, manager, &["--user", "daemon-reload"])?;
            runner_run(runner, manager, &["--user", "enable", LABEL])?;
            runner_run(runner, manager, &["--user", "restart", LABEL])?;
        }
        ServiceCommand::Start => runner_run(runner, manager, &["--user", "start", LABEL])?,
        ServiceCommand::Stop => runner_run(runner, manager, &["--user", "stop", LABEL])?,
        ServiceCommand::Restart => runner_run(runner, manager, &["--user", "restart", LABEL])?,
        ServiceCommand::Status => {}
    }
    let active = runner
        .status(manager, &["--user", "is-active", "--quiet", LABEL])
        .success();
    Ok(ServiceReport {
        manager: ServiceManager::SystemdUser,
        action: action_name(action).to_owned(),
        definition,
        binary: binary.to_path_buf(),
        active,
        changed,
    })
}

fn install_definition(
    action: ServiceCommand,
    path: &Path,
    rendered: &[u8],
    explicit_mode: Option<u32>,
) -> Result<bool> {
    crate::adoption::validate_lifecycle_target(path)?;
    if action != ServiceCommand::Install {
        if action != ServiceCommand::Status && !path.is_file() {
            bail!(
                "service definition is missing: {}; run install first",
                path.display()
            );
        }
        return Ok(false);
    }
    let content_changed = definition_has_drifted(path, rendered);
    let mode_changed = explicit_mode.is_some_and(|mode| definition_mode_differs(path, mode));
    let changed = content_changed || mode_changed;
    if changed {
        atomic_write_with_mode(path, rendered, explicit_mode)?;
    }
    Ok(changed)
}

/// Результат выполнения системной команды сервис-менеджера.
struct CommandResult {
    status: ExitStatus,
    stderr: String,
}

/// Абстракция запуска `launchctl`/`systemctl` и задержек для детерминированного тестирования.
trait CommandRunner {
    fn output(&mut self, program: &str, args: &[&str]) -> Result<CommandResult>;
    fn status(&mut self, program: &str, args: &[&str]) -> ExitStatus;
    fn sleep(&mut self, duration: Duration);
}

struct SystemRunner;

impl CommandRunner for SystemRunner {
    fn output(&mut self, program: &str, args: &[&str]) -> Result<CommandResult> {
        let output = Command::new(program)
            .args(args)
            .output()
            .with_context(|| format!("failed to run {}", Path::new(program).display()))?;
        Ok(CommandResult {
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    fn status(&mut self, program: &str, args: &[&str]) -> ExitStatus {
        run_status(program, args)
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

fn runner_run(runner: &mut impl CommandRunner, program: &str, args: &[&str]) -> Result<()> {
    let result = runner.output(program, args)?;
    if !result.status.success() {
        bail!(
            "{} exited with {}: {}",
            Path::new(program).display(),
            result.status,
            result.stderr.trim()
        );
    }
    Ok(())
}

fn manager_command(variable: &str, default: &str) -> String {
    std::env::var(variable).unwrap_or_else(|_| default.to_owned())
}

fn run<I, S>(program: impl AsRef<std::ffi::OsStr>, arguments: I) -> Result<()>
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let program = program.as_ref();
    let output = Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("failed to run {}", Path::new(program).display()))?;
    if !output.status.success() {
        bail!(
            "{} exited with {}: {}",
            Path::new(program).display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn run_status<I, S>(program: impl AsRef<std::ffi::OsStr>, arguments: I) -> ExitStatus
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    Command::new(program)
        .args(arguments)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap_or_else(|_| failure_status())
}

#[cfg(unix)]
fn failure_status() -> ExitStatus {
    use std::os::unix::process::ExitStatusExt;

    ExitStatus::from_raw(1 << 8)
}

fn action_name(action: ServiceCommand) -> &'static str {
    match action {
        ServiceCommand::Install => "install",
        ServiceCommand::Start => "start",
        ServiceCommand::Stop => "stop",
        ServiceCommand::Restart => "restart",
        ServiceCommand::Status => "status",
    }
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("path is not UTF-8: {}", path.display()))
}

fn xml(value: &Path) -> String {
    value
        .to_string_lossy()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn systemd_escape(value: &Path) -> String {
    value
        .to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn launchd_definition(home: &Path, binary: &Path) -> Result<String> {
    let log = home.join("Library/Logs/HZR/hzrd.log");
    let runtime_binary = launchd_runtime_binary(binary)?;
    let root = binary
        .parent()
        .and_then(Path::parent)
        .context("bundle root")?;
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
         \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\
         <key>Label</key><string>{LABEL}</string>\n\
         <key>ProgramArguments</key><array><string>{}</string></array>\n\
         <key>EnvironmentVariables</key><dict><key>HOME</key><string>{}</string>\n\
         <key>HZR_ENGINES_DIR</key><string>{}</string>\n\
         <key>HZR_VISUALIZER_DIR</key><string>{}</string></dict>\n\
         <key>RunAtLoad</key><true/>\n<key>KeepAlive</key><true/>\n\
         <key>StandardOutPath</key><string>{}</string>\n\
         <key>StandardErrorPath</key><string>{}</string>\n\
         </dict>\n</plist>\n",
        xml(&runtime_binary),
        xml(home),
        xml(&root.join("engines")),
        xml(&root.join("share/hzr/visualizer")),
        xml(&log),
        xml(&log)
    ))
}

fn systemd_definition(home: &Path, binary: &Path) -> String {
    format!(
        "[Unit]\nDescription=HZR zero-redundancy daemon\n\
         After=network.target\n\n[Service]\nType=simple\n\
         ExecStart=\"{}\"\nEnvironment=\"HOME={}\"\n\
         Restart=on-failure\nRestartSec=1\n\n[Install]\nWantedBy=default.target\n",
        systemd_escape(binary),
        systemd_escape(home)
    )
}

fn user_id() -> Result<u32> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .context("failed to resolve the launchd user id")?;
    if !output.status.success() {
        bail!("`id -u` exited with {}", output.status);
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .context("`id -u` returned a non-numeric user id")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use tempfile::tempdir;

    use super::{
        install_runtime_binary, is_versioned_install, launchd_definition, launchd_runtime_binary,
        stable_service_binary, systemd_definition,
    };

    #[cfg(unix)]
    #[test]
    fn macos_daemon_keeps_a_physical_path_across_bundle_upgrades() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

        let directory = tempdir().expect("temporary installation");
        let root = directory.path().canonicalize().expect("canonical root");
        let source = root.join("current/bin/hzrd");
        let runtime = launchd_runtime_binary(&source).expect("runtime path");
        assert_eq!(runtime, root.join("service/hzrd"));
        for (version, bytes) in [("v1", b"first".as_slice()), ("v2", b"second".as_slice())] {
            let release = root.join("versions").join(version);
            fs::create_dir_all(release.join("bin")).expect("release directory");
            fs::write(release.join("bin/hzrd"), bytes).expect("release binary");
            if root.join("current").exists() {
                fs::remove_file(root.join("current")).expect("remove current link");
            }
            symlink(release, root.join("current")).expect("current link");
            assert!(install_runtime_binary(&source, &runtime).expect("install daemon"));
            assert_eq!(runtime.canonicalize().expect("physical path"), runtime);
            assert_eq!(fs::read(&runtime).expect("installed bytes"), bytes);
            assert_eq!(
                fs::metadata(&runtime).expect("mode").permissions().mode() & 0o777,
                0o755
            );
            let inode = fs::metadata(&runtime).expect("inode").ino();
            assert!(!install_runtime_binary(&source, &runtime).expect("idempotent install"));
            assert_eq!(
                fs::metadata(&runtime).expect("unchanged inode").ino(),
                inode
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn macos_daemon_rejects_symlink_targets_and_parents() {
        use std::os::unix::fs::symlink;

        let directory = tempdir().expect("temporary installation");
        let root = directory.path().canonicalize().expect("canonical root");
        let source = root.join("source");
        let foreign = root.join("foreign");
        fs::write(&source, b"new").expect("source");
        fs::write(&foreign, b"preserve").expect("foreign");
        let target = root.join("hzrd");
        symlink(&foreign, &target).expect("target symlink");
        assert!(install_runtime_binary(&source, &target).is_err());
        assert_eq!(fs::read(&foreign).expect("foreign bytes"), b"preserve");
        let parent = root.join("service");
        symlink(&root, &parent).expect("parent symlink");
        assert!(install_runtime_binary(&source, &parent.join("hzrd")).is_err());
        assert!(launchd_runtime_binary(Path::new("/tmp/hzrd")).is_err());
    }

    #[test]
    fn test_service_definitions_use_stable_current_binary() {
        let directory = tempdir().expect("temporary directory");
        let root = directory.path();
        let executable = root.join("versions/v0.4.6-test/bin/hzr");
        fs::create_dir_all(executable.parent().expect("bin parent")).expect("bin directory");
        let stable = stable_service_binary(&executable).expect("stable path");

        assert_eq!(stable, root.join("current/bin/hzrd"));
        assert!(!stable.to_string_lossy().contains("/versions/"));
        let definition = launchd_definition(root, &stable).expect("launchd definition");
        assert!(definition.contains("service/hzrd"));
        assert!(definition.contains("current/engines"));
        assert!(definition.contains("current/share/hzr/visualizer"));
        assert!(!definition.contains("current/bin/hzrd"));
        assert!(systemd_definition(root, &stable).contains("current/bin/hzrd"));

        let through_current = root.join("current/bin/hzr");
        fs::create_dir_all(through_current.parent().expect("current bin parent"))
            .expect("current bin directory");
        assert_eq!(
            stable_service_binary(&through_current).expect("current path"),
            root.join("current/bin/hzrd")
        );
    }

    #[test]
    fn test_only_versioned_bundle_layout_is_a_production_install() {
        assert!(is_versioned_install(Path::new(
            "/opt/hzr/versions/v0.4.6-test/bin/hzr"
        )));
        assert!(is_versioned_install(Path::new("/opt/hzr/current/bin/hzr")));
        assert!(!is_versioned_install(Path::new(
            "/workspace/target/debug/hzr"
        )));
    }

    #[test]
    fn test_service_definitions_escape_paths() {
        let home = std::path::Path::new("/tmp/a & b");
        let binary = std::path::Path::new("/tmp/a & b/current/bin/hzrd");

        assert!(
            launchd_definition(home, binary)
                .expect("launchd definition")
                .contains("a &amp; b")
        );
        assert!(systemd_definition(home, binary).contains("a & b/current/bin/hzrd"));
    }

    #[cfg(unix)]
    #[test]
    fn test_public_binary_symlink_resolves_back_to_stable_service() {
        let directory = tempdir().expect("temporary directory");
        let root = directory.path();
        let release_bin = root.join("versions/v0.4.6-test/bin");
        fs::create_dir_all(&release_bin).expect("release bin");
        fs::write(release_bin.join("hzr"), b"hzr").expect("HZR binary");
        fs::write(release_bin.join("hzrd"), b"hzrd").expect("daemon binary");
        std::os::unix::fs::symlink(root.join("versions/v0.4.6-test"), root.join("current"))
            .expect("current link");
        let public = root.join("bin/hzr");
        fs::create_dir_all(public.parent().expect("public bin")).expect("public directory");
        std::os::unix::fs::symlink(root.join("current/bin/hzr"), &public).expect("public link");
        let physical = public.canonicalize().expect("physical executable");
        let canonical_root = root.canonicalize().expect("canonical install root");

        assert_eq!(
            stable_service_binary(&physical).expect("stable service"),
            canonical_root.join("current/bin/hzrd")
        );
    }

    #[cfg(unix)]
    struct FakeRunner {
        calls: Vec<(String, Vec<String>)>,
        sleeps: Vec<std::time::Duration>,
        status_queue: std::collections::VecDeque<i32>,
        output_queue: std::collections::VecDeque<(i32, String)>,
        plist_snapshot_at_bootout: Option<Vec<u8>>,
        plist_watch_path: Option<std::path::PathBuf>,
    }

    #[cfg(unix)]
    impl FakeRunner {
        fn new<'a>(
            statuses: impl IntoIterator<Item = i32>,
            outputs: impl IntoIterator<Item = (i32, &'a str)>,
        ) -> Self {
            Self {
                calls: Vec::new(),
                sleeps: Vec::new(),
                status_queue: statuses.into_iter().collect(),
                output_queue: outputs
                    .into_iter()
                    .map(|(code, stderr)| (code, stderr.to_owned()))
                    .collect(),
                plist_snapshot_at_bootout: None,
                plist_watch_path: None,
            }
        }

        fn exit_status(code: i32) -> std::process::ExitStatus {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw((code & 0xff) << 8)
        }
    }

    #[cfg(unix)]
    impl super::CommandRunner for FakeRunner {
        fn output(&mut self, program: &str, args: &[&str]) -> anyhow::Result<super::CommandResult> {
            self.calls.push((
                program.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            ));
            let (code, stderr) = self
                .output_queue
                .pop_front()
                .unwrap_or_else(|| (0, String::new()));
            Ok(super::CommandResult {
                status: Self::exit_status(code),
                stderr,
            })
        }

        fn status(&mut self, program: &str, args: &[&str]) -> std::process::ExitStatus {
            if args.first() == Some(&"bootout") {
                if let Some(path) = self.plist_watch_path.as_deref() {
                    self.plist_snapshot_at_bootout = fs::read(path).ok();
                }
            }
            self.calls.push((
                program.to_owned(),
                args.iter().map(|s| (*s).to_owned()).collect(),
            ));
            let code = self.status_queue.pop_front().unwrap_or(0);
            Self::exit_status(code)
        }

        fn sleep(&mut self, duration: std::time::Duration) {
            self.sleeps.push(duration);
        }
    }

    #[cfg(unix)]
    #[test]
    fn launchd_install_boots_out_before_plist_write_polls_unload_sets_0644_and_retries_exit_5() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().expect("temporary installation");
        let root = directory.path().canonicalize().expect("canonical root");
        let home = root.join("home");
        let release_bin = root.join("versions/v0.13.1/bin");
        fs::create_dir_all(&release_bin).expect("release bin");
        fs::write(release_bin.join("hzrd"), b"new-hzrd-binary").expect("new binary");
        std::os::unix::fs::symlink(root.join("versions/v0.13.1"), root.join("current"))
            .expect("current symlink");
        let binary = root.join("current/bin/hzrd");

        // Создаём устаревший plist с правами 0600 (как в 0.13.0), чтобы проверить
        // порядок bootout -> ожидание -> перезапись plist 0644 -> bootstrap retry.
        let plist_path = home
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", super::LABEL));
        fs::create_dir_all(plist_path.parent().expect("LaunchAgents")).expect("LaunchAgents dir");
        fs::write(&plist_path, b"old-plist-content").expect("old plist");
        fs::set_permissions(&plist_path, fs::Permissions::from_mode(0o600)).expect("0600 mode");

        // Очередь status():
        // 1) print (loaded = true) -> 0
        // 2) bootout -> 0
        // 3) print poll #1 (ещё выгружается) -> 0
        // 4) print poll #2 (выгружен) -> 113
        // 5) print между 1-й ошибкой bootstrap (exit 5) -> 113
        // 6) print после backoff 150ms -> 113
        // 7) финальный print (active = true) -> 0
        let mut runner = FakeRunner::new(
            [0, 0, 0, 113, 113, 113, 0],
            [
                (5, "Bootstrap failed: 5: Input/output error"),
                (0, ""),
                (0, ""),
            ],
        );
        runner.plist_watch_path = Some(plist_path.clone());

        let report = super::launchd_with_runner(
            crate::cli::ServiceCommand::Install,
            &home,
            &binary,
            "gui/501",
            "launchctl",
            &mut runner,
        )
        .expect("launchd install must succeed after transient exit 5");

        assert!(report.active);
        assert!(report.changed);
        // `bootout` должен вызываться до перезаписи plist.
        assert_eq!(
            runner.plist_snapshot_at_bootout.as_deref(),
            Some(b"old-plist-content".as_slice())
        );
        // Новый plist должен иметь права 0644.
        assert_eq!(
            fs::metadata(&plist_path)
                .expect("plist metadata")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        // Должны быть паузы: 75ms на опрос выгрузки + 150ms на повтор bootstrap.
        assert_eq!(
            runner.sleeps,
            vec![
                super::BOOTOUT_POLL_INTERVAL,
                std::time::Duration::from_millis(150),
            ]
        );
        let verbs: Vec<&str> = runner
            .calls
            .iter()
            .filter_map(|(_, args)| args.first().map(String::as_str))
            .collect();
        assert_eq!(
            verbs,
            vec![
                "print",
                "bootout",
                "print",
                "print",
                "bootstrap",
                "print",
                "print",
                "bootstrap",
                "kickstart",
                "print",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn launchd_bootstrap_fails_immediately_on_non_transient_error() {
        let directory = tempdir().expect("temporary installation");
        let root = directory.path().canonicalize().expect("canonical root");
        let home = root.join("home");
        let release_bin = root.join("versions/v0.13.1/bin");
        fs::create_dir_all(&release_bin).expect("release bin");
        fs::write(release_bin.join("hzrd"), b"hzrd").expect("binary");
        std::os::unix::fs::symlink(root.join("versions/v0.13.1"), root.join("current"))
            .expect("current symlink");
        let binary = root.join("current/bin/hzrd");

        // print -> 113 (не загружен); bootstrap -> exit 2 (не временная ошибка).
        let mut runner = FakeRunner::new([113], [(2, "Bootstrap failed: 2: No such file")]);
        let error = super::launchd_with_runner(
            crate::cli::ServiceCommand::Install,
            &home,
            &binary,
            "gui/501",
            "launchctl",
            &mut runner,
        )
        .expect_err("non-transient bootstrap failure must not retry");
        assert!(error.to_string().contains("No such file"), "{error}");
        assert!(
            runner.sleeps.is_empty(),
            "non-transient error must not sleep"
        );
    }

    #[cfg(unix)]
    #[test]
    fn systemd_install_runs_daemon_reload_enable_and_restart_and_detects_drift() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempdir().expect("temporary installation");
        let root = directory.path().canonicalize().expect("canonical root");
        let home = root.join("home");
        let binary = root.join("current/bin/hzrd");

        let mut runner = FakeRunner::new([0], [(0, ""), (0, ""), (0, "")]);
        let report = super::systemd_with_runner(
            crate::cli::ServiceCommand::Install,
            &home,
            &binary,
            "systemctl",
            &mut runner,
        )
        .expect("systemd install");

        assert!(report.active);
        assert!(report.changed);
        assert_eq!(
            fs::metadata(&report.definition)
                .expect("unit metadata")
                .permissions()
                .mode()
                & 0o777,
            0o644
        );
        let calls: Vec<Vec<String>> = runner.calls.into_iter().map(|(_, args)| args).collect();
        assert_eq!(
            calls,
            vec![
                vec!["--user".to_owned(), "daemon-reload".to_owned()],
                vec![
                    "--user".to_owned(),
                    "enable".to_owned(),
                    super::LABEL.to_owned()
                ],
                vec![
                    "--user".to_owned(),
                    "restart".to_owned(),
                    super::LABEL.to_owned()
                ],
                vec![
                    "--user".to_owned(),
                    "is-active".to_owned(),
                    "--quiet".to_owned(),
                    super::LABEL.to_owned()
                ],
            ]
        );
        // Проверяем обнаружение расхождения unit-файла.
        let expected = systemd_definition(&home, &binary);
        assert!(!super::definition_has_drifted(
            &report.definition,
            expected.as_bytes()
        ));
        fs::write(&report.definition, b"[Unit]\nDescription=stale\n").expect("stale unit");
        assert!(super::definition_has_drifted(
            &report.definition,
            expected.as_bytes()
        ));
    }
}
