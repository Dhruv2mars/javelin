use std::path::{Path, PathBuf};

use javelin_model::LayerId;

use crate::{Bases, Budget, Error, LayerRecord, Layout, RepoLayout, RepoName, Result, Volume};

/// One machine's Javelin root: its layout, volume and budget.
#[derive(Clone, Debug)]
pub struct Machine {
    layout: Layout,
    volume: Volume,
    budget: Budget,
}

impl Machine {
    /// Makes the root and its folders, detects the volume's tier and writes the marker.
    /// Safe to run again.
    pub fn init(root: impl Into<PathBuf>) -> Result<Self> {
        let layout = Layout::new(root);
        let volume = Volume::init(&layout)?;
        let budget = Budget::open(&layout, &volume)?;
        Ok(Self {
            layout,
            volume,
            budget,
        })
    }

    /// Opens an existing root, refusing when its volume isn't mounted.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let layout = Layout::new(root);
        let volume = Volume::open(&layout)?;
        let budget = Budget::open(&layout, &volume)?;
        Ok(Self {
            layout,
            volume,
            budget,
        })
    }

    pub fn layout(&self) -> &Layout {
        &self.layout
    }

    pub fn volume(&self) -> &Volume {
        &self.volume
    }

    pub fn budget(&self) -> &Budget {
        &self.budget
    }

    /// One repo on this machine; its folders are made on first use.
    pub fn repo(&self, name: &RepoName) -> Result<Repo> {
        let repo = self.layout.repo(name);
        self.volume.check(&self.layout.repos_dir())?;
        repo.create()?;
        Ok(Repo {
            machine: self.clone(),
            repo,
        })
    }
}

/// One repo's Layers, base copies and spare clones on this machine.
#[derive(Clone, Debug)]
pub struct Repo {
    pub(crate) machine: Machine,
    pub(crate) repo: RepoLayout,
}

impl Repo {
    pub fn machine(&self) -> &Machine {
        &self.machine
    }

    pub fn layout(&self) -> &RepoLayout {
        &self.repo
    }

    pub fn bases(&self) -> Bases<'_> {
        Bases::new(&self.repo, &self.machine.volume)
    }

    /// The Layer's record, or `not_found`.
    pub fn layer(&self, id: &LayerId) -> Result<LayerRecord> {
        LayerRecord::read(&self.repo.layer(id).record())?
            .ok_or_else(|| Error::NotFound(format!("Layer {id}")))
    }

    /// The folder agents work in.
    pub fn work_dir(&self, id: &LayerId) -> PathBuf {
        self.repo.layer(id).work_dir()
    }

    /// Every Layer with a record, in ID order.
    pub fn layers(&self) -> Result<Vec<LayerRecord>> {
        let mut out = Vec::new();
        for id in self.layer_ids()? {
            if let Some(record) = LayerRecord::read(&self.repo.layer(&id).record())? {
                out.push(record);
            }
        }
        Ok(out)
    }

    /// IDs of every Layer folder, finished or not.
    pub(crate) fn layer_ids(&self) -> Result<Vec<LayerId>> {
        let mut ids = Vec::new();
        for entry in std::fs::read_dir(self.repo.layers_dir())? {
            if let Some(id) = entry?
                .file_name()
                .to_str()
                .and_then(|name| LayerId::parse(name).ok())
            {
                ids.push(id);
            }
        }
        ids.sort();
        Ok(ids)
    }

    pub(crate) fn check(&self, path: &Path) -> Result<()> {
        self.machine.volume.check(path)
    }
}
