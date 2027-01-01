//! Length-salvage policy: budget resolution, the continue reminder, and the per-turn continue/exhaust state machine.

use super::*;
use crate::extensions::notification::SessionUpdate as XaiSessionUpdate;
use crate::session::helpers::session_compact::is_small_window;
use xai_grok_sampling_types::ToolCall;

/// Matches the agent implementation's `MAX_RETRY_ITERATIONS`.
const CURSOR_LENGTH_CONTINUE_BUDGET: u32 = 5;

const DEFAULT_LENGTH_CONTINUE_BUDGET: u32 = 2;

/// This reminder is injected once per turn on the first continue, wrapped in `SessionActor::reminder_wrapper_tag`.
/// The trailing clause keeps a stranded copy from hijacking the user's next prompt.
pub(super) const LENGTH_CONTINUE_REMINDER_BODY: &str = "Your previous response exceeded the output token \
     limit and was cut off. Continue from exactly where it stopped — or if a newer user \
     message follows this note, answer that instead.";

/// Pure form of [`SessionActor::length_salvage_budget`].
/// Kill switches are absolute and outrank every tier, including the always-on cursor one: an explicit `GROK_LENGTH_SALVAGE=0` locally, and the remote `length_salvage_budget = 0` fleet-wide.
/// Otherwise the precedence is cursor, then env opt-in, then remote budget, then off.
pub(super) fn resolve_length_salvage_budget(
    is_cursor: bool,
    env: Option<bool>,
    remote: Option<u32>,
) -> Option<u32> {
    if env == Some(false) || remote == Some(0) {
        return None;
    }
    if is_cursor {
        return Some(CURSOR_LENGTH_CONTINUE_BUDGET);
    }
    if env == Some(true) {
        return Some(DEFAULT_LENGTH_CONTINUE_BUDGET);
    }
    remote
}

/// How many replies in a row may run into the end of a small window before the turn fails.
/// The first gets room and advice, the second the advice again.
pub(crate) const CUT_REPLY_RETRIES: u32 = 2;

/// How many in one prompt, so a model that never keeps its replies short comes to an end.
pub(crate) const CUT_REPLIES_PER_PROMPT: u32 = 8;

/// Condensing before the next try gives room back only when this much of the window is taken.
/// Under it, the window holds little more than the instructions and the tools.
const CUT_REPLY_CONDENSE_PERCENT: u64 = 70;

/// The reply took the last of a small window: its tokens and the prompt's fill it.
/// The engine stops within a token or two of the end; a twentieth leaves room for a count that differs a little.
pub(super) fn ran_into_the_end(total_tokens: u64, context_window: u64) -> bool {
    is_small_window(context_window) && total_tokens >= context_window - context_window / 20
}

/// A tool call that stops in the middle of its arguments.
/// Chat Completions reports it as a finished one (`ToolCalls`), whatever ended the reply.
pub(super) fn has_cut_tool_call(tool_calls: &[ToolCall]) -> bool {
    tool_calls.iter().any(|call| {
        !call.arguments.trim().is_empty()
            && serde_json::from_str::<serde::de::IgnoredAny>(&call.arguments)
                .is_err_and(|e| e.is_eof())
    })
}

/// Fewer whole lines than this are not worth keeping from a cut call.
const KEPT_LINES_MIN: usize = 10;

/// What is left of a cut call that was writing a file: its whole lines, as a call that is complete.
#[derive(Debug, PartialEq)]
pub(super) struct KeptLines {
    pub path: String,
    pub arguments: String,
    pub lines: usize,
}

