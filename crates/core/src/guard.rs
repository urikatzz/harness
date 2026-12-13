//! Content guardrails: secrets and PII are replaced with `[REDACTED:<kind>]` before text reaches
//! the model (user messages, tool results) and before a model reply is kept or acted on.
//!
//! Built-in secret patterns are always on. Built-in PII patterns (email, phone, card number) are on
//! unless `"redact_pii": false`. Companies add their own with `"redact_patterns": {"kind": "regex"}`;
//! a pattern with a group named `v` redacts only that group, so `password = hunter22` keeps its key.

use crate::error::{Error, Result};
use regex::{Captures, Regex};
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// One rule: what it is called in the marker, and what it matches.
#[derive(Clone)]
struct Rule {
    kind: String,
    regex: Regex,
    /// Extra check on a match; e.g. the Luhn sum for card numbers.
    accept: fn(&str) -> bool,
}

/// Replaces sensitive text with markers. Cheap to clone: regexes share their compiled form.
#[derive(Clone)]
pub struct Redactor {
    rules: Vec<Rule>,
}

/// Which kinds were redacted, and how many times each.
pub type Found = BTreeMap<String, usize>;

const SECRETS: &[(&str, &str)] = &[
    ("private_key", r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----"),
    ("aws_key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
    ("github_token", r"\b(?:gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{22,})\b"),
    ("api_key", r"\bsk-(?:ant-|proj-)?[A-Za-z0-9_\-]{20,}"),
    ("slack_token", r"\bxox[abprs]-[A-Za-z0-9-]{10,}"),
    ("google_api_key", r"\bAIza[0-9A-Za-z_\-]{35}"),
    ("jwt", r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}"),
    ("password", r#"(?i)(?:\b|_)(?:password|passwd|pwd|secret|api_?key|access_?token|auth_?token)\b["']?\s*[:=]\s*["']?(?P<v>[^\s"',;]{8,})"#),
];

const PII: &[(&str, &str)] = &[
    ("email", r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}\b"),
    // International format only: bare digit runs are too often IDs, versions or line numbers.
    ("phone", r"\+\d{1,3}[ .-]?\(?\d{1,4}\)?(?:[ .-]?\d{2,4}){2,4}\b"),
    ("card_number", r"\b\d(?:[ -]?\d){12,18}\b"),
];

fn always(_: &str) -> bool { true }

/// The Luhn check every payment card number passes; filters out most random digit runs.
fn luhn(text: &str) -> bool {
    let digits: Vec<u32> = text.chars().filter_map(|c| c.to_digit(10)).collect();
    let sum: u32 = digits.iter().rev().enumerate()
        .map(|(i, &d)| if i % 2 == 1 { let x = d * 2; if x > 9 { x - 9 } else { x } } else { d })
        .sum();
    sum.is_multiple_of(10)
}

fn builtin(table: &[(&str, &str)]) -> Vec<Rule> {
    table.iter().map(|(kind, pattern)| Rule {
        kind: (*kind).into(),
        regex: Regex::new(pattern).expect("built-in pattern"),
        accept: if *kind == "card_number" { luhn } else { always },
    }).collect()
}

fn secrets() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| builtin(SECRETS))
}

fn pii() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| builtin(PII))
}

impl Default for Redactor {
    /// Every built-in rule, nothing custom.
    fn default() -> Self {
        Self::new(true, &BTreeMap::new()).expect("built-in rules")
    }
}

