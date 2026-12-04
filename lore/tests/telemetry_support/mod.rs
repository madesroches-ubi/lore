// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! In-memory exporters for the tests of what a process exports, installed where `init` installs
//! the real ones.

// Each test binary that includes this module uses some of it.
#![allow(dead_code)]

use opentelemetry_sdk::logs::InMemoryLogExporter;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::trace::InMemorySpanExporter;
use opentelemetry_sdk::trace::Sampler;
use opentelemetry_sdk::trace::SdkTracerProvider;

/// Installs a tracer provider that keeps every span it samples in memory, as `init` installs its
/// own, and turns telemetry on.
pub fn install_tracer() -> InMemorySpanExporter {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::AlwaysOn)))
        .build();
    lore_telemetry::set_tracer_provider(provider);
    lore_telemetry::set_enabled(true);
    exporter
}

/// Installs a logger provider that keeps every record it gets in memory.
#[allow(dead_code)]
pub fn install_logger() -> InMemoryLogExporter {
    let exporter = InMemoryLogExporter::default();
    let provider = SdkLoggerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    lore_telemetry::set_logger_provider(provider);
    exporter
}

/// What a [`Collector`] read of one request.
#[allow(dead_code)]
pub struct Request {
    pub path: String,
    pub body: Vec<u8>,
}

/// How a [`Collector`] treats the connections it accepts.
#[allow(dead_code)]
#[derive(Clone, Copy)]
pub enum Answer {
    /// Reads each request and answers `200 OK`.
    Ok,
    /// Reads nothing and answers nothing.
    Never,
}

/// A loopback listener that stands in for an OTLP/HTTP collector, on a thread of its own.
#[allow(dead_code)]
pub struct Collector {
    port: u16,
    requests: std::sync::Arc<std::sync::Mutex<Vec<Request>>>,
}

#[allow(dead_code)]
impl Collector {
    pub fn start(answer: Answer) -> Self {
        use std::io::Read;
        use std::io::Write;
        use std::sync::Arc;
        use std::sync::Mutex;

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding the collector");
        let port = listener.local_addr().expect("the address").port();
        let requests: Arc<Mutex<Vec<Request>>> = Arc::default();
        let served = requests.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                if matches!(answer, Answer::Never) {
                    held.push(stream);
                    continue;
                }
                let served = served.clone();
                std::thread::spawn(move || {
                    let mut data = Vec::new();
                    let mut chunk = [0u8; 8192];
                    loop {
                        let Some(end) = data.windows(4).position(|window| window == b"\r\n\r\n")
                        else {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => return,
                                Ok(read) => data.extend_from_slice(&chunk[..read]),
                            }
                            continue;
                        };
                        let head = String::from_utf8_lossy(&data[..end]).into_owned();
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        let body_start = end + 4;
                        while data.len() < body_start + length {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => return,
                                Ok(read) => data.extend_from_slice(&chunk[..read]),
                            }
                        }
                        let path = head
                            .lines()
                            .next()
                            .and_then(|line| line.split(' ').nth(1))
                            .unwrap_or_default()
                            .to_owned();
                        served.lock().expect("the requests").push(Request {
                            path,
                            body: data[body_start..body_start + length].to_vec(),
                        });
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        );
                        return;
                    }
                });
            }
        });
        Self { port, requests }
    }

    /// A port nothing listens on: bound, then released.
    pub fn refused_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding a port");
        listener.local_addr().expect("the address").port()
    }

    pub fn endpoint(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// The requests read so far.
    pub fn requests(&self) -> Vec<Request> {
        self.requests
            .lock()
            .expect("the requests")
            .iter()
            .map(|request| Request {
                path: request.path.clone(),
                body: request.body.clone(),
            })
            .collect()
    }
}
