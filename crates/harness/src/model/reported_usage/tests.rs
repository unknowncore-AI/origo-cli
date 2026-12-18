use super::*;
use serde_json::json;

fn delta(event_type: &str, raw: Value) -> Value {
    json!({"event_type":event_type,"data":raw})
}

fn counts(input: Option<u64>, output: Option<u64>, total: Option<u64>) -> Option<Usage> {
    Some(Usage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
    })
}

#[test]
fn malformed_chat_tool_arguments_do_not_erase_final_reported_usage() {
    let events = [
        delta(
            "chat.completion.chunk",
            json!({
                "choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{broken"}}]},"finish_reason":null}]
            }),
        ),
        delta(
            "chat.completion.chunk",
            json!({
                "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}],
                "usage":{"prompt_tokens":14478,"completion_tokens":866,"total_tokens":15344,
                         "prompt_cache_hit_tokens":12288,"prompt_tokens_details":{"cached_tokens":12288}}
            }),
        ),
    ];
    let mut stream = crate::model::chat_stream::ChatStream::default();
    for event in &events {
        stream.push(&event["data"]).unwrap();
    }
    stream.done = true;
    assert!(stream.finish("openai_compatible").is_err());
    assert_eq!(
        reported_usage("openai_compatible", &events),
        counts(Some(14478), Some(866), Some(15344))
    );
    // These fields already include the cache tokens; only the owning usage
    // parser decides whether cache counters are additive for a provider.
    assert_eq!(
        reported_usage("openai-compatible", &events),
        Some(ModelClient::usage("openai", &events[1]["data"]))
    );
}

#[test]
fn chat_final_usage_chunk_is_accepted_but_earlier_snapshots_are_not_promoted() {
    let snapshot = delta(
        "chat.completion.chunk",
        json!({
            "choices":[{"index":0,"finish_reason":null}],
            "usage":{"prompt_tokens":20,"completion_tokens":1,"total_tokens":21}
        }),
    );
    let finish = delta(
        "chat.completion.chunk",
        json!({"choices":[{"index":0,"finish_reason":"stop"}]}),
    );
    let done = delta("done", json!("[DONE]"));
    assert_eq!(reported_usage("openai", [&snapshot]), None);
    assert_eq!(reported_usage("openai", [&snapshot, &finish, &done]), None);
    let final_usage = delta(
        "chat.completion.chunk",
        json!({"choices":[],"usage":{
            "prompt_tokens":20,"completion_tokens":9,"total_tokens":29
        }}),
    );
    assert_eq!(
        reported_usage("openai", [&snapshot, &finish, &final_usage, &done]),
        counts(Some(20), Some(9), Some(29))
    );
    assert_eq!(
        reported_usage("openai", [&final_usage]),
        counts(Some(20), Some(9), Some(29))
    );
}

