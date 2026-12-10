//! Spare clones (vcs.md section 4): ready clones of the current base, so a create claims one
//! by rename in milliseconds. They count against the budget and are the first thing the
//! pressure order drops. The sender keeps them filled by calling [`Repo::refill_spares`].

use std::fs;

use javelin_model::ActionId;

use crate::{
    ChargeKind, LimitKind, Owner, Repo, Request, Result, Slots, StaleRule, Tier, Trash,
    budget::spare_key, clone, create::trash_folder,
};

/// Ready spare clones kept per repo.
pub const SPARES: usize = 2;

const FILLING: &str = ".filling-";
const DROPPING: &str = ".drop-";

/// A ready spare's name: its base version, then a random part.
fn spare_name(base: u64) -> Result<String> {
    Ok(format!("{base:020}-{}", ActionId::generate()?))
}

fn spare_base(name: &str) -> Option<u64> {
    name.split_once('-').and_then(|(base, _)| base.parse().ok())
}

impl Repo {
    /// Names of ready spares of `base`.
    pub fn spares(&self, base: u64) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(self.repo.spares_dir())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if !name.starts_with('.') && spare_base(&name) == Some(base) {
                out.push(name);
            }
        }
        out.sort();
        Ok(out)
    }

    pub(crate) fn pick_spare(&self, base: u64) -> Result<Option<String>> {
        Ok(self.spares(base)?.into_iter().next())
    }

    /// Fills spares of the current base up to [`SPARES`], each under a clone slot and a
    /// budget reservation, and drops spares of older bases. Never runs the pressure order:
    /// a spare is the first thing pressure drops, so none is made without free headroom.
    /// Sparse-only volumes keep no spares, since they hold no full Layers. Returns how many
    /// were made.
    pub fn refill_spares(&self, trash: &mut dyn Trash) -> Result<usize> {
        if self.machine.volume().tier() != Tier::Clone {
            return Ok(0);
        }
        let Some(base) = self.bases().current()? else {
            return Ok(0);
        };
        self.drop_old_spares(base, trash)?;
        let budget = self.machine.budget();
        let entries = self.bases().index(base)?.entries();
        let mut made = 0;
        while self.spares(base)?.len() < SPARES {
            let name = spare_name(base)?;
            let ready = self.repo.spares_dir().join(&name);
            let key = spare_key(self.repo.name().as_str(), &name);
            let request = Request {
                entries,
                key,
                kind: ChargeKind::Spare,
                layer: None,
                path: Some(ready.clone()),
                leader: None,
                group: None,
                on_stale: StaleRule::ChargeIfExists {
                    path: ready.clone(),
                },
            };
            let Ok(reserved) = budget.try_reserve(&request)? else {
                break;
            };
            let filled = (|| -> Result<bool> {
                let _slot = Slots::new(self.machine.layout(), LimitKind::Clones)
                    .acquire(self.machine.layout())?;
                let Some(lease) = self.bases().lease_version(base)? else {
                    return Ok(false);
                };
                let me = Owner::current()?;
                let filling = self
                    .repo
                    .spares_dir()
                    .join(format!("{FILLING}{}-{}-{name}", me.pid, me.start));
                clone::clone_tree(&lease.tree, &filling)?;
                crate::base::set_root_mode(&filling, 0o755)?;
                fs::rename(&filling, &ready)?;
                Ok(true)
            })();
            match filled {
                Ok(true) => {
                    budget.commit(&reserved)?;
                    made += 1;
                }
                Ok(false) => {
                    budget.release(&reserved)?;
                    break;
                }
                Err(error) => {
                    budget.release(&reserved)?;
                    return Err(error);
                }
            }
        }
        Ok(made)
    }

    /// Spares of a base that is no longer current are of no use: they go to the trash.
    fn drop_old_spares(&self, base: u64, trash: &mut dyn Trash) -> Result<()> {
        for entry in fs::read_dir(self.repo.spares_dir())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || spare_base(&name) == Some(base) {
                continue;
            }
            self.drop_spare(&name, trash)?;
        }
        Ok(())
    }

    /// Claims a spare for dropping by renaming it, then hands it to the trash with its charge.
    fn drop_spare(&self, name: &str, trash: &mut dyn Trash) -> Result<()> {
        let dir = self.repo.spares_dir();
        let doomed = dir.join(format!("{DROPPING}{name}"));
        match fs::rename(dir.join(name), &doomed) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        }
        self.trash_dropped(name, trash)
    }

    fn trash_dropped(&self, name: &str, trash: &mut dyn Trash) -> Result<()> {
        let doomed = self.repo.spares_dir().join(format!("{DROPPING}{name}"));
        let key = spare_key(self.repo.name().as_str(), name);
        let trash_key = format!("trash/{key}");
        let charged = self.machine.budget().rekey(
            &key,
            &trash_key,
            ChargeKind::Trash,
            Some(doomed.clone()),
        )?;
        trash_folder(trash, &doomed, charged.then_some(trash_key.as_str()))
    }

    /// Finishes spare work a killed process left: half-filled spares of a dead filler and
    /// spares claimed for dropping but not yet handed over go to the trash.
    pub(crate) fn recover_spares(&self, trash: &mut dyn Trash) -> Result<()> {
        for entry in fs::read_dir(self.repo.spares_dir())? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(rest) = name.strip_prefix(DROPPING) {
                self.trash_dropped(rest, trash)?;
            } else if let Some(rest) = name.strip_prefix(FILLING) {
                let mut parts = rest.splitn(3, '-');
                let (Some(pid), Some(start)) = (
                    parts.next().and_then(|p| p.parse().ok()),
                    parts.next().and_then(|s| s.parse().ok()),
                ) else {
                    continue;
                };
                let filler = Owner {
                    pid,
                    start,
                    boot: crate::record::current_boot(),
                };
                if !filler.is_alive() {
                    trash_folder(trash, &entry.path(), None)?;
                }
            }
        }
        Ok(())
    }
}
