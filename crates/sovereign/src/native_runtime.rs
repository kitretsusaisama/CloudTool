// P5: NativeRuntime adapter — bridges sovereign-core's SystemdNativePort
// trait with the sovereign-systemd native module (unit lifecycle, port
// allocator, binary extraction). Used by webhook dispatch and the CLI
// when deploy_mode == Native.

use async_trait::async_trait;
use sovereign_core::domain::AppRuntimeConfig;
use sovereign_core::error::AppError;
use sovereign_core::ports::{NativeUnitSpec, ServiceState, SystemdNativePort};
use tracing::{debug, instrument};

/// Systemd-native runtime adapter. Implements `SystemdNativePort` by
/// delegating to `sovereign_systemd::native::*`.
pub struct NativeRuntime;

impl NativeRuntime {
    pub fn new() -> Self {
        Self
    }
}

impl Default for NativeRuntime {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl SystemdNativePort for NativeRuntime {
    #[instrument(skip(self, spec), fields(app = %spec.name))]
    async fn install_unit(&self, spec: &NativeUnitSpec) -> Result<(), AppError> {
        // Resolve env vars
        let env: Vec<(String, String)> = spec.env.clone();

        // Substitute {port} in exec_start template
        let exec_start = spec.exec_start.replace("{port}", &spec.port.to_string());

        sovereign_systemd::native::install_native_unit(
            &spec.name,
            &exec_start,
            spec.port,
            &spec.user,
            &env,
            spec.isolation.as_ref(),
        )
        .await
    }

    #[instrument(skip(self))]
    async fn remove_unit(&self, app_name: &str) -> Result<(), AppError> {
        sovereign_systemd::native::remove_native_unit(app_name).await
    }

    #[instrument(skip(self))]
    async fn restart_unit(&self, app_name: &str) -> Result<(), AppError> {
        sovereign_systemd::native::restart_native_unit(app_name).await
    }

    #[instrument(skip(self))]
    async fn is_active(&self, app_name: &str) -> Result<bool, AppError> {
        sovereign_systemd::native::is_native_active(app_name).await
    }

    #[instrument(skip(self))]
    async fn describe_service(&self, app_name: &str) -> Result<ServiceState, AppError> {
        sovereign_systemd::native::describe_native_unit(app_name).await
    }

    #[instrument(skip(self))]
    async fn allocate_port(&self) -> Result<u16, AppError> {
        sovereign_systemd::native::allocate_port().await
    }

    #[instrument(skip(self))]
    async fn release_port(&self, port: u16) -> Result<(), AppError> {
        sovereign_systemd::native::release_port(port).await
    }

    #[instrument(skip(self))]
    async fn journal(
        &self,
        app_name: &str,
        opts: &sovereign_core::ports::LogOptions,
    ) -> Result<sovereign_core::ports::LogStream, AppError> {
        use futures::StreamExt;
        use tokio_util::codec::{FramedRead, LinesCodec};

        // app_name is passed as one argv element, never interpreted by a shell.
        let unit_name = format!("sovereign-{app_name}");
        let tail_count = opts.tail.clamp(1, 10_000);
        let mut cmd = tokio::process::Command::new("journalctl");
        cmd.arg("-u")
            .arg(&unit_name)
            .arg("-o")
            .arg("json")
            .arg("--no-pager")
            .arg("-n")
            .arg(tail_count.to_string());

        if opts.follow {
            cmd.arg("-f");
        }
        if let Some(since) = opts.since {
            if since < 0 {
                return Err(AppError::validation("log since must be a non-negative Unix timestamp"));
            }
            cmd.arg("--since").arg(format!("@{since}"));
        }

        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::null());
        // The child handle is moved into the returned stream below. Dropping
        // the stream closes the pipe and kills journalctl; returning from this
        // method must NOT drop the child before the consumer reads it.
        cmd.kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| AppError::Upstream(format!("failed to spawn journalctl: {e}")))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::Upstream("failed to capture journalctl stdout".to_string()))?;

        const MAX_JOURNAL_LINE_BYTES: usize = 64 * 1024;
        let reader = FramedRead::new(stdout, LinesCodec::new_with_max_length(MAX_JOURNAL_LINE_BYTES));
        let stream = futures::stream::try_unfold((child, reader), |(mut child, mut reader)| async move {
            match reader.next().await {
                Some(Ok(line_str)) => {
                    let line = parse_journal_line(&line_str)?;
                    Ok(Some((line, (child, reader))))
                }
                Some(Err(error)) => Err(AppError::Upstream(format!("journalctl read error: {error}"))),
                None => {
                    let status = child.wait().await.map_err(|error| {
                        AppError::Upstream(format!("wait for journalctl failed: {error}"))
                    })?;
                    if status.success() {
                        Ok(None)
                    } else {
                        Err(AppError::Upstream(format!("journalctl exited with status {status}")))
                    }
                }
            }
        });

        Ok(Box::pin(stream))
    }

}


