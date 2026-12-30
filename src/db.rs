use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::text;

pub const MODEL_MESSAGE_LIMIT: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Folder {
    Main,
    Unknown,
    Spam,
}

impl Folder {
    fn from_raw(raw: i64) -> Self {
        match raw {
            0 => Self::Main,
            1 => Self::Unknown,
            _ => Self::Spam,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Message {
    pub rowid: i64,
    pub unix: i64,
    pub from_me: bool,
    pub text: String,
    pub attachment: bool,
}

#[derive(Clone, Debug)]
pub struct Thread {
    pub chat_id: i64,
    pub handle: String,
    pub service: String,
    pub folder: Folder,
    pub group: bool,
    /// Whether the user ever wrote back, also in messages that were deleted since.
    pub replied: bool,
    pub total: usize,
    /// Oldest first, at most `MODEL_MESSAGE_LIMIT`.
    pub messages: Vec<Message>,
    /// Older context from the other side of Recently Deleted. Never a target for deletion.
    pub earlier: Vec<Message>,
    pub shared_groups: usize,
}

impl Thread {
    /// Whether the conversation has messages beyond the ones that were read.
    pub fn truncated(&self) -> bool {
        self.messages.len() >= MODEL_MESSAGE_LIMIT
    }

    pub fn last_rowid(&self) -> i64 {
        self.messages.iter().map(|m| m.rowid).max().unwrap_or(0)
    }

    pub fn last_unix(&self) -> i64 {
        self.messages.last().map_or(0, |m| m.unix)
    }

    pub fn first_unix(&self) -> i64 {
        self.earlier.iter().chain(&self.messages).map(|m| m.unix).min().unwrap_or(0)
    }

    /// Nothing from this sender is older than a day before the newest message, and the user never replied.
    pub fn first_contact(&self) -> bool {
        !self.replied && !self.truncated() && self.last_unix() - self.first_unix() < 86_400
    }

    pub fn has_code(&self) -> bool {
        self.messages.iter().any(|m| !m.from_me && text::has_one_time_code(&m.text))
    }

    pub fn only_codes(&self) -> bool {
        self.messages.iter().filter(|m| !m.from_me).all(|m| text::has_one_time_code(&m.text))
    }

    pub fn preview(&self) -> String {
        let latest =
            self.messages.iter().rev().find(|m| !m.from_me && !m.text.is_empty()).or(self.messages.last());
        text::one_line(latest.map_or("", |m| m.text.as_str()))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Inbox,
    RecentlyDeleted,
}

pub struct MessagesDb {
    conn: Connection,
}

impl MessagesDb {
    pub fn path() -> PathBuf {
        home().join("Library/Messages/chat.db")
    }

    pub fn open() -> Result<Self> {
        let path = Self::path();
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .and_then(|conn| {
            conn.busy_timeout(std::time::Duration::from_secs(3))?;
            conn.query_row("SELECT count(*) FROM chat", [], |_| Ok(()))?;
            Ok(conn)
        })
        .with_context(|| {
            format!(
                "cannot read {}. Give your terminal Full Disk Access in System Settings > Privacy & Security",
                path.display()
            )
        })?;
        Ok(Self { conn })
    }

    /// Conversations in `folders` that have at least one message in `source`.
    /// In the main list, only one-to-one conversations without a reply qualify.
    pub fn threads(&self, folders: &[Folder], source: Source) -> Result<Vec<Thread>> {
        let (join, other) = match source {
            Source::Inbox => ("chat_message_join", "chat_recoverable_message_join"),
            Source::RecentlyDeleted => ("chat_recoverable_message_join", "chat_message_join"),
        };
        let shared_groups = self.shared_groups()?;
        let mut chats = self.conn.prepare(&format!(
            "SELECT c.ROWID, c.chat_identifier, coalesce(c.service_name, ''), c.is_filtered, c.style = 43,
                    (SELECT count(*) FROM {join} j WHERE j.chat_id = c.ROWID),
                    EXISTS (SELECT 1 FROM {join} j JOIN message m ON m.ROWID = j.message_id
                            WHERE j.chat_id = c.ROWID AND m.is_from_me = 1 AND m.item_type = 0)
                    OR EXISTS (SELECT 1 FROM {other} j JOIN message m ON m.ROWID = j.message_id
                               WHERE j.chat_id = c.ROWID AND m.is_from_me = 1 AND m.item_type = 0)
             FROM chat c
             WHERE EXISTS (SELECT 1 FROM {join} j WHERE j.chat_id = c.ROWID)"
        ))?;
        let messages_in = |join: &str| {
            self.conn.prepare(&format!(
                "SELECT m.ROWID, m.date, m.is_from_me, m.text, m.attributedBody, m.cache_has_attachments
                 FROM {join} j JOIN message m ON m.ROWID = j.message_id
                 WHERE j.chat_id = ?1 AND m.item_type = 0 AND coalesce(m.associated_message_type, 0) = 0
                 ORDER BY m.date DESC LIMIT {MODEL_MESSAGE_LIMIT}"
            ))
        };
        let (mut messages, mut earlier) = (messages_in(join)?, messages_in(other)?);

        let mut found = Vec::new();
        let mut rows = chats.query([])?;
        while let Some(row) = rows.next()? {
            let folder = Folder::from_raw(row.get(3)?);
            let (group, replied): (bool, bool) = (row.get(4)?, row.get(6)?);
            if !folders.contains(&folder) || (folder == Folder::Main && (group || replied)) {
                continue;
            }
            let chat_id: i64 = row.get(0)?;
            let list = read_messages(&mut messages, chat_id)?;
            if !list.iter().any(|m| !m.from_me && (m.attachment || !m.text.is_empty())) {
                continue;
            }
            let handle: String = row.get(1)?;
            found.push(Thread {
                chat_id,
                shared_groups: shared_groups.get(&handle).copied().unwrap_or(0),
                handle,
                service: row.get(2)?,
                folder,
                group,
                replied,
                total: row.get::<_, i64>(5)? as usize,
                messages: list,
                earlier: read_messages(&mut earlier, chat_id)?,
            });
        }
        found.sort_by_key(|t| std::cmp::Reverse(t.last_unix()));
        Ok(found)
    }

    fn shared_groups(&self) -> Result<HashMap<String, usize>> {
        let mut stmt = self.conn.prepare(
            "SELECT h.id, count(DISTINCT c.ROWID) FROM chat c
             JOIN chat_handle_join j ON j.chat_id = c.ROWID JOIN handle h ON h.ROWID = j.handle_id
             WHERE c.style = 43 AND c.is_filtered = 0 GROUP BY h.id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as usize)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Message count and newest visible message, to detect changes since a scan.
    pub fn state(&self, chat_id: i64) -> Result<(usize, i64)> {
        Ok(self.conn.query_row(
            "SELECT count(*), coalesce(max(CASE WHEN m.item_type = 0
                                                 AND coalesce(m.associated_message_type, 0) = 0
                                            THEN m.ROWID END), 0)
             FROM chat_message_join j JOIN message m ON m.ROWID = j.message_id WHERE j.chat_id = ?1",
            [chat_id],
            |r| Ok((r.get::<_, i64>(0)? as usize, r.get(1)?)),
        )?)
    }

    /// The list that shows the conversation now.
    pub fn folder(&self, chat_id: i64) -> Result<Folder> {
        let raw =
            self.conn.query_row("SELECT is_filtered FROM chat WHERE ROWID = ?1", [chat_id], |r| r.get(0))?;
        Ok(Folder::from_raw(raw))
    }

    /// The user's own numbers and addresses, taken from the lines that received messages.
    pub fn own_addresses(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT destination_caller_id FROM message
             WHERE destination_caller_id IS NOT NULL AND destination_caller_id != ''",
        )?;
        let all = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .map(|r| r.map(|a| a.trim_start_matches("mailto:").to_owned()))
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok(all)
    }
}

/// Phone numbers and email addresses from every local Contacts source.
#[derive(Default)]
pub struct Contacts(HashSet<String>);

impl Contacts {
    pub fn load() -> Result<Self> {
        let root = home().join("Library/Application Support/AddressBook");
        let mut files = vec![root.join("AddressBook-v22.abcddb")];
        if let Ok(entries) = std::fs::read_dir(root.join("Sources")) {
            files.extend(entries.flatten().map(|e| e.path().join("AddressBook-v22.abcddb")));
        }
        let mut keys = HashSet::new();
        for file in files.into_iter().filter(|f| f.exists()) {
            let conn = Connection::open_with_flags(&file, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .with_context(|| format!("cannot read contacts at {}", file.display()))?;
            for sql in [
                "SELECT ZFULLNUMBER FROM ZABCDPHONENUMBER WHERE ZFULLNUMBER IS NOT NULL",
                "SELECT ZADDRESS FROM ZABCDEMAILADDRESS WHERE ZADDRESS IS NOT NULL",
            ] {
                let mut stmt = conn.prepare(sql)?;
                for value in stmt.query_map([], |r| r.get::<_, String>(0))? {
                    keys.insert(text::address_key(&value?));
                }
            }
        }
        Ok(Self(keys))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn contains(&self, handle: &str) -> bool {
        self.0.contains(&text::address_key(handle))
    }
}

/// Calls that the person made to a number, and calls from it that they answered.
#[derive(Default)]
pub struct Calls(HashMap<String, (u32, u32)>);

impl Calls {
    /// Call history is extra context, so a Mac without it gives an empty list.
    pub fn load() -> Self {
        Self::read().unwrap_or_default()
    }

    fn read() -> Result<Self> {
        let path = home().join("Library/Application Support/CallHistoryDB/CallHistory.storedata");
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let mut stmt = conn.prepare(
            "SELECT ZADDRESS, ZORIGINATED = 1, ZORIGINATED = 0 AND ZANSWERED = 1
             FROM ZCALLRECORD WHERE typeof(ZADDRESS) = 'text'",
        )?;
        let mut calls: HashMap<String, (u32, u32)> = HashMap::new();
        for row in
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, bool>(2)?)))?
        {
            let (address, made, answered) = row?;
            let entry = calls.entry(text::address_key(&address)).or_default();
            entry.0 += u32::from(made);
            entry.1 += u32::from(answered);
        }
        Ok(Self(calls))
    }

    pub fn with(&self, handle: &str) -> (u32, u32) {
        self.0.get(&text::address_key(handle)).copied().unwrap_or_default()
    }
}

/// Whether Messages screens unknown senders, and whether it filters spam.
pub fn filtering() -> (bool, bool) {
    let read = |key: &str| {
        std::process::Command::new("/usr/bin/defaults")
            .args(["read", "com.apple.MobileSMS", key])
            .output()
            .is_ok_and(|o| o.stdout.trim_ascii() == b"1")
    };
    (read("FilterMessageRequests"), read("EnableJunkFiltering"))
}

pub fn count_by_folder(threads: &[Thread]) -> HashMap<Folder, usize> {
    threads.iter().fold(HashMap::new(), |mut map, t| {
        *map.entry(t.folder).or_default() += 1;
        map
    })
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Oldest first.
fn read_messages(stmt: &mut rusqlite::Statement, chat_id: i64) -> rusqlite::Result<Vec<Message>> {
    let mut list = stmt
        .query_map([chat_id], |m| {
            let plain: Option<String> = m.get(3)?;
            let body: Option<Vec<u8>> = m.get(4)?;
            let raw = plain
                .filter(|t| !t.is_empty())
                .or_else(|| body.as_deref().and_then(text::from_attributed_body))
                .unwrap_or_default();
            Ok(Message {
                rowid: m.get(0)?,
                unix: apple_to_unix(m.get::<_, Option<i64>>(1)?.unwrap_or(0)),
                from_me: m.get(2)?,
                text: raw.replace('\u{fffc}', "").trim().to_owned(),
                attachment: m.get::<_, Option<bool>>(5)?.unwrap_or(false),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    list.reverse();
    Ok(list)
}

fn apple_to_unix(date: i64) -> i64 {
    let seconds = if date > 100_000_000_000 { date / 1_000_000_000 } else { date };
    seconds + 978_307_200
}
