//! The secret check before upload (vcs.md section 7, "Secrets"): known token formats plus
//! high-entropy assignments. A match holds the save with `secret_suspected`; a repo allowlist
//! of paths and fingerprints settles false positives once for everyone.
//!
//! The check reads bytes once, front to back. Known formats are found by their fixed prefix
//! (a 256-entry table says which bytes can start one), so the cost is one table lookup per
//! byte plus a little work per line that has an assignment.

use std::{collections::BTreeSet, fmt, path::Path};

use javelin_model::RepoPath;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

use crate::{
    Error,
    ignore::{Glob, config_error, read_config},
};

/// The repo's allowlist file, at the Layer root.
pub const ALLOWLIST: &str = ".javelinsecrets";

/// Files whose first 8 KiB hold a NUL byte are binary and are not checked.
const BINARY_SNIFF: usize = 8 * 1024;

/// Names one suspected secret without storing it: the first 16 bytes of the SHA-256 of the
/// rule name and the matched bytes. The allowlist lists these.
#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct Fingerprint([u8; 16]);

impl Fingerprint {
    fn of(rule: &str, secret: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(rule.as_bytes());
        hasher.update([0]);
        hasher.update(secret);
        let digest = hasher.finalize();
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&digest[..16]);
        Self(bytes)
    }

    pub fn parse(text: &str) -> Option<Self> {
        if text.len() != 32
            || !text
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return None;
        }
        let mut bytes = [0; 16];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
        }
        Some(Self(bytes))
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Fingerprint({self})")
    }
}

impl Serialize for Fingerprint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Fingerprint {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom("bad fingerprint"))
    }
}

/// One suspected secret.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Finding {
    /// Which format matched, such as `github_token` or `assignment`.
    pub rule: String,
    /// 1-based line.
    pub line: u32,
    pub fingerprint: Fingerprint,
}

#[derive(Clone, Copy)]
enum Chars {
    /// A-Z a-z 0-9
    Alnum,
    /// A-Z a-z 0-9 _
    Word,
    /// A-Z a-z 0-9 _ -
    Url64,
    /// A-Z 0-9
    Upper,
    /// 0-9 a-f
    LowerHex,
    /// 0-9 a-f A-F
    Hex,
    /// A-Z a-z 0-9 _ - /
    Path,
}

impl Chars {
    fn has(self, b: u8) -> bool {
        match self {
            Self::Alnum => b.is_ascii_alphanumeric(),
            Self::Word => b.is_ascii_alphanumeric() || b == b'_',
            Self::Url64 => b.is_ascii_alphanumeric() || b == b'_' || b == b'-',
            Self::Upper => b.is_ascii_uppercase() || b.is_ascii_digit(),
            Self::LowerHex => b.is_ascii_digit() || (b'a'..=b'f').contains(&b),
            Self::Hex => b.is_ascii_hexdigit(),
            Self::Path => b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'/',
        }
    }
}

/// A known token format: a fixed prefix, then `min..=max` characters of one class, ending at
/// a character outside the class.
struct Format {
    rule: &'static str,
    prefix: &'static [u8],
    chars: Chars,
    min: usize,
    max: usize,
    /// A substring the body must contain (OpenAI's legacy keys carry a fixed marker).
    marker: Option<&'static [u8]>,
}

const fn format(
    rule: &'static str,
    prefix: &'static [u8],
    chars: Chars,
    min: usize,
    max: usize,
) -> Format {
    Format {
        rule,
        prefix,
        chars,
        min,
        max,
        marker: None,
    }
}

