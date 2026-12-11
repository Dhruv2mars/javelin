//! [`MachineLogs`]: the sender's [`LayerLogs`] over every Layer's real save log on the
//! machine. The logs are the queue: the sender reads raw frames straight from them and records
//! what the node acknowledged as each log's uploaded mark.

use std::{
    collections::HashMap,
    fs, io,
    path::PathBuf,
    sync::{Mutex, MutexGuard},
};

use javelin_log::{
    Body, LogReader, Record, decode_frame, reconcile_uploaded, set_uploaded, uploaded,
};
use javelin_machine::{LayerPaths, Layout};
use javelin_model::{ContentId, LayerId, Position};
use javelin_sender::{Frame, LayerLogs, LogPositions, PublishRequest, Settled};

use crate::{error::log_io, recover};

/// Every Layer log under one machine root.
pub struct MachineLogs {
    layout: Layout,
    /// Readers kept open between calls, by Layer: refreshing one costs a directory listing,
    /// opening one costs every segment's footer.
    readers: Mutex<HashMap<LayerId, (LayerPaths, LogReader)>>,
    /// Which Layer's log holds each chunk the sender was shown.
    chunks: Mutex<HashMap<ContentId, LayerId>>,
}

impl MachineLogs {
    pub fn new(layout: Layout) -> Self {
        Self {
            layout,
            readers: Mutex::new(HashMap::new()),
            chunks: Mutex::new(HashMap::new()),
        }
    }

    fn readers(&self) -> MutexGuard<'_, HashMap<LayerId, (LayerPaths, LogReader)>> {
        self.readers.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every Layer folder on the machine, across repos.
    fn all_layers(&self) -> io::Result<Vec<LayerPaths>> {
        let mut out = Vec::new();
        for repo in read_dir_names(&self.layout.repos_dir())? {
            let layers = self.layout.repos_dir().join(&repo).join("layers");
            for name in read_dir_names(&layers)? {
                if let Ok(id) = LayerId::parse(&name) {
                    out.push(LayerPaths::new(id, layers.join(&name)));
                }
            }
        }
        Ok(out)
    }

    /// The Layer's folders, or `None` once the Layer is gone.
    fn find(&self, layer: LayerId) -> io::Result<Option<LayerPaths>> {
        if let Some((paths, _)) = self.readers().get(&layer)
            && paths.dir().is_dir()
        {
            return Ok(Some(paths.clone()));
        }
        let name = layer.to_string();
        for repo in read_dir_names(&self.layout.repos_dir())? {
            let dir = self
                .layout
                .repos_dir()
                .join(&repo)
                .join("layers")
                .join(&name);
            if dir.is_dir() {
                return Ok(Some(LayerPaths::new(layer, dir)));
            }
        }
        Ok(None)
    }

    /// The Layer's control folder, or `None` once the Layer is gone.
    pub(crate) fn control_dir(&self, layer: LayerId) -> io::Result<Option<PathBuf>> {
        Ok(self.find(layer)?.map(|paths| paths.control_dir()))
    }

    /// Runs `f` on the Layer's reader, refreshed. `None` when the Layer is gone or has no
    /// log yet (nothing was ever saved).
    fn with_reader<R>(
        &self,
        layer: LayerId,
        f: impl FnOnce(&mut LogReader) -> javelin_log::Result<R>,
    ) -> io::Result<Option<R>> {
        let Some(paths) = self.find(layer)? else {
            self.readers().remove(&layer);
            return Ok(None);
        };
        if !paths.log_dir().is_dir() {
            return Ok(None);
        }
        let mut readers = self.readers();
        let reader = match readers.entry(layer) {
            std::collections::hash_map::Entry::Occupied(found) => {
                let (_, reader) = found.into_mut();
                reader.refresh().map_err(log_io)?;
                reader
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                let reader = LogReader::open(paths.log_dir()).map_err(log_io)?;
                &mut slot.insert((paths, reader)).1
            }
        };
        f(reader).map(Some).map_err(log_io)
    }
}

