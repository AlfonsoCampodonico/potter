//! Running chains at the same time (spec §10): how many, which work two of them must not do twice
//! or at once, and stopping the rest when one fails.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::error::BuildError;

/// How often a wait looks for cancellation.
pub const POLL: Duration = Duration::from_millis(100);

/// Whether this process was asked to stop.
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

/// Stops every build of this process at its next check: running steps are killed, and no new one
/// starts. For a signal handler's thread.
pub fn interrupt() {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Whether [`interrupt`] was called.
pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

/// The scheduler's state for one invocation of potter; clones share what is held.
#[derive(Debug, Clone)]
pub struct Sched {
    /// The most chains at once.
    pub jobs: usize,
    held: Arc<Names>,
    cancelled: Arc<AtomicBool>,
}

#[derive(Debug, Default)]
struct Names {
    held: Mutex<BTreeSet<String>>,
    freed: Condvar,
}

impl Names {
    fn lock(&self) -> MutexGuard<'_, BTreeSet<String>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One chain at a time.
impl Default for Sched {
    fn default() -> Self {
        Self::new(1)
    }
}

/// Names held until dropped.
#[derive(Debug)]
pub struct Held {
    names: Vec<String>,
    of: Arc<Names>,
}

impl Drop for Held {
    fn drop(&mut self) {
        let mut held = self.of.lock();
        for n in &self.names {
            held.remove(n);
        }
        self.of.freed.notify_all();
    }
}

impl Sched {
    pub fn new(jobs: usize) -> Self {
        Self {
            jobs: jobs.max(1),
            held: Default::default(),
            cancelled: Default::default(),
        }
    }

    /// The same, for a group of chains cancelled together.
    pub(crate) fn group(&self) -> Self {
        Self {
            cancelled: Default::default(),
            ..self.clone()
        }
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    /// Fails once another chain of the group did (that chain's error is the build's), or the
    /// process was interrupted.
    pub(crate) fn check(&self) -> Result<(), BuildError> {
        if interrupted() {
            return Err(BuildError::Infra("interrupted".into()));
        }
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(BuildError::Infra("stopped: another stage failed".into()));
        }
        Ok(())
    }

    /// The flag [`Sched::check`] reads, for a wait that watches it.
    pub(crate) fn flag(&self) -> &AtomicBool {
        &self.cancelled
    }

    /// Waits until no other chain of this invocation holds any of `names`, then holds them all.
    /// They are taken together, so two sets never wait on each other half-held.
    pub(crate) fn hold(&self, names: impl IntoIterator<Item = String>) -> Result<Held, BuildError> {
        let names: Vec<String> = names.into_iter().collect::<BTreeSet<_>>().into_iter().collect();
        let mut held = self.held.lock();
        while names.iter().any(|n| held.contains(n)) {
            self.check()?;
            held = self
                .held
                .freed
                .wait_timeout(held, POLL)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        held.extend(names.iter().cloned());
        drop(held);
        Ok(Held {
            names,
            of: self.held.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_name_makes_others_wait_until_it_is_dropped() {
        let s = Sched::new(2);
        let a = s.hold(["x".to_string(), "x".to_string()]).unwrap();
        let _other = s.hold(["y".to_string()]).unwrap();
        let waiting = s.clone();
        let t = std::thread::spawn(move || waiting.hold(["x".to_string()]).map(drop));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!t.is_finished());
        drop(a);
        t.join().unwrap().unwrap();
    }

    #[test]
    fn cancelling_a_group_ends_its_waits_and_no_other_groups() {
        let s = Sched::new(2);
        let _x = s.hold(["x".to_string()]).unwrap();
        let group = s.group();
        group.cancel();
        assert!(group.hold(["x".to_string()]).is_err());
        assert!(group.check().is_err());
        s.group().check().unwrap();
        s.check().unwrap();
    }
}
