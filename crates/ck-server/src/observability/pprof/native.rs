//! Native symbolization and CPU sampling. Both block and cannot be interrupted inside the
//! libraries, so a job keeps its slot and is tracked until it returns, even when its
//! request is gone.

use std::fmt::Write as _;
use std::num::IntErrorKind;
use std::sync::Arc;
use std::time::Duration;

use ::pprof::protos::Message as _;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::READ_TIMEOUT;
use super::routes::text;
use crate::net::access::query_get;

const MAX_BODY_BYTES: usize = 8 * 1024;
const MAX_SYMBOLS: usize = 128;
const MAX_SYMBOL_OUTPUT: usize = 64 * 1024;
const MAX_PROFILE_BYTES: u64 = 8 * 1024 * 1024;
const DEFAULT_SECONDS: u64 = 30;
const MAX_SECONDS: u64 = 60;

type Failure = (StatusCode, &'static str);

#[derive(Clone)]
pub(super) struct Jobs {
    pub(super) cpu: Arc<Semaphore>,
    pub(super) symbols: Arc<Semaphore>,
    work: TaskTracker,
}

impl Jobs {
    pub(super) fn new(work: TaskTracker) -> Self {
        Self {
            cpu: Arc::new(Semaphore::new(1)),
            symbols: Arc::new(Semaphore::new(2)),
            work,
        }
    }

    pub(super) async fn symbol(&self, request: Request) -> Response {
        let Ok(slot) = self.symbols.clone().try_acquire_owned() else {
            return busy();
        };
        let (parts, body) = request.into_parts();
        let raw = if parts.method == Method::POST {
            match read(body).await {
                Ok(body) => String::from_utf8_lossy(&body).into_owned(),
                Err((status, message)) => return text(status, message),
            }
        } else {
            parts.uri.query().unwrap_or_default().to_owned()
        };
        if raw.split('+').count() > MAX_SYMBOLS {
            return text(StatusCode::PAYLOAD_TOO_LARGE, "Too many addresses\n");
        }
        match self.run(slot, move |cancel| resolve(&raw, cancel)).await {
            Some(Ok(output)) => text(StatusCode::OK, output),
            Some(Err((status, message))) => text(status, message),
            None => text(StatusCode::INTERNAL_SERVER_ERROR, "Could not resolve symbols\n"),
        }
    }

    pub(super) async fn profile(&self, request: Request) -> Response {
        let Ok(slot) = self.cpu.clone().try_acquire_owned() else {
            return busy();
        };
        let (parts, body) = request.into_parts();
        // net/http FormValue prefers POST, PUT and PATCH form bodies to the URL query.
        let mut value = None;
        if parts.method != Method::GET && is_form(&parts.headers) {
            match read(body).await {
                Ok(body) => value = query_get(&String::from_utf8_lossy(&body), "seconds"),
                Err((status, message)) => return text(status, message),
            }
        }
        let value = value.or_else(|| query_get(parts.uri.query().unwrap_or_default(), "seconds"));
        let Some(seconds) = seconds(value) else {
            return text(StatusCode::BAD_REQUEST, "seconds must not exceed 60\n");
        };
        match self.run(slot, move |cancel| sample(seconds, cancel)).await {
            Some(Ok(bytes)) => (
                [
                    (header::CONTENT_TYPE, "application/octet-stream"),
                    (header::CONTENT_DISPOSITION, "attachment; filename=\"profile\""),
                    (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
                ],
                bytes,
            )
                .into_response(),
            Some(Err((status, message))) => text(status, message),
            None => text(StatusCode::INTERNAL_SERVER_ERROR, "Could not build CPU profile\n"),
        }
    }

    /// Runs `job` on a blocking thread. It holds `slot` until it returns; dropping this
    /// future cancels the token `job` receives. `None` when `job` panicked.
    pub(super) async fn run<T: Send + 'static>(
        &self,
        slot: OwnedSemaphorePermit,
        job: impl FnOnce(&CancellationToken) -> T + Send + 'static,
    ) -> Option<T> {
        let cancel = CancellationToken::new();
        let _cancel = cancel.clone().drop_guard();
        let job = self.work.spawn_blocking(move || {
            let _slot = slot;
            job(&cancel)
        });
        job.await.ok()
    }
}

fn busy() -> Response {
    text(StatusCode::SERVICE_UNAVAILABLE, "Profiler is busy\n")
}

async fn read(body: Body) -> Result<Bytes, Failure> {
    match tokio::time::timeout(READ_TIMEOUT, axum::body::to_bytes(body, MAX_BODY_BYTES)).await {
        Ok(Ok(body)) => Ok(body),
        Ok(Err(_)) => Err((StatusCode::PAYLOAD_TOO_LARGE, "Request body too large\n")),
        Err(_) => Err((StatusCode::REQUEST_TIMEOUT, "Request body timed out\n")),
    }
}

/// mime.ParseMediaType: the type is case-insensitive, parameters and spaces ignored.
fn is_form(headers: &HeaderMap) -> bool {
    let value = headers.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let media = value.unwrap_or_default().split(';').next().unwrap_or_default();
    media.trim().eq_ignore_ascii_case("application/x-www-form-urlencoded")
}

/// Go defaults missing, invalid, zero and negative durations to 30 seconds. `None` above
/// the maximum.
pub(super) fn seconds(value: Option<Vec<u8>>) -> Option<u64> {
    let value = value.and_then(|v| String::from_utf8(v).ok()).unwrap_or_default();
    let seconds = match value.parse::<i64>() {
        Ok(seconds) => u64::try_from(seconds).ok().filter(|n| *n > 0),
        Err(error) if *error.kind() == IntErrorKind::PosOverflow => return None,
        Err(_) => None,
    };
    Some(seconds.unwrap_or(DEFAULT_SECONDS)).filter(|n| *n <= MAX_SECONDS)
}

/// Symbol text that refuses to grow past its limit.
pub(super) struct Output {
    pub(super) text: String,
    pub(super) full: bool,
}

impl std::fmt::Write for Output {
    fn write_str(&mut self, part: &str) -> std::fmt::Result {
        self.full |= self.text.len() + part.len() > MAX_SYMBOL_OUTPUT;
        if self.full {
            return Err(std::fmt::Error);
        }
        self.text.push_str(part);
        Ok(())
    }
}

fn resolve(raw: &str, cancel: &CancellationToken) -> Result<String, Failure> {
    let mut output = Output {
        text: "num_symbols: 1\n".into(),
        full: false,
    };
    for pc in raw.split('+') {
        if cancel.is_cancelled() || output.full {
            break;
        }
        let parsed = if let Some(hex) = pc.strip_prefix("0x").or_else(|| pc.strip_prefix("0X")) {
            usize::from_str_radix(hex, 16)
        } else if pc.starts_with('0') {
            usize::from_str_radix(pc, 8)
        } else {
            pc.parse()
        };
        if let Ok(addr) = parsed
            && addr != 0
        {
            // backtrace subtracts one from a return address; pprof takes the actual PC.
            backtrace::resolve(addr.wrapping_add(1) as *mut std::ffi::c_void, |symbol| {
                if let Some(name) = symbol.name() {
                    // A refused write sets `full`, checked below.
                    let _ = writeln!(output, "{addr:#x} {name}");
                }
            });
        }
    }
    if output.full {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "Symbol output too large\n"));
    }
    Ok(output.text)
}

/// Samples the process for `seconds` and encodes the profile. Cancellation ends the wait.
fn sample(seconds: u64, cancel: &CancellationToken) -> Result<Vec<u8>, Failure> {
    const FAILED: Failure = (StatusCode::INTERNAL_SERVER_ERROR, "Could not build CPU profile\n");
    // The job may have waited for a blocking thread past its request.
    if cancel.is_cancelled() {
        return Err(FAILED);
    }
    let guard = ::pprof::ProfilerGuardBuilder::default()
        .frequency(100)
        .blocklist(&["libc", "libgcc", "pthread", "vdso"])
        .build()
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Could not enable CPU profiling\n"))?;
    let wait = async { tokio::time::sleep(Duration::from_secs(seconds)).await };
    tokio::runtime::Handle::current()
        .block_on(cancel.run_until_cancelled(wait))
        .ok_or(FAILED)?;
    let report = guard.report().build();
    drop(guard);
    let profile = report.and_then(|report| report.pprof()).map_err(|_| FAILED)?;
    if profile.compute_size() > MAX_PROFILE_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "CPU profile too large\n"));
    }
    profile.write_to_bytes().map_err(|_| FAILED)
}
