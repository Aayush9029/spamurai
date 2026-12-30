use std::sync::LazyLock;

use regex_lite::Regex;

static CODE_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(code|passcode|otp|one[- ]time|pin|verification|verify|security key|mot de passe)\b")
        .unwrap()
});
static CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:[A-Z]{1,3}-)?(?:\d{4,8}|\d{3}[- ]\d{3})\b").unwrap());
static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\bhttps?://\S+").unwrap());

/// Reads the string out of a `typedstream` archive of `NSAttributedString`.
pub fn from_attributed_body(blob: &[u8]) -> Option<String> {
    let class = find(blob, b"NSString")? + b"NSString".len();
    let start =
        class + blob.get(class..class + 16.min(blob.len() - class))?.iter().position(|b| *b == b'+')? + 1;
    let (length, offset) = match *blob.get(start)? {
        0x81 => (u16::from_le_bytes(blob.get(start + 1..start + 3)?.try_into().ok()?) as usize, 3),
        0x82 => (u32::from_le_bytes(blob.get(start + 1..start + 5)?.try_into().ok()?) as usize, 5),
        n => (n as usize, 1),
    };
    let bytes = blob.get(start + offset..start + offset + length)?;
    Some(String::from_utf8_lossy(bytes).into_owned())
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Comparison key for a handle: the last ten digits of a phone number, or the lowercase address.
pub fn address_key(value: &str) -> String {
    let value = value.trim();
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    let phone = !digits.is_empty()
        && value.chars().filter(|c| !is_invisible(*c)).all(|c| {
            c.is_ascii_digit() || c.is_whitespace() || matches!(c, '+' | '(' | ')' | '-' | '.' | '‑' | '–')
        });
    if phone {
        digits[digits.len().saturating_sub(10)..].to_owned()
    } else {
        value.chars().filter(|c| !is_invisible(*c)).collect::<String>().to_lowercase()
    }
}

/// Like `address_key`, but keeps the country code, for choosing what to delete.
pub fn exact_key(value: &str) -> String {
    let key = address_key(value);
    let digits: String = value.chars().filter(char::is_ascii_digit).collect();
    if key.len() == 10 && key.bytes().all(|b| b.is_ascii_digit()) {
        digits.strip_prefix('1').filter(|d| d.len() == 10).map_or(digits.clone(), str::to_owned)
    } else {
        key
    }
}

fn is_invisible(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}')
}

pub fn has_one_time_code(text: &str) -> bool {
    CODE_WORDS.is_match(text) && CODE.is_match(&URL.replace_all(text, " "))
}

/// Removes one-time codes and the user's own addresses before text leaves the Mac.
pub fn redact(text: &str, own: &[String]) -> String {
    let mut out = text.to_owned();
    for address in own {
        let key = address_key(address);
        if key.len() < 7 {
            continue;
        }
        if key.bytes().all(|b| b.is_ascii_digit()) {
            let spaced: Vec<String> = key.chars().map(String::from).collect();
            let pattern = format!(r"(?:\+?[01][-. (]{{0,2}})?\(?{}", spaced.join(r"[-. ()]{0,2}"));
            if let Ok(re) = Regex::new(&pattern) {
                out = re.replace_all(&out, "[MY-NUMBER]").into_owned();
            }
        } else {
            out = out.replace(address.as_str(), "[MY-EMAIL]");
        }
    }
    if has_one_time_code(&out) {
        let mut result = String::with_capacity(out.len());
        let mut last = 0;
        for url in URL.find_iter(&out) {
            result.push_str(&CODE.replace_all(&out[last..url.start()], "[CODE]"));
            result.push_str(url.as_str());
            last = url.end();
        }
        result.push_str(&CODE.replace_all(&out[last..], "[CODE]"));
        out = result;
    }
    out
}

/// Text that is safe to draw in a terminal: no control or bidirectional characters, no live links.
pub fn display(text: &str) -> String {
    let clean: String =
        text.chars().filter(|c| *c == '\n' || !(c.is_control() || is_invisible(*c))).collect();
    URL.replace_all(&clean, |m: &regex_lite::Captures| {
        let url = &m[0];
        let scheme_end = url.find("://").unwrap_or(0);
        format!("hxxp{}{}", url[4..scheme_end].to_lowercase(), url[scheme_end..].replacen('.', "[.]", 1))
    })
    .into_owned()
}

