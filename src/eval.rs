use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::classify::{Classifier, Usage, Verdict};
use crate::db::{Contacts, Folder, MessagesDb, Source, Thread};
use crate::plan::{Group, decide};
use crate::state::State;
use crate::text;

/// USD per million tokens for the default model: input, cached input, output.
const PRICE: (f64, f64, f64) = (1.0, 0.05, 5.0);

pub struct Row {
    pub thread: Thread,
    pub deleted: bool,
    pub spam: Option<bool>,
    pub verdict: Result<Verdict>,
    pub group: Option<Group>,
}

pub struct Report {
    pub rows: Vec<Row>,
    pub usage: Usage,
    pub wall: Duration,
    pub latencies: Vec<Duration>,
}

/// Runs the model over the inbox and Recently Deleted. The Spam list is the ground truth for spam,
/// and `labels` (a JSON object of sender to "spam" or "legit") overrides it. The folder is never sent
/// to the model.
pub fn run(
    db: &MessagesDb,
    classifier: &Classifier,
    state: &State,
    fresh: bool,
    labels: Option<&Path>,
    threshold: u8,
    mut progress: impl FnMut(usize, usize),
) -> Result<Report> {
    let labels: HashMap<String, String> = match labels {
        Some(path) => {
            let raw =
                std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
            serde_json::from_str::<HashMap<String, String>>(&raw)
                .context("labels must be a JSON object of sender to \"spam\" or \"legit\"")?
                .into_iter()
                .map(|(k, v)| (text::exact_key(&k), v))
                .collect()
        }
        None => HashMap::new(),
    };
    let known = Contacts::load()?;
    let folders = [Folder::Main, Folder::Unknown, Folder::Spam];
    let mut set: Vec<(Thread, bool)> = Vec::new();
    for (source, deleted) in [(Source::Inbox, false), (Source::RecentlyDeleted, true)] {
        set.extend(db.threads(&folders, source)?.into_iter().map(|t| (t, deleted)));
    }
    set.retain(|(t, _)| !known.contains(&t.handle));

    let threads: Vec<Thread> = set.iter().map(|(t, _)| t.clone()).collect();
    let mut verdicts: Vec<Option<Result<Verdict>>> = threads.iter().map(|_| None).collect();
    let (mut usage, mut latencies, mut done) = (Usage::default(), Vec::new(), 0);
    let start = Instant::now();
    classifier.run(&threads, Some(state), fresh, |o| {
        usage.input += o.usage.input;
        usage.cached += o.usage.cached;
        usage.output += o.usage.output;
        if !o.from_cache {
            latencies.push(o.elapsed);
        }
        verdicts[o.index] = Some(o.result);
        done += 1;
        progress(done, threads.len());
    });
    latencies.sort();
    let rows = set
        .into_iter()
        .zip(verdicts)
        .filter_map(|((thread, deleted), verdict)| {
            let verdict = verdict?;
            let spam = match labels.get(&text::exact_key(&thread.handle)).map(String::as_str) {
                Some("spam") => Some(true),
                Some("legit") => Some(false),
                _ => (thread.folder == Folder::Spam).then_some(true),
            };
            let group = verdict.as_ref().ok().map(|v| decide(&thread, v, threshold).0);
            Some(Row { thread, deleted, spam, verdict, group })
        })
        .collect();
    Ok(Report { rows, usage, wall: start.elapsed(), latencies })
}

impl Report {
    pub fn count(&self, folder: Option<Folder>, spam: Option<Option<bool>>, group: Option<Group>) -> usize {
        self.rows
            .iter()
            .filter(|r| folder.is_none_or(|f| r.thread.folder == f))
            .filter(|r| spam.is_none_or(|s| r.spam == s))
            .filter(|r| group.is_none_or(|g| r.group == Some(g)))
            .count()
    }

    pub fn percentile(&self, p: f64) -> Duration {
        let index = (self.latencies.len() as f64 * p) as usize;
        self.latencies.get(index.min(self.latencies.len().saturating_sub(1))).copied().unwrap_or_default()
    }

    pub fn cost(&self) -> f64 {
        let fresh = self.usage.input.saturating_sub(self.usage.cached) as f64;
        (fresh * PRICE.0 + self.usage.cached as f64 * PRICE.1 + self.usage.output as f64 * PRICE.2) / 1e6
    }

    pub fn to_json(&self) -> Value {
        json!({
            "wall_ms": self.wall.as_millis() as u64,
            "usage": self.usage,
            "conversations": self.rows.iter().map(|r| json!({
                "handle": r.thread.handle,
                "folder": r.thread.folder,
                "recently_deleted": r.deleted,
                "label": r.spam.map(|s| if s { "spam" } else { "legit" }),
                "group": r.group,
                "verdict": r.verdict.as_ref().ok(),
                "error": r.verdict.as_ref().err().map(|e| format!("{e:#}")),
                "preview": r.thread.preview(),
            })).collect::<Vec<_>>(),
        })
    }
}
