use std::{
    fs::{self, DirBuilder, File},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};

use rustix::{
    fs::{Mode, OFlags, open},
    process::geteuid,
};
use tempfile::Builder;
use tokio::task::spawn_blocking;
use zeroize::Zeroizing;

use super::StoreError;

const ENCODED_KEY_LEN: usize = 44;
const SLOT_PREFIX: &str = "key-";

pub(super) async fn prepare_directories(
    key_dir: PathBuf,
    backup_dir: PathBuf,
) -> Result<(PathBuf, PathBuf), StoreError> {
    spawn_blocking(move || {
        let key_dir = private_directory(&key_dir)?;
        let backup_dir = private_directory(&backup_dir)?;
        if key_dir.starts_with(&backup_dir) || backup_dir.starts_with(&key_dir) {
            return Err(StoreError::InvalidDirectory);
        }
        Ok((key_dir, backup_dir))
    })
    .await?
}

fn private_directory(path: &Path) -> Result<PathBuf, StoreError> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            sync_directory(parent)?;
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir()
        || metadata.uid() != geteuid().as_raw()
        || metadata.mode() & 0o777 != 0o700
    {
        return Err(StoreError::InvalidDirectory);
    }
    Ok(path.canonicalize()?)
}

pub(crate) fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

pub(crate) async fn prune_files(
    directory: PathBuf,
    staging_prefix: Option<&'static str>,
    obsolete: impl Fn(&str) -> bool + Send + 'static,
) -> Result<(), StoreError> {
    spawn_blocking(move || {
        let mut changed = false;
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if staging_prefix.is_some_and(|prefix| name.starts_with(prefix)) {
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else {
                    fs::remove_file(entry.path())?;
                }
                changed = true;
            } else if obsolete(name) {
                fs::remove_file(entry.path())?;
                changed = true;
            }
        }
        if changed {
            sync_directory(&directory)?;
        }
        Ok(())
    })
    .await?
}

pub(super) async fn write_slot(
    directory: PathBuf,
    key: Zeroizing<String>,
) -> Result<String, StoreError> {
    spawn_blocking(move || {
        let mut file = Builder::new().prefix(SLOT_PREFIX).tempfile_in(&directory)?;
        file.as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(key.as_bytes())?;
        file.as_file().sync_all()?;
        let slot = file
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(StoreError::InvalidDirectory)?
            .to_owned();
        sync_directory(&directory)?;
        file.keep().map_err(|error| error.error)?;
        Ok(slot)
    })
    .await?
}

pub(super) async fn read_slot(
    directory: &Path,
    slot: &str,
) -> Result<Zeroizing<String>, StoreError> {
    if !is_key_slot(slot) {
        return Err(StoreError::Authentication);
    }
    let path = directory.join(slot);
    spawn_blocking(move || {
        let descriptor = open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(io::Error::from)?;
        let mut file = File::from(descriptor);
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.uid() != geteuid().as_raw()
            || metadata.mode() & 0o777 != 0o600
            || metadata.len() != ENCODED_KEY_LEN as u64
        {
            return Err(StoreError::Authentication);
        }
        let mut bytes = Zeroizing::new([0; ENCODED_KEY_LEN]);
        file.read_exact(&mut *bytes)?;
        let key = std::str::from_utf8(bytes.as_ref()).map_err(|_| StoreError::Authentication)?;
        Ok(Zeroizing::new(key.to_owned()))
    })
    .await?
}

pub(super) fn is_key_slot(slot: &str) -> bool {
    slot.strip_prefix(SLOT_PREFIX).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
    })
}
