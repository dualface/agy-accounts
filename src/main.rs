use agy_accounts::{home, ipc, paths};
#[cfg(all(test, unix))]
mod agyc_tests;
mod alias;
mod daemon;
#[cfg(target_os = "linux")]
mod fs;
#[cfg(target_os = "linux")]
mod handover;
#[cfg(target_os = "macos")]
#[path = "macos_handover.rs"]
mod handover;
#[cfg(target_os = "windows")]
#[path = "windows_handover.rs"]
mod handover;
#[cfg(target_os = "linux")]
mod helper;
mod launcher;
mod merge;
mod model;
mod plan;
mod proto;
mod reservation;
mod select;
mod service;
#[cfg(target_os = "linux")]
mod setup;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod setup;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod setup;
mod shared;
mod upgrade;
mod usage;

use std::env;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde_json::json;

use crate::paths::Paths;
use crate::proto::{Request, Response};

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::write_log(format_args!($($arg)*)) };
}

/// Append one line to the daemon log. `eprintln!` would panic when the disk
/// is full, killing the calling thread and poisoning the locks it holds.
pub(crate) fn write_log(message: std::fmt::Arguments<'_>) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = std::io::stderr().write_all(format!("[{now}] {message}\n").as_bytes());
}

const ABOUT: &str = "Run agy under several accounts at once with shared conversations.";

#[cfg(target_os = "windows")]
const LONG_ABOUT: &str = "Run agy with a private Gemini directory and file-based login per account.
Share conversations and plugins via NTFS junctions, and merge settings,
keybindings and history. Use agy-<N> to choose an account or agyc to select
by plan and quota. Run agyc --version to query agy directly without selecting
an account. Requires agy.exe with --gemini_dir and
AGY_CLI_FORCE_FILE_TOKEN_STORAGE support. After upgrading, wait for sessions
to finish and run agy-accounts stop once.";

#[cfg(target_os = "macos")]
const LONG_ABOUT: &str = "Run agy with a private Gemini directory and file-based login per account.
Share conversations and plugins, and merge settings, keybindings and history.
Use agy-<N> to choose an account or agyc to select by plan and quota.
Run agyc --version to query agy directly without selecting an account.
Requires agy with --gemini_dir and AGY_CLI_FORCE_FILE_TOKEN_STORAGE support.
Compatible upgrades keep sessions running. For older or incompatible daemons,
wait for sessions to finish, then run agy-accounts stop once.";

#[cfg(target_os = "linux")]
const LONG_ABOUT: &str = "\
Run the Antigravity CLI (agy) under several accounts at the same time.

Each account keeps its own OAuth token and credential scope. Everything else
under ~/.gemini/antigravity-cli (conversations, brain, settings, plugins,
history, caches) is shared with the host and with every other account.

A per-user daemon mounts a FUSE view of ~/.gemini/antigravity-cli for each
account with running instances; agy runs inside a private mount namespace that
sees that view. Shared files such as settings.json are served from the shared
copy and every write is merged back: only the keys the writing instance
changed are applied, so concurrent instances never overwrite each other with
stale settings.

Invoke through a symlink named agy-<N> to run as account N, or agyc to
automatically choose an eligible account by subscription plan and quota
(see `agy-accounts link`); all arguments are passed to agy unchanged.
Run agyc --version to query agy directly without selecting an account.";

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

const ALIAS_EXAMPLES: &str = "\\
Examples:
  agy-accounts alias 1 work       # usage shows: work (agy-1)
  agy-accounts alias 1            # print the alias of account 1
  agy-accounts alias 1 --clear
  agy-accounts alias --json       # list all aliases";

const PLAN_EXAMPLES: &str = "\
Examples:
  agy-accounts plan 1 20x         # configure account 1 as 20x
  agy-accounts plan 1             # print the plan of account 1
  agy-accounts plan 1 --clear
  agy-accounts plan --json        # list all effective plans";

