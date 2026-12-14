//! Stopping a scan or check early.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A signal shared by everything one scan or check runs. Once cancelled, the walk stops, queued
/// server calls are skipped and running git calls are killed. The default is never cancelled.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Option<Arc<AtomicBool>>);

impl Cancel {
    /// A signal that [`Cancel::cancel`] can fire.
    pub fn new() -> Self {
        Self(Some(Arc::default()))
    }

    pub fn cancel(&self) {
        if let Some(flag) = &self.0 {
            flag.store(true, Ordering::SeqCst);
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.as_ref().is_some_and(|f| f.load(Ordering::SeqCst))
    }

    /// Whether this signal can ever fire.
    pub(crate) fn can_fire(&self) -> bool {
        self.0.is_some()
    }
}
