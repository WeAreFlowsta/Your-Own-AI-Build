//! OpenCode `write` tool — writes entire file contents to disk.
//!
//! Creates parent directories as needed and emits `FileWritten` notifications.

use crate::notification::types::FileWritten;

use crate::types::output::{
    SearchReplaceEditContextInformation, SearchReplaceEditDetail, SearchReplaceEditsApplied,
    SearchReplaceOutput,
};
use crate::types::requirements::Expr;
#[allow(unused_imports)]
use crate::types::resources::{
    Cwd, DisplayCwd, FileSystem, NotificationHandle, SharedResources, resolve_model_path,
};
use crate::types::tool::{ToolKind, ToolNamespace};

// ─── Description ─────────────────────────────────────────────────────

const DESCRIPTION: &str = r#"Create or overwrite a file.

- Writing to an existing path replaces the file${%- if tools.by_kind.read %} — read it first with the ${{ tools.by_kind.read }} tool${%- endif %}.
- Parent directories are created for you."#;

// ─── Input ───────────────────────────────────────────────────────────

/// Input for the `write` tool.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, schemars::JsonSchema)]
pub struct WriteInput {
    /// The absolute path to the file to write.
    pub file_path: String,

    /// The full file content to write.
    pub content: String,
}

// ─── A long file started again ───────────────────────────────────────

/// A write that would drop at least this many lines from the end of a file is looked at.
const LOST_LINES_MIN: usize = 20;

/// Is `next` the line that follows `line` in a numbered list: alike but for their numbers, the first that differs one higher?
/// The next part of a long list, sent as if it were the whole file, begins this way.
fn is_the_next_line(line: &str, next: &str) -> bool {
    let is_digit = |c: char| c.is_ascii_digit();
    let words = |text: &str| -> Vec<String> {
        text.split(is_digit)
            .filter(|part| !part.is_empty())
            .map(String::from)
            .collect()
    };
    let numbers = |text: &str| -> Vec<u64> {
        text.split(|c: char| !is_digit(c))
            .filter_map(|part| part.parse().ok())
            .collect()
    };
    let (before, after) = (numbers(line), numbers(next));
    words(line) == words(next)
        && before.len() == after.len()
        && before
            .iter()
            .zip(&after)
            .find(|(a, b)| a != b)
            .is_some_and(|(a, b)| a.checked_add(1) == Some(*b))
}

/// Why this write is refused: it holds only the first lines of the file that is there, or only the lines that come after them, and would delete the rest.
///
/// A model that writes a long file in parts can lose track of what it has written, most of all after its session was condensed.
/// It then starts at the top again and replaces the parts that were done with a shorter first one.
/// Shortening a file on purpose is still possible with an edit.
pub(crate) fn starts_the_file_again(old: &str, new: &str) -> Option<String> {
    let filled = |text: &str| -> Vec<String> {
        text.lines()
            .map(|line| line.trim_end().to_string())
            .filter(|line| !line.is_empty())
            .collect()
    };
    let (there, sent) = (filled(old), filled(new));
    // The top of the file can be sent again before the next part.
    let same_top = there.iter().zip(&sent).take_while(|(a, b)| a == b).count();
    if let (Some(end), Some(first)) = (there.last(), sent.get(same_top))
        && there.len() - same_top >= LOST_LINES_MIN
        && is_the_next_line(end, first)
    {
        let end: String = end.chars().take(200).collect();
        return Some(format!(
            "Not written, and nothing was changed: these lines come after the {} that are in the file, and writing them as the whole file would delete those. \
             Add them with an edit: find the last line of the file and put the new lines after it. The last line is:\n{end}",
            there.len()
        ));
    }
    if sent.is_empty() || there.len() < sent.len() + LOST_LINES_MIN {
        return None;
    }
    // The last line sent can be half a line.
    let (last, whole) = sent.split_last()?;
    if whole != &there[..whole.len()] || !there[whole.len()].starts_with(last.as_str()) {
        return None;
    }
    let lines = old.lines().count();
    let end: String = there.last()?.chars().take(200).collect();
    Some(format!(
        "Not written, and nothing was changed: the file already has these lines and {} more after them, which this would delete. \
         It has {lines} lines and ends with:\n{end}\n\
         Keep it and add only what is missing after that line, with an edit. To shorten the file on purpose, use an edit too.",
        there.len() - sent.len()
    ))
}

