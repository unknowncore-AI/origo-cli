use super::super::{display, input_text, print, scope, ResearchApi, Result};
use aros_protocol::{
    ContentBlock, KnowledgeRef, KnowledgeSynthesis, KnowledgeSynthesisPage,
    KnowledgeSynthesisRequest, KnowledgeSynthesisSelection, Scope,
};
use clap::Subcommand;
use std::{fs::File, path::PathBuf};

#[derive(Subcommand)]
pub(super) enum SynthesisCommand {
    /// List saved comparisons; reading does not start new model work.
    List {
        #[arg(long, default_value_t=50, value_parser=clap::value_parser!(u64).range(1..=200))]
        limit: u64,
        #[arg(long, value_parser=clap::value_parser!(u64).range(1..))]
        before: Option<u64>,
    },
    /// Start a durable comparison under this Session's existing Knowledge model and budget.
    Request {
        session_id: String,
        /// The comparison question, or '-' to read it from standard input.
        question: String,
        /// JSON array of {material_ref, representation_ref, overview_ref?} exact versions.
        #[arg(long)]
        materials: PathBuf,
        /// Earlier synthesis reference JSON to compare with the current selection.
        #[arg(long)]
        previous_ref: Option<PathBuf>,
        /// Additional native ContentBlock array JSON.
        #[arg(long)]
        context_file: Option<PathBuf>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Read saved progress, source coverage and the published comparison.
    Show { operation_id: String },
}

pub(super) fn run(
    api: &ResearchApi,
    command: SynthesisCommand,
    selected_scope: Scope,
    output_json: bool,
) -> Result<()> {
    let value = match command {
        SynthesisCommand::List { limit, before } => {
            let mut query = scope::query(&selected_scope);
            query.push(("limit", limit.to_string()));
            if let Some(before) = before {
                query.push(("before", before.to_string()));
            }
            let value = api.request(&["knowledge", "syntheses"], &query, None)?;
            let _: KnowledgeSynthesisPage = serde_json::from_value(value.clone())?;
            return print(&value, output_json, |value| {
                display::page(
                    value,
                    &[
                        "operation_id",
                        "question",
                        "status",
                        "phase",
                        "scope",
                        "selected_materials",
                        "synthesis_ref",
                    ],
                )
            });
        }
        SynthesisCommand::Request {
            session_id,
            question,
            materials,
            previous_ref,
            context_file,
            command_id,
        } => {
            let access = api.request(&["sessions", &session_id, "access"], &[], None)?;
            let session_scope: Scope = serde_json::from_value(access["scope"].clone())?;
            if selected_scope.user_id != session_scope.user_id
                || selected_scope.workspace_id != session_scope.workspace_id
                || selected_scope
                    .project_id
                    .as_ref()
                    .is_some_and(|project| Some(project) != session_scope.project_id.as_ref())
            {
                return Err("The selected scope differs from this Session's research scope".into());
            }
            let materials: Vec<KnowledgeSynthesisSelection> =
                serde_json::from_reader(File::open(materials)?)?;
            let previous_ref = previous_ref
                .map(|path| -> Result<KnowledgeRef> {
                    Ok(serde_json::from_reader(File::open(path)?)?)
                })
                .transpose()?;
            let context = context_file
                .map(|path| -> Result<Vec<ContentBlock>> {
                    Ok(serde_json::from_reader(File::open(path)?)?)
                })
                .transpose()?;
            let command_id = crate::id(command_id);
            let request = KnowledgeSynthesisRequest {
                command_id: command_id.clone(),
                session_id,
                question: input_text(question)?,
                scope: session_scope,
                materials,
                previous_ref,
                context,
            };
            api.command(
                &["knowledge", "syntheses"],
                serde_json::to_value(request)?,
                Some(command_id),
            )?
        }
        SynthesisCommand::Show { operation_id } => api.request(
            &["knowledge", "syntheses", &operation_id],
            &scope::query(&selected_scope),
            None,
        )?,
    };
    let _: KnowledgeSynthesis = serde_json::from_value(value.clone())?;
    print(&value, output_json, |value| {
        display::record(
            value,
            &[
                "operation_id",
                "question",
                "scope",
                "status",
                "phase",
                "summary",
                "coverage",
                "materials",
                "source_jobs",
                "completed_stages",
                "total_stages",
                "run_ids",
                "waiting_reason",
                "errors",
                "synthesis_ref",
                "synthesis_file",
                "file_error",
                "previous_ref",
                "source_run_ids",
                "part_refs",
                "reused",
            ],
        )
    })
}