const FORMATS: &[Format] = &[
    format("aws_access_key_id", b"AKIA", Chars::Upper, 16, 16),
    format("aws_access_key_id", b"ASIA", Chars::Upper, 16, 16),
    format("github_token", b"ghp_", Chars::Alnum, 36, 36),
    format("github_token", b"gho_", Chars::Alnum, 36, 36),
    format("github_token", b"ghu_", Chars::Alnum, 36, 36),
    format("github_token", b"ghs_", Chars::Alnum, 36, 36),
    format("github_token", b"ghr_", Chars::Alnum, 36, 36),
    format("github_pat", b"github_pat_", Chars::Word, 70, 100),
    format("gitlab_token", b"glpat-", Chars::Url64, 20, 64),
    format("slack_token", b"xoxb-", Chars::Url64, 20, 255),
    format("slack_token", b"xoxp-", Chars::Url64, 20, 255),
    format("slack_token", b"xoxa-", Chars::Url64, 20, 255),
    format("slack_token", b"xoxr-", Chars::Url64, 20, 255),
    format("slack_token", b"xoxs-", Chars::Url64, 20, 255),
    format("slack_token", b"xoxe-", Chars::Url64, 20, 255),
    format("slack_token", b"xapp-", Chars::Url64, 20, 255),
    format(
        "slack_webhook",
        b"https://hooks.slack.com/services/",
        Chars::Path,
        40,
        128,
    ),
    format("stripe_live_key", b"sk_live_", Chars::Alnum, 20, 255),
    format("stripe_live_key", b"rk_live_", Chars::Alnum, 20, 255),
    format("google_api_key", b"AIza", Chars::Url64, 35, 35),
    format("anthropic_key", b"sk-ant-", Chars::Url64, 32, 255),
    format("openai_key", b"sk-proj-", Chars::Url64, 40, 255),
    format("openai_key", b"sk-svcacct-", Chars::Url64, 40, 255),
    format("openai_key", b"sk-admin-", Chars::Url64, 40, 255),
    Format {
        marker: Some(b"T3BlbkFJ"),
        ..format("openai_key", b"sk-", Chars::Alnum, 48, 48)
    },
    format("npm_token", b"npm_", Chars::Alnum, 36, 36),
    format("pypi_token", b"pypi-AgEIcHlwaS5vcmc", Chars::Url64, 50, 400),
    format("twilio_key", b"SK", Chars::LowerHex, 32, 32),
    format("digitalocean_token", b"dop_v1_", Chars::LowerHex, 64, 64),
    format("digitalocean_token", b"doo_v1_", Chars::LowerHex, 64, 64),
    format("digitalocean_token", b"dor_v1_", Chars::LowerHex, 64, 64),
    format("shopify_token", b"shpat_", Chars::Hex, 32, 32),
    format("shopify_token", b"shpss_", Chars::Hex, 32, 32),
    format("shopify_token", b"shpca_", Chars::Hex, 32, 32),
    format("shopify_token", b"shppa_", Chars::Hex, 32, 32),
    format("square_token", b"sq0atp-", Chars::Url64, 22, 22),
    format("square_secret", b"sq0csp-", Chars::Url64, 43, 43),
    format("huggingface_token", b"hf_", Chars::Alnum, 34, 34),
    format("age_secret_key", b"AGE-SECRET-KEY-1", Chars::Upper, 58, 58),
];

/// Bytes that can start a match: the first byte of every prefix, plus the private-key,
/// SendGrid and JWT openers.
const STARTS: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < FORMATS.len() {
        table[FORMATS[i].prefix[0] as usize] = true;
        i += 1;
    }
    table[b'-' as usize] = true;
    table[b'S' as usize] = true;
    table[b'e' as usize] = true;
    table
};

/// The names an assignment's left side ends with when its value is a secret. Compared after
/// lowercasing and dropping everything but letters and digits, so `apiKey`, `API_KEY` and
/// `api-key` are one name.
const SECRET_NAMES: &[&[u8]] = &[
    b"password",
    b"passwd",
    b"pwd",
    b"secret",
    b"token",
    b"apikey",
    b"accesskey",
    b"secretkey",
    b"privatekey",
    b"signingkey",
    b"encryptionkey",
    b"masterkey",
    b"authkey",
    b"credential",
    b"credentials",
];

/// Values that say they are not real: documentation and test stand-ins.
const PLACEHOLDERS: &[&[u8]] = &[
    b"example",
    b"sample",
    b"placeholder",
    b"changeme",
    b"dummy",
    b"redacted",
    b"your",
    b"xxxx",
    b"test",
    b"fake",
];

