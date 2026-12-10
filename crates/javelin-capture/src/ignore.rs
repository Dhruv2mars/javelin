//! Ignore rules and holds for new paths (vcs.md section 7, "Ignore rules and holds").
//!
//! A path in the Layer's base version is always captured; nothing here is ever asked about
//! one. For a new path, the defaults below ignore outright what is never source (secrets in
//! .env files, OS junk, dependency and cache folders, declared warm folders) and hold what
//! is ambiguous (new dist/ and build/ folders, key and cert files). The repo's
//! `.javelinignore` comes after the defaults and can override any of them: the last rule that
//! matches a path decides it, gitignore-style (`!` re-includes).

use std::{
    fs,
    io::{ErrorKind, Read},
    path::Path,
    sync::OnceLock,
};

use javelin_model::RepoPath;
use serde::{Deserialize, Serialize};

use crate::{Error, on_disk};

/// The repo's ignore file, at the Layer root.
pub const CONFIG: &str = ".javelinignore";
/// Largest config file read, in bytes.
pub const LIMIT: usize = 64 * 1024;
const MAX_RULES: usize = 1024;

/// What happens to a new path.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    /// Never captured. Counted and listed for status.
    Ignore,
    /// Captured as a held save (`ambiguous_path_held`) until released.
    Hold,
    /// Captured normally.
    Capture,
}

/// Where the deciding rule came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Default,
    Repo,
}

/// The decision for one new path, with the rule that made it (none: no rule matched).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    pub action: Action,
    pub rule: Option<String>,
    pub origin: Option<Origin>,
}

/// Answers the few filesystem questions the conditional defaults ask: is there a Cargo.toml
/// beside this target folder, a pyvenv.cfg inside this venv.
pub trait Probe {
    fn is_file(&self, path: &RepoPath) -> bool;
}

/// A probe that looks in a Layer folder.
pub struct FolderProbe<'a>(pub &'a Path);

impl Probe for FolderProbe<'_> {
    fn is_file(&self, path: &RepoPath) -> bool {
        fs::symlink_metadata(on_disk(self.0, path)).is_ok_and(|meta| meta.is_file())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Condition {
    Always,
    /// Cargo's target folder: only next to a Cargo.toml.
    BesideCargoToml,
    /// A Python environment: only with the pyvenv.cfg every venv writes.
    HoldsPyvenvCfg,
}

#[derive(Clone, Debug)]
struct Rule {
    glob: Glob,
    action: Action,
    origin: Origin,
    dir_only: bool,
    condition: Condition,
    text: String,
}

impl Rule {
    fn default(pattern: &str, dir_only: bool, action: Action, condition: Condition) -> Self {
        let glob = Glob::parse(pattern).expect("every default pattern is valid");
        let mut text = pattern.escape_debug().to_string();
        if dir_only {
            text.push('/');
        }
        if action == Action::Capture {
            text.insert(0, '!');
        }
        Self {
            glob,
            action,
            origin: Origin::Default,
            dir_only,
            condition,
            text,
        }
    }

    fn matches(&self, path: &RepoPath, is_dir: bool, probe: &dyn Probe) -> bool {
        if (self.dir_only && !is_dir) || !self.glob.matches(path) {
            return false;
        }
        match self.condition {
            Condition::Always => true,
            Condition::BesideCargoToml => {
                let manifest = match path.parent() {
                    Some(parent) => parent.join("Cargo.toml"),
                    None => RepoPath::parse("Cargo.toml"),
                };
                manifest.is_ok_and(|manifest| probe.is_file(&manifest))
            }
            Condition::HoldsPyvenvCfg => path
                .join("pyvenv.cfg")
                .is_ok_and(|config| probe.is_file(&config)),
        }
    }
}

/// The state a walk carries into a folder: what its nearest deciding ancestor said.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum State {
    Capture,
    Hold(u32),
    Ignore(u32),
}

