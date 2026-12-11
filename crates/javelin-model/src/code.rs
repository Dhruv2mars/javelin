use std::fmt;

use serde::{Deserialize, Serialize};

/// The stable error codes and states of the agent interface (vcs.md section 11). A code never
/// changes meaning; new ones are added at the end. Every error a command returns carries one
/// of these and names the next command.
///
/// The first thirteen are the spec's table. The rest are failures the table has no code for
/// (bad input, a missing Layer, damaged storage, a held lock, an I/O error) and that the
/// contract still requires a code for; `large_file_held` names the spec's size-cap hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// A command needs the node, such as restoring content not held locally.
    Offline,
    /// A second device appended to a Layer.
    LayerDiverged,
    /// An admitted operation can't fit and nothing can be freed; names the Layers to close.
    BudgetExceeded,
    /// `rebuild` asked on a shared dependency tree.
    DepsShared,
    /// `rebuild` asked with node_modules absent.
    DepsMissing,
    /// A save matched the secret check and is held.
    SecretSuspected,
    /// A new dist/, build/, key or cert path is held.
    AmbiguousPathHeld,
    /// A huge new folder is held.
    BulkAddSuspected,
    /// Publish while another session in the Layer has an open turn.
    SiblingTurnOpen,
    /// Publish while another Publish from the Layer is sent and unresolved.
    PublishInFlight,
    /// A checkpoint whose capture is still finishing.
    PendingCapture,
    /// Update or Stack skipped a path that a process has mapped for writing.
    UpdateIncomplete,
    /// The Javelin volume is at its reserve; saves and admissions refuse.
    DiskFull,
    /// A file over the size cap is held until saved with `--allow-large`.
    LargeFileHeld,
    /// Malformed input: a bad path, ID or flag. Nothing changed.
    InvalidInput,
    /// The named Layer, version or content does not exist here.
    NotFound,
    /// Stored bytes failed their checksum or hash and could not be repaired locally.
    Corrupt,
    /// Another process holds a lock this command needs; nothing changed, retry.
    Busy,
    /// A Publish met a structural conflict; the conflict list is in the response.
    Conflict,
    /// The operating system refused an I/O call that is not one of the cases above.
    #[serde(rename = "io_error")]
    Io,
    /// This volume or platform can't do what was asked (for example a full Layer without clones).
    Unsupported,
    /// The command is in the spec but its engine is not built yet (Publish, Update, the node).
    NotBuilt,
}

impl ErrorCode {
    pub const ALL: [Self; 22] = [
        Self::Offline,
        Self::LayerDiverged,
        Self::BudgetExceeded,
        Self::DepsShared,
        Self::DepsMissing,
        Self::SecretSuspected,
        Self::AmbiguousPathHeld,
        Self::BulkAddSuspected,
        Self::SiblingTurnOpen,
        Self::PublishInFlight,
        Self::PendingCapture,
        Self::UpdateIncomplete,
        Self::DiskFull,
        Self::LargeFileHeld,
        Self::InvalidInput,
        Self::NotFound,
        Self::Corrupt,
        Self::Busy,
        Self::Conflict,
        Self::Io,
        Self::Unsupported,
        Self::NotBuilt,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::LayerDiverged => "layer_diverged",
            Self::BudgetExceeded => "budget_exceeded",
            Self::DepsShared => "deps_shared",
            Self::DepsMissing => "deps_missing",
            Self::SecretSuspected => "secret_suspected",
            Self::AmbiguousPathHeld => "ambiguous_path_held",
            Self::BulkAddSuspected => "bulk_add_suspected",
            Self::SiblingTurnOpen => "sibling_turn_open",
            Self::PublishInFlight => "publish_in_flight",
            Self::PendingCapture => "pending_capture",
            Self::UpdateIncomplete => "update_incomplete",
            Self::DiskFull => "disk_full",
            Self::LargeFileHeld => "large_file_held",
            Self::InvalidInput => "invalid_input",
            Self::NotFound => "not_found",
            Self::Corrupt => "corrupt",
            Self::Busy => "busy",
            Self::Conflict => "conflict",
            Self::Io => "io_error",
            Self::Unsupported => "unsupported",
            Self::NotBuilt => "not_built",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The wire names, written out: a rename in the enum must fail here, because agents
    /// match on these strings. The first thirteen are the table in vcs.md section 11.
    const WIRE_NAMES: [&str; 22] = [
        "offline",
        "layer_diverged",
        "budget_exceeded",
        "deps_shared",
        "deps_missing",
        "secret_suspected",
        "ambiguous_path_held",
        "bulk_add_suspected",
        "sibling_turn_open",
        "publish_in_flight",
        "pending_capture",
        "update_incomplete",
        "disk_full",
        "large_file_held",
        "invalid_input",
        "not_found",
        "corrupt",
        "busy",
        "conflict",
        "io_error",
        "unsupported",
        "not_built",
    ];

    #[test]
    fn every_code_keeps_its_wire_name_in_text_and_in_json() {
        for (code, name) in ErrorCode::ALL.into_iter().zip(WIRE_NAMES) {
            assert_eq!(code.as_str(), name);
            assert_eq!(serde_json::to_string(&code).unwrap(), format!("\"{name}\""));
            let parsed: ErrorCode = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(parsed, code);
        }
    }
}
