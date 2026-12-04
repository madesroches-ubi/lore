// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The tracer and logger providers of a client process, held beside the meter provider. Lore
//! installs no global provider and no `tracing` subscriber: what it records goes to these.

use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::trace::SdkTracerProvider;

static ENABLED: AtomicBool = AtomicBool::new(false);
static TRACER_PROVIDER: RwLock<Option<Arc<SdkTracerProvider>>> = RwLock::new(None);
static LOGGER_PROVIDER: RwLock<Option<Arc<SdkLoggerProvider>>> = RwLock::new(None);

/// Whether this process exports telemetry. A relaxed load, cheap enough for a hot path.
#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Sets what [`enabled`] reports. Telemetry setup sets it once its providers are installed.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Relaxed);
}

/// Installs the provider that records this process's spans.
pub fn set_tracer_provider(provider: SdkTracerProvider) {
    *TRACER_PROVIDER
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(provider));
}

/// The installed tracer provider, if any.
pub fn tracer_provider() -> Option<Arc<SdkTracerProvider>> {
    TRACER_PROVIDER
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Installs the provider that records this process's log lines.
pub fn set_logger_provider(provider: SdkLoggerProvider) {
    *LOGGER_PROVIDER
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(provider));
}

/// The installed logger provider, if any.
pub fn logger_provider() -> Option<Arc<SdkLoggerProvider>> {
    LOGGER_PROVIDER
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Shuts down the installed providers, which flushes what they hold, and stops recording.
///
/// The SDK's `force_flush` takes no timeout and the meter provider's `shutdown_with_timeout`
/// ignores its argument. So each provider shuts down on a thread of its own, and this waits for
/// them until one deadline, `timeout` from the call, and abandons those still running.
pub fn shutdown_providers(timeout: Duration) {
    set_enabled(false);
    let deadline = Instant::now() + timeout;
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let mut running = 0;

    if let Some(provider) = tracer_provider() {
        running += spawn_shutdown("telemetry-traces", &done, move || {
            let _ = provider.shutdown_with_timeout(timeout);
        });
    }
    if let Some(provider) = logger_provider() {
        running += spawn_shutdown("telemetry-logs", &done, move || {
            let _ = provider.shutdown_with_timeout(timeout);
        });
    }
    let provider = crate::meter_provider();
    running += spawn_shutdown("telemetry-metrics", &done, move || {
        let _ = provider.shutdown();
    });
    drop(done);

    for _ in 0..running {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if finished.recv_timeout(remaining).is_err() {
            break;
        }
    }
}

/// Runs `shutdown` on a thread named `name`, which signals `done` when it ends. Returns how many
/// threads it started: 0 where the thread could not be started.
fn spawn_shutdown(
    name: &str,
    done: &std::sync::mpsc::Sender<()>,
    shutdown: impl FnOnce() + Send + 'static,
) -> usize {
    let done = done.clone();
    let started = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            shutdown();
            let _ = done.send(());
        });
    usize::from(started.is_ok())
}
