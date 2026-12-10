use std::path::Path;

use crate::Result;

/// The trash queue, as this crate needs it. Nothing here deletes in place: every doomed
/// folder or file (old base copies, half-made Layers, dropped spare clones) is handed over.
/// The trash queue itself is another module's (vcs.md section 4, "Trash queue").
pub trait Trash {
    /// Moves `path` into the trash queue. When `charge` is given, the item's entries stay
    /// charged under that budget key until the drainer frees them and releases it.
    fn trash(&mut self, path: &Path, charge: Option<&str>) -> Result<()>;
}

/// The pressure order's steps that belong to other modules (vcs.md section 4, "Under
/// pressure"). The budget runs them in this order, each holding no budget lock, after
/// dropping spare clones itself, and stops as soon as the admission fits. Each frees what it
/// can toward `needed` entries and releases the charges it freed.
pub trait Pressure: Trash {
    /// Step 2: evict unlinked dependency trees, least recently used first.
    fn evict_unlinked_trees(&mut self, needed: u64) -> Result<()>;
    /// Step 3: drop warm build folders.
    fn drop_warm_folders(&mut self, needed: u64) -> Result<()>;
    /// Step 4: hibernate the least recently used Layers.
    fn hibernate_least_recent(&mut self, needed: u64) -> Result<()>;
    /// Waits until the trash drainer has freed up to `needed` entries of what it holds. The
    /// drainer stops pausing while an admission waits on it.
    fn wait_for_trash(&mut self, needed: u64) -> Result<()>;
}