const SELECT_EXAMPLES: &str = "\
Examples:
  agy-accounts select
  agy-accounts select --model claude-sonnet-5-5-high
  agy-accounts select --json";

const LINK_EXAMPLES: &str = "\
Examples:
  agy-accounts link
  agy-accounts link --count 5 --dir ~/bin --json";

#[cfg(target_os = "linux")]
const INSTALL_HELPER_EXAMPLES: &str = "\
Examples:
  agy-accounts install-helper
  agy-accounts install-helper --helper /path/to/agy-mount
  agy-accounts install-helper --json";

#[cfg(target_os = "linux")]
const UNINSTALL_HELPER_EXAMPLES: &str = "\
Examples:
  agy-accounts uninstall-helper
  agy-accounts uninstall-helper --json";

#[derive(Parser)]
#[command(name = "agy-accounts", version = env!("AGY_VERSION"), about = ABOUT, long_about = LONG_ABOUT)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run agy as the given account.
    #[command(
        long_about = "Run agy as ACCOUNT.\n\n\
            Starts the daemon if needed and runs `agy --dangerously-skip-permissions`\n\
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
    /// Show the daemon, active accounts and running instances.
    #[command(
        long_about = "Show the daemon, the active accounts and the agy\n\
            instances running under each account.",
        after_help = STATUS_EXAMPLES
    )]
    Status {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start the daemon, or reuse it if already running.
    Start {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Restart the daemon, or start it if stopped.
    #[command(
        long_about = "Restart the daemon, or start it if stopped.\n\n\
            Ends a daemon that no longer responds and starts a new one. Refuses\n\
            while agy instances are running, or cannot be ruled out, unless\n\
            --force is given; forcing interrupts those instances."
    )]
    Restart {
        /// Restart even with active instances. Interrupts their shared state handling.
        #[arg(long)]
        force: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop the daemon.
    #[command(
        long_about = "Stop the daemon.\n\n\
            Ends a daemon that no longer responds. Refuses while agy instances\n\
            are running, or cannot be ruled out, unless --force is given;\n\
            forcing interrupts shared state handling for those instances.",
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
    /// Refresh quota usage now and show each account's result as it becomes available.
    #[command(after_help = "Examples:\n  agy-accounts refresh\n  agy-accounts refresh 3 --json")]
    Refresh {
        /// Account number (defaults to all logged-in accounts).
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        account: Option<u32>,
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
            records and starts the daemon if it is not running. Use `refresh` to update now.",
        after_help = USAGE_EXAMPLES
    )]
    Usage {
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set, show or clear an account's alias.
    #[command(
        long_about = "Give an account a readable alias, shown by `usage` and `status`.\n\n\
            With NAME, sets the alias; with --clear, removes it; with only ACCOUNT,\n\
            prints it; with neither, lists every alias. Aliases are at most 32\n\
            characters, unique, and stored in ~/.agy-accounts/<N>/alias.",
        after_help = ALIAS_EXAMPLES
    )]
    Alias {
        /// Account number (1, 2, ...).
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        account: Option<u32>,
        /// New alias.
        #[arg(conflicts_with = "clear", requires = "account")]
        name: Option<String>,
        /// Remove the alias.
        #[arg(long, requires = "account")]
        clear: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Set, show or clear an account's subscription plan.
    #[command(
        long_about = "Configure an account's subscription plan for `agyc` auto-selection.\n\n\
            Unset and cleared plans default to 1x.\n\
            Built-in min_weekly thresholds: 1x 20%, 5x 10%, 20x 5%.\n\
            Built-in task_5h thresholds: 1x 100%, 5x 40%, 20x 10%.\n\
            Custom plans default to min_weekly 5%.\n\
            Override thresholds or add custom plans in\n\
            ~/.agy-accounts/config.json. Stored in ~/.agy-accounts/<N>/plan.",
        after_help = PLAN_EXAMPLES
    )]
    Plan {
        /// Account number (1, 2, ...).
        #[arg(value_parser = clap::value_parser!(u32).range(1..))]
        account: Option<u32>,
        /// Subscription plan name (e.g. 1x, 5x, 20x).
        #[arg(conflicts_with = "clear", requires = "account")]
        plan: Option<String>,
        /// Remove the plan configuration.
        #[arg(long, requires = "account")]
        clear: bool,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Preview which account agyc would select without launching or reserving.
    #[command(
        long_about = "Preview which account `agyc` would choose for the target model.\n\n\
            Uses the same quota snapshot, reservation accounting, on-demand refresh\n\
            and tie-breaking rules as `agyc`, without launching agy or reserving quota.",
        after_help = SELECT_EXAMPLES
    )]
    Select {
        /// Model ID or display name (defaults to ~/.gemini/antigravity-cli/settings.json).
        #[arg(long)]
        model: Option<String>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Create agy-1..agy-N and agyc symlinks to this executable.
    #[command(
        long_about = "Create symlinks agy-1 .. agy-COUNT and agyc pointing at this\n\
            executable. Reuse links to this executable and refuse to replace\n\
            other files or links. Move links pinned to a Homebrew Cellar version\n\
            aside before linking through opt.",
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
    #[cfg(target_os = "linux")]
    /// Install the privileged agy-mount helper for the current user.
    #[command(
        long_about = "Install the privileged `agy-mount` helper to\n\
            /usr/local/libexec/agy-mount-<UID> with root ownership, user-only\n\
            execute ACL, and CAP_SYS_ADMIN file capability.\n\n\
            Requires sudo, setfacl, and setcap. Run as your normal user.",
        after_help = INSTALL_HELPER_EXAMPLES
    )]
    InstallHelper {
        /// Path to the agy-mount binary (auto-detected if omitted).
        #[arg(long)]
        helper: Option<PathBuf>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    #[cfg(target_os = "linux")]
    /// Remove the privileged agy-mount helper for the current user.
    #[command(
        long_about = "Remove /usr/local/libexec/agy-mount-<UID> for the current user.\n\n\
            Requires sudo. Run as your normal user.",
        after_help = UNINSTALL_HELPER_EXAMPLES
    )]
    UninstallHelper {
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
    let internal_cli = env::var_os(launcher::INTERNAL_CLI_ENV).is_some();
    if internal_cli {
        // SAFETY: Called at startup before any threads are spawned. Removing
        // the marker ensures it is never inherited by user-launched agy.
        unsafe { env::remove_var(launcher::INTERNAL_CLI_ENV) };
    }
    if !internal_cli && launcher::is_auto_argv0(&argv0) {
        let paths = Paths::from_env()?;
        return launcher::run_auto(&paths, args.collect());
    }
    if !internal_cli && let Some(account) = launcher::account_from_argv0(&argv0) {
        let paths = Paths::from_env()?;
        return launcher::run(&paths, account, args.collect());
    }
    let command = Cli::parse().command;
    // Helper management subcommands do not touch HOME; dispatch before
    // Paths::from_env() so scripts running with an empty HOME still work.
    #[cfg(target_os = "linux")]
    match command {
        Cmd::InstallHelper { helper, json } => return install_helper_cmd(helper.as_deref(), json),
        Cmd::UninstallHelper { json } => return uninstall_helper_cmd(json),
        _ => {}
    }
    let paths = Paths::from_env()?;
    match command {
        Cmd::Run { account, agy_args } => launcher::run(&paths, account, agy_args),
        Cmd::Status { json } => status(&paths, json),
        Cmd::Start { json } => service::run(&paths, None, json),
        Cmd::Restart { force, json } => service::run(&paths, Some(force), json),
        Cmd::Stop { force, json } => stop(&paths, force, json),
        Cmd::Link { count, dir, json } => link(&paths, count, dir, json),
        #[cfg(target_os = "linux")]
        Cmd::InstallHelper { .. } | Cmd::UninstallHelper { .. } => unreachable!(),
        Cmd::Alias {
            account,
            name,
            clear,
            json,
        } => alias_cmd(&paths, account, name, clear, json),
        Cmd::Plan {
            account,
            plan,
            clear,
            json,
        } => plan_cmd(&paths, account, plan, clear, json),
        Cmd::Select { model, json } => select_cmd(&paths, model, json),
        Cmd::Usage { json } => show_usage(&paths, json),
        Cmd::Refresh {
            account,
            json: false,
        } => refresh_text(&paths, account, std::io::stdout().lock()),
        Cmd::Refresh {
            account,
            json: true,
        } => match refresh_usage(&paths, account) {
            Ok(records) => print_usage(&paths, &records, true, true, true),
            Err(e) => {
                println!(
                    "{}",
                    json!({"ok":false, "message":format!("{e:#}"), "accounts":[]})
                );
                Ok(1)
            }
        },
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
        r.daemon_pid,
        r.display_version.as_deref().unwrap_or(&r.version),
        r.handovers
    );
    if r.accounts.is_empty() {
        println!("no active accounts");
    }
    let aliases = alias::load_all(paths);
    for a in &r.accounts {
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        let state = "profile";
        #[cfg(target_os = "linux")]
        let state = if a.mounted { "mounted" } else { "not mounted" };
        println!(
            "account {}: {state}, {} instance(s)",
            alias::display(a.account, aliases.get(&a.account).map(String::as_str)),
            a.instances.len()
        );
        for i in &a.instances {
            println!("  instance {} pid {} cwd {}", i.id, i.pid, i.cwd);
        }
    }
    Ok(0)
}

