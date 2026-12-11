//! The VCS proof-gate runner: runs the probes under tools/vcs-probes/, parses their
//! "name key=value ..." lines and checks them against the section 13 table in [table].
//!
//! The runner never reads Git; it runs the probe scripts and reads their standard output.

use std::{collections::BTreeMap, fmt};

use serde_json::{Value, json};

pub mod table;

pub use table::{GATES, PROBES};

/// The operating system a run measured.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Platform {
    Macos,
    Linux,
}

impl Platform {
    pub fn current() -> Option<Platform> {
        Platform::parse(std::env::consts::OS)
    }

    pub fn parse(name: &str) -> Option<Platform> {
        match name {
            "macos" => Some(Platform::Macos),
            "linux" => Some(Platform::Linux),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Platform::Macos => "macos",
            Platform::Linux => "linux",
        }
    }
}

/// The platforms a gate applies to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Platforms {
    All,
    Macos,
    Linux,
}

impl Platforms {
    pub fn includes(self, platform: Platform) -> bool {
        match self {
            Platforms::All => true,
            Platforms::Macos => platform == Platform::Macos,
            Platforms::Linux => platform == Platform::Linux,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Platforms::All => "all",
            Platforms::Macos => "macos",
            Platforms::Linux => "linux",
        }
    }
}

/// How a probe takes the folder (the volume) to measure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Folder {
    /// The probe measures in memory or in its own temporary folder.
    None,
    /// The first argument.
    Positional,
    /// A flag followed by the folder.
    Flag(&'static str),
    /// An environment variable.
    Env(&'static str),
}

/// A probe script, tools/vcs-probes/{name}.sh.
#[derive(Clone, Copy, Debug)]
pub struct Probe {
    pub name: &'static str,
    pub folder: Folder,
}

impl Probe {
    pub const fn new(name: &'static str, folder: Folder) -> Probe {
        Probe { name, folder }
    }

    pub fn script(&self) -> String {
        format!("{}.sh", self.name)
    }
}

/// How a measured value is judged.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rule {
    /// Strictly under the target ("under 50 ms").
    Below(f64),
    /// At most the target ("zero misses", "within 2k").
    AtMost(f64),
    /// No target: the number is reported.
    Report,
}

/// Where a gate's number comes from.
#[derive(Clone, Copy, Debug)]
pub enum Measure {
    /// One key of the one line a probe prints that matches `line` ("name k=v k>=n").
    Read {
        probe: &'static str,
        line: &'static str,
        key: &'static str,
        rule: Rule,
        unit: &'static str,
    },
    /// No probe produces this number yet.
    NotMeasured {
        target: &'static str,
        reason: &'static str,
    },
}

/// One row of the section 13 table.
#[derive(Clone, Copy, Debug)]
pub struct Gate {
    pub id: &'static str,
    /// The subsection of vcs.md section 13 the clause is in.
    pub section: &'static str,
    /// The spec clause, quoted or closely paraphrased.
    pub clause: &'static str,
    pub platforms: Platforms,
    pub measure: Measure,
}

impl Gate {
    pub fn target(&self) -> String {
        match self.measure {
            Measure::Read { rule, unit, .. } => {
                let unit = if unit.is_empty() {
                    String::new()
                } else {
                    format!(" {unit}")
                };
                match rule {
                    Rule::Below(t) => format!("< {}{unit}", number(t)),
                    Rule::AtMost(t) => format!("<= {}{unit}", number(t)),
                    Rule::Report => "reported".into(),
                }
            }
            Measure::NotMeasured { target, .. } => target.into(),
        }
    }
}

/// One parsed probe output line.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    pub name: String,
    pub fields: Vec<(String, String)>,
    pub raw: String,
}

impl Line {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

fn is_word(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || b == b'.')
}

fn is_space(c: char) -> bool {
    c == ' ' || c == '\t'
}

type Chars<'a> = std::iter::Peekable<std::str::CharIndices<'a>>;

