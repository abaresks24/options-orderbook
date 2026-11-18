//! Saving and loading the exchange as a JSON file with `serde_json`.

use crate::exchange::Exchange;
use crate::types::AccountId;
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PersistError {
    #[error("cannot access the state file: {0}")]
    Io(#[from] io::Error),
    #[error("the state file is not valid: {0}")]
    Json(#[from] serde_json::Error),
}

/// Everything that must survive a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub exchange: Exchange,
    /// The market maker's account, so a restart reuses it.
    pub market_maker: Option<AccountId>,
}

/// Reads a snapshot. A missing file is not an error: it is a first start.
pub fn load(path: &Path) -> Result<Snapshot, PersistError> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Snapshot::default()),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("optbook-{name}-{}.json", std::process::id()))
    }

    #[test]
    fn missing_file_loads_an_empty_snapshot() {
        let snapshot = load(&temp_path("missing")).unwrap();
        assert_eq!(snapshot, Snapshot::default());
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let path = temp_path("corrupt");
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(matches!(load(&path), Err(PersistError::Json(_))));
        std::fs::remove_file(&path).unwrap();
    }
}
