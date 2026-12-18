use super::Result;
use aros_execution::{EntryKind, Workspace, WorkspaceEntry};
use fs2::FileExt;
use std::{fs, path::Path};

pub(super) fn prepare(root: &Path) -> Result<()> {
    let files = Workspace::open(root)?;
    let lock_entry = files.bind_entry("System/state/workspace-layout.lock", true)?;
    let lock = lock_entry.open_lock()?;
    lock.lock_exclusive()?;
    for (name, old, current) in [
        ("universe", "usr/universe", "Universe"),
        ("uploads", "usr/uploads", "Knowledge/buffer/uploads"),
    ] {
        relocate(&files, name, old, current)?;
    }
    Ok(())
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
