//! Object organization uses the same owner as the research workspace.
use super::super::{display, print, scope::ScopeArgs, ResearchApi, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Args, Default)]
pub(super) struct Filter {
    #[arg(long, value_parser = ["active", "archived", "trashed", "all"])]
    state: Option<String>,
    #[arg(long, action = clap::ArgAction::Set)]
    favorite: Option<bool>,
    #[arg(long = "label")]
    labels: Vec<String>,
    /// Exact collection reference JSON file; select its direct original members.
    #[arg(long, value_name = "REF_JSON", value_parser = filter_reference)]
    collection_ref: Option<Value>,
    /// Include members of descendant collections as well.
    #[arg(long, requires = "collection_ref")]
    include_descendants: bool,
}
impl Filter {
    pub(super) fn value(&self) -> Option<Value> {
        let mut value = json!({});
        if let Some(state) = &self.state {
            value["state"] = state.clone().into();
        }
        if let Some(favorite) = self.favorite {
            value["favorite"] = favorite.into();
        }
        if !self.labels.is_empty() {
            value["labels"] = json!(self.labels);
        }
        if let Some(reference) = &self.collection_ref {
            value["collection_ref"] = reference.clone();
        }
        if self.include_descendants {
            value["include_descendants"] = true.into();
        }
        (!value.as_object().unwrap().is_empty()).then_some(value)
    }
}
#[derive(Subcommand)]
pub(super) enum LibraryCommand {
    /// Organize original objects into a hierarchy of library collections.
    Collections {
        #[command(subcommand)]
        command: CollectionCommand,
    },
    /// Browse current objects; trashed content is excluded unless selected.
    List {
        #[arg(long, default_value = "")]
        query: String,
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        category: Option<String>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
        #[command(flatten)]
        filter: Filter,
    },
    /// Read the object's current version and organization using an exact ref JSON file.
    Show { reference: PathBuf },
    /// Set organization without changing the material's contents or version.
    Update {
        reference: PathBuf,
        #[arg(long, value_parser = ["active", "archived", "trashed"])]
        state: Option<String>,
        #[arg(long, action = clap::ArgAction::Set)]
        favorite: Option<bool>,
        /// Replace labels; repeat for multiple labels.
        #[arg(long = "label", conflicts_with = "clear_labels")]
        labels: Vec<String>,
        #[arg(long)]
        clear_labels: bool,
        #[arg(long)]
        expected_revision: Option<u64>,
        #[arg(long)]
        command_id: Option<String>,
    },
}

