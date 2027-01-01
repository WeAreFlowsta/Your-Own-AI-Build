//! Your Own AI: the permissions a person gave for good in a folder, read and taken back one at a time,
//! and the commands they always want to be asked about there.
//! All of it works on the folder's own store file, with or without a session open; a running session
//! sees the change at its next request ([`CachedStateStore::refresh`](super::state::CachedStateStore::refresh)).

use super::grants::{
    BashGrantOpts, asked_first, bash_grant_pre_decision, bash_grant_segments, evaluate_bash,
};
use super::policy::bash_pattern_matches_command;
use super::state::{PermissionState, load_state_from_disk, replace_state_on_disk};
use super::types::Decision;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use xai_grok_paths::AbsPathBuf;

/// What a kept permission is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeptKind {
    /// A command, or the beginning of one.
    Command,
    /// A command with `*` in it.
    Pattern,
    /// A website the page reader may open.
    Site,
    /// One tool of an add-on.
    Tool,
    /// Every tool of an add-on.
    Addon,
}

impl std::str::FromStr for KeptKind {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        serde_json::from_value(serde_json::Value::from(s))
            .map_err(|_| format!("not a kind of permission: {s}"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KeptPermission {
    pub kind: KeptKind,
    pub value: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeptPermissions {
    pub allowed: Vec<KeptPermission>,
    /// What is refused without asking.
    pub refused: Vec<KeptPermission>,
    pub asked_first: Vec<String>,
}

/// What the store of `cwd` holds for `client`.
pub async fn kept_permissions(cwd: &AbsPathBuf, client: Option<&str>) -> KeptPermissions {
    listed(&load_state_from_disk(cwd, client).await)
}

/// Ask again about one of them, whether it was allowed or refused for good. Returns what is left.
pub async fn take_back(
    cwd: &AbsPathBuf,
    client: Option<&str>,
    kept: &KeptPermission,
) -> KeptPermissions {
    let mut state = load_state_from_disk(cwd, client).await;
    if forget(&mut state, kept) {
        replace_state_on_disk(cwd, &state, client).await;
    }
    listed(&state)
}

/// The commands to always ask about, all of them: what is not named here is no longer on the list.
/// What was allowed for good and is on it now is taken back, so taking it off the list later does not
/// quietly allow it again.
pub async fn set_asked_first(
    cwd: &AbsPathBuf,
    client: Option<&str>,
    commands: Vec<String>,
) -> KeptPermissions {
    let mut state = load_state_from_disk(cwd, client).await;
    let wanted: HashSet<String> = commands
        .iter()
        .map(|c| c.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|c| !c.is_empty())
        .collect();
    let allowed = state.allowed_bash_commands.len();
    state
        .allowed_bash_commands
        .retain(|cmd| asked_first(cmd, &wanted).is_none());
    if wanted != state.ask_first_commands || allowed != state.allowed_bash_commands.len() {
        state.ask_first_commands = wanted;
        replace_state_on_disk(cwd, &state, client).await;
    }
    listed(&state)
}

fn listed(state: &PermissionState) -> KeptPermissions {
    let mut refused = Vec::new();
    for (kind, values) in [
        (KeptKind::Command, &state.disallowed_bash_commands),
        (KeptKind::Site, &state.disallowed_web_fetch_domains),
        (KeptKind::Tool, &state.disallowed_mcp_tools),
    ] {
        refused.extend(values.iter().map(|value| KeptPermission {
            kind,
            value: value.clone(),
        }));
    }
    refused.sort();
    let of = |kind: KeptKind, values: &HashSet<String>| -> Vec<KeptPermission> {
        values
            .iter()
            .map(|value| KeptPermission {
                kind,
                value: value.clone(),
            })
            .collect()
    };
    // Answering a chain (`cd web && npm test`) keeps the chain and each command in it. One that runs
    // unasked without its own entry is not a second permission, and is not shown as one.
    let mut allowed: Vec<KeptPermission> = of(KeptKind::Command, &state.allowed_bash_commands)
        .into_iter()
        .filter(|kept| {
            let mut without = only_commands(
                state
                    .allowed_bash_commands
                    .iter()
                    .filter(|c| **c != kept.value),
            );
            without.allowed_bash_globs = state.allowed_bash_globs.clone();
            let needed = !runs_unasked(&kept.value, &without);
            needed
                || (!is_chain(&kept.value)
                    && !runs_unasked(&kept.value, &PermissionState::default()))
        })
        .collect();
    allowed.extend(of(KeptKind::Pattern, &state.allowed_bash_globs));
    allowed.extend(of(KeptKind::Site, &state.allowed_web_fetch_domains));
    allowed.extend(of(KeptKind::Tool, &state.allowed_mcp_tools));
    allowed.extend(of(KeptKind::Addon, &state.allowed_mcp_servers));
    allowed.sort();
    let mut asked_first: Vec<String> = state.ask_first_commands.iter().cloned().collect();
    asked_first.sort();
    KeptPermissions {
        allowed,
        refused,
        asked_first,
    }
}

fn only_commands<'a>(commands: impl Iterator<Item = &'a String>) -> PermissionState {
    PermissionState {
        allowed_bash_commands: commands.cloned().collect(),
        ..Default::default()
    }
}

/// Several commands kept as one, rather than one command.
fn is_chain(cmd: &str) -> bool {
    let parts = bash_grant_segments(cmd);
    !parts.is_empty() && parts != [cmd.to_owned()]
}

fn runs_unasked(cmd: &str, state: &PermissionState) -> bool {
    let evaluation = evaluate_bash(cmd, state, true);
    bash_grant_pre_decision(cmd, &evaluation, state, None, BashGrantOpts::PRE_CLASSIFIER)
        .is_some_and(|(decision, _)| matches!(decision, Decision::Allow))
}

/// Would allowing `cmd` for good let it run with more after it too? True for ordinary commands, false
/// for those that are only ever matched whole (`rm`, `git push`, an interpreter, `sudo`).
pub(super) fn covers_more(cmd: &str) -> bool {
    let mut kept = bash_grant_segments(cmd);
    kept.push(cmd.to_owned());
    let longer = format!("{} and-more", cmd.trim_end());
    runs_unasked(&longer, &only_commands(kept.iter()))
}

/// Remove `kept` from what is allowed and from what is refused. Whether anything changed.
/// Of the refusals only that one goes: a wider one is its own entry, and is shown as such.
fn forget(state: &mut PermissionState, kept: &KeptPermission) -> bool {
    let refused = match kept.kind {
        KeptKind::Command => state.disallowed_bash_commands.remove(&kept.value),
        KeptKind::Site => state.disallowed_web_fetch_domains.remove(&kept.value),
        KeptKind::Tool => state.disallowed_mcp_tools.remove(&kept.value),
        KeptKind::Pattern | KeptKind::Addon => false,
    };
    forget_allowed(state, kept) || refused
}

/// With it goes whatever else would still let the same command run unasked: "ask again" has to mean
/// that it asks again.
fn forget_allowed(state: &mut PermissionState, kept: &KeptPermission) -> bool {
    let value = &kept.value;
    match kept.kind {
        KeptKind::Command => {
            if !state.allowed_bash_commands.remove(value) {
                return false;
            }
            let alone = only_commands(std::iter::once(value));
            if runs_unasked(value, &PermissionState::default()) {
                return true;
            }
            state.allowed_bash_commands.retain(|other| {
                let covers = runs_unasked(value, &only_commands(std::iter::once(other)));
                // A longer command of its own (`npm test -- --watch` beside `npm test`) is its own
                // permission and stays; a chain with this command in it does not.
                let holds = is_chain(other)
                    && bash_grant_segments(other).iter().any(|part| {
                        runs_unasked(part, &alone)
                            && !runs_unasked(part, &PermissionState::default())
                    });
                !(covers || holds)
            });
            state
                .allowed_bash_globs
                .retain(|glob| !bash_pattern_matches_command(glob, value));
            true
        }
        KeptKind::Pattern => state.allowed_bash_globs.remove(value),
        KeptKind::Site => state.allowed_web_fetch_domains.remove(value),
        KeptKind::Tool => state.allowed_mcp_tools.remove(value),
        KeptKind::Addon => state.allowed_mcp_servers.remove(value),
    }
}

#[cfg(test)]
mod tests {
    use super::super::state::{CachedStateStore, persist_state};
    use super::*;

    fn kept(kind: KeptKind, value: &str) -> KeptPermission {
        KeptPermission {
            kind,
            value: value.to_owned(),
        }
    }

    fn commands(list: &[&str]) -> PermissionState {
        only_commands(
            list.iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .iter(),
        )
    }

    fn shown(state: &PermissionState) -> Vec<String> {
        listed(state).allowed.into_iter().map(|k| k.value).collect()
    }

    #[test]
    fn a_chain_is_shown_as_the_commands_in_it() {
        assert_eq!(
            shown(&commands(&["cd web && npm test", "npm test"])),
            ["npm test"]
        );
        // The part that may not be kept by itself keeps the chain in sight.
        assert_eq!(
            shown(&commands(&[
                "cargo build && git push --force",
                "cargo build"
            ])),
            ["cargo build", "cargo build && git push --force"]
        );
        // Two that overlap are two.
        assert_eq!(
            shown(&commands(&["npm test", "npm test -- --watch"])),
            ["npm test", "npm test -- --watch"]
        );
        assert_eq!(
            shown(&commands(&["python3", "git push origin main"])),
            ["git push origin main", "python3"]
        );
    }

    #[test]
    fn what_is_taken_back_asks_again() {
        let mut state = commands(&[
            "cd web && npm test",
            "npm test",
            "npm test -- --watch",
            "cargo build",
        ]);
        assert!(forget(&mut state, &kept(KeptKind::Command, "npm test")));
        assert!(!runs_unasked("npm test", &state));
        assert!(
            !runs_unasked("cd web && npm test", &state),
            "the chain it was kept with asks again too"
        );
        assert!(
            runs_unasked("npm test -- --watch", &state),
            "a permission of its own stays"
        );
        assert!(runs_unasked("cargo build", &state));

        // A wider one would still let it run: it goes too.
        let mut state = commands(&["npm run", "npm run build"]);
        assert!(forget(
            &mut state,
            &kept(KeptKind::Command, "npm run build")
        ));
        assert!(!runs_unasked("npm run build", &state));

        // An exact command that is never kept by its beginning.
        let mut state = commands(&["git push origin main"]);
        assert!(runs_unasked("git push origin main", &state));
        assert!(forget(
            &mut state,
            &kept(KeptKind::Command, "git push origin main")
        ));
        assert!(!runs_unasked("git push origin main", &state));

        assert!(!forget(&mut state, &kept(KeptKind::Command, "never there")));
    }

    #[test]
    fn what_a_kept_command_covers_is_known_before_it_is_kept() {
        for more in ["npm run build", "cd web && npm test", "make release"] {
            assert!(covers_more(more), "{more}");
        }
        for whole in [
            "git push origin main",
            "rm -rf build",
            "python3 tools/send.py",
            "sudo make install",
            "npm run build && git push",
        ] {
            assert!(!covers_more(whole), "{whole}");
        }
    }

    #[test]
    fn a_refusal_is_shown_and_taken_back_by_itself() {
        let mut state = commands(&["npm test"]);
        state.disallowed_bash_commands = ["rm", "rm -rf build"].map(String::from).into();
        state.disallowed_web_fetch_domains = ["example.org".to_owned()].into();
        state.disallowed_mcp_tools = ["notes__delete".to_owned()].into();
        assert_eq!(
            listed(&state).refused,
            [
                kept(KeptKind::Command, "rm"),
                kept(KeptKind::Command, "rm -rf build"),
                kept(KeptKind::Site, "example.org"),
                kept(KeptKind::Tool, "notes__delete"),
            ]
        );
        assert_eq!(shown(&state), ["npm test"]);
        assert!(forget(&mut state, &kept(KeptKind::Command, "rm")));
        assert!(!forget(&mut state, &kept(KeptKind::Command, "rm")));
        assert!(forget(&mut state, &kept(KeptKind::Site, "example.org")));
        assert!(forget(&mut state, &kept(KeptKind::Tool, "notes__delete")));
        assert_eq!(
            listed(&state).refused,
            [kept(KeptKind::Command, "rm -rf build")]
        );
        assert_eq!(shown(&state), ["npm test"]);
    }

    #[tokio::test]
    async fn a_running_session_sees_what_is_taken_back() {
        let tmp = tempfile::tempdir().unwrap();
        let cwd = AbsPathBuf::new(tmp.path().to_path_buf()).unwrap();
        let client = Some("your-own-ai");
        let mut old = commands(&["npm test", "cargo build"]);
        old.allowed_web_fetch_domains
            .insert("example.org".to_owned());
        persist_state(&cwd, &old, client).await;

        let (mut store, mut state) = CachedStateStore::resolve_and_load(&cwd, client).await;
        assert_eq!(kept_permissions(&cwd, client).await.allowed.len(), 3);

        // Taken back while it runs, and written by the session afterwards: it stays away.
        let left = take_back(&cwd, client, &kept(KeptKind::Command, "npm test")).await;
        assert_eq!(
            left.allowed,
            [
                kept(KeptKind::Command, "cargo build"),
                kept(KeptKind::Site, "example.org")
            ]
        );
        store.refresh(&mut state).await;
        assert!(!state.allowed_bash_commands.contains("npm test"));
        state
            .allowed_bash_commands
            .insert("npm run lint".to_owned());
        persist_state(&cwd, &state, client).await;
        store.written().await;
        assert_eq!(kept_permissions(&cwd, client).await.allowed.len(), 3);

        // One given in this very session, taken back before the next request.
        take_back(&cwd, client, &kept(KeptKind::Command, "npm run lint")).await;
        store.refresh(&mut state).await;
        assert!(!state.allowed_bash_commands.contains("npm run lint"));
        assert!(state.allowed_bash_commands.contains("cargo build"));

        take_back(&cwd, client, &kept(KeptKind::Site, "example.org")).await;
        store.refresh(&mut state).await;
        assert!(state.allowed_web_fetch_domains.is_empty());

        // The list of commands to always ask about comes and goes the same way.
        let now = set_asked_first(
            &cwd,
            client,
            vec!["  git   push ".to_owned(), " ".to_owned()],
        )
        .await;
        assert_eq!(now.asked_first, ["git push"]);
        store.refresh(&mut state).await;
        assert!(state.ask_first_commands.contains("git push"));
        set_asked_first(&cwd, client, vec![]).await;
        store.refresh(&mut state).await;
        assert!(state.ask_first_commands.is_empty());
        assert!(state.allowed_bash_commands.contains("cargo build"));
    }

    #[tokio::test]
    async fn a_store_from_before_this_still_allows_what_it_allowed() {
        let tmp = tempfile::tempdir().unwrap();
        let old = "edit_policy = \"ask\"\nallow_bash_execute = false\nallowed_bash_commands = [\"npm test\"]\nvalidated_mcp_server_grants_version = 1\n";
        let state: PermissionState = toml::from_str(old).unwrap();
        assert!(runs_unasked("npm test", &state));
        assert!(state.ask_first_commands.is_empty());
        drop(tmp);
    }
}
