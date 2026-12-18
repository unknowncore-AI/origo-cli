use super::super::{display, input_text, print, scope, ResearchApi, Result};
use aros_protocol::{
    ContentBlock, KnowledgeOverview, KnowledgeOverviewDetail, KnowledgeOverviewRequest,
    KnowledgeRef, Scope,
};
use clap::Subcommand;
use std::{fs::File, path::PathBuf};

#[derive(Subcommand)]
pub(super) enum OverviewCommand {
    /// Interpret an exact material version using this Session's Knowledge model and allowance.
    Request {
        session_id: String,
        /// JSON reference containing origin, object_id and version_id.
        material_ref: PathBuf,
        /// Exact parsed-text reference JSON; an absent parse remains unavailable.
        #[arg(long)]
        representation_ref: Option<PathBuf>,
        #[arg(long, default_value = "overview", value_parser = ["overview", "detailed"])]
        detail: String,
        /// Research question, or '-' to read it from standard input.
        #[arg(long)]
        question: Option<String>,
        /// Additional native ContentBlock array JSON, including images when supported.
        #[arg(long)]
        context_file: Option<PathBuf>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Read a saved request, its coverage, source versions and current Run identities.
    Show { operation_id: String },
}

pub(super) fn run(
    api: &ResearchApi,
    command: OverviewCommand,
    scope: Scope,
    output_json: bool,
) -> Result<()> {
    let value = match command {
        OverviewCommand::Request {
            session_id,
            material_ref,
            representation_ref,
            detail,
            question,
            context_file,
            command_id,
        } => {
            let session_scope: Scope = serde_json::from_value(
                api.request(&["sessions", &session_id, "access"], &[], None)?["scope"].clone(),
            )?;
            if session_scope.user_id != scope.user_id
                || session_scope.workspace_id != scope.workspace_id
                || scope
                    .project_id
                    .as_ref()
                    .is_some_and(|project| Some(project) != session_scope.project_id.as_ref())
            {
                return Err("The selected scope differs from this Session's research scope".into());
            }
            let material_ref: KnowledgeRef = serde_json::from_reader(File::open(material_ref)?)?;
            let representation_ref = representation_ref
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
            let request = KnowledgeOverviewRequest {
                command_id: command_id.clone(),
                session_id,
                scope: session_scope,
                material_ref,
                representation_ref,
                detail: Some(match detail.as_str() {
                    "detailed" => KnowledgeOverviewDetail::Detailed,
                    _ => KnowledgeOverviewDetail::Overview,
                }),
                question: question.map(input_text).transpose()?,
                context,
            };
            api.command(
                &["knowledge", "overviews"],
                serde_json::to_value(request)?,
                Some(command_id),
            )?
        }
        OverviewCommand::Show { operation_id } => api.request(
            &["knowledge", "overviews", &operation_id],
            &scope::query(&scope),
            None,
        )?,
    };
    let _: KnowledgeOverview = serde_json::from_value(value.clone())?;
    print(&value, output_json, |v| {
        display::record(
            v,
            &[
                "operation_id",
                "scope",
                "status",
                "detail",
                "material_ref",
                "representation_ref",
                "completed_stages",
                "total_stages",
                "run_ids",
                "waiting_reason",
                "error",
                "errors",
                "overview_ref",
                "coverage",
                "summary",
                "request_view",
                "source_run_ids",
                "reused",
            ],
        )
    })
}