#[test]
fn all_seen_chat_choices_must_finish_before_their_usage_is_final() {
    let events = [
        delta(
            "chat.completion.chunk",
            json!({"choices":[{"index":0,"finish_reason":null},{"index":1,"finish_reason":null}]}),
        ),
        delta(
            "chat.completion.chunk",
            json!({"choices":[{"index":0,"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7}}),
        ),
        delta(
            "chat.completion.chunk",
            json!({"choices":[{"index":1,"finish_reason":"length"}],"usage":{"prompt_tokens":5,"completion_tokens":8,"total_tokens":13}}),
        ),
    ];
    assert_eq!(reported_usage("openai", &events[..2]), None);
    assert_eq!(
        reported_usage("openai", &events),
        counts(Some(5), Some(8), Some(13))
    );
}

#[test]
fn anthropic_merges_cumulative_counters_and_uses_existing_cache_rules() {
    let events = [
        delta(
            "message_start",
            json!({"type":"message_start","message":{"usage":{
                "input_tokens":10,"cache_creation_input_tokens":20,"cache_read_input_tokens":30,"output_tokens":1
            }}}),
        ),
        delta(
            "message_delta",
            json!({"type":"message_delta","usage":{"output_tokens":4}}),
        ),
        delta(
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":7}}),
        ),
        delta("message_stop", json!({"type":"message_stop"})),
    ];
    assert_eq!(reported_usage("anthropic", &events[..3]), None);
    assert_eq!(
        reported_usage("anthropic", &events),
        counts(Some(60), Some(7), Some(67))
    );
    assert_eq!(reported_usage("anthropic", [&events[0], &events[3]]), None);
    assert_eq!(reported_usage("anthropic", &events[1..]), None);
    assert_eq!(
        reported_usage(
            "anthropic",
            [&events[0], &events[0], &events[2], &events[3]]
        ),
        None
    );
    let no_output = delta(
        "message_delta",
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
    );
    assert_eq!(
        reported_usage("anthropic", [&events[0], &no_output, &events[3]]),
        counts(Some(60), None, None)
    );
}

#[test]
fn gemini_waits_for_finished_candidates_and_keeps_thought_and_tool_usage_rules() {
    let events = [
        delta(
            "generate_content",
            json!({"candidates":[{"index":0,"content":{"parts":[{"text":"partial"}]}}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":1,"totalTokenCount":11}}),
        ),
        delta(
            "generate_content",
            json!({"candidates":[{"index":0,"finishReason":"STOP"}]}),
        ),
        delta(
            "generate_content",
            json!({"usageMetadata":{"promptTokenCount":10,"toolUsePromptTokenCount":2,"candidatesTokenCount":7,"thoughtsTokenCount":3,"cachedContentTokenCount":5,"totalTokenCount":22}}),
        ),
    ];
    assert_eq!(reported_usage("gemini", &events[..1]), None);
    assert_eq!(reported_usage("gemini", &events[..2]), None);
    assert_eq!(
        reported_usage("gemini", &events),
        counts(Some(12), Some(10), Some(22))
    );
    let unknown_finish = delta(
        "generate_content",
        json!({"candidates":[{"finishReason":"FINISH_REASON_UNSPECIFIED"}],"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":7,"totalTokenCount":17}}),
    );
    assert_eq!(reported_usage("gemini", [&unknown_finish]), None);
}

#[test]
fn responses_only_accepts_consistent_completed_or_incomplete_terminal_objects() {
    for status in ["completed", "incomplete"] {
        let event = delta(
            &format!("response.{status}"),
            json!({"type":format!("response.{status}"),"response":{
                "status":status,"output":[{"type":"function_call","arguments":"invalid JSON"}],
                "usage":{"input_tokens":20,"output_tokens":9,"total_tokens":29}
            }}),
        );
        assert_eq!(
            reported_usage("openai_responses", [&event]),
            counts(Some(20), Some(9), Some(29))
        );
    }
    let events = [
        delta(
            "response.in_progress",
            json!({"type":"response.in_progress","response":{"status":"in_progress","usage":{"input_tokens":20,"output_tokens":1,"total_tokens":21}}}),
        ),
        delta(
            "response.completed",
            json!({"type":"response.completed","response":{"status":"incomplete","usage":{"input_tokens":20,"output_tokens":9,"total_tokens":29}}}),
        ),
    ];
    assert_eq!(reported_usage("openai_responses", &events), None);
}

#[test]
fn ollama_requires_done_and_uses_its_usage_parser() {
    let partial = delta(
        "chat",
        json!({"done":false,"prompt_eval_count":5,"eval_count":2}),
    );
    let done = delta(
        "done",
        json!({"done":true,"prompt_eval_count":5,"eval_count":9}),
    );
    assert_eq!(reported_usage("ollama", [&partial]), None);
    assert_eq!(
        reported_usage("ollama", [&partial, &done]),
        counts(Some(5), Some(9), Some(14))
    );
}

#[test]
fn complete_json_responses_preserve_usage_even_when_content_cannot_parse() {
    let examples = [
        (
            "openai",
            json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":9,"total_tokens":14}}),
        ),
        (
            "anthropic",
            json!({"content":"invalid content","usage":{"input_tokens":5,"output_tokens":9}}),
        ),
        (
            "gemini",
            json!({"usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":9,"totalTokenCount":14}}),
        ),
        (
            "openai_responses",
            json!({"status":"incomplete","output":"invalid content","usage":{"input_tokens":5,"output_tokens":9,"total_tokens":14}}),
        ),
        (
            "ollama",
            json!({"done":true,"message":"invalid content","prompt_eval_count":5,"eval_count":9}),
        ),
    ];
    for (provider, raw) in examples {
        assert_eq!(
            reported_usage(provider, [&delta("response", raw)]),
            counts(Some(5), Some(9), Some(14)),
            "{provider}"
        );
    }
    assert_eq!(
        reported_usage(
            "openai_responses",
            [&delta(
                "response",
                json!({"status":"in_progress","usage":{"input_tokens":5,"output_tokens":9}})
            )]
        ),
        None
    );
    assert_eq!(
        reported_usage(
            "ollama",
            [&delta(
                "response",
                json!({"done":false,"prompt_eval_count":5,"eval_count":9})
            )]
        ),
        None
    );
}

#[test]
fn missing_invalid_and_overflowed_fields_stay_unknown_without_losing_known_fields() {
    let partial = delta(
        "chat.completion.chunk",
        json!({"choices":[],"usage":{"completion_tokens":0,"total_tokens":null}}),
    );
    assert_eq!(
        reported_usage("openai", [&partial]),
        counts(None, Some(0), None)
    );
    let invalid = delta(
        "response",
        json!({"usage":{"prompt_tokens":"5","completion_tokens":-1,"total_tokens":null}}),
    );
    assert_eq!(reported_usage("openai", [&invalid]), None);
    let overflow = delta(
        "response",
        json!({"usage":{"input_tokens":u64::MAX,"cache_creation_input_tokens":1,"output_tokens":2}}),
    );
    assert_eq!(
        reported_usage("anthropic", [&overflow]),
        counts(None, Some(2), None)
    );
    assert_eq!(reported_usage("not_installed", [&partial]), None);
    assert_eq!(
        reported_usage(
            "openai",
            [&json!({"choices":[],"usage":{"prompt_tokens":5}})]
        ),
        None
    );
}

#[test]
fn later_partial_terminal_reports_preserve_known_counts_across_providers() {
    let cases = [
        (
            "openai",
            "chat.completion.chunk",
            "usage",
            json!({"choices":[]}),
            "prompt_tokens",
            "completion_tokens",
            "total_tokens",
        ),
        (
            "openai_responses",
            "response.completed",
            "response/usage",
            json!({"type":"response.completed","response":{"status":"completed"}}),
            "input_tokens",
            "output_tokens",
            "total_tokens",
        ),
        (
            "gemini",
            "generate_content",
            "usageMetadata",
            json!({"candidates":[{"index":0,"finishReason":"STOP"}]}),
            "promptTokenCount",
            "candidatesTokenCount",
            "totalTokenCount",
        ),
    ];
    for (provider, event_type, location, mut raw, input, output, total) in cases {
        let mut usage = json!({});
        usage[input] = json!(5);
        usage[output] = json!(9);
        usage[total] = json!(14);
        let set_usage = |raw: &mut Value, usage: Value| {
            if location == "response/usage" {
                raw["response"]["usage"] = usage;
            } else {
                raw[location] = usage;
            }
        };
        set_usage(&mut raw, usage);
        let complete = delta(event_type, raw.clone());
        set_usage(&mut raw, json!({output:9}));
        let same_output = delta(event_type, raw.clone());
        set_usage(&mut raw, json!({}));
        let empty = delta(event_type, raw.clone());
        assert_eq!(
            reported_usage(provider, [&complete, &same_output, &empty]),
            counts(Some(5), Some(9), Some(14)),
            "{provider}"
        );

        set_usage(&mut raw, json!({output:10}));
        let changed_output = delta(event_type, raw.clone());
        assert_eq!(
            reported_usage(provider, [&complete, &changed_output, &empty]),
            counts(Some(5), Some(10), None),
            "{provider}"
        );
        // Repeating the revised component cannot revive the old total.
        assert_eq!(
            reported_usage(provider, [&complete, &changed_output, &changed_output]),
            counts(Some(5), Some(10), None),
            "{provider}"
        );
        set_usage(&mut raw, json!({total:15}));
        let revised_total = delta(event_type, raw.clone());
        assert_eq!(
            reported_usage(provider, [&complete, &changed_output, &revised_total]),
            counts(Some(5), Some(10), Some(15)),
            "{provider}"
        );

        set_usage(&mut raw, json!({input:6}));
        let changed_input = delta(event_type, raw);
        assert_eq!(
            reported_usage(provider, [&complete, &changed_input]),
            counts(Some(6), Some(9), None),
            "{provider}"
        );
    }
}

#[test]
fn combining_partial_terminal_fields_does_not_infer_an_unreported_total() {
    let events = [
        delta(
            "chat.completion.chunk",
            json!({"choices":[],"usage":{"prompt_tokens":5}}),
        ),
        delta(
            "chat.completion.chunk",
            json!({"choices":[],"usage":{"completion_tokens":9}}),
        ),
    ];
    assert_eq!(
        reported_usage("openai", &events),
        counts(Some(5), Some(9), None)
    );
    let total_first = delta(
        "chat.completion.chunk",
        json!({"choices":[],"usage":{"total_tokens":14}}),
    );
    assert_eq!(
        reported_usage("openai", [&total_first, &events[0], &events[1]]),
        counts(Some(5), Some(9), Some(14))
    );
}
