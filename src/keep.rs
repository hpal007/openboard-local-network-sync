//! Where the shared key is kept: an item of this connector's own in the Keychain (Secret Service on
//! Linux), one for each board. With `OPENBOARD_SECRETS=file`, as for OpenBoard's own secrets, a file
//! only its owner can read.

use std::io::Write;
use std::path::{Path, PathBuf};

use crate::key::SyncKey;

const SERVICE: &str = "OpenBoard Local Network Sync";

pub enum Keep {
    System { board: String },
    File(PathBuf),
}

impl Keep {
    /// `folder` is the connector's own; the file goes beside it, since an update replaces the folder.
    pub fn new(board: &str, folder: &Path) -> Self {
        if cfg!(test) || std::env::var("OPENBOARD_SECRETS").is_ok_and(|place| place == "file") {
            Self::File(folder.with_extension("key"))
        } else {
            Self::System { board: board.into() }
        }
    }

    fn entry(board: &str) -> Result<keyring::Entry, String> {
        keyring::Entry::new(SERVICE, board).map_err(refused)
    }

    pub fn load(&self) -> Result<Option<SyncKey>, String> {
        let text = match self {
            Self::System { board } => match Self::entry(board)?.get_password() {
                Ok(text) => text,
                Err(keyring::Error::NoEntry) => return Ok(None),
                Err(error) => return Err(refused(error)),
            },
            Self::File(path) => match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.to_string()),
            },
        };
        SyncKey::parse(&text).map(Some)
    }

    pub fn save(&self, key: &SyncKey) -> Result<(), String> {
        match self {
            Self::System { board } => Self::entry(board)?.set_password(&key.display()).map_err(refused),
            Self::File(path) => {
                let mut options = std::fs::OpenOptions::new();
                options.write(true).create(true).truncate(true);
                #[cfg(unix)]
                std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
                let mut file = options.open(path).map_err(|e| e.to_string())?;
                file.write_all(key.display().as_bytes()).map_err(|e| e.to_string())
            }
        }
    }

    pub fn clear(&self) -> Result<(), String> {
        match self {
            Self::System { board } => match Self::entry(board)?.delete_credential() {
                Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
                Err(error) => Err(refused(error)),
            },
            Self::File(path) => match std::fs::remove_file(path) {
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
                _ => Ok(()),
            },
        }
    }
}

fn refused(error: keyring::Error) -> String {
    format!("The Keychain refused: {error}")
}
