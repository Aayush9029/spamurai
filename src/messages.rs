//! Drives Messages.app through its own delete dialog. A direct database edit would not reach iCloud,
//! so the app has to do the deletion.

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;

use crate::ax::{self, Element};
use crate::db::{Folder, MessagesDb, Thread};
use crate::text;

const BUNDLE: &str = "com.apple.MobileSMS";
const POLL: Duration = Duration::from_millis(15);
const UI_WAIT: Duration = Duration::from_secs(4);
const DELETE_WAIT: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Options {
    pub report: bool,
    /// Walks the whole path and presses Cancel instead of Delete.
    pub rehearse: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Done {
    Deleted { reported: bool, all_devices: bool },
    Rehearsed { can_report: bool, all_devices: bool },
}

pub struct Messages {
    app: Element,
    used: bool,
}

impl Messages {
    pub fn connect() -> Result<Self> {
        if !ax::trusted(true) {
            bail!(
                "no Accessibility access. Turn on your terminal in System Settings > Privacy & Security > Accessibility"
            );
        }
        if pid().is_none() {
            open_url(&["-b", BUNDLE])?;
        }
        let pid = wait(UI_WAIT * 3, pid).context("Messages did not start")?;
        let app = Element::application(pid);
        if app.elements("AXWindows").is_empty() {
            open_url(&["-b", BUNDLE])?;
        }
        let this = Self { app, used: false };
        wait(UI_WAIT * 2, || this.window()).context("Messages has no conversation window")?;
        if this.sheet().is_some() {
            bail!("Messages is waiting on an open dialog. Close it and try again");
        }
        Ok(this)
    }

    /// Deletes one conversation and waits until the local database confirms it.
    pub fn delete(&mut self, db: &MessagesDb, thread: &Thread, options: Options) -> Result<Done> {
        if thread.group {
            bail!("group conversations have to be deleted in Messages");
        }
        let (count, newest) = db.state(thread.chat_id)?;
        if count == 0 {
            bail!("already deleted");
        }
        if newest != thread.last_rowid() || count != thread.total {
            bail!("the conversation changed after the scan. Scan again");
        }
        let key = text::exact_key(&thread.handle);
        self.open(&thread.handle, &key)?;
        let mut synced = true;
        if db.folder(thread.chat_id)? == Folder::Spam {
            // Messages does not forward a deletion from the Spam list to other devices, whatever its dialog
            // says. The conversation has to leave that list first. Reporting then marks it as spam again.
            synced = self.leave_spam(&key, options.rehearse)?;
            if options.rehearse {
                return Ok(Done::Rehearsed { can_report: synced, all_devices: synced });
            }
            if synced {
                wait(DELETE_WAIT, || db.folder(thread.chat_id).ok().filter(|f| *f != Folder::Spam))
                    .context("Messages did not move the conversation out of Spam")?;
                return self
                    .delete_open(db, thread, &key, options, true, true)
                    .context("moved out of Spam, but not deleted");
            }
        }
        self.delete_open(db, thread, &key, options, false, synced)
    }

    fn delete_open(
        &self,
        db: &MessagesDb,
        thread: &Thread,
        key: &str,
        options: Options,
        moved: bool,
        synced: bool,
    ) -> Result<Done> {
        // The report button can be missing just after a move, so the dialog gets a few chances to offer it.
        for attempt in 0..3 {
            let sheet = self
                .open_sheet(|| self.menu_item("Conversation", "Delete Conversation"))
                .context("the delete dialog did not open")?;
            if attempt < 2 && moved && options.report && button(&sheet, "Delete and Report Spam").is_none() {
                self.cancel(&sheet)?;
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            let result = self.answer(&sheet, key, options, synced);
            if !matches!(result, Ok(Done::Deleted { .. })) {
                self.cancel(&sheet)?;
                return result;
            }
            wait(DELETE_WAIT, || db.state(thread.chat_id).is_ok_and(|s| s.0 == 0).then_some(())).ok_or_else(
                || anyhow!("Messages accepted the deletion, but the conversation is still in the database"),
            )?;
            return result;
        }
        unreachable!()
    }

    /// Opens a conversation by its address and proves by the window title that it is the right one.
    fn open(&mut self, handle: &str, key: &str) -> Result<()> {
        self.used = true;
        open_url(&["-b", BUNDLE, &format!("sms:{}", encode(handle))])?;
        wait(UI_WAIT, || (self.window_title_key()? == key).then_some(()))
            .ok_or_else(|| anyhow!("Messages did not open a conversation under this sender"))
    }

    /// Presses "Not Spam" without sending a "not spam" report. Returns false when there is no such button.
    fn leave_spam(&self, key: &str, rehearse: bool) -> Result<bool> {
        let find = || {
            self.window()?.find(&|e| e.string("AXIdentifier") == "ConversationList", &|e| {
                e.role() == "AXButton" && e.string("AXDescription") == "Not Spam"
            })
        };
        if wait(Duration::from_secs(2), find).is_none() {
            return Ok(false);
        }
        let sheet = self.open_sheet(find).context("the Not Spam dialog did not open")?;
        let confirm = wait(UI_WAIT, || button(&sheet, "Move to Messages"));
        let expected = self.window_title_key().as_deref() == Some(key);
        match confirm {
            Some(confirm) if expected && !rehearse => {
                if !confirm.press() {
                    bail!("Messages did not accept the click");
                }
                wait(UI_WAIT, || self.sheet().is_none().then_some(()))
                    .context("the Not Spam dialog did not close")?;
                Ok(true)
            }
            Some(_) if expected => self.cancel(&sheet).map(|()| true),
            _ => {
                self.cancel(&sheet)?;
                bail!("the Not Spam dialog was not the expected one")
            }
        }
    }

    /// Controls exist a moment before they react, so a press that opens no dialog is repeated.
    fn open_sheet(&self, control: impl Fn() -> Option<Element>) -> Option<Element> {
        (0..5).find_map(|_| {
            control()?.press();
            wait(Duration::from_millis(900), || self.sheet())
        })
    }

    fn cancel(&self, sheet: &Element) -> Result<()> {
        if let Some(cancel) = button(sheet, "Cancel") {
            cancel.press();
        }
        wait(UI_WAIT, || self.sheet().is_none().then_some(())).context("the dialog did not close")
    }

    fn answer(&self, sheet: &Element, key: &str, options: Options, synced: bool) -> Result<Done> {
        let delete =
            wait(UI_WAIT, || button(sheet, "Delete")).context("the delete dialog has no Delete button")?;
        let report = button(sheet, "Delete and Report Spam");
        let all_devices =
            synced && sheet.children().iter().any(|c| c.string("AXValue").contains("all your devices"));
        if self.window_title_key().as_deref() != Some(key) {
            bail!("the selected conversation changed while the dialog was open");
        }
        if options.rehearse {
            return Ok(Done::Rehearsed { can_report: report.is_some(), all_devices });
        }
        let reported = options.report && report.is_some();
        let target = if reported { report.unwrap_or(delete) } else { delete };
        if !target.press() {
            bail!("Messages did not accept the click");
        }
        Ok(Done::Deleted { reported, all_devices })
    }

    fn menu_item(&self, menu: &str, prefix: &str) -> Option<Element> {
        let bar = self.app.element("AXMenuBar")?.children();
        let menu = bar.into_iter().find(|i| i.string("AXTitle") == menu)?;
        let items = menu.children().into_iter().flat_map(|m| m.children());
        items.into_iter().find(|i| i.string("AXTitle").starts_with(prefix))
    }

    fn window(&self) -> Option<Element> {
        self.app.elements("AXWindows").into_iter().find(|w| w.string("AXIdentifier") == "SceneWindow")
    }

    fn window_title_key(&self) -> Option<String> {
        Some(title_key(&self.window()?.string("AXTitle")))
    }

    fn sheet(&self) -> Option<Element> {
        self.window()?.children().into_iter().find(|c| c.role() == "AXSheet")
    }
}

impl Drop for Messages {
    fn drop(&mut self) {
        // Leaves the main list open instead of Spam or Unknown Senders.
        if self.used && self.sheet().is_none() {
            self.menu_item("View", "Messages").inspect(|i| {
                i.press();
            });
        }
    }
}

/// The window title "Maybe Spam: +1 (386) 555-0359" becomes the key of the sender.
fn title_key(title: &str) -> String {
    text::exact_key(title.split_once("Maybe Spam: ").map_or(title, |(_, sender)| sender))
}

fn encode(handle: &str) -> String {
    let plain = |b: &u8| b.is_ascii_alphanumeric() || b"+@._-".contains(b);
    handle.bytes().map(|b| if plain(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

fn button(sheet: &Element, title: &str) -> Option<Element> {
    sheet.children().into_iter().find(|c| c.role() == "AXButton" && c.string("AXTitle") == title)
}

fn wait<T>(limit: Duration, mut check: impl FnMut() -> Option<T>) -> Option<T> {
    let start = Instant::now();
    loop {
        if let Some(value) = check() {
            return Some(value);
        }
        if start.elapsed() > limit {
            return None;
        }
        std::thread::sleep(POLL);
    }
}

fn open_url(args: &[&str]) -> Result<()> {
    let status = Command::new("/usr/bin/open")
        .arg("-g")
        .args(args)
        .stderr(Stdio::null())
        .status()
        .context("cannot open Messages")?;
    if !status.success() {
        bail!("cannot open Messages");
    }
    Ok(())
}

fn pid() -> Option<i32> {
    let mut pids = vec![0i32; 8192];
    let bytes = (pids.len() * size_of::<i32>()) as i32;
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(count.max(0) as usize);
    let mut buffer = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    pids.into_iter().find(|pid| {
        let length = unsafe { libc::proc_pidpath(*pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
        buffer[..length.max(0) as usize].ends_with(b"/Messages.app/Contents/MacOS/Messages")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_resolve_to_the_sender() {
        let key = text::exact_key("+13865550359");
        assert_eq!(title_key("Maybe Spam: +1 (386) 555-0359"), key);
        assert_eq!(title_key("\u{200e}+1 (386) 555‑0359"), key);
        assert_eq!(title_key("27223"), "27223");
        assert_ne!(title_key("Mom & +1 (386) 555-0359"), key);
        assert_eq!(encode("+1386?a=b&c"), "+1386%3Fa%3Db%26c");
    }

    /// Set SPAMURAI_TEST_SENDER to one or more senders, separated by commas.
    #[test]
    #[ignore = "drives Messages, deletes nothing"]
    fn rehearses_a_deletion() {
        use crate::db::Source;
        let senders = std::env::var("SPAMURAI_TEST_SENDER").unwrap();
        let db = MessagesDb::open().unwrap();
        let threads = db.threads(&[Folder::Main, Folder::Unknown, Folder::Spam], Source::Inbox).unwrap();
        let mut app = Messages::connect().unwrap();
        for sender in senders.split(',') {
            let thread = threads.iter().find(|t| t.handle == sender).expect("no such one-way conversation");
            let start = Instant::now();
            let done = app.delete(&db, thread, Options { report: true, rehearse: true });
            println!("{sender} {:?} {done:?} in {:?}", thread.folder, start.elapsed());
            assert!(matches!(done, Ok(Done::Rehearsed { .. })));
            assert_eq!(db.state(thread.chat_id).unwrap().0, thread.total);
        }
    }
}
