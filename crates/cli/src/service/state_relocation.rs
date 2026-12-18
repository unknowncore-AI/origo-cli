use super::{config::Config, store::Store, workspace, Result};
use aros_execution::{lease_offline_execution_state, Workspace};
use aros_protocol::ServiceReceipt;
use aros_state_layout::{
    read_relocation, resolve_state_directory, StateRelocation, CONTROL_DIRECTORIES, RELOCATION_FILE,
};
use fs2::FileExt;
use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

pub(super) fn relocate(root: &Path, requested_destination: &Path) -> Result<ServiceReceipt> {
    let destination = absolute_destination(requested_destination)?;
    let previous = read_relocation(root)?.or(read_relocation(&destination)?);
    if let Some(record) = &previous {
        if (root != record.source && root != record.destination)
            || destination != record.destination
        {
            return Err("Repeat the original control-state relocation destination".into());
        }
        if relocation_complete(record)? {
            return super::observe(&resolve_state_directory(&destination)?);
        }
    }
    let source = previous
        .as_ref()
        .map(|record| record.source.clone())
        .unwrap_or_else(|| root.to_owned());
    let service_roots = [source.join("service"), destination.join("service")];
    let config_path = unique_file(&service_roots, "config.json")?
        .ok_or("No saved service owner exists at the selected control-state directory")?;
    let owner_root = config_path.parent().unwrap().parent().unwrap();
    let store = Store::open(owner_root)?;
    let operation_path = service_lock_path(&service_roots, "operation.lock")?;
    let operation = open_service_lock(&operation_path)?;
    operation.lock_exclusive()?;
    if read_relocation(root)?.or(read_relocation(&destination)?) != previous {
        return Err(
            "Control state changed while waiting; repeat the original relocation command".into(),
        );
    }
    if previous
        .as_ref()
        .map(relocation_complete)
        .transpose()?
        .unwrap_or(false)
    {
        return super::observe(&resolve_state_directory(&destination)?);
    }
    let owner_path = service_lock_path(&service_roots, "owner.lock")?;
    let owner = open_service_lock(&owner_path)?;
    owner
        .try_lock_exclusive()
        .map_err(|error| format!("Cannot hold the stopped service owner: {error}"))?;
    let config = store
        .config()?
        .ok_or("The service has no saved configuration")?;
    let receipt = super::observe(owner_root)?;
    if receipt.state != "stopped" || super::supervisor::owned_endpoint_alive(&receipt) {
        return Err("Stop the managed service before relocating control state".into());
    }
    let record = previous.unwrap_or(StateRelocation {
        source: source.clone(),
        destination: destination.clone(),
        workspace: config.workspace.clone(),
        instance_id: config.instance_id.clone(),
        complete: false,
    });
    record.validate()?;
    if config.workspace != record.workspace
        || config.instance_id != record.instance_id
        || (config.data_dir != record.source && config.data_dir != record.destination)
    {
        return Err(
            "The saved service configuration no longer matches the relocation owner".into(),
        );
    }
    validate_trees(&record)?;
    let hosts = tree_locations(&record, "host")?;
    let mut locked_paths = vec![operation_path, owner_path];
    let host_lock = unique_file(&hosts, "harness.owner.lock")?;
    let _host = host_lock.as_deref().map(lock_existing).transpose()?;
    locked_paths.extend(host_lock);
    let mut research_locks = Vec::new();
    for research in tree_locations(&record, "research")? {
        research_locks.extend(research_leases(&research)?);
    }
    locked_paths.extend(research_locks.iter().map(|(path, _)| path.clone()));
    let execution_roots: Vec<_> = hosts
        .iter()
        .map(|host| host.join("execution"))
        .filter(|path| path.is_dir())
        .collect();
    let dispatch = unique_file(&execution_roots, "dispatch.lock")?;
    let execution_root = dispatch
        .as_ref()
        .and_then(|path| path.parent())
        .or_else(|| execution_roots.first().map(PathBuf::as_path));
    let _executions = if let Some(state) = execution_root {
        let lease = lease_offline_execution_state(state)?;
        locked_paths.push(state.join("dispatch.lock"));
        for other in &execution_roots {
            if other != state {
                lease.check_state(other)?;
            }
        }
        Some(lease)
    } else {
        None
    };
    prepare_destination(&record)?;
    write_record(&source, &record)?;
    for name in CONTROL_DIRECTORIES {
        move_tree(&record, name, &locked_paths)?;
    }
    let store = Store::open(&destination)?;
    let mut saved: Config = store
        .config()?
        .ok_or("The relocated service configuration is missing")?;
    saved.data_dir = destination.clone();
    store.write("config.json", &saved)?;
    let mut complete = record;
    complete.complete = true;
    write_record(&destination, &complete)?;
    super::observe(&destination)
}

