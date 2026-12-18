#![cfg(target_os = "linux")]

use aros_execution::{
    BackendConfig, ContainerNetwork, ExecutorOptions, LocalExecutor, UserConnectionOptions,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

pub(crate) struct Fixture {
    pub(crate) root: tempfile::TempDir,
    networks: Vec<String>,
    containers: Vec<String>,
    server: Option<Child>,
}

fn docker(arguments: &[&str]) -> String {
    let output = Command::new("docker").args(arguments).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(server) = &mut self.server {
            let _ = server.kill();
            let _ = server.wait();
        }
        for container in &self.containers {
            let _ = Command::new("docker")
                .args(["rm", "--force", container])
                .output();
        }
        for network in &self.networks {
            let _ = Command::new("docker")
                .args(["network", "rm", network])
                .output();
        }
    }
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let base = std::env::var_os("AROS_FIXTURE_TMP")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let root = tempfile::Builder::new()
            .prefix("managed-compute-")
            .tempdir_in(base)
            .unwrap();
        Self {
            root,
            networks: vec![],
            containers: vec![],
            server: None,
        }
    }

    pub(crate) fn network(&mut self) -> (String, String) {
        let name = format!("origo-fixture-{}", uuid::Uuid::new_v4().simple());
        docker(&["network", "create", "--internal", &name]);
        self.networks.push(name.clone());
        let gateway = docker(&[
            "network",
            "inspect",
            "--format",
            "{{(index .IPAM.Config 0).Gateway}}",
            &name,
        ]);
        (name, gateway)
    }

    pub(crate) fn ssh(&mut self, gateways: &[&str]) -> (String, u64) {
        for name in ["host", "client"] {
            assert!(Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(self.root.path().join(name))
                .status()
                .unwrap()
                .success());
        }
        let username = String::from_utf8(Command::new("id").arg("-un").output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let root = self.root.path();
        let addresses = gateways
            .iter()
            .map(|address| format!("ListenAddress {address}\n"))
            .collect::<String>();
        fs::write(root.join("sshd.conf"), format!("{addresses}Port {port}\nHostKey {}\nPidFile {}\nAuthorizedKeysFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nAllowUsers {username}\nLogLevel ERROR\n", root.join("host").display(),root.join("sshd.pid").display(),root.join("client.pub").display())).unwrap();
        self.server = Some(
            Command::new("/usr/sbin/sshd")
                .args(["-D", "-e", "-f"])
                .arg(root.join("sshd.conf"))
                .stdout(Stdio::null())
                .stderr(fs::File::create(root.join("sshd.log")).unwrap())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while std::net::TcpStream::connect((gateways[0], port)).is_err() {
            assert!(
                self.server.as_mut().unwrap().try_wait().unwrap().is_none(),
                "{}",
                fs::read_to_string(root.join("sshd.log")).unwrap()
            );
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }
        (username, port as u64)
    }

    pub(crate) fn password_ssh(&mut self, network: &str, password: &str) -> String {
        let root = self.root.path();
        for name in ["host", "client"] {
            assert!(Command::new("ssh-keygen")
                .args(["-q", "-t", "ed25519", "-N", "", "-f"])
                .arg(root.join(name))
                .status()
                .unwrap()
                .success());
        }
        fs::write(root.join("sshd.conf"), "Port 22\nHostKey /fixture/host\nAuthorizedKeysFile /fixture/client.pub\nStrictModes no\nPasswordAuthentication yes\nPermitRootLogin yes\nKbdInteractiveAuthentication no\nUsePAM no\nLogLevel ERROR\n").unwrap();
        let dependencies = Command::new("ldd").arg("/usr/sbin/sshd").output().unwrap();
        assert!(dependencies.status.success());
        let libraries: Vec<_> = String::from_utf8(dependencies.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_whitespace().find(|item| item.starts_with('/')))
            .map(str::to_owned)
            .collect();
        let missing = docker(&["run", "--rm", "--network", "none", "--entrypoint", "python3",
            "origo/connection:transport", "-c",
            "import json,os,sys; print(json.dumps([p for p in json.loads(sys.argv[1]) if not os.path.exists(p)]))",
            &serde_json::to_string(&libraries).unwrap()]);
        let mut mounts: Vec<(PathBuf, String)> = serde_json::from_str::<Vec<String>>(&missing)
            .unwrap()
            .into_iter()
            .map(|path| (Path::new(&path).canonicalize().unwrap(), path))
            .collect();
        mounts.push((PathBuf::from("/usr/sbin/sshd"), "/usr/sbin/sshd".into()));
        for name in ["host", "client.pub", "sshd.conf"] {
            mounts.push((root.join(name), format!("/fixture/{name}")));
        }
        let name = format!("origo-sshd-{}", uuid::Uuid::new_v4().simple());
        self.containers.push(name.clone());
        let mut arguments = vec![
            "run".into(),
            "--detach".into(),
            "--name".into(),
            name.clone(),
            "--network".into(),
            network.into(),
            "--cpus".into(),
            "0.5".into(),
            "--memory".into(),
            "134217728".into(),
        ];
        for (source, destination) in mounts {
            arguments.extend([
                "--mount".into(),
                format!(
                    "type=bind,src={},dst={destination},readonly",
                    source.display()
                ),
            ]);
        }
        arguments.extend(["--entrypoint".into(), "/bin/sh".into(), "origo/connection:transport".into(),
            "-c".into(), "mkdir -p /run/sshd /research; useradd --system --no-create-home --shell /usr/sbin/nologin sshd; exec /usr/sbin/sshd -D -e -f /fixture/sshd.conf".into()]);
        docker(&arguments.iter().map(String::as_str).collect::<Vec<_>>());
        let mut child = Command::new("docker")
            .args(["exec", "-i", &name, "chpasswd"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(format!("root:{password}\n").as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = Command::new("docker")
                .args([
                    "exec",
                    &name,
                    "python3",
                    "-c",
                    "import socket; socket.create_connection(('127.0.0.1', 22), 1).close()",
                ])
                .output()
                .unwrap();
            if output.status.success() {
                break;
            }
            assert!(Instant::now() < deadline, "{}", docker(&["logs", &name]));
            thread::sleep(Duration::from_millis(50));
        }
        name
    }

    pub(crate) fn executor(
        &mut self,
        user: &str,
        network: &str,
    ) -> (LocalExecutor, ExecutorOptions) {
        let root = self.root.path().join(user);
        let options = ExecutorOptions {
            backends: vec![BackendConfig::Container {
                backend_id: "research".into(),
                image: "origo/connection:transport".into(),
                network: Some(ContainerNetwork::Named(network.into())),
                engine: "docker".into(),
                endpoint: "unix:///var/run/docker.sock".into(),
                max_concurrent: 2,
            }],
            user_connections: Some(UserConnectionOptions {
                backend_id: "research".into(),
                image: "origo/connection:transport".into(),
                adapters: vec![],
                adapter_catalog: None,
                memory_bytes: 256 * 1024 * 1024,
                cpu_cores: 1.0,
            }),
            ..Default::default()
        };
        let executor = LocalExecutor::open_with_options(
            root.join("workspace"),
            root.join("state"),
            options.clone(),
        )
        .unwrap();
        self.containers.push(format!(
            "origo-connection-{}-default",
            executor.identity().unwrap().trim()
        ));
        (executor, options)
    }
}

pub(crate) fn finish(executor: &LocalExecutor, id: &str) -> aros_protocol::ExecutionReceipt {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let receipt = executor.receipt(id).unwrap().unwrap();
        if receipt.status.is_terminal() {
            return receipt;
        }
        assert!(Instant::now() < deadline, "{receipt:?}");
        thread::sleep(Duration::from_millis(100));
    }
}