/// Checks one file's bytes. Binary files are not checked.
pub fn check(bytes: &[u8]) -> Vec<Finding> {
    let mut findings = Vec::new();
    if bytes[..bytes.len().min(BINARY_SNIFF)].contains(&0) {
        return findings;
    }
    let mut line_no = 1u32;
    let mut start = 0;
    while start <= bytes.len() {
        let end = bytes[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |at| start + at);
        let line = &bytes[start..end];
        check_tokens(bytes, start, line, line_no, &mut findings);
        if line.contains(&b'=') || line.contains(&b':') {
            check_assignments(line, line_no, &mut findings);
        }
        line_no += 1;
        start = end + 1;
    }
    findings.sort_by_key(|a| (a.line, a.fingerprint));
    findings.dedup();
    findings
}

fn boundary_before(line: &[u8], at: usize) -> bool {
    at == 0 || !line[at - 1].is_ascii_alphanumeric()
}

fn check_tokens(
    whole: &[u8],
    line_start: usize,
    line: &[u8],
    line_no: u32,
    findings: &mut Vec<Finding>,
) {
    let mut found = |rule: &str, secret: &[u8]| {
        findings.push(Finding {
            rule: rule.to_owned(),
            line: line_no,
            fingerprint: Fingerprint::of(rule, secret),
        });
    };
    let mut i = 0;
    while i < line.len() {
        let b = line[i];
        if !STARTS[b as usize] || !boundary_before(line, i) {
            i += 1;
            continue;
        }
        let rest = &line[i..];
        let mut matched = 0;
        for format in FORMATS {
            if !rest.starts_with(format.prefix) {
                continue;
            }
            let body = &rest[format.prefix.len()..];
            let count = body
                .iter()
                .take(format.max + 1)
                .take_while(|&&c| format.chars.has(c))
                .count();
            if count < format.min || count > format.max {
                continue;
            }
            let body = &body[..count];
            if format.marker.is_some_and(|marker| !contains(body, marker)) || placeholder(body) {
                continue;
            }
            found(format.rule, &rest[..format.prefix.len() + count]);
            matched = format.prefix.len() + count;
            break;
        }
        if matched == 0 {
            matched = special(whole, line_start + i, rest, &mut found);
        }
        i += matched.max(1);
    }
}

/// Formats that aren't a prefix plus one class: private-key blocks, SendGrid keys, JWTs.
/// Returns how many bytes of the line it consumed (0: no match).
fn special(whole: &[u8], at: usize, rest: &[u8], found: &mut impl FnMut(&str, &[u8])) -> usize {
    if rest.starts_with(b"-----BEGIN ") {
        let header = rest;
        if !contains(header, b"PRIVATE KEY-----") {
            return 0;
        }
        // A real key has its base64 body on the following lines; a mention in prose doesn't.
        let after = &whole[(at + header.len()).min(whole.len())..];
        let body: Vec<u8> = after
            .iter()
            .copied()
            .take(4096)
            .take_while(|&b| b != b'-')
            .filter(|b| b.is_ascii_alphanumeric() || *b == b'+' || *b == b'/' || *b == b'=')
            .take(64)
            .collect();
        if body.len() >= 40 && !placeholder(&body) {
            found("private_key", &body);
            return header.len();
        }
        return 0;
    }
    if rest.starts_with(b"SG.") {
        let body = &rest[3..];
        let first = body.iter().take_while(|&&c| Chars::Url64.has(c)).count();
        if first == 22 && body.get(22) == Some(&b'.') {
            let second = body[23..]
                .iter()
                .take_while(|&&c| Chars::Url64.has(c))
                .count();
            if second == 43 && !placeholder(&body[..66]) {
                found("sendgrid_key", &rest[..69]);
                return 69;
            }
        }
        return 0;
    }
    if rest.starts_with(b"eyJ") {
        // header.payload.signature, each base64url; the payload is JSON too.
        let mut end = 0;
        let mut parts = [0usize; 3];
        for (n, part) in parts.iter_mut().enumerate() {
            let len = rest[end..]
                .iter()
                .take_while(|&&c| Chars::Url64.has(c))
                .count();
            *part = len;
            end += len;
            if n < 2 {
                if rest.get(end) != Some(&b'.') {
                    return 0;
                }
                end += 1;
            }
        }
        if parts[0] >= 10
            && parts[1] >= 10
            && rest[parts[0] + 1..].starts_with(b"eyJ")
            && parts[2] >= 16
        {
            found("jwt", &rest[..end]);
            return end;
        }
    }
    0
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn placeholder(value: &[u8]) -> bool {
    let lower = value.to_ascii_lowercase();
    if PLACEHOLDERS.iter().any(|word| contains(&lower, word)) {
        return true;
    }
    // Real tokens are random: a value made of a handful of characters is a stand-in.
    let mut seen = [false; 256];
    let distinct = value
        .iter()
        .filter(|&&b| !std::mem::replace(&mut seen[b as usize], true))
        .count();
    distinct < 8.min(value.len() / 3).max(4)
}

/// Shannon entropy in bits per byte.
fn entropy(value: &[u8]) -> f64 {
    let mut counts = [0u32; 256];
    for &b in value {
        counts[b as usize] += 1;
    }
    let len = value.len() as f64;
    counts
        .iter()
        .filter(|&&n| n > 0)
        .map(|&n| {
            let p = n as f64 / len;
            -p * p.log2()
        })
        .sum()
}

fn secret_name(name: &[u8]) -> bool {
    let norm: Vec<u8> = name
        .iter()
        .filter(|b| b.is_ascii_alphanumeric())
        .map(|b| b.to_ascii_lowercase())
        .collect();
    SECRET_NAMES.iter().any(|word| norm.ends_with(word))
}

fn value_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"+/=_-.~!@#%^&*?|".contains(&b)
}

