//! The machine side of Layers (docs/architecture/vcs.md section 4): where things live on a
//! machine, how a Layer folder is made by copy-on-write clone, the entry budget and adaptive
//! limits that keep 100 to 1,000 Layers from hammering the machine, the trash queue every
//! delete goes through (with a byte check before any discard), hibernation and sparse scope.
//!
//! This crate owns the on-disk layout. The other local-core crates take explicit folders, so
//! only this one decides where they are. No process here needs to stay running: every step
//! is a record on disk, and the next command finishes what a killed one left.
//!
//! # Layout
//!
//! Everything sits under one root on one volume ([`Layout`]), so clones between any two
//! folders are free where the volume can clone:
//!
//! ```text
//! <root>/                          the Javelin root (on Linux, the volume `javelin setup` mounts)
//!   .javelin-volume                volume marker: random ID, device ID, tier
//!   .metadata_never_index          keeps Spotlight out; the root also carries the
//!                                  Time Machine exclusion attribute
//!   machine/
//!     budget.json, budget.lock     the budget record and its short lock
//!     limits.json, limits.lock     adaptive limits and the idle probe baseline
//!     probe                        the load probe's scratch file
//!     slots/{clones,scans,builds}/ one lock file per slot, plus queue.lock
//!     sender.lock                  held by the sender for its whole life
//!     queue/                       sendable items (the OS retry job watches it)
//!     queue-unsendable/            items that can't be sent now
//!     recovery/                    what closed Layers left behind, kept 7 days
//!   trash/                         the trash folder of this volume
//!     items/                       doomed folders, renamed in
//!     records/                     one record per item
//!   repos/<repo>/
//!     store/                       the local store (a cache)
//!     bases/
//!       <version>/                 a read-only base copy
//!       <version>.index            its immutable shared index
//!       <version>.lock             creates hold it shared while cloning
//!       <version>.building/        a base being built beside the current one
//!       current                    names the current base version
//!       swap.intent, build.lock    a build in progress
//!     spares/<version>-<id>/       ready clones of the current base
//!     intents/create-<layer>.json  creates in progress
//!     layers/<layer>/
//!       layer.json                 the Layer record
//!       log/                       its log segments
//!       index                      its own index
//!       pending                    paths a hook couldn't save in time
//!       save.lock                  the save lock
//!       control/                   sentinels and materialize.lock
//!       stash/                     local-only files
//!       work/                      the folder agents work in
//! ```
//!
//! # Pieces
//!
//! - [`Volume`]: the tier (clone-capable or sparse-only, found by trying the primitive), the
//!   mount check every write path runs, and free space minus the reserve (`disk_full`).
//! - [`clone_tree`], [`materialize_scope`]: copy-on-write clones; a copy only for a scope.
//! - [`Bases`], [`BaseIndex`]: base copies built beside the current one and swapped in
//!   under an intent record; one mapped, checksummed index per base version.
//! - [`Repo::create`], [`Repo::materialize`], [`Repo::recover`]: Layers, local first.
//! - [`Budget`]: materialized entries per machine, reservations, the pressure order.
//! - [`Controller`], [`Slots`], [`LimitsFile`]: adaptive limits.
//! - [`trash`]: the trash queue with the byte check; [`hibernate`]: hibernation and reopen;
//!   [`scope`]: sparse scope; [`procs`]: who is using a folder or a file; [`at`]: file
//!   operations anchored at a trusted root, never through a linked parent.

pub mod at;
mod base;
mod budget;
mod clone;
mod create;
mod error;
pub mod hibernate;
mod hooks;
mod index;
mod layout;
mod limits;
mod machine;
pub mod procs;
mod record;
pub mod scope;
mod spare;
mod sys;
pub mod trash;
mod volume;

#[cfg(all(test, unix))]
mod testkit;
#[cfg(test)]
mod tests;

pub use base::{BaseLease, Bases, BuiltBase, Change, ContentSource, MemoryContent};
pub use budget::{
    Budget, BudgetRecord, Charge, ChargeKind, MIN_TOTAL, Request, Reservation, Reserved, Shortfall,
    StaleRule, default_total, layer_key, spare_key,
};
pub use clone::{CloneReport, Strategy, clone_tree, create_base_dir, materialize_scope};
pub use create::{CreateOptions, Created, Materialized, Recovered};
pub use error::{Error, Result};
pub use hooks::{Pressure, Trash};
pub use index::{BaseIndex, Entry, IndexEntry, write_index};
pub use layout::{LayerPaths, Layout, NEVER_INDEX, RepoLayout, RepoName, VOLUME_MARKER};
pub use limits::{
    Baseline, Ceilings, Change as LimitChange, Controller, LimitKind, Limits, LimitsFile, Sample,
    Slot, Slots, machine_is_idle, probe, rule,
};
pub use machine::{Machine, Repo};
pub use record::{CreateIntent, LayerRecord, LayerState, Owner};
pub use scope::Scope;
pub use spare::SPARES;
pub use sys::{cores, cpu_free, ram_bytes};
pub use volume::{Primitive, Space, Tier, Volume, VolumeReport, default_reserve};