fn stop(paths: &Paths, force: bool, as_json: bool) -> Result<i32> {
    let (ok, message) = match service::stop(paths, force) {
        Ok(service::Stopped::NotRunning) => (true, "daemon was not running".to_string()),
        Ok(service::Stopped::Gracefully) => (true, "daemon stopped".to_string()),
        Ok(service::Stopped::Killed(pid)) => {
            (true, format!("ended unresponsive daemon (pid {pid})"))
        }
        Err(e) => (false, format!("{e:#}")),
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

#[cfg(unix)]
fn link(paths: &Paths, count: u32, dir: Option<PathBuf>, as_json: bool) -> Result<i32> {
    let dir = dir.unwrap_or_else(|| paths.home.join(".local/bin"));
    let installed = env::current_exe()?.canonicalize()?;
    // Link through Homebrew's opt symlink so upgrades do not leave the links
    // pointing into a deleted versioned directory.
    let exe = upgrade::stable_exe_path(&installed);
    std::fs::create_dir_all(&dir)?;
    let links: Vec<_> = (1..=count)
        .map(|n| dir.join(format!("agy-{n}")))
        .chain(std::iter::once(dir.join("agyc")))
        .collect();
    // Check every destination before creating any links. Never unlink an
    // existing command, even if it changes after this check.
    let mut missing = Vec::new();
    for link in &links {
        match std::fs::symlink_metadata(link) {
            Ok(m) if m.is_symlink() && link.canonicalize().as_ref().ok() == Some(&installed) => {
                if exe != installed {
                    let target = std::fs::read_link(link)?;
                    if upgrade::homebrew_opt(&target).is_some() {
                        bail!(
                            "{} points directly into Cellar at {}. Move the link aside and rerun link to use {}",
                            link.display(),
                            target.display(),
                            exe.display()
                        );
                    }
                }
            }
            Ok(_) => bail!("refusing to replace existing command {}", link.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => missing.push(link),
            Err(e) => return Err(e).with_context(|| format!("check {}", link.display())),
        }
    }
    for link in missing {
        std::os::unix::fs::symlink(&exe, link)
            .with_context(|| format!("link {}", link.display()))?;
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "target": exe.to_string_lossy(),
                "links": links.iter().map(|link| link.to_string_lossy()).collect::<Vec<_>>(),
            }))?
        );
    } else {
        for l in &links {
            println!("{} -> {}", l.display(), exe.display());
        }
    }
    Ok(0)
}

