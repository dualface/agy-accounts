# Local patches to fuser 0.19.0

- `Session::resume_fd`: adopt an already-initialized `/dev/fuse` connection without a handshake (daemon re-exec handover).
- `Session::negotiated_state`: expose protocol version, negotiated flags and kernel capabilities so they can be carried across the handover.
- `#![allow(dead_code)]` in lib.rs: silence warnings that appear only when built as a path dependency.
