//! Presentation sinks: headless default plus the live selector.
//!
//! [`default_backend`] returns the live layer-shell backend when this crate is
//! built with the `live` feature and a compositor answers, and the [`NullBackend`]
//! otherwise. The engine and daemon therefore work headless (degraded) and
//! light up real outputs without any code changes.

use std::sync::Arc;

use crate::{NullBackend, SurfaceBackend};

#[cfg(feature = "live")]
pub use crate::live;

/// Backend used by the daemon: live compositor output when available.
pub fn default_backend() -> Arc<dyn SurfaceBackend> {
    #[cfg(feature = "live")]
    {
        match live::WaylandBackend::connect() {
            Ok(b) => return Arc::new(b),
            Err(e) => eprintln!("wallflux: live backend unavailable ({e}); degraded mode"),
        }
    }
    Arc::new(NullBackend::default())
}
