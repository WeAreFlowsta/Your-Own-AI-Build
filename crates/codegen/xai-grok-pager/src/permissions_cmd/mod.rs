//! `permissions`: what was allowed for good in a folder, and what is always asked about there.
//! Your Own AI calls it for a project's settings, with or without a session open. It answers in JSON.
use anyhow::{Result, anyhow};
use std::path::PathBuf;
use xai_grok_paths::AbsPathBuf;
use xai_grok_workspace::permission::{
    KeptKind, KeptPermission, kept_permissions, set_asked_first, take_back,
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
}

pub async fn run(args: PermissionsArgs) -> Result<()> {
    let folder = AbsPathBuf::new(args.folder).map_err(|e| anyhow!("not a full path: {e}"))?;
    let client = args.client.as_deref();
    let now = match args.what {
        PermissionsCommand::List => kept_permissions(&folder, client).await,
        PermissionsCommand::TakeBack { kind, value } => {
            take_back(&folder, client, &KeptPermission { kind, value }).await
        }
        PermissionsCommand::AskFirst { commands } => {
            set_asked_first(&folder, client, commands).await
        }
    };
    println!("{}", serde_json::to_string(&now)?);
    Ok(())
}
