use super::{validation, EnvironmentConfig, EnvironmentConfigExt};
use crate::{backends::invalid, LocalExecutor, Result};
use aros_protocol::{ExecutionEnvironmentBinding, ExecutionRequest};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

const PROBE: &str = r#"import json,os,sys,sysconfig
expected=json.loads(sys.argv[1])
actual=dict(python=sys.version,implementation=sys.implementation.name,abi=sysconfig.get_config_var('SOABI'),platform=sysconfig.get_platform())
if os.path.realpath(sys.prefix)!=os.path.realpath(expected['prefix']):
    raise SystemExit('Selected interpreter no longer enters the declared environment')
for key,value in actual.items():
    if value!=expected[key]:
        raise SystemExit('Python environment '+key+' differs from its recorded base')
if 'python_sha256' in expected:
    import hashlib,stat
    with open(sys.executable,'rb') as interpreter:
        metadata=os.fstat(interpreter.fileno())
        if not stat.S_ISREG(metadata.st_mode) or metadata.st_size>128*1024*1024:
            raise SystemExit('Python interpreter must be a regular file within its size limit')
        digest=hashlib.sha256()
        total=0
        while chunk:=interpreter.read(64*1024):
            total+=len(chunk)
            if total>128*1024*1024:
                raise SystemExit('Python interpreter exceeds its size limit')
            digest.update(chunk)
        if digest.hexdigest()!=expected['python_sha256']:
            raise SystemExit('Python interpreter differs from its recorded base')
if len(sys.argv)>2:
    command=json.loads(sys.argv[2])
    if os.name=='nt':
        import subprocess
        raise SystemExit(subprocess.call(command))
    os.execvpe(command[0],command,os.environ)
"#;
const RESERVED: &[&str] = &[
    "VIRTUAL_ENV",
    "PYTHONHOME",
    "PYTHONPATH",
    "PYTHONUSERBASE",
    "PYTHONNOUSERSITE",
];

#[cfg(test)]
mod tests {
    use super::*;
    use aros_protocol::{ExecutionStatus, OutputStream};
    use std::{process::Command, time::Duration};

    #[test]
    fn validated_interpreter_retains_child_lifetime_arguments_and_exit_status() {
        let root = tempfile::tempdir().unwrap();
        let python = std::env::var("AROS_TEST_PYTHON")
            .unwrap_or_else(|_| if cfg!(windows) { "python" } else { "python3" }.into());
        let identity = Command::new(&python).args(["-I", "-c",
            "import json,sys,sysconfig; print(json.dumps(dict(prefix=sys.prefix,python=sys.version,implementation=sys.implementation.name,abi=sysconfig.get_config_var('SOABI'),platform=sysconfig.get_platform(),executable=sys.executable)))"
        ]).output().unwrap();
        assert!(identity.status.success(), "{}", String::from_utf8_lossy(&identity.stderr));
        let mut expected: Value = serde_json::from_slice(&identity.stdout).unwrap();
        let python = expected.as_object_mut().unwrap().remove("executable").unwrap();
        let python = python.as_str().unwrap();
        let arguments = ["research value", "研究🙂", "line1\nline2", "quoted \"value\"", "trailing\\"];
        let script = "import json,sys,time\nfrom pathlib import Path\nprint('child-started',flush=True)\ntime.sleep(0.15)\nvalue=json.dumps(sys.argv[1:],ensure_ascii=False)\nPath('completed.json').write_text(value,encoding='utf-8')\nprint(value,flush=True)\nprint('child-stderr',file=sys.stderr,flush=True)\nraise SystemExit(7)\n";
        let mut target = vec![python.to_owned(), "-X".into(), "utf8".into(), "-c".into(), script.into()];
        target.extend(arguments.map(str::to_owned));
        let request = ExecutionRequest {
            execution_id: "validated-child".into(),
            command: vec![python.into(), "-I".into(), "-B".into(), "-c".into(), PROBE.into(),
                serde_json::to_string(&expected).unwrap(), serde_json::to_string(&target).unwrap()],
            timeout_ms: Some(5000),
            ..Default::default()
        };
        let executor = crate::LocalExecutor::open(root.path().join("research folder"), root.path().join("state")).unwrap();
        executor.start(request.clone()).unwrap();
        let receipt = executor.wait(&request.execution_id, Duration::from_secs(10)).unwrap();
        let stdout = executor.read_output(&request.execution_id, OutputStream::Stdout, 0, 4096).unwrap().data;
        let stderr = executor.read_output(&request.execution_id, OutputStream::Stderr, 0, 4096).unwrap().data;
        assert_eq!((receipt.status, receipt.exit_code), (ExecutionStatus::Failed, Some(7)),
            "{receipt:?}; stdout={}; stderr={}", String::from_utf8_lossy(&stdout), String::from_utf8_lossy(&stderr));
        let completed: Value = serde_json::from_slice(&std::fs::read(executor.workspace().root().join("completed.json")).unwrap()).unwrap();
        assert_eq!(completed, serde_json::json!(arguments));
        let stdout = String::from_utf8(stdout).unwrap();
        assert!(stdout.starts_with("child-started\n") || stdout.starts_with("child-started\r\n"));
        assert_eq!(serde_json::from_str::<Value>(stdout.lines().nth(1).unwrap()).unwrap(), completed);
        assert_eq!(String::from_utf8(stderr).unwrap().trim(), "child-stderr");
        assert_eq!(executor.execution_request(&request.execution_id).unwrap(), request);
    }
}

