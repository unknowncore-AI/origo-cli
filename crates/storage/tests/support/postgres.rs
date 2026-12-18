//! Isolated PostgreSQL fixture shared by native domain storage tests.
#![allow(dead_code)]
use std::{fs, path::PathBuf, process::Command};
pub struct Pg {
    pub directory: tempfile::TempDir,
    bin: PathBuf,
    pub port: u16,
}
impl Pg {
    pub fn launch() -> Self {
        let bin = PathBuf::from(
            std::env::var_os("AROS_TEST_PG_BIN").expect("set a PostgreSQL bin directory"),
        );
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let data = root.join("data");
        let socket = root.join("socket");
        fs::create_dir(&socket).unwrap();
        let mut init = Command::new(bin.join("initdb"));
        init.args([
            "--no-sync",
            "--no-locale",
            "--encoding=UTF8",
            "--auth=trust",
            "-U",
            "aros_fixture",
            "-D",
        ])
        .arg(&data);
        if let Some(share) = std::env::var_os("AROS_TEST_PG_SHARE") {
            init.arg("-L").arg(share);
        }
        let result = init.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let cert = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
                "-addext",
                "subjectAltName=DNS:localhost,IP:127.0.0.1",
                "-keyout",
            ])
            .arg(root.join("server.key"))
            .arg("-out")
            .arg(root.join("server.crt"))
            .output()
            .unwrap();
        assert!(cert.status.success());
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(root.join("server.key"), fs::Permissions::from_mode(0o600)).unwrap();
        let socket_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket_listener.local_addr().unwrap().port();
        drop(socket_listener);
        let fixture = Self {
            directory,
            bin,
            port,
        };
        fixture.start();
        fixture
    }
    pub fn start(&self) {
        let root = self.directory.path();
        let options = format!(
            "-h 127.0.0.1 -k {} -p {} -c ssl=on -c ssl_cert_file={} -c ssl_key_file={}",
            root.join("socket").display(),
            self.port,
            root.join("server.crt").display(),
            root.join("server.key").display()
        );
        let out = Command::new(self.bin.join("pg_ctl"))
            .arg("-D")
            .arg(root.join("data"))
            .arg("-l")
            .arg(root.join("postgres.log"))
            .args(["-w", "-t", "10", "-o", &options, "start"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            fs::read_to_string(root.join("postgres.log")).unwrap_or_default()
        );
    }
    pub fn stop(&self) {
        let out = Command::new(self.bin.join("pg_ctl"))
            .arg("-D")
            .arg(self.directory.path().join("data"))
            .args(["-m", "fast", "-w", "-t", "10", "stop"])
            .output()
            .unwrap();
        assert!(out.status.success());
    }
}
impl Drop for Pg {
    fn drop(&mut self) {
        let _ = Command::new(self.bin.join("pg_ctl"))
            .arg("-D")
            .arg(self.directory.path().join("data"))
            .args(["-m", "immediate", "-w", "-t", "5", "stop"])
            .output();
    }
}
