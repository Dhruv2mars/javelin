//! The machine side of Layers (docs/architecture/vcs.md section 4): where things live on a
//! machine, how a Layer folder is made by copy-on-write clone, the entry budget and adaptive
//! limits that keep 100 to 1,000 Layers from hammering the machine, the trash queue every
//! delete goes through (with a byte check before any discard), hibernation and sparse scope.
//!
//! This crate owns the on-disk layout. The other local-core crates take explicit folders, so
//! only this one decides where they are.

pub mod at;
pub mod hibernate;
pub mod procs;
pub mod scope;
pub mod trash;

#[cfg(all(test, unix))]
mod testkit;
