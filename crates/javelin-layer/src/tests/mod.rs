//! The runtime's tests: real components (machine, capture, log, sender) and the mock node.

mod e2e;
#[cfg(unix)]
mod hibernation;
#[cfg(unix)]
mod kills;
#[cfg(unix)]
mod many;
mod rebuild;
mod support;