/// Parses "name key=value key=\"quoted value\" ...". A value is a run of non-space characters,
/// or a double-quoted string with backslash escapes (Rust's Debug form of a string).
pub fn parse_line(raw: &str) -> Result<Line, String> {
    let text = raw.trim_end_matches(['\r', '\n']);
    let mut chars: Chars<'_> = text.char_indices().peekable();
    let at = |chars: &mut Chars<'_>| chars.peek().map_or(text.len(), |(i, _)| *i);
    let skip = |chars: &mut Chars<'_>, space: bool| {
        while chars.peek().is_some_and(|(_, c)| is_space(*c) == space) {
            chars.next();
        }
    };
    skip(&mut chars, true);
    let start = at(&mut chars);
    skip(&mut chars, false);
    let name = &text[start..at(&mut chars)];
    if !is_word(name) {
        return Err(format!("no line name in {text:?}"));
    }
    let mut fields: Vec<(String, String)> = Vec::new();
    loop {
        skip(&mut chars, true);
        if chars.peek().is_none() {
            break;
        }
        let key_start = at(&mut chars);
        while chars
            .peek()
            .is_some_and(|(_, c)| *c != '=' && !is_space(*c))
        {
            chars.next();
        }
        let key = &text[key_start..at(&mut chars)];
        if chars.next().map(|(_, c)| c) != Some('=') || !is_word(key) {
            return Err(format!("{key:?} is not key=value in {text:?}"));
        }
        let value = if chars.peek().is_some_and(|(_, c)| *c == '"') {
            chars.next();
            let mut value = String::new();
            loop {
                match chars.next() {
                    None => return Err(format!("unterminated quote after {key}= in {text:?}")),
                    Some((_, '"')) => break,
                    Some((_, '\\')) => match chars.next() {
                        Some((_, 'n')) => value.push('\n'),
                        Some((_, 't')) => value.push('\t'),
                        Some((_, c)) => value.push(c),
                        None => return Err(format!("dangling escape in {text:?}")),
                    },
                    Some((_, c)) => value.push(c),
                }
            }
            if chars.peek().is_some_and(|(_, c)| !is_space(*c)) {
                return Err(format!("text after the quoted {key} value in {text:?}"));
            }
            value
        } else {
            let value_start = at(&mut chars);
            skip(&mut chars, false);
            text[value_start..at(&mut chars)].to_string()
        };
        if fields.iter().any(|(k, _)| k == key) {
            return Err(format!("{key} appears twice in {text:?}"));
        }
        fields.push((key.to_string(), value));
    }
    Ok(Line {
        name: name.to_string(),
        fields,
        raw: text.to_string(),
    })
}

/// Parses a probe's whole standard output. Blank lines are skipped; any other line that is not
/// "name key=value ..." is returned as unreadable.
pub fn parse_output(stdout: &str) -> (Vec<Line>, Vec<String>) {
    let mut lines = Vec::new();
    let mut unreadable = Vec::new();
    for raw in stdout.lines() {
        if raw.trim().is_empty() {
            continue;
        }
        match parse_line(raw) {
            Ok(line) => lines.push(line),
            Err(error) => unreadable.push(error),
        }
    }
    (lines, unreadable)
}

/// A finite number. "12ms" or "NaN" is not one.
pub fn parse_number(value: &str) -> Option<f64> {
    value.parse::<f64>().ok().filter(|n| n.is_finite())
}

#[derive(Clone, Debug, PartialEq)]
enum Condition {
    Eq(String),
    AtLeast(f64),
    AtMost(f64),
}

/// A line selector: "name", then conditions "k=v", "k>=n" or "k<=n".
#[derive(Clone, Debug, PartialEq)]
pub struct Selector {
    name: String,
    conditions: Vec<(String, Condition)>,
}

impl Selector {
    pub fn parse(spec: &str) -> Result<Selector, String> {
        let mut words = spec.split_whitespace();
        let name = words
            .next()
            .filter(|n| is_word(n))
            .ok_or("empty selector")?;
        let mut conditions = Vec::new();
        for word in words {
            let number = |v: &str| parse_number(v).ok_or(format!("{word}: not a number"));
            let (key, condition) = if let Some((k, v)) = word.split_once(">=") {
                (k, Condition::AtLeast(number(v)?))
            } else if let Some((k, v)) = word.split_once("<=") {
                (k, Condition::AtMost(number(v)?))
            } else if let Some((k, v)) = word.split_once('=') {
                (k, Condition::Eq(v.to_string()))
            } else {
                return Err(format!("{word}: not k=v, k>=n or k<=n"));
            };
            if !is_word(key) {
                return Err(format!("{word}: bad key"));
            }
            conditions.push((key.to_string(), condition));
        }
        Ok(Selector {
            name: name.to_string(),
            conditions,
        })
    }

