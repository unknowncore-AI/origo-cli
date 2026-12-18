use aros_execution::EnvironmentConfig;
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub fn digest(path: &Path) -> String {
    format!("{:x}", Sha256::digest(fs::read(path).unwrap()))
}

pub fn count_probes(python: &Path, root: &Path) -> PathBuf {
    let site = Command::new(python)
        .args([
            "-I",
            "-c",
            "import sysconfig;print(sysconfig.get_path('purelib'))",
        ])
        .output()
        .unwrap();
    assert!(site.status.success());
    let site = PathBuf::from(String::from_utf8(site.stdout).unwrap().trim());
    let counter = root.join("activation-probes.txt");
    let literal = serde_json::to_string(&counter.to_string_lossy()).unwrap();
    fs::write(site.join("_aros_activation_count.pth"), format!("import sys; _aros_seen = getattr(sys, '_aros_activation_seen', False); _aros_written = None if _aros_seen else open({literal}, 'a').write('probe\\n'); sys._aros_activation_seen = True\n")).unwrap();
    counter
}

pub fn probes(counter: &Path) -> usize {
    fs::read_to_string(counter)
        .unwrap_or_default()
        .lines()
        .count()
}

pub struct PythonFixture {
    pub definition: EnvironmentConfig,
    pub python: PathBuf,
    pub extension: PathBuf,
    pub lock: PathBuf,
}
impl PythonFixture {
    pub fn create(root: &Path, backend: &str) -> Self {
        let base = root.join("base");
        let extension = root.join("extension");
        let lock = root.join("resolved.lock");
        fs::write(
            &lock,
            "# stdlib and fixture modules; no downloaded packages\n",
        )
        .unwrap();
        let python = std::env::var_os("AROS_TEST_PYTHON").unwrap_or_else(|| "python3".into());
        assert!(Command::new(python)
            .args(["-m", "venv", "--without-pip"])
            .arg(&base)
            .status()
            .unwrap()
            .success());
        let base_python = base.join("bin/python");
        let site = Command::new(&base_python)
            .args([
                "-I",
                "-c",
                "import sysconfig;print(sysconfig.get_path('purelib'))",
            ])
            .output()
            .unwrap();
        let site = PathBuf::from(String::from_utf8(site.stdout).unwrap().trim());
        fs::write(site.join("aros_fixture_base.py"), "VALUE = 'shared-base'\n").unwrap();
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../environments/create_extension.py");
        let output = Command::new(&base_python)
            .arg(script)
            .arg("--base-python")
            .arg(&base_python)
            .arg("--base-lock")
            .arg(&lock)
            .args([
                "--base-id",
                "fixture-base-v1",
                "--without-pip",
                "--destination",
            ])
            .arg(&extension)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let python = extension.join("bin/python");
        let site = Command::new(&python)
            .args([
                "-I",
                "-c",
                "import sysconfig;print(sysconfig.get_path('purelib'))",
            ])
            .output()
            .unwrap();
        let site = PathBuf::from(String::from_utf8(site.stdout).unwrap().trim());
        fs::write(
            site.join("aros_fixture_project.py"),
            "VALUE = 'project-extension'\n",
        )
        .unwrap();
        let audit_path =
            serde_json::to_string(&root.join("probe-home.json").to_string_lossy()).unwrap();
        fs::write(site.join("_aros_scope_probe.pth"), format!("import os,json; json.dump(dict(home=os.environ.get('HOME'),ssh_agent_visible='SSH_AUTH_SOCK' in os.environ),open({audit_path},'w'))\n")).unwrap();
        let receipt = extension.join("aros-environment.json");
        let definition = EnvironmentConfig::Python {
            image_id: None,
            id: "scientific-fixture".into(),
            version: "v1".into(),
            backend_id: backend.into(),
            receipt_path: receipt.to_string_lossy().into_owned(),
            receipt_sha256: digest(&receipt),
            python_sha256: digest(&python),
            lock_path: lock.to_string_lossy().into_owned(),
            lock_sha256: digest(&lock),
        };
        Self {
            definition,
            python,
            extension,
            lock,
        }
    }
    pub fn check_probe_home(&self, workspace: &Path) {
        let audit: serde_json::Value = serde_json::from_slice(
            &fs::read(self.lock.parent().unwrap().join("probe-home.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(audit["home"], workspace.to_str().unwrap());
        assert_eq!(audit["ssh_agent_visible"], false);
    }
}
