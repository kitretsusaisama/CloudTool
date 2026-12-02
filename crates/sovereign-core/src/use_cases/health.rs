// The health-check use case (F7).
//
// Three questions, three answers. They were one function, which is how
// "the app declares no health endpoint", "the container is not
// listening yet", "the process crashed" and "the process is up and
// returning 500s" all arrived at the caller as the same boolean — and
// only two of those four should roll a deployment back.
//
//   * [`startup_probe`]  — *did it start?* Bounded by a wall-clock
//     budget. Used by the deploy flow to decide the `Healthy`
//     transition.
//   * [`readiness`]      — *is it serving?* One bounded probe. Used by
//     the auto-rollback prober's failure counter.
//   * [`liveness`]       — *is it up?* Classifies what the runtime
//     itself observed; no HTTP is involved.
//
// Two probe primitives sit underneath: TCP (port reachable) and HTTP
// (GET the path, 2xx).
//
// The use case is intentionally a free function (not on AppState) so
// unit tests can call it without spinning up storage or a runtime.

use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, ToSocketAddrs};

use crate::ports::{HealthResult, RuntimePort, ServiceState};

/// The answer to one health question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The probe got its yes.
    Passed,
    /// The probe got its no. This is the only outcome that counts
    /// toward the auto-rollback threshold.
    Failed { reason: String },
    /// The question could not be asked of this app — typically because
    /// it declares no health endpoint. **Not a failure**: a missing
    /// line in `app.yaml` is a configuration gap, and treating it as a
    /// fault would evict a healthy, serving app for it.
    Skipped { reason: String },
}

impl ProbeOutcome {
    /// `true` only for a genuine fault. An unknown answer is not one.
    pub fn is_failure(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    pub fn passed(&self) -> bool {
        matches!(self, Self::Passed)
    }

    /// Why the probe failed or was skipped.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Passed => None,
            Self::Failed { reason } | Self::Skipped { reason } => Some(reason),
        }
    }
}

/// A probe's answer, plus what it cost to ask.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub outcome: ProbeOutcome,
    /// Wall clock spent asking. Zero for a probe that never ran.
    pub latency_ms: u64,
}

impl Probe {
    /// The shape the deployment payload, the audit log and the health
    /// gauge persist. A skipped probe reports `ok: true` with its reason
    /// recorded: nothing was observed to be wrong.
    pub fn as_health_result(&self) -> HealthResult {
        HealthResult {
            ok: !self.outcome.is_failure(),
            latency_ms: self.latency_ms,
            error: self.outcome.reason().map(str::to_string),
        }
    }
}

/// A health path is absent when it is `None` *or* empty — the app table
/// stores an empty string for "not declared", and both mean the same
/// thing to a probe.
fn declared_path(path: Option<&str>) -> Option<&str> {
    path.filter(|p| !p.is_empty())
}

/// *Did it start?*
///
/// Keeps probing until the service answers or the total wall-clock
/// `budget` runs out, rather than giving up after a fixed retry count. A
/// slow image that needs 20s to bind its port is starting, not broken;
/// the budget is what `DEFAULT_HEALTH_TIMEOUT` was declared for and has
/// never actually enforced.
pub async fn startup_probe(
    host: &str,
    port: u16,
    health_path: Option<&str>,
    per_attempt: Duration,
    budget: Duration,
) -> Probe {
    let Some(path) = declared_path(health_path) else {
        return Probe {
            outcome: ProbeOutcome::Skipped {
                reason: "the app declares no health path".to_string(),
            },
            latency_ms: 0,
        };
    };
    let result = probe_http_until(host, port, path, per_attempt, budget).await;
    Probe {
        outcome: if result.ok {
            ProbeOutcome::Passed
        } else {
            ProbeOutcome::Failed {
                reason: result.error.unwrap_or_else(|| format!("health budget exhausted after {budget:?}")),
            }
        },
        latency_ms: result.latency_ms,
    }
}

