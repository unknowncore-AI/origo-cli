use super::{store::Store, Result};
use aros_execution::{EntryKind, Workspace, WorkspaceEntry};
use fs2::FileExt;
use std::{fs, io::Read, path::Path};

const LAYOUT_LOCK: &str = "System/state/workspace-layout.lock";
const OWNER: &str = "System/state/workspace.owner";

pub(super) fn select(
    root: &Path,
    data_dir: &Path,
    old: Option<&super::config::Config>,
) -> Result<(std::path::PathBuf, Option<String>)> {
    let bound = aros_execution::LocalExecutor::bound_workspace(&data_dir.join("host/execution"))?;
    if old.is_none() && bound.is_none() {
        fs::create_dir_all(root)?;
    }
    let workspace = fs::canonicalize(root).map_err(|error| {
        format!(
            "Cannot open workspace {}: {error}. Check that its storage is mounted.",
            root.display()
        )
    })?;
    let original = old.filter(|config| config.workspace_identity.is_some());
    if let Some(bound) = bound.as_ref().or_else(|| original.map(|config| &config.workspace)) {
        if &workspace != bound {
            return Err(format!(
                "This execution state belongs to {}. Reopen that workspace or select a separate data directory.",
                bound.display()
            ).into());
        }
    }
    let saved = old.filter(|config| config.workspace == workspace);
    let identity = saved.and_then(|config| config.workspace_identity.clone());
    // Older installations created the layout lock or, before that migration,
    // the Sessions directory. A nonempty mount point alone proves neither.
    if (saved.is_some() || bound.is_some())
        && identity.is_none()
        && !workspace.join(LAYOUT_LOCK).try_exists()?
        && !workspace.join("Sessions").is_dir()
    {
        return Err(format!(
            "The saved workspace at {} is missing. Reconnect the original storage before starting.",
            workspace.display()
        )
        .into());
    }
    Ok((workspace, identity))
}

fn claim(files: &Workspace, entry: &WorkspaceEntry) -> Result<fs::File> {
    let lock = entry.open_lock()?;
    if let Err(error) = lock.try_lock_exclusive() {
        if super::store::contended(&error) {
            return Err(format!(
                "Workspace {} is in use by another service. Connect to it or stop it before starting a second one.",
                files.root().display()
            ).into());
        }
        return Err(error.into());
    }
    Ok(lock)
}

fn owner(files: &Workspace, expected: Option<&str>) -> Result<(fs::File, String)> {
    let entry = files.bind_entry(OWNER, false)?;
    let mismatch = || {
        format!(
            "Workspace {} does not match the saved research space. Reconnect its original storage.",
            files.root().display()
        )
    };
    match entry.kind()? {
        None if expected.is_none() => {
            files.write(OWNER, uuid::Uuid::new_v4().to_string().as_bytes(), Some(""))?;
        }
        Some(EntryKind::File) => (),
        _ => return Err(mismatch().into()),
    }
    let mut lock = claim(files, &entry)?;
    let mut id = String::new();
    let size = uuid::fmt::Hyphenated::LENGTH;
    (&mut lock).take(size as u64 + 1).read_to_string(&mut id)?;
    if id.len() != size
        || uuid::Uuid::parse_str(&id).is_err()
        || expected.is_some_and(|old| old != id)
    {
        return Err(mismatch().into());
    }
    Ok((lock, id))
}

pub(super) fn supervise(config: &super::config::Config) -> Result<fs::File> {
    let files = Workspace::open_existing(&config.workspace)?;
    let expected = config
        .workspace_identity
        .as_deref()
        .ok_or("Missing workspace identity")?;
    Ok(owner(&files, Some(expected))?.0)
}

pub(super) const PENDING_OWNER: &str = "workspace-claim.json";

