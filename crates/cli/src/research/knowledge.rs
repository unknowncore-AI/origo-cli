use super::{display, input_text, print, scope::ScopeArgs, ResearchApi, Result};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::json;

mod agent;
mod annotations;
mod documents;
mod library;
mod overview;
mod synthesis;

#[derive(Args)]
pub struct KnowledgeArgs {
    #[command(flatten)]
    scope: ScopeArgs,
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: KnowledgeCommand,
}
impl KnowledgeArgs {
    pub fn supports_shared(&self) -> bool {
        matches!(
            &self.command,
            KnowledgeCommand::Agent { .. }
                | KnowledgeCommand::Library { .. }
                | KnowledgeCommand::Annotations { .. }
                | KnowledgeCommand::Document { .. }
                | KnowledgeCommand::Query { .. }
        )
    }
}
#[derive(Clone, Copy, ValueEnum)]
enum TaskKind {
    Acquisition,
    Search,
}
impl TaskKind {
    fn path(self) -> &'static str {
        match self {
            Self::Acquisition => "acquisitions",
            Self::Search => "searches",
        }
    }
}
#[derive(Subcommand)]
enum KnowledgeCommand {
    /// Organize materials, notes and topics without changing their contents.
    Library {
        #[command(subcommand)]
        command: library::LibraryCommand,
    },
    /// Read or write annotations linked to precise source passages.
    Annotations {
        #[command(subcommand)]
        command: annotations::AnnotationCommand,
    },
    /// Read and edit complete notes and topics, with sourced properties and links.
    Document {
        #[command(subcommand)]
        command: documents::DocumentCommand,
    },
    /// Inspect or continue a finite Knowledge Agent task using its saved identity.
    Agent {
        #[command(subcommand)]
        command: agent::AgentCommand,
    },
    /// Compare selected material versions and retain their sources and disagreements.
    Synthesis {
        #[command(subcommand)]
        command: synthesis::SynthesisCommand,
    },
    /// Request an interpretation of a saved material version or read its progress.
    Overview {
        #[command(subcommand)]
        command: overview::OverviewCommand,
    },
    /// Acquire and parse workspace paths or URLs; work continues in the research worker.
    Acquire {
        #[arg(required=true,num_args=1..)]
        sources: Vec<String>,
        #[arg(long, default_value = ".")]
        directory: String,
        #[arg(long)]
        no_parse: bool,
        #[arg(long,default_value="off",value_parser=["off","auto","force"])]
        ocr: String,
        #[arg(long)]
        media_type: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Search acquired text with a bounded cursor; this does not search the Internet.
    Query {
        query: String,
        #[arg(long,default_value="literal",value_parser=["literal","fts"])]
        syntax: String,
        #[arg(long,default_value_t=20,value_parser=clap::value_parser!(u64).range(1..=100))]
        limit: u64,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        include_history: bool,
        #[command(flatten)]
        filter: library::Filter,
    },
    /// Start a search through configured literature/web providers.
    Search {
        query: String,
        #[arg(long = "provider")]
        providers: Vec<String>,
        #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u64).range(1..=10))]
        limit: u64,
        #[arg(long)]
        command_id: Option<String>,
    },
    Providers,
    Tasks {
        #[arg(long, value_enum, default_value = "acquisition")]
        kind: TaskKind,
        #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u64).range(1..=200))]
        limit: u64,
        #[arg(long)]
        before: Option<u64>,
    },
    Task {
        operation_id: String,
        #[arg(long, value_enum, default_value = "acquisition")]
        kind: TaskKind,
    },
    Changes {
        #[arg(long, default_value_t = 0)]
        after: u64,
        #[arg(long,default_value_t=50,value_parser=clap::value_parser!(u64).range(1..=200))]
        limit: u64,
    },
}
pub(super) fn run(api: &ResearchApi, args: KnowledgeArgs) -> Result<()> {
    let command = match args.command {
        KnowledgeCommand::Agent { command } => {
            return agent::run(api, command, &args.scope, args.json)
        }
        KnowledgeCommand::Library { command } => {
            return library::run(api, command, &args.scope, args.json)
        }
        KnowledgeCommand::Annotations { command } => {
            return annotations::run(api, command, &args.scope, args.json)
        }
        KnowledgeCommand::Document { command } => {
            return documents::run(api, command, &args.scope, args.json)
        }
        KnowledgeCommand::Query {
            query: text,
            syntax,
            limit,
            cursor,
            include_history,
            filter,
        } => {
            let mut body = json!({"query":input_text(text)?,"syntax":syntax,"limit":limit,"include_history":include_history});
            args.scope.add_to_body(api, &mut body)?;
            if let Some(filter) = filter.value() {
                body["library_filter"] = filter;
            }
            if let Some(cursor) = cursor {
                body["cursor"] = cursor.into();
            }
            return print(
                &api.request(&["knowledge", "query"], &[], Some(&body))?,
                args.json,
                |v| {
                    display::page(
                        v,
                        &[
                            "ref",
                            "title",
                            "excerpt",
                            "excerpt_start",
                            "overview_ref",
                            "summary",
                            "overview_coverage",
                            "overview_applicability",
                            "request_view",
                        ],
                    )
                },
            );
        }
        other => other,
    };
    let scope = args.scope.resolve(api)?;
    let mut query = super::scope::query(&scope);
    let value = match command {
        KnowledgeCommand::Agent { .. }
        | KnowledgeCommand::Library { .. }
        | KnowledgeCommand::Annotations { .. }
        | KnowledgeCommand::Document { .. }
        | KnowledgeCommand::Query { .. } => unreachable!(),
        KnowledgeCommand::Synthesis { command } => {
            return synthesis::run(api, command, scope, args.json)
        }
        KnowledgeCommand::Overview { command } => {
            return overview::run(api, command, scope, args.json)
        }
        KnowledgeCommand::Acquire {
            sources,
            directory,
            no_parse,
            ocr,
            media_type,
            command_id,
        } => {
            let sources = sources
                .into_iter()
                .map(|source| {
                    let mut value = json!({"parse":!no_parse,"ocr":ocr});
                    let kind = if source.starts_with("http://") || source.starts_with("https://") {
                        "url"
                    } else {
                        "path"
                    };
                    value[kind] = source.into();
                    if let Some(media) = &media_type {
                        value["media_type"] = media.clone().into();
                    }
                    value
                })
                .collect::<Vec<_>>();
            api.command(
                &["knowledge", "acquisitions"],
                json!({"scope":scope,"sources":sources,"working_directory":directory}),
                command_id,
            )?
        }
        KnowledgeCommand::Search {
            query: text,
            providers,
            limit,
            command_id,
        } => {
            let mut body = json!({"scope":scope,"query":input_text(text)?,"limit":limit});
            if !providers.is_empty() {
                body["providers"] = json!(providers);
            }
            api.command(&["knowledge", "searches"], body, command_id)?
        }
        KnowledgeCommand::Providers => {
            return print(
                &api.request(&["knowledge", "providers"], &query, None)?,
                args.json,
                |v| {
                    display::page(
                        v,
                        &[
                            "id",
                            "provider_id",
                            "name",
                            "kind",
                            "configured",
                            "available",
                            "endpoint",
                        ],
                    )
                },
            )
        }
        KnowledgeCommand::Task { operation_id, kind } => {
            api.request(&["knowledge", kind.path(), &operation_id], &query, None)?
        }
        KnowledgeCommand::Tasks {
            kind,
            limit,
            before,
        } => {
            query.push(("limit", limit.to_string()));
            if let Some(before) = before {
                query.push(("before", before.to_string()));
            }
            return print(
                &api.request(&["knowledge", kind.path()], &query, None)?,
                args.json,
                |v| display::page(v, &["operation_id", "query", "status", "finished", "total"]),
            );
        }
        KnowledgeCommand::Changes { after, limit } => {
            query.extend([("after", after.to_string()), ("limit", limit.to_string())]);
            return print(
                &api.request(&["knowledge", "changes"], &query, None)?,
                args.json,
                |v| display::page(v, &["seq", "operation_id", "result"]),
            );
        }
    };
    print(&value, args.json, |v| {
        display::record(
            v,
            &[
                "operation_id",
                "status",
                "query",
                "items",
                "results",
                "error",
            ],
        )
    })
}
