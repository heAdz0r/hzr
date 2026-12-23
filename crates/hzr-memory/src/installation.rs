use std::fs::File;
use std::io::Read;
use std::process::{Output, Stdio};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// Предел чтения вывода пробы версии бинарника ICM.
const VERSION_PROBE_STREAM_LIMIT: u64 = 64 * 1024;
/// Таймаут сбора дочернего процесса после отмены или ошибки пробы.
const VERSION_PROBE_REAP_TIMEOUT: Duration = Duration::from_secs(5);

use crate::config::IcmConfig;
use crate::error::{MemoryError, Result};
use crate::release::{ICM_VERSION, IcmInstallation};

pub async fn verify_installation(config: &IcmConfig) -> Result<IcmInstallation> {
    config.validate()?;
    let mut command = Command::new(&config.executable);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command
        .spawn()
        .map_err(|source| MemoryError::BinaryUnavailable {
            executable: config.executable.clone(),
            source,
        })?;
    // Явно собираем дочерний процесс при таймауте, чтобы исключить зомби-процессы.
    let probe = async {
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let read_stdout = async {
            let mut buffer = Vec::new();
            if let Some(pipe) = stdout_pipe {
                pipe.take(VERSION_PROBE_STREAM_LIMIT)
                    .read_to_end(&mut buffer)
                    .await?;
            }
            Ok::<Vec<u8>, std::io::Error>(buffer)
        };
        let read_stderr = async {
            let mut buffer = Vec::new();
            if let Some(pipe) = stderr_pipe {
                pipe.take(VERSION_PROBE_STREAM_LIMIT)
                    .read_to_end(&mut buffer)
                    .await?;
            }
            Ok::<Vec<u8>, std::io::Error>(buffer)
        };
        let (stdout, stderr) = tokio::try_join!(read_stdout, read_stderr)?;
        let status = child.wait().await?;
        Ok::<Output, std::io::Error>(Output {
            status,
            stdout,
            stderr,
        })
    };
    let output = match tokio::time::timeout(config.cli_timeout, probe).await {
        Ok(Ok(output)) => output,
        Ok(Err(source)) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(VERSION_PROBE_REAP_TIMEOUT, child.wait()).await;
            return Err(MemoryError::BinaryUnavailable {
                executable: config.executable.clone(),
                source,
            });
        }
        Err(_) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(VERSION_PROBE_REAP_TIMEOUT, child.wait()).await;
            return Err(MemoryError::VersionProbeTimeout {
                timeout: config.cli_timeout,
            });
        }
    };
    if !output.status.success() {
        return Err(MemoryError::VersionProbeFailed {
            status: output.status,
            stderr: bounded_text(&output.stderr, 8 * 1024),
        });
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut fields = text.split_whitespace();
    let (Some("icm"), Some(version), None) = (fields.next(), fields.next(), fields.next()) else {
        return Err(MemoryError::InvalidVersionOutput {
            output: text.trim().to_owned(),
        });
    };
    let version = version.to_owned();
    if version != ICM_VERSION {
        return Err(MemoryError::VersionMismatch {
            expected: ICM_VERSION,
            actual: version,
        });
    }

    let sha256 = match &config.expected_executable_sha256 {
        Some(expected) => {
            if !config.executable_is_explicit_path() {
                return Err(MemoryError::InvalidConfig(
                    "checksum verification requires an explicit executable path".into(),
                ));
            }
            let path = config.executable.clone();
            let actual = tokio::task::spawn_blocking(move || sha256_file(&path))
                .await
                .map_err(|error| MemoryError::ChecksumTask(error.to_string()))??;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(MemoryError::ChecksumMismatch {
                    expected: expected.to_ascii_lowercase(),
                    actual,
                });
            }
            Some(actual)
        }
        None => None,
    };

    Ok(IcmInstallation {
        executable: config.executable.clone(),
        version,
        sha256,
    })
}

pub(crate) fn sha256_file(path: &std::path::Path) -> Result<String> {
    let mut file = File::open(path).map_err(|source| MemoryError::Io {
        operation: "open ICM executable for checksum verification",
        path: path.to_path_buf(),
        source,
    })?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|source| MemoryError::Io {
            operation: "read ICM executable for checksum verification",
            path: path.to_path_buf(),
            source,
        })?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub(crate) fn bounded_text(bytes: &[u8], limit: usize) -> String {
    String::from_utf8_lossy(bytes).chars().take(limit).collect()
}