pub(super) fn checked_file(path: &str, expected: &str, cap: u64, retain: bool) -> Result<Vec<u8>> {
    if !std::fs::metadata(path)?.is_file() {
        return Err(invalid("environment material must be a regular file"));
    }
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > cap {
        return Err(invalid(
            "environment material must be a regular file within its size limit",
        ));
    }
    let mut data = Vec::new();
    let mut digest = Sha256::new();
    let mut total = 0;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let size = file.read(&mut buffer)?;
        if size == 0 {
            break;
        }
        total += size as u64;
        if total > cap {
            return Err(invalid("environment material exceeds its size limit"));
        }
        digest.update(&buffer[..size]);
        if retain {
            data.extend_from_slice(&buffer[..size]);
        }
    }
    if format!("{:x}", digest.finalize()) != expected {
        return Err(invalid(format!(
            "environment material digest changed: {path}"
        )));
    }
    Ok(data)
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct Installed {
    pub binding: ExecutionEnvironmentBinding,
    expected: Value,
}

impl Installed {
    pub fn probe_command(&self) -> Result<Vec<String>> {
        Ok(vec![
            self.binding
                .python
                .clone()
                .expect("declared Python binding"),
            "-I".into(),
            "-B".into(),
            "-c".into(),
            PROBE.into(),
            serde_json::to_string(&self.expected)?,
        ])
    }

    pub fn before_execution(&self, mut request: ExecutionRequest) -> Result<ExecutionRequest> {
        let mut command = self.probe_command()?;
        command.push(serde_json::to_string(&request.command)?);
        request.command = command;
        Ok(request)
    }
}

pub(super) fn installed(
    definition: &EnvironmentConfig,
    executor: &LocalExecutor,
) -> Result<(Installed, bool)> {
    if let Some(installed) = validation::cached(&executor.state_root, definition, executor.workspace.root(), false) {
        return Ok((installed, true));
    }
    let installed = verify_materials(
        definition,
        executor,
        false,
        &mut validation::Materials::default(),
    )?;
    Ok((installed, false))
}

pub(super) fn verify_scoped(
    definition: &EnvironmentConfig,
    executor: &LocalExecutor,
    confined: bool,
    reuse: bool,
    probe: impl FnOnce(Vec<String>) -> Result<()>,
) -> Result<ExecutionEnvironmentBinding> {
    let installed =
        validation::installed(&executor.state_root, definition, executor.workspace.root(), confined, reuse, validation::exclusive, |materials| {
            let installed = verify_materials(definition, executor, confined, materials)?;
            probe(installed.probe_command()?)?;
            Ok(installed)
        })?;
    Ok(installed.binding)
}

