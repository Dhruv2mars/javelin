//! `javelin sync` (vcs.md section 10): the drain the sender shares, logs first, then queued
//! Publishes. The OS-job mode waits on the sender lock while a sender lives, drains with
//! backoff, and exits 0 only on an empty queue folder, so the OS can't spin on it. The
//! interactive mode waits only for what was queued when it started, and reports `offline`
//! after one failed try.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    sync::Arc,
    time::Duration,
};

use javelin_model::{ActionId, ErrorCode, LayerId, Position};
use javelin_os::FileLock;

use crate::{
    drain::{Prepared, PublishSent, SendError, Shared},
    node::{Node, NodeError},
    queue::{ItemName, ParkReason, Why},
    sender::{Parts, Settings},
};

/// Exponential backoff with equal jitter, capped at `cap` (the spec's 60 s). Half the ceiling
/// is always waited. The same curve as the existing outbox (`javelin::outbox::backoff`).
pub fn backoff(attempt: u32, jitter: f64, cap: Duration) -> Duration {
    const BASE: Duration = Duration::from_millis(250);
    let ceiling = BASE.saturating_mul(1 << attempt.min(16)).min(cap);
    ceiling / 2 + ceiling.mul_f64(jitter.clamp(0.0, 1.0)) / 2
}

/// A jitter in `0..=1` from the OS's randomness, so many machines don't retry in step.
pub(crate) fn jitter() -> f64 {
    ActionId::generate().map_or(0.5, |id| {
        let bytes = id.as_bytes();
        f64::from(u16::from_le_bytes([bytes[0], bytes[1]])) / f64::from(u16::MAX)
    })
}

#[derive(Default)]
struct Pass {
    offline: bool,
    progressed: bool,
}

/// What an interactive sync waits for: each Layer's log through the position it had at start,
/// and each queued Publish by its action ID.
#[derive(Default)]
struct Targets {
    layers: BTreeMap<LayerId, Position>,
    publishes: BTreeMap<LayerId, ActionId>,
}

/// Each recorded Layer's bound for this pass: its position at start, or further to the
/// checkpoint of the recorded Publish if the agent moved that unsent request since.
fn bounds(shared: &Shared, targets: &Targets) -> io::Result<BTreeMap<LayerId, Position>> {
    let mut bounds = targets.layers.clone();
    for (&layer, &action) in &targets.publishes {
        if let Some(request) = shared
            .queue
            .read_publish(layer)?
            .and_then(|item| item.request.request().ok())
            .filter(|request| request.action == action)
        {
            let bound = bounds.entry(layer).or_insert(request.checkpoint);
            *bound = (*bound).max(request.checkpoint);
        }
    }
    Ok(bounds)
}

fn drain_pass(shared: &Shared, parts: &Parts, only: Option<&Targets>) -> io::Result<Pass> {
    let mut pass = Pass::default();
    let bounds = only.map(|targets| bounds(shared, targets)).transpose()?;
    let items = shared.queue.list()?;
    let mut by_repo: BTreeMap<String, (Arc<dyn Node>, Vec<LayerId>)> = BTreeMap::new();
    for item in &items.layers {
        if only.is_some_and(|t| !t.layers.contains_key(&item.layer)) {
            continue;
        }
        match parts.nodes.route(item.layer)? {
            Some(route) => by_repo
                .entry(route.repo)
                .or_insert_with(|| (route.node, Vec::new()))
                .1
                .push(item.layer),
            None => {
                let why = Why::new(
                    ParkReason::NoRoute,
                    "no_route",
                    "no node is known for this Layer",
                );
                shared.park(ItemName::Layer(item.layer), &why)?;
                pass.progressed = true;
            }
        }
    }
    let mut offline = BTreeSet::new();
    for (repo, (node, layers)) in by_repo {
        match shared.upload(&*node, &layers, bounds.as_ref()) {
            Ok(moved) => pass.progressed |= moved,
            Err(error) => absorb(error, &repo, &mut pass, &mut offline)?,
        }
    }
    for &layer in &items.publishes {
        if only.is_some_and(|t| !t.publishes.contains_key(&layer)) {
            continue;
        }
        // An interactive sync parks or sends only the action it recorded, never one queued
        // since.
        let expect = only.and_then(|t| t.publishes.get(&layer)).copied();
        let Some(route) = parts.nodes.route(layer)? else {
            let why = Why::new(
                ParkReason::NoRoute,
                "no_route",
                "no node is known for this Layer",
            );
            pass.progressed |= shared.park_publish(layer, expect, &why)?;
            continue;
        };
        if offline.contains(&route.repo) {
            continue;
        }
        match shared.prepare_publish(layer, expect)? {
            Prepared::Send { item, was_sent, .. } => {
                match shared.publish(&*route.node, layer, &item, was_sent) {
                    Ok(PublishSent::InFlight | PublishSent::Waiting) => {}
                    Ok(_) => pass.progressed = true,
                    Err(error) => absorb(error, &route.repo, &mut pass, &mut offline)?,
                }
            }
            Prepared::Waiting | Prepared::Gone => {}
            Prepared::Parked => pass.progressed = true,
        }
    }
    Ok(pass)
}

