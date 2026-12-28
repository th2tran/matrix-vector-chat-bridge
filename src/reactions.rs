use std::{path::Path, sync::Mutex};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use tokio::sync::Mutex as AsyncMutex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub target: String,
    pub emoji: String,
    pub output_id: Option<String>,
    pub owned: bool,
}

pub struct Reactions {
    db: Mutex<Connection>,
    pub lock: AsyncMutex<()>,
}

impl Reactions {
    pub fn open(path: &Path) -> Result<Self> {
        Self::from_connection(Connection::open(path)?)
    }

    fn from_connection(db: Connection) -> Result<Self> {
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS reaction_inputs (
                side TEXT NOT NULL, room TEXT NOT NULL, channel TEXT NOT NULL,
                source TEXT NOT NULL, target TEXT NOT NULL, emoji TEXT NOT NULL,
                PRIMARY KEY (side, room, channel, source)
            );
            CREATE TABLE IF NOT EXISTS reaction_removals (
                side TEXT NOT NULL, room TEXT NOT NULL, channel TEXT NOT NULL,
                source TEXT NOT NULL,
                PRIMARY KEY (side, room, channel, source)
            );
            CREATE TABLE IF NOT EXISTS reaction_slots (
                side TEXT NOT NULL, room TEXT NOT NULL, channel TEXT NOT NULL,
                target TEXT NOT NULL, emoji TEXT NOT NULL, output_id TEXT, owned INTEGER NOT NULL,
                PRIMARY KEY (side, room, channel, target, emoji)
            );",
        )
        .context("failed to initialize reaction journal")?;
        Ok(Self {
            db: Mutex::new(db),
            lock: AsyncMutex::new(()),
        })
    }

    pub fn add_input(
        &self,
        side: &str,
        room: &str,
        channel: &str,
        source: &str,
        target: &str,
        emoji: &str,
    ) -> Result<bool> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("reaction journal lock poisoned"))?;
        let removed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM reaction_removals WHERE side=?1 AND room=?2 AND channel=?3 AND source=?4)",
            params![side, room, channel, source], |row| row.get(0),
        )?;
        if removed {
            return Ok(false);
        }
        db.execute(
            "INSERT OR IGNORE INTO reaction_inputs (side, room, channel, source, target, emoji) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![side, room, channel, source, target, emoji],
        )?;
        let existing: (String, String) = db.query_row(
            "SELECT target, emoji FROM reaction_inputs WHERE side=?1 AND room=?2 AND channel=?3 AND source=?4",
            params![side, room, channel, source], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        anyhow::ensure!(
            existing.0 == target && existing.1 == emoji,
            "reaction source has conflicting target or emoji"
        );
        Ok(true)
    }

    pub fn remove_input(
        &self,
        side: &str,
        room: &str,
        channel: &str,
        source: &str,
    ) -> Result<Option<(String, String)>> {
        let mut db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("reaction journal lock poisoned"))?;
        let tx = db.transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO reaction_removals (side, room, channel, source) VALUES (?1, ?2, ?3, ?4)",
            params![side, room, channel, source],
        )?;
        let entry = tx.query_row(
            "SELECT target, emoji FROM reaction_inputs WHERE side=?1 AND room=?2 AND channel=?3 AND source=?4",
            params![side, room, channel, source], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        tx.execute(
            "DELETE FROM reaction_inputs WHERE side=?1 AND room=?2 AND channel=?3 AND source=?4",
            params![side, room, channel, source],
        )?;
        tx.commit()?;
        Ok(entry)
    }

    pub fn count(
        &self,
        side: &str,
        room: &str,
        channel: &str,
        target: &str,
        emoji: &str,
    ) -> Result<u64> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("reaction journal lock poisoned"))?;
        Ok(db.query_row(
            "SELECT COUNT(*) FROM reaction_inputs WHERE side=?1 AND room=?2 AND channel=?3 AND target=?4 AND emoji=?5",
            params![side, room, channel, target, emoji], |row| row.get(0),
        )?)
    }

    pub fn slot(
        &self,
        side: &str,
        room: &str,
        channel: &str,
        target: &str,
        emoji: &str,
    ) -> Result<Option<Slot>> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("reaction journal lock poisoned"))?;
        Ok(db.query_row(
            "SELECT output_id, owned FROM reaction_slots WHERE side=?1 AND room=?2 AND channel=?3 AND target=?4 AND emoji=?5",
            params![side, room, channel, target, emoji],
            |row| Ok(Slot { target: target.into(), emoji: emoji.into(), output_id: row.get(0)?, owned: row.get(1)? }),
        ).optional()?)
    }

    pub fn save_slot(&self, side: &str, room: &str, channel: &str, slot: &Slot) -> Result<()> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("reaction journal lock poisoned"))?;
        db.execute(
            "INSERT INTO reaction_slots (side, room, channel, target, emoji, output_id, owned) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![side, room, channel, slot.target, slot.emoji, slot.output_id, slot.owned],
        )?;
        Ok(())
    }

    pub fn delete_slot(
        &self,
        side: &str,
        room: &str,
        channel: &str,
        target: &str,
        emoji: &str,
    ) -> Result<()> {
        let db = self
            .db
            .lock()
            .map_err(|_| anyhow::anyhow!("reaction journal lock poisoned"))?;
        db.execute(
            "DELETE FROM reaction_slots WHERE side=?1 AND room=?2 AND channel=?3 AND target=?4 AND emoji=?5",
            params![side, room, channel, target, emoji],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregates_sources_and_persists_removal_tombstones() {
        let r = Reactions::from_connection(Connection::open_in_memory().unwrap()).unwrap();
        for id in ["one", "two"] {
            assert!(
                r.add_input("matrix", "room", "channel", id, "target", "👍")
                    .unwrap()
            );
        }
        let slot = Slot {
            target: "target".into(),
            emoji: "👍".into(),
            output_id: Some("$out".into()),
            owned: true,
        };
        r.save_slot("matrix", "room", "channel", &slot).unwrap();
        assert_eq!(
            r.count("matrix", "room", "channel", "target", "👍")
                .unwrap(),
            2
        );
        assert_eq!(
            r.remove_input("matrix", "room", "channel", "one").unwrap(),
            Some(("target".into(), "👍".into()))
        );
        assert_eq!(
            r.count("matrix", "room", "channel", "target", "👍")
                .unwrap(),
            1
        );
        assert!(
            !r.add_input("matrix", "room", "channel", "one", "target", "👍")
                .unwrap()
        );
        assert_eq!(
            r.slot("matrix", "room", "channel", "target", "👍").unwrap(),
            Some(slot)
        );
        assert_eq!(
            r.remove_input("matrix", "room", "channel", "later")
                .unwrap(),
            None
        );
        assert!(
            !r.add_input("matrix", "room", "channel", "later", "target", "👍")
                .unwrap()
        );
    }
}
