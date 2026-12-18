use super::invalid;
use crate::{FilesystemPolicy, Result, Workspace};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};
use typed_path::{Utf8UnixPath, Utf8WindowsComponent, Utf8WindowsPath, Utf8WindowsPrefix};

pub(crate) struct ContainerPaths {
    windows: bool,
    mappings: Vec<PathMapping>,
}

struct PathMapping {
    source: String,
    target: String,
    host: String,
    workspace: bool,
}

impl ContainerPaths {
    pub fn new(workspace: &Workspace) -> Result<Self> {
        let mut paths = Self::from_root(path_text(workspace.root())?)?;
        for target in process_mounts(workspace, false).keys() {
            paths.register(path_text(target)?)?;
        }
        for entry in fs::read_dir(workspace.root())? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let kind = entry.file_type()?;
            if kind.is_dir() {
                paths.research_entry(name)?;
            } else {
                paths.mappings.retain(|mapping| {
                    !mapping.workspace
                        || mapping.target == "/workspace"
                        || mapping.target != format!("/{name}")
                });
            }
        }
        Ok(paths)
    }

    pub(crate) fn from_root(root: &str) -> Result<Self> {
        let windows = Utf8WindowsPath::new(root).is_absolute();
        let source = if windows {
            windows_source(root)?
        } else {
            root.into()
        };
        let mut paths = Self {
            windows,
            mappings: vec![PathMapping {
                source,
                target: "/workspace".into(),
                host: root.into(),
                workspace: true,
            }],
        };
        for name in std::iter::once("Sessions").chain(crate::USER_SHARED_DIRECTORIES) {
            paths.research_entry(name)?;
        }
        Ok(paths)
    }

    fn research_entry(&mut self, name: &str) -> Result<()> {
        let target = format!("/{name}");
        if !research_entry_name(name)
            || self.mappings.iter().any(|mapping| {
                mapping.target == target
                    || (!mapping.workspace
                        && Utf8UnixPath::new(&mapping.target).starts_with(&target))
            })
            || (self.has_native_workspace_alias()
                && Utf8UnixPath::new(&self.mappings[0].source).starts_with(&target))
        {
            return Ok(());
        }
        let root = &self.mappings[0];
        let host = if self.windows {
            Utf8WindowsPath::new(&root.host).join(name).to_string()
        } else {
            Utf8UnixPath::new(&root.host).join(name).to_string()
        };
        let source = if self.windows {
            windows_source(&host)?
        } else {
            host.clone()
        };
        self.mappings.push(PathMapping {
            source,
            target,
            host,
            workspace: true,
        });
        Ok(())
    }

    pub fn has_native_workspace_alias(&self) -> bool {
        !self.windows && self.mappings[0].source != "/workspace"
    }

    pub fn source(&self, path: &Path) -> Result<String> {
        let value = path_text(path)?;
        if self.windows {
            windows_source(value)
        } else {
            Ok(value.into())
        }
    }

    pub(crate) fn register(&mut self, source: &str) -> Result<()> {
        let host = source.to_owned();
        let source = if self.windows {
            windows_source(source)?
        } else {
            source.into()
        };
        let existing = self.project(&source);
        let target = if self.windows {
            match &existing {
                Some(target) => target.clone(),
                None => windows_target(&source)?,
            }
        } else {
            source.clone()
        };
        if target == "/"
            || target == "/workspace"
            || (!self.windows && Utf8UnixPath::new(&target).starts_with("/workspace"))
            || ["/proc", "/sys", "/dev"]
                .iter()
                .any(|root| Utf8UnixPath::new(&target).starts_with(root))
        {
            return Err(invalid(
                "container process mounts cannot replace the image root or research workspace",
            ));
        }
        if let Some(mapping) = self
            .mappings
            .iter_mut()
            .find(|mapping| mapping.source == source)
        {
            if host.starts_with(r"\\?\") {
                mapping.host = host;
            }
        } else if existing.is_none() {
            self.mappings.push(PathMapping {
                source,
                target,
                host,
                workspace: false,
            });
        }
        Ok(())
    }

    fn projections(&self, value: &str) -> Vec<(usize, String)> {
        let source = if self.windows {
            let Ok(source) = windows_source(value) else {
                return Vec::new();
            };
            source
        } else {
            Utf8UnixPath::new(value).normalize().to_string()
        };
        self.mappings
            .iter()
            .filter_map(|mapping| {
                let root = &mapping.source;
                let target = &mapping.target;
                let suffix = if self.windows {
                    Utf8WindowsPath::new(&source)
                        .strip_prefix(root)
                        .ok()?
                        .with_unix_encoding()
                        .to_string()
                } else {
                    Utf8UnixPath::new(&source)
                        .strip_prefix(root)
                        .ok()?
                        .to_string()
                };
                let path = if suffix.is_empty() {
                    target.clone()
                } else {
                    format!("{target}/{suffix}")
                };
                Some((root.len(), path))
            })
            .collect()
    }

    pub fn project(&self, value: &str) -> Option<String> {
        self.projections(value)
            .into_iter()
            .max_by_key(|(length, _)| *length)
            .map(|(_, path)| path)
    }

    pub fn target(&self, path: &Path) -> Result<String> {
        self.project(path_text(path)?)
            .ok_or_else(|| invalid("path is outside the selected container mounts"))
    }

    pub fn restore(&self, value: &str) -> Option<String> {
        let path = Utf8UnixPath::new(value).normalize();
        self.mappings
            .iter()
            .filter_map(|mapping| {
                let suffix = path.strip_prefix(&mapping.target).ok()?;
                let host = if suffix.as_str().is_empty() {
                    mapping.host.clone()
                } else if self.windows {
                    Utf8WindowsPath::new(&mapping.host)
                        .join(suffix.with_windows_encoding())
                        .to_string()
                } else {
                    Utf8UnixPath::new(&mapping.host).join(suffix).to_string()
                };
                Some((mapping.target.len(), host))
            })
            .max_by_key(|(length, _)| *length)
            .map(|(_, host)| host)
    }

    pub fn mount_target(&self, path: &Path) -> Result<String> {
        let value = path_text(path)?;
        self.project(value)
            .or_else(|| (!self.windows).then(|| value.into()))
            .ok_or_else(|| invalid("path is outside the selected container mounts"))
    }

    fn mount_targets(&self, path: &Path) -> Result<BTreeSet<String>> {
        let value = path_text(path)?;
        let mut targets: BTreeSet<_> = self
            .projections(value)
            .into_iter()
            .map(|(_, target)| target)
            .collect();
        if !self.windows {
            targets.insert(value.into());
        }
        if targets.is_empty() {
            return Err(invalid("path is outside the selected container mounts"));
        }
        Ok(targets)
    }

    pub fn workspace_mounts(
        &self,
        workspace: &Workspace,
    ) -> Result<BTreeMap<String, (String, bool)>> {
        let mut mounts = BTreeMap::new();
        for mapping in self.mappings.iter().filter(|mapping| mapping.workspace) {
            let path = Path::new(&mapping.host);
            let metadata = match fs::symlink_metadata(path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if !metadata.is_dir() {
                continue;
            }
            let read_only = workspace
                .write_roots
                .as_ref()
                .is_some_and(|roots| !roots.iter().any(|root| path.starts_with(root)));
            mounts.insert(mapping.target.clone(), (mapping.source.clone(), read_only));
        }
        if self.has_native_workspace_alias() {
            let root = &self.mappings[0];
            let read_only = mounts["/workspace"].1;
            mounts.insert(root.source.clone(), (root.source.clone(), read_only));
        }
        for root in workspace.write_roots.iter().flatten() {
            for target in self.mount_targets(root)? {
                mounts.insert(target, (self.source(root)?, false));
            }
        }
        Ok(mounts)
    }

    pub fn mounts(
        &self,
        mounts: BTreeMap<PathBuf, (PathBuf, bool)>,
    ) -> Result<BTreeMap<String, (String, bool)>> {
        let mut projected = BTreeMap::<String, (String, bool)>::new();
        for (target, (source, read_only)) in mounts {
            let source = self.source(&source)?;
            for target in self.mount_targets(&target)? {
                if let Some((previous, previous_read_only)) = projected.get_mut(&target) {
                    if previous != &source {
                        return Err(invalid(
                            "container mount aliases resolve to different sources",
                        ));
                    }
                    *previous_read_only &= read_only;
                } else {
                    projected.insert(target, (source.clone(), read_only));
                }
            }
        }
        Ok(projected)
    }

    pub fn program(&self, value: &str) -> String {
        self.project(value).unwrap_or_else(|| value.into())
    }

    pub fn environment(&self, environment: BTreeMap<String, String>) -> BTreeMap<String, String> {
        environment
            .into_iter()
            .map(|(key, value)| {
                let value = if !key.eq_ignore_ascii_case("PATH") {
                    self.project(&value).unwrap_or(value)
                } else {
                    value
                };
                (key, value)
            })
            .collect()
    }

    pub fn prepend_search_path(&self, paths: &[PathBuf], base: &OsStr) -> Result<String> {
        let mut entries = paths
            .iter()
            .map(|path| {
                let path = self.program(path_text(path)?);
                if path.contains(':') {
                    return Err(invalid(
                        "environment PATH entry is not a mounted Linux path",
                    ));
                }
                Ok(path)
            })
            .collect::<Result<Vec<_>>>()?;
        let base = base
            .to_str()
            .ok_or_else(|| invalid("container PATH must be UTF-8"))?;
        if !base.is_empty() {
            entries.push(base.into());
        }
        Ok(entries.join(":"))
    }
}