#[cfg(windows)]
fn same_file_contents(a: &std::path::Path, b: &std::path::Path) -> Result<bool> {
    use std::io::Read;
    let ma = std::fs::metadata(a)?;
    let mb = std::fs::metadata(b)?;
    if ma.len() != mb.len() {
        return Ok(false);
    }
    let mut fa = std::fs::File::open(a)?;
    let mut fb = std::fs::File::open(b)?;
    let mut ba = [0u8; 65536];
    let mut bb = [0u8; 65536];
    loop {
        let na = fa.read(&mut ba)?;
        let nb = fb.read(&mut bb)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

#[cfg(windows)]
fn link(paths: &Paths, count: u32, dir: Option<PathBuf>, as_json: bool) -> Result<i32> {
    let dir = dir.unwrap_or_else(|| paths.home.join(".local").join("bin"));
    let exe = env::current_exe()?.canonicalize()?;
    let exe_id = agy_accounts::win_sec::file_identity(&exe)?
        .with_context(|| format!("inspect {}", exe.display()))?;
    std::fs::create_dir_all(&dir)?;
    let links: Vec<_> = (1..=count)
        .map(|n| dir.join(format!("agy-{n}.exe")))
        .chain(std::iter::once(dir.join("agyc.exe")))
        .collect();
    // Check every destination before creating any link/copy. Never replace an
    // existing unrelated command.
    let mut missing = Vec::new();
    for dest in &links {
        match agy_accounts::win_sec::file_identity(dest)? {
            None => missing.push(dest),
            Some(id)
                if !id.is_dir
                    && !id.is_reparse_point
                    && (id.file_index == exe_id.file_index || same_file_contents(dest, &exe)?) => {}
            Some(_) => bail!("refusing to replace existing command {}", dest.display()),
        }
    }
    for dest in missing {
        match std::fs::hard_link(&exe, dest) {
            Ok(()) => {}
            Err(e)
                if e.kind() == std::io::ErrorKind::CrossesDevices
                    || e.raw_os_error() == Some(17) =>
            {
                std::fs::copy(&exe, dest).with_context(|| format!("copy {}", dest.display()))?;
            }
            Err(e) => return Err(e).with_context(|| format!("link {}", dest.display())),
        }
    }
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "target": exe.to_string_lossy(),
                "links": links.iter().map(|link| link.to_string_lossy()).collect::<Vec<_>>(),
            }))?
        );
    } else {
        for l in &links {
            println!("{} -> {}", l.display(), exe.display());
        }
    }
    Ok(0)
}

