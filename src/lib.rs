//! Cross-platform foundation modules shared by the binary and integration tests.

pub mod atomic;
pub mod home;
pub mod ipc;
pub mod paths;
#[cfg(windows)]
pub mod win_sec;