fn research_entry_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\\', ':', '\0'])
        && !matches!(
            name,
            "bin"
                | "boot"
                | "dev"
                | "etc"
                | "home"
                | "host"
                | "lib"
                | "lib32"
                | "lib64"
                | "libx32"
                | "lost+found"
                | "media"
                | "mnt"
                | "opt"
                | "proc"
                | "root"
                | "run"
                | "sbin"
                | "srv"
                | "sys"
                | "tmp"
                | "usr"
                | "var"
                | "workspace"
        )
}

pub(super) fn process_mounts(
    workspace: &Workspace,
    scoped: bool,
) -> BTreeMap<PathBuf, (PathBuf, bool)> {
    let mut mounts = BTreeMap::new();
    if let FilesystemPolicy::Restricted {
        read_only,
        read_write,
    } = &workspace.process_policy.filesystem
    {
        for path in read_only.iter().chain(read_write) {
            if !path.starts_with(workspace.root()) {
                mounts.insert(path.clone(), (path.clone(), true));
            }
        }
        if !scoped {
            for path in read_write {
                if !path.starts_with(workspace.root()) {
                    mounts.insert(path.clone(), (path.clone(), false));
                }
            }
        }
    }
    for path in &workspace.process_grants.read_only {
        mounts.insert(path.clone(), (path.clone(), true));
    }
    for path in &workspace.process_grants.read_write {
        mounts.insert(path.clone(), (path.clone(), false));
    }
    for alias in workspace.process_aliases.iter() {
        mounts.insert(
            alias.target.clone(),
            (
                alias.source.clone(),
                !alias.writable || (scoped && !alias.service),
            ),
        );
    }
    mounts
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| invalid("container paths must be UTF-8"))
}

