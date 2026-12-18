use super::{
    super::{display, print, scope::ScopeArgs, ResearchApi, Result},
    library::reference,
};
use clap::Subcommand;
use serde_json::{json, Value};
use std::{fs::File, io::Read, path::PathBuf};

#[derive(Subcommand)]
pub(super) enum DocumentCommand {
    /// Read the complete Markdown and properties of an exact note or topic version.
    Show { reference: PathBuf },
    /// Save Markdown through the common human and Agent document owner.
    Save {
        /// Markdown file, or '-' for standard input.
        file: PathBuf,
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "note", value_parser = ["note", "topic"])]
        kind: String,
        #[arg(long)]
        base_ref: Option<PathBuf>,
        /// Profile JSON containing aliases, summary and sourced properties.
        #[arg(long)]
        profile: Option<PathBuf>,
        /// JSON array of exact source references; omitted sources are preserved.
        #[arg(long)]
        sources: Option<PathBuf>,
        /// JSON array of outgoing relations including precise selected links.
        #[arg(long)]
        relations: Option<PathBuf>,
        /// Exact working file observed in a conflict, supplied after resolving it.
        #[arg(long, conflicts_with = "working_absent")]
        working_text: Option<PathBuf>,
        /// The conflict response reported that the working file did not exist.
        #[arg(long)]
        working_absent: bool,
        #[arg(long)]
        command_id: Option<String>,
    },
}
fn text(path: PathBuf) -> Result<String> {
    if path.as_os_str() == "-" {
        let mut value = String::new();
        std::io::stdin().read_to_string(&mut value)?;
        Ok(value)
    } else {
        Ok(std::fs::read_to_string(path)?)
    }
}
pub(super) fn run(
    api: &ResearchApi,
    command: DocumentCommand,
    scope: &ScopeArgs,
    output_json: bool,
) -> Result<()> {
    let (action, mut body, command_id) = match command {
        DocumentCommand::Show { reference: path } => {
            ("read", json!({"ref":reference(path)?}), None)
        }
        DocumentCommand::Save {
            file,
            title,
            kind,
            base_ref,
            profile,
            sources,
            relations,
            working_text,
            working_absent,
            command_id,
        } => {
            let mut body = json!({"text":text(file)?,"title":title,"kind":kind});
            if let Some(path) = base_ref {
                body["base_ref"] = reference(path)?;
            }
            if let Some(path) = profile {
                body["profile"] = serde_json::to_value(serde_json::from_reader::<
                    _,
                    aros_protocol::KnowledgeDocumentProfile,
                >(File::open(path)?)?)?;
            }
            if let Some(path) = sources {
                body["sources"] = serde_json::to_value(serde_json::from_reader::<
                    _,
                    Vec<aros_protocol::KnowledgeRef>,
                >(File::open(path)?)?)?;
            }
            if let Some(path) = relations {
                body["relations"] = serde_json::to_value(serde_json::from_reader::<
                    _,
                    Vec<aros_protocol::KnowledgeDocumentRelation>,
                >(File::open(path)?)?)?;
            }
            if let Some(path) = working_text {
                body["working_text"] = text(path)?.into();
            } else if working_absent {
                body["working_text"] = Value::Null;
            }
            ("save", body, command_id)
        }
    };
    scope.add_to_body(api, &mut body)?;
    let value = if action == "save" {
        api.command(&["knowledge", "documents", action], body, command_id)?
    } else {
        api.request(&["knowledge", "documents", action], &[], Some(&body))?
    };
    print(&value, output_json, |v| {
        display::record(v, &["object", "path", "profile", "text", "relations"])
    })
}
