use std::ffi::OsString;
use std::path::Path;
use std::process::{ExitStatus, Output, Stdio};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::time::timeout;

use crate::error::{IndexError, Result};

const DIAGNOSTIC_LIMIT: usize = 16 * 1024;

pub(crate) async fn output(
    program: &Path,
    args: &[OsString],
    cwd: &Path,
    deadline: Duration,
    operation: &'static str,
) -> Result<Output> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = command
        .spawn()
        .map_err(|source| IndexError::CommandUnavailable {
            operation,
            program: program.to_path_buf(),
            source,
        })?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let wait_future = async {
        let stdout_fut = async {
            let mut buffer = Vec::new();
            if let Some(mut reader) = stdout_pipe.take() {
                reader.read_to_end(&mut buffer).await?;
            }
            Ok::<Vec<u8>, std::io::Error>(buffer)
        };
        let stderr_fut = async {
            let mut buffer = Vec::new();
            if let Some(mut reader) = stderr_pipe.take() {
                reader.read_to_end(&mut buffer).await?;
            }
            Ok::<Vec<u8>, std::io::Error>(buffer)
        };
        let (status, stdout, stderr) = tokio::try_join!(child.wait(), stdout_fut, stderr_fut)?;
        Ok::<Output, std::io::Error>(Output {
            status,
            stdout,
            stderr,
        })
    };

    match timeout(deadline, wait_future).await {
        Ok(result) => result.map_err(|source| IndexError::Io {
            operation,
            path: program.to_path_buf(),
            source,
        }),
        Err(_) => {
            // Принудительно завершаем и собираем дочерний процесс, чтобы исключить зомби.
            let _ = child.kill().await;
            Err(IndexError::DeadlineExceeded {
                operation,
                duration: deadline,
            })
        }
    }
}

pub(crate) fn require_success(output: Output, operation: &'static str) -> Result<Vec<u8>> {
    if output.status.success() {
        return Ok(output.stdout);
    }

    Err(command_failed(operation, output.status, &output.stderr))
}

pub(crate) fn command_failed(
    operation: &'static str,
    status: ExitStatus,
    stderr: &[u8],
) -> IndexError {
    IndexError::CommandFailed {
        operation,
        code: status.code(),
        stderr: diagnostic(stderr),
    }
}

pub(crate) fn diagnostic(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(DIAGNOSTIC_LIMIT);
    String::from_utf8_lossy(&bytes[start..]).trim().to_owned()
}