/// The defaults plus the repo's rules, in match order.
#[derive(Clone, Debug)]
pub struct IgnoreRules {
    rules: Vec<Rule>,
}

impl IgnoreRules {
    /// The `.javelinignore` defaults, with the repo's declared warm folders.
    pub fn defaults(warm: &[RepoPath]) -> Self {
        Self::build(warm, Vec::new())
    }

    /// The defaults followed by the rules in `text`, a `.javelinignore` file.
    pub fn with_repo(warm: &[RepoPath], text: &str) -> Result<Self, Error> {
        Ok(Self::build(warm, parse(text)?))
    }

    /// Reads the Layer's own `.javelinignore` (a regular file, never a link, at most 64 KiB of
    /// UTF-8). No file means the defaults alone.
    pub fn load(folder: &Path, warm: &[RepoPath]) -> Result<Self, Error> {
        match read_config(folder, CONFIG)? {
            Some(text) => Self::with_repo(warm, &text),
            None => Ok(Self::defaults(warm)),
        }
    }

    fn build(warm: &[RepoPath], repo: Vec<Rule>) -> Self {
        use Action::*;
        use Condition::*;
        // Parsed once per process: every save session starts from them.
        static BUILTIN: OnceLock<Vec<Rule>> = OnceLock::new();
        let mut rules = BUILTIN.get_or_init(builtin).clone();
        for folder in warm {
            rules.push(Rule {
                glob: Glob::literal(folder),
                action: Ignore,
                origin: Origin::Default,
                dir_only: true,
                condition: Always,
                text: format!("/{folder}/ (warm folder)"),
            });
        }
        rules.extend(repo);
        // The config files themselves are always visible, so a repo can't hide its own rules.
        for config in ["/.javelinignore", "/.javelinsecrets"] {
            rules.push(Rule::default(config, false, Capture, Always));
        }
        Self { rules }
    }

    /// The decision for a new path, with every ancestor folder taken into account.
    pub fn classify(&self, path: &RepoPath, is_dir: bool, probe: &dyn Probe) -> Verdict {
        let mut state = State::Capture;
        for ancestor in path.ancestors() {
            state = self.step(state, &ancestor, true, probe);
        }
        self.verdict(self.step(state, path, is_dir, probe))
    }

    /// One level down: the state of `path` given its parent's state. An ignored folder stays
    /// ignored all the way down (as in gitignore); a held folder can be re-included below.
    pub(crate) fn step(
        &self,
        inherited: State,
        path: &RepoPath,
        is_dir: bool,
        probe: &dyn Probe,
    ) -> State {
        if let State::Ignore(_) = inherited {
            return inherited;
        }
        let level = self
            .rules
            .iter()
            .enumerate()
            .rev()
            .find(|(_, rule)| rule.matches(path, is_dir, probe));
        match (inherited, level) {
            (_, Some((index, rule))) if rule.action == Action::Ignore => {
                State::Ignore(index as u32)
            }
            (_, Some((index, rule))) if rule.action == Action::Hold => State::Hold(index as u32),
            (_, Some(_)) => State::Capture,
            (inherited, None) => inherited,
        }
    }

    pub(crate) fn verdict(&self, state: State) -> Verdict {
        let (action, rule) = match state {
            State::Capture => (Action::Capture, None),
            State::Hold(index) => (Action::Hold, Some(&self.rules[index as usize])),
            State::Ignore(index) => (Action::Ignore, Some(&self.rules[index as usize])),
        };
        Verdict {
            action,
            rule: rule.map(|rule| rule.text.clone()),
            origin: rule.map(|rule| rule.origin),
        }
    }
}

