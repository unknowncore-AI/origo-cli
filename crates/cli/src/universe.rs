mod discovery;
use crate::{checked, endpoint, print_response};
use clap::Subcommand;
use reqwest::blocking::{Body, Client};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    error::Error,
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

#[derive(Subcommand)]
pub enum UniverseCommand {
    #[command(flatten)]
    Discovery(discovery::DiscoveryCommand),
    /// Export {"refs":[{"origin":...,"object_id":...,"version_id":...}]} to a local archive.
    Export {
        selection: PathBuf,
        destination: PathBuf,
        /// Retain the server's download cache after a verified local download.
        #[arg(long)]
        keep_cache: bool,
    },
    /// Download a previously exported archive and verify its SHA-256 before saving.
    Download {
        sha256: String,
        destination: PathBuf,
    },
    /// Import an archive without changing its origins, versions or ownership.
    Import {
        archive: PathBuf,
        /// Defaults to a stable identity derived from the archive digest.
        #[arg(long)]
        command_id: Option<String>,
    },
    /// Read committed import references without uploading the archive again.
    BundleRefs {
        command_id: String,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: u64,
        #[arg(long)]
        project: Option<String>,
    },
    /// Release a cached export; the original research objects remain available.
    Release { sha256: String },
}

pub fn run(
    client: &Client,
    base: &reqwest::Url,
    command: UniverseCommand,
) -> Result<(), Box<dyn Error>> {
    match command {
        UniverseCommand::Discovery(command) => discovery::run(client, base, command),
        UniverseCommand::Export {
            selection,
            destination,
            keep_cache,
        } => {
            let selection: Value = serde_json::from_reader(File::open(selection)?)?;
            let mut receipt: Value = checked(
                client
                    .post(endpoint(base, &["v1", "universe", "bundles", "export"])?)
                    .json(&selection)
                    .send()?,
            )?
            .json()?;
            let hash = receipt["result"]["bundle_sha256"]
                .as_str()
                .ok_or("Export omitted bundle digest")?
                .to_owned();
            let size = download(client, base, &hash, &destination)?;
            receipt["result"]["destination"] = json!(destination);
            receipt["result"]["size_bytes"] = json!(size);
            if !keep_cache {
                checked(client.delete(bundle_url(base, &hash)?).send()?)?;
                receipt["result"]["cache_released"] = json!(true);
            }
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
        UniverseCommand::Download {
            sha256,
            destination,
        } => {
            let size = download(client, base, &sha256, &destination)?;
            println!(
                "{}",
                json!({"bundle_sha256":sha256,"size_bytes":size,"destination":destination})
            );
            Ok(())
        }
        UniverseCommand::Import {
            archive,
            command_id,
        } => {
            let mut file = File::open(&archive)?;
            let (hash, size) = hash_reader(&mut file)?;
            file.seek(SeekFrom::Start(0))?;
            let command_id = command_id.unwrap_or_else(|| format!("universe-import-{hash}"));
            print_response(
                client
                    .post(endpoint(base, &["v1", "universe", "bundles", "import"])?)
                    .header("content-type", "application/vnd.aros.universe-bundle+tar")
                    .header("x-universe-command-id", command_id)
                    .header("x-universe-bundle-sha256", hash)
                    .body(Body::sized(file, size))
                    .send()?,
            )
        }
        UniverseCommand::Release { sha256 } => {
            print_response(client.delete(bundle_url(base, &sha256)?).send()?)
        }
        UniverseCommand::BundleRefs {
            command_id,
            cursor,
            limit,
            project,
        } => print_response(
            client
                .post(endpoint(base, &["v1", "universe", "bundles", "refs"])?)
                .json(&aros_protocol::UniverseBundleRefsRequest {
                    command_id,
                    cursor,
                    limit: Some(limit),
                    project_id: project,
                })
                .send()?,
        ),
    }
}

fn bundle_url(base: &reqwest::Url, hash: &str) -> Result<reqwest::Url, Box<dyn Error>> {
    if hash.len() != 64
        || !hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("Bundle SHA-256 must contain 64 lowercase hexadecimal characters".into());
    }
    endpoint(base, &["v1", "universe", "bundles", hash])
}

fn download(
    client: &Client,
    base: &reqwest::Url,
    hash: &str,
    destination: &Path,
) -> Result<u64, Box<dyn Error>> {
    let mut response = checked(client.get(bundle_url(base, hash)?).send()?)?;
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut output = tempfile::NamedTempFile::new_in(parent)?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 131_072];
    loop {
        let count = response.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        output.write_all(&buffer[..count])?;
        digest.update(&buffer[..count]);
        size += count as u64;
    }
    if format!("{:x}", digest.finalize()) != hash {
        return Err("Downloaded archive does not match the requested SHA-256".into());
    }
    output.as_file().sync_all()?;
    output.persist_noclobber(destination)?;
    Ok(size)
}

fn hash_reader(reader: &mut impl Read) -> Result<(String, u64), std::io::Error> {
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut buffer = [0u8; 131_072];
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        size += count as u64;
    }
    Ok((format!("{:x}", digest.finalize()), size))
}