// ─── Tool ────────────────────────────────────────────────────────────

/// OpenCode write tool — writes entire file contents to disk.
#[derive(Debug, Default)]
pub struct WriteTool;

type WriteOutput = SearchReplaceOutput;

impl crate::types::tool_metadata::ToolMetadata for WriteTool {
    fn kind(&self) -> ToolKind {
        ToolKind::Write
    }

    fn tool_namespace(&self) -> ToolNamespace {
        ToolNamespace::OpenCode
    }

    fn lock_path_param(&self) -> Option<&'static str> {
        Some("file_path")
    }

    fn description_template(&self) -> &str {
        DESCRIPTION
    }

    fn emitted_notifications(&self) -> &'static [&'static str] {
        &["FileWritten"]
    }

    fn requires_expr(&self) -> Expr<crate::types::requirements::ToolRequirement> {
        Expr::True
    }
}

impl xai_tool_runtime::Tool for WriteTool {
    type Args = WriteInput;
    type Output = WriteOutput;

    fn id(&self) -> xai_tool_protocol::ToolId {
        xai_tool_protocol::ToolId::new("write").expect("valid tool id")
    }

    fn description(
        &self,
        _ctx: &::xai_tool_runtime::ListToolsContext,
    ) -> xai_tool_types::ToolDescription {
        xai_tool_types::ToolDescription::new(
            "write",
            crate::types::tool_metadata::ToolMetadata::sanitized_description_template(self),
        )
    }

    fn capabilities(&self) -> xai_tool_protocol::ToolCapabilities {
        xai_tool_protocol::ToolCapabilities {
            is_read_only: false,
            tool_scope: Some(xai_tool_protocol::ToolScope::Write),
            ..Default::default()
        }
    }