/// Parses a `.javelinignore`: one gitignore-style pattern per line. `#` starts a comment, `!`
/// re-includes, a trailing `/` matches folders only, a pattern with a `/` is anchored at the
/// root, `*` and `?` match within one name, `[...]` is a class and `**` spans folders.
/// The fixed defaults, in match order.
fn builtin() -> Vec<Rule> {
    use Action::*;
    use Condition::*;
    let mut rules = Vec::new();
    // Holds come first so an ignore for the same name wins: never uploading beats asking.
    for folder in ["dist", "build"] {
        rules.push(Rule::default(folder, true, Hold, Always));
    }
    for key in [
        "*.pem",
        "*.key",
        "*.p12",
        "*.pfx",
        "*.p8",
        "*.jks",
        "*.keystore",
        "*.der",
        "*.crt",
        "*.cer",
        "*.ppk",
        "id_rsa",
        "id_dsa",
        "id_ecdsa",
        "id_ed25519",
    ] {
        rules.push(Rule::default(key, false, Hold, Always));
    }
    rules.push(Rule::default(".env*", false, Ignore, Always));
    for junk in [
        ".DS_Store",
        "._*",
        ".LSOverride",
        ".VolumeIcon.icns",
        "Icon\r",
        "Thumbs.db",
        "ehthumbs.db",
        "Desktop.ini",
        "desktop.ini",
        ".directory",
        ".nfs*",
    ] {
        rules.push(Rule::default(junk, false, Ignore, Always));
    }
    for junk in [
        ".AppleDouble",
        ".Spotlight-V100",
        ".Trashes",
        ".fseventsd",
        ".TemporaryItems",
        ".DocumentRevisions-V100",
        "$RECYCLE.BIN",
        ".Trash-*",
    ] {
        rules.push(Rule::default(junk, true, Ignore, Always));
    }
    for folder in [
        "node_modules",
        "__pycache__",
        ".next",
        ".nuxt",
        ".svelte-kit",
        ".turbo",
        ".gradle",
        "DerivedData",
        ".zig-cache",
    ] {
        rules.push(Rule::default(folder, true, Ignore, Always));
    }
    rules.push(Rule::default("target", true, Ignore, BesideCargoToml));
    rules.push(Rule::default(".venv", true, Ignore, HoldsPyvenvCfg));
    rules.push(Rule::default("venv", true, Ignore, HoldsPyvenvCfg));
    // The search-tool ignore file `javelin env` writes is never published (section 6).
    rules.push(Rule::default("/.ignore", false, Ignore, Always));
    for example in [".env.example", ".env.sample"] {
        rules.push(Rule::default(example, false, Capture, Always));
    }
    rules
}

fn parse(text: &str) -> Result<Vec<Rule>, Error> {
    if text.len() > LIMIT {
        return Err(config_error(CONFIG, 0, "is over 64 KiB"));
    }
    let mut rules = Vec::new();
    for (number, line) in text.lines().enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let line = trim_unescaped_spaces(line);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (action, body) = match line.strip_prefix('!') {
            Some(rest) => (Action::Capture, rest),
            None => (Action::Ignore, line),
        };
        let body = match body.strip_prefix('\\') {
            Some(rest) if rest.starts_with(['#', '!']) => rest,
            _ => body,
        };
        let (dir_only, body) = match body.strip_suffix('/') {
            Some(rest) => (true, rest),
            None => (false, body),
        };
        let glob = Glob::parse(body).map_err(|why| config_error(CONFIG, number + 1, &why))?;
        if rules.len() == MAX_RULES {
            return Err(config_error(
                CONFIG,
                number + 1,
                "is past the 1024-rule limit",
            ));
        }
        rules.push(Rule {
            glob,
            action,
            origin: Origin::Repo,
            dir_only,
            condition: Condition::Always,
            text: line.to_owned(),
        });
    }
    Ok(rules)
}

fn trim_unescaped_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' && !(end >= 2 && bytes[end - 2] == b'\\') {
        end -= 1;
    }
    &line[..end]
}

pub(crate) fn config_error(file: &str, line: usize, why: &str) -> Error {
    Error::Config {
        file: file.to_owned(),
        line,
        why: why.to_owned(),
    }
}

