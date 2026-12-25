//! `Cell` and `RefCell` for a world that several threads look at.
//!
//! The lanes of a simulated tick take turns, so nobody ever has to wait
//! here. In the tests whose lanes work at the same time somebody may, for
//! the moment another lane needs. Whoever waits for long waits for itself:
//! that is a mistake in the simulation, and it panics, as the types of the
//! standard library that these stand for do.

use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

const LONG: Duration = Duration::from_secs(20);

fn soon<T>(attempt: impl Fn() -> Option<T>) -> T {
    if let Some(value) = attempt() {
        return value;
    }
    let started = Instant::now();
    loop {
        std::thread::sleep(Duration::from_micros(50));
        if let Some(value) = attempt() {
            return value;
        }
        assert!(started.elapsed() < LONG, "a part of the world stays in use");
    }
}

/// Stands for `std::cell::RefCell`.
#[derive(Default)]
pub(crate) struct RefCell<T>(RwLock<T>);

impl<T> RefCell<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(RwLock::new(value))
    }

    pub(crate) fn borrow(&self) -> RwLockReadGuard<'_, T> {
        soon(|| self.0.try_read().ok())
    }

    pub(crate) fn borrow_mut(&self) -> RwLockWriteGuard<'_, T> {
        soon(|| self.0.try_write().ok())
    }
}

/// Stands for `std::cell::Cell`.
#[derive(Default)]
pub(crate) struct Cell<T>(RefCell<T>);

impl<T: Copy> Cell<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(RefCell::new(value))
    }

    pub(crate) fn get(&self) -> T {
        *self.0.borrow()
    }

    pub(crate) fn set(&self, value: T) {
        *self.0.borrow_mut() = value;
    }

    pub(crate) fn change(&self, to: impl FnOnce(T) -> T) {
        let mut value = self.0.borrow_mut();
        *value = to(*value);
    }
}