/// `name = "value"`, `name: value`, `"name": "value"`, `name := value`, `name => value`, where
/// the name says secret and the value is long, random-looking and not a placeholder or an
/// expression.
fn check_assignments(line: &[u8], line_no: u32, findings: &mut Vec<Finding>) {
    for (op, &b) in line.iter().enumerate() {
        if b != b'=' && b != b':' {
            continue;
        }
        let prev = op.checked_sub(1).map(|i| line[i]);
        let next = line.get(op + 1).copied();
        // Comparisons and paths, not assignments.
        if b == b'='
            && (matches!(prev, Some(b'=' | b'!' | b'<' | b'>' | b':')) || next == Some(b'='))
        {
            continue;
        }
        if b == b':' && (next == Some(b':') || prev == Some(b':')) {
            continue;
        }
        // The name: back over spaces and one closing quote, then identifier characters.
        let mut end = op;
        while end > 0 && line[end - 1] == b' ' {
            end -= 1;
        }
        if end > 0 && matches!(line[end - 1], b'"' | b'\'' | b'\x60') {
            end -= 1;
        }
        let mut start = end;
        while start > 0
            && (line[start - 1].is_ascii_alphanumeric()
                || matches!(line[start - 1], b'_' | b'-' | b'.'))
        {
            start -= 1;
        }
        if start == end || !secret_name(&line[start..end]) {
            continue;
        }
        // The value: past the operator's tail and spaces, inside quotes or up to a delimiter.
        let mut at = op + 1;
        while at < line.len() && matches!(line[at], b'=' | b'>' | b' ' | b'\t') {
            at += 1;
        }
        let quote = line
            .get(at)
            .copied()
            .filter(|q| matches!(q, b'"' | b'\'' | b'\x60'));
        if quote.is_some() {
            at += 1;
        }
        let value_end = match quote {
            Some(q) => match line[at..].iter().position(|&c| c == q) {
                Some(len) => at + len,
                None => continue,
            },
            None => {
                at + line[at..]
                    .iter()
                    .take_while(|&&c| !matches!(c, b' ' | b'\t' | b',' | b';' | b'\r'))
                    .count()
            }
        };
        let value = &line[at..value_end];
        if value.len() < 16
            || value.len() > 512
            || !value.iter().all(|&c| value_char(c))
            || !value.iter().any(|c| c.is_ascii_digit())
            || !value.iter().any(|c| c.is_ascii_alphabetic())
            || placeholder(value)
            || entropy(value) < 3.5
        {
            continue;
        }
        findings.push(Finding {
            rule: "assignment".to_owned(),
            line: line_no,
            fingerprint: Fingerprint::of("assignment", value),
        });
    }
}

