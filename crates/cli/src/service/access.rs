use super::{config, runtime, store, Result};
use aros_protocol::FilesystemAccessSupport;
use aros_state_layout::{read_relocation, resolve_state_directory};
use clap::Args;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Args)]
pub struct AccessSupportArgs {
    #[arg(long)]
    runtime: Option<PathBuf>,
    #[arg(long)]
    host_binary: Option<PathBuf>,
    #[arg(long)]
    execution_supervisor: Option<PathBuf>,
    #[arg(long)]
    workspace: Option<PathBuf>,
    #[arg(long)]
    research_home: Option<PathBuf>,
    #[arg(long)]
    json: bool,
}

pub(super) fn support(selected: &Path, args: &AccessSupportArgs) -> Result<()> {
    let source = config::directory(selected)?;
    let root = source.as_path();
    let relocation = read_relocation(root)?;
    let root = match &relocation {
        Some(record) => {
            let target = read_relocation(&record.destination)?
                .filter(|target| record.same_owner(target))
                .ok_or("The relocation destination no longer matches its source")?;
            if target.complete {
                resolve_state_directory(root)?
            } else {
                record.source.clone()
            }
        }
        None => root.to_owned(),
    };
    let saved =
        store::read::<config::Config>(&root.join("service/config.json"))?.or(match &relocation {
            Some(record) => store::read(&record.destination.join("service/config.json"))?,
            None => None,
        });
    super::Binding::for_paths(&[selected, &source, &root])?.verify(&root, saved.as_ref())?;
    let selected = runtime::selected_path(
        args.runtime.as_deref(),
        args.host_binary.is_none() && saved.is_none(),
    )?;
    let host = args
        .host_binary
        .clone()
        .or_else(|| selected.as_ref().map(|runtime| runtime.host_binary.clone()))
        .or_else(|| saved.as_ref().map(|config| config.host_binary.clone()))
        .or_else(|| config::adjacent("aros-host"))
        .unwrap_or_else(|| "aros-host".into());
    let host = config::find_program(&host)?;
    let workspace = match args
        .workspace
        .as_ref()
        .or_else(|| saved.as_ref().map(|config| &config.workspace))
    {
        Some(path) => config::absolute(path)?,
        None => config::default_workspace(&root)?,
    };
    let mut command = Command::new(&host);
    command
        .arg("--filesystem-access-support")
        .arg("--data-dir")
        .arg(root.join("host"))
        .arg("--workspace")
        .arg(&workspace)
        .env_remove("AROS_EXECUTION_SUPERVISOR");
    let supervisor = args
        .execution_supervisor
        .as_ref()
        .or_else(|| {
            selected
                .as_ref()
                .and_then(|runtime| runtime.execution_supervisor.as_ref())
        })
        .or_else(|| {
            (selected.is_none() && args.host_binary.is_none())
                .then(|| {
                    saved
                        .as_ref()
                        .and_then(|config| config.execution_supervisor.as_ref())
                })
                .flatten()
        });
    if let Some(supervisor) = supervisor {
        command.env(
            "AROS_EXECUTION_SUPERVISOR",
            config::find_program(supervisor)?,
        );
    }
    super::platform::quiet_probe(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "The selected Host cannot report filesystem access: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    let capabilities: Vec<FilesystemAccessSupport> = serde_json::from_slice(&output.stdout)?;
    let home = match &args.research_home {
        Some(home) => Some(config::absolute(home)?),
        None => None,
    };
    let destination = relocation
        .as_ref()
        .map(|record| record.destination.clone())
        .or_else(|| home.map(|home| home.join(".aros/state")));
    let needed = root.starts_with(&workspace);
    let layout = json!({
        "data_dir": root,
        "workspace": workspace,
        "relocation_required": needed,
        "suggested_destination": destination.filter(|path| needed && !path.starts_with(&workspace)),
    });
    let value = json!({"capabilities": capabilities, "layout": layout,
        "saved_access": saved.as_ref().and_then(|value| value.external_access)});
    if args.json {
        println!("{value}");
    } else {
        println!("{}", serde_json::to_string_pretty(&value)?);
    }
    Ok(())
}
