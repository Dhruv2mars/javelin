//! The per-machine budget of materialized folder entries (vcs.md section 4, "The budget").
//!
//! One record holds the total, the charges (what exists) and the reservations (what is
//! being made). Every change is one read-modify-write under a short file lock that is never
//! held while waiting on anything else. A reservation names its owner (process ID, start
//! time and boot ID, plus a build's group leader and process group), and the next taker of
//! the lock finds a dead owner's reservation stale and settles it by its rule, so a killed
//! reserver never leaks headroom.
//!
//! The record is replaced whole under the lock but not flushed, so the lock stays short
//! even while clones load the disk (a full flush there takes 10 ms or more, and every
//! admission on the machine would queue behind it). A kill loses nothing, since the OS
//! holds the bytes. After a restart, when a power loss may have dropped the last writes,
//! each owner recounts what it charges: Layers and spare clones are recounted from their
//! records and folders by [`crate::Repo::recover`].

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use javelin_model::LayerId;
use javelin_os::FileLock;
use serde::{Deserialize, Serialize};

use crate::{Error, Layout, Owner, Pressure, Result, Tier, Trash, Volume, sys};

/// The smallest default budget, so a tiny machine can still hold a few Layers.
pub const MIN_TOTAL: u64 = 100_000;

/// The default budget: the smaller of one entry per 2 KiB of RAM (the kernel's metadata
/// caches and every tool that walks a tree scale with entries) and one entry per 1 KiB of
/// usable disk (clone metadata is about 0.7 KB per entry on XFS), at least [`MIN_TOTAL`].
/// A 32 GB Mac gets 16.8M entries, inside the spec's 10-20M. Sparse-only volumes get a tenth.
pub fn default_total(ram_bytes: u64, usable_disk: u64, tier: Tier) -> u64 {
    let total = (ram_bytes / 2048).min(usable_disk / 1024).max(MIN_TOTAL);
    match tier {
        Tier::Clone => total,
        Tier::SparseOnly => total / 10,
    }
}

/// What a charge is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeKind {
    Layer,
    Spare,
    /// An item in the trash queue, charged until it is unlinked.
    Trash,
    DependencyTree,
    WarmFolder,
    Stash,
    Recovery,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Charge {
    pub kind: ChargeKind,
    pub entries: u64,
    pub layer: Option<LayerId>,
    /// The folder charged, where one folder is (a spare clone, a trash item).
    pub path: Option<PathBuf>,
}

/// How a stale reservation is settled.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "rule")]
pub enum StaleRule {
    /// Nothing was made, or what was made is cleaned up elsewhere: release it.
    Release,
    /// If `path` exists, the owner got far enough to make the thing (a Layer record, a
    /// spare clone): turn the reservation into its charge. Otherwise release it.
    ChargeIfExists { path: PathBuf },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Reservation {
    pub entries: u64,
    /// The charge key this reservation becomes.
    pub key: String,
    pub kind: ChargeKind,
    pub layer: Option<LayerId>,
    pub path: Option<PathBuf>,
    pub owner: Owner,
    /// A build's group leader (the package manager), which can outlive the wrapper.
    pub leader: Option<Owner>,
    /// A build's process group: the reservation is live while any member is.
    pub group: Option<i32>,
    pub on_stale: StaleRule,
}

impl Reservation {
    fn is_stale(&self) -> bool {
        !self.owner.is_alive()
            && self.leader.as_ref().is_none_or(|leader| !leader.is_alive())
            && self.group.is_none_or(group_is_empty)
    }
}

#[cfg(unix)]
fn group_is_empty(group: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists; nothing is delivered.
    let status = unsafe { libc::kill(-group, 0) };
    status != 0 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

#[cfg(not(unix))]
fn group_is_empty(_: i32) -> bool {
    false
}

/// The machine-wide budget record.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct BudgetRecord {
    pub format: u32,
    pub total: u64,
    pub charges: BTreeMap<String, Charge>,
    pub reservations: BTreeMap<u64, Reservation>,
    pub next_id: u64,
    /// Per repo, the boot its charges were last recounted in.
    #[serde(default)]
    pub recounted: BTreeMap<String, String>,
}

impl BudgetRecord {
    pub fn used(&self) -> u64 {
        self.charges.values().map(|c| c.entries).sum::<u64>()
            + self.reservations.values().map(|r| r.entries).sum::<u64>()
    }

    pub fn available(&self) -> u64 {
        self.total.saturating_sub(self.used())
    }

    fn of_kind(&self, kind: ChargeKind) -> impl Iterator<Item = (&String, &Charge)> {
        self.charges.iter().filter(move |(_, c)| c.kind == kind)
    }

