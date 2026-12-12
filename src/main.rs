mod daemon;
mod fs;
mod handover;
mod launcher;
mod merge;
mod paths;
mod proto;
mod setup;
mod shared;
mod usage;

use std::env;
use std::ffi::OsString;
use std::io::BufReader;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::json;

use crate::paths::Paths;
use crate::proto::{Request, Response};

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => {{
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        eprintln!("[{now}] {}", format!($($arg)*));
    }};
}

const ABOUT: &str = "Run agy under several accounts at once, sharing everything but credentials.";

const LONG_ABOUT: &str = "\
Run the Antigravity CLI (agy) under several accounts at the same time.

Each account keeps its own OAuth token and credential scope. Everything else
under ~/.gemini/antigravity-cli (conversations, brain, settings, plugins,
history, caches) is shared with the host and with every other account.

A per-user daemon mounts a FUSE view of ~/.gemini/antigravity-cli for each
account with running instances; agy runs inside a bwrap mount namespace that
sees that view. Shared files such as settings.json are served from the shared
copy and every write is merged back: only the keys the writing instance
changed are applied, so concurrent instances never overwrite each other with
stale settings.

Invoke through a symlink named agy-<N> (see `agy-accounts link`) to run as
account N; all arguments are passed to agy unchanged.";

const RUN_EXAMPLES: &str = "\
Examples:
  agy-accounts run 1
  agy-accounts run 2 -- -c
  agy-2 -p \"summarize this repo\"      # same as: agy-accounts run 2 -- -p ...";

const STATUS_EXAMPLES: &str = "\
Examples:
  agy-accounts status
  agy-accounts status --json";

const STOP_EXAMPLES: &str = "\
Examples:
  agy-accounts stop
  agy-accounts stop --force --json";

const USAGE_EXAMPLES: &str = "\
Examples:
  agy-accounts usage
  agy-accounts usage --json";

const LINK_EXAMPLES: &str = "\
Examples:
  agy-accounts link
  agy-accounts link --count 5 --dir ~/bin --json";

#[derive(Parser)]
#[command(name = "agy-accounts", version, about = ABOUT, long_about = LONG_ABOUT)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run agy as the given account.
    #[command(
        long_about = "Run agy as ACCOUNT inside its own mount namespace.\n\n\
            Starts the daemon if needed, mounts the account's view of\n\
            ~/.gemini/antigravity-cli and runs `agy --dangerously-skip-permissions`\n\
            with the current directory (and its git root) trusted for the session.\n\
            Arguments after ACCOUNT are passed to agy unchanged.",
        after_help = RUN_EXAMPLES
    )]
    Run {
        /// Account number (1, 2, ...).
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        account: u32,
        /// Arguments passed to agy.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        agy_args: Vec<OsString>,
    },
    /// Show the daemon, mounted accounts and running instances.
    #[command(
        long_about = "Show the daemon, the accounts it has mounted and the agy\n\
            instances running under each account.",
        after_help = STATUS_EXAMPLES
    )]
    Status {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Unmount every account and stop the daemon.
    #[command(
        long_about = "Unmount every account and stop the daemon.\n\n\
            Refuses while agy instances are running unless --force is given;\n\
            forcing breaks file access for those instances.",
        after_help = STOP_EXAMPLES
    )]
    Stop {
        /// Stop even while agy instances are running.
        #[arg(long)]
        force: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the latest recorded quota usage of every account.
    #[command(
        long_about = "Show the latest quota usage recorded for every logged-in account.\n\n\
            The daemon polls `agy usage --json` for each account, 30 seconds apart,\n\
            every 5 minutes while any agy process runs and every 15 minutes\n\
            otherwise, and keeps the results in ~/.agy-accounts/<N>/usage.json\n\
            (history in usage-history.jsonl, 7 days). This command reads those\n\
            records and starts the daemon if it is not running.",
        after_help = USAGE_EXAMPLES
    )]
    Usage {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create agy-1..agy-N symlinks to this executable.
    #[command(
        long_about = "Create symlinks agy-1 .. agy-COUNT pointing at this executable,\n\
            replacing existing files of the same name.",
        after_help = LINK_EXAMPLES
    )]
    Link {
        /// Number of account links to create.
        #[arg(long, default_value_t = 3)]
        count: u32,
        /// Directory for the links (default: ~/.local/bin).
        #[arg(long)]
        dir: Option<PathBuf>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the daemon in the foreground (started automatically).
    #[command(hide = true)]
    Daemon {
        /// Resume from a handover state descriptor (internal).
        #[arg(long)]
        resume_fd: Option<i32>,
        /// Print the supported handover state version and exit (internal).
        #[arg(long)]
        handover_version: bool,
    },
}

fn main() -> ExitCode {
    match real_main() {
        Ok(code) => ExitCode::from(code.clamp(0, 255) as u8),
        Err(e) => {
            eprintln!("agy-accounts: {e:#}");
            ExitCode::from(1)
        }
    }
}