/// The whole lines of a file write that ran into the end of the window.
/// On a slow computer the cut reply is minutes of work, and a small model asked for less often sends the whole file again.
///
/// Only where half of it does no harm: a file that is not there yet, or lines added after the end of one that is.
/// Half a rewrite of a file, or half an edit inside one, would leave it broken. `read` gives the text of a file, or `None` when there is none.
pub(super) fn whole_lines_of_a_cut_write(
    call: &ToolCall,
    read: impl Fn(&str) -> Option<String>,
) -> Option<KeptLines> {
    let raw = call.arguments.as_ref();
    let end = raw.rmatch_indices("\\n").map(|(at, _)| at).find(|at| {
        // `\\n` is a backslash and an n, not the end of a line.
        let slashes = raw[..*at].bytes().rev().take_while(|b| *b == b'\\').count();
        slashes % 2 == 0
    })?;
    let mut fields: std::collections::BTreeMap<String, String> =
        serde_json::from_str(&format!("{}\"}}", &raw[..end])).ok()?;
    let path = fields.get("file_path")?.clone();
    let there = read(&path);
    let lines = match (
        fields.get("content"),
        fields.get("old_string"),
        fields.get("new_string"),
    ) {
        (Some(content), None, None) if there.is_none() => content.lines().count(),
        (None, Some(old), Some(new)) => {
            let at_the_end = !old.trim().is_empty()
                && new.starts_with(old.as_str())
                && there?.trim_end().ends_with(old.trim_end());
            if !at_the_end {
                return None;
            }
            new[old.len()..]
                .lines()
                .filter(|line| !line.is_empty())
                .count()
        }
        _ => return None,
    };
    if let Some(content) = fields.get_mut("content") {
        content.push('\n');
    }
    (lines >= KEPT_LINES_MIN).then(|| KeptLines {
        arguments: serde_json::json!(fields).to_string(),
        path,
        lines,
    })
}

/// What the model is told after the whole lines of its cut call were sent on.
pub(super) fn kept_lines_reminder(kept: &KeptLines, room_tokens: u64) -> String {
    format!(
        "Your last call was cut off because it was too long for the room left. Only its whole lines were sent on: {} lines for {}. \
         What came after them is not in the file. If more belongs in it, add that with an edit after its last line, at most {} lines in each call. \
         Writing the file again replaces everything in it.",
        kept.lines,
        kept.path,
        lines_in_a_part(room_tokens)
    )
}

/// Half the room for one call, at about 40 tokens a line: a line of code with a comment takes that many.
fn lines_in_a_part(room_tokens: u64) -> u64 {
    (room_tokens / 80).clamp(20, 100) / 10 * 10
}

/// How to write a long file with this much room left.
/// It speaks of the file that is there first: told only to "write the first lines", a model starts a half-written file again and loses what it had.
pub(super) fn parts_advice(room_tokens: u64) -> String {
    let lines = lines_in_a_part(room_tokens);
    format!(
        "If you have a long file to write, send it in parts of {lines} lines or fewer, one part in each call. \
         If the file is already there, keep what is in it: read its last lines and add only what is missing with an edit. \
         Writing the file again replaces everything in it. \
         If it is not there yet, write the first part, then add each next part with an edit."
    )
}

/// How many of the files a session wrote are named after condensing: the ones it wrote last.
const FILES_NAMED: usize = 3;
/// A file over this size is named without its length and its end.
const FILE_READ_MAX_BYTES: u64 = 2_000_000;