    /// Settles every stale reservation by its rule. True when anything changed.
    fn reclaim(&mut self) -> bool {
        let stale: Vec<u64> = self
            .reservations
            .iter()
            .filter(|(_, r)| r.is_stale())
            .map(|(id, _)| *id)
            .collect();
        for id in &stale {
            let Some(reservation) = self.reservations.remove(id) else {
                continue;
            };
            if let StaleRule::ChargeIfExists { path } = &reservation.on_stale
                && path.exists()
            {
                self.charges
                    .entry(reservation.key.clone())
                    .or_insert_with(|| reservation.charge());
            }
        }
        !stale.is_empty()
    }
}

impl Reservation {
    fn charge(&self) -> Charge {
        Charge {
            kind: self.kind,
            entries: self.entries,
            layer: self.layer,
            path: self.path.clone(),
        }
    }
}

pub fn layer_key(id: &LayerId) -> String {
    format!("layer/{id}")
}

pub fn spare_key(repo: &str, name: &str) -> String {
    format!("spare/{repo}/{name}")
}

/// What to reserve.
#[derive(Clone, Debug)]
pub struct Request {
    pub entries: u64,
    pub key: String,
    pub kind: ChargeKind,
    pub layer: Option<LayerId>,
    pub path: Option<PathBuf>,
    pub leader: Option<Owner>,
    pub group: Option<i32>,
    pub on_stale: StaleRule,
}

impl Request {
    /// A Layer's scope. Stale, it becomes the Layer's charge only if its record was written.
    /// The charge names the Layer's folder (the record's), so a recount finds it.
    pub fn layer(id: LayerId, entries: u64, record: &Path) -> Self {
        Self {
            entries,
            key: layer_key(&id),
            kind: ChargeKind::Layer,
            layer: Some(id),
            path: record.parent().map(Path::to_path_buf),
            leader: None,
            group: None,
            on_stale: StaleRule::ChargeIfExists {
                path: record.to_path_buf(),
            },
        }
    }
}

/// A granted reservation. Turn it into its charge with [`Budget::commit`] or give it back
/// with [`Budget::release`]; if the owner dies first, the next lock taker settles it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reserved {
    pub id: u64,
    pub entries: u64,
    pub key: String,
}

/// Why a reservation didn't fit.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Shortfall {
    pub needed: u64,
    pub available: u64,
    /// Entries held by the trash queue, which come back as it drains.
    pub in_trash: u64,
}

/// The budget of one machine.
#[derive(Clone, Debug)]
pub struct Budget {
    layout: Layout,
    volume: Volume,
}

impl Budget {
    /// Opens the budget, creating its record with [`default_total`] on first use.
    pub fn open(layout: &Layout, volume: &Volume) -> Result<Self> {
        let budget = Self {
            layout: layout.clone(),
            volume: volume.clone(),
        };
        budget.update(|_| Ok(()))?;
        Ok(budget)
    }