fn show_usage(paths: &Paths, as_json: bool) -> Result<i32> {
    let daemon_started =
        launcher::connect(paths).is_some() || launcher::connect_or_spawn(paths).is_ok();
    let records: Vec<_> = usage::accounts(paths)
        .into_iter()
        .map(|a| (a, usage::load(paths, a)))
        .collect();
    print_usage(paths, &records, daemon_started, false, as_json)
}

type UsageRow = (u32, Option<usage::Record>);

fn open_refresh(
    paths: &Paths,
    account: Option<u32>,
    progress: bool,
) -> Result<BufReader<ipc::Stream>> {
    let mut stream = launcher::connect_or_spawn(paths)?;
    proto::send(&mut stream, &Request::Refresh { account, progress })?;
    Ok(BufReader::new(stream))
}

fn read_refresh_reply(reader: &mut impl BufRead) -> Result<Response> {
    match proto::recv(reader)? {
        Some(Response::Error { message }) => bail!("{message}"),
        Some(reply) => Ok(reply),
        None => bail!("daemon closed the connection; if outdated, run agy-accounts restart"),
    }
}

fn refresh_rows(paths: &Paths, records: Vec<usage::CachedRecord>) -> Vec<UsageRow> {
    records
        .into_iter()
        .map(|snapshot| {
            let record = snapshot.into_refresh_result(paths);
            (record.account, Some(record))
        })
        .collect()
}