fn real_main() -> Result<i32> {
    let mut args = env::args_os();
    let argv0 = args.next().unwrap_or_default();
    let paths = Paths::from_env()?;
    if let Some(account) = launcher::account_from_argv0(&argv0) {
        return launcher::run(&paths, account, args.collect());
    }
    match Cli::parse().command {
        Cmd::Run { account, agy_args } => launcher::run(&paths, account, agy_args),
        Cmd::Status { json } => status(&paths, json),
        Cmd::Stop { force, json } => stop(&paths, force, json),
        Cmd::Link { count, dir, json } => link(&paths, count, dir, json),
        Cmd::Usage { json } => show_usage(&paths, json),
        Cmd::Daemon {
            handover_version: true,
            ..
        } => {
            println!("{}", handover::STATE_VERSION);
            Ok(0)
        }
        Cmd::Daemon {
            resume_fd: Some(fd),
            ..
        } => daemon::resume(paths, fd).map(|()| 0),
        Cmd::Daemon { .. } => daemon::run(paths).map(|()| 0),
    }
}

fn request(paths: &Paths, req: &Request) -> Result<Option<Response>> {
    let Some(stream) = launcher::connect(paths) else {
        return Ok(None);
    };
    let mut writer = stream.try_clone()?;
    proto::send(&mut writer, req)?;
    let mut reader = BufReader::new(stream);
    proto::recv(&mut reader)?
        .context("daemon closed the connection")
        .map(Some)
}

fn status(paths: &Paths, as_json: bool) -> Result<i32> {
    let report = match request(paths, &Request::Status)? {
        None => None,
        Some(Response::Status(r)) => Some(r),
        Some(other) => bail!("unexpected daemon reply: {other:?}"),
    };
    if as_json {
        let v = match &report {
            Some(r) => json!({
                "running": true,
                "daemon_pid": r.daemon_pid,
                "version": r.version,
                "handovers": r.handovers,
                "accounts": r.accounts,
            }),
            None => json!({ "running": false, "accounts": [] }),
        };
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    let Some(r) = report else {
        println!("daemon: not running");
        return Ok(0);
    };
    println!(
        "daemon: running (pid {}, version {}, handovers {})",
        r.daemon_pid, r.version, r.handovers
    );
    if r.accounts.is_empty() {
        println!("no accounts mounted");
    }
    for a in &r.accounts {
        let state = if a.mounted { "mounted" } else { "not mounted" };
        println!(
            "account {}: {state}, {} instance(s)",
            a.account,
            a.instances.len()
        );
        for i in &a.instances {
            println!("  instance {} pid {} cwd {}", i.id, i.pid, i.cwd);
        }
    }
    Ok(0)
}

fn stop(paths: &Paths, force: bool, as_json: bool) -> Result<i32> {
    let (ok, message) = match request(paths, &Request::Stop { force })? {
        None => (true, "daemon was not running".to_string()),
        Some(Response::Stopping) => (true, "daemon stopped".to_string()),
        Some(Response::Error { message }) => (false, message),
        Some(other) => bail!("unexpected daemon reply: {other:?}"),
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "ok": ok, "message": message }))?
        );
    } else if ok {
        println!("{message}");
    } else {
        eprintln!("agy-accounts: {message}");
    }
    Ok(if ok { 0 } else { 1 })
}

fn link(paths: &Paths, count: u32, dir: Option<PathBuf>, as_json: bool) -> Result<i32> {
    let dir = dir.unwrap_or_else(|| paths.home.join(".local/bin"));
    let exe = env::current_exe()?.canonicalize()?;
    std::fs::create_dir_all(&dir)?;
    let mut links = Vec::new();
    for n in 1..=count {
        let link = dir.join(format!("agy-{n}"));
        if link.symlink_metadata().is_ok() {
            std::fs::remove_file(&link).with_context(|| format!("replace {}", link.display()))?;
        }
        std::os::unix::fs::symlink(&exe, &link)?;
        links.push(link.display().to_string());
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "target": exe, "links": links }))?
        );
    } else {
        for l in &links {
            println!("{l} -> {}", exe.display());
        }
    }
    Ok(0)
}

fn show_usage(paths: &Paths, as_json: bool) -> Result<i32> {
    let daemon_started =
        launcher::connect(paths).is_some() || launcher::connect_or_spawn(paths).is_ok();
    let mut accounts = usage::accounts(paths);
    for n in 1..=64 {
        if !accounts.contains(&n) && usage::load(paths, n).is_some() {
            accounts.push(n);
        }
    }
    accounts.sort_unstable();
    let records: Vec<(u32, Option<usage::Record>)> = accounts
        .iter()
        .map(|a| (*a, usage::load(paths, *a)))
        .collect();
    if as_json {
        let list: Vec<serde_json::Value> = records
            .iter()
            .map(|(a, r)| json!({ "account": a, "usage": r }))
            .collect();
        let v = json!({ "daemon_running": daemon_started, "accounts": list });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    if records.is_empty() {
        println!("no logged-in accounts; run agy-<N> and sign in first");
        return Ok(0);
    }
    print!("{}", usage::render(&records));
    if records.iter().all(|(_, r)| r.is_none()) {
        println!("no usage recorded yet; the daemon polls every 5 to 15 minutes");
    }
    if !daemon_started {
        eprintln!("agy-accounts: daemon is not running; usage will not refresh");
    }
    Ok(0)
}
