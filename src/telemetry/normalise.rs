//! Making a query, a cache key and a URL safe and comparable, the way the PHP
//! SDK does, so LaraBug groups Rust's the same way it groups PHP's.
//!
//! Runs on the SDK's telemetry thread, never on the application's.

use std::sync::OnceLock;

use regex::Regex;

/// The statement in the shape it shares with every other run of itself, as
/// the PHP SDK's `QueryNormaliser` makes it: a list after `IN` and the rows of
/// a multi row `VALUES` collapse, and whitespace is folded. Laravel Rust has
/// already replaced every literal with `?`, so no value is left to remove.
///
/// The patterns run in linear time, as everything in `regex` does, so a very
/// long statement cannot hold the thread up.
pub(crate) fn sql(sql: &str) -> String {
    let lower = sql.to_ascii_lowercase();
    let mut sql = sql.trim().to_string();

    // Most statements have neither list, so the patterns are only run on the
    // ones that may.
    if lower.contains("in") {
        sql = in_list(&sql);
    }
    if lower.contains("values") {
        sql = values(&sql);
    }
    if sql.contains(|character: char| character.is_whitespace() && character != ' ')
        || sql.contains("  ")
    {
        sql = fold_whitespace(&sql);
    }

    sql
}

/// The normalised statement and its hash, remembered per statement on the
/// telemetry thread: an application runs the same few hundred statements
/// over and over, and this saves the patterns and the hash for each run.
pub(crate) fn sql_with_hash(system: &str, raw: &str) -> (String, String) {
    use std::cell::RefCell;
    use std::collections::HashMap;

    const MOST_REMEMBERED: usize = 2_000;

    thread_local! {
        static REMEMBERED: RefCell<HashMap<(String, String), (String, String)>> =
            RefCell::new(HashMap::new());
    }

    let compute = || {
        let normalised = truncate(&sql(raw), 4000);
        let hash = sql_hash(system, &normalised);
        (normalised, hash)
    };

    REMEMBERED
        .try_with(|remembered| {
            let Ok(mut remembered) = remembered.try_borrow_mut() else {
                return compute();
            };
            let key = (system.to_string(), raw.to_string());
            if let Some(known) = remembered.get(&key) {
                return known.clone();
            }
            if remembered.len() >= MOST_REMEMBERED {
                remembered.clear();
            }
            let computed = compute();
            remembered.insert(key, computed.clone());
            computed
        })
        .unwrap_or_else(|_| compute())
}

/// `IN (?, ?, ?)` becomes `in (...?)`.
fn in_list(sql: &str) -> String {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();

    let pattern = PATTERN.get_or_init(|| Regex::new(r#"(?i)\bin\s*\([\d?\s,'"$:]+\)"#).ok());

    match pattern {
        Some(pattern) => pattern.replace_all(sql, "in (...?)").into_owned(),
        None => sql.to_string(),
    }
}

/// `VALUES (?, ?), (?, ?)` becomes `values (...?)`.
fn values(sql: &str) -> String {
    static PATTERN: OnceLock<Option<Regex>> = OnceLock::new();

    let pattern =
        PATTERN.get_or_init(|| Regex::new(r"(?i)\bvalues\s*(\([^()]*\)\s*,\s*)+\([^()]*\)").ok());

    match pattern {
        Some(pattern) => pattern.replace_all(sql, "values (...?)").into_owned(),
        None => sql.to_string(),
    }
}

/// Every run of whitespace becomes one space.
fn fold_whitespace(sql: &str) -> String {
    sql.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The hash the server groups a statement by: the PHP SDK's
/// `md5(connection.','.normalised_sql)`, as 32 hex characters.
pub(crate) fn sql_hash(connection: &str, normalised_sql: &str) -> String {
    use md5::{Digest, Md5};

    let mut hasher = Md5::new();
    hasher.update(connection.as_bytes());
    hasher.update(b",");
    hasher.update(normalised_sql.as_bytes());

    hex(&hasher.finalize())
}

/// Bytes as lowercase hex.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;

    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }

    text
}

/// Text cut to at most `most` characters, on a character boundary.
pub(crate) fn truncate(text: &str, most: usize) -> String {
    match text.char_indices().nth(most) {
        Some((end, _)) => text[..end].to_string(),
        None => text.to_string(),
    }
}

/// A cache key with its variable parts replaced, as the PHP SDK's
/// `CacheKeyTemplate` does it: `user:8213:profile` becomes
/// `user:{int}:profile`. LaraBug groups cache calls by this prefix, so a key
/// per user does not make a group per user, and no id leaves the process.
///
/// Walks the key byte by byte. At the start of the key and after each
/// delimiter it tries, in order: a date with an optional time, an email
/// address, a UUID, and then the segment up to the next delimiter as a
/// number, a hash, a ULID or a session id.
pub(crate) fn cache_key(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }

    let key = truncate(key, 512);
    let bytes = key.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut at_boundary = true;
    let mut index = 0;

    while index < bytes.len() {
        if at_boundary && let Some((placeholder, consumed)) = template_at(bytes, index) {
            out.extend_from_slice(placeholder.as_bytes());
            index += consumed.max(1);
            at_boundary = false;
            continue;
        }

        out.push(bytes[index]);
        at_boundary = is_delimiter(bytes[index]);
        index += 1;
    }

    // Placeholders only ever replace whole runs of ASCII, so the bytes are
    // still the key's text.
    truncate(&String::from_utf8_lossy(&out), 255)
}

