//! "Always ask me before": a listed command reaches the person in every mode and ahead of what was allowed before.
use super::*;
use crate::permission::{KeptKind, KeptPermission, kept_permissions, set_asked_first, take_back};

const LIMIT: std::time::Duration = std::time::Duration::from_secs(5);

async fn ran(mgr: &PermissionHandle, cmd: &str) -> bool {
    let decided = tokio::time::timeout(
        LIMIT,
        decide(mgr, AccessKind::Bash(cmd.into()), tool_call()),
    )
    .await;
    matches!(decided.expect("must resolve, not hang"), Decision::Allow)
}

async fn kept_folder(allowed: &[&str]) -> (tempfile::TempDir, AbsPathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = AbsPathBuf::new(tmp.path().to_path_buf()).unwrap();
    let state = PermissionState {
        allowed_bash_commands: allowed.iter().map(|c| c.to_string()).collect(),
        ..Default::default()
    };
    persist_state(&cwd, &state, None).await;
    (tmp, cwd)
}

#[tokio::test]
async fn a_listed_command_asks_in_every_mode_and_ahead_of_a_grant() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            for mode in ["ask", "auto", "all"] {
                let (_tmp, cwd) = kept_folder(&["git push origin main", "npm test"]).await;
                let client = RecordingClient::default();
                let prompts = client.prompts.clone();
                let (mgr, mut events) =
                    manager_with_recording_client(&cwd, None, client, ClientType::Desktop);
                mgr.set_auto_mode(mode == "auto");
                mgr.set_yolo_mode(mode == "all");

                assert!(
                    ran(&mgr, "git push origin main").await,
                    "{mode}: allowed before, and not listed yet"
                );
                assert_eq!(prompts.borrow().len(), 0, "{mode}");

                // Listed while the session is open: the very next one asks.
                set_asked_first(&cwd, None, vec!["git push".to_owned()]).await;
                while events.try_recv().is_ok() {}
                assert!(
                    !ran(&mgr, "git push origin main").await,
                    "{mode}: the person's answer decides"
                );
                assert_eq!(prompts.borrow().len(), 1, "{mode}");
                let reason = prompts.borrow()[0]
                    .meta
                    .as_ref()
                    .and_then(|m| m.get("flowsta/promptReason").cloned());
                assert_eq!(
                    reason,
                    Some(serde_json::json!(reasons::ASKED_FIRST)),
                    "{mode}"
                );
                let named = prompts.borrow()[0]
                    .meta
                    .as_ref()
                    .and_then(|m| m.get("flowsta/askedFirst").cloned());
                assert_eq!(named, Some(serde_json::json!("git push")), "{mode}");
                let event = events.try_recv().expect("the record has it");
                assert!(event.user_prompted, "{mode}");
                assert_eq!(
                    event.decision_reason.as_deref(),
                    Some(reasons::ASKED_FIRST),
                    "{mode}"
                );

                assert!(ran(&mgr, "npm test").await, "{mode}: nothing else changes");
                assert_eq!(prompts.borrow().len(), 1, "{mode}");

                // Listing it took the older permission back: off the list, it is as the mode says.
                let kept = set_asked_first(&cwd, None, vec![]).await;
                assert_eq!(kept.allowed.len(), 1, "{mode}: {kept:?}");
                assert_eq!(
                    ran(&mgr, "git push origin main").await,
                    mode == "all",
                    "{mode}"
                );
                assert!(ran(&mgr, "npm test").await, "{mode}");
            }
        })
        .await;
}

#[tokio::test]
async fn one_taken_back_asks_again_in_the_open_session() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (_tmp, cwd) = kept_folder(&["npm test", "cargo build"]).await;
            let client = RecordingClient::default();
            let prompts = client.prompts.clone();
            let (mgr, _events) =
                manager_with_recording_client(&cwd, None, client, ClientType::Desktop);
            assert!(ran(&mgr, "npm test").await);
            take_back(
                &cwd,
                None,
                &KeptPermission {
                    kind: KeptKind::Command,
                    value: "npm test".to_owned(),
                },
            )
            .await;
            assert!(!ran(&mgr, "npm test").await);
            assert_eq!(prompts.borrow().len(), 1);
            assert!(ran(&mgr, "cargo build").await, "the others hold");
            assert_eq!(prompts.borrow().len(), 1);
        })
        .await;
}

/// Answers "always", and takes another permission back while the card is open.
struct TakesBackFirst {
    cwd: AbsPathBuf,
}

#[async_trait::async_trait(?Send)]
impl acp::Client for TakesBackFirst {
    async fn request_permission(
        &self,
        args: acp::RequestPermissionRequest,
    ) -> acp::Result<acp::RequestPermissionResponse> {
        take_back(
            &self.cwd,
            None,
            &KeptPermission {
                kind: KeptKind::Command,
                value: "npm test".to_owned(),
            },
        )
        .await;
        let always = args
            .options
            .iter()
            .find(|o| o.kind == acp::PermissionOptionKind::AllowAlways)
            .map(|o| o.option_id.clone())
            .expect("an ordinary command can be allowed for good");
        Ok(acp::RequestPermissionResponse::new(
            acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(always)),
        ))
    }

    async fn session_notification(&self, _: acp::SessionNotification) -> acp::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn what_is_taken_back_while_a_card_is_open_is_not_written_back_by_the_answer() {
    let local = tokio::task::LocalSet::new();
    local
        .run_until(async {
            let (_tmp, cwd) = kept_folder(&["npm test"]).await;
            let client = TakesBackFirst { cwd: cwd.clone() };
            let (mgr, _events) = manager_with_recording_client_remember(
                &cwd,
                None,
                client,
                ClientType::Desktop,
                true,
            );
            assert!(ran(&mgr, "my-build --fast").await);
            let values: Vec<String> = kept_permissions(&cwd, None)
                .await
                .allowed
                .into_iter()
                .map(|k| k.value)
                .collect();
            assert!(!values.iter().any(|v| v == "npm test"), "{values:?}");
            assert!(
                values.iter().any(|v| v.starts_with("my-build")),
                "{values:?}"
            );

            // And the one just given, taken back before the next request, asks again.
            for value in values {
                take_back(
                    &cwd,
                    None,
                    &KeptPermission {
                        kind: KeptKind::Command,
                        value,
                    },
                )
                .await;
            }
            assert!(kept_permissions(&cwd, None).await.allowed.is_empty());
        })
        .await;
}
