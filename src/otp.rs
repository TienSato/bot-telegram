//! OTP extraction compatible with the original bot's ordering and exclusions.
//! Context matches accept actual code tokens, not the original greedy phrases
//! such as "Your code is" or "123456 is va".
use std::{collections::HashSet, sync::LazyLock};

use regex::Regex;

use super::Code;

const CODE_PATTERN: &str =
    r"\A(?:[A-Z]{1,3}-\d{4,8}|\d{3,4}[\s\-]\d{3,4}|[A-Z0-9]{6,8}|[A-Z]{4,8}|\d{4,8})";
static GENERAL_CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(CODE_PATTERN).unwrap());
static CONTEXT_CODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(&format!("(?i){CODE_PATTERN}")).unwrap());
static BRAND_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Z]{1,3}-").unwrap());
static YEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^20[2-9]\d$").unwrap());
static DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{1,2}[/\-]\d{1,2}(?:[/\-]\d{2,4})?$").unwrap());
static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d").unwrap());
static EXCLUSIONS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    // Original common-word exclusions, plus labels that are never an OTP by themselves.
    "below above email login verify click here link this that from your with have will been more about help view open like just back next step done sent note dear team best thank thanks free home page site account password update change reset enter submit confirm please hello welcome new sign inbox spam junk mail read unread reply forward delete draft http https www html text body head font size color width height style class href none auto true false null undefined code security verification confirmation otp"
        .split_whitespace().collect()
});
static NEGATIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)(?:(?:order|invoice|receipt|tracking)\s*(?:#|number|no\.?)\s*|unsubscribe|newsletter|subscription|marketing|invoice|bill|payment\s+confirmation|purchase|shipping|delivery|shipment|tracking)"
).unwrap()
});
static CONTEXTS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
    // Preserve v1's Vietnamese-before-English context priority.
    Regex::new(r"(?i)(?:ma\s+xac\s+nhan|ma\s+OTP|nhap\s+ma|ma\s+bao\s+mat|ma\s+xac\s+thuc|ma\s+dang\s+nhap|ma\s+cua\s+ban|su\s+dung\s+ma|mã\s+xác\s+nhận|mã\s+OTP|nhập\s+mã|mã\s+bảo\s+mật|mã\s+xác\s+thực|mã\s+đăng\s+nhập|mã\s+của\s+bạn|sử\s+dụng\s+mã)").unwrap(),
    Regex::new(r"(?i)(?:verification\s+code|security\s+code|confirmation\s+code|your\s+code\s+is|your\s+code:|one[- ]?time\s+(?:pass)?code|OTP|passcode|pin\s+code|access\s+code|sign[- ]?in\s+code|login\s+code|two[- ]?factor\s+code|2FA\s+code|temporary\s+(?:pass)?code|use\s+code|enter\s+code|enter\s+the\s+following\s+code)").unwrap(),
]
});
static REVERSE_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
    r"(?i)(?P<code>[A-Z]{1,3}-\d{4,8}|\d{3,4}[\s\-]\d{3,4}|[A-Z0-9]{6,8}|[A-Z]{4,8}|\d{4,8})\s+(?:is\s+your|la\s+ma|là\s+mã)\s+(?:verification|security|confirmation|one[- ]?time|OTP|login|sign[- ]?in|xac\s+nhan|xac\s+thuc|dang\s+nhap|xác\s+nhận|xác\s+thực|đăng\s+nhập)\s*(?:code|ma|mã)?"
).unwrap()
});
const KEYWORDS: &[&str] = &[
    "verification",
    "verify",
    "code",
    "otp",
    "one-time",
    "one time",
    "passcode",
    "pass code",
    "security code",
    "confirmation code",
    "sign-in",
    "sign in",
    "login code",
    "two-factor",
    "2fa",
    "xac nhan",
    "xac thuc",
    "ma otp",
    "ma bao mat",
    "dang nhap",
    "xác nhận",
    "xác thực",
    "mã otp",
    "mã bảo mật",
    "đăng nhập",
];

fn valid_code(value: &str) -> bool {
    let value = value.trim().to_lowercase();
    if EXCLUSIONS.contains(value.as_str()) || YEAR.is_match(&value) || DATE.is_match(&value) {
        return false;
    }
    let digits = DIGITS.find_iter(&value).count();
    if digits > 0 && !(4..=8).contains(&digits) && value.chars().all(char::is_numeric) {
        return false;
    }
    value
        .chars()
        .filter(|character| !matches!(character, '-' | ' '))
        .collect::<HashSet<_>>()
        .len()
        > 1
}
fn cleaned_code(value: &str) -> String {
    // v1 strips brand prefixes but preserves meaningful hyphens/spaces in split OTPs.
    BRAND_PREFIX.replace(value.trim(), "").trim().to_owned()
}
fn space(character: char) -> bool {
    character.is_whitespace() || matches!(character, '\u{1c}'..='\u{1f}')
}
fn preceding(character: char) -> bool {
    space(character) || matches!(character, ':' | '=' | '-' | '(' | '"' | '\'' | '”')
}
fn following(character: char) -> bool {
    space(character)
        || matches!(
            character,
            '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '"' | '\''
        )
}

