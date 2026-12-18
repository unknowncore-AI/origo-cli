use super::*;

impl LocalExecutor {
    pub fn connection_storage_usage(&self) -> Result<Vec<(PathBuf, (u64, u64))>> {
        let Some(options) = &self.options.user_connections else { return Ok(Vec::new()) };
        let entries = match fs::read_dir(self.state_root.join("network-connections")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut roots = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() { continue }
            let path = entry.path().join("runtime");
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_dir() => roots.push(path.canonicalize()?),
                Ok(_) => {},
                Err(error) if error.kind() == io::ErrorKind::NotFound => {},
                Err(error) => return Err(error.into()),
            }
        }
        if roots.is_empty() { return Ok(Vec::new()) }
        let backend = self.connection_backend()?;
        let name = format!("origo-storage-{}", uuid::Uuid::new_v4().simple());
        let mut args = vec![
            "run".into(), "--rm".into(), "--name".into(), name.clone(),
            "--pull=never".into(), "--network=none".into(), "--read-only".into(),
            "--cap-drop=ALL".into(), "--cap-add=DAC_READ_SEARCH".into(),
            "--security-opt=no-new-privileges".into(), "--user=0:0".into(),
            "--cpus=1".into(), "--memory=128m".into(), "--pids-limit=32".into(),
        ];
        for (index, path) in roots.iter().enumerate() {
            let source = path.to_string_lossy().replace('"', "\"\"");
            args.extend(["--mount".into(), format!("type=bind,\"src={source}\",dst=/usage/{index},readonly")]);
        }
        args.extend([
            "--entrypoint=python3".into(), options.image.clone(), "-I".into(), "-c".into(),
            include_str!("storage_usage.py").into(), roots.len().to_string(),
        ]);
        let output = container::checked(backend, &args);
        let _ = container::checked(backend, &["rm".into(), "--force".into(), name]);
        let measurements: Vec<(u64, u64)> = serde_json::from_slice(&output?.stdout)?;
        if measurements.len() != roots.len() { return Err(invalid("connection storage measurement is incomplete")) }
        Ok(roots.into_iter().zip(measurements).collect())
    }
}
