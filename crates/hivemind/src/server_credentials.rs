//! First-run credentials for an operator-managed server root.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};

pub const FILE_NAME: &str = "server-credentials.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    pub bootstrap_token: String,
    pub oauth_client_secret: String,
    pub signing_key: String,
}

fn secret() -> Result<String> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|err| anyhow!("generate server credential: {err}"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn read_credentials(file: File) -> Result<Credentials> {
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        bail!(
            "managed credentials require a regular file owned by this user with mode 0600 or 0400"
        );
    }
    if metadata.len() > 8192 {
        bail!("managed credentials file is too large");
    }
    // A serde error can quote invalid values. Keep credentials out of logs.
    serde_json::from_reader(file).map_err(|_| anyhow!("invalid managed credentials JSON"))
}

fn open_credentials(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
}

pub fn load_or_create(root: &Path) -> Result<Credentials> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .with_context(|| format!("create server root {}", root.display()))?;
    let directory = fs::metadata(root)?;
    if directory.uid() != rustix::process::geteuid().as_raw() || directory.mode() & 0o022 != 0 {
        bail!(
            "managed credentials require a server root owned by this user and writable only by its owner: {}",
            root.display()
        );
    }
    let path = root.join(FILE_NAME);
    match open_credentials(&path) {
        Ok(file) => {
            return read_credentials(file).with_context(|| format!("read {}", path.display()));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    }

    let credentials = Credentials {
        bootstrap_token: secret()?,
        oauth_client_secret: secret()?,
        signing_key: secret()?,
    };
    // NamedTempFile is created with mode 0600. Publish only a complete, flushed
    // file, and preserve the first successful initializer on concurrent starts.
    let mut staged = tempfile::NamedTempFile::new_in(root)?;
    serde_json::to_writer_pretty(&mut staged, &credentials)?;
    staged.write_all(b"\n")?;
    staged.as_file().sync_all()?;
    match staged.persist_noclobber(&path) {
        Ok(_) => {
            File::open(root)?.sync_all()?;
            Ok(credentials)
        }
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => {
            read_credentials(open_credentials(&path)?)
        }
        Err(error) => Err(error.error).with_context(|| format!("create {}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::sync::Barrier;

    #[test]
    fn concurrent_starts_share_one_private_durable_identity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("new-server");
        let gate = Barrier::new(8);
        let outputs = std::thread::scope(|threads| {
            (0..8)
                .map(|_| {
                    threads.spawn(|| {
                        gate.wait();
                        let credentials = load_or_create(&root).unwrap();
                        assert_ne!(credentials.signing_key, credentials.bootstrap_token);
                        assert_ne!(credentials.oauth_client_secret, credentials.bootstrap_token);
                        assert_ne!(credentials.oauth_client_secret, credentials.signing_key);
                        serde_json::to_vec(&credentials).unwrap()
                    })
                })
                .collect::<Vec<_>>()
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        let reopened = serde_json::to_vec(&load_or_create(&root).unwrap()).unwrap();
        assert!(outputs.iter().all(|value| value == &reopened));
        assert_eq!(
            root.join(FILE_NAME).metadata().unwrap().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn existing_credentials_are_never_silently_replaced_or_disclosed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(FILE_NAME);
        let other = root.path().join("other");
        fs::write(&other, "preserve existing bytes").unwrap();
        symlink(&other, &path).unwrap();
        assert!(load_or_create(root.path()).is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&other, &path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_or_create(root.path()).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let error = load_or_create(root.path()).err().unwrap();
        assert!(!format!("{error:#}").contains("preserve existing bytes"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "preserve existing bytes"
        );
    }
}
