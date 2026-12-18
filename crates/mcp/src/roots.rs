//! MCP roots describe the selected workspace; execution owns access controls.
use crate::{McpError, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

#[derive(Clone)]
pub(crate) struct Roots {
    directory: PathBuf,
    pub uri: String,
}

impl Roots {
    pub fn new(directory: &Path) -> Result<Self> {
        let uri = reqwest::Url::from_directory_path(directory)
            .map_err(|_| McpError::Configuration("workspace has no absolute file URI".into()))?;
        Ok(Self {
            directory: directory.to_owned(),
            uri: uri.into(),
        })
    }

    pub fn result(&self) -> Result<Value> {
        if !self.directory.is_dir() || self.directory.canonicalize()? != self.directory {
            return Err(McpError::Configuration(
                "MCP workspace root is unavailable or has moved".into(),
            ));
        }
        Ok(json!({"roots":[{"uri":self.uri,"name":"Research workspace"}]}))
    }

    /// This runs on the transport reader without acquiring the registry or an
    /// invocation lock: a server can request roots while a tool call is pending.
    pub fn response(&self, request: &Value) -> Value {
        let result = if request["method"] == "roots/list" {
            self.result()
                .map_err(|_| (-32603, "Workspace root is unavailable"))
        } else {
            Err((-32601, "Client capability not supported"))
        };
        match result {
            Ok(result) => json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
            Err((code, message)) => {
                json!({"jsonrpc":"2.0","id":request["id"],"error":{"code":code,"message":message}})
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_uri_encodes_paths_and_round_trips() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("研究 # % workspace");
        std::fs::create_dir(&directory).unwrap();
        let directory = directory.canonicalize().unwrap();
        let roots = Roots::new(&directory).unwrap();
        let uri = reqwest::Url::parse(&roots.uri).unwrap();
        assert_eq!(uri.to_file_path().unwrap(), directory);
        assert!(roots.uri.contains("%23%20%25"));
        assert!(!roots.uri.contains('研'));
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_and_unc_are_file_uris() {
        for (path, expected) in [
            (
                r"C:\Research space\中文",
                "file:///C:/Research%20space/%E4%B8%AD%E6%96%87/",
            ),
            (r"\\?\C:\Research space", "file:///C:/Research%20space/"),
            (
                r"\\server\share\Research space",
                "file://server/share/Research%20space/",
            ),
            (
                r"\\?\UNC\server\share\Research space",
                "file://server/share/Research%20space/",
            ),
        ] {
            assert_eq!(Roots::new(Path::new(path)).unwrap().uri, expected);
        }
    }
}
