//! Shared fixtures: a Layer in a temporary folder, its base, and an in-memory save log.

#![allow(dead_code)]

use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use javelin_capture::{
    Checkpoint, Layer, LayerDirs, MemoryBase, MemorySink, Report, Settings, checkpoint,
    hook::{self, Hook},
    journal::{ChangeSource, Coverage, JournalRead},
    scan_layer,
    sink::Recorded,
    stat::{RACY_NS, now_ns},
};
use javelin_model::{ContentId, Mode, RepoPath};

pub fn p(path: &str) -> RepoPath {
    RepoPath::parse(path).unwrap()
}

pub struct Fixture {
    pub _root: tempfile::TempDir,
    pub dirs: LayerDirs,
    pub base: MemoryBase,
    pub settings: Settings,
    pub sink: MemorySink,
}

impl Fixture {
    /// A Layer whose base is `files`, materialized in its folder, with clone stats recorded
    /// long enough after the files were written to be trusted.
    pub fn new(files: &[(&str, &[u8])]) -> Self {
        let root = tempfile::tempdir().unwrap();
        let dirs = LayerDirs {
            folder: root.path().join("layer"),
            control: root.path().join("control"),
            stash: root.path().join("stash"),
        };
        fs::create_dir_all(&dirs.folder).unwrap();
        // The base files look written well before their stats were recorded, as real ones are:
        // a test's rewrite then moves mtime even on a volume whose clock ticks coarsely (NTFS
        // keeps size, mtime, ChangeTime and file ID for a same-size rewrite inside one tick).
        let written_at = SystemTime::now() - Duration::from_secs(10);
        for (path, bytes) in files {
            let full = dirs.folder.join(path);
            write(&full, bytes);
            fs::File::options()
                .write(true)
                .open(&full)
                .unwrap()
                .set_modified(written_at)
                .unwrap();
        }
        let (mut base, _) = MemoryBase::adopt(&dirs.folder).unwrap();
        // Recorded after the files' changes settled. Setting mtime moved ctime to now, so the
        // record is placed past the racy window of that.
        base.set_recorded_at(now_ns() + 2 * RACY_NS);
        Self {
            _root: root,
            dirs,
            base,
            settings: Settings::default(),
            sink: MemorySink::new(),
        }
    }

    pub fn layer(&self) -> Layer<'_> {
        Layer::new(&self.dirs, &self.base, &self.settings)
    }

    /// Runs `f` with the Layer and the sink borrowed side by side.
    pub fn with<T>(&mut self, f: impl FnOnce(Layer<'_>, &mut MemorySink) -> T) -> T {
        let layer = Layer::new(&self.dirs, &self.base, &self.settings);
        f(layer, &mut self.sink)
    }

    pub fn scan(&mut self) -> Report {
        self.with(|layer, sink| scan_layer(layer, sink).unwrap())
    }

    pub fn hook(&mut self, paths: &[&str]) -> Hook {
        let paths: Vec<PathBuf> = paths.iter().map(|path| self.path(path)).collect();
        self.with(|layer, sink| hook::on_paths(layer, sink, &paths).unwrap())
    }

    pub fn checkpoint(&mut self, source: Option<&mut dyn ChangeSource>) -> Checkpoint {
        self.with(|layer, sink| checkpoint::checkpoint(layer, sink, source).unwrap())
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.dirs.folder.join(path)
    }

    pub fn write(&self, path: &str, bytes: &[u8]) {
        write(&self.path(path), bytes);
    }

    /// The last change the log has for a path.
    pub fn logged(&self, path: &str) -> Option<Recorded> {
        self.sink.last(&p(path)).cloned()
    }

    pub fn logged_bytes(&self, path: &str) -> Option<Vec<u8>> {
        self.sink.content_of(&p(path)).map(<[u8]>::to_vec)
    }
}

pub fn write(path: &Path, bytes: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, bytes).unwrap();
}

pub fn written(bytes: &[u8], mode: Mode) -> Recorded {
    Recorded::Write {
        content: ContentId::of(bytes),
        mode,
    }
}

/// A change journal that reports exactly what a test tells it.
#[derive(Default)]
pub struct FakeSource {
    pub paths: Vec<PathBuf>,
    pub rescan: Vec<PathBuf>,
    pub coverage: Option<Coverage>,
    pub commits: usize,
}

impl FakeSource {
    pub fn clean() -> Self {
        Self {
            coverage: Some(Coverage::Clean),
            ..Self::default()
        }
    }

    pub fn unbounded() -> Self {
        Self {
            coverage: Some(Coverage::Unbounded {
                reason: "dropped events".into(),
            }),
            ..Self::default()
        }
    }
}

impl ChangeSource for FakeSource {
    fn read(&mut self, _budget: Duration) -> std::io::Result<JournalRead> {
        Ok(JournalRead {
            paths: self.paths.clone(),
            rescan: self.rescan.clone(),
            coverage: self.coverage.clone().unwrap_or(Coverage::Clean),
        })
    }

    fn commit(&mut self) -> std::io::Result<()> {
        self.paths.clear();
        self.rescan.clear();
        self.commits += 1;
        Ok(())
    }
}