/// One line on each file the session wrote last: how long it is and how it ends, read from the disk.
/// A small model's own summary gets this wrong in both directions, and it then stops half way or starts the file again.
pub(super) fn written_files_on_disk(
    cwd: &std::path::Path,
    paths: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut files: Vec<_> = paths
        .into_iter()
        .filter_map(|path| {
            let meta = std::fs::metadata(cwd.join(&path)).ok()?;
            meta.is_file()
                .then(|| (meta.modified().ok(), meta.len(), path))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    files
        .into_iter()
        .take(FILES_NAMED)
        .map(|(_, bytes, path)| {
            let text = (bytes <= FILE_READ_MAX_BYTES)
                .then(|| std::fs::read_to_string(cwd.join(&path)).ok())
                .flatten();
            let Some(text) = text else {
                return format!("- {path}: {bytes} bytes");
            };
            match text.lines().rfind(|line| !line.trim().is_empty()) {
                Some(last) => {
                    let end: String = last.chars().take(160).collect();
                    format!(
                        "- {path}: {} lines, ending with: {end}",
                        text.lines().count()
                    )
                }
                None => format!("- {path}: empty"),
            }
        })
        .collect()
}

/// The files the session read last and did not write itself, as far as they are still there.
pub(super) fn read_files_out_of_view(
    cwd: &std::path::Path,
    read: &[String],
    written: &std::collections::BTreeSet<String>,
) -> Vec<String> {
    read.iter()
        .rev()
        .filter(|path| !written.contains(*path) && cwd.join(path).is_file())
        .take(FILES_NAMED)
        .cloned()
        .collect()
}

/// Condensing takes the text of every file that was read. Not told so, a model goes on writing what a file said as if it still saw it, and makes it up.
fn read_again_before_use(files: &[String]) -> String {
    format!(
        "read the part you need of {} again: what it says is no longer in front of you, and it must not be made up.",
        files.join(" or ")
    )
}

/// The request stands word for word above the summary, and a small model starts it over from its first step although the summary has every answer.
/// Seen with five files to read: all five were read again after each condensing, which filled the window again, and the values went missing from the later summaries.
/// The files it wrote are named as they are on disk: a small model's summary can call a half-written one finished.
fn not_a_new_request(files: &[String]) -> String {
    let on_disk = if files.is_empty() {
        String::new()
    } else {
        format!(
            "The files you wrote, as they are on disk now, which counts more than the summary:\n{}\n",
            files.join("\n")
        )
    };
    format!(
        "The request above is not new: you have already worked on it, and the summary says what came of that. {on_disk}\
         What the summary gives as found or done holds: use it, and do not read or do it again. \
         If everything that was asked for is there, give your answer now. \
         If not, go on with what is still missing, and read only what you need for that. \
         Give no value that neither the summary nor a file in front of you gives."
    )
}

/// What a small window is told after condensing, once a reply in it was cut.
/// It is the last thing the model reads, so it must not sound like a new order: told only how to write a long file, a model whose file is finished writes it again.
/// For the same reason, reading again is only spoken of for what is missing.
pub(super) fn go_on_after_condensing(
    files: &[String],
    out_of_view: &[String],
    room_tokens: u64,
) -> String {
    if files.is_empty() {
        let mut told = parts_advice(room_tokens);
        if !out_of_view.is_empty() {
            told.push_str(" Before you write anything taken from a file you read earlier, ");
            told.push_str(&read_again_before_use(out_of_view));
        }
        return told;
    }
    let (first, then) = if out_of_view.is_empty() {
        (String::new(), "Make")
    } else {
        (
            format!("First {} ", read_again_before_use(out_of_view)),
            "Then make",
        )
    };
    format!(
        "The request above is not new: it has been worked on for a while. \
         What is on disk now, read just before this note:\n{}\n\
         This counts more than the summary. If everything asked for is there, say so and stop. \
         If not, add only what is missing. {first}{then} an edit that finds that last line and puts the new lines after it, at most {} lines in each call. \
         Writing the file again replaces everything in it.",
        files.join("\n"),
        lines_in_a_part(room_tokens)
    )
}

/// What the model is told in place of its cut reply.
/// Told only that its JSON is broken, a model writes the same long file again, with less room each time.
/// This one is an order, for the next call: "if you have a long file to write" was read over, and the whole file came again.
pub(super) fn cut_reply_reminder(room_tokens: u64, attempt: u32) -> String {
    let lines = lines_in_a_part(room_tokens);
    let (again, lines) = if attempt > 1 {
        (
            "This is the second time in a row. ",
            (lines / 20 * 10).max(20),
        )
    } else {
        ("", lines)
    };
    format!(
        "Your last reply was cut off because it was too long for the room left, and none of it was kept. \
         Nothing it wrote or called was carried out; what earlier calls did is still there. \
         {again}Keep your thinking short. \
         Your next call may hold at most {lines} lines of a file, and ends there. \
         If the file is already there, keep what is in it: read its last lines and add only what is missing with an edit. \
         Writing it again replaces everything in it. \
         If it is not there yet, write only its first {lines} lines. \
         Each next part is added with an edit, in a call of its own."
    )
}

impl SessionActor {
    /// The context window, when it is a small one.
    pub(super) async fn small_window(&self) -> Option<u64> {
        let config = self.chat_state_handle.get_sampling_config().await?;
        let window = config.context_window.get();
        is_small_window(window).then_some(window)
    }

    /// Put the whole lines of a cut file write in the place of the call that was cut, when there are any to keep.
    pub(super) fn keep_whole_lines(
        &self,
        response: &mut xai_grok_sampling_types::ConversationResponse,
    ) -> Option<KeptLines> {
        let cwd = self.tool_context.cwd.as_path();
        let display_cwd = self.display_cwd.get().map(std::path::Path::new);
        let call = response.assistant_mut()?.tool_calls.last_mut()?;
        if !has_cut_tool_call(std::slice::from_ref(call)) {
            return None;
        }
        let kept = whole_lines_of_a_cut_write(call, |path| {
            let path = xai_grok_tools::types::resources::resolve_model_path(cwd, display_cwd, path);
            // A file that is there but cannot be read as text is still there.
            path.exists()
                .then(|| std::fs::read_to_string(&path).unwrap_or_default())
        })?;
        call.arguments = kept.arguments.as_str().into();
        self.compaction
            .reply_was_cut
            .store(true, std::sync::atomic::Ordering::Relaxed);
        xai_grok_telemetry::unified_log::info(
            "shell.turn.cut_write_kept",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({ "lines": kept.lines })),
        );
        Some(kept)
    }

    /// Get ready to ask again after a reply that ran into the end of a small window: say so, give room back when there is any to give, and tell the model to send less.
    pub(super) async fn make_room_after_cut_reply(
        self: &Arc<Self>,
        attempt: u32,
        context_window: u64,
    ) -> Result<(), acp::Error> {
        let taken = self.chat_state_handle.get_estimated_total_tokens().await;
        xai_grok_telemetry::unified_log::info(
            "shell.turn.cut_reply",
            Some(self.session_info.id.0.as_ref()),
            Some(serde_json::json!({
                "attempt": attempt,
                "max_attempts": CUT_REPLY_RETRIES,
                "tokens_taken": taken,
                "context_window": context_window,
            })),
        );
        self.send_xai_notification(XaiSessionUpdate::RetryState(
            crate::extensions::notification::RetryState::Retrying {
                attempt,
                max_retries: CUT_REPLY_RETRIES,
                reason: "The reply was too long for the room left".to_string(),
                error_type: Some(
                    xai_grok_sampler::SamplingErrorKind::MaxTokensTruncation
                        .as_ref()
                        .to_string(),
                ),
            },
        ))
        .await;
        // This says it below, with the reason.
        self.compaction
            .reply_was_cut
            .store(false, std::sync::atomic::Ordering::Relaxed);
        if taken * 100 >= context_window * CUT_REPLY_CONDENSE_PERCENT
            && !self.compaction.is_suppressed()
        {
            let trigger_info = compaction::AutoCompactTriggerInfo {
                tokens_used: taken,
                context_window,
                percentage: xai_token_estimation::usage_percentage_u8(taken, context_window),
                reason_override: None,
            };
            if let Err(e) = self.run_compact_only(trigger_info, false).await {
                if Self::is_auth_compact_error(&e) {
                    return Err(self.surface_compact_auth_failure(e).await);
                }
                // The advice alone can still be enough.
                tracing::warn!(error = %e, "condensing after a cut reply failed");
            }
        }
        let taken = self.chat_state_handle.get_estimated_total_tokens().await;
        self.push_system_reminder(&cut_reply_reminder(
            context_window.saturating_sub(taken),
            attempt,
        ));
        self.compaction
            .reply_was_cut
            .store(true, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// The last thing a small window is told after condensing: that the request is not new, and what it was told after a cut reply.
    /// Condensing drops the advice after a cut reply, and the model then sends the whole file at once again: say it again, with how far the files on disk go.
    pub(crate) async fn go_on_note_after_condensing(&self, worked_on: bool) {
        let cut = self
            .compaction
            .reply_was_cut
            .load(std::sync::atomic::Ordering::Relaxed);
        if !cut && !worked_on {
            return;
        }
        let Some(window) = self.small_window().await else {
            return;
        };
        let cwd = self.tool_context.cwd.as_path();
        let written = self.chat_state_handle.get_agent_edited_paths().await;
        let out_of_view =
            read_files_out_of_view(cwd, &self.compaction.files_read.borrow(), &written);
        // A message the person has just sent is not about the files written before it.
        let files = if worked_on {
            written_files_on_disk(cwd, written)
        } else {
            Vec::new()
        };
        // With a file it wrote, the note after a cut reply says itself that the request is not new.
        if worked_on && (!cut || files.is_empty()) {
            self.push_system_reminder(&not_a_new_request(&files));
        }
        if cut {
            let taken = self.chat_state_handle.get_estimated_total_tokens().await;
            self.push_system_reminder(&go_on_after_condensing(
                &files,
                &out_of_view,
                window.saturating_sub(taken),
            ));
        }
    }

    /// `Some(budget)` salvages Length truncations (partial commit and bounded continues); `None` hard-fails.
    /// Always on when [`SessionActor::is_cursor_agent`]; otherwise the `GROK_LENGTH_SALVAGE` env var (debug override), then the `length_salvage_budget` remote setting.
    pub(super) fn length_salvage_budget(&self) -> Option<u32> {
        resolve_length_salvage_budget(
            self.is_cursor_agent(),
            xai_grok_config::env_bool("GROK_LENGTH_SALVAGE"),
            self.length_salvage_remote_budget,
        )
    }
}

/// The turn loop's next step for a `Length`-stopped response.
pub(super) enum SalvageStep {
    /// Retry the step; inject the once-per-turn reminder when set.
    Continue { inject_reminder: bool },
    /// Budget just ran out: log once, then complete the turn truncated.
    Exhaust,
    /// Only the truncation mark (already exhausted, or salvage disabled).
    None,
}

/// Per-turn Length-salvage state.
pub(super) struct LengthSalvage {
    budget: Option<u32>,
    continues: u32,
    /// True while the next sample is a salvage continuation; cleared when its response arrives.
    awaiting_continuation: bool,
    /// Set while the next continue should inject the reminder; cleared on injection (the reminder stays in context for the rest of the run).
    /// Set again at an answer boundary so a second truncation run in the same prompt gets its own cue.
    reminder_armed: bool,
    /// The latest answer is known to be cut off, so the turn reports `MaxTokens` and the TodoGate disengages.
    /// Cleared at a round boundary (stop-hook feedback, goal directive, recovery prompt).
    /// A fresh round that finishes the cut work cleanly reports `EndTurn`.
    truncated: bool,
    /// Sticky for the whole prompt: the exhaustion event fires once even when later rounds spend the already-empty budget again.
    exhaustion_reported: bool,
}

impl LengthSalvage {
    pub(super) fn new(budget: Option<u32>) -> Self {
        Self {
            // `Some(0)` is the rollout flag's explicit off switch
            budget: budget.filter(|b| *b > 0),
            continues: 0,
            awaiting_continuation: false,
            reminder_armed: true,
            truncated: false,
            exhaustion_reported: false,
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.budget.is_some()
    }

    pub(super) fn budget(&self) -> u32 {
        self.budget.unwrap_or(0)
    }

    pub(super) fn continues(&self) -> u32 {
        self.continues
    }

    /// True once any continue ran: the answer spans multiple segments.
    pub(super) fn any_continues(&self) -> bool {
        self.continues > 0
    }

    pub(super) fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// True while a salvage continuation is in flight (its response has not arrived), so its failure can complete the turn instead of erroring.
    pub(super) fn awaiting_continuation(&self) -> bool {
        self.awaiting_continuation
    }

    /// The in-flight sample produced a response (or its slot was abandoned).
    pub(super) fn response_arrived(&mut self) {
        self.awaiting_continuation = false;
    }

    /// An answer boundary (a tool step or a failed continuation) ended the current run.
    /// A later truncation starts a new run and gets its own reminder; the previous one is stale or fell out of context.
    pub(super) fn step_boundary(&mut self) {
        self.reminder_armed = true;
    }

    /// A round boundary (stop-hook feedback, goal directive, recovery prompt, drained interjection) starts a fresh answer.
    /// Clearing the mark lets a round that finishes the cut work cleanly report `EndTurn` and re-engage the TodoGate.
    /// The budget stays spent and `exhaustion_reported` stays set.
    pub(super) fn round_boundary(&mut self) {
        self.step_boundary();
        self.truncated = false;
    }

    /// Advance the state machine for a `Length`-stopped response.
    pub(super) fn on_length_stop(&mut self) -> SalvageStep {
        if self.continues < self.budget() {
            self.continues += 1;
            self.awaiting_continuation = true;
            let inject_reminder = self.reminder_armed;
            self.reminder_armed = false;
            return SalvageStep::Continue { inject_reminder };
        }
        // Report once per prompt; a leaked Length with salvage off is not an exhaustion
        let report_exhaustion = !self.exhaustion_reported && self.enabled();
        self.truncated = true;
        self.exhaustion_reported = true;
        if report_exhaustion {
            SalvageStep::Exhaust
        } else {
            SalvageStep::None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(arguments: &str) -> ToolCall {
        ToolCall {
            id: std::sync::Arc::<str>::from("call"),
            name: "write".to_string(),
            arguments: std::sync::Arc::<str>::from(arguments),
        }
    }

    #[test]
    fn only_a_reply_that_filled_a_small_window_ran_into_its_end() {
        assert!(ran_into_the_end(16_383, 16_384));
        assert!(ran_into_the_end(32_000, 32_768));
        assert!(
            !ran_into_the_end(13_900, 16_384),
            "a cap well before the end"
        );
        assert!(
            !ran_into_the_end(131_072, 131_072),
            "large windows are left as they were"
        );
    }

    #[test]
    fn a_tool_call_that_stops_in_the_middle_is_a_cut_one() {
        assert!(has_cut_tool_call(&[
            call("{}"),
            call("{\"path\": \"a.py\", \"content\": \"def f(")
        ]));
        assert!(!has_cut_tool_call(&[
            call("{\"path\": \"a.py\"}"),
            call("")
        ]));
        // Two objects in one call, or a slip in the middle: broken, not cut.
        assert!(!has_cut_tool_call(&[call("{\"a\": 1}{\"a\": 2}")]));
        assert!(!has_cut_tool_call(&[call("{\"a\": oops}")]));
    }

    #[test]
    fn the_whole_lines_of_a_cut_write_are_kept_where_half_does_no_harm() {
        let part = |from: u32, to: u32| -> String {
            (from..=to).map(|n| format!("row {n} \\ \"x\"\n")).collect()
        };
        // Cut in the middle of a line, as the engine sends it: the JSON is not closed.
        let cut = |fields: &[(&str, &str)]| {
            let whole = serde_json::to_string(
                &fields
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<indexmap::IndexMap<_, _>>(),
            )
            .unwrap();
            call(whole.strip_suffix("\"}").unwrap())
        };
        let arguments = |kept: &KeptLines| -> serde_json::Value {
            serde_json::from_str(&kept.arguments).expect("a complete call")
        };

        let text = format!("{}row 13 \\", part(1, 12));
        let new_file = cut(&[("file_path", "a.py"), ("content", &text)]);
        assert!(has_cut_tool_call(std::slice::from_ref(&new_file)));
        let kept = whole_lines_of_a_cut_write(&new_file, |_| None).expect("a new file");
        assert_eq!((kept.path.as_str(), kept.lines), ("a.py", 12));
        assert_eq!(arguments(&kept)["content"], part(1, 12));
        // It is there already: half of it would take the other half away.
        assert_eq!(
            whole_lines_of_a_cut_write(&new_file, |_| Some(String::new())),
            None
        );
        // Too little to be worth it.
        let short = cut(&[("file_path", "a.py"), ("content", "one\ntwo\nthr")]);
        assert_eq!(whole_lines_of_a_cut_write(&short, |_| None), None);

        let there = part(1, 12);
        let last = there.lines().last().unwrap();
        let more = format!("{last}\n{}row 3", part(13, 32));
        let added = cut(&[
            ("file_path", "a.py"),
            ("old_string", last),
            ("new_string", &more),
        ]);
        let kept = whole_lines_of_a_cut_write(&added, |_| Some(there.clone())).expect("added");
        assert_eq!(kept.lines, 20);
        let new = arguments(&kept)["new_string"].as_str().unwrap().to_string();
        assert!(new.starts_with(last) && new.ends_with("row 32 \\ \"x\""));
        // The same edit in the middle of the file.
        let longer = format!("{there}the rest\n");
        assert_eq!(
            whole_lines_of_a_cut_write(&added, |_| Some(longer.clone())),
            None
        );
        // The end of a line that is written with a backslash and an n is not the end of a line.
        let one_line = "a\\n".repeat(40);
        let no_lines = cut(&[("file_path", "a.py"), ("content", &one_line)]);
        assert_eq!(whole_lines_of_a_cut_write(&no_lines, |_| None), None);
    }

    #[test]
    fn the_advice_fits_the_room() {
        for (room, attempt, lines) in [
            (0, 1, 20),
            (4_900, 1, 60),
            (60_000, 1, 100),
            // Cut again: half as much.
            (0, 2, 20),
            (5_900, 2, 30),
            (60_000, 2, 50),
        ] {
            let told = cut_reply_reminder(room, attempt);
            assert!(
                told.contains(&format!("at most {lines} lines")),
                "{room} {attempt}: {told}"
            );
            assert_eq!(told.contains("second time"), attempt == 2);
        }
        assert!(parts_advice(4_900).contains("parts of 60 lines"));
    }

    #[test]
    fn after_condensing_the_files_on_disk_say_how_far_the_work_is() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("catalog.py"), "ITEMS = {}\nlast = 1\n\n").unwrap();
        std::fs::write(dir.path().join("empty.py"), "").unwrap();
        let written = ["catalog.py", "empty.py", "deleted.py"].map(String::from);
        let files = written_files_on_disk(dir.path(), written);
        assert_eq!(files.len(), 2, "a deleted file is not named: {files:?}");
        assert!(files.contains(&"- catalog.py: 3 lines, ending with: last = 1".to_string()));
        assert!(files.contains(&"- empty.py: empty".to_string()));
        let told = go_on_after_condensing(&files, &[], 4_900);
        assert!(told.contains("ending with: last = 1"));
        assert!(told.contains("at most 60 lines"));
        assert!(told.contains("say so and stop"));
        assert_eq!(go_on_after_condensing(&[], &[], 4_900), parts_advice(4_900));
    }

    #[test]
    fn a_request_that_was_worked_on_is_not_started_over() {
        let told = not_a_new_request(&[]);
        assert!(told.contains("is not new") && told.contains("give your answer now"));
        assert!(!told.contains("on disk"));
        let told = not_a_new_request(&["- catalog.py: 3 lines, ending with: last = 1".to_string()]);
        assert!(told.contains("catalog.py: 3 lines") && told.contains("more than the summary"));
    }

    #[test]
    fn after_condensing_the_files_it_read_are_named_as_out_of_view() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["items.txt", "a.md", "b.md", "c.md", "catalog.py"] {
            std::fs::write(dir.path().join(name), "text").unwrap();
        }
        let read = ["items.txt", "a.md", "b.md", "gone.md", "c.md", "catalog.py"].map(String::from);
        let written = std::collections::BTreeSet::from(["catalog.py".to_string()]);
        // Not the file it writes, not a deleted one, and the latest first.
        let named = read_files_out_of_view(dir.path(), &read, &written);
        assert_eq!(named, ["c.md", "b.md", "a.md"]);
        let source = ["items.txt".to_string()];
        let on_disk = ["- catalog.py: 3 lines, ending with: last = 1".to_string()];
        let told = go_on_after_condensing(&on_disk, &source, 4_900);
        let (stop, missing) = told
            .split_once("If not, add only what is missing.")
            .unwrap();
        assert!(!stop.contains("items.txt"));
        assert!(missing.contains("First read the part you need of items.txt again"));
        assert!(missing.contains("Then make an edit"));
        // Nothing written yet: the source is named all the same.
        assert!(go_on_after_condensing(&[], &source, 4_900).contains("of items.txt again"));
    }

    #[test]
    fn cursor_agent_always_gets_the_cursor_budget() {
        assert_eq!(
            resolve_length_salvage_budget(true, None, None),
            Some(CURSOR_LENGTH_CONTINUE_BUDGET)
        );
        assert_eq!(
            resolve_length_salvage_budget(true, Some(true), None),
            Some(CURSOR_LENGTH_CONTINUE_BUDGET),
            "cursor budget wins over the env opt-in"
        );
        assert_eq!(
            resolve_length_salvage_budget(true, None, Some(3)),
            Some(CURSOR_LENGTH_CONTINUE_BUDGET),
            "a nonzero remote budget does not shrink the cursor tier"
        );
    }

    #[test]
    fn explicit_env_false_kills_every_tier() {
        assert_eq!(
            resolve_length_salvage_budget(true, Some(false), None),
            None,
            "the kill switch outranks the always-on cursor tier"
        );
        assert_eq!(
            resolve_length_salvage_budget(false, Some(false), None),
            None
        );
        assert_eq!(
            resolve_length_salvage_budget(false, Some(false), Some(3)),
            None,
            "the env kill outranks a remote budget"
        );
    }

    #[test]
    fn remote_zero_kills_every_tier_including_cursor() {
        assert_eq!(
            resolve_length_salvage_budget(true, None, Some(0)),
            None,
            "the remote kill is the server-side off switch for cursor"
        );
        assert_eq!(resolve_length_salvage_budget(false, None, Some(0)), None);
        assert_eq!(
            resolve_length_salvage_budget(true, Some(true), Some(0)),
            None,
            "the remote kill outranks the env opt-in and the cursor tier"
        );
        assert_eq!(
            resolve_length_salvage_budget(false, Some(true), Some(0)),
            None,
            "the remote kill outranks the env opt-in"
        );
    }

    #[test]
    fn env_override_beats_a_nonzero_remote_budget() {
        assert_eq!(
            resolve_length_salvage_budget(false, Some(true), Some(9)),
            Some(DEFAULT_LENGTH_CONTINUE_BUDGET)
        );
    }

    #[test]
    fn remote_budget_enables_default_agents() {
        assert_eq!(resolve_length_salvage_budget(false, None, Some(3)), Some(3));
    }

    #[test]
    fn env_gate_enables_the_default_budget() {
        assert_eq!(
            resolve_length_salvage_budget(false, Some(true), None),
            Some(2)
        );
    }

    #[test]
    fn disabled_without_cursor_or_env() {
        assert_eq!(resolve_length_salvage_budget(false, None, None), None);
    }

    #[test]
    fn continues_until_budget_then_exhausts_once() {
        let mut s = LengthSalvage::new(Some(2));
        assert!(matches!(
            s.on_length_stop(),
            SalvageStep::Continue {
                inject_reminder: true
            }
        ));
        assert!(matches!(
            s.on_length_stop(),
            SalvageStep::Continue {
                inject_reminder: false
            }
        ));
        assert!(!s.is_truncated());
        assert!(matches!(s.on_length_stop(), SalvageStep::Exhaust));
        assert!(s.is_truncated());
        // Truncation is sticky within the round and exhaustion reports once.
        assert!(matches!(s.on_length_stop(), SalvageStep::None));
        assert!(s.is_truncated());
        assert!(s.any_continues());
    }

    #[test]
    fn round_boundary_clears_the_mark_but_not_the_spent_budget() {
        let mut s = LengthSalvage::new(Some(1));
        assert!(matches!(s.on_length_stop(), SalvageStep::Continue { .. }));
        assert!(matches!(s.on_length_stop(), SalvageStep::Exhaust));
        assert!(s.is_truncated());
        // A stop-hook, goal, or recovery round that finishes the cut work cleanly must report EndTurn again...
        s.round_boundary();
        assert!(!s.is_truncated());
        // ...but the budget stays spent and the exhaustion event stays reported: a new cut re-marks silently
        assert!(matches!(s.on_length_stop(), SalvageStep::None));
        assert!(s.is_truncated());
    }

    #[test]
    fn step_boundary_rearms_the_reminder_for_a_new_run() {
        let mut s = LengthSalvage::new(Some(3));
        assert!(matches!(
            s.on_length_stop(),
            SalvageStep::Continue {
                inject_reminder: true
            }
        ));
        assert!(matches!(
            s.on_length_stop(),
            SalvageStep::Continue {
                inject_reminder: false
            }
        ));
        s.step_boundary();
        assert!(
            matches!(
                s.on_length_stop(),
                SalvageStep::Continue {
                    inject_reminder: true
                }
            ),
            "a second truncation run gets its own reminder"
        );
    }

    #[test]
    fn awaiting_continuation_tracks_the_in_flight_sample() {
        let mut s = LengthSalvage::new(Some(2));
        assert!(!s.awaiting_continuation());
        assert!(matches!(s.on_length_stop(), SalvageStep::Continue { .. }));
        assert!(s.awaiting_continuation());
        s.response_arrived();
        assert!(!s.awaiting_continuation(), "served continuations clear it");
    }

    #[test]
    fn zero_budget_is_explicit_off() {
        let s = LengthSalvage::new(Some(0));
        assert!(!s.enabled(), "Some(0) must not opt requests into salvage");
    }

    #[test]
    fn disabled_leak_marks_truncated_without_exhaustion_report() {
        let mut s = LengthSalvage::new(None);
        assert!(!s.enabled());
        assert!(matches!(s.on_length_stop(), SalvageStep::None));
        assert!(s.is_truncated());
        assert!(!s.any_continues());
    }
}