pub fn one_line(text: &str) -> String {
    display(text).split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn sender_kind(handle: &str) -> &'static str {
    let digits = handle.chars().filter(char::is_ascii_digit).count();
    if handle.ends_with("@rbm.goog") {
        "rcs_business"
    } else if handle.contains('@') {
        "email"
    } else if handle.starts_with('+') || (digits == handle.len() && digits > 7) {
        "phone"
    } else if digits == handle.len() {
        "short_code"
    } else {
        "name"
    }
}

pub fn pretty_handle(handle: &str) -> String {
    match handle.strip_prefix("+1") {
        Some(n) if n.len() == 10 && n.is_ascii() => format!("+1 ({}) {}-{}", &n[..3], &n[3..6], &n[6..]),
        _ => one_line(handle),
    }
}

pub fn when(unix: i64) -> String {
    zoned(unix).map_or_else(String::new, |z| z.strftime("%Y-%m-%d %H:%M").to_string())
}

pub fn age(unix: i64) -> String {
    let seconds = jiff::Timestamp::now().as_second() - unix;
    match seconds {
        i64::MIN..3600 => format!("{}m", (seconds / 60).max(0)),
        3600..86_400 => format!("{}h", seconds / 3600),
        86_400..5_184_000 => format!("{}d", seconds / 86_400),
        _ => zoned(unix).map_or_else(String::new, |z| z.strftime("%b %Y").to_string()),
    }
}

pub fn today() -> String {
    jiff::Zoned::now().strftime("%Y-%m-%d").to_string()
}

fn zoned(unix: i64) -> Option<jiff::Zoned> {
    Some(jiff::Timestamp::from_second(unix).ok()?.to_zoned(jiff::tz::TimeZone::system()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_attributed_body() {
        let mut blob = b"\x04\x0bstreamtyped\x84\x84\x08NSString\x01\x94\x84\x01+\x05Hello\x86".to_vec();
        assert_eq!(from_attributed_body(&blob).as_deref(), Some("Hello"));
        blob.truncate(32);
        assert_eq!(from_attributed_body(&blob), None);
        let long = "é".repeat(200);
        let mut blob = b"NSString\x01\x94\x84\x01+\x81".to_vec();
        blob.extend((long.len() as u16).to_le_bytes());
        blob.extend(long.as_bytes());
        assert_eq!(from_attributed_body(&blob), Some(long));
    }

    /// Compares the decoder with every message that has both encodings on this Mac.
    #[test]
    #[ignore = "reads the local Messages database"]
    fn decoder_agrees_with_messages() {
        let path = crate::db::MessagesDb::path();
        let conn =
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT text, attributedBody FROM message WHERE text != '' AND attributedBody IS NOT NULL",
            )
            .unwrap();
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))).unwrap();
        let (mut total, mut wrong) = (0, 0);
        for (text, body) in rows.map(Result::unwrap) {
            total += 1;
            wrong += usize::from(
                from_attributed_body(&body)
                    .is_none_or(|t| t.replace('\u{fffc}', "").trim() != text.replace('\u{fffc}', "").trim()),
            );
        }
        println!("{total} compared, {wrong} differ");
        assert!(wrong * 1000 <= total);
    }

    #[test]
    fn redacts_codes_and_own_number() {
        let own = vec!["+15145550123".to_owned()];
        assert_eq!(redact("Acc:5145550123 ready", &own), "Acc:[MY-NUMBER] ready");
        assert_eq!(redact("line 05145550123.", &own), "line [MY-NUMBER].");
        assert_eq!(redact("call +1 (514) 555-0123", &own), "call [MY-NUMBER]");
        assert_eq!(redact("G-521091 is your verification code", &own), "[CODE] is your verification code");
        assert_eq!(redact("Your PC order total is 12345", &own), "Your PC order total is 12345");
        assert_eq!(redact("code 123456 https://a.co/123456", &own), "code [CODE] https://a.co/123456");
    }

    #[test]
    fn display_defangs_links_and_strips_escapes() {
        assert_eq!(display("go http://a.rest/x"), "go hxxp://a[.]rest/x");
        assert_eq!(display("HTTPS://b.pics"), "hxxps://b[.]pics");
        assert_eq!(display("a\u{1b}[31mb\u{202e}c"), "a[31mbc");
    }

    #[test]
    fn keys_match_messages_labels() {
        assert_eq!(exact_key("+13865550359"), exact_key("\u{200e}+1 (386) 555‑0359"));
        assert_ne!(exact_key("+443865550359"), exact_key("+13865550359"));
        assert_eq!(address_key("(386) 555-0359"), address_key("+13865550359"));
        assert_eq!(exact_key("27223"), "27223");
        assert_eq!(exact_key("A@B.com"), "a@b.com");
    }
}
