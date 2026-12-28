use std::{fs, io::ErrorKind, path::Path, sync::Mutex};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug, PartialEq, Eq)]
pub enum EventOrigin {
    Forward,
    Bridge,
    Uncertain,
}

pub struct BridgeOrigins {
    db: Mutex<Connection>,
    pub send_lock: AsyncMutex<()>,
}

impl BridgeOrigins {
    pub fn open(path: &Path) -> Result<Self> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(path) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("failed to create origin journal {}", path.display())
                });
            }
        }
        let db = Connection::open(path)
            .with_context(|| format!("failed to open origin journal {}", path.display()))?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS matrix_sends (
                transaction_id TEXT PRIMARY KEY NOT NULL,
                room_id TEXT NOT NULL,
                event_id TEXT
            );
            CREATE INDEX IF NOT EXISTS matrix_sends_by_room_event
                ON matrix_sends (room_id, event_id);",
        )
        .context("failed to initialize Matrix origin journal")?;
        Ok(Self {
            db: Mutex::new(db),
            send_lock: AsyncMutex::new(()),
        })
    }

    pub fn record_pending(&self, room_id: &str, transaction_id: &str) -> Result<()> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        db.execute(
            "INSERT INTO matrix_sends (transaction_id, room_id) VALUES (?1, ?2)",
            params![transaction_id, room_id],
        )
        .context("failed to record Matrix send transaction")?;
        Ok(())
    }

    pub fn record_event(
        &self,
        room_id: &str,
        transaction_id: &str,
        event_id: &str,
    ) -> Result<bool> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        let existing: Option<Option<String>> = db
            .query_row(
                "SELECT event_id FROM matrix_sends WHERE transaction_id = ?1 AND room_id = ?2",
                params![transaction_id, room_id],
                |row| row.get(0),
            )
            .optional()
            .context("failed to find Matrix send transaction")?;
        match existing {
            None => Ok(false),
            Some(Some(existing)) if existing != event_id => {
                bail!("Matrix send transaction resolved to conflicting event IDs")
            }
            Some(_) => {
                db.execute(
                    "UPDATE matrix_sends SET event_id = ?1 WHERE transaction_id = ?2 AND room_id = ?3",
                    params![event_id, transaction_id, room_id],
                )
                .context("failed to record Matrix event ID")?;
                Ok(true)
            }
        }
    }

    pub async fn classify(
        &self,
        own_sender: bool,
        room_id: &str,
        transaction_id: Option<&str>,
        event_id: &str,
    ) -> Result<EventOrigin> {
        if !own_sender {
            return Ok(EventOrigin::Forward);
        }
        if let Some(transaction_id) = transaction_id {
            if self.record_event(room_id, transaction_id, event_id)? {
                return Ok(EventOrigin::Bridge);
            }
        }

        // Wait for an in-flight send response before deciding based on event IDs.
        let _send_guard = self.send_lock.lock().await;
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        let is_bridge: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM matrix_sends WHERE room_id = ?1 AND event_id = ?2)",
                params![room_id, event_id],
                |row| row.get(0),
            )
            .context("failed to check Matrix event origin")?;
        if is_bridge {
            return Ok(EventOrigin::Bridge);
        }
        let unresolved: bool = db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM matrix_sends WHERE room_id = ?1 AND event_id IS NULL)",
                [room_id],
                |row| row.get(0),
            )
            .context("failed to check unresolved Matrix sends")?;
        Ok(if unresolved {
            EventOrigin::Uncertain
        } else {
            EventOrigin::Forward
        })
    }
}