// A stopped service releases its lock but keeps its workspace. Only allow
// first startup to resume a claim made by this very same state directory.
fn initial_owner(files: &Workspace, store: &Store) -> Result<String> {
    let marker = files.bind_entry(OWNER, false)?;
    let pending = store.read::<(std::path::PathBuf, String)>(PENDING_OWNER)?;
    let pending = pending
        .filter(|(root, _)| root == files.root())
        .map(|(_, id)| id);
    let occupied = || {
        format!(
        "Workspace {} belongs to existing research. Reopen it with the original --data-dir or choose a new --workspace.",
        files.root().display()
    )
    };
    if marker.kind()?.is_some() {
        return pending.ok_or_else(|| occupied().into());
    }
    // Older workspaces may have session files but no owner marker.
    match fs::read_dir(files.root().join("Sessions")) {
        Ok(mut entries) => {
            if entries.next().transpose()?.is_some() {
                return Err(occupied().into());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let id = uuid::Uuid::new_v4().to_string();
    store.write(PENDING_OWNER, &(files.root(), &id))?;
    files.write(OWNER, id.as_bytes(), Some(""))?;
    Ok(id)
}

// The launcher holds the layout lock through startup. The detached supervisor
// takes the owner lock before starting either service and keeps it until exit.
pub(super) fn prepare_start(
    root: &Path,
    identity: &mut Option<String>,
    initial: Option<&Store>,
) -> Result<(fs::File, fs::File)> {
    let files = Workspace::open_existing(root)?;
    let entry = files
        .bind_entry(LAYOUT_LOCK, identity.is_none())
        .map_err(|error| {
            format!(
                "Cannot open workspace {}: {error}. Check the original storage.",
                root.display()
            )
        })?;
    let layout = claim(&files, &entry)?;
    if let Some(store) = initial {
        *identity = Some(initial_owner(&files, store)?);
    }
    let (lease, id) = owner(&files, identity.as_deref())?;
    *identity = Some(id);
    for (name, old, current) in [
        ("universe", "usr/universe", "Universe"),
        ("uploads", "usr/uploads", "Knowledge/buffer/uploads"),
    ] {
        relocate(&files, name, old, current)?;
    }
    Ok((layout, lease))
}

fn relocate(files: &Workspace, name: &str, old: &str, current: &str) -> Result<()> {
    let receipt = files.bind_entry(
        &format!("System/state/workspace-upgrades/{name}.json"),
        true,
    )?;
    let mut record = match receipt.kind()? {
        Some(EntryKind::File) => {
            let value: serde_json::Value = serde_json::from_slice(&receipt.read()?)?;
            if value["from"] != old || value["to"] != current {
                return Err(format!("Workspace relocation receipt does not describe {old}; existing files were preserved").into());
            }
            Some(value)
        }
        Some(_) => {
            return Err(format!(
                "Workspace relocation receipt for {old} is not a regular file; it was preserved"
            )
            .into())
        }
        None => None,
    };
    let source = match files.bind_entry(old, record.is_some()) {
        Ok(entry) => entry,
        Err(aros_execution::ExecutionError::Io(error))
            if record.is_none() && error.kind() == std::io::ErrorKind::NotFound =>
        {
            return Ok(())
        }
        Err(error) => return Err(error.into()),
    };
    let source_kind = source.kind()?;
    if source_kind.is_none() && record.is_none() {
        return Ok(());
    }
    let destination = files.bind_entry(current, true)?;
    if source_kind == Some(EntryKind::Symlink) {
        let actual = source.read_link()?;
        if destination.kind()? == Some(EntryKind::Directory)
            && source.alias_points_to(&destination)?
        {
            if let Some(record) = record
                .as_mut()
                .filter(|record| record.get("alias_target").is_none())
            {
                record_alias(&receipt, record, &source)?;
            }
            return Ok(());
        }
        if record
            .as_ref()
            .and_then(|record| record["alias_target"].as_str())
            .map(Path::new)
            != Some(actual.as_path())
        {
            return Err(format!("Cannot repair {old}: its existing alias has no matching migration target; it was preserved").into());
        }
        require_destination(&destination, current)?;
        source.remove_alias()?;
    } else if source_kind.is_some() {
        if source_kind != Some(EntryKind::Directory) {
            return Err(format!("Cannot relocate {old}: keep its existing resource mapping and resolve the destination {current}").into());
        }
        if record
            .as_ref()
            .is_some_and(|record| record.get("alias_target").is_some())
        {
            return Err(format!("Cannot relocate {old}: a real directory replaced its managed alias; it was preserved").into());
        }
        if let Some(kind) = destination.kind()? {
            if kind != EntryKind::Directory || !destination.directory_is_empty()? {
                return Err(format!(
                    "Both {old} and {current} contain data; neither was overwritten"
                )
                .into());
            }
            destination.remove_empty_directory()?;
        }
        let intent = serde_json::json!({"from": old, "to": current});
        receipt.write(&serde_json::to_vec(&intent)?)?;
        record = Some(intent);
        source.rename_to(&destination)?;
    }
    require_destination(&destination, current)?;
    if source.kind()?.is_none() {
        source.alias_directory_to(&destination)?;
        record_alias(&receipt, record.as_mut().unwrap(), &source)?;
    }
    Ok(())
}

fn require_destination(entry: &WorkspaceEntry, current: &str) -> Result<()> {
    if entry.kind()? != Some(EntryKind::Directory) {
        return Err(format!(
            "Workspace relocation is incomplete: {current} is missing or aliases another directory"
        )
        .into());
    }
    Ok(())
}

fn record_alias(
    receipt: &WorkspaceEntry,
    record: &mut serde_json::Value,
    source: &WorkspaceEntry,
) -> Result<()> {
    record["alias_target"] = serde_json::to_value(source.read_link()?)?;
    receipt.write(&serde_json::to_vec(record)?)?;
    Ok(())
}

pub(super) fn is_alias(info: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        info.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    info.file_type().is_symlink()
}

#[cfg(unix)]
pub(super) fn directory_alias(source: &Path, destination: &Path) -> Result<()> {
    let parent = source.parent().ok_or("Alias has no parent directory")?;
    let common = parent
        .ancestors()
        .find(|root| destination.starts_with(root))
        .ok_or("Alias and destination have no common root")?;
    let mut relative = std::path::PathBuf::new();
    for _ in parent.strip_prefix(common)?.components() {
        relative.push("..");
    }
    relative.push(destination.strip_prefix(common)?);
    std::os::unix::fs::symlink(relative, source)?;
    Ok(())
}

#[cfg(windows)]
pub(super) fn directory_alias(source: &Path, destination: &Path) -> Result<()> {
    use std::os::windows::process::CommandExt;
    let mut command = std::process::Command::new("cmd.exe");
    command
        .raw_arg("/d /v:off /c mklink /J \"%AROS_LAYOUT_LINK%\" \"%AROS_LAYOUT_TARGET%\"")
        .env("AROS_LAYOUT_LINK", source)
        .env("AROS_LAYOUT_TARGET", destination);
    super::platform::quiet_probe(&mut command);
    let output = command.output()?;
    if !output.status.success() {
        return Err(format!(
            "Could not retain old research path {}: {}",
            source.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_workspace_requires_its_own_state_even_after_interrupted_setup() {
        let disk = tempfile::tempdir().unwrap();
        let root = disk.path().join("workspace");
        fs::create_dir_all(&root).unwrap();
        let a = Store::open(&disk.path().join("one")).unwrap();
        let b = Store::open(&disk.path().join("two")).unwrap();
        let mut id = None;
        drop(prepare_start(&root, &mut id, Some(&a)).unwrap());
        let mut retry = None;
        assert!(prepare_start(&root, &mut None, Some(&b)).is_err());
        drop(prepare_start(&root, &mut retry, Some(&a)).unwrap());
        assert_eq!(retry, id);
        fs::remove_file(a.root.join(PENDING_OWNER)).unwrap();
        drop(prepare_start(&root, &mut id, None).unwrap());
        assert!(prepare_start(&root, &mut None, Some(&b)).is_err());
        fs::create_dir_all(root.join("Sessions/first")).unwrap();
        fs::remove_file(root.join(OWNER)).unwrap();
        assert!(prepare_start(&root, &mut None, Some(&b)).is_err());
        assert!(!root.join(OWNER).exists());
    }

    fn prepare(root: &Path) -> Result<()> {
        prepare_start(root, &mut None, None).map(drop)
    }

    #[test]
    fn workspace_ownership_covers_startup_handoff_and_reopening() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let mut id = None;
        let (layout, lease) = prepare_start(first.path(), &mut id, None).unwrap();
        let files = Workspace::open_existing(first.path()).unwrap();
        assert!(owner(&files, id.as_deref()).is_err());
        drop(lease);
        assert!(prepare_start(first.path(), &mut None, None).is_err());
        let supervisor = owner(&files, id.as_deref()).unwrap();
        drop(layout);
        assert!(prepare_start(first.path(), &mut None, None).is_err());
        let mut other = None;
        drop(prepare_start(second.path(), &mut other, None).unwrap());
        assert_ne!(id, other);
        assert!(prepare_start(second.path(), &mut id, None).is_err());
        drop(supervisor);
        let mut reopened = None;
        drop(prepare_start(first.path(), &mut reopened, None).unwrap());
        assert_eq!(reopened, id);
    }

    #[test]
    fn old_execution_binding_requires_the_original_workspace_before_adoption() {
        let root = tempfile::tempdir().unwrap();
        let volume = root.path().join("drive");
        let workspace = volume.join("workspace");
        let state = root.path().join("host/execution");
        let executor = aros_execution::LocalExecutor::open(&workspace, &state).unwrap();
        executor
            .workspace()
            .initialize_user_research_space()
            .unwrap();
        drop(executor);
        let detached = root.path().join("detached");
        fs::rename(&volume, &detached).unwrap();
        assert!(select(&workspace, root.path(), None).is_err());
        assert!(aros_execution::LocalExecutor::open(&workspace, &state).is_err());
        assert!(!volume.exists());
        fs::create_dir_all(workspace.join("lost+found")).unwrap();
        assert!(select(&workspace, root.path(), None).is_err());
        assert!(!workspace.join("System").exists());
        fs::rename(&volume, root.path().join("spare")).unwrap();
        fs::rename(&detached, &volume).unwrap();
        let (restored, mut id) = select(&workspace, root.path(), None).unwrap();
        assert_eq!(restored, fs::canonicalize(&workspace).unwrap());
        drop(prepare_start(&restored, &mut id, None).unwrap());
        assert!(id.is_some());
    }

    #[test]
    fn bound_entries_keep_migration_io_on_the_selected_parent() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().join("Research");
        let outside = temporary.path().join("Outside");
        for parent in [root.join("slots"), outside.clone()] {
            fs::create_dir_all(parent.join("old")).unwrap();
            fs::create_dir_all(parent.join("next")).unwrap();
            fs::write(parent.join("old/paper.txt"), b"research").unwrap();
            fs::write(parent.join("receipt.json"), b"before").unwrap();
        }
        fs::write(outside.join("next/keep.txt"), b"outside").unwrap();
        let files = Workspace::open(&root).unwrap();
        let source = files.bind_entry("slots/old", false).unwrap();
        let destination = files.bind_entry("slots/next", false).unwrap();
        let receipt = files.bind_entry("slots/receipt.json", false).unwrap();
        let alias = files.bind_entry("slots/alias", false).unwrap();
        let lock = files.bind_entry("slots/lock", false).unwrap();
        alias.ensure_directory_alias_to(&destination).unwrap();
        let recorded_target = alias.read_link().unwrap();
        alias.ensure_directory_alias_to(&destination).unwrap();
        assert_eq!(alias.read_link().unwrap(), recorded_target);
        assert!(alias.ensure_directory_alias_to(&source).is_err());
        assert_eq!(alias.read_link().unwrap(), recorded_target);
        assert!(source.ensure_directory_alias_to(&destination).is_err());
        assert_eq!(
            fs::read(root.join("slots/old/paper.txt")).unwrap(),
            b"research"
        );
        assert!(receipt.ensure_directory_alias_to(&destination).is_err());
        assert_eq!(receipt.read().unwrap(), b"before");
        alias.remove_alias().unwrap();
        #[cfg(unix)]
        let retained = {
            let retained = root.join("retained");
            fs::rename(root.join("slots"), &retained).unwrap();
            absolute_alias(&root.join("slots"), &outside);
            retained
        };
        #[cfg(windows)]
        let retained = {
            assert!(fs::rename(root.join("slots"), root.join("retained")).is_err());
            root.join("slots")
        };
        assert_eq!(receipt.read().unwrap(), b"before");
        receipt.write(b"after").unwrap();
        let locked = lock.open_lock().unwrap();
        locked.lock_exclusive().unwrap();
        assert!(destination.directory_is_empty().unwrap());
        destination.remove_empty_directory().unwrap();
        source.rename_to(&destination).unwrap();
        alias.alias_directory_to(&destination).unwrap();
        assert_eq!(
            fs::read(retained.join("alias/paper.txt")).unwrap(),
            b"research"
        );
        assert_eq!(fs::read(retained.join("receipt.json")).unwrap(), b"after");
        alias.remove_alias().unwrap();
        assert!(!retained.join("alias").exists());
        assert_eq!(fs::read(outside.join("receipt.json")).unwrap(), b"before");
        assert_eq!(fs::read(outside.join("next/keep.txt")).unwrap(), b"outside");
        assert_eq!(
            fs::read(outside.join("old/paper.txt")).unwrap(),
            b"research"
        );
        assert!(!outside.join("lock").exists());
        assert!(!outside.join("alias").exists());
        drop((locked, lock, alias, receipt, source, destination));
        #[cfg(windows)]
        {
            fs::rename(root.join("slots"), root.join("retained")).unwrap();
            absolute_alias(&root.join("slots"), &outside);
        }
        assert!(files.bind_entry("slots/receipt.json", false).is_err());
    }

    #[test]
    fn original_assets_and_old_references_survive_upgrade_and_restart() {
        let temporary = tempfile::tempdir().unwrap();
        let original = temporary.path().join("Research");
        let root = original.as_path();
        for (old, name) in [
            ("usr/universe/dreaming", "memory.md"),
            ("usr/uploads", "original.pdf"),
        ] {
            fs::create_dir_all(root.join(old)).unwrap();
            fs::write(root.join(old).join(name), b"unique user content").unwrap();
        }
        prepare(root).unwrap();
        for path in [
            "usr/universe/dreaming/memory.md",
            "Universe/dreaming/memory.md",
            "usr/uploads/original.pdf",
            "Knowledge/buffer/uploads/original.pdf",
        ] {
            assert_eq!(fs::read(root.join(path)).unwrap(), b"unique user content");
        }
        #[cfg(unix)]
        fs::remove_file(root.join("usr/uploads")).unwrap();
        prepare(root).unwrap();
        fs::write(root.join("Universe/dreaming/memory.md"), b"new revision").unwrap();
        assert_eq!(
            fs::read(root.join("usr/universe/dreaming/memory.md")).unwrap(),
            b"new revision"
        );
        let moved = temporary.path().join("Moved Research");
        fs::rename(root, &moved).unwrap();
        prepare(&moved).unwrap();
        assert_eq!(
            fs::read(moved.join("usr/universe/dreaming/memory.md")).unwrap(),
            b"new revision"
        );
        assert_eq!(
            fs::read(moved.join("usr/uploads/original.pdf")).unwrap(),
            b"unique user content"
        );
        assert!(!original.exists());
    }

    fn absolute_alias(source: &Path, destination: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(destination, source).unwrap();
        #[cfg(windows)]
        directory_alias(source, destination).unwrap();
    }

    fn make_managed_alias_absolute(root: &Path, name: &str, old: &str, current: &str) {
        let source = root.join(old);
        Workspace::open(root)
            .unwrap()
            .bind_entry(old, false)
            .unwrap()
            .remove_alias()
            .unwrap();
        absolute_alias(&source, &root.join(current));
        let receipt = root.join(format!("System/state/workspace-upgrades/{name}.json"));
        let mut record: serde_json::Value =
            serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        record["alias_target"] = serde_json::to_value(fs::read_link(source).unwrap()).unwrap();
        fs::write(receipt, serde_json::to_vec(&record).unwrap()).unwrap();
    }

    #[test]
    fn managed_absolute_aliases_follow_a_moved_workspace_without_touching_the_old_tree() {
        for old_target_remains in [false, true] {
            let temporary = tempfile::tempdir().unwrap();
            let original = temporary.path().join("Research");
            for old in ["usr/universe", "usr/uploads"] {
                fs::create_dir_all(original.join(old)).unwrap();
                fs::write(original.join(old).join("original.txt"), b"our original").unwrap();
            }
            prepare(&original).unwrap();
            let aliases = [
                ("universe", "usr/universe", "Universe"),
                ("uploads", "usr/uploads", "Knowledge/buffer/uploads"),
            ];
            for (name, old, current) in aliases {
                make_managed_alias_absolute(&original, name, old, current);
            }
            let moved = temporary.path().join("Moved Research");
            fs::rename(&original, &moved).unwrap();
            if old_target_remains {
                for (_, _, current) in aliases {
                    fs::create_dir_all(original.join(current)).unwrap();
                    fs::write(
                        original.join(current).join("original.txt"),
                        b"another research tree",
                    )
                    .unwrap();
                }
            }
            prepare(&moved).unwrap();
            prepare(&moved).unwrap();
            for (_, old, current) in aliases {
                assert!(is_alias(&fs::symlink_metadata(moved.join(old)).unwrap()));
                assert_eq!(
                    fs::read(moved.join(old).join("original.txt")).unwrap(),
                    b"our original"
                );
                fs::write(moved.join(old).join("original.txt"), b"our next revision").unwrap();
                assert_eq!(
                    fs::read(moved.join(current).join("original.txt")).unwrap(),
                    b"our next revision"
                );
                if old_target_remains {
                    assert_eq!(
                        fs::read(original.join(current).join("original.txt")).unwrap(),
                        b"another research tree"
                    );
                } else {
                    assert!(!original.exists());
                }
            }
        }
    }

    #[test]
    fn replaced_aliases_and_unproven_old_receipts_are_preserved() {
        let temporary = tempfile::tempdir().unwrap();
        let original = temporary.path().join("Research");
        fs::create_dir_all(original.join("usr/uploads")).unwrap();
        fs::write(original.join("usr/uploads/original.txt"), b"our original").unwrap();
        prepare(&original).unwrap();
        let receipt = original.join("System/state/workspace-upgrades/uploads.json");
        let old_record = br#"{"from":"usr/uploads","to":"Knowledge/buffer/uploads"}"#;
        fs::write(&receipt, old_record).unwrap();
        prepare(&original).unwrap();
        let upgraded: serde_json::Value =
            serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(
            upgraded["alias_target"],
            serde_json::to_value(fs::read_link(original.join("usr/uploads")).unwrap()).unwrap()
        );

        make_managed_alias_absolute(
            &original,
            "uploads",
            "usr/uploads",
            "Knowledge/buffer/uploads",
        );
        fs::write(&receipt, old_record).unwrap();
        let moved = temporary.path().join("Moved Research");
        fs::rename(&original, &moved).unwrap();
        let alias = moved.join("usr/uploads");
        let unchanged = fs::read_link(&alias).unwrap();
        assert!(prepare(&moved)
            .unwrap_err()
            .to_string()
            .contains("no matching migration target"));
        assert_eq!(fs::read_link(&alias).unwrap(), unchanged);
        assert_eq!(
            fs::read(moved.join("Knowledge/buffer/uploads/original.txt")).unwrap(),
            b"our original"
        );

        let mut record: serde_json::Value = serde_json::from_slice(old_record).unwrap();
        record["alias_target"] = serde_json::to_value(unchanged).unwrap();
        fs::write(
            moved.join("System/state/workspace-upgrades/uploads.json"),
            serde_json::to_vec(&record).unwrap(),
        )
        .unwrap();
        Workspace::open(&moved)
            .unwrap()
            .bind_entry("usr/uploads", false)
            .unwrap()
            .remove_alias()
            .unwrap();
        let other = temporary.path().join("User selected directory");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("original.txt"), b"user content").unwrap();
        absolute_alias(&alias, &other);
        let selected = fs::read_link(&alias).unwrap();
        assert!(prepare(&moved)
            .unwrap_err()
            .to_string()
            .contains("no matching migration target"));
        assert_eq!(fs::read_link(&alias).unwrap(), selected);
        assert_eq!(
            fs::read(other.join("original.txt")).unwrap(),
            b"user content"
        );
        fs::remove_file(other.join("original.txt")).unwrap();
        fs::remove_dir(&other).unwrap();
        assert!(prepare(&moved).is_err());
        assert_eq!(fs::read_link(&alias).unwrap(), selected);
    }

    #[test]
    fn conflicting_trees_keep_both_originals() {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path();
        for (path, body) in [("usr/universe", b"old"), ("Universe", b"new")] {
            fs::create_dir_all(root.join(path)).unwrap();
            fs::write(root.join(path).join("memory.md"), body).unwrap();
        }
        assert!(prepare(root)
            .unwrap_err()
            .to_string()
            .contains("neither was overwritten"));
        assert_eq!(
            fs::read(root.join("usr/universe/memory.md")).unwrap(),
            b"old"
        );
        assert_eq!(fs::read(root.join("Universe/memory.md")).unwrap(), b"new");
    }
}