#[derive(Subcommand)]
pub(super) enum CollectionCommand {
    /// Read a collection and its direct member/child counts.
    Read { reference: PathBuf },
    /// List roots, direct children, or collections already containing an original.
    List {
        /// List direct children of this collection reference JSON file.
        #[arg(long, conflicts_with = "member_ref")]
        parent_ref: Option<PathBuf>,
        /// List only existing memberships of this original reference JSON file.
        #[arg(long)]
        member_ref: Option<PathBuf>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
        #[command(flatten)]
        filter: Filter,
    },
    /// Create or revise the complete collection title, description and parent.
    Save {
        #[arg(long)]
        title: String,
        /// Complete description, or '-' for standard input; use '' for no description.
        #[arg(long)]
        description: String,
        /// Exact collection version being revised, as a reference JSON file.
        #[arg(long)]
        base_ref: Option<PathBuf>,
        /// Parent reference JSON file; choose this or --root for every save.
        #[arg(long, required_unless_present = "root", conflicts_with = "root")]
        parent_ref: Option<PathBuf>,
        /// Save at the root, including when moving an existing collection.
        #[arg(long, required_unless_present = "parent_ref")]
        root: bool,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Add or remove an original without copying or changing its contents.
    Member {
        collection_ref: PathBuf,
        member_ref: PathBuf,
        #[arg(long, action = clap::ArgAction::Set, required = true)]
        present: bool,
        #[arg(long)]
        expected_revision: Option<u64>,
        #[arg(long)]
        command_id: Option<String>,
    },
}

pub(super) fn reference(path: PathBuf) -> Result<Value> {
    Ok(serde_json::to_value(serde_json::from_reader::<
        _,
        aros_protocol::KnowledgeRef,
    >(std::fs::File::open(path)?)?)?)
}

fn filter_reference(path: &str) -> std::result::Result<Value, String> {
    reference(PathBuf::from(path)).map_err(|error| error.to_string())
}
pub(super) fn run(
    api: &ResearchApi,
    command: LibraryCommand,
    scope: &ScopeArgs,
    output_json: bool,
) -> Result<()> {
    let (action, mut body, command_id) = match command {
        LibraryCommand::Collections { command } => {
            return collections(api, command, scope, output_json)
        }
        LibraryCommand::List {
            query,
            kind,
            category,
            cursor,
            limit,
            filter,
        } => {
            let mut body = json!({"query":query,"limit":limit});
            for (name, value) in [("kind", kind), ("category", category), ("cursor", cursor)] {
                if let Some(value) = value {
                    body[name] = value.into();
                }
            }
            if let Some(filter) = filter.value() {
                body["filter"] = filter;
            }
            ("list", body, None)
        }
        LibraryCommand::Show { reference: path } => ("read", json!({"ref":reference(path)?}), None),
        LibraryCommand::Update {
            reference: path,
            state,
            favorite,
            labels,
            clear_labels,
            expected_revision,
            command_id,
        } => {
            let mut body = json!({"ref":reference(path)?});
            if let Some(value) = state {
                body["state"] = value.into();
            }
            if let Some(value) = favorite {
                body["favorite"] = value.into();
            }
            if clear_labels || !labels.is_empty() {
                body["labels"] = json!(labels);
            }
            if let Some(value) = expected_revision {
                body["expected_revision"] = value.into();
            }
            ("update", body, command_id)
        }
    };
    scope.add_to_body(api, &mut body)?;
    let value = if action == "update" {
        api.command(&["knowledge", "library", action], body, command_id)?
    } else {
        api.request(&["knowledge", "library", action], &[], Some(&body))?
    };
    print(&value, output_json, |value| {
        let fields = &["ref", "title", "kind", "library"];
        if action == "list" {
            display::page(value, fields)
        } else {
            display::record(value, fields)
        }
    })
}

fn collections(
    api: &ResearchApi,
    command: CollectionCommand,
    scope: &ScopeArgs,
    output_json: bool,
) -> Result<()> {
    let (action, mut body, command_id) = match command {
        CollectionCommand::Read { reference: path } => {
            ("read", json!({"ref":reference(path)?}), None)
        }
        CollectionCommand::List {
            parent_ref,
            member_ref,
            cursor,
            limit,
            filter,
        } => {
            let mut body = json!({"limit":limit});
            for (name, path) in [("parent_ref", parent_ref), ("member_ref", member_ref)] {
                if let Some(path) = path {
                    body[name] = reference(path)?;
                }
            }
            if let Some(cursor) = cursor {
                body["cursor"] = cursor.into();
            }
            if let Some(filter) = filter.value() {
                body["library_filter"] = filter;
            }
            ("list", body, None)
        }
        CollectionCommand::Save {
            title,
            description,
            base_ref,
            parent_ref,
            root: _,
            command_id,
        } => {
            let description = if description == "-" {
                std::io::read_to_string(std::io::stdin())?
            } else {
                description
            };
            let mut body = json!({"title":title,"description":description,
                "parent_ref":parent_ref.map(reference).transpose()?.unwrap_or(Value::Null)});
            if let Some(path) = base_ref {
                body["base_ref"] = reference(path)?;
            }
            ("save", body, command_id)
        }
        CollectionCommand::Member {
            collection_ref,
            member_ref,
            present,
            expected_revision,
            command_id,
        } => {
            let mut body = json!({"collection_ref":reference(collection_ref)?,
                "member_ref":reference(member_ref)?,"present":present});
            if let Some(revision) = expected_revision {
                body["expected_revision"] = revision.into();
            }
            ("member", body, command_id)
        }
    };
    scope.add_to_body(api, &mut body)?;
    let path = &["knowledge", "library", "collections", action];
    let value = if matches!(action, "save" | "member") {
        api.command(path, body, command_id)?
    } else {
        api.request(path, &[], Some(&body))?
    };
    print(&value, output_json, |value| {
        let fields = &[
            "object",
            "parent_ref",
            "member_count",
            "child_count",
            "membership",
        ];
        match action {
            "list" => display::page(value, fields),
            "member" => display::record(
                value,
                &["collection_ref", "member_ref", "present", "revision"],
            ),
            _ => display::record(value, fields),
        }
    })
}