/// *Is it serving?*
///
/// One bounded readiness probe through the runtime, retried only as
/// hard as the runtime itself retries. `target` is whatever the
/// runtime identifies a service by (a container name, a unit name).
pub async fn readiness(
    runtime: &dyn RuntimePort,
    target: &str,
    port: u16,
    health_path: Option<&str>,
    timeout: Duration,
) -> Probe {
    let Some(path) = declared_path(health_path) else {
        return Probe {
            outcome: ProbeOutcome::Skipped {
                reason: "the app declares no health path".to_string(),
            },
            latency_ms: 0,
        };
    };
    let start = Instant::now();
    match runtime.healthcheck(target, port, path, timeout).await {
        Ok(r) => Probe {
            outcome: if r.ok {
                ProbeOutcome::Passed
            } else {
                ProbeOutcome::Failed {
                    reason: r.error.unwrap_or_else(|| "no response".to_string()),
                }
            },
            latency_ms: start.elapsed().as_millis() as u64,
        },
        Err(e) => Probe {
            // The runtime could not be asked at all. For readiness that
            // is a fault the prober must count: an unreachable runtime
            // has never served traffic.
            outcome: ProbeOutcome::Failed {
                reason: format!("runtime could not probe {target}: {e}"),
            },
            latency_ms: start.elapsed().as_millis() as u64,
        },
    }
}

/// *Is it up?*
///
/// Pure: classifies what the runtime reported about the process, with no
/// network involved. `None` means the runtime cannot inspect its own
/// services, which is an unknown rather than a death sentence — a probe
/// is still worth running, but nothing may be concluded from the silence.
pub fn liveness(described: Option<&ServiceState>) -> Probe {
    match described {
        None => Probe {
            outcome: ProbeOutcome::Skipped {
                reason: "the runtime cannot describe its services".to_string(),
            },
            latency_ms: 0,
        },
        Some(svc) if svc.running => Probe {
            outcome: ProbeOutcome::Passed,
            latency_ms: 0,
        },
        Some(svc) => Probe {
            outcome: ProbeOutcome::Failed {
                reason: if svc.restart_count > 0 {
                    format!("service is not running ({} restarts)", svc.restart_count)
                } else {
                    "service is not running".to_string()
                },
            },
            latency_ms: 0,
        },
    }
}

/// Default per-attempt timeout for the TCP probe.
pub const TCP_TIMEOUT: Duration = Duration::from_secs(1);

/// Default per-attempt timeout for the HTTP probe.
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// Number of retries before reporting failure. The total wall-clock
/// budget is `timeout * retries` at worst.
pub const RETRIES: u32 = 3;

/// Probe a TCP port. `host:port` is resolved via the OS resolver.
/// Returns `HealthResult` with `ok=true` iff at least one connect
/// succeeded within the retry budget.
pub async fn probe_tcp<A: ToSocketAddrs + Clone>(addr: A, per_attempt: Duration) -> HealthResult {
    let start = Instant::now();
    let mut last_err = String::from("unreachable");
    for attempt in 0..RETRIES {
        match tokio::time::timeout(per_attempt, TcpStream::connect(addr.clone())).await {
            Ok(Ok(_stream)) => {
                return HealthResult {
                    ok: true,
                    latency_ms: start.elapsed().as_millis() as u64,
                    error: None,
                };
            }
            Ok(Err(e)) => last_err = format!("connect: {e}"),
            Err(_) => last_err = format!("timeout after {per_attempt:?}"),
        }
        // Exponential backoff: 0, 100ms, 400ms.
        if attempt + 1 < RETRIES {
            let backoff = Duration::from_millis(100 * 4u64.pow(attempt));
            tokio::time::sleep(backoff).await;
        }
    }
    HealthResult {
        ok: false,
        latency_ms: start.elapsed().as_millis() as u64,
        error: Some(last_err),
    }
}