/// The PHP SDK's delimiters, in its order.
fn is_delimiter(byte: u8) -> bool {
    b":|/\\.-_,;#@=?&+()[]{}<>\"'` \t\r\n".contains(&byte)
}

fn ends_at_delimiter(bytes: &[u8], end: usize) -> bool {
    end == bytes.len() || bytes.get(end).copied().is_some_and(is_delimiter)
}

fn digits(bytes: &[u8], from: usize, count: usize) -> bool {
    bytes
        .get(from..from + count)
        .is_some_and(|run| run.iter().all(u8::is_ascii_digit))
}

fn template_at(bytes: &[u8], index: usize) -> Option<(&'static str, usize)> {
    if let Some(end) = date_time_at(bytes, index) {
        return Some(("{datetime}", end - index));
    }
    if let Some(end) = email_at(bytes, index) {
        return Some(("{email}", end - index));
    }
    if let Some(end) = uuid_at(bytes, index) {
        return Some(("{uuid}", end - index));
    }

    let length = bytes[index..]
        .iter()
        .position(|byte| is_delimiter(*byte))
        .unwrap_or(bytes.len() - index);

    classify(&bytes[index..index + length]).map(|placeholder| (placeholder, length))
}

fn classify(segment: &[u8]) -> Option<&'static str> {
    const ULID: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

    if segment.is_empty() {
        return None;
    }
    if segment.iter().all(u8::is_ascii_digit) {
        return Some("{int}");
    }
    if matches!(segment.len(), 32 | 40 | 64) && segment.iter().all(u8::is_ascii_hexdigit) {
        return Some("{hash}");
    }
    if segment.len() == 26 && segment.iter().all(|byte| ULID.contains(byte)) {
        return Some("{ulid}");
    }
    if segment.len() == 40 && segment.iter().all(u8::is_ascii_alphanumeric) {
        return Some("{session}");
    }

    None
}

/// `2026-12-08`, `2026/12/08`, with an optional time, fraction and zone.
fn date_time_at(bytes: &[u8], index: usize) -> Option<usize> {
    let separator = *bytes.get(index + 4)?;
    if !(digits(bytes, index, 4)
        && matches!(separator, b'-' | b'/')
        && digits(bytes, index + 5, 2)
        && bytes.get(index + 7) == Some(&separator)
        && digits(bytes, index + 8, 2))
    {
        return None;
    }

    let end = time_at(bytes, index + 10);

    ends_at_delimiter(bytes, end).then_some(end)
}

