//! Windows daemon handover stub.
//!
//! Windows has no POSIX `exec()` and prevents replacing a running executable in
//! place. Live daemon handover is disabled in this version; upgrade by running
//! `agy-accounts stop` once sessions finish.

#![cfg(windows)]

use std::sync::Arc;

use anyhow::{Result, bail};

use crate::daemon::Daemon;
use crate::ipc::Listener;
use crate::paths::Paths;

pub const STATE_VERSION: u32 = 0;

pub fn watch_exe(_d: Arc<Daemon>) {}

pub fn resume(_paths: Paths, _state_fd: i32) -> Result<(Arc<Daemon>, Listener)> {
    bail!(
        "live daemon handover is not supported on Windows; run `agy-accounts stop` and start again"
    )
}