struct Candidate<'a> {
    value: &'a str,
    start: usize,
    end: usize,
}
fn candidates<'a>(text: &'a str, pattern: &Regex) -> Vec<Candidate<'a>> {
    let mut results = Vec::new();
    let mut consumed = 0;
    for (start, _) in text.char_indices() {
        if start < consumed
            || text[..start]
                .chars()
                .next_back()
                .is_some_and(|character| !preceding(character))
        {
            continue;
        }
        let Some(matched) = pattern.find(&text[start..]) else {
            continue;
        };
        let end = start + matched.end();
        if text[end..]
            .chars()
            .next()
            .is_some_and(|character| !following(character))
        {
            continue;
        }
        results.push(Candidate {
            value: matched.as_str(),
            start,
            end,
        });
        consumed = end;
    }
    results
}
fn valid_context_code(candidate: &Candidate<'_>, prefix: &str) -> bool {
    if !valid_code(candidate.value) {
        return false;
    }
    if candidate
        .value
        .chars()
        .all(|character| character.is_ascii_alphabetic())
        && !candidate
            .value
            .chars()
            .all(|character| character.is_ascii_uppercase())
    {
        // Lowercase/mixed-case alphabetic OTPs are valid directly after a code
        // phrase; arbitrary prose later in the paragraph is not an OTP.
        let prefix = prefix
            .trim_matches(|character: char| space(character) || matches!(character, ':' | '='));
        let prefix = prefix
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        return matches!(
            prefix.as_str(),
            "" | "is" | "la" | "là" | "cua ban la" | "của bạn là"
        );
    }
    true
}

fn clean_html(value: &str) -> String {
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?is)<(?:script|style)\b[^>]*>.*?</(?:script|style)\s*>").unwrap()
    });
    static BLOCK: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?i)<br\s*/?>|<(?:p|div)[^>]*>").unwrap());
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]+>").unwrap());
    static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[ \t]+").unwrap());
    static LINES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").unwrap());
    let script = SCRIPT.replace_all(value, "");
    let blocks = BLOCK.replace_all(&script, "\n");
    let stripped = TAG.replace_all(&blocks, "");
    let entities = stripped
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let spaces = SPACES.replace_all(&entities, " ");
    LINES.replace_all(&spaces, "\n\n").trim().to_owned()
}

pub(super) fn find_best_code(subject: &str, body: &str) -> Option<Code> {
    if NEGATIVE.is_match(subject) {
        return None;
    }
    let full = format!("{subject}\n{}", clean_html(body));
    // A real code after a contextual phrase outranks an unrelated nearby number.
    for pattern in CONTEXTS.iter() {
        for keyword in pattern.find_iter(&full) {
            let window: String = full[keyword.end()..].chars().take(100).collect();
            for candidate in candidates(&window, &CONTEXT_CODE) {
                if valid_context_code(&candidate, &window[..candidate.start]) {
                    let context = format!("{}{}", keyword.as_str(), &window[..candidate.end]);
                    return Some(Code {
                        value: cleaned_code(candidate.value),
                        context: context.trim().chars().take(80).collect(),
                    });
                }
            }
        }
    }
    for captures in REVERSE_CONTEXT.captures_iter(&full) {
        let candidate = captures.name("code")?;
        if full[..candidate.start()]
            .chars()
            .next_back()
            .is_none_or(preceding)
            && valid_code(candidate.as_str())
        {
            return Some(Code {
                value: cleaned_code(candidate.as_str()),
                context: captures[0].trim().chars().take(80).collect(),
            });
        }
    }
    // Preserve v1's ordered-keyword search and codepoint-sized -50/+100 window.
    let lowercase = full.to_lowercase();
    for keyword in KEYWORDS {
        if let Some(position) = lowercase.find(keyword) {
            let position = lowercase[..position].chars().count();
            let start = position.saturating_sub(50);
            let end = position + keyword.chars().count() + 100;
            let window: String = full.chars().skip(start).take(end - start).collect();
            for candidate in candidates(&window, &GENERAL_CODE) {
                if valid_code(candidate.value) {
                    return Some(Code {
                        value: cleaned_code(candidate.value),
                        context: (*keyword).to_owned(),
                    });
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn agrees_with_original_python_reference_fixtures() {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("otp_v1_fixtures.json")).unwrap();
        for fixture in fixtures.as_array().unwrap() {
            let actual = find_best_code(
                fixture["subject"].as_str().unwrap(),
                fixture["body"].as_str().unwrap(),
            );
            assert_eq!(
                actual.as_ref().map(|code| code.value.as_str()),
                fixture["expected"].as_str(),
                "fixture {}",
                fixture["name"]
            );
            if let Some(code) = actual {
                assert!(!code.context.is_empty());
            }
        }
    }
    #[test]
    fn tightens_greedy_legacy_captures_to_actual_codes() {
        assert!(
            find_best_code("Verification code", "Open this message to read your code").is_none()
        );
        for (subject, body, value) in [
            ("Verification code", "Your code is 123456", "123456"),
            (
                "Verify your email",
                "Your verification code is G-123456",
                "123456",
            ),
            ("", "Verification code: 123456 is valid", "123456"),
            ("", "Ma xac nhan: 654321 co hieu luc", "654321"),
        ] {
            assert_eq!(find_best_code(subject, body).unwrap().value, value);
        }
    }
    #[test]
    fn contextual_priority_and_vietnamese_unicode_are_preserved() {
        assert_eq!(
            find_best_code("Verify 876543", "Your code is 123456")
                .unwrap()
                .value,
            "123456"
        );
        assert_eq!(
            find_best_code("Security code: 123456", "Ma xac nhan: 654321")
                .unwrap()
                .value,
            "654321"
        );
        assert_eq!(
            find_best_code("Mã xác nhận", "Mã OTP của bạn là 001234")
                .unwrap()
                .value,
            "001234"
        );
        assert!(find_best_code("Mã xác nhận", "Mã OTP của bạn là 000000").is_none());
    }
    #[test]
    fn active_html_content_and_link_queries_do_not_become_codes() {
        assert!(find_best_code("Verify","<script>Your code is 123456</script><a href='https://example.com/?code=654321'>Sign in</a>").is_none());
    }
}