fn relocation_complete(record: &StateRelocation) -> Result<bool> {
    Ok(read_relocation(&record.destination)?
        .is_some_and(|stored| record.same_owner(&stored) && stored.complete))
}

fn unique_file(roots: &[PathBuf], name: &str) -> Result<Option<PathBuf>> {
    let mut selected = None;
    for root in roots {
        let path = root.join(name);
        match fs::symlink_metadata(&path) {
            Ok(info) if info.is_file() && !workspace::is_alias(&info) => {
                let path = fs::canonicalize(path)?;
                if selected.as_ref().is_some_and(|other| *other != path) {
                    return Err(format!(
                        "Both control locations contain {name}; neither was overwritten"
                    )
                    .into());
                }
                selected = Some(path);
            }
            Ok(_) => {
                return Err(format!(
                    "Control file {} changed type; it was preserved",
                    path.display()
                )
                .into())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    Ok(selected)
}

fn service_lock_path(roots: &[PathBuf], name: &str) -> Result<PathBuf> {
    unique_file(roots, name)?
        .ok_or_else(|| format!("The original migration lock {name} is missing").into())
}

fn open_service_lock(path: &Path) -> Result<File> {
    Ok(OpenOptions::new().read(true).write(true).open(path)?)
}

fn absolute_destination(path: &Path) -> Result<PathBuf> {
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(
            "Choose an absolute control-state destination without parent components".into(),
        );
    }
    if path.exists() {
        return Ok(fs::canonicalize(path)?);
    }
    let parent = path
        .parent()
        .ok_or("Control-state destination has no parent")?;
    let mut missing = Vec::new();
    let mut base = parent;
    while !base.exists() {
        missing.push(
            base.file_name()
                .ok_or("Invalid destination directory")?
                .to_owned(),
        );
        base = base.parent().ok_or("Invalid destination directory")?;
    }
    let mut resolved = fs::canonicalize(base)?;
    for component in missing.into_iter().rev() {
        resolved.push(component);
    }
    resolved.push(path.file_name().ok_or("Invalid destination directory")?);
    Ok(resolved)
}

fn validate_trees(record: &StateRelocation) -> Result<()> {
    for name in CONTROL_DIRECTORIES {
        tree_locations(record, name)?;
    }
    if record.destination.exists() {
        match read_relocation(&record.destination)? {
            Some(stored) if record.same_owner(&stored) => (),
            Some(_) => return Err("The destination belongs to another state relocation".into()),
            None if fs::read_dir(&record.destination)?.next().is_some() => {
                return Err("The destination contains other data; nothing was overwritten".into());
            }
            None => (),
        }
    }
    Ok(())
}

fn tree_locations(record: &StateRelocation, name: &str) -> Result<Vec<PathBuf>> {
    let source = record.source.join(name);
    let destination = record.destination.join(name);
    let mut locations = Vec::new();
    for path in [&source, &destination] {
        match fs::symlink_metadata(path) {
            Ok(info) if workspace::is_alias(&info) && path == &source => {
                if fs::canonicalize(path)? != destination || !destination.is_dir() {
                    return Err(format!("The old {name} path points to a different owner").into());
                }
            }
            Ok(info) if info.is_dir() && !workspace::is_alias(&info) => {
                locations.push(path.clone())
            }
            Ok(_) => {
                return Err(format!(
                    "Control directory {} changed type; it was preserved",
                    path.display()
                )
                .into())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
    }
    if locations.len() == 2
        && !read_relocation(&record.destination)?.is_some_and(|saved| record.same_owner(&saved))
    {
        return Err(
            format!("Both control locations contain {name}; neither was overwritten").into(),
        );
    }
    Ok(locations)
}

fn prepare_destination(record: &StateRelocation) -> Result<()> {
    if let Some(stored) = read_relocation(&record.destination)? {
        if !record.same_owner(&stored) {
            return Err("The destination has another relocation owner".into());
        }
        return Ok(());
    }
    let parent = record
        .destination
        .parent()
        .ok_or("Destination has no parent")?;
    fs::create_dir_all(parent)?;
    let staging = tempfile::Builder::new()
        .prefix(".aros-state-")
        .tempdir_in(parent)?;
    let source_directory = tempfile::Builder::new()
        .prefix(".aros-state-")
        .tempdir_in(&record.source)?;
    let moved_directory = staging.path().join("same-volume");
    fs::rename(source_directory.path(), &moved_directory).map_err(|error| {
        format!("Choose a control-state destination on the same filesystem: {error}")
    })?;
    fs::remove_dir(&moved_directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(staging.path(), fs::Permissions::from_mode(0o700))?;
    }
    write_record(staging.path(), record)?;
    if record.destination.exists() {
        fs::remove_dir(&record.destination)?;
    }
    fs::rename(staging.path(), &record.destination)?;
    sync_parent(&record.destination)?;
    Ok(())
}

fn move_tree(record: &StateRelocation, name: &str, locked_paths: &[PathBuf]) -> Result<()> {
    let source = record.source.join(name);
    let destination = record.destination.join(name);
    if tree_locations(record, name)?.contains(&source) {
        move_entry(&source, &destination, locked_paths)?;
    }
    if destination.exists() && fs::symlink_metadata(&source).is_err() {
        workspace::directory_alias(&source, &destination)?;
        sync_parent(&source)?;
    }
    Ok(())
}

fn move_entry(source: &Path, destination: &Path, locked_paths: &[PathBuf]) -> Result<()> {
    let source_info = fs::symlink_metadata(source)?;
    let destination_info = match fs::symlink_metadata(destination) {
        Ok(info) => Some(info),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let directory = source_info.is_dir() && !workspace::is_alias(&source_info);
    if let Some(info) = &destination_info {
        if !directory || !info.is_dir() || workspace::is_alias(info) {
            return Err(format!(
                "Both control locations contain {}; neither was overwritten",
                source.display()
            )
            .into());
        }
    }
    let opened_children = cfg!(windows) && locked_paths.iter().any(|path| path.starts_with(source));
    if directory && (destination_info.is_some() || opened_children) {
        if destination_info.is_none() {
            fs::create_dir(destination)?;
        }
        for entry in fs::read_dir(source)? {
            let entry = entry?;
            move_entry(
                &entry.path(),
                &destination.join(entry.file_name()),
                locked_paths,
            )?;
        }
        fs::remove_dir(source)?;
    } else {
        #[cfg(windows)]
        {
            let common = source
                .parent()
                .and_then(|parent| {
                    parent
                        .ancestors()
                        .find(|root| destination.starts_with(root))
                })
                .ok_or("Control state locations have no common filesystem root")?;
            let files = Workspace::open(common)?;
            let from = files.bind_entry(
                source
                    .strip_prefix(common)?
                    .to_str()
                    .ok_or("Control state path is not UTF-8")?,
                false,
            )?;
            let to = files.bind_entry(
                destination
                    .strip_prefix(common)?
                    .to_str()
                    .ok_or("Control state path is not UTF-8")?,
                false,
            )?;
            from.rename_to(&to)?;
        }
        #[cfg(not(windows))]
        fs::rename(source, destination)?;
    }
    sync_parent(source)?;
    sync_parent(destination)?;
    Ok(())
}

fn write_record(root: &Path, record: &StateRelocation) -> Result<()> {
    Workspace::open(root)?.write(RELOCATION_FILE, &serde_json::to_vec(record)?, None)?;
    Ok(())
}

fn lock_existing(path: &Path) -> Result<Option<File>> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    FileExt::try_lock_exclusive(&file).map_err(|_| {
        format!(
            "The control owner is still using {}; no state was moved",
            path.display()
        )
    })?;
    Ok(Some(file))
}

fn research_leases(root: &Path) -> Result<Vec<(PathBuf, File)>> {
    let mut leases = Vec::new();
    if root.is_dir() {
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_type()?.is_file()
                && entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".storage-lease")
            {
                if let Some(lease) = lock_existing(&entry.path())? {
                    leases.push((entry.path(), lease));
                }
            }
        }
    }
    Ok(leases)
}

fn sync_parent(path: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(path.parent().ok_or("Path has no parent")?)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_control_move_keeps_original_records_and_repairs_only_its_aliases() {
        for mode in ["fresh", "split", "moved"] {
            let temporary = tempfile::tempdir().unwrap();
            let home = fs::canonicalize(temporary.path()).unwrap();
            let source = home.join("Research/System/state");
            let destination = home.join(".aros/state");
            let workspace = home.join("Research");
            for name in CONTROL_DIRECTORIES {
                fs::create_dir_all(source.join(name)).unwrap();
                fs::write(
                    source.join(name).join("retained.json"),
                    br#"{"identity":"unchanged"}"#,
                )
                .unwrap();
            }
            fs::create_dir_all(source.join("extensions")).unwrap();
            fs::write(source.join("extensions/registry"), b"workspace extensions").unwrap();
            let store = Store::open(&source).unwrap();
            let config: Config = serde_json::from_value(serde_json::json!({
                "personal_user_id":"scientist", "instance_id":"retained-instance", "data_dir":source,
                "workspace":workspace, "host_binary":home.join("host"), "python":home.join("python"),
                "python_paths":[], "universe":null,
                "host_port":0, "research_port":0, "startup_timeout_secs":60
            }))
            .unwrap();
            store.write("config.json", &config).unwrap();
            store
                .write(
                    "receipt.json",
                    &serde_json::json!({
                        "instance_id":"retained-instance", "state":"stopped", "data_dir":source,
                        "workspace_root":workspace, "processes":[]
                    }),
                )
                .unwrap();
            for relative in [
                "service/operation.lock",
                "service/owner.lock",
                "host/harness.owner.lock",
                "host/execution/dispatch.lock",
                "research/main.storage-lease",
            ] {
                let path = source.join(relative);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, []).unwrap();
            }
            let original_receipt = fs::read(source.join("service/receipt.json")).unwrap();
            let record = StateRelocation {
                source: source.clone(),
                destination: destination.clone(),
                workspace: workspace.clone(),
                instance_id: "retained-instance".into(),
                complete: false,
            };
            if mode != "fresh" {
                prepare_destination(&record).unwrap();
                write_record(&source, &record).unwrap();
                if mode == "moved" {
                    fs::rename(source.join("host"), destination.join("host")).unwrap();
                    fs::rename(source.join("service"), destination.join("service")).unwrap();
                    assert!(Store::open(&source).is_err());
                    assert!(!source.join("service").exists());
                } else {
                    for relative in [
                        "host/execution/dispatch.lock",
                        "host/retained.json",
                        "service/operation.lock",
                        "service/config.json",
                    ] {
                        let target = destination.join(relative);
                        fs::create_dir_all(target.parent().unwrap()).unwrap();
                        fs::rename(source.join(relative), target).unwrap();
                    }
                    fs::write(
                        destination.join("service/retained.json"),
                        b"conflicting record",
                    )
                    .unwrap();
                    assert!(relocate(&source, &destination).is_err());
                    assert_eq!(
                        fs::read(source.join("service/retained.json")).unwrap(),
                        br#"{"identity":"unchanged"}"#
                    );
                    assert_eq!(
                        fs::read(destination.join("service/retained.json")).unwrap(),
                        b"conflicting record"
                    );
                    fs::remove_file(destination.join("service/retained.json")).unwrap();
                }
                assert!(resolve_state_directory(&source).is_err());
                assert!(resolve_state_directory(&destination).is_err());
            } else {
                for name in ["operation.lock", "owner.lock"] {
                    let path = source.join("service").join(name);
                    fs::remove_file(&path).unwrap();
                    assert!(relocate(&source, &destination).is_err());
                    assert!(!path.exists());
                    assert!(!destination.exists());
                    fs::write(path, []).unwrap();
                }
                let busy = lock_existing(&source.join("host/harness.owner.lock")).unwrap();
                assert!(relocate(&source, &destination).is_err());
                assert!(!destination.exists());
                drop(busy);
            }
            let moved = relocate(&source, &destination).unwrap();
            assert_eq!(moved.state, "stopped");
            assert_eq!(Path::new(&moved.data_dir), destination);
            assert_eq!(resolve_state_directory(&source).unwrap(), destination);
            assert_eq!(
                fs::read(source.join("service/receipt.json")).unwrap(),
                original_receipt
            );
            for name in CONTROL_DIRECTORIES {
                assert_eq!(
                    fs::canonicalize(source.join(name)).unwrap(),
                    destination.join(name)
                );
                assert_eq!(
                    fs::read(source.join(name).join("retained.json")).unwrap(),
                    br#"{"identity":"unchanged"}"#
                );
            }
            assert_eq!(
                fs::read(source.join("extensions/registry")).unwrap(),
                b"workspace extensions"
            );
            assert!(!destination.join("extensions").exists());
            assert_eq!(
                relocate(&destination, &destination).unwrap().data_dir,
                moved.data_dir
            );
            let other = home.join("another state");
            assert!(relocate(&source, &other).is_err());
            assert!(!other.exists());
        }
    }
}
