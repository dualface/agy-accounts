//! Explicit daemon lifecycle commands. A stop acknowledgement precedes teardown.
use std::io::BufReader;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rustix::fs::{FlockOperation, flock};
use serde_json::json;

use crate::paths::Paths;
use crate::proto::{self, Request, Response};
use crate::{launcher, request};

fn wait_for_exit(paths: &Paths) -> Result<()> {
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(paths.lock())
        .context("open daemon lock")?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match flock(&lock, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(()),
            Err(rustix::io::Errno::AGAIN) => (),
            Err(e) => return Err(e).context("wait for daemon lock"),
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for daemon shutdown");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn start(paths: &Paths, restart: Option<bool>) -> Result<u32> {
    if let Some(force) = restart {
        // Never stop a daemon from a context where spawning its replacement is forbidden.
        launcher::check_spawn_allowed()?;
        match request(paths, &Request::Stop { force })? {
            None => (),
            Some(Response::Stopping) => wait_for_exit(paths)?,
            Some(Response::Error { message }) => bail!("{message}"),
            Some(other) => bail!("unexpected daemon reply: {other:?}"),
        }
    }
    let mut stream = launcher::connect_or_spawn(paths)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    proto::send(&mut stream, &Request::Status)?;
    match proto::recv(&mut BufReader::new(stream))? {
        Some(Response::Status(report)) => Ok(report.daemon_pid),
        Some(Response::Error { message }) => bail!("{message}"),
        Some(other) => bail!("unexpected daemon reply: {other:?}"),
        None => bail!("daemon exited during startup"),
    }
}

pub fn run(paths: &Paths, restart: Option<bool>, as_json: bool) -> Result<i32> {
    let result = start(paths, restart);
    let message = match &result {
        Ok(pid) => format!("daemon running (pid {pid})"),
        Err(e) => format!("{e:#}"),
    };
    if as_json {
        println!(
            "{}",
            json!({"ok":result.is_ok(),"message":message,"daemon_pid":result.as_ref().ok()})
        );
    } else if result.is_ok() {
        println!("{message}");
    } else {
        eprintln!("agy-accounts: {message}");
    }
    Ok(i32::from(result.is_err()))
}
