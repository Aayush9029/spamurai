use anyhow::Result;
use serde::Serialize;

use crate::classify::Verdict;
use crate::db::{Contacts, Folder, MessagesDb, Source, Thread, filtering};
use crate::state::State;

pub const SAFE_MAX: u8 = 20;
pub const DEFAULT_THRESHOLD: u8 = 95;
const CLUTTER_CONFIDENCE: u8 = 90;
const CODE_LIFETIME: i64 = 3600;
const DELIVERY_GRACE: i64 = 86_400;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Unknown senders and spam when Messages filters them, otherwise everything
    Auto,
    /// Only the Spam list
    Spam,
    /// Only the Unknown Senders list
    Unknown,
    /// Every list. In the main list, only senders you never answered
    All,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    /// Scams and lures. The only group that is reported to Apple
    Spam,
    /// Promotions and rating requests from real businesses
    Marketing,
    /// One-time codes older than an hour
    Codes,
    /// Orders that arrived more than a day ago
    Delivered,
    #[value(skip)]
    Review,
    #[value(skip)]
    Keep,
}

impl Group {
    pub const ALL: [Self; 6] =
        [Self::Spam, Self::Marketing, Self::Codes, Self::Delivered, Self::Review, Self::Keep];

    pub fn label(self) -> &'static str {
        match self {
            Self::Spam => "spam",
            Self::Marketing => "marketing",
            Self::Codes => "codes",
            Self::Delivered => "delivered",
            Self::Review => "review",
            Self::Keep => "keep",
        }
    }

    pub fn is_deleted(self) -> bool {
        !matches!(self, Self::Review | Self::Keep)
    }
}

/// Only likely spam is reported. A real shop or a login service must not be.
pub fn should_report(group: Group, verdict: Option<&Verdict>) -> bool {
    group == Group::Spam || (group == Group::Review && verdict.is_some_and(|v| v.spam_probability >= 50))
}

/// The model describes the conversation. This decides what happens to it.
pub fn decide(thread: &Thread, verdict: &Verdict, threshold: u8) -> (Group, Option<&'static str>) {
    let hold = if thread.replied {
        Some("you replied")
    } else if thread.group {
        Some("group conversation")
    } else if thread.truncated() {
        Some("has older messages that were not checked")
    } else {
        None
    };
    if verdict.spam_probability >= threshold {
        return match hold.or(thread.has_code().then_some("contains a one-time code")) {
            Some(hold) => (Group::Review, Some(hold)),
            None => (Group::Spam, None),
        };
    }
    let age = jiff::Timestamp::now().as_second() - thread.last_unix();
    let clutter = match verdict.category.as_str() {
        "marketing" => Some((Group::Marketing, None)),
        "one_time_code" if thread.only_codes() => {
            Some((Group::Codes, (age < CODE_LIFETIME).then_some("the code may still work")))
        }
        "delivered" => {
            Some((Group::Delivered, (age < DELIVERY_GRACE).then_some("delivered less than a day ago")))
        }
        _ => None,
    };
    if let Some((group, fresh)) = clutter
        && verdict.confidence >= CLUTTER_CONFIDENCE
    {
        return match hold.or(fresh) {
            Some(hold) => (Group::Keep, Some(hold)),
            None => (group, None),
        };
    }
    match verdict.spam_probability {
        0..=SAFE_MAX if thread.folder == Folder::Spam => {
            (Group::Review, Some("Messages filtered it as spam, but it looks legitimate"))
        }
        0..=SAFE_MAX => (Group::Keep, None),
        _ => (Group::Review, None),
    }
}

/// Conversations in scope, without contacts and kept senders.
pub fn candidates(db: &MessagesDb, state: &State, scope: Scope) -> Result<Vec<Thread>> {
    let folders: &[Folder] = match scope {
        Scope::Spam => &[Folder::Spam],
        Scope::Unknown => &[Folder::Unknown],
        Scope::Auto if filtering().0 => &[Folder::Unknown, Folder::Spam],
        Scope::Auto | Scope::All => &[Folder::Main, Folder::Unknown, Folder::Spam],
    };
    let known = Contacts::load()?;
    let mut found = Vec::new();
    for thread in db.threads(folders, Source::Inbox)? {
        if !known.contains(&thread.handle) && !state.is_kept(&thread.handle)? {
            found.push(thread);
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Message;

    fn thread(text: &str) -> Thread {
        Thread {
            chat_id: 1,
            handle: "+13865550359".into(),
            service: "SMS".into(),
            folder: Folder::Unknown,
            group: false,
            replied: false,
            total: 1,
            messages: vec![Message {
                rowid: 1,
                unix: 0,
                from_me: false,
                text: text.into(),
                attachment: false,
            }],
            earlier: vec![],
            shared_groups: 0,
        }
    }

    fn verdict(category: &str, spam_probability: u8) -> Verdict {
        Verdict {
            signals: vec![],
            category: category.into(),
            confidence: 97,
            spam_probability,
            summary: String::new(),
        }
    }

    #[test]
    fn only_clear_one_way_spam_is_deleted_as_spam() {
        let group = |thread: &Thread, score| decide(thread, &verdict("gambling", score), 95).0;
        let lure = thread("win big http://a.rest");
        assert_eq!(group(&lure, 99), Group::Spam);
        assert_eq!(group(&lure, 94), Group::Review);
        assert_eq!(group(&lure, 20), Group::Keep);
        assert_eq!(group(&Thread { folder: Folder::Spam, ..lure.clone() }, 5), Group::Review);
        assert_eq!(group(&thread("Your code is 123456"), 99), Group::Review);
        assert_eq!(group(&Thread { replied: true, ..lure.clone() }, 99), Group::Review);
        assert_eq!(group(&Thread { group: true, ..lure.clone() }, 99), Group::Review);
        let long = vec![lure.messages[0].clone(); crate::db::MODEL_MESSAGE_LIMIT];
        assert_eq!(group(&Thread { messages: long, ..lure }, 99), Group::Review);
    }

    #[test]
    fn clutter_goes_only_when_it_is_old_and_certain() {
        let group = |thread: &Thread, category| decide(thread, &verdict(category, 3), 95).0;
        let now = jiff::Timestamp::now().as_second();
        let fresh = |mut thread: Thread| {
            thread.messages[0].unix = now - 60;
            thread
        };
        let code = thread("Your code is 123456");
        assert_eq!(group(&code, "one_time_code"), Group::Codes);
        assert_eq!(group(&fresh(code.clone()), "one_time_code"), Group::Keep);
        assert_eq!(group(&thread("Your bill is ready"), "one_time_code"), Group::Keep);
        let parcel = thread("Your parcel was delivered");
        assert_eq!(group(&parcel, "delivered"), Group::Delivered);
        assert_eq!(group(&fresh(parcel.clone()), "delivered"), Group::Keep);
        assert_eq!(group(&Thread { replied: true, ..parcel.clone() }, "delivered"), Group::Keep);
        assert_eq!(group(&thread("Rate us"), "marketing"), Group::Marketing);
        let unsure = Verdict { confidence: 80, ..verdict("marketing", 40) };
        assert_eq!(decide(&parcel, &unsure, 95).0, Group::Review);
    }

    #[test]
    fn real_businesses_are_never_reported() {
        assert!(should_report(Group::Spam, None));
        assert!(!should_report(Group::Marketing, Some(&verdict("marketing", 60))));
        assert!(!should_report(Group::Review, Some(&verdict("transactional", 15))));
        assert!(should_report(Group::Review, Some(&verdict("other_spam", 80))));
    }
}
