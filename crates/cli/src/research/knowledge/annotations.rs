use super::{
    super::{display, input_text, print, scope::ScopeArgs, ResearchApi, Result},
    library::reference,
};
use clap::Subcommand;
use serde_json::json;
use std::{fs::File, path::PathBuf};

#[derive(Subcommand)]
pub(super) enum AnnotationCommand {
    /// List current annotations on an exact source version.
    List {
        source_ref: PathBuf,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
    },
    /// Read an exact annotation version and its source location.
    Show { reference: PathBuf },
    /// Write a source annotation; use '-' for text from standard input.
    Save {
        source_ref: PathBuf,
        text: String,
        #[arg(long)]
        title: Option<String>,
        /// Exact annotation version being revised, as a ref JSON file.
        #[arg(long)]
        base_ref: Option<PathBuf>,
        /// Source location JSON: pointer, offset/length in UTF-8 bytes, quote, page.
        #[arg(long)]
        anchor: Option<PathBuf>,
        #[arg(long)]
        command_id: Option<String>,
    },
}
pub(super) fn run(
    api: &ResearchApi,
    command: AnnotationCommand,
    scope: &ScopeArgs,
    output_json: bool,
) -> Result<()> {
    let (action, mut body, command_id) = match command {
        AnnotationCommand::List {
            source_ref,
            cursor,
            limit,
        } => {
            let mut body = json!({"ref":reference(source_ref)?,"limit":limit});
            if let Some(cursor) = cursor {
                body["cursor"] = cursor.into();
            }
            ("list", body, None)
        }
        AnnotationCommand::Show { reference: path } => {
            ("read", json!({"ref":reference(path)?}), None)
        }
        AnnotationCommand::Save {
            source_ref,
            text,
            title,
            base_ref,
            anchor,
            command_id,
        } => {
            let mut body = json!({"source_ref":reference(source_ref)?,"text":input_text(text)?});
            if let Some(title) = title {
                body["title"] = title.into();
            }
            if let Some(path) = base_ref {
                body["base_ref"] = reference(path)?;
            }
            if let Some(path) = anchor {
                body["anchor"] = serde_json::to_value(serde_json::from_reader::<
                    _,
                    aros_protocol::KnowledgeAnnotationAnchor,
                >(File::open(path)?)?)?;
            }
            ("save", body, command_id)
        }
    };
    scope.add_to_body(api, &mut body)?;
    let value = if action == "save" {
        api.command(&["knowledge", "annotations", action], body, command_id)?
    } else {
        api.request(&["knowledge", "annotations", action], &[], Some(&body))?
    };
    print(&value, output_json, |value| {
        let fields = &["object", "text", "source_ref", "anchor"];
        if action == "list" {
            display::page(value, fields)
        } else {
            display::record(value, fields)
        }
    })
}
