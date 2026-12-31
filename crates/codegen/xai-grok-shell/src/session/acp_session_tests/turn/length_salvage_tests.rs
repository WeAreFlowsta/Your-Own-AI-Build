//! Integration tests that run the real turn loop against a scripted Chat Completions backend whose responses end with `finish_reason: "length"`.
//!
//! There is deliberately no test of the default agent with the env gate ON: env mutation is process-global and racy in the parallel test binary.
//! That case gains coverage when the RemoteSettings gate makes the budget injectable.
use super::support::*;
use super::*;
use std::sync::Arc;
use std::time::Duration;
use xai_grok_test_support::sse::chat_completion_script_exact;
use xai_grok_test_support::{MockInferenceServer, ScriptedResponse, SseEvent};
/// Distinctive fragment of the continue reminder.
const REMINDER_MARKER: &str = "exceeded the output token limit";
/// `SessionActor` turn futures overflow the default test thread stack.
fn block_on_session(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(f)
        .expect("spawn large-stack test thread")
        .join()
        .expect("test thread");
}
fn current_thread_local<F>(f: F)
where
    F: std::future::Future<Output = ()> + 'static,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime");
    tokio::task::LocalSet::new().block_on(&rt, f);
}
/// SSE stream ending `finish_reason: "length"`.
/// Its reasoning delta pins that report aggregation spans a synthesized `Reasoning` sibling.
fn length_sse(text: &str) -> ScriptedResponse {
    ScriptedResponse::sse(vec![
        SseEvent::data(
            serde_json::json!({
                "id": "chatcmpl-len",
                "object": "chat.completion.chunk",
                "created": 1234567890,
                "model": "test",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "reasoning_content": "thinking about the cut",
                        "content": text
                    },
                    "finish_reason": null
                }]
            })
            .to_string(),
        ),
        SseEvent::data(
            serde_json::json!({
                "id": "chatcmpl-len",
                "object": "chat.completion.chunk",
                "created": 1234567890,
                "model": "test",
                "choices": [{ "index": 0, "delta": {}, "finish_reason": "length" }],
                "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
            })
            .to_string(),
        ),
        SseEvent::data("[DONE]".to_string()),
    ])
}
fn stop_sse(text: &str) -> ScriptedResponse {
    ScriptedResponse::sse(chat_completion_script_exact(text, "test"))
}
/// Build an actor wired to the mock server on the Chat Completions backend.
async fn salvage_test_actor(server: &MockInferenceServer) -> Arc<SessionActor> {
    salvage_test_actor_with_context(server, 0, 256_000).await
}
/// [`salvage_test_actor`] with a seeded token total and context window, for the tests where salvage interacts with compaction.
async fn salvage_test_actor_with_context(
    server: &MockInferenceServer,
    total_tokens: u64,
    context_window: u64,
) -> Arc<SessionActor> {
    salvage_test_actor_on_backend(
        server,
        total_tokens,
        context_window,
        xai_grok_sampling_types::ApiBackend::ChatCompletions,
    )
    .await
}
/// [`salvage_test_actor`] on an explicit backend.
/// The Messages test exists because only that stream layer delivers `Length` with completed tool calls.
/// Chat Completions rewrites the stop reason to `ToolCalls`.
async fn salvage_test_actor_on_backend(
    server: &MockInferenceServer,
    total_tokens: u64,
    context_window: u64,
    backend: xai_grok_sampling_types::ApiBackend,
) -> Arc<SessionActor> {
    let sampling_cfg = xai_grok_sampler::SamplerConfig {
        api_key: Some("test-key".to_string()),
        base_url: server.url(),
        model: "test".to_string(),
        api_backend: backend.clone(),
        context_window,
        max_retries: Some(0),
        idle_timeout_secs: Some(30),
        ..Default::default()
    };
    let (sampler_event_tx, sampler_event_rx) =
        tokio::sync::mpsc::unbounded_channel::<xai_grok_sampler::SamplingEvent>();
    let sampler_handle = xai_grok_sampler::SamplerActor::spawn(
        sampling_cfg,
        xai_grok_sampler::RetryPolicy {
            max_retries: 0,
            ..Default::default()
        },
        sampler_event_tx,
    );
    let (gateway_tx, gateway_rx) =
        tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
    drain_gateway(gateway_rx);
    let (persistence_tx, persistence_rx) = tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
    drain_persistence(persistence_rx);
    let mut actor =
        create_test_actor(total_tokens, context_window, 85, gateway_tx, persistence_tx).await;
    actor.sampler_handle = sampler_handle;
    let mut cfg = actor
        .chat_state_handle
        .get_sampling_config()
        .await
        .expect("test actor has sampling config");
    cfg.base_url = server.url();
    cfg.api_backend = backend;
    cfg.model = "test".to_string();
    actor.chat_state_handle.update_sampling_config(cfg);
    let mut creds = actor.chat_state_handle.get_credentials().await;
    creds.api_key = Some("test-key".to_string());
    actor.chat_state_handle.update_credentials(creds);
    actor
        .workspace_ops
        .bind_local_session(
            &actor.session_id_string(),
            actor.tool_context.cwd.as_path().to_path_buf(),
            actor.tool_context.hunk_tracker_handle.clone(),
            actor.agent.borrow().tool_bridge().toolset(),
            None,
        )
        .expect("bind_local_session");
    let actor = Arc::new(actor);
    {
        let drainer = actor.clone();
        let mut sampler_event_rx = sampler_event_rx;
        tokio::task::spawn_local(async move {
            while let Some(event) = sampler_event_rx.recv().await {
                drainer.handle_sampling_event(event).await;
            }
        });
    }
    actor
}
async fn run_prompt(actor: &Arc<SessionActor>, prompt_id: &str) -> PromptTurnResult {
    let prompt_blocks = vec![acp::ContentBlock::Text(acp::TextContent::new(
        "write out the numbers".to_string(),
    ))];
    tokio::time::timeout(
        Duration::from_secs(60),
        actor.handle_prompt(
            prompt_id,
            prompt_blocks,
            PromptMode::Agent,
            None,
            None,
            None,
            None,
            true,
            false,
            None,
            None,
            None,
        ),
    )
    .await
    .expect("turn must finish within timeout")
}
/// The remote tier: a spawn-resolved `length_salvage_budget` reaches the
/// resolver on a real actor (the previously env-blocked default-agent ON
/// cell, now injectable).
#[test]
fn remote_budget_wires_into_the_resolver() {
    if xai_grok_config::env_bool("GROK_LENGTH_SALVAGE") == Some(true) {
        panic!("ambient GROK_LENGTH_SALVAGE=1 would mask the remote tier under test");
    }
    block_on_session(|| {
        current_thread_local(async {
            let (gateway_tx, gateway_rx) =
                tokio::sync::mpsc::unbounded_channel::<xai_acp_lib::AcpClientMessage>();
            drain_gateway(gateway_rx);
            let (persistence_tx, persistence_rx) =
                tokio::sync::mpsc::unbounded_channel::<PersistenceMsg>();
            drain_persistence(persistence_rx);
            let mut actor = create_test_actor(0, 256_000, 85, gateway_tx, persistence_tx).await;
            assert_eq!(actor.length_salvage_budget(), None, "off by default");
            actor.length_salvage_remote_budget = Some(9);
            assert_eq!(
                actor.length_salvage_budget(),
                Some(9),
                "the remote tier feeds the resolver"
            );
            actor.length_salvage_remote_budget = Some(0);
            assert_eq!(
                actor.length_salvage_budget(),
                None,
                "the remote kill zero turns salvage off outright"
            );
        });
    });
}
/// `RemoteSettings` wire contract: legacy payloads without the key and
/// explicit null both mean absent; set values (including the kill zero)
/// round-trip.
#[test]
fn remote_settings_length_salvage_budget_serde_cells() {
    use crate::util::config::RemoteSettings;
    let legacy: RemoteSettings = serde_json::from_str("{}").expect("legacy payload");
    assert_eq!(legacy.length_salvage_budget, None);
    let null: RemoteSettings =
        serde_json::from_value(serde_json::json!({ "length_salvage_budget": null }))
            .expect("explicit null");
    assert_eq!(null.length_salvage_budget, None);
    let set: RemoteSettings =
        serde_json::from_value(serde_json::json!({ "length_salvage_budget": 0 }))
            .expect("kill value");
    assert_eq!(set.length_salvage_budget, Some(0));
}
/// Default agent with the gate off (no env var): a Length response is the legacy non-retryable hard failure.
/// This is the safety property that nothing changes for production default agents until the rollout flag lands.
#[test]
fn default_agent_gate_off_hard_fails_on_length() {
    if xai_grok_config::env_bool("GROK_LENGTH_SALVAGE") == Some(true) {
        panic!("ambient GROK_LENGTH_SALVAGE=1 would flip the gate under test");
    }
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            server.enqueue_response("/v1/chat/completions", length_sse("one, two, three,"));
            let actor = salvage_test_actor(&server).await;
            let outcome = run_prompt(&actor, "length-gate-off").await;
            let err = outcome.expect_err("gate off: Length must hard-fail the turn");
            let err_str = format!("{err:?}");
            assert!(
                err_str.contains("max_tokens") || err_str.contains("max tokens"),
                "the failure must be the max-tokens truncation error: {err_str}"
            );
            let conv = actor.chat_state_handle.get_conversation().await;
            let all_text: Vec<String> = conv.iter().map(|i| i.text_content()).collect();
            assert!(
                !all_text.iter().any(|t| t.contains(REMINDER_MARKER)),
                "no continue reminder without the gate: {all_text:#?}"
            );
        });
    });
}
/// Distinctive fragment of what the model is told after a reply that ran into the end of a small window.
const CUT_MARKER: &str = "too long for the room left";
/// The same, only when nothing of it was kept.
const CUT_AND_DROPPED: &str = "none of it was kept";
/// A `write` call that stops in the middle of its arguments, in a reply that filled the window.
fn cut_write_sse(total_tokens: u32) -> ScriptedResponse {
    cut_call_sse(
        total_tokens,
        "{\"path\": \"backup.py\", \"content\": \"import half_a_file",
    )
}
fn cut_call_sse(total_tokens: u32, arguments: &str) -> ScriptedResponse {
    let chunk = |delta: serde_json::Value, finish: Option<&str>, usage: serde_json::Value| {
        SseEvent::data(
            serde_json::json!({
                "id": "chatcmpl-cut",
                "object": "chat.completion.chunk",
                "created": 1234567890,
                "model": "test",
                "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }],
                "usage": usage
            })
            .to_string(),
        )
    };
    ScriptedResponse::sse(vec![
        chunk(
            serde_json::json!({
                "role": "assistant",
                "tool_calls": [{
                    "index": 0, "id": "call_cut", "type": "function",
                    "function": { "name": "write", "arguments": arguments }
                }]
            }),
            None,
            serde_json::Value::Null,
        ),
        chunk(
            serde_json::json!({}),
            Some("length"),
            serde_json::json!({
                "prompt_tokens": 9_000, "completion_tokens": total_tokens - 9_000, "total_tokens": total_tokens
            }),
        ),
        SseEvent::data("[DONE]".to_string()),
    ])
}
async fn conversation_text(actor: &Arc<SessionActor>) -> String {
    let conv = actor.chat_state_handle.get_conversation().await;
    conv.iter()
        .map(|i| format!("{i:?}"))
        .collect::<Vec<_>>()
        .join("\n")
}
/// In a small window a reply cut by its end is asked for again, shorter; the half that came is not kept.
#[test]
fn a_reply_that_fills_a_small_window_is_asked_for_again() {
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            server.enqueue_response("/v1/chat/completions", length_sse("one, two, three,"));
            server.enqueue_response("/v1/chat/completions", stop_sse("the short answer"));
            let actor = salvage_test_actor_with_context(&server, 0, 16_384).await;
            run_prompt(&actor, "cut-text")
                .await
                .expect("the turn goes on after a cut reply");
            assert_eq!(server.request_count_for("/v1/chat/completions"), 2);
            let text = conversation_text(&actor).await;
            assert!(text.contains(CUT_MARKER), "the model is told: {text}");
            assert!(text.contains("the short answer"), "{text}");
            assert!(
                !text.contains("one, two, three"),
                "the half is not kept: {text}"
            );
        });
    });
}
/// The same when the end falls inside a tool call, which Chat Completions reports as a finished one.
#[test]
fn a_file_write_cut_in_half_is_not_called_broken_json() {
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            server.enqueue_response("/v1/chat/completions", cut_write_sse(16_383));
            server.enqueue_response("/v1/chat/completions", stop_sse("done in parts"));
            let actor = salvage_test_actor_with_context(&server, 0, 16_384).await;
            run_prompt(&actor, "cut-write")
                .await
                .expect("the turn goes on after a cut file write");
            assert_eq!(
                server.request_count_for("/v1/chat/completions"),
                2,
                "nothing to condense at 9,000 of 16,384, so no summary is asked for"
            );
            let text = conversation_text(&actor).await;
            assert!(text.contains(CUT_MARKER), "{text}");
            assert!(
                !text.contains("half_a_file"),
                "the half is not kept: {text}"
            );
            assert!(!text.contains("invalid JSON"), "{text}");
        });
    });
}
/// Minutes of writing are not thrown away for a half line at the end: a new file gets its whole lines, and the model is told where they stop.
#[test]
fn the_whole_lines_of_a_cut_new_file_are_sent_on() {
    block_on_session(|| {
        current_thread_local(async {
            let dir = tempfile::tempdir().unwrap();
            let lines: String = (1..=30).map(|n| format!("row_{n}\n")).collect();
            let path = serde_json::json!(dir.path().join("new.py")).to_string();
            let content = serde_json::json!(format!("{lines}half_a_row")).to_string();
            let cut = format!(
                "{{\"file_path\": {path}, \"content\": {}",
                content.strip_suffix('"').unwrap()
            );
            let server = MockInferenceServer::start().await.expect("mock server");
            server.enqueue_response("/v1/chat/completions", cut_call_sse(16_383, &cut));
            // The window is full, so the session is condensed before it goes on.
            server.enqueue_response(
                "/v1/chat/completions",
                stop_sse(&"Summary of prior work. ".repeat(30)),
            );
            server.enqueue_response("/v1/chat/completions", stop_sse("the file goes on"));
            let actor = salvage_test_actor_with_context(&server, 0, 16_384).await;
            // Instructions as long as a real session's; with the tools, the engine counts 9,000 tokens for the prompt.
            // The reply took the other 7,000. Counted as if they were still there, the session is condensed again and again.
            actor.chat_state_handle.replace_conversation(vec![
                xai_grok_sampling_types::ConversationItem::system("instruct ".repeat(1_000)),
            ]);
            run_prompt(&actor, "cut-new-file")
                .await
                .expect("the turn goes on after a cut file write");
            let sent: Vec<String> = server
                .request_bodies()
                .iter()
                .map(|body| body.to_string())
                .collect();
            assert_eq!(sent.len(), 3, "{sent:#?}");
            assert!(sent[1].contains("30 lines for"), "{}", sent[1]);
            assert!(!sent[1].contains("half_a_row"), "{}", sent[1]);
            // What it is told after condensing begins with how to go on, not with a cut reply.
            assert!(sent[2].contains("long file to write"), "{}", sent[2]);
            // It is not asked for again.
            assert!(!sent.iter().any(|body| body.contains(CUT_AND_DROPPED)));
            assert!(conversation_text(&actor).await.contains("the file goes on"));
        });
    });
}
/// A model that never keeps its reply short comes to an end, with the error that says why.
#[test]
fn a_reply_cut_three_times_in_a_row_fails_the_turn() {
    block_on_session(|| {
        current_thread_local(async {
            for cut_in_a_tool_call in [false, true] {
                let server = MockInferenceServer::start().await.expect("mock server");
                for _ in 0..4 {
                    let reply = if cut_in_a_tool_call {
                        cut_write_sse(16_383)
                    } else {
                        length_sse("one, two, three,")
                    };
                    server.enqueue_response("/v1/chat/completions", reply);
                }
                let actor = salvage_test_actor_with_context(&server, 0, 16_384).await;
                let err = run_prompt(&actor, "cut-always")
                    .await
                    .expect_err("a third cut reply fails the turn");
                assert!(
                    crate::sampling::error::is_max_tokens_turn_error(&err),
                    "{err:?}"
                );
                assert_eq!(server.request_count_for("/v1/chat/completions"), 3);
            }
        });
    });
}
/// A large window keeps what it had: a cut call comes back as arguments that do not parse.
#[test]
fn a_cut_tool_call_in_a_large_window_is_left_as_it_was() {
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            server.enqueue_response("/v1/chat/completions", cut_write_sse(16_383));
            server.enqueue_response("/v1/chat/completions", stop_sse("all right"));
            let actor = salvage_test_actor(&server).await;
            run_prompt(&actor, "cut-large")
                .await
                .expect("the turn ends");
            let text = conversation_text(&actor).await;
            assert!(!text.contains(CUT_MARKER), "{text}");
        });
    });
}
/// Terminal error whose metadata reports a tiny context window.
/// The overflow heuristic compares the token estimate to that window, so it fires for any nonempty history.
fn error_with_tiny_window(
    kind: xai_grok_sampler::SamplingErrorKind,
    status_code: u16,
) -> xai_grok_sampler::SamplingErrorInfo {
    xai_grok_sampler::SamplingErrorInfo {
        kind,
        status_code: Some(status_code),
        message: "terminal failure".to_string(),
        should_retry: None,
        error_code: None,
        is_retryable: false,
        retry_after_secs: None,
        model_metadata: Some(xai_grok_sampling_types::ResponseModelMetadata {
            context_window: Some(1),
            max_completion_tokens: None,
            models_etag: None,
            prompt_tokens: None,
        }),
        empty_response_context: None,
        doom_loop_triggers: None,
        doom_loop_aborted_at_chunk: None,
        credential: xai_grok_sampling_types::SentCredential::Unknown,
    }
}
/// A rate-limited terminal error mid-continuation keeps its terminal arm even when the estimate exceeds the reported window.
/// The quiet truncated-complete arm is only for overflows and empty caps, never for kinds naming a non-overflow cause.
#[test]
fn rate_limit_mid_continuation_stays_terminal() {
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            let actor = salvage_test_actor(&server).await;
            actor.chat_state_handle.push_user_message(
                xai_grok_sampling_types::ConversationItem::user(
                    "enough history that the token estimate clears the tiny window",
                ),
            );
            let error =
                error_with_tiny_window(xai_grok_sampler::SamplingErrorKind::RateLimited, 429);
            let Err(err) = actor
                .handle_sampling_failure(
                    error,
                    0,
                    transient_state(0, true),
                    true,
                    TurnParkState::Fresh,
                )
                .await
            else {
                panic!("a mid-salvage rate limit is still terminal");
            };
            assert_eq!(
                i32::from(err.code),
                crate::sampling::error::RATE_LIMITED_ERROR_CODE,
                "must take the rate-limited arm, not the quiet truncated-complete arm: {err:?}"
            );
        });
    });
}
/// A genuine context overflow mid-continuation completes the turn truncated even while auto-compaction is sticky-suppressed.
/// The overflow signal must not depend on the compaction gate.
#[test]
fn suppressed_overflow_mid_continuation_still_completes_truncated() {
    block_on_session(|| {
        current_thread_local(async {
            let server = MockInferenceServer::start().await.expect("mock server");
            let actor = salvage_test_actor(&server).await;
            actor.chat_state_handle.push_user_message(
                xai_grok_sampling_types::ConversationItem::user(
                    "enough history that the token estimate clears the tiny window",
                ),
            );
            actor.compaction.auto_compact_suppressed.store(
                crate::session::compaction_config::SUPPRESS_STICKY,
                std::sync::atomic::Ordering::Relaxed,
            );
            let error = error_with_tiny_window(xai_grok_sampler::SamplingErrorKind::Api, 500);
            let Err(err) = actor
                .handle_sampling_failure(
                    error,
                    0,
                    transient_state(0, true),
                    true,
                    TurnParkState::Fresh,
                )
                .await
            else {
                panic!("the quiet arm returns the typed error");
            };
            assert!(
                crate::sampling::error::is_max_tokens_turn_error(&err),
                "the turn loop needs the max-tokens marker to complete truncated: {err:?}"
            );
            let cause = err
                .data
                .as_ref()
                .and_then(|d| d.get(crate::sampling::error::SALVAGE_CAUSE_KEY))
                .and_then(|v| v.as_str());
            assert_eq!(
                cause,
                Some(crate::sampling::error::SALVAGE_CAUSE_OVERFLOW),
                "an over-window failure is the overflow population"
            );
        });
    });
}
/// Messages-backend SSE: text and a completed `tool_use` block, terminated `stop_reason: "max_tokens"`.
/// Only this backend delivers `Length` with tool calls to the turn loop.
/// Chat Completions rewrites the stop reason to `ToolCalls` at the stream layer.
fn messages_length_with_tool_call_sse(
    call_id: &str,
    name: &str,
    arguments: &str,
) -> ScriptedResponse {
    let events = vec![
        serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_len_tools", "type": "message", "role": "assistant",
                "content": [], "model": "test", "stop_reason": null,
                "usage": {
                    "input_tokens": 10, "output_tokens": 0,
                    "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0
                }
            }
        }),
        serde_json::json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}
        }),
        serde_json::json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": "recording the todo"}
        }),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({
            "type": "content_block_start", "index": 1,
            "content_block": {"type": "tool_use", "id": call_id, "name": name, "input": {}}
        }),
        serde_json::json!({
            "type": "content_block_delta", "index": 1,
            "delta": {"type": "input_json_delta", "partial_json": arguments}
        }),
        serde_json::json!({"type": "content_block_stop", "index": 1}),
        serde_json::json!({
            "type": "message_delta",
            "delta": {"stop_reason": "max_tokens"},
            "usage": {"output_tokens": 5, "input_tokens": 10}
        }),
        serde_json::json!({"type": "message_stop"}),
    ];
    ScriptedResponse::sse(
        events
            .into_iter()
            .map(|e| SseEvent::data(e.to_string()))
            .collect(),
    )
}
/// Messages SSE: plain text terminated `stop_reason: "end_turn"`.
fn messages_stop_sse(text: &str) -> ScriptedResponse {
    let events = vec![
        serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_stop", "type": "message", "role": "assistant",
                "content": [], "model": "test", "stop_reason": null,
                "usage": {
                    "input_tokens": 10, "output_tokens": 0,
                    "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0
                }
            }
        }),
        serde_json::json!({
            "type": "content_block_start", "index": 0,
            "content_block": {"type": "text", "text": ""}
        }),
        serde_json::json!({
            "type": "content_block_delta", "index": 0,
            "delta": {"type": "text_delta", "text": text}
        }),
        serde_json::json!({"type": "content_block_stop", "index": 0}),
        serde_json::json!({
            "type": "message_delta",
            "delta": {"stop_reason": "end_turn"},
            "usage": {"output_tokens": 5, "input_tokens": 10}
        }),
        serde_json::json!({"type": "message_stop"}),
    ];
    ScriptedResponse::sse(
        events
            .into_iter()
            .map(|e| SseEvent::data(e.to_string()))
            .collect(),
    )
}
