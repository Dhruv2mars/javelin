//! The sender (vcs.md section 3, "Processes on the machine"; section 8, "The sender"). One per
//! machine, on demand. It holds the sender lock for its whole life, which only marks it alive,
//! and keeps nothing of its own: the logs and the queue folder are the queue, so it can be
//! killed at any point and a restart continues.
//!
//! The loop is a state machine over an injected [`Clock`]: each [`Sender::step`] looks at the
//! queue once, starts what is due and says when to look again or that it is time to exit.
//! Uploads run on worker threads, at most one per Layer at a time.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::PathBuf,
    sync::{Arc, mpsc},
    time::Duration,
};

use javelin_model::{ActionId, DeviceId, LayerId, Position};
use javelin_os::{FileLock, ProcessRef};

use crate::{
    clock::Clock,
    drain::{Prepared, PublishSent, SendError, Shared},
    logs::LayerLogs,
    node::{Node, Nodes},
    queue::{ItemName, ParkReason, PublishItem, QueueFolder, Why},
    start::{Waker, wake_sender},
    sync::{backoff, jitter},
};

/// The files the sender and sync use. All explicit: only the machine layout decides them.
#[derive(Clone, Debug)]
pub struct SenderPaths {
    /// The queue folder the OS retry job watches.
    pub queue: PathBuf,
    /// Its sibling for conflicted, refused and unsendable items.
    pub unsendable: PathBuf,
    /// The sender lock; held for the sender's whole life.
    pub lock: PathBuf,
    /// A socket a checkpoint pokes to have the sender look at once (Unix).
    pub wake: PathBuf,
    /// The adaptive limits file, for the load-probe and admission jobs.
    pub limits: PathBuf,
    /// The Linux watcher's heartbeat; a stale one gets the sender killed and restarted.
    pub heartbeat: PathBuf,
}

impl SenderPaths {
    pub fn queue_folder(&self) -> QueueFolder {
        QueueFolder::new(&self.queue, &self.unsendable)
    }
}

/// The numbers the spec fixes, adjustable for tests and probes.
#[derive(Clone, Debug)]
pub struct Settings {
    /// Saves coalesce into one batch per Layer per window.
    pub window: Duration,
    /// Exit after this long with nothing to do.
    pub idle_exit: Duration,
    /// Largest batch; a window holding more is split.
    pub max_batch_bytes: usize,
    /// Retries are at most this far apart.
    pub max_backoff: Duration,
    /// With the OS retry job installed, unsent network work to an unreachable node is no
    /// reason to stay alive.
    pub retry_job_installed: bool,
    pub max_concurrent_uploads: usize,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            window: Duration::from_secs(2),
            idle_exit: Duration::from_secs(30),
            max_batch_bytes: 8 * 1024 * 1024,
            max_backoff: Duration::from_secs(60),
            retry_job_installed: false,
            max_concurrent_uploads: 4,
        }
    }
}

/// What the sender and sync are wired to.
#[derive(Clone)]
pub struct Parts {
    pub paths: SenderPaths,
    pub logs: Arc<dyn LayerLogs>,
    pub nodes: Arc<dyn Nodes>,
    pub device: DeviceId,
    pub clock: Arc<dyn Clock>,
}

impl Parts {
    pub(crate) fn shared(&self, settings: &Settings) -> Shared {
        Shared::new(
            self.paths.queue_folder(),
            self.logs.clone(),
            self.device,
            settings.max_batch_bytes,
        )
    }
}

pub struct JobContext<'a> {
    pub paths: &'a SenderPaths,
    pub now: Duration,
}