/// The repo's allowlist: paths whose files are never checked (fixtures, minified bundles) and
/// fingerprints of findings settled as false positives.
#[derive(Clone, Debug, Default)]
pub struct Allowlist {
    paths: Vec<(Glob, bool)>,
    fingerprints: BTreeSet<Fingerprint>,
}

impl Allowlist {
    /// One entry per line: `path <pattern>` (the `.javelinignore` pattern syntax; a trailing `/`
    /// allows a whole folder) or `fingerprint <32 hex digits>`. `#` starts a comment.
    pub fn parse(text: &str) -> Result<Self, Error> {
        if text.len() > crate::ignore::LIMIT {
            return Err(config_error(ALLOWLIST, 0, "is over 64 KiB"));
        }
        let mut list = Self::default();
        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let bad = |why: &str| config_error(ALLOWLIST, number + 1, why);
            match line.split_once(' ') {
                Some(("path", pattern)) => {
                    let pattern = pattern.trim();
                    let (dir, pattern) = match pattern.strip_suffix('/') {
                        Some(rest) => (true, rest),
                        None => (false, pattern),
                    };
                    list.paths
                        .push((Glob::parse(pattern).map_err(|why| bad(&why))?, dir));
                }
                Some(("fingerprint", hex)) => {
                    list.fingerprints.insert(
                        Fingerprint::parse(hex.trim())
                            .ok_or_else(|| bad("has a bad fingerprint"))?,
                    );
                }
                _ => return Err(bad("must start with \"path \" or \"fingerprint \"")),
            }
        }
        Ok(list)
    }

    /// Reads the Layer's own `.javelinsecrets`; none means an empty list.
    pub fn load(folder: &Path) -> Result<Self, Error> {
        match read_config(folder, ALLOWLIST)? {
            Some(text) => Self::parse(&text),
            None => Ok(Self::default()),
        }
    }

    /// True when the path, or a folder above it, is listed.
    pub fn allows_path(&self, path: &RepoPath) -> bool {
        self.paths.iter().any(|(glob, dir)| {
            (!dir && glob.matches(path)) || path.ancestors().any(|folder| glob.matches(&folder))
        })
    }

    pub fn allows(&self, fingerprint: &Fingerprint) -> bool {
        self.fingerprints.contains(fingerprint)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Deterministic random-looking text from one alphabet, so no real-looking secret is ever
    /// written into this source file (and none trips a host's push protection).
    pub(crate) fn random(alphabet: &[u8], len: usize, seed: u64) -> String {
        let mut state = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407)
            | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                alphabet[(state % alphabet.len() as u64) as usize] as char
            })
            .collect()
    }

    pub(crate) const ALNUM: &[u8] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    const UPPER: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    const URL64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    const HEX: &[u8] = b"0123456789abcdef";

    /// A GitHub-format token, for other modules' tests.
    pub(crate) fn github_token(seed: u64) -> String {
        ["gh", "p_", &random(ALNUM, 36, seed)].concat()
    }

    fn real_tokens() -> Vec<(&'static str, String)> {
        let join = |parts: &[&str]| parts.concat();
        vec![
            (
                "aws_access_key_id",
                join(&["AK", "IA", &random(UPPER, 16, 1)]),
            ),
            ("github_token", join(&["gh", "p_", &random(ALNUM, 36, 2)])),
            ("github_token", join(&["gh", "s_", &random(ALNUM, 36, 3)])),
            (
                "github_pat",
                join(&[
                    "github",
                    "_pat_",
                    &random(ALNUM, 22, 4),
                    "_",
                    &random(ALNUM, 59, 5),
                ]),
            ),
            ("gitlab_token", join(&["gl", "pat-", &random(URL64, 20, 6)])),
            (
                "slack_token",
                join(&[
                    "xo",
                    "xb-",
                    &random(HEX, 12, 7),
                    "-",
                    &random(HEX, 13, 8),
                    "-",
                    &random(ALNUM, 24, 9),
                ]),
            ),
            (
                "slack_webhook",
                join(&[
                    "https://hooks.",
                    "slack.com/services/T",
                    &random(UPPER, 10, 10),
                    "/B",
                    &random(UPPER, 10, 11),
                    "/",
                    &random(ALNUM, 24, 12),
                ]),
            ),
            (
                "stripe_live_key",
                join(&["sk", "_live_", &random(ALNUM, 24, 13)]),
            ),
            (
                "google_api_key",
                join(&["AI", "za", &random(URL64, 35, 14)]),
            ),
            (
                "anthropic_key",
                join(&["sk-", "ant-api03-", &random(URL64, 80, 15)]),
            ),
            (
                "openai_key",
                join(&["sk-", "proj-", &random(URL64, 64, 16)]),
            ),
            (
                "openai_key",
                join(&[
                    "sk-",
                    &random(ALNUM, 20, 17),
                    "T3Blbk",
                    "FJ",
                    &random(ALNUM, 20, 18),
                ]),
            ),
            ("npm_token", join(&["np", "m_", &random(ALNUM, 36, 19)])),
            (
                "pypi_token",
                join(&["pypi-", "AgEIcHlwaS5vcmc", &random(URL64, 60, 20)]),
            ),
            ("twilio_key", join(&["S", "K", &random(HEX, 32, 21)])),
            (
                "digitalocean_token",
                join(&["do", "p_v1_", &random(HEX, 64, 22)]),
            ),
            ("shopify_token", join(&["sh", "pat_", &random(HEX, 32, 23)])),
            (
                "square_secret",
                join(&["sq0", "csp-", &random(URL64, 43, 24)]),
            ),
            (
                "huggingface_token",
                join(&["h", "f_", &random(ALNUM, 34, 25)]),
            ),
            (
                "age_secret_key",
                join(&["AGE-", "SECRET-KEY-1", &random(UPPER, 58, 26)]),
            ),
            (
                "sendgrid_key",
                join(&[
                    "S",
                    "G.",
                    &random(URL64, 22, 27),
                    ".",
                    &random(URL64, 43, 28),
                ]),
            ),
            (
                "jwt",
                join(&[
                    "ey",
                    "JhbGciOiJIUzI1NiJ9.",
                    "ey",
                    "J",
                    &random(URL64, 40, 29),
                    ".",
                    &random(URL64, 43, 30),
                ]),
            ),
            (
                "private_key",
                join(&[
                    "-----BEGIN RSA ",
                    "PRIVATE KEY-----\n",
                    &random(ALNUM, 64, 31),
                    "\n",
                    &random(ALNUM, 64, 32),
                    "\n-----END RSA PRIVATE KEY-----",
                ]),
            ),
            (
                "assignment",
                join(&["DB_PASS", "WORD = \"", &random(ALNUM, 24, 33), "\""]),
            ),
            (
                "assignment",
                join(&["\"client_", "secret\": \"", &random(ALNUM, 32, 34), "\""]),
            ),
            ("assignment", join(&["apiKey: ", &random(ALNUM, 28, 35)])),
        ]
    }

    #[test]
    fn real_token_formats_are_found_in_context() {
        for (rule, token) in real_tokens() {
            let text = if rule == "assignment" || rule == "private_key" {
                format!("line one\n{token}\nlast\n")
            } else {
                format!("line one\n  config = {{ value: {token} }}\nlast\n")
            };
            let findings = check(text.as_bytes());
            assert!(
                findings.iter().any(|f| f.rule == rule && f.line == 2),
                "{rule}: {token:?} gave {findings:?}"
            );
        }
    }

    #[test]
    fn look_alikes_pass() {
        let aws_doc = ["AK", "IAIOSFODNN7", "EXAMPLE"].concat();
        let cases = [
            "let x = 1;\nfn main() { println!(\"hello\"); }".to_owned(),
            format!("key = {aws_doc}"),
            ["gh", "p_short"].concat(),
            ["gh", "p_", &"x".repeat(36)].concat(),
            ["sk", "_test_", &random(ALNUM, 24, 40)].concat(),
            "-----BEGIN PUBLIC KEY-----\nMIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEA".to_owned(),
            "-----BEGIN CERTIFICATE-----\nMIIDdzCCAl+gAwIBAgIEAgAAuTANBgkqhkiG9w0BAQUFADBa"
                .to_owned(),
            "Paste your -----BEGIN RSA PRIVATE KEY----- block here.".to_owned(),
            "password = \"changeme\"".to_owned(),
            "password = \"hunter2\"".to_owned(),
            "api_key = os.environ[\"API_KEY\"]".to_owned(),
            "token: ${{ secrets.TOKEN }}".to_owned(),
            "secret = process.env.SECRET_VALUE_FROM_ENV".to_owned(),
            "secret = \"<your-secret-here-0000>\"".to_owned(),
            "password = getPassword(user, 12345678901234)".to_owned(),
            "id = \"550e8400-e29b-41d4-a716-446655440000\"".to_owned(),
            "\"integrity\": \"sha512-Kq5sNclPz7QV2+lfQIuK5TlNSydIRx0nqs8PRV6d2xJ8VhTyq5TlNSyd\""
                .to_owned(),
            "max_tokens = 4096".to_owned(),
            "tokenizer = \"bert-base-uncased-2023\"".to_owned(),
            format!("commit_sha = \"{}\"", random(HEX, 40, 41)),
            "if password == \"aB3dE5gH7jK9mN1pQ2\" {".to_owned(),
            "pwd = \"aaaaaaaaaaaaaaaaaaaa1\"".to_owned(),
            ["xo", "xb-your-token-here"].concat(),
            ["AI", "za-short"].concat(),
            "eyJhbGciOiJub25lIn0.eyJzdWIiOiIxMjM0In0.".to_owned(),
        ];
        for text in cases {
            assert_eq!(check(text.as_bytes()), [], "{text:?}");
        }
        let mut binary = vec![0u8; 16];
        binary.extend(real_tokens()[1].1.as_bytes());
        assert_eq!(check(&binary), []);
    }

    #[test]
    fn a_token_glued_to_letters_is_not_a_token() {
        let token = github_token(50);
        assert_eq!(check(format!("x{token}").as_bytes()), []);
        assert_eq!(check(format!("{token}x").as_bytes()), []);
        assert_eq!(check(format!("\"{token}\"").as_bytes()).len(), 1);
    }

    #[test]
    fn fingerprints_are_stable_and_name_the_secret_not_the_place() {
        let token = ["np", "m_", &random(ALNUM, 36, 60)].concat();
        let a = check(format!("a\n{token}\n").as_bytes());
        let b = check(format!("x = 1\ny = 2\n\"{token}\"").as_bytes());
        assert_eq!(a[0].fingerprint, b[0].fingerprint);
        assert_eq!(
            Fingerprint::parse(&a[0].fingerprint.to_string()),
            Some(a[0].fingerprint)
        );
        let other = check(["np", "m_", &random(ALNUM, 36, 61)].concat().as_bytes());
        assert_ne!(a[0].fingerprint, other[0].fingerprint);
    }

    #[test]
    fn the_allowlist_settles_paths_and_fingerprints() {
        let token = ["gh", "o_", &random(ALNUM, 36, 70)].concat();
        let finding = check(token.as_bytes()).remove(0);
        let list = Allowlist::parse(&format!(
            "# fixtures\npath tests/fixtures/\npath *.min.js\nfingerprint {}\n",
            finding.fingerprint
        ))
        .unwrap();
        let p = |s: &str| RepoPath::parse(s).unwrap();
        assert!(list.allows_path(&p("tests/fixtures/keys/a.txt")));
        assert!(list.allows_path(&p("web/app.min.js")));
        assert!(!list.allows_path(&p("tests/fixtures.rs")));
        assert!(!list.allows_path(&p("src/main.rs")));
        assert!(list.allows(&finding.fingerprint));
        assert!(!list.allows(
            &check(["gh", "o_", &random(ALNUM, 36, 71)].concat().as_bytes())[0].fingerprint
        ));
        assert!(Allowlist::parse("fingerprint nothex\n").is_err());
        assert!(Allowlist::parse("ignore this\n").is_err());
    }
}