fn absorb(
    error: SendError,
    repo: &str,
    pass: &mut Pass,
    offline: &mut BTreeSet<String>,
) -> io::Result<()> {
    match error {
        SendError::Node(NodeError::Unreachable(_)) => {
            offline.insert(repo.into());
            pass.offline = true;
        }
        // Parked on the way; that is progress for the queue folder.
        SendError::Node(NodeError::Unauthorized(_)) => pass.progressed = true,
        // The node answered and refused something not tied to one item (a refused item is
        // parked on the way): retried with backoff, never spun on.
        SendError::Node(NodeError::Refused { .. }) => {}
        SendError::Io(error) => return Err(error),
    }
    Ok(())
}

/// The OS retry job's run. Recreates lost items (the login run), then: wait on the sender lock
/// without CPU while a sender lives, let go of it at once, drain, and repeat with backoff
/// (at most `settings.max_backoff` apart) until the queue folder is empty. Returns the exit
/// status: 0 only on an empty queue folder. `max_rounds` bounds the run for tests; the OS job
/// passes `None`.
pub fn sync_os_job(parts: &Parts, settings: &Settings, max_rounds: Option<u32>) -> io::Result<i32> {
    let shared = parts.shared(settings);
    shared.queue.repair(&*parts.logs)?;
    let mut attempt = 0;
    let mut rounds = 0;
    loop {
        // A sender that starts while this drains never waits for it; both may send.
        drop(FileLock::acquire(&parts.paths.lock)?);
        let pass = drain_pass(&shared, parts, None)?;
        if shared.queue.is_empty()? {
            return Ok(0);
        }
        rounds += 1;
        if max_rounds.is_some_and(|max| rounds >= max) {
            return Ok(1);
        }
        if pass.progressed && !pass.offline {
            attempt = 0;
            continue;
        }
        attempt += 1;
        parts
            .clock
            .sleep(backoff(attempt, jitter(), settings.max_backoff));
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Interactive {
    /// Everything queued at the start is on the node or settled (published, conflicted,
    /// parked).
    Done { layers: usize, publishes: usize },
    /// `offline`: one try failed to reach a node; this many items remain.
    Offline { remaining: usize },
}

impl Interactive {
    pub fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Done { .. } => None,
            Self::Offline { .. } => Some(ErrorCode::Offline),
        }
    }
}

fn remaining(shared: &Shared, targets: &Targets) -> io::Result<usize> {
    let mut count = 0;
    for (&layer, &through) in &targets.layers {
        // A Layer still to register (created, nothing saved, never acknowledged) counts too.
        if shared.queue.contains(ItemName::Layer(layer))
            && shared.logs.positions(layer)?.is_some_and(|p| {
                p.acknowledged < through
                    || (p.acknowledged == Position::ZERO && !shared.is_registered(layer))
            })
        {
            count += 1;
        }
    }
    for (&layer, &action) in &targets.publishes {
        let still = shared
            .queue
            .read_publish(layer)?
            .and_then(|item| item.request.request().ok())
            .is_some_and(|request| request.action == action);
        count += usize::from(still);
    }
    Ok(count)
}

/// `javelin sync` run by hand: records each Layer's log position and each queued Publish's
/// action ID now, and waits only for those: the recorded positions bound what it sends, and it
/// sends no Publish but the actions it recorded. It does not wait for a running sender; the two
/// overlapping is safe.
pub fn sync_interactive(parts: &Parts, settings: &Settings) -> io::Result<Interactive> {
    let shared = parts.shared(settings);
    let items = shared.queue.list()?;
    let mut targets = Targets::default();
    for item in &items.layers {
        let tail = parts
            .logs
            .positions(item.layer)?
            .map_or(Position::ZERO, |p| p.tail);
        targets.layers.insert(item.layer, tail);
    }
    for &layer in &items.publishes {
        if let Some(request) = shared
            .queue
            .read_publish(layer)?
            .and_then(|item| item.request.request().ok())
        {
            targets.publishes.insert(layer, request.action);
            // Its log through the checkpoint is part of what this sync waits for.
            let through = targets.layers.entry(layer).or_insert(request.checkpoint);
            *through = (*through).max(request.checkpoint);
        }
    }
    let mut attempt = 0;
    loop {
        let pass = drain_pass(&shared, parts, Some(&targets))?;
        let left = remaining(&shared, &targets)?;
        if left == 0 {
            return Ok(Interactive::Done {
                layers: targets.layers.len(),
                publishes: targets.publishes.len(),
            });
        }
        if pass.offline {
            return Ok(Interactive::Offline { remaining: left });
        }
        if pass.progressed {
            attempt = 0;
        } else {
            attempt += 1;
            parts
                .clock
                .sleep(backoff(attempt, jitter(), settings.max_backoff));
        }
    }
}