impl Redactor {
    /// Built-in secret rules, PII rules if `pii`, then the custom ones. Bad custom rules are config errors.
    pub fn new(pii_rules: bool, custom: &BTreeMap<String, String>) -> Result<Self> {
        let mut rules = secrets().to_vec();
        if pii_rules { rules.extend_from_slice(pii()); }
        for (kind, pattern) in custom {
            if kind.is_empty() || !kind.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                return Err(Error::config(format!("redact_patterns: name `{kind}` must be letters, digits or _")));
            }
            let regex = Regex::new(pattern).map_err(|e| Error::config(format!("redact_patterns.{kind}: {e}")))?;
            if regex.is_match("") {
                return Err(Error::config(format!("redact_patterns.{kind}: pattern matches empty text")));
            }
            rules.push(Rule { kind: kind.clone(), regex, accept: always });
        }
        Ok(Redactor { rules })
    }

    /// The text with every match replaced, and what was found. Running it twice changes nothing more.
    pub fn redact(&self, text: &str) -> (String, Found) {
        let mut found = Found::new();
        let mut out = text.to_string();
        for rule in &self.rules {
            // Cheap pre-check: most text matches no rule, so skip the copy.
            if !rule.regex.is_match(&out) { continue; }
            let replaced = rule.regex.replace_all(&out, |caps: &Captures| {
                let whole = caps.get(0).expect("match").as_str();
                let target = caps.name("v").map_or(whole, |v| v.as_str());
                if !(rule.accept)(target) { return whole.to_string(); }
                *found.entry(rule.kind.clone()).or_default() += 1;
                let marker = format!("[REDACTED:{}]", rule.kind);
                match caps.name("v") {
                    Some(v) => {
                        let start = v.start() - caps.get(0).expect("match").start();
                        format!("{}{marker}{}", &whole[..start], &whole[start + v.len()..])
                    }
                    None => marker,
                }
            }).into_owned();
            out = replaced;
        }
        (out, found)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact(text: &str) -> String { Redactor::default().redact(text).0 }

    #[test]
    fn secrets_are_replaced_with_their_kind() {
        assert_eq!(redact("key AKIAABCDEFGHIJKLMNOP here"), "key [REDACTED:aws_key] here");
        assert_eq!(redact("export OPENAI=sk-proj-abcdefghijklmnopqrstuvwx"), "export OPENAI=[REDACTED:api_key]");
        assert_eq!(redact(&format!("t=ghp_{}", "a".repeat(36))), "t=[REDACTED:github_token]");
        assert_eq!(redact("-----BEGIN RSA PRIVATE KEY-----\nMIIE\nabc\n-----END RSA PRIVATE KEY-----"), "[REDACTED:private_key]");
    }

    #[test]
    fn password_assignments_keep_their_key() {
        assert_eq!(redact("DB_PASSWORD=hunter2222"), "DB_PASSWORD=[REDACTED:password]");
        assert_eq!(redact(r#""password": "correcthorse""#), r#""password": "[REDACTED:password]""#);
        // Too short to be a real value, e.g. code reading a variable.
        assert_eq!(redact("password = pw"), "password = pw");
    }

    #[test]
    fn pii_is_redacted_unless_turned_off() {
        assert_eq!(redact("mail dana@example.co.uk or +1 415 555 0123"), "mail [REDACTED:email] or [REDACTED:phone]");
        assert_eq!(redact("card 4111 1111 1111 1111"), "card [REDACTED:card_number]");
        // Fails Luhn, so it is just a number.
        assert_eq!(redact("id 4111111111111112"), "id 4111111111111112");
        let off = Redactor::new(false, &BTreeMap::new()).unwrap();
        assert_eq!(off.redact("dana@example.com").0, "dana@example.com");
        assert_eq!(off.redact("AKIAABCDEFGHIJKLMNOP").0, "[REDACTED:aws_key]");
    }

    #[test]
    fn reports_what_it_found_and_is_idempotent() {
        let r = Redactor::default();
        let (once, found) = r.redact("a@b.io c@d.io AKIAABCDEFGHIJKLMNOP");
        assert_eq!(found, Found::from([("email".into(), 2), ("aws_key".into(), 1)]));
        let (twice, again) = r.redact(&once);
        assert_eq!(twice, once);
        assert!(again.is_empty());
    }

    #[test]
    fn custom_patterns_are_checked() {
        let custom = BTreeMap::from([("ticket".to_string(), r"ACME-\d{4}".to_string())]);
        let r = Redactor::new(true, &custom).unwrap();
        assert_eq!(r.redact("see ACME-1234").0, "see [REDACTED:ticket]");
        for (name, pattern) in [("bad name", "x"), ("x", "("), ("x", "a*")] {
            let custom = BTreeMap::from([(name.to_string(), pattern.to_string())]);
            assert!(Redactor::new(true, &custom).is_err(), "{name} {pattern}");
        }
    }

    #[test]
    fn plain_text_is_untouched() {
        let text = "fn main() { let x = 1234; println!(\"v1.2.3 on line 42\"); }";
        assert_eq!(redact(text), text);
    }
}