    /// One read-modify-write under the budget lock. Stale reservations are settled first.
    pub(crate) fn update<R>(&self, f: impl FnOnce(&mut BudgetRecord) -> Result<R>) -> Result<R> {
        self.volume.check(&self.layout.machine_dir())?;
        let _lock = FileLock::acquire(&self.layout.budget_lock())?;
        let path = self.layout.budget_record();
        let mut record = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| Error::Corrupt(format!("budget record: {e}")))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => self.fresh_record()?,
            Err(e) => return Err(e.into()),
        };
        let before = record.clone();
        record.reclaim();
        let out = f(&mut record)?;
        if record != before || !path.exists() {
            let bytes = serde_json::to_vec(&record).map_err(io::Error::other)?;
            javelin_os::write_atomic(&path, &bytes, false)?;
        }
        Ok(out)
    }

    fn fresh_record(&self) -> Result<BudgetRecord> {
        let usable = self.volume.space()?.usable();
        Ok(BudgetRecord {
            format: 1,
            total: default_total(sys::ram_bytes()?, usable, self.volume.tier()),
            ..BudgetRecord::default()
        })
    }

    /// The record now, with stale reservations settled.
    pub fn record(&self) -> Result<BudgetRecord> {
        self.update(|record| Ok(record.clone()))
    }

    /// Sets this machine's total, measured or chosen by the owner.
    pub fn set_total(&self, total: u64) -> Result<()> {
        self.update(|record| {
            record.total = total;
            Ok(())
        })
    }

    /// Reserves if the request fits now; never runs the pressure order.
    pub fn try_reserve(
        &self,
        request: &Request,
    ) -> Result<std::result::Result<Reserved, Shortfall>> {
        self.volume.require_space()?;
        let owner = Owner::current()?;
        self.update(|record| {
            if request.entries > record.available() {
                return Ok(Err(Shortfall {
                    needed: request.entries,
                    available: record.available(),
                    in_trash: record
                        .of_kind(ChargeKind::Trash)
                        .map(|(_, c)| c.entries)
                        .sum(),
                }));
            }
            let id = record.next_id;
            record.next_id += 1;
            record.reservations.insert(
                id,
                Reservation {
                    entries: request.entries,
                    key: request.key.clone(),
                    kind: request.kind,
                    layer: request.layer,
                    path: request.path.clone(),
                    owner: owner.clone(),
                    leader: request.leader.clone(),
                    group: request.group,
                    on_stale: request.on_stale.clone(),
                },
            );
            Ok(Ok(Reserved {
                id,
                entries: request.entries,
                key: request.key.clone(),
            }))
        })
    }

    /// Admits and reserves, running the pressure order while it doesn't fit: spare clones
    /// (dropped here), then unlinked dependency trees, warm build folders and the least
    /// recently used Layers (the caller's hooks), waiting on the trash where it holds the
    /// difference. Each step runs holding no budget lock. If nothing frees enough, refuses
    /// with `budget_exceeded`, naming the Layers whose closing would.
    pub fn admit(&self, request: &Request, pressure: &mut dyn Pressure) -> Result<Reserved> {
        let mut step = 0;
        loop {
            let short = match self.try_reserve(request)? {
                Ok(reserved) => return Ok(reserved),
                Err(short) => short,
            };
            let missing = short.needed - short.available;
            if short.in_trash > 0 && step > 0 {
                pressure.wait_for_trash(missing.min(short.in_trash))?;
                if let Ok(reserved) = self.try_reserve(request)? {
                    return Ok(reserved);
                }
            }
            match step {
                0 => {
                    self.drop_spares(missing, pressure)?;
                }
                1 => pressure.evict_unlinked_trees(missing)?,
                2 => pressure.drop_warm_folders(missing)?,
                3 => pressure.hibernate_least_recent(missing)?,
                _ => return Err(self.exceeded(request.entries)?),
            }
            step += 1;
        }
    }

    fn exceeded(&self, needed: u64) -> Result<Error> {
        let record = self.record()?;
        let available = record.available();
        let missing = needed.saturating_sub(available);
        let mut layers: Vec<(u64, LayerId)> = record
            .of_kind(ChargeKind::Layer)
            .filter_map(|(_, c)| c.layer.map(|id| (c.entries, id)))
            .collect();
        layers.sort_by(|a, b| b.cmp(a));
        let mut close = Vec::new();
        let mut freed = 0;
        for (entries, id) in layers {
            if freed >= missing {
                break;
            }
            freed += entries;
            close.push(id);
        }
        Ok(Error::BudgetExceeded {
            needed,
            available,
            close,
        })
    }

    /// Pressure step 1: spare clones go to the trash. A spare is claimed for dropping by
    /// renaming it, so a create claiming the same spare can't also win it. Returns the
    /// entries handed to the trash.
    pub fn drop_spares(&self, needed: u64, trash: &mut dyn Trash) -> Result<u64> {
        let spares: Vec<(String, Charge)> = self
            .record()?
            .of_kind(ChargeKind::Spare)
            .map(|(k, c)| (k.clone(), c.clone()))
            .collect();
        let mut dropped = 0;
        for (key, charge) in spares {
            if dropped >= needed {
                break;
            }
            let Some(path) = &charge.path else { continue };
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("spare");
            let doomed = path.with_file_name(format!(".drop-{name}"));
            match fs::rename(path, &doomed) {
                Ok(()) => {}
                // A create claimed it first.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            }
            let trash_key = format!("trash/{key}");
            self.rekey(&key, &trash_key, ChargeKind::Trash, Some(doomed.clone()))?;
            trash.trash(&doomed, Some(&trash_key))?;
            dropped += charge.entries;
        }
        Ok(dropped)
    }

    /// Turns a reservation into the charge under its key, in one update. Idempotent: a
    /// reservation already settled into its charge is left as it is.
    pub fn commit(&self, reserved: &Reserved) -> Result<()> {
        self.update(|record| {
            if let Some(reservation) = record.reservations.remove(&reserved.id) {
                record
                    .charges
                    .entry(reservation.key.clone())
                    .or_insert_with(|| reservation.charge());
                Ok(())
            } else if record.charges.contains_key(&reserved.key) {
                Ok(())
            } else {
                Err(Error::NotFound(format!("reservation {}", reserved.id)))
            }
        })
    }

    pub fn release(&self, reserved: &Reserved) -> Result<()> {
        self.update(|record| {
            record.reservations.remove(&reserved.id);
            Ok(())
        })
    }

    pub fn charged(&self, key: &str) -> Result<Option<Charge>> {
        self.update(|record| Ok(record.charges.get(key).cloned()))
    }

    /// Adds or replaces a charge.
    pub fn charge(&self, key: &str, charge: Charge) -> Result<()> {
        self.update(|record| {
            record.charges.insert(key.to_owned(), charge);
            Ok(())
        })
    }

    /// Credits `entries` unlinked from the charge under `key` (the trash drainer, as it
    /// goes); the charge goes once nothing of it is left. A missing charge is left missing.
    pub fn credit(&self, key: &str, entries: u64) -> Result<()> {
        self.update(|record| {
            if let Some(charge) = record.charges.get_mut(key) {
                charge.entries = charge.entries.saturating_sub(entries);
                if charge.entries == 0 {
                    record.charges.remove(key);
                }
            }
            Ok(())
        })
    }

    /// Releases a charge (the trash drainer, once an item is unlinked).
    pub fn uncharge(&self, key: &str) -> Result<Option<Charge>> {
        self.update(|record| Ok(record.charges.remove(key)))
    }

    /// Moves a charge to a new key, kind and path in one update. Idempotent: when `from` is
    /// gone and `to` exists, it was already moved. False when neither exists.
    pub fn rekey(
        &self,
        from: &str,
        to: &str,
        kind: ChargeKind,
        path: Option<PathBuf>,
    ) -> Result<bool> {
        self.update(|record| match record.charges.remove(from) {
            Some(mut charge) => {
                charge.kind = kind;
                charge.path = path;
                record.charges.insert(to.to_owned(), charge);
                Ok(true)
            }
            None => Ok(record.charges.contains_key(to)),
        })
    }

    /// Moves a spare's charge onto a Layer that claimed it; `dir` is the Layer's folder.
    pub fn claim_spare_charge(
        &self,
        spare: &str,
        layer: LayerId,
        entries: u64,
        dir: &Path,
    ) -> Result<()> {
        self.update(|record| {
            let key = layer_key(&layer);
            if record.charges.remove(spare).is_some() || !record.charges.contains_key(&key) {
                record.charges.insert(
                    key,
                    Charge {
                        kind: ChargeKind::Layer,
                        entries,
                        layer: Some(layer),
                        path: Some(dir.to_path_buf()),
                    },
                );
            }
            Ok(())
        })
    }

    /// Sets a Layer's charge to `entries` (its scope changed), adding it if missing; `dir`
    /// is the Layer's folder.
    pub fn recharge_layer(&self, layer: LayerId, entries: u64, dir: &Path) -> Result<()> {
        self.charge(
            &layer_key(&layer),
            Charge {
                kind: ChargeKind::Layer,
                entries,
                layer: Some(layer),
                path: Some(dir.to_path_buf()),
            },
        )
    }

    /// Brings one repo's Layer and spare charges in line with its records and folders, once
    /// per boot (see the module docs). `layers` are the repo's Layer records with their
    /// folders; `spares` its ready spare folders with their entry counts. Charges of Layers
    /// whose record is gone are dropped, materializing and live Layers are charged their
    /// entries, lazy ones nothing; hibernated and recovering Layers are left to their owners.
    pub(crate) fn recount_repo(
        &self,
        repo: &str,
        layers_dir: &Path,
        spares_dir: &Path,
        layers: &[(crate::LayerRecord, PathBuf)],
        spares: &[(String, PathBuf, u64)],
    ) -> Result<bool> {
        let boot = crate::record::current_boot();
        if boot.is_empty() {
            return Ok(false);
        }
        self.update(|record| {
            if record.recounted.get(repo) == Some(&boot) {
                return Ok(false);
            }
            // Existence is checked now, under the lock, so a create that finished after
            // `layers` was read keeps its charge.
            record.charges.retain(|_, charge| {
                let Some(path) = &charge.path else {
                    return true;
                };
                match charge.kind {
                    ChargeKind::Layer if path.starts_with(layers_dir) => {
                        path.join("layer.json").exists()
                    }
                    ChargeKind::Spare if path.starts_with(spares_dir) => path.exists(),
                    _ => true,
                }
            });
            for (layer, dir) in layers {
                let key = layer_key(&layer.id);
                match layer.state {
                    crate::LayerState::Materializing | crate::LayerState::Live => {
                        record.charges.insert(
                            key,
                            Charge {
                                kind: ChargeKind::Layer,
                                entries: layer.entries,
                                layer: Some(layer.id),
                                path: Some(dir.clone()),
                            },
                        );
                    }
                    crate::LayerState::Lazy => {
                        record.charges.remove(&key);
                    }
                    crate::LayerState::Hibernated | crate::LayerState::Recovering => {}
                }
            }
            for (name, path, entries) in spares {
                if path.exists() {
                    record
                        .charges
                        .entry(spare_key(repo, name))
                        .or_insert_with(|| Charge {
                            kind: ChargeKind::Spare,
                            entries: *entries,
                            layer: None,
                            path: Some(path.clone()),
                        });
                }
            }
            record.recounted.insert(repo.to_owned(), boot.clone());
            Ok(true)
        })
    }
}
