use std::path::PathBuf;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::classify::Verdict;
use crate::db::home;
use crate::links::Registration;
use crate::text;

/// Local memory: cached verdicts, senders to keep, and the deletion log. It never stores message text.
pub struct State {
    conn: Connection,
}

#[derive(Serialize)]
pub struct LogEntry {
    pub when: String,
    pub handle: String,
    pub category: String,
    pub spam_probability: u8,
    pub reported: bool,
}

impl State {
    pub fn path() -> PathBuf {
        home().join("Library/Application Support/spamurai/state.db")
    }

    pub fn open() -> Result<Self> {
        let path = Self::path();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
        }
        let conn = Connection::open(&path).with_context(|| format!("cannot open {}", path.display()))?;
        Self::with(conn)
    }

    fn with(conn: Connection) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(3))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS verdict (key TEXT PRIMARY KEY, json TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS domain (name TEXT PRIMARY KEY, registered INTEGER, missing INTEGER NOT NULL,
                                                checked INTEGER NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS keep (key TEXT PRIMARY KEY, handle TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS deleted (at INTEGER NOT NULL, handle TEXT NOT NULL, category TEXT NOT NULL,
                                                 probability INTEGER NOT NULL, reported INTEGER NOT NULL);",
        )?;
        Ok(Self { conn })
    }

    pub fn cached(&self, key: &str) -> Option<Verdict> {
        let json: String = self
            .conn
            .prepare_cached("SELECT json FROM verdict WHERE key = ?1")
            .ok()?
            .query_row([key], |r| r.get(0))
            .ok()?;
        serde_json::from_str(&json).ok()
    }

    pub fn cache(&self, key: &str, verdict: &Verdict) {
        if let Ok(json) = serde_json::to_string(verdict) {
            let _ = self.conn.execute("INSERT OR REPLACE INTO verdict VALUES (?1, ?2)", params![key, json]);
        }
    }

    pub fn domain(&self, name: &str) -> Option<Registration> {
        // A registration date never changes. Other answers are asked again after a day.
        self.conn
            .prepare_cached(
                "SELECT registered, missing FROM domain
                 WHERE name = ?1 AND (registered IS NOT NULL OR checked > unixepoch() - 86400)",
            )
            .ok()?
            .query_row([name], |r| {
                Ok(match (r.get::<_, Option<i64>>(0)?, r.get(1)?) {
                    (Some(at), _) => Registration::Since(at),
                    (None, true) => Registration::Missing,
                    (None, false) => Registration::Unknown,
                })
            })
            .ok()
    }

    pub fn save_domain(&self, name: &str, registration: Registration) {
        let at = match registration {
            Registration::Since(at) => Some(at),
            _ => None,
        };
        let _ = self.conn.execute(
            "INSERT OR REPLACE INTO domain VALUES (?1, ?2, ?3, unixepoch())",
            params![name, at, registration == Registration::Missing],
        );
    }

    pub fn keep(&self, handle: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO keep VALUES (?1, ?2)",
            params![text::exact_key(handle), handle],
        )?;
        Ok(())
    }

    pub fn unkeep(&self, handle: &str) -> Result<bool> {
        Ok(self.conn.execute("DELETE FROM keep WHERE key = ?1", [text::exact_key(handle)])? > 0)
    }

    pub fn is_kept(&self, handle: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT 1 FROM keep WHERE key = ?1", [text::exact_key(handle)], |_| Ok(()))
            .optional()?
            .is_some())
    }

    pub fn kept(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare("SELECT handle FROM keep ORDER BY handle")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn log(&self, handle: &str, verdict: Option<&Verdict>, reported: bool) -> Result<()> {
        self.conn.execute(
            "INSERT INTO deleted VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                jiff::Timestamp::now().as_second(),
                handle,
                verdict.map_or("unclassified", |v| v.category.as_str()),
                verdict.map_or(0, |v| v.spam_probability),
                reported
            ],
        )?;
        Ok(())
    }

    /// Whether this sender was deleted and reported before.
    pub fn reported(&self, handle: &str) -> bool {
        self.conn
            .query_row("SELECT 1 FROM deleted WHERE handle = ?1 AND reported = 1 LIMIT 1", [handle], |_| {
                Ok(())
            })
            .is_ok()
    }

    pub fn history(&self, limit: usize) -> Result<Vec<LogEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT at, handle, category, probability, reported FROM deleted ORDER BY at DESC, rowid DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok(LogEntry {
                when: text::when(r.get(0)?),
                handle: r.get(1)?,
                category: r.get(2)?,
                spam_probability: r.get(3)?,
                reported: r.get(4)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_list_matches_any_formatting() {
        let state = State::with(Connection::open_in_memory().unwrap()).unwrap();
        state.keep("+13865550359").unwrap();
        assert!(state.is_kept("+1 (386) 555-0359").unwrap());
        assert!(!state.is_kept("+443865550359").unwrap());
        assert!(state.unkeep("3865550359").unwrap());
        assert!(state.kept().unwrap().is_empty());
    }
}
