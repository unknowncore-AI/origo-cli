use super::{display, print, ResearchApi, Result};
use aros_protocol::{
    ExplanationConfiguration, ExplanationConfigureRequest, StepExplanationPage,
    StepExplanationSource,
};
use clap::{ArgAction, Subcommand};
use serde_json::Value;

#[derive(Subcommand)]
pub enum ExplanationCommand {
    /// Read the enabled languages, configuration revision and active jobs.
    Config { session_id: String },
    /// Replace the language selection for future explanations; existing jobs are retained.
    Configure {
        session_id: String,
        #[arg(long, required = true, action = ArgAction::Set)]
        enabled: bool,
        /// Explicit language tags. Repeat the flag; an empty list clears the selection.
        #[arg(long = "language")]
        languages: Vec<String>,
        #[arg(long)]
        revision: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Read Spectrum for a Step (use "initial" for Step 0), or a saved source version.
    Show {
        session_id: String,
        step_id: String,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        source_version: Option<String>,
    },
    /// Read the frozen source and native record references of an explanation.
    Source {
        session_id: String,
        step_id: String,
        #[arg(long)]
        source_version: String,
    },
}

pub(super) fn run(api: &ResearchApi, command: ExplanationCommand, output_json: bool) -> Result<()> {
    match command {
        ExplanationCommand::Config { session_id } => configuration(
            api.request(
                &["sessions", &session_id, "explanations", "config"],
                &[],
                None,
            )?,
            output_json,
        ),
        ExplanationCommand::Configure {
            session_id,
            enabled,
            languages,
            revision,
            command_id,
        } => {
            let request = ExplanationConfigureRequest {
                languages,
                enabled: Some(enabled),
                expected_revision: Some(revision),
                command_id: command_id.clone(),
            };
            configuration(
                api.command_method(
                    reqwest::Method::PUT,
                    &["sessions", &session_id, "explanations", "config"],
                    serde_json::to_value(request)?,
                    command_id,
                )?,
                output_json,
            )
        }
        ExplanationCommand::Show {
            session_id,
            step_id,
            language,
            source_version,
        } => {
            let mut query = Vec::new();
            if let Some(language) = language {
                query.push(("language", language));
            }
            if let Some(version) = source_version {
                query.push(("source_version", version));
            }
            let value = api.request(
                &["sessions", &session_id, "steps", &step_id, "explanations"],
                &query,
                None,
            )?;
            let _: StepExplanationPage = serde_json::from_value(value.clone())?;
            print(&value, output_json, |v| {
                format!(
                    "{}\n\n{}",
                    display::record(v, &["session_id", "step_id"]),
                    display::page(
                        v,
                        &[
                            "ordinal",
                            "language",
                            "status",
                            "partial",
                            "waiting_reason",
                            "error",
                            "text",
                        ],
                    )
                )
            })
        }
        ExplanationCommand::Source {
            session_id,
            step_id,
            source_version,
        } => {
            let value = api.request(
                &[
                    "sessions",
                    &session_id,
                    "steps",
                    &step_id,
                    "explanations",
                    "source",
                ],
                &[("source_version", source_version)],
                None,
            )?;
            let _: StepExplanationSource = serde_json::from_value(value.clone())?;
            print(&value, output_json, |v| {
                display::record(
                    v,
                    &[
                        "schema",
                        "session_id",
                        "scope",
                        "original_goal",
                        "goal",
                        "step",
                        "native_refs",
                        "source_refs",
                        "previous_source_version",
                    ],
                )
            })
        }
    }
}

fn configuration(value: Value, output_json: bool) -> Result<()> {
    let _: ExplanationConfiguration = serde_json::from_value(value.clone())?;
    print(&value, output_json, |v| {
        display::record(
            v,
            &[
                "session_id",
                "revision",
                "enabled",
                "languages",
                "active_job_ids",
                "updated_at",
            ],
        )
    })
}