/// Reads a small config file at the Layer root: a regular file (never a link), at most
/// 64 KiB, UTF-8. `None` when it doesn't exist.
pub(crate) fn read_config(folder: &Path, name: &str) -> Result<Option<String>, Error> {
    let path = folder.join(name);
    match fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err(config_error(name, 0, "must be a regular file")),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    let file = match options.open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(config_error(name, 0, "must be a regular file")),
    };
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(config_error(name, 0, "is over 64 KiB"));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| config_error(name, 0, "must be UTF-8"))
}

/// A compiled pattern. Without a slash it matches a path's last name at any depth; with one
/// it matches the whole path from the root.
#[derive(Clone, Debug)]
pub(crate) struct Glob {
    anchored: bool,
    segments: Vec<Segment>,
    /// Set when every segment is literal: a plain string compare.
    literal: Option<String>,
}

#[derive(Clone, Debug)]
enum Segment {
    /// `**`: any number of names, including none.
    Any,
    Literal(String),
    Prefix(String),
    Suffix(String),
    Wild(Vec<Token>),
}

#[derive(Clone, Debug)]
enum Token {
    Char(char),
    One,
    Star,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl Token {
    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Char(want) => *want == ch,
            Self::One => true,
            Self::Star => false,
            Self::Class { negated, ranges } => {
                ranges
                    .iter()
                    .any(|(low, high)| (*low..=*high).contains(&ch))
                    != *negated
            }
        }
    }
}

impl Segment {
    fn parse(text: &str) -> Result<Self, String> {
        if text == "**" {
            return Ok(Self::Any);
        }
        let mut tokens = Vec::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => tokens.push(Token::Char(chars.next().ok_or("ends in a lone backslash")?)),
                '*' => {
                    while chars.peek() == Some(&'*') {
                        chars.next();
                    }
                    tokens.push(Token::Star);
                }
                '?' => tokens.push(Token::One),
                '[' => {
                    let negated = matches!(chars.peek(), Some('!' | '^'));
                    if negated {
                        chars.next();
                    }
                    let mut ranges = Vec::new();
                    let mut first = true;
                    loop {
                        let mut low = chars.next().ok_or("has an unclosed [")?;
                        if low == ']' && !first {
                            break;
                        }
                        if low == '\\' {
                            low = chars.next().ok_or("has an unclosed [")?;
                        }
                        first = false;
                        let mut high = low;
                        if chars.peek() == Some(&'-') {
                            chars.next();
                            match chars.next().ok_or("has an unclosed [")? {
                                ']' => {
                                    ranges.push((low, low));
                                    ranges.push(('-', '-'));
                                    break;
                                }
                                '\\' => high = chars.next().ok_or("has an unclosed [")?,
                                other => high = other,
                            }
                            if high < low {
                                return Err("has a backwards range".into());
                            }
                        }
                        ranges.push((low, high));
                    }
                    tokens.push(Token::Class { negated, ranges });
                }
                other => tokens.push(Token::Char(other)),
            }
        }
        let plain = |tokens: &[Token]| -> Option<String> {
            tokens
                .iter()
                .map(|token| match token {
                    Token::Char(ch) => Some(*ch),
                    _ => None,
                })
                .collect()
        };
        Ok(match tokens.as_slice() {
            all if plain(all).is_some() => Self::Literal(plain(all).unwrap_or_default()),
            [Token::Star, rest @ ..] if !rest.is_empty() && plain(rest).is_some() => {
                Self::Suffix(plain(rest).unwrap_or_default())
            }
            [rest @ .., Token::Star] if !rest.is_empty() && plain(rest).is_some() => {
                Self::Prefix(plain(rest).unwrap_or_default())
            }
            _ => Self::Wild(tokens),
        })
    }

    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Literal(text) => name == text,
            Self::Prefix(text) => name.starts_with(text.as_str()),
            Self::Suffix(text) => name.ends_with(text.as_str()),
            Self::Wild(tokens) => wild(tokens, name),
        }
    }
}