fn parse_journal_line(line: &str) -> Result<sovereign_core::ports::LogLine, AppError> {
    let value: serde_json::Value = serde_json::from_str(line)
        .map_err(|error| AppError::Upstream(format!("journalctl emitted invalid JSON: {error}")))?;

    let timestamp = value
        .get("__REALTIME_TIMESTAMP")
        .and_then(|item| item.as_str().and_then(|raw| raw.parse::<i64>().ok()).or_else(|| item.as_i64()))
        .map(|micros| micros / 1_000_000);

    let priority = value
        .get("PRIORITY")
        .and_then(|item| item.as_i64().or_else(|| item.as_str().and_then(|raw| raw.parse::<i64>().ok())));
    let stream = if priority.is_some_and(|priority| priority <= 3) {
        sovereign_core::ports::Stream::Stderr
    } else {
        sovereign_core::ports::Stream::Stdout
    };

    let message = match value.get("MESSAGE") {
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Array(bytes)) => {
            let bytes: Vec<u8> = bytes
                .iter()
                .filter_map(|byte| byte.as_u64().filter(|value| *value <= u8::MAX as u64).map(|value| value as u8))
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        }
        Some(other) => other.to_string(),
        None => String::new(),
    };

    Ok(sovereign_core::ports::LogLine {
        ts: timestamp,
        stream,
        line: message,
    })
}

#[cfg(test)]
mod journal_tests {
    use super::parse_journal_line;
    use sovereign_core::ports::Stream;

    #[test]
    fn journal_json_message_and_timestamp_are_decoded() {
        let line = parse_journal_line(r#"{"__REALTIME_TIMESTAMP":"1730000000123456","PRIORITY":"3","MESSAGE":"boom"}"#).unwrap();
        assert_eq!(line.ts, Some(1_730_000_000));
        assert_eq!(line.stream, Stream::Stderr);
        assert_eq!(line.line, "boom");
    }

    #[test]
    fn journal_byte_array_messages_are_lossy_utf8() {
        let line = parse_journal_line(r#"{"MESSAGE":[104,105],"PRIORITY":6}"#).unwrap();
        assert_eq!(line.line, "hi");
        assert_eq!(line.stream, Stream::Stdout);
    }
}

/// High-level native deploy: extracts binary from a .sov archive,
/// allocates a port, installs the systemd unit, and returns the
/// port the app is listening on.
///
/// This is the entry point used by `dispatch_native` in the webhook
/// handler and by `sovereign deploy --mode native`.
#[instrument(skip_all, fields(app_name, archive_path = %archive_path.display()))]
pub async fn native_deploy(
    app_name: &str,
    archive_path: &std::path::Path,
    binary_path: &str,
    exec_start_template: &str,
    env: &[(String, String)],
    health_path: &str,
    isolation: Option<AppRuntimeConfig>,
) -> Result<NativeDeployResult, AppError> {
    let runtime = NativeRuntime::new();

    // 1. Ensure app directories exist
    sovereign_systemd::native::ensure_app_dirs(app_name).await?;

    // 2. Extract binary from .sov archive
    let bin_path =
        sovereign_systemd::native::extract_binary(app_name, archive_path, binary_path).await?;
    let bin_path_str = bin_path.to_string_lossy().to_string();

    // 3. Allocate port
    let port = runtime.allocate_port().await?;
    debug!(port, "allocated port for native deploy");

    // 4. Create systemd user name
    let user = format!("sovereign-{app_name}");

    // 5. Build NativeUnitSpec
    let spec = NativeUnitSpec {
        name: app_name.to_string(),
        bin_path: bin_path_str.clone(),
        exec_start: exec_start_template.to_string(),
        port,
        env: env.to_vec(),
        health_path: health_path.to_string(),
        user: user.clone(),
        data_dir: sovereign_systemd::native::app_data_dir(app_name)
            .to_string_lossy()
            .to_string(),
        isolation,
    };

    // 6. Install + start the systemd unit
    runtime.install_unit(&spec).await?;

    debug!(app = app_name, port, "native deploy complete");

    Ok(NativeDeployResult {
        port,
        bin_path: bin_path_str,
        user,
    })
}

/// Result of a successful native deploy.
#[derive(Debug, Clone)]
pub struct NativeDeployResult {
    pub port: u16,
    pub bin_path: String,
    pub user: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_runtime_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<NativeRuntime>();
    }

    #[test]
    fn native_deploy_result_fields() {
        let r = NativeDeployResult {
            port: 49152,
            bin_path: "/opt/sovereign/apps/myapp/bin/myapp".to_string(),
            user: "sovereign-myapp".to_string(),
        };
        assert_eq!(r.port, 49152);
        assert!(r.bin_path.contains("myapp"));
    }
}
