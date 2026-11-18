//! Saving and loading the exchange as a JSON file with `serde_json`.

use crate::engine::{EngineError, EngineHandle};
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
    #[error(transparent)]
    Engine(#[from] EngineError),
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

/// Writes the current state to `path`.
///
/// The engine hands back a copy of the exchange taken between two commands,
/// so the snapshot is always consistent. Encoding it to JSON and writing it
/// to disk happen here, in the calling task, and never delay matching. The
/// file is written under a temporary name and then renamed, so a crash in
/// the middle of a write cannot leave a truncated snapshot behind.
pub async fn save(
    engine: &EngineHandle,
    market_maker: Option<AccountId>,
    path: &Path,
) -> Result<(), PersistError> {
    let snapshot = Snapshot {
        exchange: engine.snapshot().await?,
        market_maker,
    };
    let json = serde_json::to_vec_pretty(&snapshot)?;
    let temporary = path.with_extension("tmp");
    tokio::fs::write(&temporary, json).await?;
    tokio::fs::rename(&temporary, path).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine;
    use crate::types::{Cash, Quantity};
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

    #[tokio::test]
    async fn saved_state_loads_back_identical() {
        let mut exchange = Exchange::new();
        let maker = exchange
            .open_account(Cash::from_cents(5_000), Quantity::new(3))
            .unwrap();
        let expected = Snapshot {
            exchange: exchange.clone(),
            market_maker: Some(maker),
        };

        let (handle, _thread) = engine::spawn(exchange);
        let path = temp_path("roundtrip");
        save(&handle, Some(maker), &path).await.unwrap();
        assert_eq!(load(&path).unwrap(), expected);
        std::fs::remove_file(&path).unwrap();
    }
}