fn time_at(bytes: &[u8], start: usize) -> usize {
    let mut end = start;

    if !(bytes
        .get(end)
        .is_some_and(|byte| matches!(byte, b'T' | b't' | b' ' | b'_'))
        && digits(bytes, end + 1, 2)
        && bytes.get(end + 3) == Some(&b':')
        && digits(bytes, end + 4, 2))
    {
        return start;
    }
    end += 6;

    if bytes.get(end) == Some(&b':') && end + 2 < bytes.len() && digits(bytes, end + 1, 2) {
        end += 3;
    }

    if bytes.get(end) == Some(&b'.') && digits(bytes, end + 1, 1) {
        end += 2;
        while bytes.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
    }

    match bytes.get(end) {
        Some(b'Z' | b'z') => end + 1,
        Some(b'+' | b'-') if digits(bytes, end + 1, 2) => {
            let after_hours = end + 3;
            let minutes_at = if bytes.get(after_hours) == Some(&b':') {
                after_hours + 1
            } else {
                after_hours
            };
            if digits(bytes, minutes_at, 2) {
                minutes_at + 2
            } else {
                after_hours
            }
        }
        _ => end,
    }
}

fn email_at(bytes: &[u8], index: usize) -> Option<usize> {
    let is_local = |byte: &u8| byte.is_ascii_alphanumeric() || b"._%+-'".contains(byte);
    let is_domain = |byte: &u8| byte.is_ascii_alphanumeric() || b".-".contains(byte);

    let local = bytes[index..]
        .iter()
        .take_while(|byte| is_local(byte))
        .count();
    if local == 0 || bytes.get(index + local) != Some(&b'@') {
        return None;
    }

    let domain_start = index + local + 1;
    let domain = bytes[domain_start..]
        .iter()
        .take_while(|byte| is_domain(byte))
        .count();
    let domain_bytes = &bytes[domain_start..domain_start + domain];
    let last_dot = domain_bytes.iter().rposition(|byte| *byte == b'.')?;
    let top_level = &domain_bytes[last_dot + 1..];
    if top_level.len() < 2 || !top_level.iter().all(u8::is_ascii_alphabetic) {
        return None;
    }

    let end = domain_start + domain;
    ends_at_delimiter(bytes, end).then_some(end)
}