/// Glob match of one name, with backtracking for `*`.
fn wild(tokens: &[Token], name: &str) -> bool {
    let chars: Vec<char> = name.chars().collect();
    let (mut t, mut c) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while c < chars.len() {
        if t < tokens.len() {
            if let Token::Star = tokens[t] {
                star = Some((t, c));
                t += 1;
                continue;
            }
            if tokens[t].matches(chars[c]) {
                t += 1;
                c += 1;
                continue;
            }
        }
        match star {
            Some((at, from)) => {
                t = at + 1;
                c = from + 1;
                star = Some((at, from + 1));
            }
            None => return false,
        }
    }
    tokens[t..].iter().all(|token| matches!(token, Token::Star))
}

fn match_segments(segments: &[Segment], names: &[&str]) -> bool {
    match segments.split_first() {
        None => names.is_empty(),
        Some((Segment::Any, rest)) => {
            (0..=names.len()).any(|skip| match_segments(rest, &names[skip..]))
        }
        Some((segment, rest)) => names
            .split_first()
            .is_some_and(|(name, tail)| segment.matches(name) && match_segments(rest, tail)),
    }
}

impl Glob {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        let anchored = text.contains('/');
        let body = text.strip_prefix('/').unwrap_or(text);
        if body.is_empty() {
            return Err("is an empty pattern".into());
        }
        let mut segments = Vec::new();
        for part in body.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                return Err(format!("has an invalid name {part:?}"));
            }
            segments.push(match Segment::parse(part)? {
                Segment::Any if !anchored => Segment::Wild(vec![Token::Star]),
                segment => segment,
            });
        }
        let literal = segments
            .iter()
            .map(|segment| match segment {
                Segment::Literal(text) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .map(|names| names.join("/"));
        Ok(Self {
            anchored,
            segments,
            literal,
        })
    }

    /// Exactly this path from the root, with no pattern characters.
    pub(crate) fn literal(path: &RepoPath) -> Self {
        Self {
            anchored: true,
            segments: path
                .components()
                .map(|name| Segment::Literal(name.to_owned()))
                .collect(),
            literal: Some(path.as_str().to_owned()),
        }
    }

    pub(crate) fn matches(&self, path: &RepoPath) -> bool {
        if !self.anchored {
            return self.segments[0].matches(path.name());
        }
        if let Some(literal) = &self.literal {
            return path.as_str() == literal;
        }
        let names: Vec<&str> = path.components().collect();
        match_segments(&self.segments, &names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> RepoPath {
        RepoPath::parse(text).unwrap()
    }

    /// A probe over a fixed set of files.
    struct Files(Vec<&'static str>);
    impl Probe for Files {
        fn is_file(&self, path: &RepoPath) -> bool {
            self.0.contains(&path.as_str())
        }
    }

    fn action(rules: &IgnoreRules, path: &str, is_dir: bool, files: &Files) -> Action {
        rules.classify(&p(path), is_dir, files).action
    }

    #[test]
    fn every_default_rule_decides_its_new_paths() {
        let warm = [p("web/.cache-warm")];
        let rules = IgnoreRules::defaults(&warm);
        let files = Files(vec![
            "Cargo.toml",
            "crates/a/Cargo.toml",
            "py/.venv/pyvenv.cfg",
            "venv/pyvenv.cfg",
        ]);
        use Action::*;
        let table: &[(&str, bool, Action)] = &[
            (".env", false, Ignore),
            (".env.local", false, Ignore),
            ("app/.env.production", false, Ignore),
            (".envrc", false, Ignore),
            (".env.example", false, Capture),
            ("app/.env.sample", false, Capture),
            (".DS_Store", false, Ignore),
            ("a/b/.DS_Store", false, Ignore),
            ("._resource", false, Ignore),
            ("Thumbs.db", false, Ignore),
            ("desktop.ini", false, Ignore),
            ("Icon\r", false, Ignore),
            (".Spotlight-V100", true, Ignore),
            (".Trashes", true, Ignore),
            ("$RECYCLE.BIN", true, Ignore),
            (".Trash-1000", true, Ignore),
            (".nfs0001", false, Ignore),
            ("node_modules", true, Ignore),
            ("packages/x/node_modules", true, Ignore),
            ("node_modules/left-pad/index.js", false, Ignore),
            ("src/__pycache__", true, Ignore),
            (".next", true, Ignore),
            (".nuxt", true, Ignore),
            (".svelte-kit", true, Ignore),
            (".turbo", true, Ignore),
            (".gradle", true, Ignore),
            ("ios/DerivedData", true, Ignore),
            (".zig-cache", true, Ignore),
            ("web/.cache-warm", true, Ignore),
            ("web/.cache-warm/chunk.js", false, Ignore),
            (".ignore", false, Ignore),
            // Conditional defaults, both sides.
            ("target", true, Ignore),
            ("crates/a/target", true, Ignore),
            ("crates/b/target", true, Capture),
            ("py/.venv", true, Ignore),
            ("venv", true, Ignore),
            ("other/.venv", true, Capture),
            ("other/venv", true, Capture),
            // Holds.
            ("dist", true, Hold),
            ("dist/app.js", false, Hold),
            ("pkg/build", true, Hold),
            ("pkg/build/out.o", false, Hold),
            ("certs/server.pem", false, Hold),
            ("tls.key", false, Hold),
            ("store.p12", false, Hold),
            ("a.pfx", false, Hold),
            ("ca.crt", false, Hold),
            ("deploy/id_ed25519", false, Hold),
            ("home/id_rsa", false, Hold),
            // Neither ignored nor held.
            ("src/main.rs", false, Capture),
            ("build.rs", false, Capture),
            ("dist.txt", false, Capture),
            ("build", false, Capture),
            ("docs/.ignore", false, Capture),
            ("environment.ts", false, Capture),
            ("my.keys", false, Capture),
        ];
        for (path, is_dir, want) in table {
            assert_eq!(action(&rules, path, *is_dir, &files), *want, "{path:?}");
        }
        // A cache folder inside a held folder is still ignored: never uploading wins.
        assert_eq!(action(&rules, "dist/node_modules", true, &files), Ignore);
        assert_eq!(action(&rules, "dist/.DS_Store", false, &files), Ignore);
    }

    #[test]
    fn the_repo_overrides_any_default_and_the_last_match_wins() {
        let files = Files(vec![]);
        let rules = IgnoreRules::with_repo(
            &[],
            "# repo rules\n!.env.local\n!node_modules/\ndist/\n!dist/\n*.log\n!keep.log\n!*.pem\nbuild/\n!build/public/\n/generated\n",
        )
        .unwrap();
        use Action::*;
        for (path, is_dir, want) in [
            (".env.local", false, Capture),
            (".env", false, Ignore),
            ("node_modules", true, Capture),
            ("dist", true, Capture),
            ("debug.log", false, Ignore),
            ("a/keep.log", false, Capture),
            ("server.pem", false, Capture),
            ("tls.key", false, Hold),
            ("build", true, Ignore),
            ("generated", true, Ignore),
            ("src/generated", true, Capture),
        ] {
            assert_eq!(action(&rules, path, is_dir, &files), want, "{path:?}");
        }
        // A held folder can be re-included below; an ignored one can't (gitignore's rule).
        let rules = IgnoreRules::with_repo(&[], "!dist/public/\n!node_modules/keep/\n").unwrap();
        assert_eq!(action(&rules, "dist/public/a.js", false, &files), Capture);
        assert_eq!(action(&rules, "dist/other/a.js", false, &files), Hold);
        assert_eq!(
            action(&rules, "node_modules/keep/a.js", false, &files),
            Ignore
        );
        // The repo can't hide its own config files.
        let rules = IgnoreRules::with_repo(&[], ".*\n").unwrap();
        assert_eq!(action(&rules, ".javelinignore", false, &files), Capture);
        assert_eq!(action(&rules, ".javelinsecrets", false, &files), Capture);
        assert_eq!(action(&rules, ".prettierrc", false, &files), Ignore);
    }

    #[test]
    fn verdicts_name_their_rule_and_origin() {
        let rules = IgnoreRules::with_repo(&[], "*.tmp\n").unwrap();
        let files = Files(vec![]);
        let verdict = rules.classify(&p("a/x.tmp"), false, &files);
        assert_eq!(verdict.rule.as_deref(), Some("*.tmp"));
        assert_eq!(verdict.origin, Some(Origin::Repo));
        let verdict = rules.classify(&p("node_modules/x"), false, &files);
        assert_eq!(verdict.rule.as_deref(), Some("node_modules/"));
        assert_eq!(verdict.origin, Some(Origin::Default));
        assert_eq!(rules.classify(&p("src/a.rs"), false, &files).rule, None);
    }

    #[test]
    fn glob_syntax() {
        let files = Files(vec![]);
        let rules = IgnoreRules::with_repo(
            &[],
            "a?c\n[0-9]x\n[!q]y\nlogs/**/*.txt\n**/deep\nweird\\ \n\\#hash\nx/**\n",
        )
        .unwrap();
        use Action::*;
        for (path, want) in [
            ("abc", Ignore),
            ("abbc", Capture),
            ("7x", Ignore),
            ("ax", Capture),
            ("ry", Ignore),
            ("qy", Capture),
            ("logs/t.txt", Ignore),
            ("logs/a/b/t.txt", Ignore),
            ("other/logs/t.txt", Capture),
            ("a/b/deep", Ignore),
            ("deep", Ignore),
            ("weird ", Ignore),
            ("#hash", Ignore),
            ("x/anything/here", Ignore),
        ] {
            assert_eq!(action(&rules, path, false, &files), want, "{path:?}");
        }
    }

    #[test]
    fn bad_rules_are_refused_with_their_line() {
        for (text, line) in [
            ("ok\n[abc\n", 2),
            ("a//b\n", 1),
            ("../x\n", 1),
            ("/\n", 1),
            ("x\\", 1),
        ] {
            match IgnoreRules::with_repo(&[], text) {
                Err(Error::Config { line: at, .. }) => assert_eq!(at, line, "{text:?}"),
                other => panic!("{text:?}: {other:?}"),
            }
        }
        assert!(IgnoreRules::with_repo(&[], &"a\n".repeat(MAX_RULES + 1)).is_err());
        assert!(IgnoreRules::with_repo(&[], &"#".repeat(LIMIT + 1)).is_err());
        assert!(IgnoreRules::with_repo(&[], "# c\r\nbuild/\r\n\r\n").is_ok());
    }

    #[test]
    fn load_reads_the_layer_file_and_refuses_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let files = Files(vec![]);
        let rules = IgnoreRules::load(dir.path(), &[]).unwrap();
        assert_eq!(action(&rules, "x.tmp", false, &files), Action::Capture);
        fs::write(dir.path().join(CONFIG), "*.tmp\n").unwrap();
        let rules = IgnoreRules::load(dir.path(), &[]).unwrap();
        assert_eq!(action(&rules, "x.tmp", false, &files), Action::Ignore);
        #[cfg(unix)]
        {
            fs::rename(dir.path().join(CONFIG), dir.path().join("real")).unwrap();
            std::os::unix::fs::symlink("real", dir.path().join(CONFIG)).unwrap();
            assert!(IgnoreRules::load(dir.path(), &[]).is_err());
        }
    }
}