fn windows_parts(value: &str) -> Result<(String, String, String)> {
    let path = Utf8WindowsPath::new(value);
    if !path.is_absolute() {
        return Err(invalid("container source must be an absolute host path"));
    }
    let mut parts = path.components();
    let Some(Utf8WindowsComponent::Prefix(prefix)) = parts.next() else {
        return Err(invalid(
            "container source requires a Windows drive or share",
        ));
    };
    let (source, target) = match prefix.kind() {
        Utf8WindowsPrefix::Disk(drive) | Utf8WindowsPrefix::VerbatimDisk(drive) => (
            format!("{}:", drive.to_ascii_uppercase()),
            format!("/host/{}", drive.to_ascii_lowercase()),
        ),
        Utf8WindowsPrefix::UNC(server, share) | Utf8WindowsPrefix::VerbatimUNC(server, share) => (
            format!(r"\\{server}\{share}"),
            format!("/host/unc/{server}/{share}"),
        ),
        _ => {
            return Err(invalid(
                "container source requires a Windows drive or share",
            ))
        }
    };
    let suffix = parts
        .filter_map(|part| match part {
            Utf8WindowsComponent::Normal(value) => Some(value),
            Utf8WindowsComponent::ParentDir => Some(".."),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/");
    Ok((source, target, suffix))
}

fn windows_source(value: &str) -> Result<String> {
    let (prefix, _, suffix) = windows_parts(value)?;
    Ok(
        Utf8WindowsPath::new(&format!(r"{prefix}\{}", suffix.replace('/', r"\")))
            .normalize()
            .to_string(),
    )
}

fn windows_target(value: &str) -> Result<String> {
    let (_, prefix, suffix) = windows_parts(value)?;
    Ok(if suffix.is_empty() {
        prefix
    } else {
        format!("{prefix}/{suffix}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_mounts_share_one_projection_for_programs_state_and_image_path() {
        let mut paths =
            ContainerPaths::from_root(r"\\?\C:\Users\researcher\Research space").unwrap();
        paths.register(r"\\?\D:\Shared tools\solver").unwrap();
        paths.register(r"\\?\UNC\lab\software\optics").unwrap();
        assert_eq!(
            paths
                .restore("/workspace/Sessions/s/workspace/input.txt")
                .unwrap(),
            r"\\?\C:\Users\researcher\Research space\Sessions\s\workspace\input.txt"
        );
        assert_eq!(
            paths.restore("/host/unc/lab/software/optics/data").unwrap(),
            r"\\?\UNC\lab\software\optics\data"
        );
        assert_eq!(paths.restore("/workspace/../unmounted/file"), None);
        assert!(!paths.has_native_workspace_alias());
        assert_eq!(
            paths
                .source(Path::new(r"\\?\C:\Users\researcher\Research space"))
                .unwrap(),
            r"C:\Users\researcher\Research space"
        );
        assert_eq!(
            paths
                .source(Path::new(r"\\?\UNC\lab\software\optics"))
                .unwrap(),
            r"\\lab\software\optics"
        );
        assert_eq!(
            paths
                .project(r"c:\Users\researcher\Research space\Sessions\s\workspace")
                .unwrap(),
            "/Sessions/s/workspace"
        );
        assert_eq!(
            paths.project(r"\\lab\software\optics\data").unwrap(),
            "/host/unc/lab/software/optics/data"
        );
        assert_eq!(
            paths.program(r"D:\Shared tools\solver\bin\solver"),
            "/host/d/Shared tools/solver/bin/solver"
        );
        let mounts = paths
            .mounts(BTreeMap::from([
                (
                    PathBuf::from(r"D:\Shared tools\solver"),
                    (PathBuf::from(r"\\?\D:\Shared tools\solver"), true),
                ),
                (
                    PathBuf::from(r"\\?\D:\Shared tools\solver"),
                    (PathBuf::from(r"\\?\D:\Shared tools\solver"), true),
                ),
            ]))
            .unwrap();
        assert_eq!(
            mounts,
            BTreeMap::from([(
                "/host/d/Shared tools/solver".into(),
                (r"D:\Shared tools\solver".into(), true)
            )])
        );
        assert_eq!(
            paths
                .prepend_search_path(
                    &[PathBuf::from(r"D:\Shared tools\solver\bin")],
                    OsStr::new("/usr/local/bin:/usr/bin:/bin")
                )
                .unwrap(),
            "/host/d/Shared tools/solver/bin:/usr/local/bin:/usr/bin:/bin"
        );
        assert_eq!(
            paths.project(r"C:\Users\researcher\Research space-other\private"),
            None
        );
        assert_eq!(paths.project(r"D:\Unassigned\solver"), None);
        assert_eq!(
            paths.project(r"C:\Users\researcher\Research space\..\private"),
            None
        );
        assert_eq!(paths.program("python3"), "python3");
        assert_eq!(paths.program("/usr/bin/python3"), "/usr/bin/python3");
        let text = r"print('C:\Users\researcher\Research space')";
        let env = paths.environment(BTreeMap::from([
            (
                "HOME".into(),
                r"C:\Users\researcher\Research space\home".into(),
            ),
            ("SOLVER_DATA".into(), r"D:\Shared tools\solver\data".into()),
            ("TEXT".into(), text.into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ]));
        assert_eq!(env["HOME"], "/workspace/home");
        assert_eq!(env["SOLVER_DATA"], "/host/d/Shared tools/solver/data");
        assert_eq!(env["TEXT"], text);
        assert_eq!(env["PATH"], "/usr/bin:/bin");
    }

    #[test]
    fn container_result_paths_preserve_canonical_host_aliases() {
        let mut paths = ContainerPaths::from_root(r"\\?\C:\Research").unwrap();
        paths.register(r"D:\State\document-previews").unwrap();
        paths.register(r"\\?\D:\State\document-previews").unwrap();
        let host = r"\\?\D:\State\document-previews\.document-sources\source.bin";
        assert_eq!(paths.restore(&paths.project(host).unwrap()).unwrap(), host);
        assert_eq!(
            paths.restore("/host/d/State/document-previews-other/input"),
            None
        );
    }

    #[test]
    fn linux_preserves_native_aliases_and_scoped_workspace_paths() {
        let mut paths = ContainerPaths::from_root("/research/work space").unwrap();
        paths.register("/opt/shared tools").unwrap();
        assert!(paths.has_native_workspace_alias());
        assert_eq!(
            paths.program("/research/work space/Sessions/s/script"),
            "/Sessions/s/script"
        );
        assert_eq!(
            paths.project("/opt/shared tools/bin/solver").unwrap(),
            "/opt/shared tools/bin/solver"
        );
        assert_eq!(
            paths
                .prepend_search_path(
                    &[PathBuf::from("/opt/shared tools/bin")],
                    OsStr::new("/bin:/usr/bin")
                )
                .unwrap(),
            "/opt/shared tools/bin:/bin:/usr/bin"
        );
        let env = BTreeMap::from([("HOME".into(), "/research/work space/home".into())]);
        assert_eq!(paths.environment(env)["HOME"], "/workspace/home");
        paths.register("/datasets/shared").unwrap();
        for name in ["research", "datasets"] {
            paths.research_entry(name).unwrap();
            assert_eq!(
                paths.project(&format!("/research/work space/{name}/data")),
                Some(format!("/workspace/{name}/data"))
            );
        }
    }

    #[test]
    fn research_roots_keep_custom_assets_and_operating_system_names_distinct() {
        let temporary = tempfile::tempdir().unwrap();
        let workspace = Workspace::open(temporary.path().join("Research")).unwrap();
        for name in [
            "Sessions/s/workspace",
            "Knowledge",
            "Universe",
            "System",
            "Custom",
            "usr",
            "tmp",
        ] {
            workspace.ensure_directory(name).unwrap();
        }
        fs::write(workspace.root().join("Overview.md"), "research").unwrap();
        fs::write(workspace.root().join("workspace"), "user file").unwrap();
        let paths = ContainerPaths::new(&workspace).unwrap();
        for name in [
            "Sessions/s/workspace",
            "Knowledge/new.txt",
            "Universe",
            "System",
            "Custom/new.txt",
        ] {
            let host = workspace.root().join(name);
            let target = format!("/{name}");
            assert_eq!(paths.target(&host).unwrap(), target);
            assert_eq!(paths.restore(&target), Some(host.to_str().unwrap().into()));
            assert_eq!(
                paths.restore(&format!("/workspace/{name}")),
                Some(host.to_str().unwrap().into())
            );
        }
        for name in ["usr", "tmp", "etc", "unassigned"] {
            assert_eq!(paths.restore(&format!("/{name}/file")), None);
        }
        assert_eq!(paths.restore("/Overview.md"), None);
        assert_eq!(
            paths.target(&workspace.root().join("Overview.md")).unwrap(),
            "/workspace/Overview.md"
        );
        assert_eq!(
            paths.restore("/workspace/workspace"),
            Some(workspace.root().join("workspace").display().to_string())
        );
        assert_eq!(paths.restore("/Sessions/../usr/file"), None);
        assert_eq!(
            paths.project(&format!("{}/../outside", workspace.root().display())),
            None
        );
        assert_eq!(
            paths.target(&workspace.root().join("usr/data")).unwrap(),
            "/workspace/usr/data"
        );
        let scoped = workspace
            .with_write_scope(Some(&aros_protocol::WorkspaceWriteScope {
                roots: vec!["Sessions/s/workspace".into()],
            }))
            .unwrap();
        let mounts = paths.workspace_mounts(&scoped).unwrap();
        for target in [
            "/Sessions",
            "/Knowledge",
            "/Universe",
            "/System",
            "/Custom",
            "/workspace",
        ] {
            assert!(mounts[target].1, "{target}");
        }
        for target in [
            "/Sessions/s/workspace".into(),
            "/workspace/Sessions/s/workspace".into(),
            workspace
                .root()
                .join("Sessions/s/workspace")
                .to_str()
                .unwrap()
                .to_owned(),
        ] {
            if !cfg!(windows) || target.starts_with('/') {
                assert!(!mounts[&target].1, "{target}");
            }
        }
        assert!(!mounts.contains_key("/usr"));
        assert!(!mounts.contains_key("/tmp"));
        assert!(!mounts.contains_key("/Overview.md"));
    }
}