    #[tracing::instrument(name = "tool.write", skip_all)]
    async fn run(
        &self,
        ctx: xai_tool_runtime::ToolCallContext,
        input: WriteInput,
    ) -> Result<WriteOutput, xai_tool_runtime::ToolError> {
        use crate::types::tool_metadata::shared_resources;
        let resources = shared_resources(&ctx)?;

        let (cwd, display_cwd, fs, notification_handle) = {
            let cwd = crate::types::tool_metadata::resolve_cwd(&ctx, &resources).await?;
            let res = resources.lock().await;
            let display_cwd = res.get::<DisplayCwd>().map(|d| d.0.clone());
            let fs = res.require::<FileSystem>()?.0.clone();
            let notification_handle = res.require::<NotificationHandle>()?.0.clone();
            (cwd, display_cwd, fs, notification_handle)
        };
        let tool_call_id = ctx.call_id.as_str().to_owned();

        // Resolve the model-provided path.
        let path = resolve_model_path(&cwd, display_cwd.as_deref(), &input.file_path);

        // ── Check if file exists and read old content ────────────
        let (mut existed, mut old_content) = match fs.read_file(&path).await {
            Ok(bytes) => (true, Some(String::from_utf8_lossy(&bytes).into_owned())),
            Err(_) => (false, None),
        };
        let is_memory_write = match crate::types::memory_v2::write_memory_v2_file(
            &resources,
            &path,
            input.content.as_bytes(),
        )
        .await
        {
            Ok(crate::types::memory_v2::MemoryV2Write::Written { previous_content }) => {
                existed = previous_content.is_some();
                old_content =
                    previous_content.map(|bytes| String::from_utf8_lossy(&bytes).into_owned());
                true
            }
            Ok(crate::types::memory_v2::MemoryV2Write::Outside) => false,
            Err(error) => {
                return Ok(SearchReplaceOutput::InvalidInput(error));
            }
        };

        if !is_memory_write
            && let Some(old) = old_content.as_deref()
            && let Some(why) = starts_the_file_again(old, &input.content)
        {
            return Ok(SearchReplaceOutput::InvalidInput(why));
        }

        // ── Create parent directories if needed ──────────────────
        if !is_memory_write
            && let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                let ce = crate::computer::types::ComputerError::from(e);
                xai_tool_runtime::ToolError::execution(
                    xai_tool_protocol::ToolId::new("write").expect("valid"),
                    ce.to_string(),
                )
            })?;
        }

        // ── Write the file ───────────────────────────────────────
        if !is_memory_write {
            fs.write_file(&path, input.content.as_bytes())
                .await
                .map_err(|e| {
                    xai_tool_runtime::ToolError::execution(
                        xai_tool_protocol::ToolId::new("write").expect("valid"),
                        e.to_string(),
                    )
                })?;
        }

        // ── Send FileWritten notification ────────────────────────
        notification_handle.send_file_written(FileWritten {
            tool_call_id,
            absolute_path: path.clone(),
            content: input.content.clone(),
            previous_content: old_content.clone(),
            is_new_file: !existed,
        });

        let old_string = old_content.unwrap_or_default();
        let new_string = input.content;

        let edits = vec![SearchReplaceEditDetail {
            old_string: old_string.clone(),
            old_line: 1,
            new_string: new_string.clone(),
            new_line: 1,
            context_before: String::new(),
            context_after: String::new(),
            line_prefix: String::new(),
        }];

        let tool_output_for_prompt = if existed {
            format!("Wrote file successfully to {}.", path.display())
        } else {
            format!("The file {} has been created.", path.display())
        };

        // Counter span: lines written (diffed against prior content so an
        // overwrite only counts the lines that actually changed).
        let (lines_added, lines_removed) =
            crate::types::output::line_diff(&old_string, &new_string);
        tracing::info_span!(
            "edit.lines",
            tool_name = "write",
            lines_added = lines_added,
            lines_removed = lines_removed
        )
        .in_scope(|| {});

        Ok(SearchReplaceOutput::EditsApplied(
            SearchReplaceEditsApplied {
                old_string,
                new_string,
                tool_output_for_prompt: tool_output_for_prompt.clone(),
                tool_output_for_prompt_concise: Some(tool_output_for_prompt),
                absolute_path: path,
                edits: SearchReplaceEditContextInformation { details: edits },
                patch: None,
                unicode_normalized: false,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use crate::types::tool_metadata::test_ctx;
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::*;
    use crate::computer::local::LocalFs;
    use crate::notification::types::ToolNotificationHandle;
    use crate::types::resources::Resources;
    use tempfile::TempDir;

    /// Set up Resources with real filesystem for tests.
    fn test_resources(cwd: &std::path::Path) -> Resources {
        let mut resources = Resources::new();
        resources.insert(Cwd(cwd.to_path_buf()));
        resources.insert(FileSystem(Arc::new(LocalFs)));
        resources.insert(NotificationHandle(ToolNotificationHandle::noop()));
        resources
    }

    // ── Write new file ──────────────────────────────────────────

    #[tokio::test]
    async fn write_new_file_creates_with_correct_content() {
        let tmp = TempDir::new().unwrap();
        let tool = WriteTool;
        let resources = test_resources(tmp.path());
        let shared_resources = resources.into_shared();

        let input = WriteInput {
            file_path: tmp.path().join("new.txt").to_string_lossy().into_owned(),
            content: "hello\nworld\n".to_string(),
        };
        let result = xai_tool_runtime::Tool::run(&tool, test_ctx(shared_resources.clone()), input)
            .await
            .unwrap();

        match &result {
            SearchReplaceOutput::EditsApplied(applied) => {
                assert!(applied.tool_output_for_prompt.contains("created"));
            }
            other => panic!("Expected EditsApplied, got {:?}", other),
        }
        let content = std::fs::read_to_string(tmp.path().join("new.txt")).unwrap();
        assert_eq!(content, "hello\nworld\n");
    }

    // ── Overwrite existing file ─────────────────────────────────

    #[tokio::test]
    async fn overwrite_existing_file() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("existing.txt");
        std::fs::write(&file_path, "old content\n").unwrap();

        let tool = WriteTool;
        let resources = test_resources(tmp.path());

        let input = WriteInput {
            file_path: file_path.to_string_lossy().into_owned(),
            content: "new content\n".to_string(),
        };
        let result = xai_tool_runtime::Tool::run(&tool, test_ctx(resources.into_shared()), input)
            .await
            .unwrap();

        match &result {
            SearchReplaceOutput::EditsApplied(applied) => {
                assert!(applied.tool_output_for_prompt.contains("successfully"));
            }
            other => panic!("Expected EditsApplied, got {:?}", other),
        }
        let content = std::fs::read_to_string(&file_path).unwrap();
        assert_eq!(content, "new content\n");
    }

    // ── A long file started again ───────────────────────────────

    fn items(range: std::ops::RangeInclusive<usize>) -> String {
        let mut text = String::from("ITEMS = {}\n\n");
        for n in range {
            text.push_str(&format!("ITEMS[\"item_{n:03}\"] = {n}\n"));
        }
        text
    }

    #[test]
    fn a_shorter_copy_of_the_start_is_a_file_started_again() {
        let there = items(1..=70);
        let why = starts_the_file_again(&there, &items(1..=30)).expect("30 of 70 lines");
        assert!(why.contains("40 more after them"), "{why}");
        assert!(why.contains("ITEMS[\"item_070\"] = 70"), "{why}");
        // Blank lines and line ends do not hide it, and neither does a last line cut in half.
        let crlf = items(1..=10).replace("\n\n", "\n").replace('\n', "\r\n");
        assert!(starts_the_file_again(&there, &crlf).is_some());
        assert!(starts_the_file_again(&there, items(1..=30).trim_end_matches(" = 30\n")).is_some());
    }

    #[test]
    fn other_writes_are_left_alone() {
        let there = items(1..=70);
        // The whole file with more, the same, or a few lines less.
        assert!(starts_the_file_again(&there, &items(1..=130)).is_none());
        assert!(starts_the_file_again(&there, &there).is_none());
        assert!(starts_the_file_again(&there, &items(1..=60)).is_none());
        // A shorter file that says something else, and an emptied one.
        assert!(starts_the_file_again(&there, "ITEMS = load()\n").is_none());
        assert!(starts_the_file_again(&there, &items(2..=20)).is_none());
        assert!(starts_the_file_again(&there, "").is_none());
        assert!(starts_the_file_again("", &there).is_none());
        // The next part sent as the whole file, with the top of the file and without it.
        let next = items(71..=130);
        let bare = next.trim_start_matches("ITEMS = {}\n\n");
        for part in [next.as_str(), bare] {
            let why = starts_the_file_again(&there, part).expect("the next part");
            assert!(why.contains("after the 71 that are in the file"), "{why}");
        }
        assert!(starts_the_file_again(&there, &items(72..=130)).is_none());
        assert!(starts_the_file_again(&items(1..=5), &items(6..=10)).is_none());
    }

    #[tokio::test]
    async fn a_file_started_again_keeps_its_lines() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("catalog.py");
        std::fs::write(&file_path, items(1..=70)).unwrap();
        let input = WriteInput {
            file_path: file_path.to_string_lossy().into_owned(),
            content: items(1..=10),
        };
        let result = xai_tool_runtime::Tool::run(
            &WriteTool,
            test_ctx(test_resources(tmp.path()).into_shared()),
            input,
        )
        .await
        .unwrap();
        assert!(
            matches!(&result, SearchReplaceOutput::InvalidInput(why) if why.starts_with("Not written")),
            "{result:?}"
        );
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), items(1..=70));
    }

    // ── Creates parent directories ──────────────────────────────

    #[tokio::test]
    async fn creates_parent_directories() {
        let tmp = TempDir::new().unwrap();
        let tool = WriteTool;
        let resources = test_resources(tmp.path());

        let nested = tmp.path().join("a/b/c/file.txt");
        let input = WriteInput {
            file_path: nested.to_string_lossy().into_owned(),
            content: "nested\n".to_string(),
        };
        let result = xai_tool_runtime::Tool::run(&tool, test_ctx(resources.into_shared()), input)
            .await
            .unwrap();

        assert!(matches!(result, SearchReplaceOutput::EditsApplied(_)));
        let content = std::fs::read_to_string(&nested).unwrap();
        assert_eq!(content, "nested\n");
    }

    // ── Tool metadata ──────────────────────────────────────────

    #[test]
    fn tool_metadata() {
        use crate::types::tool_metadata::ToolMetadata;
        let tool = WriteTool;
        assert_eq!(xai_tool_runtime::Tool::id(&tool).as_str(), "write");
        assert!(matches!(tool.kind(), ToolKind::Write));
        assert!(matches!(tool.tool_namespace(), ToolNamespace::OpenCode));
    }

    // ── Serde roundtrip ────────────────────────────────────────

    #[test]
    fn serde_roundtrip() {
        let json = r#"{"file_path":"/tmp/test.txt","content":"hello world"}"#;
        let input: WriteInput = serde_json::from_str(json).unwrap();
        assert_eq!(input.file_path, "/tmp/test.txt");
        assert_eq!(input.content, "hello world");

        // Serializes back to snake_case
        let serialized = serde_json::to_string(&input).unwrap();
        assert!(serialized.contains("file_path"));
        assert!(!serialized.contains("filePath"));
    }

    // ── Empty content write ────────────────────────────────────

    #[tokio::test]
    async fn empty_content_write() {
        let tmp = TempDir::new().unwrap();
        let tool = WriteTool;
        let resources = test_resources(tmp.path());

        let file_path = tmp.path().join("empty.txt");
        let input = WriteInput {
            file_path: file_path.to_string_lossy().into_owned(),
            content: String::new(),
        };
        let result = xai_tool_runtime::Tool::run(&tool, test_ctx(resources.into_shared()), input)
            .await
            .unwrap();

        assert!(matches!(result, SearchReplaceOutput::EditsApplied(_)));
        assert!(file_path.exists());
        let content = std::fs::read_to_string(&file_path).unwrap();
        assert!(content.is_empty());
    }

    // ── Overwrite preserves path in output ─────────────────────

    #[tokio::test]
    async fn overwrite_preserves_path_in_output() {
        let tmp = TempDir::new().unwrap();
        let file_path = tmp.path().join("output_check.txt");
        std::fs::write(&file_path, "old\n").unwrap();

        let tool = WriteTool;
        let resources = test_resources(tmp.path());

        let input = WriteInput {
            file_path: file_path.to_string_lossy().into_owned(),
            content: "new\n".to_string(),
        };
        let result = xai_tool_runtime::Tool::run(&tool, test_ctx(resources.into_shared()), input)
            .await
            .unwrap();

        match &result {
            SearchReplaceOutput::EditsApplied(applied) => {
                assert!(
                    applied
                        .tool_output_for_prompt
                        .contains(&file_path.display().to_string()),
                    "tool_output_for_prompt should contain the file path: {}",
                    applied.tool_output_for_prompt
                );
                assert_eq!(applied.absolute_path, file_path);
            }
            other => panic!("Expected EditsApplied, got {:?}", other),
        }
    }

    // ── Relative path resolution ───────────────────────────────

    #[tokio::test]
    async fn relative_path_resolution() {
        let tmp = TempDir::new().unwrap();
        let tool = WriteTool;
        let resources = test_resources(tmp.path());

        let input = WriteInput {
            file_path: "subdir/relative.txt".to_string(),
            content: "resolved\n".to_string(),
        };
        let result = xai_tool_runtime::Tool::run(&tool, test_ctx(resources.into_shared()), input)
            .await
            .unwrap();

        let expected = tmp.path().join("subdir/relative.txt");
        match &result {
            SearchReplaceOutput::EditsApplied(applied) => {
                assert_eq!(applied.absolute_path, expected);
            }
            other => panic!("Expected EditsApplied, got {:?}", other),
        }
        let content = std::fs::read_to_string(&expected).unwrap();
        assert_eq!(content, "resolved\n");
    }

    // ── Missing FileSystem resource ────────────────────────────

    #[tokio::test]
    async fn missing_filesystem_resource() {
        let mut resources = Resources::new();
        resources.insert(Cwd(PathBuf::from("/tmp")));
        resources.insert(NotificationHandle(ToolNotificationHandle::noop()));
        // No FileSystem inserted

        let tool = WriteTool;
        let input = WriteInput {
            file_path: "/tmp/test.txt".to_string(),
            content: "data".to_string(),
        };
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(resources.into_shared()), input).await;

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("missing required resource"),
        );
    }

    // ── Missing Cwd resource ───────────────────────────────────

    #[tokio::test]
    async fn missing_cwd_resource() {
        let mut resources = Resources::new();
        resources.insert(FileSystem(Arc::new(LocalFs)));
        resources.insert(NotificationHandle(ToolNotificationHandle::noop()));
        // No Cwd inserted

        let tool = WriteTool;
        let input = WriteInput {
            file_path: "/tmp/test.txt".to_string(),
            content: "data".to_string(),
        };
        let result =
            xai_tool_runtime::Tool::run(&tool, test_ctx(resources.into_shared()), input).await;

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Cwd not available"),
        );
    }

    // ── Notification fields ───────────────────────────────────

    #[test]
    fn notification_fields() {
        // Notification verification requires capturing handle.
        // Covered at integration layer.
    }
}