fn refresh_usage(paths: &Paths, account: Option<u32>) -> Result<Vec<UsageRow>> {
    match read_refresh_reply(&mut open_refresh(paths, account, false)?)? {
        Response::Refreshed { records } => Ok(refresh_rows(paths, records)),
        other => bail!("unexpected daemon reply: {other:?}"),
    }
}

fn refresh_text(paths: &Paths, account: Option<u32>, mut out: impl Write) -> Result<i32> {
    let mut reader = open_refresh(paths, account, true)?;
    let aliases = alias::load_all(paths);
    let plans = plan::load_all(paths);
    let mut failed = false;
    loop {
        match read_refresh_reply(&mut reader)? {
            Response::Refreshing {
                account,
                index,
                total,
            } => {
                if index > 1 {
                    writeln!(out)?;
                }
                let name = alias::display(account, aliases.get(&account).map(String::as_str));
                writeln!(out, "[{index}/{total}] Refreshing {name}...")?;
            }
            Response::RefreshResult {
                result: Ok(snapshot),
            } => {
                let record = snapshot.into_refresh_result(paths);
                failed |= !record.ok;
                let rows = [(record.account, Some(record))];
                write!(out, "{}", usage::render(&rows, &aliases, &plans))?;
            }
            Response::RefreshResult {
                result: Err(message),
            } => {
                failed = true;
                writeln!(out, "{message}")?;
            }
            Response::RefreshFinished => return Ok(i32::from(failed)),
            // Older daemons ignore the progress option and return one batch.
            Response::Refreshed { records } => {
                let rows = refresh_rows(paths, records);
                write!(out, "{}", usage::render(&rows, &aliases, &plans))?;
                out.flush()?;
                return Ok(i32::from(any_usage_failed(&rows)));
            }
            other => bail!("unexpected daemon reply: {other:?}"),
        }
        out.flush()?;
    }
}

fn any_usage_failed(records: &[UsageRow]) -> bool {
    records
        .iter()
        .any(|(_, record)| !record.as_ref().is_some_and(|record| record.ok))
}

fn print_usage(
    paths: &Paths,
    records: &[UsageRow],
    daemon_started: bool,
    refreshed: bool,
    as_json: bool,
) -> Result<i32> {
    let failed = refreshed && any_usage_failed(records);
    let aliases = alias::load_all(paths);
    let plans = plan::load_all(paths);
    if as_json {
        let list: Vec<serde_json::Value> = records
            .iter()
            .map(|(a, r)| {
                json!({
                    "account": a,
                    "alias": aliases.get(a),
                    "plan": plans.get(a),
                    "usage": r.as_ref().map(usage::public_record)
                })
            })
            .collect();
        let mut v = json!({ "daemon_running": daemon_started, "accounts": list });
        if refreshed {
            v["ok"] = json!(!failed);
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(i32::from(failed));
    }
    if records.is_empty() {
        println!("no logged-in accounts; run agy-<N> and sign in first");
        return Ok(0);
    }
    print!("{}", usage::render(records, &aliases, &plans));
    if records.iter().any(|(_, r)| r.is_none()) {
        println!("missing or outdated usage; run agy-accounts refresh to update");
    } else if !refreshed
        && records
            .iter()
            .any(|(_, r)| r.as_ref().is_some_and(|r| !r.ok))
    {
        println!("showing cached results; run agy-accounts refresh to retry now");
    }
    if !daemon_started {
        eprintln!("agy-accounts: daemon is not running; usage will not refresh");
    }
    Ok(i32::from(failed))
}

fn alias_cmd(
    paths: &Paths,
    account: Option<u32>,
    name: Option<String>,
    clear: bool,
    as_json: bool,
) -> Result<i32> {
    let Some(account) = account else {
        let mut all: Vec<(u32, String)> = alias::load_all(paths).into_iter().collect();
        all.sort_unstable();
        if as_json {
            let list: Vec<_> = all
                .iter()
                .map(|(n, a)| json!({ "account": n, "alias": a }))
                .collect();
            println!("{}", serde_json::to_string_pretty(&list)?);
        } else if all.is_empty() {
            println!("no aliases set; use: agy-accounts alias <N> <NAME>");
        } else {
            for (n, a) in all {
                println!("agy-{n}\t{a}");
            }
        }
        return Ok(0);
    };
    let (value, message) = if let Some(name) = name {
        let a = alias::set(paths, account, &name)?;
        let m = format!("agy-{account} alias set to {a:?}");
        (Some(a), m)
    } else if clear {
        let had = alias::clear(paths, account)?;
        let m = if had {
            format!("agy-{account} alias cleared")
        } else {
            format!("agy-{account} has no alias")
        };
        (None, m)
    } else {
        let a = alias::load(paths, account);
        let m = a
            .clone()
            .unwrap_or_else(|| format!("agy-{account} has no alias"));
        (a, m)
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "account": account, "alias": value }))?
        );
    } else {
        println!("{message}");
    }
    Ok(0)
}

