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
                ON matrix_sends (room_id, event_id);
            CREATE TABLE IF NOT EXISTS message_links (
                room_id TEXT NOT NULL,
                channel_id TEXT NOT NULL,
                matrix_event_id TEXT NOT NULL,
                vector_event_id TEXT NOT NULL,
                PRIMARY KEY (room_id, channel_id, matrix_event_id),
                UNIQUE (room_id, channel_id, vector_event_id)
            );
            CREATE TABLE IF NOT EXISTS vector_attachment_parts (
                room_id TEXT NOT NULL,
                channel_id TEXT NOT NULL,
                vector_event_id TEXT NOT NULL,
                part INTEGER NOT NULL,
                matrix_event_id TEXT NOT NULL,
                PRIMARY KEY (room_id, channel_id, vector_event_id, part),
                UNIQUE (room_id, channel_id, matrix_event_id)
            );
            CREATE TABLE IF NOT EXISTS matrix_edit_events (
                room_id TEXT NOT NULL,
                event_id TEXT NOT NULL,
                PRIMARY KEY (room_id, event_id)
            );
            CREATE TABLE IF NOT EXISTS vector_edit_events (
                channel_id TEXT NOT NULL,
                vector_event_id TEXT NOT NULL,
                edited_at INTEGER NOT NULL,
                PRIMARY KEY (channel_id, vector_event_id, edited_at)
            );",
        )
        .context("failed to initialize Matrix origin journal")?;
        Ok(Self {
            db: Mutex::new(db),
            send_lock: AsyncMutex::new(()),
        })
    }

    pub fn record_link(
        &self,
        room_id: &str,
        channel_id: &str,
        matrix_event_id: &str,
        vector_event_id: &str,
    ) -> Result<()> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        Self::insert_link(&db, room_id, channel_id, matrix_event_id, vector_event_id)
    }

    fn insert_link(
        db: &Connection,
        room_id: &str,
        channel_id: &str,
        matrix_event_id: &str,
        vector_event_id: &str,
    ) -> Result<()> {
        db.execute(
            "INSERT INTO message_links (room_id, channel_id, matrix_event_id, vector_event_id)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (room_id, channel_id, matrix_event_id) DO NOTHING",
            params![room_id, channel_id, matrix_event_id, vector_event_id],
        )
        .context("failed to record bridged message IDs")?;
        let recorded: String = db.query_row(
            "SELECT vector_event_id FROM message_links
             WHERE room_id = ?1 AND channel_id = ?2 AND matrix_event_id = ?3",
            params![room_id, channel_id, matrix_event_id],
            |row| row.get(0),
        )?;
        if recorded != vector_event_id {
            bail!("Matrix message mapped to conflicting Vector event IDs");
        }
        Ok(())
    }

    pub fn record_matrix_send(
        &self,
        room_id: &str,
        channel_id: &str,
        transaction_id: &str,
        matrix_event_id: &str,
        vector_event_id: &str,
    ) -> Result<()> {
        self.record_matrix_part(
            room_id,
            channel_id,
            transaction_id,
            matrix_event_id,
            vector_event_id,
            0,
        )
    }

    pub fn record_matrix_part(
        &self,
        room_id: &str,
        channel_id: &str,
        transaction_id: &str,
        matrix_event_id: &str,
        vector_event_id: &str,
        part: usize,
    ) -> Result<()> {
        let mut db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        let transaction = db
            .transaction()
            .context("failed to start message journal transaction")?;
        if !Self::update_event(&transaction, room_id, transaction_id, matrix_event_id)? {
            bail!("Matrix send transaction disappeared from origin journal");
        }
        if part == 0 {
            Self::insert_link(
                &transaction,
                room_id,
                channel_id,
                matrix_event_id,
                vector_event_id,
            )?;
        } else {
            transaction.execute(
                "INSERT INTO vector_attachment_parts (room_id, channel_id, vector_event_id, part, matrix_event_id) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![room_id, channel_id, vector_event_id, part, matrix_event_id],
            ).context("failed to record Vector attachment part")?;
        }
        transaction
            .commit()
            .context("failed to commit bridged message IDs")?;
        Ok(())
    }

    pub fn linked_matrix(&self, room: &str, channel: &str, vector: &str) -> Result<Option<String>> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        db.query_row(
            "SELECT matrix_event_id FROM (
                SELECT matrix_event_id, 0 AS priority FROM message_links WHERE room_id = ?1 AND channel_id = ?2 AND vector_event_id = ?3
                UNION ALL SELECT matrix_event_id, part AS priority FROM vector_attachment_parts WHERE room_id = ?1 AND channel_id = ?2 AND vector_event_id = ?3
             ) ORDER BY priority LIMIT 1",
            params![room, channel, vector],
            |row| row.get(0),
        ).optional().context("failed to find linked Matrix message")
    }

    pub fn linked_matrix_events(
        &self,
        room: &str,
        channel: &str,
        vector: &str,
    ) -> Result<Vec<String>> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        let mut statement = db.prepare(
            "SELECT matrix_event_id FROM (
                SELECT matrix_event_id, 0 AS priority FROM message_links
                    WHERE room_id = ?1 AND channel_id = ?2 AND vector_event_id = ?3
                UNION ALL
                SELECT matrix_event_id, part AS priority FROM vector_attachment_parts
                    WHERE room_id = ?1 AND channel_id = ?2 AND vector_event_id = ?3
             ) ORDER BY priority",
        )?;
        let rows = statement.query_map(params![room, channel, vector], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("failed to find linked Matrix message events")
    }

    pub fn linked_vector(&self, room: &str, channel: &str, matrix: &str) -> Result<Option<String>> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        db.query_row(
            "SELECT vector_event_id FROM message_links WHERE room_id = ?1 AND channel_id = ?2 AND matrix_event_id = ?3
             UNION ALL SELECT vector_event_id FROM vector_attachment_parts WHERE room_id = ?1 AND channel_id = ?2 AND matrix_event_id = ?3 LIMIT 1",
            params![room, channel, matrix],
            |row| row.get(0),
        ).optional().context("failed to find linked Vector message")
    }

    pub fn linked_part(
        &self,
        room: &str,
        channel: &str,
        vector: &str,
        part: usize,
    ) -> Result<Option<String>> {
        if part == 0 {
            let db = self
                .db
                .lock()
                .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
            return db.query_row(
                "SELECT matrix_event_id FROM message_links WHERE room_id = ?1 AND channel_id = ?2 AND vector_event_id = ?3",
                params![room, channel, vector], |row| row.get(0),
            ).optional().context("failed to find Vector message");
        }
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        db.query_row(
            "SELECT matrix_event_id FROM vector_attachment_parts WHERE room_id = ?1 AND channel_id = ?2 AND vector_event_id = ?3 AND part = ?4",
            params![room, channel, vector, part], |row| row.get(0),
        ).optional().context("failed to find Vector attachment part")
    }

    pub fn record_matrix_edit(&self, room_id: &str, event_id: &str) -> Result<bool> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        let inserted = db.execute(
            "INSERT OR IGNORE INTO matrix_edit_events (room_id, event_id) VALUES (?1, ?2)",
            params![room_id, event_id],
        )?;
        Ok(inserted != 0)
    }

    pub fn record_vector_edit(
        &self,
        channel_id: &str,
        vector_event_id: &str,
        edited_at: u64,
    ) -> Result<bool> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("Matrix origin journal lock poisoned"))?;
        let edited_at = i64::try_from(edited_at)
            .map_err(|_| anyhow::anyhow!("Vector edit timestamp is outside SQLite range"))?;
        let inserted = db.execute(
            "INSERT OR IGNORE INTO vector_edit_events (channel_id, vector_event_id, edited_at) VALUES (?1, ?2, ?3)",
            params![channel_id, vector_event_id, edited_at],
        )?;
        Ok(inserted != 0)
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
        Self::update_event(&db, room_id, transaction_id, event_id)
    }

    fn update_event(
        db: &Connection,
        room_id: &str,
        transaction_id: &str,
        event_id: &str,
    ) -> Result<bool> {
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
