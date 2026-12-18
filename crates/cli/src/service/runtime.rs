use super::{Result, UpArgs};
use std::{
    env, fs,
    path::{Path, PathBuf},
};

pub(super) struct Runtime {
    pub root: PathBuf,
    pub host_binary: PathBuf,
    pub execution_supervisor: Option<PathBuf>,
    pub python: PathBuf,
    pub universe: PathBuf,
}

pub(super) fn selected(args: &UpArgs, discover: bool) -> Result<Option<Runtime>> {
    selected_path(args.runtime.as_deref(), discover)
}

pub(super) fn selected_path(explicit: Option<&Path>, discover: bool) -> Result<Option<Runtime>> {
    let root = match explicit {
        Some(path) => fs::canonicalize(path)?,
        None if discover => {
            let exe = env::current_exe()?;
            let Some(bin) = exe.parent().filter(|p| p.ends_with("bin")) else {
                return Ok(None);
            };
            let Some(root) = bin.parent().filter(|p| p.join("venv/bin/python").is_file()) else {
                return Ok(None);
            };
            root.to_owned()
        }
        None => return Ok(None),
    };
    let bin = root.join("bin");
    Ok(Some(Runtime {
        python: root.join("venv/bin/python"),
        host_binary: bin.join("aros-host"),
        execution_supervisor: Some(bin.join("aros-execution-supervisor")),
        universe: bin.join("aros-universe"),
        root,
    }))
}

pub(super) fn lease(root: Option<&Path>) -> Result<Option<fs::File>> {
    root.map(aros_execution::lease_runtime)
        .transpose()
        .map_err(Into::into)
}
