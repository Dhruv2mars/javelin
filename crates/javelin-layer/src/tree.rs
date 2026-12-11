//! The Layer's tree as base plus log, and the state hash a checkpoint carries.

use std::collections::BTreeMap;

use javelin_log::{LayerState, PathState, StateHash};
use javelin_machine::trash::Expected;
use javelin_model::{Mode, RepoPath};
use sha2::{Digest, Sha256};

/// What the Layer holds at every path: the base's files under `prefixes` (all of them for
/// `None`), with the log's saves, deletions and mode changes applied wherever `log_prefixes`
/// covers (everywhere for `None`: a sparse Layer's writes outside its scope count too).
pub fn tree(
    base: &javelin_machine::BaseIndex,
    state: &LayerState,
    prefixes: Option<&[RepoPath]>,
    log_prefixes: Option<&[RepoPath]>,
) -> javelin_machine::Result<BTreeMap<RepoPath, Expected>> {
    let mut out = BTreeMap::new();
    let ranges: Vec<std::ops::Range<usize>> = match prefixes {
        None => std::iter::once(0..base.files()).collect(),
        Some(prefixes) => prefixes
            .iter()
            .map(|prefix| base.under(prefix))
            .collect::<javelin_machine::Result<_>>()?,
    };
    for range in ranges {
        for i in range {
            let entry = base.entry(i)?;
            let path = RepoPath::parse(entry.path)
                .map_err(|e| javelin_machine::Error::Corrupt(format!("base index path: {e}")))?;
            out.insert(
                path,
                Expected {
                    hash: entry.content,
                    size: entry.size,
                    mode: entry.mode,
                },
            );
        }
    }
    let covered = |path: &RepoPath| {
        log_prefixes.is_none_or(|prefixes| prefixes.iter().any(|prefix| prefix.contains(path)))
    };
    for (path, at) in &state.paths {
        if !covered(path) {
            continue;
        }
        match at {
            PathState::Saved {
                content,
                mode,
                size,
                ..
            } => {
                out.insert(
                    path.clone(),
                    Expected {
                        hash: *content,
                        size: *size,
                        mode: *mode,
                    },
                );
            }
            PathState::Deleted { .. } => {
                out.remove(path);
            }
            PathState::ModeChanged { mode, .. } => {
                if let Some(expected) = out.get_mut(path) {
                    expected.mode = *mode;
                }
            }
        }
    }
    Ok(out)
}

/// The hash of a Layer's state, for its checkpoints (vcs.md section 10: the Mac and the node
/// find the last checkpoint whose state hash both hold). It covers the base version and every
/// change the log makes over it, so two logs that reach the same tree from the same base agree.
pub fn state_hash(base_version: u64, state: &LayerState) -> StateHash {
    let mut hash = Sha256::new();
    hash.update(b"javelin layer state 1\0");
    hash.update(base_version.to_le_bytes());
    for (path, at) in &state.paths {
        hash.update(path.as_str().as_bytes());
        hash.update([0]);
        match at {
            PathState::Saved { content, mode, .. } => {
                hash.update([b's', mode_byte(*mode)]);
                hash.update(content.as_bytes());
            }
            PathState::Deleted { .. } => hash.update(*b"d"),
            PathState::ModeChanged { mode, .. } => hash.update([b'm', mode_byte(*mode)]),
        }
    }
    StateHash(hash.finalize().into())
}

fn mode_byte(mode: Mode) -> u8 {
    match mode {
        Mode::File => b'f',
        Mode::Executable => b'x',
        Mode::Symlink => b'l',
    }
}