    pub fn matches(&self, line: &Line) -> bool {
        line.name == self.name
            && self.conditions.iter().all(|(key, condition)| {
                let Some(value) = line.get(key) else {
                    return false;
                };
                match condition {
                    Condition::Eq(want) => value == want,
                    Condition::AtLeast(min) => parse_number(value).is_some_and(|v| v >= *min),
                    Condition::AtMost(max) => parse_number(value).is_some_and(|v| v <= *max),
                }
            })
    }
}

/// What happened to one probe.
#[derive(Clone, Debug, PartialEq)]
pub enum ProbeStatus {
    Ok,
    /// It exited non-zero, could not start, or printed lines the table cannot read.
    Failed(String),
}

/// A probe's run: its status and the lines it printed.
#[derive(Clone, Debug)]
pub struct ProbeRun {
    pub name: String,
    pub status: ProbeStatus,
    pub lines: Vec<Line>,
    pub unreadable: Vec<String>,
    pub seconds: Option<f64>,
}

impl ProbeRun {
    /// A run from a probe's exit and standard output. Unreadable lines fail the run.
    pub fn from_output(name: &str, exit: Result<(), String>, stdout: &str) -> ProbeRun {
        let (lines, unreadable) = parse_output(stdout);
        let status = match exit {
            Err(error) => ProbeStatus::Failed(error),
            Ok(()) if !unreadable.is_empty() => ProbeStatus::Failed(format!(
                "{} unreadable line(s), first: {}",
                unreadable.len(),
                unreadable[0]
            )),
            Ok(()) => ProbeStatus::Ok,
        };
        ProbeRun {
            name: name.to_string(),
            status,
            lines,
            unreadable,
            seconds: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Status {
    Pass,
    Miss,
    Reported,
    NotMeasured,
    Skipped,
    Error,
}

impl Status {
    pub const ALL: [Status; 6] = [
        Status::Pass,
        Status::Miss,
        Status::Reported,
        Status::NotMeasured,
        Status::Skipped,
        Status::Error,
    ];

    /// The JSON name.
    pub fn name(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Miss => "miss",
            Status::Reported => "reported",
            Status::NotMeasured => "not_measured",
            Status::Skipped => "skipped",
            Status::Error => "error",
        }
    }

    /// The table label.
    pub fn label(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Miss => "MISS",
            Status::Reported => "reported",
            Status::NotMeasured => "not measured",
            Status::Skipped => "skipped",
            Status::Error => "ERROR",
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// One gate's result.
#[derive(Clone, Debug)]
pub struct Outcome {
    pub gate: &'static Gate,
    pub status: Status,
    /// The value read, as printed.
    pub measured: Option<String>,
    pub note: Option<String>,
}

fn outcome(
    gate: &'static Gate,
    status: Status,
    measured: Option<String>,
    note: Option<String>,
) -> Outcome {
    Outcome {
        gate,
        status,
        measured,
        note,
    }
}

/// Judges one gate on this platform from the probe runs, keyed by probe name.
pub fn evaluate(
    gate: &'static Gate,
    platform: Platform,
    runs: &BTreeMap<String, ProbeRun>,
) -> Outcome {
    if !gate.platforms.includes(platform) {
        let note = format!("applies to {} only", gate.platforms.name());
        return outcome(gate, Status::Skipped, None, Some(note));
    }
    let (probe, line, key, rule) = match gate.measure {
        Measure::NotMeasured { reason, .. } => {
            return outcome(gate, Status::NotMeasured, None, Some(reason.into()));
        }
        Measure::Read {
            probe,
            line,
            key,
            rule,
            ..
        } => (probe, line, key, rule),
    };
    let Some(run) = runs.get(probe) else {
        let note = format!("{probe}.sh not run");
        return outcome(gate, Status::Skipped, None, Some(note));
    };
    let selector = match Selector::parse(line) {
        Ok(selector) => selector,
        Err(error) => {
            let note = format!("bad selector: {error}");
            return outcome(gate, Status::Error, None, Some(note));
        }
    };
    let found: Vec<&Line> = run.lines.iter().filter(|l| selector.matches(l)).collect();
    let line = match found.as_slice() {
        [one] => *one,
        [] => {
            return match &run.status {
                ProbeStatus::Failed(error) => {
                    let note = format!("{probe}.sh failed before printing \"{line}\": {error}");
                    outcome(gate, Status::Error, None, Some(note))
                }
                ProbeStatus::Ok => {
                    let note = format!("{probe}.sh printed no line \"{line}\"");
                    outcome(gate, Status::NotMeasured, None, Some(note))
                }
            };
        }
        many => {
            let note = format!(
                "{} lines match \"{line}\"; a selector picks one",
                many.len()
            );
            return outcome(gate, Status::Error, None, Some(note));
        }
    };
    let Some(value) = line.get(key) else {
        let note = format!("the line has no {key}: {}", line.raw);
        return outcome(gate, Status::NotMeasured, None, Some(note));
    };
    let measured = Some(value.to_string());
    let (limit, inclusive) = match rule {
        Rule::Report => return outcome(gate, Status::Reported, measured, None),
        Rule::Below(t) => (t, false),
        Rule::AtMost(t) => (t, true),
    };
    let Some(number) = parse_number(value) else {
        let note = format!("{key}={value} is not a number");
        return outcome(gate, Status::Error, measured, Some(note));
    };
    let pass = if inclusive {
        number <= limit
    } else {
        number < limit
    };
    let status = if pass { Status::Pass } else { Status::Miss };
    outcome(gate, status, measured, None)
}

/// A whole run: the probes and every gate's outcome.
#[derive(Clone, Debug)]
pub struct Report {
    pub platform: Platform,
    pub folder: Option<String>,
    pub probes: Vec<ProbeRun>,
    pub outcomes: Vec<Outcome>,
    /// Whether "not measured" fails the run.
    pub fail_not_measured: bool,
}

impl Report {
    pub fn new(
        platform: Platform,
        folder: Option<String>,
        probes: Vec<ProbeRun>,
        fail_not_measured: bool,
    ) -> Report {
        let runs: BTreeMap<String, ProbeRun> =
            probes.iter().map(|p| (p.name.clone(), p.clone())).collect();
        let outcomes = GATES.iter().map(|g| evaluate(g, platform, &runs)).collect();
        Report {
            platform,
            folder,
            probes,
            outcomes,
            fail_not_measured,
        }
    }

    pub fn count(&self, status: Status) -> usize {
        self.outcomes.iter().filter(|o| o.status == status).count()
    }

    /// 2 when a probe failed (or its output could not be read), else 1 when a gate missed (or,
    /// with `fail_not_measured`, a gate was not measured), else 0.
    pub fn exit_code(&self) -> i32 {
        let failed = self.probes.iter().any(|p| p.status != ProbeStatus::Ok);
        if failed || self.count(Status::Error) > 0 {
            2
        } else if self.count(Status::Miss) > 0
            || (self.fail_not_measured && self.count(Status::NotMeasured) > 0)
        {
            1
        } else {
            0
        }
    }

    /// The JSON report. Field names are stable; new fields may be added.
    pub fn json(&self) -> Value {
        let mut summary = serde_json::Map::new();
        for status in Status::ALL {
            summary.insert(status.name().into(), json!(self.count(status)));
        }
        summary.insert("fail_not_measured".into(), json!(self.fail_not_measured));
        summary.insert("exit_code".into(), json!(self.exit_code()));
        let probes: Vec<Value> = self
            .probes
            .iter()
            .map(|p| {
                let (status, error) = match &p.status {
                    ProbeStatus::Ok => ("ok", None),
                    ProbeStatus::Failed(e) => ("failed", Some(e.clone())),
                };
                json!({
                    "name": p.name,
                    "status": status,
                    "error": error,
                    "lines": p.lines.len(),
                    "unreadable": p.unreadable,
                    "seconds": p.seconds,
                })
            })
            .collect();
        let gates: Vec<Value> = self.outcomes.iter().map(gate_json).collect();
        json!({
            "schema": 1,
            "platform": self.platform.name(),
            "folder": self.folder,
            "summary": summary,
            "probes": probes,
            "gates": gates,
        })
    }

    /// The human table: every gate for this platform, then the notes, the probes and a summary.
    pub fn table(&self) -> String {
        let mut out = String::new();
        let shown: Vec<&Outcome> = self
            .outcomes
            .iter()
            .filter(|o| o.gate.platforms.includes(self.platform))
            .collect();
        let rows: Vec<[String; 4]> = shown
            .iter()
            .map(|o| {
                [
                    o.gate.id.to_string(),
                    measured_text(o),
                    o.gate.target(),
                    o.status.label().to_string(),
                ]
            })
            .collect();
        let headers = ["GATE", "MEASURED", "TARGET", "RESULT"].map(String::from);
        let mut widths = [0; 4];
        for row in rows.iter().chain([&headers]) {
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(cell.chars().count());
            }
        }
        let push_row = |out: &mut String, cells: &[String; 4]| {
            let line = format!(
                "{:<w0$}  {:>w1$}  {:<w2$}  {}",
                cells[0],
                cells[1],
                cells[2],
                cells[3],
                w0 = widths[0],
                w1 = widths[1],
                w2 = widths[2]
            );
            out.push_str(line.trim_end());
            out.push('\n');
        };
        push_row(&mut out, &headers);
        let mut section = "";
        for (o, row) in shown.iter().zip(&rows) {
            if o.gate.section != section {
                section = o.gate.section;
                out.push_str(&format!("-- {section}\n"));
            }
            push_row(&mut out, row);
        }
        let notes: Vec<&&Outcome> = shown
            .iter()
            .filter(|o| o.note.is_some() && o.status != Status::Pass)
            .collect();
        if !notes.is_empty() {
            out.push_str("\nNotes:\n");
            for o in notes {
                out.push_str(&format!(
                    "  {} [{}]: {}\n",
                    o.gate.id,
                    o.status.label(),
                    o.note.as_deref().unwrap_or_default()
                ));
            }
        }
        out.push_str("\nProbes:\n");
        for p in &self.probes {
            let status = match &p.status {
                ProbeStatus::Ok => "ok".to_string(),
                ProbeStatus::Failed(e) => format!("FAILED: {e}"),
            };
            let time = p.seconds.map_or(String::new(), |s| format!(", {s:.0} s"));
            out.push_str(&format!(
                "  {}.sh: {status} ({} lines{time})\n",
                p.name,
                p.lines.len()
            ));
        }
        let other = self.outcomes.len() - shown.len();
        out.push_str(&format!(
            "\n{} gates for {}: {} pass, {} miss, {} reported, {} not measured{}, {} skipped, {} error ({} more apply to another platform). Exit {}.\n",
            shown.len(),
            self.platform.name(),
            self.count(Status::Pass),
            self.count(Status::Miss),
            self.count(Status::Reported),
            self.count(Status::NotMeasured),
            if self.fail_not_measured { " (failing)" } else { "" },
            self.count(Status::Skipped) - other,
            self.count(Status::Error),
            other,
            self.exit_code()
        ));
        out
    }
}

fn measured_text(o: &Outcome) -> String {
    match (&o.measured, o.gate.measure) {
        (Some(m), Measure::Read { unit, .. }) if !unit.is_empty() && parse_number(m).is_some() => {
            format!("{m} {unit}")
        }
        (Some(m), _) => m.clone(),
        (None, _) => "-".into(),
    }
}

fn gate_json(o: &Outcome) -> Value {
    let g = o.gate;
    let (probe, line, key, rule, target, unit) = match g.measure {
        Measure::Read {
            probe,
            line,
            key,
            rule,
            unit,
        } => {
            let (rule, target) = match rule {
                Rule::Below(t) => ("below", Some(t)),
                Rule::AtMost(t) => ("at_most", Some(t)),
                Rule::Report => ("report", None),
            };
            (Some(probe), Some(line), Some(key), rule, target, Some(unit))
        }
        Measure::NotMeasured { .. } => (None, None, None, "not_measured", None, None),
    };
    let measured = o
        .measured
        .as_deref()
        .map(|m| parse_number(m).map_or_else(|| json!(m), |n| json!(n)));
    json!({
        "id": g.id,
        "section": g.section,
        "clause": g.clause,
        "platforms": g.platforms.name(),
        "probe": probe,
        "line": line,
        "key": key,
        "rule": rule,
        "target": target,
        "target_text": g.target(),
        "unit": unit,
        "status": o.status.name(),
        "measured": measured,
        "note": o.note,
    })
}

/// A number as a target is written: no trailing ".0".
fn number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

#[cfg(test)]
mod tests;