pub(super) fn verify_materials(
    definition: &EnvironmentConfig,
    executor: &LocalExecutor,
    confined: bool,
    materials: &mut validation::Materials,
) -> Result<Installed> {
    let EnvironmentConfig::Python {
        receipt_path,
        receipt_sha256,
        python_sha256,
        lock_path,
        lock_sha256,
        image_id,
        ..
    } = definition
    else {
        unreachable!()
    };
    let receipt_path = executor.environment_material_path(definition, receipt_path)?;
    let lock_path = executor.environment_material_path(definition, lock_path)?;
    materials.watch(&receipt_path)?;
    materials.watch(&lock_path)?;
    if confined {
        for material in [&receipt_path, &lock_path] {
            if !std::fs::canonicalize(material)?.starts_with(executor.workspace.root()) {
                return Err(invalid(
                    "registered local environment materials must remain in the user workspace",
                ));
            }
        }
    }
    let manifest: Value = serde_json::from_slice(&checked_file(
        &receipt_path.to_string_lossy(),
        receipt_sha256,
        1024 * 1024,
        true,
    )?)?;
    if manifest["format_version"] != 1
        || !matches!(
            manifest["kind"].as_str(),
            Some("python-project-extension" | "python-environment" | "python-runtime")
        )
    {
        return Err(invalid(
            "Python environment requires a format 1 Python environment receipt",
        ));
    }
    let python = manifest["extension_python"]
        .as_str()
        .ok_or_else(|| invalid("environment receipt has no extension_python"))?;
    let path = executor.environment_material_path(definition, python)?;
    let runtime = manifest["kind"] == "python-runtime";
    let root = if runtime {
        executor.environment_material_path(definition,
            manifest["base"]["prefix"]
                .as_str()
                .ok_or_else(|| invalid("Python runtime receipt has no prefix"))?,
        )?
    } else {
        venv_root(&path)?.to_owned()
    };
    materials.watch(&path)?;
    if !runtime || root.join("pyvenv.cfg").is_file() {
        materials.watch(root.join("pyvenv.cfg"))?;
    }
    if confined && !std::fs::canonicalize(&root)?.starts_with(executor.workspace.root()) {
        return Err(invalid(
            "registered local venv must remain in the user workspace",
        ));
    }
    checked_file(&lock_path.to_string_lossy(), lock_sha256, 32 * 1024 * 1024, false)?;
    let prefix = executor.product_worker_path(&ExecutionRequest {
        backend_id: Some(definition.backend_id().into()),
        ..Default::default()
    }, &root)?;
    let mut expected = serde_json::json!({"prefix": prefix});
    if image_id.is_some() {
        expected["python_sha256"] = python_sha256.clone().into();
    } else {
        checked_file(&path.to_string_lossy(), python_sha256, 128 * 1024 * 1024, false)?;
    }
    for field in ["python", "implementation", "abi", "platform"] {
        expected[field] = manifest["base"]
            .get(field)
            .ok_or_else(|| invalid(format!("Python environment receipt has no {field}")))?
            .clone();
    }
    let mut binding = definition.binding()?;
    binding.python = Some(path.to_string_lossy().into_owned());
    binding.python_sha256 = Some(python_sha256.clone());
    binding.lock_sha256 = Some(lock_sha256.clone());
    Ok(Installed { binding, expected })
}

pub(super) fn venv_root(python: &Path) -> Result<&Path> {
    let bin = python
        .parent()
        .ok_or_else(|| invalid("Python environment path has no bin directory"))?;
    if !matches!(
        bin.file_name().and_then(|p| p.to_str()),
        Some("bin" | "Scripts")
    ) {
        return Err(invalid(
            "extension_python must be inside its venv bin or Scripts directory",
        ));
    }
    bin.parent()
        .ok_or_else(|| invalid("Python environment path has no root"))
}

