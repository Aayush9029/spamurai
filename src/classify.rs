use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::db::{Calls, Message, Thread, home};
use crate::links::{self, Registrations};
use crate::state::State;
use crate::text;

pub const DEFAULT_MODEL: &str = "gpt-6.1-terra";
const PROMPT: &str = include_str!("prompt.md");
const ENDPOINT: &str = "https://api.openai.com/v1/responses";
const WORKERS: usize = 64;
const MAX_TEXT: usize = 4000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Verdict {
    pub signals: Vec<String>,
    pub category: String,
    pub confidence: u8,
    pub spam_probability: u8,
    pub summary: String,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct Usage {
    pub input: u64,
    pub cached: u64,
    pub output: u64,
}

pub struct Outcome {
    pub index: usize,
    pub result: Result<Verdict>,
    pub usage: Usage,
    pub elapsed: Duration,
    pub from_cache: bool,
}

pub struct Classifier {
    agent: ureq::Agent,
    key: String,
    model: String,
    own: Vec<String>,
    calls: Calls,
    /// Hides earlier reports from the model, because they would give a benchmark its answer.
    pub blind: bool,
    prompt_hash: String,
}

pub fn api_key() -> Result<String> {
    if let Ok(key) = std::env::var("OPENAI_API_KEY")
        && !key.trim().is_empty()
    {
        return Ok(key.trim().to_owned());
    }
    let path = home().join(".config/spamurai/openai-key");
    std::fs::read_to_string(&path)
        .map(|k| k.trim().to_owned())
        .ok()
        .filter(|k| !k.is_empty())
        .ok_or_else(|| anyhow!("no OpenAI key. Set OPENAI_API_KEY or write the key to {}", path.display()))
}

impl Classifier {
    pub fn new(model: &str, own: Vec<String>) -> Result<Self> {
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(45)))
            .http_status_as_error(false)
            .max_idle_connections_per_host(WORKERS)
            .build()
            .into();
        Ok(Self {
            agent,
            key: api_key()?,
            model: model.to_owned(),
            own,
            calls: Calls::load(),
            blind: false,
            prompt_hash: hex(&Sha256::digest(PROMPT)),
        })
    }

    /// Classifies every thread on a worker pool and calls `on` in completion order. `fresh` ignores saved
    /// verdicts and replaces them.
    pub fn run(&self, threads: &[Thread], state: Option<&State>, fresh: bool, mut on: impl FnMut(Outcome)) {
        let sites = links::look_up(threads, &self.agent, state);
        let mut pending = Vec::with_capacity(threads.len());
        for (index, thread) in threads.iter().enumerate() {
            let input =
                self.input(thread, &sites, !self.blind && state.is_some_and(|s| s.reported(&thread.handle)));
            let key = self.cache_key(&input);
            match state.filter(|_| !fresh).and_then(|s| s.cached(&key)) {
                Some(verdict) => on(Outcome {
                    index,
                    result: Ok(verdict),
                    usage: Usage::default(),
                    elapsed: Duration::ZERO,
                    from_cache: true,
                }),
                None => pending.push((index, input, key)),
            }
        }
        let next = AtomicUsize::new(0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            for _ in 0..WORKERS.min(pending.len()) {
                let (tx, next, pending) = (tx.clone(), &next, &pending);
                scope.spawn(move || {
                    while let Some((index, input, key)) = pending.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let start = Instant::now();
                        let (result, usage) = match self.ask(input) {
                            Ok((verdict, usage)) => (Ok(verdict), usage),
                            Err(error) => (Err(error), Usage::default()),
                        };
                        let outcome = Outcome {
                            index: *index,
                            result,
                            usage,
                            elapsed: start.elapsed(),
                            from_cache: false,
                        };
                        if tx.send((outcome, key)).is_err() {
                            return;
                        }
                    }
                });
            }
            drop(tx);
            for (outcome, key) in rx {
                if let (Some(state), Ok(verdict)) = (state, &outcome.result) {
                    state.cache(key, verdict);
                }
                on(outcome);
            }
        });
    }

    fn input(&self, thread: &Thread, sites: &Registrations, reported_before: bool) -> String {
        let item = |m: &Message, deleted: bool| {
            let body: String = text::redact(&m.text, &self.own).chars().take(MAX_TEXT).collect();
            let mut item = json!({
                "when": text::when(m.unix),
                "from": if m.from_me { "person" } else { "sender" },
                "text": body,
            });
            if m.attachment {
                item["attachment"] = json!(true);
            }
            if deleted {
                item["deleted"] = json!(true);
            }
            (m.unix, item)
        };
        let mut messages: Vec<(i64, Value)> = thread.earlier.iter().map(|m| item(m, true)).collect();
        messages.extend(thread.messages.iter().map(|m| item(m, false)));
        messages.sort_by_key(|m| m.0);
        let messages: Vec<Value> = messages.into_iter().map(|m| m.1).collect();
        let (made, answered) = self.calls.with(&thread.handle);
        let area = self.own.iter().find_map(|a| a.strip_prefix("+1")?.get(..3));
        let context = json!({
            "sender": { "address": thread.handle, "kind": text::sender_kind(&thread.handle) },
            "service": thread.service,
            "is_group": thread.group,
            "person_area_code": area,
            "first_contact": thread.first_contact(),
            "first_message": text::when(thread.first_unix()),
            "total_messages": thread.total + thread.earlier.len(),
            "person_ever_replied": thread.replied,
            "shared_group_chats": thread.shared_groups,
            "calls": { "made_by_person": made, "answered_by_person": answered },
            "links": links::describe(thread, sites),
            "reported_before": reported_before,
        });
        // A message must not be able to close the tag that marks it as untrusted.
        let conversation = json!(messages).to_string().replace('<', "\\u003c");
        format!("<context>{context}</context>\n<conversation>{conversation}</conversation>")
    }

    fn cache_key(&self, input: &str) -> String {
        let mut hash = Sha256::new();
        for part in [&self.model, &self.prompt_hash, input] {
            hash.update(part);
            hash.update([0]);
        }
        hex(&hash.finalize())
    }

    fn ask(&self, input: &str) -> Result<(Verdict, Usage)> {
        let body = json!({
            "model": self.model,
            "store": false,
            "reasoning": { "effort": "low" },
            "max_output_tokens": 2000,
            "prompt_cache_key": format!("spamurai-{}", &self.prompt_hash[..12]),
            "instructions": PROMPT,
            "input": format!("today: {}\n{input}", text::today()),
            "text": { "format": {
                "type": "json_schema",
                "name": "verdict",
                "strict": true,
                "schema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["signals", "category", "confidence", "spam_probability", "summary"],
                    "properties": {
                        "signals": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 4 },
                        "category": { "type": "string", "enum": [
                            "gambling", "fake_payment", "phishing", "job_or_investment", "adult", "wrong_number",
                            "other_spam", "marketing", "one_time_code", "delivered", "transactional", "personal", "unclear"
                        ] },
                        "confidence": { "type": "integer", "minimum": 0, "maximum": 100 },
                        "spam_probability": { "type": "integer", "minimum": 0, "maximum": 100 },
                        "summary": { "type": "string" }
                    }
                }
            } }
        });
        let mut wait = Duration::from_millis(500);
        for attempt in 0..4 {
            if attempt > 0 {
                std::thread::sleep(wait);
                wait *= 3;
            }
            let last = attempt == 3;
            let mut response = match self
                .agent
                .post(ENDPOINT)
                .header("authorization", format!("Bearer {}", self.key))
                .send_json(&body)
            {
                Ok(response) => response,
                Err(error) if last => return Err(error).context("cannot reach OpenAI"),
                Err(_) => continue,
            };
            let status = response.status().as_u16();
            let reply: Value = match response.body_mut().read_json() {
                Ok(reply) => reply,
                Err(error) if last => return Err(error).context("unreadable reply from OpenAI"),
                Err(_) => continue,
            };
            if status == 200 {
                return parse(&reply);
            }
            let message = reply["error"]["message"].as_str().unwrap_or("no details");
            let quota = reply["error"]["code"] == "insufficient_quota";
            if last || quota || !(status == 429 || status >= 500) {
                bail!("OpenAI returned {status}: {message}");
            }
        }
        unreachable!()
    }
}

