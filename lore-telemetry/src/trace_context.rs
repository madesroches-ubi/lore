// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The W3C Trace Context of a call, as carried in `traceparent` and `tracestate`.

use std::str::FromStr;

use opentelemetry::trace::SpanContext;
use opentelemetry::trace::SpanId;
use opentelemetry::trace::TraceFlags;
use opentelemetry::trace::TraceId;
use opentelemetry::trace::TraceState;

/// The length of a `traceparent` of version `00`: `00-<32 hex>-<16 hex>-<2 hex>`.
const TRACE_PARENT_LEN: usize = 55;

/// The span context a `traceparent` and `tracestate` name, or `None` where `trace_parent` is not
/// a version `00` `traceparent` with non-zero IDs. A `tracestate` that does not parse is dropped.
pub fn parse_trace_context(trace_parent: &str, trace_state: &str) -> Option<SpanContext> {
    if trace_parent.len() != TRACE_PARENT_LEN {
        return None;
    }
    let mut fields = trace_parent.split('-');
    let (version, trace_id, span_id, flags) = (
        fields.next()?,
        fields.next()?,
        fields.next()?,
        fields.next()?,
    );
    if fields.next().is_some() || version != "00" {
        return None;
    }
    let trace_id = TraceId::from_bytes(hex_bytes::<16>(trace_id)?);
    let span_id = SpanId::from_bytes(hex_bytes::<8>(span_id)?);
    let [flags] = hex_bytes::<1>(flags)?;
    let trace_state = TraceState::from_str(trace_state).unwrap_or_default();
    let context = SpanContext::new(trace_id, span_id, TraceFlags::new(flags), true, trace_state);
    context.is_valid().then_some(context)
}

/// The `traceparent` that names `context`.
pub fn format_trace_parent(context: &SpanContext) -> String {
    format!(
        "00-{}-{}-{:02x}",
        context.trace_id(),
        context.span_id(),
        context.trace_flags().to_u8()
    )
}

/// The bytes `text` spells in lowercase hexadecimal, `None` for any other text or length.
fn hex_bytes<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != 2 * N {
        return None;
    }
    let mut bytes = [0u8; N];
    let (pairs, _) = digits.as_chunks::<2>();
    for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
        *byte = hex_digit(*high)? << 4 | hex_digit(*low)?;
    }
    Some(bytes)
}

fn hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}
