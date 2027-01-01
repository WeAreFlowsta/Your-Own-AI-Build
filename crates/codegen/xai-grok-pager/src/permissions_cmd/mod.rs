//! `permissions`: what was allowed for good in a folder, what is always asked about there, and
//! whether what the folder itself brings along (hooks, tool servers, permission rules) may be used.
//! Your Own AI calls it for a project's settings, with or without a session open. It answers in JSON.
use anyhow::{Result, anyhow};
use std::path::PathBuf;
use xai_grok_paths::AbsPathBuf;
use xai_grok_workspace::folder_trust::{
    grant_folder_trust, is_trusted_this_process, repo_config_kinds, revoke_folder_trust_store,
};
use xai_grok_workspace::permission::{
    KeptKind, KeptPermission, KeptPermissions, kept_permissions, set_asked_first, take_back,
};

#[derive(Clone, Debug, clap::Args)]
pub struct PermissionsArgs {
    /// The folder the session runs in.
    #[arg(long)]
    pub folder: PathBuf,
    /// The client whose store it is, as it names itself to the agent.
    #[arg(long)]
    pub client: Option<String>,
    #[command(subcommand)]
    pub what: PermissionsCommand,
}

#[derive(Clone, Debug, clap::Subcommand)]
pub enum PermissionsCommand {
    /// Show them
    List,
    /// Ask again about one of them
    TakeBack {
        #[arg(long)]
        kind: KeptKind,
        #[arg(long, allow_hyphen_values = true)]
        value: String,
    },
    /// The commands to always ask about: the whole list, one after the other. None empties it.
    AskFirst {
        #[arg(allow_hyphen_values = true, trailing_var_arg = true)]
        commands: Vec<String>,
    },
    /// Use what the folder brings along, from the next session on
    UseFolder,
    /// Leave it out again, from the next session on
    LeaveOutFolder,
}

/// What a folder brings along that can start programs or allow commands by itself.
#[derive(Debug, serde::Serialize)]
struct Brings {
    /// `mcp`, `hooks`, `permission` and the like. Empty: nothing that needs an answer.
    kinds: Vec<&'static str>,
    used: bool,
}

#[derive(Debug, serde::Serialize)]
struct Answer {
    #[serde(flatten)]
    kept: KeptPermissions,
    brings: Brings,
}

pub async fn run(args: PermissionsArgs) -> Result<()> {
    let folder = AbsPathBuf::new(args.folder).map_err(|e| anyhow!("not a full path: {e}"))?;
    let client = args.client.as_deref();
    let kept = match args.what {
        PermissionsCommand::UseFolder => {
            grant_folder_trust(folder.as_path());
            kept_permissions(&folder, client).await
        }
        PermissionsCommand::LeaveOutFolder => {
            revoke_folder_trust_store(folder.as_path());
            kept_permissions(&folder, client).await
        }
        PermissionsCommand::List => kept_permissions(&folder, client).await,
        PermissionsCommand::TakeBack { kind, value } => {
            take_back(&folder, client, &KeptPermission { kind, value }).await
        }
        PermissionsCommand::AskFirst { commands } => {
            set_asked_first(&folder, client, commands).await
        }
    };
    let brings = Brings {
        kinds: repo_config_kinds(folder.as_path()),
        used: is_trusted_this_process(&xai_grok_workspace::trust::workspace_key(folder.as_path())),
    };
    println!("{}", serde_json::to_string(&Answer { kept, brings })?);
    Ok(())
}
