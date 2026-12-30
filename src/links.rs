//! Facts about the domains in a message, from the public registration data (RDAP). The link itself is never
//! opened: its path is often unique to one phone number, so a visit confirms that the number is in use.

use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use regex_lite::Regex;
use serde_json::{Value, json};

use crate::db::{Thread, home};
use crate::state::State;

const BOOTSTRAP: &str = "https://data.iana.org/rdap/dns.json";
const LOOKUPS: usize = 16;

static HOST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:https?://)?(?:[a-z0-9_](?:[a-z0-9_-]{0,61}[a-z0-9])?\.)+[a-z]{2,24}\b").unwrap()
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Registration {
    /// Unix time of the registration.
    Since(i64),
    /// The registry does not know the domain, for example because it was taken down.
    Missing,
    /// No answer, or a registry without public data.
    Unknown,
}

pub type Registrations = HashMap<String, Registration>;

/// The registrable domains in a text, without duplicates.
pub fn domains(text: &str) -> BTreeSet<String> {
    HOST.find_iter(text)
        .filter(|m| !text[..m.start()].ends_with('@') && !text[m.end()..].starts_with('@'))
        .filter_map(|m| {
            let host = m.as_str().to_lowercase();
            let host = host.split_once("://").map_or(host.as_str(), |(_, h)| h);
            registrable(host)
        })
        .collect()
}

fn registrable(host: &str) -> Option<String> {
    let labels: Vec<&str> = host.split('.').collect();
    let n = labels.len();
    let second_level =
        |l: &str| matches!(l, "co" | "com" | "net" | "org" | "gov" | "ac" | "gc" | "qc" | "on" | "bc");
    let take = if n > 2 && labels[n - 1].len() == 2 && second_level(labels[n - 2]) { 3 } else { 2 };
    (n >= take).then(|| labels[n - take..].join("."))
}

/// Registration data for every domain in the threads, from the cache where possible.
pub fn look_up(threads: &[Thread], agent: &ureq::Agent, state: Option<&State>) -> Registrations {
    let wanted: BTreeSet<String> = threads
        .iter()
        .flat_map(|t| t.earlier.iter().chain(&t.messages))
        .filter(|m| !m.from_me)
        .flat_map(|m| domains(&m.text))
        .collect();
    let mut found = Registrations::new();
    let mut missing = Vec::new();
    for domain in wanted {
        match state.and_then(|s| s.domain(&domain)) {
            Some(registration) => {
                found.insert(domain, registration);
            }
            None => missing.push(domain),
        }
    }
    if missing.is_empty() {
        return found;
    }
    let servers = servers(agent);
    let next = AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        for _ in 0..LOOKUPS.min(missing.len()) {
            let (tx, next, missing, servers) = (tx.clone(), &next, &missing, &servers);
            scope.spawn(move || {
                while let Some(domain) = missing.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let _ = tx.send((domain.clone(), ask(agent, servers, domain)));
                }
            });
        }
        drop(tx);
        for (domain, registration) in rx {
            if let Some(state) = state {
                state.save_domain(&domain, registration);
            }
            found.insert(domain, registration);
        }
    });
    found
}

/// What the model sees for one conversation.
pub fn describe(thread: &Thread, registrations: &Registrations) -> Vec<Value> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for message in thread.earlier.iter().chain(&thread.messages).filter(|m| !m.from_me) {
        for domain in domains(&message.text) {
            if !seen.insert(domain.clone()) {
                continue;
            }
            let facts = match registrations.get(&domain) {
                Some(Registration::Since(at)) => {
                    json!({ "domain": domain, "age_in_days_when_sent": (message.unix - at) / 86_400 })
                }
                Some(Registration::Missing) => json!({ "domain": domain, "status": "no longer registered" }),
                _ => json!({ "domain": domain, "status": "age unknown" }),
            };
            out.push(facts);
        }
    }
    out
}

/// Registry servers by top-level domain. The list changes rarely, so a copy is kept for a month.
fn servers(agent: &ureq::Agent) -> HashMap<String, String> {
    let path = home().join("Library/Caches/spamurai/rdap.json");
    let fresh = path
        .metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|t| t.elapsed().is_ok_and(|age| age < Duration::from_secs(30 * 86_400)));
    let raw = if fresh { std::fs::read(&path).ok() } else { None }.or_else(|| {
        let raw = agent.get(BOOTSTRAP).call().ok()?.body_mut().read_to_vec().ok()?;
        let _ = std::fs::create_dir_all(path.parent()?);
        let _ = std::fs::write(&path, &raw);
        Some(raw)
    });
    let list: Value = raw.and_then(|r| serde_json::from_slice(&r).ok()).unwrap_or_default();
    let mut servers = HashMap::new();
    for service in list["services"].as_array().into_iter().flatten() {
        let url = service[1]
            .as_array()
            .and_then(|u| u.iter().filter_map(Value::as_str).find(|u| u.starts_with("https")));
        for tld in service[0].as_array().into_iter().flatten().filter_map(Value::as_str) {
            if let Some(url) = url {
                servers.insert(tld.to_owned(), url.trim_end_matches('/').to_owned());
            }
        }
    }
    servers
}

fn ask(agent: &ureq::Agent, servers: &HashMap<String, String>, domain: &str) -> Registration {
    let Some(server) = domain.rsplit('.').next().and_then(|tld| servers.get(tld)) else {
        return Registration::Unknown;
    };
    let Ok(mut response) = agent
        .get(format!("{server}/domain/{domain}"))
        .header("accept", "application/rdap+json")
        .config()
        .timeout_global(Some(Duration::from_secs(5)))
        .build()
        .call()
    else {
        return Registration::Unknown;
    };
    match response.status().as_u16() {
        404 => Registration::Missing,
        200 => response
            .body_mut()
            .read_json::<Value>()
            .ok()
            .and_then(|reply| registered(&reply))
            .map_or(Registration::Unknown, Registration::Since),
        _ => Registration::Unknown,
    }
}

fn registered(reply: &Value) -> Option<i64> {
    let events = reply["events"].as_array()?;
    let date = events.iter().find(|e| e["eventAction"] == "registration")?["eventDate"].as_str()?;
    date.parse::<jiff::Timestamp>().ok().map(|t| t.as_second())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_registrable_domains() {
        let found = |text| domains(text).into_iter().collect::<Vec<_>>();
        assert_eq!(found("go http://a1.x-y.rest/Zz9 now"), ["x-y.rest"]);
        assert_eq!(found("see my-bill-22.example."), ["my-bill-22.example"]);
        assert_eq!(found("https://l.shop.co.uk/a and shop.co.uk"), ["shop.co.uk"]);
        assert_eq!(found("mail me at sam@mail.example"), Vec::<String>::new());
        assert_eq!(found("Total is 12.50. Thanks"), Vec::<String>::new());
    }

    #[test]
    fn reads_the_registration_date() {
        let reply = json!({ "events": [
            { "eventAction": "expiration", "eventDate": "2027-01-01T00:00:00Z" },
            { "eventAction": "registration", "eventDate": "1970-01-02T00:00:00Z" }
        ] });
        assert_eq!(registered(&reply), Some(86_400));
        assert_eq!(registered(&json!({})), None);
    }
}