/// Other work the sender hosts (the trash drain, spare clones, the Linux watcher, the load
/// probe, and keep-alive checks for running clones, scans and builds). A job with work keeps
/// the sender alive. `step` does a bounded slice of work on the sender's loop and returns
/// within about 100 ms; a job that needs its own thread (the watcher) starts one itself.
pub trait Job: Send {
    fn name(&self) -> &str;
    fn has_work(&mut self, context: &JobContext<'_>) -> io::Result<bool>;
    fn step(&mut self, _context: &JobContext<'_>) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Step {
    /// Look again at this clock time, or sooner when woken.
    Sleep(Duration),
    Exit,
}

#[derive(Clone, Copy, Debug, Default)]
struct Backoff {
    attempts: u32,
    next_at: Duration,
    unreachable: bool,
}

enum Done {
    Upload {
        repo: String,
        layers: Vec<LayerId>,
        result: Result<bool, SendError>,
    },
    Publish {
        repo: String,
        layer: LayerId,
        action: ActionId,
        result: Result<PublishSent, SendError>,
    },
}

pub struct Sender {
    shared: Arc<Shared>,
    parts: Parts,
    settings: Settings,
    jobs: Vec<Box<dyn Job>>,
    /// Layers with an upload or Publish in flight, and their repo.
    uploading: BTreeMap<LayerId, String>,
    publishing: BTreeMap<LayerId, String>,
    running: usize,
    repos: BTreeMap<String, Backoff>,
    /// Queued Publishes the node holds undecided, by action: each is asked again with its own
    /// backoff, and its entry goes when that action leaves the queue.
    unresolved: BTreeMap<ActionId, (LayerId, Backoff)>,
    next_window: Duration,
    last_reason: Duration,
    done_tx: mpsc::Sender<Done>,
    done_rx: mpsc::Receiver<Done>,
    job_errors: u64,
}

impl Sender {
    pub fn new(parts: Parts, settings: Settings, jobs: Vec<Box<dyn Job>>) -> Self {
        let now = parts.clock.now();
        let (done_tx, done_rx) = mpsc::channel();
        Self {
            shared: Arc::new(parts.shared(&settings)),
            next_window: now + settings.window,
            last_reason: now,
            parts,
            settings,
            jobs,
            uploading: BTreeMap::new(),
            publishing: BTreeMap::new(),
            running: 0,
            repos: BTreeMap::new(),
            unresolved: BTreeMap::new(),
            done_tx,
            done_rx,
            job_errors: 0,
        }
    }

    /// Layers with an upload in flight now.
    pub fn uploading(&self) -> Vec<LayerId> {
        self.uploading.keys().copied().collect()
    }

    /// Job calls that failed. A failing job never stops the sender.
    pub fn job_errors(&self) -> u64 {
        self.job_errors
    }

    /// Waits until every upload and Publish in flight has finished and takes in the results.
    pub fn settle(&mut self) {
        while self.running > 0 {
            match self.done_rx.recv() {
                Ok(done) => {
                    let now = self.parts.clock.now();
                    self.absorb(done, now);
                }
                Err(_) => break,
            }
        }
    }

    fn absorb(&mut self, done: Done, now: Duration) {
        self.running -= 1;
        let (repo, failure) = match done {
            Done::Upload {
                repo,
                layers,
                result,
            } => {
                layers.iter().for_each(|layer| {
                    self.uploading.remove(layer);
                });
                (repo, result.err())
            }
            Done::Publish {
                repo,
                layer,
                action,
                result,
            } => {
                self.publishing.remove(&layer);
                match &result {
                    // Undecided, or its log not yet there: never asked again at once.
                    Ok(PublishSent::InFlight | PublishSent::Waiting) => {
                        let (_, state) = self
                            .unresolved
                            .entry(action)
                            .or_insert((layer, Backoff::default()));
                        state.attempts += 1;
                        state.next_at =
                            now + backoff(state.attempts, jitter(), self.settings.max_backoff);
                    }
                    Ok(_) => {
                        self.unresolved.remove(&action);
                    }
                    Err(_) => {}
                }
                (repo, result.err())
            }
        };
        let max = self.settings.max_backoff;
        let state = self.repos.entry(repo).or_default();
        match failure {
            None | Some(SendError::Node(crate::node::NodeError::Unauthorized(_))) => {
                *state = Backoff::default()
            }
            Some(error) => {
                state.attempts += 1;
                state.unreachable = error.is_offline();
                state.next_at = now + backoff(state.attempts, jitter(), max);
            }
        }
    }

    /// One look at the queue: start what is due, then say when to look again, or exit.
    pub fn step(&mut self) -> io::Result<Step> {
        let now = self.parts.clock.now();
        while let Ok(done) = self.done_rx.try_recv() {
            self.absorb(done, now);
        }
        let window_due = now >= self.next_window;
        while self.next_window <= now {
            self.next_window += self.settings.window;
        }
        let items = self.shared.queue.list()?;
        // Sendable network work exists, and some of it is for a node not known to be down.
        let mut network = false;
        let mut reachable = false;
        let mut due: BTreeMap<String, (Arc<dyn Node>, Vec<LayerId>)> = BTreeMap::new();
        for item in &items.layers {
            if let Some(repo) = self.uploading.get(&item.layer) {
                network = true;
                reachable |= !self.repos.get(repo).is_some_and(|s| s.unreachable);
                continue;
            }
            let Some(positions) = self.shared.logs.positions(item.layer)? else {
                self.shared.queue.remove(ItemName::Layer(item.layer))?;
                continue;
            };
            let unregistered =
                positions.acknowledged == Position::ZERO && !self.shared.is_registered(item.layer);
            if positions.tail <= positions.acknowledged && !unregistered {
                self.shared.finish_layer_item(item.layer)?;
                continue;
            }
            let Some(route) = self.parts.nodes.route(item.layer)? else {
                self.park_no_route(ItemName::Layer(item.layer))?;
                continue;
            };
            network = true;
            let state = self.repos.get(&route.repo).copied().unwrap_or_default();
            reachable |= !state.unreachable;
            if now < state.next_at {
                continue;
            }
            // Saves wait for the window; a checkpoint's request, a Layer create with nothing
            // saved yet, and a retry whose backoff has run out go at once.
            let send_now = item
                .send_now
                .is_some_and(|through| through > positions.acknowledged);
            let register_only = unregistered && positions.tail == Position::ZERO;
            if window_due || send_now || register_only || state.attempts > 0 {
                due.entry(route.repo)
                    .or_insert_with(|| (route.node, Vec::new()))
                    .1
                    .push(item.layer);
            }
        }
        // Backoff belongs to an action: it goes once its Layer has no queued Publish.
        self.unresolved
            .retain(|_, (layer, _)| items.publishes.binary_search(layer).is_ok());
        let mut publishes: Vec<(String, Arc<dyn Node>, LayerId)> = Vec::new();
        for &layer in &items.publishes {
            if let Some(repo) = self.publishing.get(&layer) {
                network = true;
                reachable |= !self.repos.get(repo).is_some_and(|s| s.unreachable);
                continue;
            }
            if !self.shared.queue.contains(ItemName::Publish(layer)) {
                continue;
            }
            let Some(route) = self.parts.nodes.route(layer)? else {
                self.park_no_route(ItemName::Publish(layer))?;
                continue;
            };
            network = true;
            let state = self.repos.get(&route.repo).copied().unwrap_or_default();
            reachable |= !state.unreachable;
            let asked = self.asked_recently(layer, now)?;
            if now < state.next_at || asked || self.uploading.contains_key(&layer) {
                continue;
            }
            publishes.push((route.repo, route.node, layer));
        }
        let context = JobContext {
            paths: &self.parts.paths,
            now,
        };
        let mut job_work = false;
        for job in &mut self.jobs {
            match job.has_work(&context) {
                Ok(true) => {
                    job_work = true;
                    if job.step(&context).is_err() {
                        self.job_errors += 1;
                    }
                }
                Ok(false) => {}
                Err(_) => self.job_errors += 1,
            }
        }
        // Unsent network work to a node that is down is no reason to stay when the OS retry
        // job will send it; retries to it while alive don't extend the sender's life either.
        if job_work || (network && (reachable || !self.settings.retry_job_installed)) {
            self.last_reason = now;
        }
        let exit_at = self.last_reason + self.settings.idle_exit;
        // Past the idle deadline, a node known to be down gets no new try when the OS retry
        // job will send it: the sender exits instead.
        let installed = self.settings.retry_job_installed;
        let skip = move |state: Option<&Backoff>| {
            now >= exit_at && installed && state.is_some_and(|s| s.unreachable)
        };
        for (repo, (node, layers)) in due {
            if self.running >= self.settings.max_concurrent_uploads {
                break;
            }
            if !skip(self.repos.get(&repo)) {
                self.spawn_upload(repo, node, layers);
            }
        }
        for (repo, node, layer) in publishes {
            if self.running >= self.settings.max_concurrent_uploads {
                break;
            }
            if skip(self.repos.get(&repo)) {
                continue;
            }
            // Logs first: a queued Publish goes once its own log is on the node, checked and
            // frozen in one step under its save lock.
            if let Prepared::Send {
                item,
                was_sent,
                action,
            } = self.shared.prepare_publish(layer, None)?
            {
                self.spawn_publish(repo, node, layer, item, was_sent, action);
            }
        }
        let mut wake = self.next_window.min(exit_at.max(now));
        for state in self
            .repos
            .values()
            .chain(self.unresolved.values().map(|(_, state)| state))
        {
            if state.next_at > now {
                wake = wake.min(state.next_at);
            }
        }
        if now >= exit_at {
            // Nothing is lost by exiting mid-upload, but finishing it first saves a resend.
            if self.running == 0 {
                return Ok(Step::Exit);
            }
            wake = self.next_window;
        }
        Ok(Step::Sleep(wake))
    }

    /// The same rule as `step` without starting anything: is there still a reason to run?
    /// Asked after the sender let go of its lock, so work that arrived while it was deciding
    /// to exit is not stranded.
    fn has_reason(&mut self) -> io::Result<bool> {
        let now = self.parts.clock.now();
        let context = JobContext {
            paths: &self.parts.paths,
            now,
        };
        for job in &mut self.jobs {
            if job.has_work(&context).unwrap_or(false) {
                return Ok(true);
            }
        }
        let offline = self.repos.values().any(|state| state.unreachable);
        let queued = !self.shared.queue.is_empty()?;
        Ok(queued && (!offline || !self.settings.retry_job_installed))
    }

    /// Whether the Layer's queued Publish is the action the node last left undecided, asked
    /// too recently to ask again. An entry for an action that has left the queue (settled by
    /// a sync, replaced by a new one) goes, so a new action never inherits its backoff. Reads
    /// the item only for a Layer that has an entry.
    fn asked_recently(&mut self, layer: LayerId, now: Duration) -> io::Result<bool> {
        if !self.unresolved.values().any(|(l, _)| *l == layer) {
            return Ok(false);
        }
        let current = self
            .shared
            .queue
            .read_publish(layer)?
            .and_then(|item| item.request.request().ok())
            .map(|request| request.action);
        self.unresolved
            .retain(|action, (l, _)| *l != layer || Some(*action) == current);
        Ok(current
            .and_then(|action| self.unresolved.get(&action))
            .is_some_and(|(_, state)| now < state.next_at))
    }

    fn park_no_route(&self, name: ItemName) -> io::Result<()> {
        let why = Why::new(
            ParkReason::NoRoute,
            "no_route",
            "no node is known for this Layer",
        );
        self.shared.park(name, &why)
    }

    fn spawn_upload(&mut self, repo: String, node: Arc<dyn Node>, layers: Vec<LayerId>) {
        layers.iter().for_each(|layer| {
            self.uploading.insert(*layer, repo.clone());
        });
        self.running += 1;
        let shared = self.shared.clone();
        let tx = self.done_tx.clone();
        let wake = self.parts.paths.wake.clone();
        std::thread::spawn(move || {
            let result = shared.upload(&*node, &layers, None);
            let _ = tx.send(Done::Upload {
                repo,
                layers,
                result,
            });
            wake_sender(&wake);
        });
    }

    fn spawn_publish(
        &mut self,
        repo: String,
        node: Arc<dyn Node>,
        layer: LayerId,
        item: PublishItem,
        was_sent: bool,
        action: ActionId,
    ) {
        self.publishing.insert(layer, repo.clone());
        self.running += 1;
        let shared = self.shared.clone();
        let tx = self.done_tx.clone();
        let wake = self.parts.paths.wake.clone();
        std::thread::spawn(move || {
            let result = shared.publish(&*node, layer, &item, was_sent);
            let _ = tx.send(Done::Publish {
                repo,
                layer,
                action,
                result,
            });
            wake_sender(&wake);
        });
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RunEnd {
    /// Another sender holds the lock; this one did nothing.
    AlreadyRunning,
    /// It ran until it had nothing to do.
    Exited,
}

/// Writes this process's ID and start time into the lock file it holds, so a starter that
/// finds the watcher's heartbeat stale knows whom to kill. Not state: a hint about the holder.
fn mark_alive(lock: &FileLock) -> io::Result<()> {
    let me = ProcessRef::current()?;
    let mut file = lock.file();
    file.set_len(0)?;
    file.write_all(format!("{} {}\n", me.pid, me.start).as_bytes())
}

/// The sender process's whole life: take the sender lock (or find another sender holds it),
/// run the loop until it has nothing to do, let go, and exit.
pub fn run_sender(parts: Parts, settings: Settings, jobs: Vec<Box<dyn Job>>) -> io::Result<RunEnd> {
    // A starter's probe or sync's wake-up holds the lock for microseconds, so a short wait
    // tells them apart from a live sender.
    let Some(mut lock) = FileLock::acquire_within(&parts.paths.lock, Duration::from_millis(100))?
    else {
        return Ok(RunEnd::AlreadyRunning);
    };
    mark_alive(&lock)?;
    // A heartbeat left by an earlier sender's watcher must not get this one killed.
    let _ = fs::remove_file(&parts.paths.heartbeat);
    let waker = Waker::bind(&parts.paths.wake);
    let clock = parts.clock.clone();
    let mut sender = Sender::new(parts.clone(), settings, jobs);
    loop {
        match sender.step()? {
            Step::Sleep(until) => waker.wait(until.saturating_sub(clock.now())),
            Step::Exit => {
                drop(lock);
                if sender.has_reason()?
                    && let Some(again) = FileLock::try_acquire(&parts.paths.lock)?
                {
                    lock = again;
                    mark_alive(&lock)?;
                    sender.last_reason = clock.now();
                    continue;
                }
                return Ok(RunEnd::Exited);
            }
        }
    }
}
