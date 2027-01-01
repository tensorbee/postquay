//! Owner-only server identity for signing durable action decisions.

use super::error::AuthError;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature::{Ed25519KeyPair, KeyPair},
};
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    path::Path,
};
use zeroize::Zeroizing;

const KEY_FILE: &str = "action-signing.seed";

pub(super) fn sign(directory: &Path, payload: &[u8]) -> Result<(String, String), AuthError> {
    let key = load(directory).map_err(|_| AuthError::Internal)?;
    Ok((
        URL_SAFE_NO_PAD.encode(key.sign(payload)),
        URL_SAFE_NO_PAD.encode(key.public_key().as_ref()),
    ))
}

fn load(directory: &Path) -> std::io::Result<Ed25519KeyPair> {
    let path = directory.join(KEY_FILE);
    match read(&path) {
        Ok(seed) => return key(&seed),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let mut seed = Zeroizing::new([0; 32]);
    SystemRandom::new()
        .fill(seed.as_mut())
        .map_err(|_| std::io::Error::other("signer entropy"))?;
    let temporary = directory.join(format!(".action-signing-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    let installed = (|| {
        file.write_all(seed.as_ref())?;
        file.sync_all()?;
        match fs::hard_link(&temporary, &path) {
            Ok(()) => {
                #[cfg(unix)]
                File::open(directory)?.sync_all()?;
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error),
        }
    })();
    let _ = fs::remove_file(temporary);
    installed?;
    let installed_seed = read(&path)?;
    key(&installed_seed)
}

fn read(path: &Path) -> std::io::Result<Zeroizing<[u8; 32]>> {
    crate::ipc::refuse_reparse(path, "action signing key")
        .map_err(|_| std::io::Error::from(ErrorKind::PermissionDenied))?;
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != 32 {
        return Err(ErrorKind::InvalidData.into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o077 != 0 {
            return Err(ErrorKind::PermissionDenied.into());
        }
    }
    let mut seed = Zeroizing::new([0; 32]);
    file.read_exact(seed.as_mut())?;
    Ok(seed)
}

fn key(seed: &[u8; 32]) -> std::io::Result<Ed25519KeyPair> {
    Ed25519KeyPair::from_seed_unchecked(seed).map_err(|_| ErrorKind::InvalidData.into())
}
