use super::{container, invalid, BackendConfig, ExecutorOptions};
use crate::{storage, ExecutionError, FilesystemPolicy, Result, Workspace};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum ContainerNetwork {
    Named(String),
    Workspace { workspace_profile: PathBuf },
    Connection { connection_container: String, resolv_conf: PathBuf },
}

impl ContainerNetwork {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Named(name)
                if name.is_empty()
                    || name.len() > 255
                    || name == "host"
                    || name == "bridge"
                    || !name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte)) =>
            {
                Err(invalid(
                    "container network must be a deployment-assigned network name",
                ))
            }
            Self::Workspace { workspace_profile } if !workspace_profile.is_absolute() => Err(
                invalid("workspace network profile requires an absolute installation path"),
            ),
            Self::Connection { connection_container, resolv_conf } if !resolv_conf.is_absolute()
                || connection_container.len() != 64
                || !connection_container.bytes().all(|c| c.is_ascii_hexdigit()) =>
                Err(invalid("invalid connection execution network")),
            _ => Ok(()),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstalledProfile {
    format_version: u32,
    bridge_prefix: String,
    firewall_table: String,
}

pub(crate) fn bind_workspace_networks(
    options: &mut ExecutorOptions,
    workspace: &Workspace,
    state: &Path,
) -> Result<()> {
    if options.policy.network == crate::ProcessNetwork::Isolated {
        return Ok(());
    }
    for backend in &mut options.backends {
        if !options.policy.allows_backend(backend.id()) {
            continue;
        }
        let BackendConfig::Container {
            network: Some(ContainerNetwork::Workspace { workspace_profile }),
            ..
        } = backend
        else {
            continue;
        };
        if !cfg!(target_os = "linux") {
            return Err(ExecutionError::Unsupported(
                "managed workspace networks require a Linux execution host",
            ));
        }
        let path = fs::canonicalize(workspace_profile)?;
        if path.starts_with(workspace.root())
            || matches!(&workspace.process_policy.filesystem, FilesystemPolicy::Restricted {read_write,..} if read_write.iter().any(|root|path.starts_with(root)))
        {
            return Err(invalid("network profiles belong to the deployment installation, outside research write access"));
        }
        let profile: InstalledProfile = storage::read_json(&path)?;
        if profile.format_version != 1
            || !(3..=5).contains(&profile.bridge_prefix.len())
            || !profile.bridge_prefix.starts_with("or")
            || !profile
                .bridge_prefix
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
            || profile.firewall_table != format!("origo_{}", profile.bridge_prefix)
        {
            return Err(invalid(
                "workspace network profile is not a supported installed profile",
            ));
        }
        let owner = fs::read_to_string(state.join("executor-id"))?;
        let owner = owner.trim();
        if owner.len() != 32 || !owner.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(invalid("invalid execution owner identity"));
        }
        let name = format!("origo-{}-{owner}", profile.bridge_prefix);
        let bridge = format!(
            "{}{}",
            profile.bridge_prefix,
            &owner[..15 - profile.bridge_prefix.len()]
        );
        let inspect = || -> Result<Value> {
            let output =
                container::checked(backend, &["network".into(), "inspect".into(), name.clone()])?;
            let values: Vec<Value> = serde_json::from_slice(&output.stdout)?;
            values
                .into_iter()
                .next()
                .ok_or_else(|| invalid("workspace network was not found"))
        };
        let value = match inspect() {
            Ok(value) => value,
            Err(_) => {
                let created = container::checked(
                    backend,
                    &[
                        "network".into(),
                        "create".into(),
                        "--driver".into(),
                        "bridge".into(),
                        "--label".into(),
                        format!("aros.workspace={owner}"),
                        "--label".into(),
                        format!("aros.network-profile={}", profile.bridge_prefix),
                        "--opt".into(),
                        format!("com.docker.network.bridge.name={bridge}"),
                        name.clone(),
                    ],
                );
                match inspect() {
                    Ok(value) => value,
                    Err(error) => return Err(created.err().unwrap_or(error)),
                }
            }
        };
        if value["Driver"] != "bridge"
            || value["EnableIPv6"] != false
            || value["Labels"]["aros.workspace"] != owner
            || value["Labels"]["aros.network-profile"] != profile.bridge_prefix
            || value["Options"]["com.docker.network.bridge.name"] != bridge
        {
            return Err(invalid(
                "workspace network does not match its execution owner and installed profile",
            ));
        }
        let BackendConfig::Container { network, .. } = backend else {
            unreachable!()
        };
        *network = Some(ContainerNetwork::Named(name));
    }
    Ok(())
}