fn plan_cmd(
    paths: &Paths,
    account: Option<u32>,
    plan_name: Option<String>,
    clear: bool,
    as_json: bool,
) -> Result<i32> {
    let Some(account) = account else {
        let mut all: Vec<(u32, String)> = plan::load_all(paths).into_iter().collect();
        all.sort_unstable();
        if as_json {
            let list: Vec<_> = all
                .iter()
                .map(|(n, p)| json!({ "account": n, "plan": p }))
                .collect();
            println!("{}", serde_json::to_string_pretty(&list)?);
        } else if all.is_empty() {
            println!("no accounts found; unset plans default to 1x");
        } else {
            for (n, p) in all {
                println!("agy-{n}\t{p}");
            }
        }
        return Ok(0);
    };
    let (value, message) = if let Some(name) = plan_name {
        let p = plan::set(paths, account, &name)?;
        let m = format!("agy-{account} plan set to {p:?}");
        (p, m)
    } else if clear {
        plan::clear(paths, account)?;
        (
            plan::DEFAULT.to_string(),
            format!("agy-{account} using default plan {}", plan::DEFAULT),
        )
    } else {
        let p = plan::load(paths, account).context("cannot read account plan")?;
        (p.clone(), p)
    };
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({ "account": account, "plan": value }))?
        );
    } else {
        println!("{message}");
    }
    Ok(0)
}

fn select_cmd(paths: &Paths, model: Option<String>, as_json: bool) -> Result<i32> {
    let resolved = select::resolve_model_override(model.as_deref(), paths)?;
    let report = launcher::preview_select(paths, &resolved)?;
    let ok = report.selected.is_some();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", select::render_preview(&report));
    }
    Ok(if ok { 0 } else { 1 })
}

#[cfg(target_os = "linux")]
fn install_helper_cmd(explicit: Option<&std::path::Path>, as_json: bool) -> Result<i32> {
    let report = helper::install_helper(explicit, as_json)?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&helper::format_install_json(&report)?)?
        );
    } else {
        println!(
            "installed {} -> {}",
            report.source.display(),
            report.target.display()
        );
    }
    Ok(0)
}

#[cfg(target_os = "linux")]
fn uninstall_helper_cmd(as_json: bool) -> Result<i32> {
    let report = helper::uninstall_helper()?;
    if as_json {
        println!(
            "{}",
            serde_json::to_string_pretty(&helper::format_uninstall_json(&report)?)?
        );
    } else if report.removed {
        println!("removed {}", report.target.display());
    } else {
        println!("{} was not installed", report.target.display());
    }
    Ok(0)
}
