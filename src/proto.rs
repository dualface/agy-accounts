use std::io::{BufRead, Read, Write};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::select::{ModelGroup, SelectionReport};

const MAX_LINE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Register {
        account: u32,
        pid: u32,
        cwd: String,
    },
    Select {
        model: String,
        model_source: String,
        group: ModelGroup,
    },
    Acquire {
        model: String,
        model_source: String,
        group: ModelGroup,
        pid: u32,
        cwd: String,
    },
    CommitReservation {
        reservation_id: u64,
    },
    ReleaseReservation {
        reservation_id: u64,
    },
    Refresh {
        account: Option<u32>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        progress: bool,
    },
    Status,
    Stop {
        force: bool,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Ready {
        mountpoint: String,
    },
    Selection(Box<SelectionReport>),
    Acquired {
        account: u32,
        reservation_id: u64,
        mountpoint: String,
        report: Box<SelectionReport>,
    },
    AcquireFailed(Box<SelectionReport>),
    Refreshed {
        records: Vec<crate::usage::CachedRecord>,
    },
    Refreshing {
        account: u32,
        index: usize,
        total: usize,
    },
    RefreshResult {
        result: Result<Box<crate::usage::CachedRecord>, String>,
    },
    RefreshFinished,
    Status(StatusReport),
    Stopping,
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusReport {
    pub daemon_pid: u32,
    #[serde(default)]
    pub version: String,
    /// Older daemons report only the package version.
    #[serde(default)]
    pub display_version: Option<String>,
    #[serde(default)]
    pub handovers: u32,
    pub accounts: Vec<AccountStatus>,
}

impl StatusReport {
    /// Every running instance, described for a refusal to stop.
    pub fn sessions(&self) -> Vec<String> {
        self.accounts
            .iter()
            .flat_map(|a| a.instances.iter().map(move |i| (a.account, i)))
            .map(|(n, i)| format!("agy-{n} pid {} cwd {}", i.pid, i.cwd))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountStatus {
    pub account: u32,
    pub mounted: bool,
    pub mountpoint: String,
    pub instances: Vec<InstanceStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub id: u64,
    pub pid: u32,
    pub cwd: String,
    pub started_unix: u64,
}

pub fn send<W: Write, T: Serialize>(w: &mut W, msg: &T) -> Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()?;
    Ok(())
}

pub fn recv<R: BufRead, T: for<'de> Deserialize<'de>>(r: &mut R) -> Result<Option<T>> {
    let mut buf = Vec::new();
    let n = r
        .take((MAX_LINE_BYTES + 1) as u64)
        .read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE_BYTES {
        bail!("message exceeds {MAX_LINE_BYTES} bytes");
    }
    let line = std::str::from_utf8(&buf).context("message is not valid UTF-8")?;
    serde_json::from_str(line.trim_end())
        .map(Some)
        .context("malformed message")
}