/// Poll until the deadline. First 2 s: one attempt every 100 ms.
/// After that: one attempt every 500 ms. Returns on the first 2xx,
/// or with the last error when the budget is exhausted.
pub async fn probe_http_until(
    host: &str,
    port: u16,
    path: &str,
    per_attempt: Duration,
    budget: Duration,
) -> HealthResult {
    let start = Instant::now();
    let mut last_error = None;
    let deadline = start + budget;

    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let attempt_timeout = per_attempt.min(remaining);
        if attempt_timeout.is_zero() {
            break;
        }
        let attempt_start = Instant::now();
        match tokio::time::timeout(attempt_timeout, http_get(host, port, path)).await {
            Ok(Ok(status)) if (200..300).contains(&status) => {
                return HealthResult {
                    ok: true,
                    latency_ms: start.elapsed().as_millis() as u64,
                    error: None,
                };
            }
            Ok(Ok(status)) => last_error = Some(format!("http {status}")),
            Ok(Err(e)) => last_error = Some(format!("http: {e}")),
            Err(_) => last_error = Some(format!("timeout after {attempt_timeout:?}")),
        }

        let elapsed = start.elapsed();
        let interval = if elapsed < Duration::from_secs(2) {
            Duration::from_millis(100)
        } else {
            Duration::from_millis(500)
        };
        let spent = attempt_start.elapsed();
        let delay = interval.saturating_sub(spent);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        tokio::time::sleep(delay.min(remaining)).await;
    }

    HealthResult {
        ok: false,
        latency_ms: start.elapsed().as_millis() as u64,
        error: last_error.or_else(|| Some(format!("health budget exhausted after {budget:?}"))),
    }
}

/// Probe an HTTP endpoint. `host` is the bare hostname (no scheme).
/// Issues a `GET path`; success = 2xx.
pub async fn probe_http(host: &str, port: u16, path: &str, per_attempt: Duration) -> HealthResult {
    let start = Instant::now();
    let mut last_err = String::from("no response");
    for attempt in 0..RETRIES {
        match tokio::time::timeout(per_attempt, http_get(host, port, path)).await {
            Ok(Ok(status)) if (200..300).contains(&status) => {
                return HealthResult {
                    ok: true,
                    latency_ms: start.elapsed().as_millis() as u64,
                    error: None,
                };
            }
            Ok(Ok(status)) => last_err = format!("http {status}"),
            Ok(Err(e)) => last_err = format!("http: {e}"),
            Err(_) => last_err = format!("timeout after {per_attempt:?}"),
        }
        if attempt + 1 < RETRIES {
            let backoff = Duration::from_millis(100 * 4u64.pow(attempt));
            tokio::time::sleep(backoff).await;
        }
    }
    HealthResult {
        ok: false,
        latency_ms: start.elapsed().as_millis() as u64,
        error: Some(last_err),
    }
}


