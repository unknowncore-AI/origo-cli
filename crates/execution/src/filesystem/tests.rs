#[cfg(windows)]
#[test]
fn ordinary_and_verbatim_paths_select_the_same_workspace() {
    use super::*;

    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path().join("research space")).unwrap();
    let ordinary = crate::platform::command_path(workspace.root());
    let relative = Path::new(r"Knowledge\new paper.txt");
    for root in [workspace.root(), ordinary.as_path()] {
        assert_eq!(workspace.root_relative(&root.join(relative)).unwrap(), relative);
        let other = root.with_file_name("research space other");
        assert!(workspace.root_relative(&other.join(relative)).is_err());
    }
    assert!(workspace.root_relative(relative).is_err());
}

#[cfg(unix)]
#[test]
fn replaced_parent_cannot_redirect_open_publish_or_staging_cleanup() {
    use super::*;
    use std::{io::Write, os::unix::fs::symlink};

    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path().join("workspace")).unwrap();
    let outside = temporary.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("paper.txt"), b"outside").unwrap();
    workspace.write("notes/paper.txt", b"inside", None).unwrap();
    symlink("notes", workspace.root.join("relative")).unwrap();
    symlink(
        workspace.root.join("notes"),
        workspace.root.join("absolute"),
    )
    .unwrap();
    for path in ["relative/paper.txt", "absolute/paper.txt"] {
        assert_eq!(workspace.read(path, 0, 100).unwrap().data, b"inside");
        workspace.edit(path, "inside", "inside", None).unwrap();
    }

    let resolved = workspace.resolve_existing("notes/paper.txt").unwrap();
    let selected = workspace.file_target(&resolved).unwrap();
    let mut publish = storage::PendingFile::at(selected.clone()).unwrap();
    publish.write_all(b"published").unwrap();
    let mut dropped = storage::PendingFile::at(selected.clone()).unwrap();
    dropped.write_all(b"discarded").unwrap();
    let pending_names: Vec<_> = fs::read_dir(workspace.root.join("notes"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().starts_with(".aros-tmp-"))
        .collect();
    for name in &pending_names {
        fs::write(outside.join(name), b"outside staging").unwrap();
    }
    let root = workspace.root.clone();
    let link = outside.clone();
    std::thread::spawn(move || {
        fs::rename(root.join("notes"), root.join("retained")).unwrap();
        symlink(link, root.join("notes")).unwrap();
    })
    .join()
    .unwrap();

    assert!(workspace.file_target(&resolved).is_err());
    let mut text = String::new();
    selected.open().unwrap().read_to_string(&mut text).unwrap();
    assert_eq!(text, "inside");
    publish.publish().unwrap();
    drop(dropped);
    assert_eq!(
        fs::read(workspace.root.join("retained/paper.txt")).unwrap(),
        b"published"
    );
    assert_eq!(fs::read(outside.join("paper.txt")).unwrap(), b"outside");
    for name in &pending_names {
        assert_eq!(fs::read(outside.join(name)).unwrap(), b"outside staging");
        assert!(!workspace.root.join("retained").join(name).exists());
    }
    assert!(workspace.read("notes/paper.txt", 0, 100).is_err());
    assert!(workspace.write("notes/paper.txt", b"wrong", None).is_err());
}

#[cfg(unix)]
#[test]
fn replaced_write_scope_keeps_the_selected_directory() {
    use super::*;
    use std::{io::Write, os::unix::fs::symlink};

    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path()).unwrap();
    workspace
        .write("scaling/task/result.txt", b"original", None)
        .unwrap();
    workspace
        .write("Knowledge/task/result.txt", b"reference", None)
        .unwrap();
    let scoped = workspace
        .with_write_scope(Some(&aros_protocol::WorkspaceWriteScope {
            roots: vec!["scaling".into()],
        }))
        .unwrap();
    let resolved = scoped.resolve_existing("scaling/task/result.txt").unwrap();
    fs::rename(
        workspace.root.join("scaling"),
        workspace.root.join("retained"),
    )
    .unwrap();
    symlink("Knowledge", workspace.root.join("scaling")).unwrap();

    let target = scoped.write_target(&resolved).unwrap();
    let mut pending = storage::PendingFile::at(target).unwrap();
    pending.write_all(b"retained contribution").unwrap();
    pending.publish().unwrap();
    assert_eq!(
        fs::read(workspace.root.join("retained/task/result.txt")).unwrap(),
        b"retained contribution"
    );
    assert_eq!(
        fs::read(workspace.root.join("Knowledge/task/result.txt")).unwrap(),
        b"reference"
    );
    assert!(scoped
        .write("scaling/task/result.txt", b"wrong", None)
        .is_err());

    fs::rename(
        workspace.root.join("retained/task"),
        workspace.root.join("retained/saved"),
    )
    .unwrap();
    symlink("../../Knowledge/task", workspace.root.join("retained/task")).unwrap();
    assert!(scoped.write_target(&resolved).is_err());
    assert_eq!(
        fs::read(workspace.root.join("Knowledge/task/result.txt")).unwrap(),
        b"reference"
    );
}

#[test]
fn directory_capture_rejects_new_root_members() {
    use super::*;
    use std::io::{self, Write};

    struct AddingFile(Option<PathBuf>);
    impl Write for AddingFile {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if let Some(path) = self.0.take() {
                #[cfg(unix)]
                let parent = fs::File::open(path.parent().unwrap())?;
                #[cfg(unix)]
                let modified = parent.metadata()?.modified()?;
                fs::write(path, b"new member")?;
                #[cfg(unix)]
                parent.set_modified(modified)?;
            }
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let temporary = tempfile::tempdir().unwrap();
    let workspace = Workspace::open(temporary.path()).unwrap();
    workspace
        .write("source/original.txt", b"original", None)
        .unwrap();
    let capture = workspace.capture_directory("source").unwrap();
    let error = capture
        .write_tar(
            AddingFile(Some(workspace.root.join("source/new.txt"))),
            None,
            None,
        )
        .unwrap_err();
    assert!(matches!(error, ExecutionError::FileOperationConflict(_)));
    let mut bytes = Vec::new();
    capture.write_tar(&mut bytes, None, None).unwrap();
    assert_eq!(
        tar::Archive::new(bytes.as_slice())
            .entries()
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().header().entry_type().is_file())
            .count(),
        2
    );
}
