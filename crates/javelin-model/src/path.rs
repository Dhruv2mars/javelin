use std::fmt;

use serde::{Deserialize, Deserializer, Serialize};

use crate::{Error, Result};

/// Longest repo path in bytes, and most components in one path. Both equal the wire limits
/// the existing protocol already enforces.
pub const MAX_PATH: usize = 4096;
pub const MAX_DEPTH: usize = 256;

/// One path component: a file or folder name inside its parent.
///
/// `.javelin` is Javelin's own control name, so no tracked path may use it or any name a
/// supported filesystem resolves to it: another letter case, trailing dots or spaces (Windows
/// drops them), or its usual NTFS short name. NTFS can hand out another short name when that
/// one is taken, so a Windows materializer must also check that a folder it is about to
/// write into is not the control folder by identity; none exists yet.
///
/// A name one platform cannot hold (a Windows device name such as `aux.c`, two names that
/// differ only in case) is still a valid repository path: other platforms track such files.
/// The platform that cannot write it holds the path when it materializes the Layer.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !is_control_name(name)
        && !name.contains(['\\', ':', '\0', '/'])
}

fn is_control_name(name: &str) -> bool {
    name.trim_end_matches(['.', ' '])
        .eq_ignore_ascii_case(".javelin")
        || name.eq_ignore_ascii_case("javeli~1")
}

/// A path inside a repo: `/`-separated, relative, never empty, no `.` or `..`. Ordering is
/// byte order, so a sorted set can be range-searched by prefix.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize)]
#[serde(transparent)]
pub struct RepoPath(String);

impl RepoPath {
    pub fn parse(value: &str) -> Result<Self> {
        if value.is_empty()
            || value.len() > MAX_PATH
            || value.split('/').count() > MAX_DEPTH
            || !value.split('/').all(valid_name)
        {
            return Err(Error::Invalid(format!(
                "invalid repository-relative path {value:?}"
            )));
        }
        Ok(Self(value.into()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The components, in order.
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.0.split('/')
    }

    /// The last component.
    pub fn name(&self) -> &str {
        self.0.rsplit('/').next().unwrap_or(&self.0)
    }

    /// The folder holding this path; `None` at the repo root.
    pub fn parent(&self) -> Option<RepoPath> {
        self.0.rfind('/').map(|index| Self(self.0[..index].into()))
    }

    /// Proper ancestor folders, nearest last. Prefixes of a valid path are valid.
    pub fn ancestors(&self) -> impl Iterator<Item = RepoPath> + '_ {
        self.0
            .match_indices('/')
            .map(|(index, _)| Self(self.0[..index].into()))
    }

    /// True for this path and for every path below it.
    pub fn contains(&self, other: &RepoPath) -> bool {
        other.0 == self.0
            || (other.0.len() > self.0.len()
                && other.0.starts_with(&self.0)
                && other.0.as_bytes()[self.0.len()] == b'/')
    }

    /// Appends one component.
    pub fn join(&self, name: &str) -> Result<RepoPath> {
        Self::parse(&format!("{}/{name}", self.0))
    }
}

impl fmt::Display for RepoPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::borrow::Borrow<str> for RepoPath {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl std::str::FromStr for RepoPath {
    type Err = Error;
    fn from_str(value: &str) -> Result<Self> {
        Self::parse(value)
    }
}

impl<'de> Deserialize<'de> for RepoPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// What a path names. Javelin tracks regular files, executables and symbolic links; folders
/// exist only as the parents of tracked paths. The byte is the on-disk and wire encoding.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[repr(u8)]
pub enum Mode {
    /// A regular file.
    File = 1,
    /// A regular file with the owner-execute bit.
    Executable = 2,
    /// A symbolic link; its content is the exact target bytes, never followed.
    Symlink = 3,
}

impl Mode {
    pub const fn as_byte(self) -> u8 {
        self as u8
    }

    pub fn from_byte(byte: u8) -> Result<Self> {
        match byte {
            1 => Ok(Self::File),
            2 => Ok(Self::Executable),
            3 => Ok(Self::Symlink),
            other => Err(Error::Invalid(format!("unknown mode byte {other}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_paths_parse_and_invalid_ones_are_refused() {
        for good in [
            "a",
            "src/main.rs",
            ".env",
            "a b/c",
            "dist/x.pem",
            "ünï/çødé",
            ".javelinignore",
            "x.javelin",
            "aux.c",
            "...",
        ] {
            assert_eq!(RepoPath::parse(good).unwrap().as_str(), good);
        }
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            ".",
            "a/./b",
            "..",
            "a/../b",
            "a\\b",
            "c:x",
            "a\0b",
            ".javelin/x",
            "x/.JAVELIN",
            ".javelin./x",
            ".javelin /x",
            ".Javelin. ./x",
            "JAVELI~1/x",
        ] {
            assert!(RepoPath::parse(bad).is_err(), "{bad:?}");
        }
        assert!(RepoPath::parse(&"a".repeat(MAX_PATH)).is_ok());
        assert!(RepoPath::parse(&"a".repeat(MAX_PATH + 1)).is_err());
        assert!(RepoPath::parse(&vec!["a"; MAX_DEPTH].join("/")).is_ok());
        assert!(RepoPath::parse(&vec!["a"; MAX_DEPTH + 1].join("/")).is_err());
    }

    #[test]
    fn parents_ancestors_and_containment() {
        let path = RepoPath::parse("a/b/c.rs").unwrap();
        assert_eq!(path.name(), "c.rs");
        assert_eq!(path.parent().unwrap().as_str(), "a/b");
        assert_eq!(RepoPath::parse("a").unwrap().parent(), None);
        let ancestors: Vec<_> = path.ancestors().map(|p| p.to_string()).collect();
        assert_eq!(ancestors, ["a", "a/b"]);
        let folder = RepoPath::parse("a/b").unwrap();
        assert!(folder.contains(&path));
        assert!(folder.contains(&folder));
        assert!(!folder.contains(&RepoPath::parse("a/bc").unwrap()));
        assert!(!path.contains(&folder));
        assert_eq!(folder.join("d").unwrap().as_str(), "a/b/d");
        assert!(folder.join("..").is_err());
    }

    #[test]
    fn json_refuses_an_invalid_path_and_modes_round_trip() {
        assert!(serde_json::from_str::<RepoPath>("\"../x\"").is_err());
        assert_eq!(
            serde_json::from_str::<RepoPath>("\"a/b\"")
                .unwrap()
                .as_str(),
            "a/b"
        );
        for mode in [Mode::File, Mode::Executable, Mode::Symlink] {
            assert_eq!(Mode::from_byte(mode.as_byte()), Ok(mode));
        }
        assert!(Mode::from_byte(0).is_err());
        assert_eq!(
            serde_json::to_string(&Mode::Executable).unwrap(),
            "\"executable\""
        );
    }
}
