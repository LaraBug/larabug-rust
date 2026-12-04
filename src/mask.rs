//! Masking secrets before a report leaves the process.
//!
//! Follows the PHP SDK: any key that matches one of its blacklist patterns
//! (`*password*`, `*token*`, `*auth*` and the rest, matched without regard to
//! case) has its value replaced with `***`, at any depth. The headers its
//! request monitoring redacts, such as `cookie`, are added to that list.
//!
//! Messages are text rather than keys and values, so they get a narrower
//! treatment: the password in a URL (`postgres://app:secret@db/app`), a
//! bearer token, and the value of a secret written as `key=value`
//! (`password=hunter2`) are masked, since those are what error messages quote.

use serde_json::Value;

/// What a masked value is replaced with, the same as the PHP SDK.
const MASK: &str = "***";

/// The keys whose values are never sent. The PHP SDK's default `blacklist`,
/// followed by the headers in its `redact_headers` and the field names in its
/// `redact_fields` that the blacklist does not already cover, and the usual
/// names of an API key.
const PATTERNS: &[&str] = &[
    "*authorization*",
    "*password*",
    "*token*",
    "*auth*",
    "*verification*",
    "*credit_card*",
    "cardtoken",
    "*cvv*",
    "*iban*",
    "*name*",
    "*email*",
    "cookie",
    "set-cookie",
    "x-api-key",
    // Not in the PHP SDK's lists: an API key by its usual names.
    "*api_key*",
    "*api-key*",
    "*apikey*",
    "*secret*",
    "*card*",
];

/// Whether the value under this key is a secret.
pub(crate) fn is_secret_key(key: &str) -> bool {
    let key = key.to_lowercase();

    PATTERNS.iter().any(|pattern| matches(pattern, &key))
}

/// The value with every secret in it replaced by `***`.
pub(crate) fn mask_value(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let value = if is_secret_key(&key) {
                        Value::from(MASK)
                    } else {
                        mask_value(value)
                    };

                    (key, value)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(mask_value).collect()),
        Value::String(text) => Value::String(mask_text(&text)),
        other => other,
    }
}

/// The text with the passwords in its URLs and its bearer tokens masked.
pub(crate) fn mask_text(text: &str) -> String {
    mask_assignments(&mask_bearer_tokens(&mask_url_passwords(text)))
}

/// `password=hunter2` becomes `password=***`, for every key that is a secret.
fn mask_assignments(text: &str) -> String {
    let is_key_character =
        |character: char| character.is_alphanumeric() || character == '_' || character == '-';
    let ends_a_value =
        |character: char| character.is_whitespace() || "&,;\"')]}".contains(character);

    let mut masked = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(equals) = rest.find('=') {
        let (before, after) = rest.split_at(equals);
        let after = &after[1..];

        // The key is the run of word characters right before the `=`.
        let key_start = before
            .char_indices()
            .rev()
            .take_while(|(_, character)| is_key_character(*character))
            .last()
            .map_or(before.len(), |(index, _)| index);
        let key = &before[key_start..];

        masked.push_str(before);
        masked.push('=');

        let value_end = after.find(ends_a_value).unwrap_or(after.len());

        if !key.is_empty() && value_end > 0 && is_secret_key(key) {
            masked.push_str(MASK);
            rest = &after[value_end..];
        } else {
            rest = after;
        }
    }

    masked.push_str(rest);
    masked
}

/// The URL with the values of its secret query parameters masked, so a reset
/// token or a signed URL's signature never leaves the process:
/// `/reset?token=abc&page=2` becomes `/reset?token=***&page=2`.
pub(crate) fn mask_query(url: &str) -> String {
    let Some((before, query)) = url.split_once('?') else {
        return url.to_string();
    };

    // A fragment is never sent by a browser, but a URL may still hold one.
    let (query, fragment) = match query.split_once('#') {
        Some((query, fragment)) => (query, Some(fragment)),
        None => (query, None),
    };

    let masked: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _)) if is_secret_key(key) || key.eq_ignore_ascii_case("signature") => {
                format!("{key}={MASK}")
            }
            _ => pair.to_string(),
        })
        .collect();

    match fragment {
        Some(fragment) => format!("{before}?{}#{fragment}", masked.join("&")),
        None => format!("{before}?{}", masked.join("&")),
    }
}