/// Where a foreground Publish stands when it stops waiting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Foreground {
    /// The node answered and the answer is recorded: the item left the queue (published) or
    /// was parked (conflict, refusal). Read the Layer's records for which.
    Settled,
    /// Never sent: the node was unreachable, or its log is not there yet (`queued`).
    Queued,
    /// Sent and unresolved (`publish_in_flight`): the sender keeps asking by action ID.
    InFlight,
}

/// The wait of a foreground Publish (vcs.md section 10, "The OS retry job"): only its own
/// Layer's log through the request's checkpoint, and its own result, for at most `wait` on
/// the parts' clock. Offline it returns after one failed try. It sends exactly what the queue
/// holds for `action` and never another request; an interactive and a queued Publish are
/// the same request.
pub fn publish_foreground(
    parts: &Parts,
    settings: &Settings,
    layer: LayerId,
    action: ActionId,
    wait: Duration,
) -> io::Result<Foreground> {
    let shared = parts.shared(settings);
    let current = |shared: &Shared| -> io::Result<Option<bool>> {
        Ok(shared
            .queue
            .read_publish(layer)?
            .filter(|item| {
                item.request
                    .request()
                    .is_ok_and(|request| request.action == action)
            })
            .map(|item| item.sent))
    };
    let Some(item) = shared.queue.read_publish(layer)? else {
        return Ok(Foreground::Settled);
    };
    let Ok(request) = item.request.request() else {
        return Ok(Foreground::Settled);
    };
    if request.action != action {
        return Ok(Foreground::Settled);
    }
    let mut targets = Targets::default();
    targets.layers.insert(layer, request.checkpoint);
    targets.publishes.insert(layer, action);
    let start = parts.clock.now();
    let mut attempt = 0;
    loop {
        let pass = drain_pass(&shared, parts, Some(&targets))?;
        let Some(sent) = current(&shared)? else {
            return Ok(Foreground::Settled);
        };
        let waiting = if sent {
            Foreground::InFlight
        } else {
            Foreground::Queued
        };
        if pass.offline || parts.clock.now().saturating_sub(start) >= wait {
            return Ok(waiting);
        }
        if pass.progressed {
            attempt = 0;
            continue;
        }
        attempt += 1;
        let left = wait.saturating_sub(parts.clock.now().saturating_sub(start));
        parts
            .clock
            .sleep(backoff(attempt, jitter(), settings.max_backoff).min(left));
    }
}

/// Unclean-start recovery's step for frozen requests (vcs.md section 10): every queued Publish
/// already marked sent is resolved by asking the node for its action ID, and replayed
/// unchanged only if the node never got it; its answer is recorded and its item removed or
/// parked. Unsent requests are left for the normal drain, logs first. One try per node:
/// returns how many it settled and how many stay because their node was unreachable.
pub fn settle_sent_publishes(parts: &Parts, settings: &Settings) -> io::Result<(usize, usize)> {
    let shared = parts.shared(settings);
    let (mut settled, mut waiting) = (0, 0);
    let mut offline = BTreeSet::new();
    for layer in shared.queue.list()?.publishes {
        let Some(item) = shared.queue.read_publish(layer)?.filter(|item| item.sent) else {
            continue;
        };
        let Some(route) = parts.nodes.route(layer)? else {
            waiting += 1;
            continue;
        };
        if offline.contains(&route.repo) {
            waiting += 1;
            continue;
        }
        match shared.publish(&*route.node, layer, &item, true) {
            Ok(PublishSent::InFlight | PublishSent::Waiting) => waiting += 1,
            Ok(_) => settled += 1,
            Err(SendError::Node(NodeError::Unreachable(_))) => {
                offline.insert(route.repo);
                waiting += 1;
            }
            Err(SendError::Node(_)) => waiting += 1,
            Err(SendError::Io(error)) => return Err(error),
        }
    }
    Ok((settled, waiting))
}