pub(super) fn activate(
    request: &ExecutionRequest,
    cwd: &Path,
    binding: &mut ExecutionEnvironmentBinding,
    base_path: &std::ffi::OsStr,
    container: bool,
    workspace: &crate::Workspace,
) -> Result<ExecutionRequest> {
    if request.env.keys().any(|key| {
        RESERVED.iter().any(|reserved| {
            if cfg!(windows) {
                key.eq_ignore_ascii_case(reserved)
            } else {
                key == reserved
            }
        })
    }) {
        return Err(invalid(
            "request env overrides a variable owned by the selected Python environment",
        ));
    }
    let python = Path::new(binding.python.as_deref().expect("verified Python binding"));
    let root = venv_root(python)
        .ok()
        .filter(|root| root.join("pyvenv.cfg").is_file());
    let bin = python.parent().unwrap();
    let inherited_path = request
        .env
        .iter()
        .find(|(name, _)| {
            if cfg!(windows) {
                name.eq_ignore_ascii_case("PATH")
            } else {
                name.as_str() == "PATH"
            }
        })
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| base_path.to_string_lossy().into_owned());
    let container_paths = container
        .then(|| crate::backends::container_paths::ContainerPaths::new(workspace))
        .transpose()?;
    let selected_path = if let Some(projection) = &container_paths {
        projection
            .prepend_search_path(&[bin.to_owned()], std::ffi::OsStr::new(&inherited_path))?
            .into()
    } else {
        let paths = std::iter::once(bin.to_path_buf()).chain(std::env::split_paths(&inherited_path));
        std::env::join_paths(paths).map_err(|_| invalid("invalid environment PATH"))?
    };
    let mut selected = request.clone();
    if cfg!(windows) {
        selected
            .env
            .retain(|key, _| !key.eq_ignore_ascii_case("PATH"));
    }
    selected
        .env
        .insert("PATH".into(), selected_path.to_string_lossy().into_owned());
    if let Some(root) = root {
        selected
            .env
            .insert("VIRTUAL_ENV".into(), root.to_string_lossy().into_owned());
    }
    selected.env.insert("PYTHONNOUSERSITE".into(), "1".into());
    selected
        .env
        .insert("PYTHONDONTWRITEBYTECODE".into(), "1".into());
    let program = &request.command[0];
    let python_command = if cfg!(windows) {
        ["python", "python.exe", "python3", "python3.exe"]
            .iter()
            .any(|name| program.eq_ignore_ascii_case(name))
    } else {
        matches!(program.as_str(), "python" | "python3")
    };
    let resolved = if python_command {
        python.to_path_buf()
    } else if container {
        PathBuf::from(program)
    } else {
        resolve_program(program, cwd, &selected_path)?
    };
    selected.command[0] = resolved.to_string_lossy().into_owned();
    if let Some(projection) = &container_paths {
        selected.command[0] = projection.program(&selected.command[0]);
    }
    binding.resolved_program = if container {
        selected.command[0].starts_with('/')
    } else {
        resolved.is_absolute()
    }.then(|| selected.command[0].clone());
    Ok(selected)
}

pub(crate) fn resolve_program(
    program: &str,
    cwd: &Path,
    paths: &std::ffi::OsStr,
) -> Result<PathBuf> {
    let path = Path::new(program);
    let candidates: Vec<PathBuf> = if path.is_absolute() {
        vec![path.into()]
    } else if path.components().count() > 1 {
        vec![cwd.join(path)]
    } else {
        std::env::split_paths(paths)
            .map(|dir| {
                if dir.is_absolute() {
                    dir.join(path)
                } else {
                    cwd.join(dir).join(path)
                }
            })
            .collect()
    };
    for candidate in candidates {
        #[cfg(windows)]
        let candidates: Vec<PathBuf> = if candidate.extension().is_none() {
            vec![
                candidate.with_extension("exe"),
                candidate.with_extension("com"),
                candidate,
            ]
        } else {
            vec![candidate]
        };
        #[cfg(not(windows))]
        let candidates = [candidate];
        for candidate in candidates {
            if let Ok(meta) = candidate.metadata() {
                if !meta.is_file() {
                    continue;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if meta.permissions().mode() & 0o111 == 0 {
                        continue;
                    }
                }
                return Ok(candidate);
            }
        }
    }
    Err(invalid(
        "program not found in the selected environment PATH",
    ))
}
