//! Workspace extension actions share the existing Research API and package owner.
use super::{display, print, ResearchApi, Result};
use aros_protocol::{
    BundledExtensionInstall, BundledExtensions, ExtensionInstallReceipt, McpPackageRequest,
    McpPackageState,
};
use clap::{Args, Subcommand};
use serde_json::{json, Value};

#[derive(Args)]
pub struct PackageArgs {
    session_id: String,
    #[arg(value_parser = ["skill", "mcp", "plugin"])]
    kind: String,
    name: String,
}

#[derive(Args)]
pub struct RuntimePackageArgs {
    session_id: String,
    #[arg(value_parser = ["mcp", "plugin"])]
    kind: String,
    name: String,
    /// Exact installed package revision, as returned by install or discover.
    #[arg(long)]
    revision: String,
}

#[derive(Subcommand)]
pub enum ExtensionCommand {
    /// Search subscribed public/team sources and bundled extensions.
    Search {
        #[arg(default_value = "")]
        query: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long, value_parser = ["skill", "mcp", "plugin"])]
        kind: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
    },
    /// Read a repository/subdirectory, marketplace or MCP URL before adding it.
    Inspect {
        #[arg(required_unless_present = "entry", conflicts_with = "entry")]
        url: Option<String>,
        #[arg(long)]
        entry: Option<String>,
        #[arg(long)]
        connection: Option<String>,
        #[arg(long)]
        session: Option<String>,
    },
    /// Add a URL: subscribe to a catalog or install a complete package.
    Add {
        url: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        expected_revision: Option<String>,
        /// Package input NAME=VALUE. Secret inputs use existing credential references.
        #[arg(long = "set", value_parser = source_assignment)]
        configuration: Vec<(String, String)>,
        /// Connect the installed MCP/plugin contributions after installation.
        #[arg(long)]
        activate: bool,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Install an entry returned by search or inspect.
    InstallSource {
        entry_id: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        expected_revision: Option<String>,
        #[arg(long = "set", value_parser = source_assignment)]
        configuration: Vec<(String, String)>,
        #[arg(long)]
        activate: bool,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Manage subscribed public and team extension catalogs.
    Sources {
        #[command(subcommand)]
        command: ExtensionSourceCommand,
    },
    /// List complete packages shipped with the installed product.
    Bundled { session_id: String },
    /// Search installed capabilities, including Skills contained in plugins.
    Catalog {
        /// Omit to use the current user's research space before creating a Session.
        session_id: Option<String>,
        #[arg(long, value_parser = ["skill", "mcp", "plugin"])]
        kind: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
    },
    /// List installed packages and bounded entrypoint previews.
    Discover {
        session_id: String,
        #[arg(long, value_parser = ["skill", "mcp", "plugin"])]
        kind: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 20, value_parser = clap::value_parser!(u64).range(1..=100))]
        limit: u64,
    },
    /// Page files in an installed or historical package directory.
    ListFiles {
        #[command(flatten)]
        package: PackageArgs,
        #[arg(long, default_value = "")]
        path: String,
        #[arg(long)]
        revision: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u64).range(1..=1000))]
        limit: u64,
    },
    /// Read a bounded package file, retaining its token and continuation offset.
    Read {
        #[command(flatten)]
        package: PackageArgs,
        path: String,
        #[arg(long)]
        revision: Option<String>,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 65536, value_parser = clap::value_parser!(u64).range(1..=1048576))]
        limit: u64,
        #[arg(long)]
        expected_token: Option<String>,
    },
    /// Install a selected source directory within the Session workspace.
    Install {
        #[command(flatten)]
        package: PackageArgs,
        source_path: String,
        #[arg(long)]
        expected_revision: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Install a shipped package by catalog ID; existing edits are preserved.
    InstallBundle {
        session_id: String,
        bundle_id: String,
        #[arg(long)]
        expected_revision: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Register an existing Skills/MCP/Plugins package without moving its files.
    Adopt {
        name: String,
        #[arg(long, default_value = "skill", value_parser = ["skill", "mcp", "plugin"])]
        kind: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        expected_revision: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Save local package edits as a version, retaining earlier versions.
    Checkpoint {
        name: String,
        #[arg(long, default_value = "skill", value_parser = ["skill", "mcp", "plugin"])]
        kind: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        expected_revision: String,
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Inspect runtime activation states of MCP/plugin package revisions.
    Runtime { session_id: String },
    /// Register and discover the selected package's MCP server contributions.
    Activate(RuntimePackageArgs),
    /// Disable future calls through a package revision, retaining task receipts.
    Disable(RuntimePackageArgs),
    /// Remove runtime registration of a package revision, retaining package files.
    Unregister(RuntimePackageArgs),
    /// Remove an installed package entry; history and modified content are retained.
    Uninstall {
        #[command(flatten)]
        package: PackageArgs,
        #[arg(long)]
        expected_revision: String,
        #[arg(long)]
        command_id: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum ExtensionSourceCommand {
    List {
        #[arg(long)]
        session: Option<String>,
    },
    Add {
        url: String,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
    Remove {
        source_id: String,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        command_id: Option<String>,
    },
}

pub(super) fn run(api: &ResearchApi, command: ExtensionCommand, output_json: bool) -> Result<()> {
    match command {
        ExtensionCommand::Search {
            query,
            session,
            kind,
            source,
            cursor,
            limit,
        } => {
            let mut params = vec![
                ("action", "source_search".into()),
                ("query", query),
                ("limit", limit.to_string()),
            ];
            optional(&mut params, "kind", kind);
            optional(&mut params, "source_id", source);
            optional(&mut params, "cursor", cursor);
            let value = api.request(&extension_path(session.as_deref()), &params, None)?;
            print(&value, output_json, |v| {
                display::page(
                    v,
                    &["entry_id", "name", "kind", "description", "version", "url"],
                )
            })
        }
        ExtensionCommand::Inspect {
            url,
            entry,
            connection,
            session,
        } => {
            let mut query = vec![("action", "source_inspect".into())];
            optional(&mut query, "url", url);
            optional(&mut query, "entry_id", entry);
            optional(&mut query, "connection", connection);
            let value = api.request(&extension_path(session.as_deref()), &query, None)?;
            print(&value, output_json, |v| {
                display::record(
                    v,
                    &[
                        "entry",
                        "source",
                        "action",
                        "components",
                        "requirements",
                        "unsupported_components",
                    ],
                )
            })
        }
        ExtensionCommand::Add {
            url,
            session,
            name,
            expected_revision,
            configuration,
            activate,
            command_id,
        } => {
            let path = extension_path(session.as_deref());
            let inspected = api.request(
                &path,
                &[("action", "source_inspect".into()), ("url", url.clone())],
                None,
            )?;
            if inspected["action"] == "subscribe" {
                let value =
                    api.command(&path, json!({"action":"source_add", "url":url}), command_id)?;
                print(&value, output_json, |v| {
                    display::record(&v["source"], &["label", "url", "kind"])
                })
            } else {
                let entry_id = inspected["entry"]["entry_id"]
                    .as_str()
                    .ok_or("The source did not return an installable entry")?
                    .to_owned();
                install_source(
                    api,
                    &path,
                    entry_id,
                    name,
                    expected_revision,
                    configuration,
                    activate,
                    command_id,
                    output_json,
                )
            }
        }
        ExtensionCommand::InstallSource {
            entry_id,
            session,
            name,
            expected_revision,
            configuration,
            activate,
            command_id,
        } => install_source(
            api,
            &extension_path(session.as_deref()),
            entry_id,
            name,
            expected_revision,
            configuration,
            activate,
            command_id,
            output_json,
        ),
        ExtensionCommand::Sources { command } => {
            let value = match command {
                ExtensionSourceCommand::List { session } => api.request(
                    &extension_path(session.as_deref()),
                    &[("action", "source_list".into())],
                    None,
                )?,
                ExtensionSourceCommand::Add {
                    url,
                    label,
                    session,
                    command_id,
                } => {
                    let mut body = json!({"action": "source_add", "url": url});
                    if let Some(label) = label {
                        body["label"] = label.into();
                    }
                    api.command(&extension_path(session.as_deref()), body, command_id)?
                }
                ExtensionSourceCommand::Remove {
                    source_id,
                    session,
                    command_id,
                } => api.command(
                    &extension_path(session.as_deref()),
                    json!({"action":"source_remove", "source_id":source_id}),
                    command_id,
                )?,
            };
            print(&value, output_json, |v| {
                if v["sources"].is_array() {
                    display::page(
                        &json!({"items":v["sources"]}),
                        &["source_id", "label", "url", "enabled"],
                    )
                } else if v["source"].is_object() {
                    display::record(&v["source"], &["source_id", "label", "url", "enabled"])
                } else {
                    display::record(v, &["source_id", "removed"])
                }
            })
        }
        ExtensionCommand::Bundled { session_id } => {
            let value = get(api, &session_id, "bundled", vec![])?;
            let _: BundledExtensions = serde_json::from_value(value.clone())?;
            print(&value, output_json, |v| {
                display::page(
                    v,
                    &[
                        "bundle_id",
                        "kind",
                        "name",
                        "version",
                        "title",
                        "description",
                        "requirements",
                    ],
                )
            })
        }
        ExtensionCommand::Catalog {
            session_id,
            kind,
            query,
            offset,
            limit,
        } => {
            let mut parameters = page_query(offset, limit);
            parameters.push(("action", "catalog".into()));
            optional(&mut parameters, "kind", kind);
            optional(&mut parameters, "query", query);
            let path = match session_id.as_deref() {
                Some(id) => vec!["sessions", id, "extensions"],
                None => vec!["extensions"],
            };
            let value = api.request(&path, &parameters, None)?;
            print(&value, output_json, |v| {
                display::page(
                    v,
                    &[
                        "ref",
                        "base_revision",
                        "capability_kind",
                        "capability_name",
                        "display_name",
                        "description",
                        "package_path",
                        "entrypoint",
                        "token",
                        "content_status",
                        "metadata_status",
                    ],
                )
            })
        }
        ExtensionCommand::Discover {
            session_id,
            kind,
            offset,
            limit,
        } => {
            let mut query = page_query(offset, limit);
            optional(&mut query, "kind", kind);
            let value = get(api, &session_id, "discover", query)?;
            print(&value, output_json, |v| {
                display::page(
                    v,
                    &[
                        "ref",
                        "base_revision",
                        "package_path",
                        "entrypoints",
                        "content_status",
                    ],
                )
            })
        }
        ExtensionCommand::ListFiles {
            package,
            path,
            revision,
            offset,
            limit,
        } => {
            let mut query = package_query(&package, revision, offset, limit);
            query.push(("path", path));
            let value = get(api, &package.session_id, "list_files", query)?;
            print(&value, output_json, |v| {
                display::page(v, &["path", "kind", "size_bytes", "workspace_path"])
            })
        }
        ExtensionCommand::Read {
            package,
            path,
            revision,
            offset,
            limit,
            expected_token,
        } => {
            let mut query = package_query(&package, revision, offset, limit);
            query.push(("path", path));
            optional(&mut query, "expected_token", expected_token);
            let value = get(api, &package.session_id, "read", query)?;
            print(&value, output_json, |v| {
                display::record(
                    v,
                    &[
                        "workspace_path",
                        "ref",
                        "base_revision",
                        "offset",
                        "size_bytes",
                        "token",
                        "next_offset",
                        if v["text"].is_string() {
                            "text"
                        } else {
                            "data_base64"
                        },
                    ],
                )
            })
        }
        ExtensionCommand::Install {
            package,
            source_path,
            expected_revision,
            command_id,
        } => {
            let body = json!({"action":"install", "source_path":source_path, "kind":package.kind,
                "name":package.name, "expected_revision":expected_revision});
            installed(
                api.command(
                    &["sessions", &package.session_id, "extensions"],
                    body,
                    command_id,
                )?,
                output_json,
            )
        }
        ExtensionCommand::InstallBundle {
            session_id,
            bundle_id,
            expected_revision,
            command_id,
        } => {
            let command_id = crate::id(command_id);
            let body = BundledExtensionInstall {
                action: "install_bundle".into(),
                bundle_id,
                command_id: command_id.clone(),
                expected_revision,
            };
            installed(
                api.command(
                    &["sessions", &session_id, "extensions"],
                    serde_json::to_value(body)?,
                    Some(command_id),
                )?,
                output_json,
            )
        }
        ExtensionCommand::Adopt {
            name,
            kind,
            session,
            expected_revision,
            command_id,
        } => retain_package(
            api,
            "adopt",
            name,
            kind,
            session,
            expected_revision,
            command_id,
            output_json,
        ),
        ExtensionCommand::Checkpoint {
            name,
            kind,
            session,
            expected_revision,
            command_id,
        } => retain_package(
            api,
            "checkpoint",
            name,
            kind,
            session,
            Some(expected_revision),
            command_id,
            output_json,
        ),
        ExtensionCommand::Runtime { session_id } => {
            let value = get(api, &session_id, "runtime", vec![])?;
            let _: Vec<McpPackageState> = serde_json::from_value(value["items"].clone())?;
            print(&value, output_json, |v| {
                display::page(
                    v,
                    &["kind", "name", "revision", "state", "server_ids", "errors"],
                )
            })
        }
        ExtensionCommand::Activate(package) => runtime(api, package, "activate", output_json),
        ExtensionCommand::Disable(package) => runtime(api, package, "disable", output_json),
        ExtensionCommand::Unregister(package) => runtime(api, package, "unregister", output_json),
        ExtensionCommand::Uninstall {
            package,
            expected_revision,
            command_id,
        } => {
            let value = api.command(&["sessions", &package.session_id, "extensions"],
                json!({"action":"uninstall", "kind":package.kind,"name":package.name,"expected_revision":expected_revision}), command_id)?;
            print(&value, output_json, |v| {
                display::record(
                    v,
                    &[
                        "kind",
                        "name",
                        "revision",
                        "status",
                        "version_path",
                        "preserved_working_copy",
                    ],
                )
            })
        }
    }
}

fn retain_package(
    api: &ResearchApi,
    action: &str,
    name: String,
    kind: String,
    session: Option<String>,
    expected_revision: Option<String>,
    command_id: Option<String>,
    output_json: bool,
) -> Result<()> {
    let path = match session.as_deref() {
        Some(id) => vec!["sessions", id, "extensions"],
        None => vec!["extensions"],
    };
    installed(
        api.command(
            &path,
            json!({"action":action, "kind":kind, "name":name,
        "expected_revision":expected_revision}),
            command_id,
        )?,
        output_json,
    )
}

fn runtime(
    api: &ResearchApi,
    package: RuntimePackageArgs,
    action: &str,
    output_json: bool,
) -> Result<()> {
    let request = McpPackageRequest {
        command_id: None,
        kind: package.kind,
        name: package.name,
        revision: package.revision,
    };
    let mut body = serde_json::to_value(request)?;
    body["action"] = action.into();
    let value = api.request(
        &["sessions", &package.session_id, "extensions"],
        &[],
        Some(&body),
    )?;
    let _: McpPackageState = serde_json::from_value(value.clone())?;
    print(&value, output_json, |v| {
        display::record(
            v,
            &["kind", "name", "revision", "state", "server_ids", "errors"],
        )
    })
}

fn installed(value: Value, output_json: bool) -> Result<()> {
    let _: ExtensionInstallReceipt = serde_json::from_value(value.clone())?;
    print(&value, output_json, |v| {
        display::record(v, &["kind", "name", "package_path"])
    })
}

fn extension_path(session: Option<&str>) -> Vec<&str> {
    match session {
        Some(id) => vec!["sessions", id, "extensions"],
        None => vec!["extensions"],
    }
}

fn source_assignment(text: &str) -> std::result::Result<(String, String), String> {
    match text.split_once('=') {
        Some((key, value)) if !key.trim().is_empty() => Ok((key.trim().into(), value.into())),
        _ => Err("Use NAME=VALUE".into()),
    }
}

#[allow(clippy::too_many_arguments)]
fn install_source(
    api: &ResearchApi,
    path: &[&str],
    entry_id: String,
    name: Option<String>,
    expected_revision: Option<String>,
    configuration: Vec<(String, String)>,
    activate: bool,
    command_id: Option<String>,
    output_json: bool,
) -> Result<()> {
    let configuration: std::collections::BTreeMap<_, _> = configuration.into_iter().collect();
    let mut body = json!({
        "action": "source_install",
        "entry_id": entry_id,
        "expected_revision": expected_revision,
        "configuration": configuration,
    });
    if let Some(name) = name {
        body["name"] = name.into();
    }
    let receipt = api.command(path, body, command_id)?;
    if activate && matches!(receipt["kind"].as_str(), Some("mcp" | "plugin")) {
        let runtime = api.request(
            path,
            &[],
            Some(&json!({"action":"activate",
            "kind":receipt["kind"], "name":receipt["name"], "revision":receipt["revision"]})),
        )?;
        return print(
            &json!({"installation":receipt, "runtime":runtime}),
            output_json,
            |v| display::record(&v["runtime"], &["kind", "name", "state", "errors"]),
        );
    }
    installed(receipt, output_json)
}

fn get(
    api: &ResearchApi,
    session: &str,
    action: &str,
    mut query: Vec<(&str, String)>,
) -> Result<Value> {
    query.push(("action", action.into()));
    api.request(&["sessions", session, "extensions"], &query, None)
}

fn page_query(offset: u64, limit: u64) -> Vec<(&'static str, String)> {
    vec![("offset", offset.to_string()), ("limit", limit.to_string())]
}

fn package_query(
    package: &PackageArgs,
    revision: Option<String>,
    offset: u64,
    limit: u64,
) -> Vec<(&'static str, String)> {
    let mut query = page_query(offset, limit);
    query.extend([
        ("kind", package.kind.clone()),
        ("name", package.name.clone()),
    ]);
    optional(&mut query, "revision", revision);
    query
}

fn optional(query: &mut Vec<(&'static str, String)>, key: &'static str, value: Option<String>) {
    if let Some(value) = value {
        query.push((key, value));
    }
}
