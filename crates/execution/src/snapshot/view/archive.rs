use super::{invalid, SnapshotView};
use crate::Result;
use std::io::{self, Write};

impl SnapshotView {
    pub fn write_tar(
        &self,
        path: &str,
        output: impl Write,
        max_bytes: Option<u64>,
        max_entries: Option<usize>,
    ) -> Result<()> {
        self.write_tar_with_source_metadata(path, output, max_bytes, max_entries, true)
    }

    pub fn write_tar_with_source_metadata(
        &self,
        path: &str,
        output: impl Write,
        max_bytes: Option<u64>,
        max_entries: Option<usize>,
        source_metadata: bool,
    ) -> Result<()> {
        let directory = self.resolve(path)?.join("/");
        if !directory.is_empty() && self.entry(&directory)?.kind != "directory" {
            return Err(invalid("snapshot capture requires a directory"));
        }
        let prefix = if directory.is_empty() {
            directory
        } else {
            directory + "/"
        };
        let mut archive = tar::Builder::new(output);
        let mut bytes = 0u64;
        for (count, (name, entry)) in self
            .entries
            .range(prefix.clone()..)
            .take_while(|(name, _)| name.starts_with(&prefix))
            .enumerate()
        {
            archive.get_mut().flush()?;
            if max_entries.is_some_and(|limit| count >= limit) {
                return Err(invalid("Snapshot capture exceeds max_entries"));
            }
            bytes = bytes
                .checked_add(entry.bytes)
                .ok_or_else(|| invalid("Snapshot capture is too large"))?;
            if max_bytes.is_some_and(|limit| bytes > limit) {
                return Err(invalid("Snapshot capture exceeds max_bytes"));
            }
            if source_metadata {
                let signature = serde_json::to_string(&serde_json::json!([
                    "snapshot",
                    self.id,
                    name,
                    entry.digest,
                    entry.target
                ]))?;
                archive.append_pax_extensions([("aros.source_signature", signature.as_bytes())])?;
            }
            let mut header = tar::Header::new_gnu();
            header.set_mode(entry.mode);
            header.set_mtime(0);
            header.set_size(0);
            let relative = &name[prefix.len()..];
            match entry.kind.as_str() {
                "directory" => {
                    header.set_entry_type(tar::EntryType::Directory);
                    archive.append_data(&mut header, relative, io::empty())?;
                }
                "file" => {
                    header.set_entry_type(tar::EntryType::Regular);
                    header.set_size(entry.bytes);
                    archive.append_data(&mut header, relative, self.open_read(name)?)?;
                }
                "symlink" => {
                    header.set_entry_type(tar::EntryType::Symlink);
                    archive.append_link(
                        &mut header,
                        relative,
                        entry
                            .target
                            .as_ref()
                            .ok_or_else(|| invalid("snapshot link target missing"))?,
                    )?;
                }
                _ => return Err(invalid("Unsupported snapshot entry")),
            }
        }
        archive.finish()?;
        Ok(())
    }
}
