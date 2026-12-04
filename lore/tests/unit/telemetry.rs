// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
use lore::remote::command::LoreCommand;
use lore::remote::message::MessageToServer;
use lore_base::env::CallEnvironment;
use lore_revision::interface::LoreGlobalArgs;
use lore_telemetry::trace_context::format_trace_parent;
use lore_telemetry::trace_context::parse_trace_context;
use opentelemetry::trace::SpanKind;

const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const SPAN_ID: &str = "00f067aa0ba902b7";

fn valid() -> String {
    format!("00-{TRACE_ID}-{SPAN_ID}-01")
}

#[test]
fn a_valid_traceparent_parses_and_formats_back() {
    let context = parse_trace_context(&valid(), "vendor=value").expect("a valid traceparent");
    assert_eq!(context.trace_id().to_string(), TRACE_ID);
    assert_eq!(context.span_id().to_string(), SPAN_ID);
    assert!(context.trace_flags().is_sampled());
    assert_eq!(context.trace_state().header(), "vendor=value");
    assert_eq!(format_trace_parent(&context), valid());
}

/// An invalid value is ignored, so the span is a root, and never an error.
#[test]
fn an_invalid_traceparent_gives_no_context() {
    let zero_trace = format!("00-{}-{SPAN_ID}-01", "0".repeat(32));
    let zero_span = format!("00-{TRACE_ID}-{}-01", "0".repeat(16));
    for invalid in [
        "",
        "garbage",
        &format!("01-{TRACE_ID}-{SPAN_ID}-01"),
        &zero_trace,
        &zero_span,
        &format!("00-{}-{SPAN_ID}-01", TRACE_ID.to_uppercase()),
        &format!("00-{TRACE_ID}-{SPAN_ID}-0g"),
        &format!("00-{TRACE_ID}-{SPAN_ID}-01-extra"),
        &format!("00-{}-{SPAN_ID}-01", &TRACE_ID[1..]),
        &format!("00_{TRACE_ID}_{SPAN_ID}_01"),
        &format!("00-+{}-{SPAN_ID}-01", &TRACE_ID[1..]),
    ] {
        assert!(
            parse_trace_context(invalid, "").is_none(),
            "{invalid:?} must not parse"
        );
    }
}

/// A `tracestate` that doesn't parse is dropped, and the context stays.
#[test]
fn an_invalid_tracestate_is_dropped() {
    let context = parse_trace_context(&valid(), "not a tracestate").expect("a valid traceparent");
    assert_eq!(context.trace_state().header(), "");
}

/// The operation name a command gets from its variant is the one its arguments carry.
#[test]
fn the_operation_names_of_commands_and_their_arguments_agree() {
    let mut seen = std::collections::HashSet::new();
    for (from_variant, from_arguments) in LoreCommand::operation_names() {
        assert_eq!(from_variant, from_arguments);
        assert!(seen.insert(*from_variant), "{from_variant} is repeated");
    }
    assert!(seen.contains("branch.push"));
    assert!(seen.contains("repository.clone"));
}

fn push_args() -> lore::branch::LoreBranchPushArgs {
    lore::branch::LoreBranchPushArgs {
        branch: Default::default(),
        fast_forward_merge: 0,
    }
}

/// A command's name is its variant's, in words.
#[test]
fn a_command_names_its_operation_after_its_variant() {
    let command = LoreCommand::BranchPush(push_args());
    assert_eq!(command.operation_name(), "branch.push");
}

/// A process that never set telemetry up starts no span.
#[test]
fn no_operation_starts_while_telemetry_is_off() {
    let mut globals = LoreGlobalArgs::default();
    assert!(
        lore::telemetry::start_operation("branch.push", SpanKind::Internal, &mut globals).is_none()
    );
    assert!(globals.trace_parent.is_empty(), "the globals are untouched");
}

/// The context travels in the call sent to the service.
#[test]
fn the_trace_context_survives_the_message_to_the_service() {
    let message = MessageToServer {
        globals: LoreGlobalArgs {
            trace_parent: valid().into(),
            trace_state: "vendor=value".into(),
            ..Default::default()
        },
        command: LoreCommand::BranchPush(push_args()),
        environment: CallEnvironment::capture(),
    };
    let decoded: MessageToServer =
        bitcode::decode(&bitcode::encode(&message)).expect("the message decodes");
    assert_eq!(decoded.globals.trace_parent.as_str(), valid());
    assert_eq!(decoded.globals.trace_state.as_str(), "vendor=value");
}
