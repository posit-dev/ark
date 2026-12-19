//
// suspend.rs
//
// Copyright (C) 2026 Posit Software, PBC. All rights reserved.
//
//

//! The kernel suspend protocol: `suspend_request` saves the global
//! environment to a directory, `restore_request` restores it lazily in a new
//! process. Control requests are answered on the control thread without
//! running R; the work runs in idle tasks on the R thread.

mod manifest;
mod plots;
mod restore;
mod save;
mod stream;

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

pub(crate) use restore::handle_restore_request;
pub(crate) use restore::on_bindings_changed;
pub(crate) use restore::on_interrupt;
pub(crate) use save::handle_suspend_request;

/// Set once a suspend has completed: the kernel must not run more user code.
static SUSPENDED: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_suspended() -> bool {
    SUSPENDED.load(Ordering::Acquire)
}

/// Ark's version, recorded in the manifest. Saved access keys of children
/// are only valid for the same version.
pub(crate) const ARK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Lets a test run code again after a suspend, and restore again, in the
/// same process.
#[cfg(any(test, feature = "testing"))]
pub fn testing_unsuspend() {
    SUSPENDED.store(false, Ordering::Release);
    restore::testing_reset();
}
