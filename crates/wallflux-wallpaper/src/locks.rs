//! Poison-tolerant locking, used by the engine and the daemon.
//!
//! Policy: **recover, loudly**. Every mutex/rwlock in this workspace protects
//! plain data or an idempotent, self-healing resource:
//!
//! - state/cache maps are rebuilt or overwritten wholesale on the next write;
//! - assignment/palette/state files are written atomically, so a retry heals a
//!   half-finished write;
//! - Wayland slots are reused after a timeout and pools are rebuilt on resize.
//!
//! None of them guards a multi-step invariant that recovery could *break*, while
//! propagating the poison would: the paint thread has no supervisor, so one
//! `.unwrap()` after an unrelated panic would silently disable all wallpaper
//! work for the daemon's lifetime. A panic is therefore reported once, and the
//! guard is recovered.
//!
//! Keep the rule visible: call [`lock`]/[`read`]/[`write`] instead of
//! `Mutex::lock` at application call sites.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
};

fn note_poison() {
    static NOTED: AtomicBool = AtomicBool::new(false);
    if !NOTED.swap(true, Ordering::SeqCst) {
        eprintln!(
            "wallflux: recovered a poisoned lock (a thread panicked while holding it); \
             continuing because the protected data is plain state"
        );
    }
}

pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| {
        note_poison();
        poisoned.into_inner()
    })
}

pub fn read<T>(lock: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    lock.read().unwrap_or_else(|poisoned| {
        note_poison();
        poisoned.into_inner()
    })
}

pub fn write<T>(lock: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    lock.write().unwrap_or_else(|poisoned| {
        note_poison();
        poisoned.into_inner()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn poison(m: &Arc<Mutex<u64>>) {
        let m = Arc::clone(m);
        let _ = std::panic::catch_unwind(move || {
            let _guard = m.lock().unwrap();
            panic!("poison the mutex");
        });
    }

    #[test]
    fn a_poisoned_mutex_is_recovered() {
        let m = Arc::new(Mutex::new(7u64));
        poison(&m);
        assert!(m.lock().is_err(), "the mutex must actually be poisoned");
        assert_eq!(*lock(&m), 7);
    }

    #[test]
    fn poisoned_rwlocks_are_recovered() {
        let l = Arc::new(RwLock::new(9u64));
        let l2 = Arc::clone(&l);
        let _ = std::panic::catch_unwind(move || {
            let _guard = l2.write().unwrap();
            panic!("poison the rwlock");
        });
        assert!(l.read().is_err());
        assert_eq!(*read(&l), 9);
        *write(&l) = 11;
        assert_eq!(*read(&l), 11);
    }
}
