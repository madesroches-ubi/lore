// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! `lore_telemetry_configure`, through the `extern "C"` function.
//!
//! In a process of its own: telemetry is set up once per process.

use std::ffi::CString;
use std::ptr::null;

use lore::interface::lore_telemetry_configure;
use lore_base::error::AlreadyExists;
use lore_base::error::InvalidArguments;
use lore_error_set::FfiError;

const EXPORTER: &str = "[telemetry.exporter]\nendpoint = \"http://127.0.0.1:9\"\n\
                        protocol = \"http/protobuf\"\nqueue_size = 16\ntimeout = 1000\n";

fn invalid_arguments() -> i32 {
    InvalidArguments {
        reason: String::new(),
    }
    .ffi_code()
}

fn configure(toml: &str) -> i32 {
    let toml = CString::new(toml).expect("no NUL in the text");
    // SAFETY: a null-terminated string that outlives the call, and no service name.
    unsafe { lore_telemetry_configure(toml.as_ptr(), null()) }
}

/// Text that is not a usable configuration is refused, and leaves the single call available. Valid
/// text sets telemetry up, and a second call finds it set up. With logs disabled no logger
/// provider is installed.
#[test]
fn the_configuration_is_checked_and_applies_once() {
    // SAFETY: null is the documented way to name no configuration.
    assert_eq!(
        unsafe { lore_telemetry_configure(null(), null()) },
        invalid_arguments(),
        "no text"
    );
    assert_eq!(configure("[telemetry\n"), invalid_arguments(), "not TOML");
    assert_eq!(
        configure("[service]\nuse_automatically = true\n"),
        invalid_arguments(),
        "no [telemetry] table"
    );
    assert_eq!(
        configure("[telemetry]\nbogus = 1\n"),
        invalid_arguments(),
        "invalid fields"
    );
    assert!(!lore_telemetry::enabled(), "nothing was set up");

    assert_eq!(
        configure(&format!("{EXPORTER}[telemetry.logs]\nenabled = false\n")),
        0
    );
    assert!(lore_telemetry::enabled());
    assert!(
        lore_telemetry::logger_provider().is_none(),
        "logs are disabled"
    );
    assert!(
        lore_telemetry::tracer_provider().is_some(),
        "traces are exported"
    );

    assert_eq!(
        configure(EXPORTER),
        AlreadyExists.ffi_code(),
        "telemetry is already set up"
    );
}
