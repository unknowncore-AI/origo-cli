use super::*;
use aros_protocol::*;
use clap::Args;

#[derive(Subcommand)]
pub enum DiscoveryCommand {
    /// Identify this account's Universe repository and index type.
    Info {
        #[arg(long)]
        project: Option<String>,
    },
    /// List, register or remove an explicitly selected remote account endpoint.
    Peers {
        #[command(subcommand)]
        command: PeerCommand,
    },
    /// List objects or search the local/selected peer's bounded full-text index.
    Find {
        #[arg(default_value = "")]
        query: String,
        #[arg(long)]
        kind: Option<String>,
        /// Browse originals by category; all excludes derived records.
        #[arg(long, value_parser = ["all", "papers", "books", "data", "code", "web", "materials"])]
        category: Option<String>,
        #[command(flatten)]
        page: Page,
    },
    /// Read bytes from one exact immutable version, without importing it.
    Read {
        #[command(flatten)]
        reference: Reference,
        #[arg(long, default_value_t = 0)]
        offset: u64,
        #[arg(long, default_value_t = 65536)]
        limit: u64,
        #[command(flatten)]
        target: Target,
    },
    /// Read versions of an object, retaining their original origin and identity.
    History {
        origin: String,
        object_id: String,
        #[command(flatten)]
        page: Page,
    },
    /// Read incoming/outgoing pinned relations; no related object is auto-fetched.
    Related {
        #[command(flatten)]
        reference: Reference,
        #[arg(long)]
        predicate: Option<String>,
        #[arg(long, default_value = "out", value_parser = ["in", "out", "both"])]
        direction: String,
        /// Use the source_cut returned by the catalog or a relation page.
        #[arg(long)]
        through: Option<u64>,
        /// Include incoming references to earlier versions of this object.
        #[arg(long)]
        target_history: bool,
        #[command(flatten)]
        page: Page,
    },
    /// Fetch an exact peer version. copy creates a local derived object; import retains its owner.
    Pull {
        #[command(flatten)]
        reference: Reference,
        #[arg(long)]
        peer: String,
        #[arg(long,value_parser=["import","copy"])]
        mode: String,
        /// Retry with the same identity and arguments to retrieve the original receipt.
        #[arg(long)]
        command_id: String,
        /// Local destination project; omitted selects this account's user-level scope.
        #[arg(long)]
        target_project: Option<String>,
    },
}
#[derive(Subcommand)]
pub enum PeerCommand {
    List,
    /// Verify a remote endpoint and persist only its credential reference.
    Register {
        peer_id: String,
        #[arg(long)]
        url: String,
        #[arg(long)]
        label: Option<String>,
        /// Name of a protected environment variable on the Host, not its value.
        #[arg(long)]
        token_env: Option<String>,
        #[arg(long)]
        project: Option<String>,
        /// Required when replacing an existing registration.
        #[arg(long)]
        revision: Option<u64>,
    },
    Remove {
        peer_id: String,
        #[arg(long)]
        revision: u64,
    },
}
#[derive(Args)]
pub struct Target {
    /// Query this registered peer instead of the local repository.
    #[arg(long)]
    peer: Option<String>,
    /// Narrow visibility to this project (plus that account's user-shared objects).
    #[arg(long)]
    project: Option<String>,
}
#[derive(Args)]
pub struct Page {
    #[command(flatten)]
    target: Target,
    #[arg(long)]
    cursor: Option<String>,
    #[arg(long, default_value_t = 20)]
    limit: u64,
}
#[derive(Args)]
pub struct Reference {
    origin: String,
    object_id: String,
    version_id: String,
}
impl From<Reference> for KnowledgeRef {
    fn from(r: Reference) -> Self {
        Self {
            origin: r.origin,
            object_id: r.object_id,
            version_id: r.version_id,
        }
    }
}
fn url(
    base: &reqwest::Url,
    peer: Option<&str>,
    action: &str,
) -> Result<reqwest::Url, Box<dyn Error>> {
    if let Some(peer) = peer {
        endpoint(base, &["v1", "universe", "peers", peer, action])
    } else {
        endpoint(base, &["v1", "universe", action])
    }
}
fn post(
    client: &Client,
    base: &reqwest::Url,
    peer: Option<&str>,
    action: &str,
    body: &impl serde::Serialize,
) -> Result<(), Box<dyn Error>> {
    print_response(client.post(url(base, peer, action)?).json(body).send()?)
}
pub(super) fn run(
    client: &Client,
    base: &reqwest::Url,
    command: DiscoveryCommand,
) -> Result<(), Box<dyn Error>> {
    match command {
        DiscoveryCommand::Info { project } => print_response(
            client
                .get(url(base, None, "info")?)
                .query(&project.map(|p| vec![("project_id", p)]).unwrap_or_default())
                .send()?,
        ),
        DiscoveryCommand::Peers { command } => match command {
            PeerCommand::List => print_response(client.get(url(base, None, "peers")?).send()?),
            PeerCommand::Register {
                peer_id,
                url: base_url,
                label,
                token_env,
                project,
                revision,
            } => post(
                client,
                base,
                None,
                "peers",
                &UniversePeerWrite {
                    label: label.unwrap_or_else(|| peer_id.clone()),
                    peer_id,
                    base_url,
                    token_env,
                    remote_project_id: project,
                    expected_revision: revision,
                },
            ),
            PeerCommand::Remove { peer_id, revision } => print_response(
                client
                    .delete(endpoint(base, &["v1", "universe", "peers", &peer_id])?)
                    .query(&[("expected_revision", revision)])
                    .send()?,
            ),
        },
        DiscoveryCommand::Find {
            query,
            kind,
            category,
            page,
        } => post(
            client,
            base,
            page.target.peer.as_deref(),
            "find",
            &UniverseFindRequest {
                query,
                kind,
                category,
                cursor: page.cursor,
                limit: page.limit,
                project_id: page.target.project,
                ..Default::default()
            },
        ),
        DiscoveryCommand::Read {
            reference,
            offset,
            limit,
            target,
        } => post(
            client,
            base,
            target.peer.as_deref(),
            "read",
            &UniverseReadRequest {
                r#ref: reference.into(),
                offset,
                limit,
                project_id: target.project,
                ..Default::default()
            },
        ),
        DiscoveryCommand::History {
            origin,
            object_id,
            page,
        } => post(
            client,
            base,
            page.target.peer.as_deref(),
            "history",
            &UniverseHistoryRequest {
                origin,
                object_id,
                cursor: page.cursor,
                limit: page.limit,
                project_id: page.target.project,
            },
        ),
        DiscoveryCommand::Related {
            reference,
            predicate,
            direction,
            through,
            target_history,
            page,
        } => post(
            client,
            base,
            page.target.peer.as_deref(),
            "related",
            &UniverseRelatedRequest {
                r#ref: reference.into(),
                predicate,
                direction: Some(serde_json::from_value(json!(direction))?),
                through,
                target_history: target_history.then_some(true),
                cursor: page.cursor,
                limit: page.limit,
                project_id: page.target.project,
            },
        ),
        DiscoveryCommand::Pull {
            reference,
            peer,
            mode,
            command_id,
            target_project,
        } => post(
            client,
            base,
            Some(&peer),
            "pull",
            &UniversePullRequest {
                r#ref: reference.into(),
                command_id,
                target_project_id: target_project,
                mode: if mode == "copy" {
                    UniversePullMode::Copy
                } else {
                    UniversePullMode::Import
                },
            },
        ),
    }
}