fn read_dir_names(dir: &std::path::Path) -> io::Result<Vec<String>> {
    match fs::read_dir(dir) {
        Ok(entries) => {
            let mut names = Vec::new();
            for entry in entries {
                if let Ok(name) = entry?.file_name().into_string() {
                    names.push(name);
                }
            }
            Ok(names)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

/// A raw record frame as the sender carries it, with the facts the node checks without
/// parsing it.
pub fn frame_of(position: Position, bytes: &[u8]) -> javelin_log::Result<Frame> {
    let (_, record) = decode_frame(bytes)?;
    let mut frame = Frame::new(position, bytes.to_vec());
    match &record {
        Record::Save(save) | Record::Release(save) => {
            frame.contents.push(save.content);
            if let Body::Chunks(chunks) | Body::Reclaimed { chunks } = &save.body {
                frame.chunks = chunks.iter().map(|chunk| chunk.id).collect();
            }
        }
        Record::Checkpoint(checkpoint) => {
            frame.checkpoint = Some(ContentId::from_bytes(checkpoint.state_hash.0));
        }
        _ => {}
    }
    Ok(frame)
}

impl LayerLogs for MachineLogs {
    fn unsent_layers(&self) -> io::Result<Vec<LayerId>> {
        let mut out = Vec::new();
        for paths in self.all_layers()? {
            if !paths.log_dir().is_dir() {
                continue;
            }
            let positions = javelin_log::positions(paths.log_dir()).map_err(log_io)?;
            if positions.saved > positions.uploaded {
                out.push(paths.layer);
            }
        }
        Ok(out)
    }

    fn positions(&self, layer: LayerId) -> io::Result<Option<LogPositions>> {
        let Some(paths) = self.find(layer)? else {
            return Ok(None);
        };
        if !paths.log_dir().is_dir() {
            return Ok(Some(LogPositions::default()));
        }
        let positions = javelin_log::positions(paths.log_dir()).map_err(log_io)?;
        Ok(Some(LogPositions {
            tail: positions.saved,
            acknowledged: positions.uploaded,
        }))
    }

    fn read_frames(
        &self,
        layer: LayerId,
        after: Position,
        max_bytes: usize,
    ) -> io::Result<Vec<Frame>> {
        let frames = self.with_reader(layer, |reader| {
            let tail = reader.saved();
            if after >= tail {
                return Ok(Vec::new());
            }
            let raw = reader.raw_frames(after.next()..=tail, max_bytes)?;
            raw.frames
                .iter()
                .map(|at| frame_of(at.position, &raw.bytes[at.offset..at.offset + at.len]))
                .collect()
        })?;
        let frames = frames.unwrap_or_default();
        let mut chunks = self.chunks.lock().unwrap_or_else(|e| e.into_inner());
        for frame in &frames {
            for id in &frame.chunks {
                chunks.insert(*id, layer);
            }
        }
        Ok(frames)
    }

    fn chunk(&self, id: ContentId) -> io::Result<Vec<u8>> {
        let owner = self
            .chunks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .copied();
        if let Some(layer) = owner
            && let Some(Some(bytes)) = self.with_reader(layer, |reader| reader.read_chunk(&id))?
        {
            return Ok(bytes);
        }
        // Not seen in a frame this sender read (a restart): any Layer's log may hold it.
        for paths in self.all_layers()? {
            if let Some(Some(bytes)) =
                self.with_reader(paths.layer, |reader| reader.read_chunk(&id))?
            {
                return Ok(bytes);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no Layer log on this machine holds chunk {id}"),
        ))
    }

    fn record_acknowledged(&self, layer: LayerId, through: Position) -> io::Result<()> {
        let Some(paths) = self.find(layer)? else {
            return Ok(());
        };
        let dir = paths.log_dir();
        if !dir.is_dir() || uploaded(&dir).map_err(log_io)? >= through {
            return Ok(());
        }
        set_uploaded(&dir, through).map_err(log_io)?;
        Ok(())
    }

    fn resend_pending(&self, layer: LayerId) -> io::Result<bool> {
        Ok(self
            .find(layer)?
            .is_some_and(|paths| recover::resend_marked(&paths)))
    }

    fn keep_dropped(&self, layer: LayerId, frames: &[Frame]) -> io::Result<()> {
        let Some(paths) = self.find(layer)? else {
            return Ok(());
        };
        recover::keep_node_tail(&paths, frames)
    }

    fn rebased(&self, layer: LayerId, through: Position) -> io::Result<()> {
        let Some(paths) = self.find(layer)? else {
            return Ok(());
        };
        if paths.log_dir().is_dir() {
            reconcile_uploaded(paths.log_dir(), through).map_err(log_io)?;
        }
        recover::clear_resend(&paths)
    }

    fn publish_settled(
        &self,
        layer: LayerId,
        request: &PublishRequest,
        settled: &Settled,
    ) -> io::Result<()> {
        let Some(paths) = self.find(layer)? else {
            return Ok(());
        };
        crate::publish::record_settled(&paths.control_dir(), request, settled)
    }

    fn save_lock(&self, layer: LayerId) -> PathBuf {
        match self.find(layer) {
            Ok(Some(paths)) => paths.save_lock,
            // A Layer that is gone: a lock no one else takes, so the sender's removal of its
            // item proceeds.
            _ => self
                .layout
                .machine_dir()
                .join("gone")
                .join(format!("{layer}.lock")),
        }
    }
}