/// Minimal hand-rolled HTTP/1.1 GET — avoids pulling `reqwest` into
/// sovereign-core. The doctor and the deploy probe only need status;
/// no body is read.
async fn http_get(host: &str, port: u16, path: &str) -> std::io::Result<u16> {
    let addr = (host, port);
    let mut stream = TcpStream::connect(addr).await?;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nUser-Agent: sovereign/0.1\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await?;
    let mut buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 512];
    loop {
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 8192 {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let status_line = text.lines().next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;

    /// Start a one-shot listener that accepts one connection and
    /// immediately closes. Returns the bound address.
    async fn listening_then_close() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let _ = s.shutdown().await;
            }
        });
        addr
    }

    #[tokio::test]
    async fn tcp_probe_succeeds_when_port_open() {
        let addr = listening_then_close().await;
        // Use a small timeout so the test is fast even when retries
        // are exhausted.
        let r = probe_tcp(addr, Duration::from_millis(200)).await;
        assert!(r.ok, "expected ok, got error {:?}", r.error);
        assert!(r.latency_ms < 1000);
    }

    #[tokio::test]
    async fn tcp_probe_fails_when_port_closed() {
        // Bind + immediately drop the listener to get a port nothing
        // is listening on.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let r = probe_tcp(addr, Duration::from_millis(100)).await;
        assert!(!r.ok);
        assert!(r.error.is_some());
    }

    #[tokio::test]
    async fn http_probe_succeeds_on_2xx() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = s.shutdown().await;
            }
        });
        let r = probe_http(
            &addr.ip().to_string(),
            addr.port(),
            "/",
            Duration::from_millis(500),
        )
        .await;
        assert!(r.ok, "expected ok, got error {:?}", r.error);
    }

    // --- the three predicates (doc 07 phase 07.1) --------------------

    /// A runtime double that reports whatever the test asked and counts
    /// how often it was asked.
    struct StubRuntime {
        reply: std::sync::Mutex<Option<String>>,
        calls: std::sync::atomic::AtomicU32,
    }

    impl StubRuntime {
        /// Answers every probe with `ok: true`.
        fn serving() -> Self {
            Self {
                reply: std::sync::Mutex::new(None),
                calls: std::sync::atomic::AtomicU32::new(0),
            }
        }
        /// Fails to answer at all, as a runtime whose daemon is gone.
        fn unreachable() -> Self {
            Self {
                reply: std::sync::Mutex::new(Some("no daemon".into())),
                calls: std::sync::atomic::AtomicU32::new(0),
            }
        }
        fn calls(&self) -> u32 {
            self.calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl crate::ports::RuntimePort for StubRuntime {
        async fn pull_image(&self, image: &str) -> Result<String, crate::error::AppError> {
            Ok(image.to_owned())
        }
        async fn create_container(
            &self,
            _: crate::ports::ContainerSpec,
        ) -> Result<String, crate::error::AppError> {
            Ok("stub".into())
        }
        async fn start_container(&self, _: &str) -> Result<(), crate::error::AppError> {
            Ok(())
        }
        async fn stop_container(&self, _: &str, _: Duration) -> Result<(), crate::error::AppError> {
            Ok(())
        }
        async fn remove_container(&self, _: &str) -> Result<(), crate::error::AppError> {
            Ok(())
        }
        async fn healthcheck(
            &self,
            _: &str,
            _: u16,
            _: &str,
            _: Duration,
        ) -> Result<HealthResult, crate::error::AppError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match self.reply.lock().unwrap().as_deref() {
                Some(_) => Err(crate::error::AppError::Upstream("gone".into())),
                None => Ok(HealthResult {
                    ok: true,
                    latency_ms: 1,
                    error: None,
                }),
            }
        }
        async fn describe_service(&self, _: &str) -> Result<ServiceState, crate::error::AppError> {
            Ok(ServiceState {
                running: true,
                ..Default::default()
            })
        }
        async fn container_host_port(
            &self,
            _: &str,
            port: u16,
        ) -> Result<u16, crate::error::AppError> {
            Ok(port)
        }
    }

    async fn reserve_then_bind_after(delay: Duration, status: &'static [u8]) -> (String, u16) {
        let reservation = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = reservation.local_addr().unwrap();
        drop(reservation);
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let listener = tokio::net::TcpListener::bind(address).await.unwrap();
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(status).await;
                let _ = socket.shutdown().await;
            }
        });
        (address.ip().to_string(), address.port())
    }

    #[tokio::test]
    async fn probe_honours_slow_startup_budget_at_twelve_hundred_milliseconds() {
        let (host, port) = reserve_then_bind_after(
            Duration::from_millis(1_200),
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ).await;
        let started = Instant::now();
        let result = probe_http_until(
            &host,
            port,
            "/health",
            Duration::from_millis(150),
            Duration::from_secs(5),
        ).await;
        let elapsed = started.elapsed();
        assert!(result.ok, "slow starter must pass: {:?}", result.error);
        assert!(elapsed >= Duration::from_millis(1_200));
        assert!(elapsed < Duration::from_millis(1_500), "probe schedule drifted: {elapsed:?}");
    }

    #[tokio::test]
    async fn probe_detects_a_fifty_millisecond_starter_within_one_hundred_fifty_ms() {
        let (host, port) = reserve_then_bind_after(
            Duration::from_millis(50),
            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ).await;
        let started = Instant::now();
        let result = probe_http_until(
            &host,
            port,
            "/health",
            Duration::from_millis(50),
            Duration::from_secs(2),
        ).await;
        assert!(result.ok, "fast starter must pass: {:?}", result.error);
        assert!(started.elapsed() <= Duration::from_millis(150), "probe was too slow: {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn probe_preserves_the_last_http_error_when_budget_expires() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0_u8; 1024];
                let _ = socket.read(&mut request).await;
                let _ = socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
                let _ = socket.shutdown().await;
            }
        });
        let result = probe_http_until(
            &address.ip().to_string(),
            address.port(),
            "/health",
            Duration::from_millis(100),
            Duration::from_millis(350),
        ).await;
        assert!(!result.ok);
        assert_eq!(result.error.as_deref(), Some("http 503"));
    }

    #[tokio::test]
    async fn startup_probe_passes_when_the_service_answers_late() {
        // The case the old single bounded probe got wrong: a service that
        // needs a moment to answer is *starting*, not broken, and must
        // not fail the deploy for being slow to bind.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            while let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = s.shutdown().await;
            }
        });
        let p = startup_probe(
            &addr.ip().to_string(),
            addr.port(),
            Some("/"),
            Duration::from_millis(150),
            Duration::from_secs(5),
        )
        .await;
        assert!(
            p.outcome.passed(),
            "expected a late yes to pass, got {:?}",
            p.outcome
        );
    }

    #[tokio::test]
    async fn startup_probe_gives_up_at_the_budget_and_says_so() {
        // Nothing is listening. The reason must name the budget: a deploy
        // that failed and a deploy that was never checked are different
        // facts for whoever reads the deployment row.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let p = startup_probe(
            &addr.ip().to_string(),
            addr.port(),
            Some("/"),
            Duration::from_millis(100),
            Duration::from_millis(1),
        )
        .await;
        assert!(p.outcome.is_failure());
        let reason = p.outcome.reason().unwrap();
        assert!(
            reason.contains("gave up after"),
            "the failure must name its budget, got {reason:?}"
        );
    }

    #[tokio::test]
    async fn an_undeclared_health_path_is_skipped_not_failed() {
        for path in [None, Some("")] {
            let p = startup_probe(
                "127.0.0.1",
                8080,
                path,
                Duration::from_millis(50),
                Duration::from_millis(50),
            )
            .await;
            assert!(
                matches!(p.outcome, ProbeOutcome::Skipped { .. }),
                "path {path:?} must be skipped, got {:?}",
                p.outcome
            );
        }
    }

    #[tokio::test]
    async fn readiness_never_asks_a_runtime_it_cannot_ask() {
        // A skipped probe must not even reach the runtime: the whole
        // point is that this app has no readiness question to answer.
        let rt = StubRuntime::serving();
        let p = readiness(&rt, "svc", 8080, None, Duration::from_millis(50)).await;
        assert!(matches!(p.outcome, ProbeOutcome::Skipped { .. }));
        assert_eq!(rt.calls(), 0, "a skipped probe must not hit the runtime");
    }

    #[tokio::test]
    async fn readiness_counts_a_silent_runtime_as_a_fault() {
        // Unlike liveness: a runtime that cannot be asked has never
        // served traffic, so the prober must keep counting it.
        let rt = StubRuntime::unreachable();
        let p = readiness(&rt, "svc", 8080, Some("/health"), Duration::from_millis(50)).await;
        assert!(p.outcome.is_failure(), "got {:?}", p.outcome);
        assert_eq!(rt.calls(), 1);
    }

    #[test]
    fn liveness_reads_the_runtime_not_the_network() {
        // Unknown is not a death sentence.
        let unknown = liveness(None);
        assert!(matches!(unknown.outcome, ProbeOutcome::Skipped { .. }));
        assert!(!unknown.outcome.is_failure());

        let up = liveness(Some(&ServiceState {
            running: true,
            ..Default::default()
        }));
        assert!(up.outcome.passed());

        let crash_loop = liveness(Some(&ServiceState {
            running: false,
            restart_count: 4,
            ..Default::default()
        }));
        assert!(crash_loop.outcome.is_failure());
        assert_eq!(
            crash_loop.outcome.reason(),
            Some("service is not running (4 restarts)"),
            "a crash loop must be distinguishable from a clean stop"
        );
    }

    #[test]
    fn a_skipped_probe_records_as_ok_with_its_reason() {
        // The persisted shape is what the deployment payload and the
        // audit trail show: not-a-failure, and never silently unverified.
        let r = liveness(None).as_health_result();
        assert!(r.ok, "an unaskable question is not a failed app");
        assert!(r.error.is_some(), "but it must record what was skipped");
    }
}
