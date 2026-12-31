use super::{
    CompactInputStage, SUMMARY_BUDGET_RESERVE_TOKENS, earlier_queries_tokens, fitted_input_budget,
    lossy_input_budget, start_verbatim_compact_turns, summarize_without_tools,
    summary_reserve_tokens, summary_wall_clock_secs,
};
use xai_chat_state::estimate_conversation_tokens;
use xai_grok_sampling_types::ConversationItem;

#[test]
fn fitted_input_budget_subtracts_reserve_and_tools() {
    assert_eq!(
        fitted_input_budget(100_000, 10_000),
        100_000 - SUMMARY_BUDGET_RESERVE_TOKENS - 10_000
    );
}

#[test]
fn start_verbatim_stays_verbatim_when_estimate_fits() {
    let turns = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("hello"),
        ConversationItem::assistant("hi"),
    ];
    let (out, stage) = start_verbatim_compact_turns(turns.clone(), 0, 500_000);
    assert_eq!(stage, CompactInputStage::Verbatim);
    assert_eq!(out.len(), turns.len());
    assert_eq!(
        estimate_conversation_tokens(&out),
        estimate_conversation_tokens(&turns)
    );
}

#[test]
fn start_verbatim_fits_when_estimate_exceeds_budget() {
    let turns = vec![
        ConversationItem::system("sys"),
        ConversationItem::user("x".repeat(200_000)),
    ];
    let window = 50_000;
    let budget = fitted_input_budget(window, 0);
    let (out, stage) = start_verbatim_compact_turns(turns, 0, window);
    assert_eq!(stage, CompactInputStage::VerbatimFitted);
    assert!(estimate_conversation_tokens(&out) <= budget);
}

/// The sizes of a real project session: system message about 2,300 tokens, tool definitions about 5,800.
const SYSTEM_CHARS: usize = 9_000;
const TOOL_TOKENS: u64 = 5_800;

#[test]
fn a_small_window_leaves_room_for_the_conversation() {
    for window in [12_288, 16_384, 32_768, 65_536] {
        let room = fitted_input_budget(window, 0).saturating_sub(SYSTEM_CHARS as u64 / 4);
        assert!(
            room > window / 6,
            "{window}: {room} tokens for the conversation"
        );
        assert!(lossy_input_budget(window, 0) <= fitted_input_budget(window, 0));
    }
    // Larger windows are as they were.
    assert_eq!(lossy_input_budget(200_000, 10_000), 130_000);
}

#[test]
fn tool_definitions_give_way_only_when_a_small_window_cannot_hold_both() {
    assert!(summarize_without_tools(8_000, TOOL_TOKENS, 16_384));
    assert!(!summarize_without_tools(1_500, TOOL_TOKENS, 16_384));
    assert!(!summarize_without_tools(900_000, TOOL_TOKENS, 200_000));
}

/// One large read takes a 16k and a 32k session over the line: the summarizer must still see what was asked and what was read.
#[test]
fn a_full_small_window_is_summarized_from_what_was_said() {
    use xai_grok_sampling_types::ToolCall;
    for (window, read_chars) in [(16_384u64, 21_000usize), (32_768, 76_000)] {
        let turns = vec![
            ConversationItem::system("s".repeat(SYSTEM_CHARS)),
            ConversationItem::user(
                "<user_query>\nonly the backup, no source changes\n</user_query>",
            ),
            ConversationItem::assistant_tool_calls(vec![ToolCall {
                id: "c1".into(),
                name: "read_file".to_string(),
                arguments: "{}".into(),
            }]),
            ConversationItem::tool_result("c1", "r".repeat(read_chars)),
        ];
        assert!(summarize_without_tools(
            estimate_conversation_tokens(&turns),
            TOOL_TOKENS,
            window
        ));
        let (out, _) = start_verbatim_compact_turns(turns, 0, window);
        assert!(
            out.iter()
                .any(|i| i.text_content().contains("only the backup")),
            "{window}: the request is in it"
        );
        let read = out
            .iter()
            .filter(|i| matches!(i, ConversationItem::ToolResult(_)))
            .map(|i| i.text_content().len())
            .sum::<usize>();
        assert!(
            read > read_chars / 2,
            "{window}: {read} of {read_chars} characters read are in it"
        );
        assert!(estimate_conversation_tokens(&out) <= fitted_input_budget(window, 0) + 64);
    }
}

/// Measured 2026-12-30: 18,800 tokens of conversation and 5,500 of tools by the estimate were 32,607 for the model.
#[test]
fn a_small_window_keeps_its_reserve_when_the_text_is_denser_than_the_estimate() {
    assert!(summarize_without_tools(18_800, 5_500, 32_768));
    for window in [16_384, 32_768, 65_536] {
        let real = fitted_input_budget(window, 0) * 4 / 3;
        assert!(real + summary_reserve_tokens(window) <= window);
        assert!(lossy_input_budget(window, 0) < fitted_input_budget(window, 0));
    }
}

#[test]
fn a_small_window_gets_time_to_write_its_summary() {
    assert_eq!(summary_wall_clock_secs(300, 32_768), 1_200);
    assert_eq!(summary_wall_clock_secs(300, 200_000), 300);
    assert_eq!(summary_wall_clock_secs(0, 32_768), 0);
}

#[test]
fn a_small_window_asks_for_a_short_summary() {
    use crate::session::helpers::session_compact::{
        build_compaction_prompt, build_compaction_prompt_for_window,
    };
    let small = build_compaction_prompt_for_window(None, false, 16_384);
    assert!(small.contains("under 900 words"));
    assert!(!small.contains("few thousand words"));
    assert!(small.contains("Do NOT copy the content of a file"));
    assert!(!small.contains("include full snippets"));
    let unfinished = small
        .find("name what is left under Pending Tasks")
        .expect("a small window is told to name what is left");
    assert!(unfinished < small.find("Do NOT call or use any tools").unwrap());
    assert_eq!(
        build_compaction_prompt_for_window(None, false, 200_000),
        build_compaction_prompt(None, false)
    );
}

#[test]
fn a_small_window_carries_the_earlier_requests_over_a_summary() {
    assert_eq!(earlier_queries_tokens(16_384), 1_024);
    assert_eq!(earlier_queries_tokens(32_768), 2_048);
    assert_eq!(earlier_queries_tokens(200_000), 0);
}