fn parse(reply: &Value) -> Result<(Verdict, Usage)> {
    let content = reply["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().into_iter().flatten())
        .find_map(|part| part["text"].as_str())
        .ok_or_else(|| anyhow!("OpenAI returned no verdict (status {})", reply["status"]))?;
    let mut verdict: Verdict =
        serde_json::from_str(content).context("OpenAI returned a malformed verdict")?;
    if verdict.spam_probability > 100 {
        bail!("OpenAI returned a probability of {}", verdict.spam_probability);
    }
    verdict.summary = text::one_line(&verdict.summary);
    verdict.signals.iter_mut().for_each(|s| *s = text::one_line(s));
    let count = |path: &str| reply.pointer(path).and_then(Value::as_u64).unwrap_or(0);
    Ok((
        verdict,
        Usage {
            input: count("/usage/input_tokens"),
            cached: count("/usage/input_tokens_details/cached_tokens"),
            output: count("/usage/output_tokens"),
        },
    ))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::{DEFAULT_THRESHOLD, decide};

    /// Invented first texts, none of which appear in the prompt.
    #[test]
    #[ignore = "calls OpenAI"]
    fn first_contact_cases() {
        let cases: Vec<Value> = serde_json::from_str(include_str!("../evals/cases.json")).unwrap();
        let threads: Vec<Thread> = cases
            .iter()
            .map(|c| Thread {
                chat_id: 0,
                handle: c["from"].as_str().unwrap().into(),
                service: "SMS".into(),
                folder: crate::db::Folder::Unknown,
                group: false,
                replied: false,
                total: 1,
                messages: vec![Message {
                    rowid: 1,
                    unix: 1_798_000_000,
                    from_me: false,
                    text: c["text"].as_str().unwrap().into(),
                    attachment: false,
                }],
                earlier: Vec::new(),
                shared_groups: 0,
            })
            .collect();
        let classifier = Classifier::new(DEFAULT_MODEL, vec!["+14165550100".into()]).unwrap();
        let mut wrong = 0;
        classifier.run(&threads, None, false, |o| {
            let verdict = o.result.unwrap();
            let got = decide(&threads[o.index], &verdict, DEFAULT_THRESHOLD).0.label();
            let score = verdict.spam_probability;
            let case = &cases[o.index];
            if got != case["want"] {
                wrong += 1;
                println!("want {} got {got} ({}, {score}): {}", case["want"], verdict.category, case["text"]);
                assert!(case["want"] != "keep" || got == "review", "would delete a real message");
            }
        });
        println!("{} of {} as wanted", cases.len() - wrong, cases.len());
    }

    #[test]
    fn parses_a_reply_and_rejects_empty_ones() {
        let reply = json!({ "status": "completed", "output": [
            { "type": "reasoning" },
            { "type": "message", "content": [{ "type": "output_text", "text":
                r#"{"signals":["x"],"category":"gambling","confidence":99,"spam_probability":99,"summary":"y"}"# }] }
        ], "usage": { "input_tokens": 10, "output_tokens": 4, "input_tokens_details": { "cached_tokens": 8 } } });
        let (verdict, usage) = parse(&reply).unwrap();
        assert_eq!((verdict.spam_probability, usage.cached), (99, 8));
        assert!(parse(&json!({ "status": "incomplete", "output": [] })).is_err());
    }
}