/// The path with the segments of its secret route parameters masked. With the
/// route `/reset-password/{token}`, the path `/reset-password/8f2c` becomes
/// `/reset-password/***`.
pub(crate) fn mask_route_parameters(path: &str, route: &str) -> String {
    let path_segments: Vec<&str> = path.split('/').collect();
    let route_segments: Vec<&str> = route.split('/').collect();

    // A route that does not line up with the path says nothing about it.
    if path_segments.len() != route_segments.len() {
        return path.to_string();
    }

    path_segments
        .iter()
        .zip(&route_segments)
        .map(|(segment, pattern)| {
            let parameter = pattern
                .strip_prefix('{')
                .and_then(|name| name.strip_suffix('}'));

            match parameter {
                Some(name) if is_secret_key(name) => MASK,
                _ => segment,
            }
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// `scheme://user:password@host` becomes `scheme://user:***@host`.
fn mask_url_passwords(text: &str) -> String {
    let mut masked = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(start) = rest.find("://") {
        let (before, after_scheme) = rest.split_at(start + 3);
        masked.push_str(before);

        // The part before the host ends at the first `/`, space, or quote.
        let authority_end = after_scheme
            .find(|character: char| {
                character == '/'
                    || character.is_whitespace()
                    || character == '"'
                    || character == '\''
            })
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];

        match authority
            .rfind('@')
            .and_then(|at| Some((at, authority[..at].find(':')?)))
        {
            Some((at, colon)) => {
                masked.push_str(&authority[..=colon]);
                masked.push_str(MASK);
                masked.push_str(&authority[at..]);
            }
            None => masked.push_str(authority),
        }

        rest = &after_scheme[authority_end..];
    }

    masked.push_str(rest);
    masked
}

/// `Bearer abc.def` becomes `Bearer ***`.
fn mask_bearer_tokens(text: &str) -> String {
    let mut masked = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(start) = rest.find("Bearer ") {
        let (before, after) = rest.split_at(start + "Bearer ".len());
        masked.push_str(before);

        let token_end = after
            .find(|character: char| {
                character.is_whitespace()
                    || character == '"'
                    || character == '\''
                    || character == ','
            })
            .unwrap_or(after.len());

        if token_end > 0 {
            masked.push_str(MASK);
        }

        rest = &after[token_end..];
    }

    masked.push_str(rest);
    masked
}

/// Whether `text` matches `pattern`, where `*` stands for any run of
/// characters, as Laravel's `Str::is` matches the PHP SDK's patterns.
fn matches(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or("");

    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };

    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        // No `*` at all: the whole text has to be the pattern.
        return rest.is_empty();
    };

    for part in middle {
        match rest.find(part) {
            Some(position) => rest = &rest[position + part.len()..],
            None => return false,
        }
    }

    rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn matches_like_the_php_sdk() {
        assert!(matches("*password*", "password"));
        assert!(matches("*password*", "password_confirmation"));
        assert!(matches("*password*", "current_password"));
        assert!(matches("cardtoken", "cardtoken"));
        assert!(!matches("cardtoken", "cardtoken2"));
        assert!(!matches("*password*", "pass"));
        assert!(matches("a*b*c", "a-x-b-y-c"));
        assert!(!matches("a*b*c", "a-x-c-y-b"));
    }

    #[test]
    fn finds_secret_keys_whatever_their_case() {
        for key in [
            "Authorization",
            "Cookie",
            "set-cookie",
            "X-CSRF-TOKEN",
            "x-api-key",
            "api_secret",
            "PASSWORD",
            "cardToken",
            "email",
        ] {
            assert!(is_secret_key(key), "{key} should be masked");
        }

        for key in ["accept", "user-agent", "tenant", "order_id", "x-request-id"] {
            assert!(!is_secret_key(key), "{key} should not be masked");
        }
    }

    #[test]
    fn masks_at_any_depth() {
        let masked = mask_value(json!({
            "tenant": "acme",
            "headers": { "authorization": "Bearer abc", "accept": "text/html" },
            "form": [{ "password": "hunter2", "amount": 5 }],
            "user": { "token": { "nested": "still a secret" } },
        }));

        assert_eq!(
            masked,
            json!({
                "tenant": "acme",
                "headers": { "authorization": "***", "accept": "text/html" },
                "form": [{ "password": "***", "amount": 5 }],
                "user": { "token": "***" },
            })
        );
    }

    #[test]
    fn masks_secret_query_parameters() {
        assert_eq!(
            mask_query("https://shop.test/reset?token=abc123&page=2"),
            "https://shop.test/reset?token=***&page=2"
        );
        assert_eq!(
            mask_query("/download?expires=1796213355&signature=a353972d#top"),
            "/download?expires=1796213355&signature=***#top"
        );
        assert_eq!(mask_query("/orders?page=2&flag"), "/orders?page=2&flag");
        assert_eq!(mask_query("/orders"), "/orders");
    }

    #[test]
    fn masks_secret_route_parameters() {
        assert_eq!(
            mask_route_parameters("/reset-password/8f2c", "/reset-password/{token}"),
            "/reset-password/***"
        );
        assert_eq!(
            mask_route_parameters("/orders/42/ship", "/orders/{order}/ship"),
            "/orders/42/ship"
        );
        assert_eq!(mask_route_parameters("/a/b/c", "/a/{token}"), "/a/b/c");
    }

    #[test]
    fn masks_passwords_in_urls_and_bearer_tokens_in_text() {
        assert_eq!(
            mask_text("can't connect to postgres://app:s3cr3t@db.internal:5432/app (timed out)"),
            "can't connect to postgres://app:***@db.internal:5432/app (timed out)"
        );
        assert_eq!(
            mask_text("sent Authorization: Bearer eyJhbGciOi.payload.signature, got 401"),
            "sent Authorization: Bearer ***, got 401"
        );
        assert_eq!(
            mask_text("https://example.com/path?q=1"),
            "https://example.com/path?q=1"
        );
        assert_eq!(mask_text("redis://cache:6379"), "redis://cache:6379");
        assert_eq!(mask_text("no urls here ://"), "no urls here ://");
        assert_eq!(
            mask_text("ünïcode://ü:ß@höst/ok"),
            "ünïcode://ü:***@höst/ok"
        );
    }

    #[test]
    fn masks_secrets_written_as_key_and_value_in_text() {
        assert_eq!(
            mask_text("Suite secret leak [rs1] password=hunter2 api_key=sk_live_4242"),
            "Suite secret leak [rs1] password=*** api_key=***"
        );
        assert_eq!(
            mask_text("retry=3 token=abc, page=2"),
            "retry=3 token=***, page=2"
        );
        assert_eq!(mask_text("a == b and x=1"), "a == b and x=1");
        assert_eq!(
            mask_text("=leading and trailing="),
            "=leading and trailing="
        );
        assert_eq!(mask_text("pässwörd=ü secret=ß"), "pässwörd=ü secret=***");
    }
}