fn uuid_at(bytes: &[u8], index: usize) -> Option<usize> {
    let candidate = bytes.get(index..index + 36)?;
    let shaped = candidate.iter().enumerate().all(|(position, byte)| {
        if matches!(position, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    });

    (shaped && ends_at_delimiter(bytes, index + 36)).then_some(index + 36)
}

/// An outgoing request's URL as the PHP SDK sends it: the scheme, host and
/// port, the path templated like a cache key, and the query's names without
/// their values. `https://user:secret@api.test/users/42?token=abc` becomes
/// `https://api.test/users/{int}?token=`.
pub(crate) fn outgoing_url(url: &str) -> String {
    let (scheme, rest) = match url.split_once("://") {
        Some((scheme, rest)) => (Some(scheme), rest),
        None => (None, url),
    };

    let rest = rest.split('#').next().unwrap_or_default();
    let (before_query, query) = match rest.split_once('?') {
        Some((before, query)) => (before, Some(query)),
        None => (rest, None),
    };
    let (authority, path) = match (scheme, before_query.find('/')) {
        (Some(_), Some(slash)) => before_query.split_at(slash),
        (Some(_), None) => (before_query, ""),
        (None, _) => ("", before_query),
    };
    // Credentials are never sent.
    let host = authority.rsplit('@').next().unwrap_or_default();

    let mut safe = String::new();
    if let Some(scheme) = scheme {
        safe.push_str(scheme);
        safe.push_str("://");
        safe.push_str(host);
    }
    safe.push_str(&cache_key(path));

    if let Some(query) = query {
        let names: Vec<String> = query
            .split('&')
            .filter(|pair| !pair.is_empty())
            .map(|pair| format!("{}=", pair.split('=').next().unwrap_or_default()))
            .collect();
        if !names.is_empty() {
            safe.push('?');
            safe.push_str(&names.join("&"));
        }
    }

    truncate(&safe, 2000)
}

/// The names of a URL's query parameters, comma separated, as a request's
/// `query_keys`. Never their values.
pub(crate) fn query_keys(url: &str) -> String {
    let Some((_, query)) = url.split_once('?') else {
        return String::new();
    };
    let query = query.split('#').next().unwrap_or_default();

    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| pair.split('=').next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collapses_lists_and_folds_whitespace_like_the_php_sdk() {
        assert_eq!(
            sql("SELECT *  FROM users\n WHERE id IN (?, ?, ?)"),
            "SELECT * FROM users WHERE id in (...?)"
        );
        assert_eq!(
            sql("SELECT * FROM users WHERE id IN ($1, $2)"),
            "SELECT * FROM users WHERE id in (...?)"
        );
        assert_eq!(
            sql("INSERT INTO t (a, b) VALUES (?, ?), (?, ?)"),
            "INSERT INTO t (a, b) values (...?)"
        );
        // A single row stays as it is, as in the PHP SDK.
        assert_eq!(
            sql("INSERT INTO t (a) VALUES (?)"),
            "INSERT INTO t (a) VALUES (?)"
        );
    }

    #[test]
    fn remembers_a_statement_s_shape_and_hash() {
        let first = sql_with_hash("mysql", "select 1");
        assert_eq!(
            first,
            ("select 1".to_string(), sql_hash("mysql", "select 1"))
        );
        assert_eq!(sql_with_hash("mysql", "select 1"), first);
        assert_ne!(sql_with_hash("sqlite", "select 1").1, first.1);
        assert_eq!(
            sql_with_hash("mysql", "SELECT *\n FROM t WHERE id IN (?, ?)").0,
            "SELECT * FROM t WHERE id in (...?)"
        );
    }

    #[test]
    fn hashes_a_statement_as_md5_of_the_connection_and_the_sql() {
        // md5("mysql,select 1"), as PHP computes it.
        assert_eq!(
            sql_hash("mysql", "select 1"),
            "6c70948ed55497132a8efc5e7bbe9b36"
        );
    }

    #[test]
    fn truncates_on_a_character_boundary() {
        assert_eq!(truncate("héllo", 2), "hé");
        assert_eq!(truncate("hi", 10), "hi");
    }

    #[test]
    fn templates_cache_keys_like_the_php_sdk() {
        let cases = [
            ("user:8213:profile", "user:{int}:profile"),
            ("", ""),
            ("settings", "settings"),
            ("orders:7", "orders:{int}"),
            ("v2:users", "v2:users"),
            (
                "session:550e8400-e29b-41d4-a716-446655440000",
                "session:{uuid}",
            ),
            ("mail:ada@example.com:sent", "mail:{email}:sent"),
            ("report:2026-12-08:daily", "report:{datetime}:daily"),
            ("report:2026-12-08T10:00:00Z", "report:{datetime}"),
            ("report:2026/12/08", "report:{datetime}"),
            ("hash:d41d8cd98f00b204e9800998ecf8427e", "hash:{hash}"),
            ("job:01ARZ3NDEKTSV4RRFFQ69G5FAV", "job:{ulid}"),
            ("s:AbCdEfGhIjKlMnOpQrStUvWxYz0123456789AbCd", "s:{session}"),
            // Only at the start of a segment.
            ("user8213", "user8213"),
            ("a-1-b", "a-{int}-b"),
        ];

        for (key, expected) in cases {
            assert_eq!(cache_key(key), expected, "{key}");
        }
    }

    #[test]
    fn keeps_a_cache_key_within_255_characters() {
        let key = "k:".repeat(400);
        assert_eq!(cache_key(&key).chars().count(), 255);
    }

    #[test]
    fn sends_an_outgoing_url_without_credentials_or_query_values() {
        assert_eq!(
            outgoing_url("https://user:secret@api.test:8443/users/42/orders?token=abc&page=2#top"),
            "https://api.test:8443/users/{int}/orders?token=&page="
        );
        assert_eq!(
            outgoing_url("https://api.test/v1/status?key=REDACTED"),
            "https://api.test/v1/status?key="
        );
        assert_eq!(outgoing_url("https://api.test"), "https://api.test");
    }

    #[test]
    fn reads_the_names_of_the_query_parameters() {
        assert_eq!(
            query_keys("https://a.test/x?page=2&token=abc"),
            "page,token"
        );
        assert_eq!(query_keys("https://a.test/x"), "");
    }
}
