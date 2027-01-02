//! Planned master handover CLI (`oxideswarm handover give|take|status|cancel|retire`, design 0127).

mod bundle;
mod channel;
mod give;
mod protocol;
mod take;

use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use rusty_grid_core::error::{GridError, GridResult};
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::handover::{HandoverRole, HandoverState, HANDOVER_REQUEST_FILE};
use rusty_grid_master::action_cache::ACTION_CACHE_FILE;
use rusty_grid_master::cold_results::COLD_RESULTS_DIR;

use crate::cli_app::resolve_state_dir_value;
use crate::config::{resolve_string, ConfigFile};
use crate::connect::DEFAULT_MASTER_ADDR;
use crate::join::parse_yes_no_confirmation;
use crate::secret_cmd::SecretOpts;
use crate::wordlist::PairCode;

use self::bundle::{
    read_handover_seen_workers, resolve_master_paths, SeenWorkerRecord, HANDOVER_SEEN_FILE,
};
use self::give::{format_give_host_hint, run_give_with_hooks, GiveOptions};
use self::take::{list_sibling_incoming_dirs, run_take_finish, run_take_with_hooks, TakeOptions};

/// Arguments for `oxideswarm handover`.
#[derive(Parser, Debug, Clone)]
pub struct HandoverArgs {
    #[command(subcommand)]
    pub command: HandoverCommand,
}

/// Subcommands of `oxideswarm handover` (design 0127 D1–D5, D7).
#[derive(Subcommand, Debug, Clone)]
pub enum HandoverCommand {
    /// Hand the master role (queue, results, blobs, members, identity) over to another machine
    Give(HandoverGiveArgs),

    /// Take over the master role from the old machine using the one-time short code (or `--finish`)
    Take(HandoverTakeArgs),

    /// Show handover epoch, role, target address, and (on a signpost) seen workers
    Status(HandoverStatusArgs),

    /// Cancel an uncommitted handover on either side
    Cancel(HandoverCancelArgs),

    /// Delete cluster keys and old master state on a moved machine (keeps `node.key`)
    Retire(HandoverRetireArgs),
}

/// Note: per design 0127 D2 ("No flag skips this question"), `give` deliberately has no `--yes` flag.
#[derive(Parser, Debug, Clone)]
pub struct HandoverGiveArgs {
    #[arg(long, value_name = "DIR", help = "Master state directory to hand over")]
    pub state_dir: Option<PathBuf>,

    #[arg(
        long,
        value_name = "DIR",
        help = "Master blob store directory (default: <state-dir>/blobs)"
    )]
    pub blob_dir: Option<PathBuf>,

    #[arg(
        long,
        value_name = "PATH",
        help = "Master P2P key file (default: ~/.oxideswarm/master_key.bin)"
    )]
    pub p2p_key_file: Option<PathBuf>,

    #[arg(
        long,
        value_name = "ADDR",
        help = "Old master grid listen address for temporary moving/moved replies"
    )]
    pub listen: Option<String>,

    #[arg(
        long,
        value_name = "HOST",
        help = "Explicit host or VPN IP to print for --host hints"
    )]
    pub host: Option<String>,

    #[arg(
        long,
        default_value_t = 15,
        help = "Seconds to wait for the running master to stop cleanly"
    )]
    pub stop_timeout_secs: u64,
}

#[derive(Parser, Debug, Clone)]
pub struct HandoverTakeArgs {
    #[arg(
        value_name = "CODE",
        help = "One-time handover code printed by `handover give` (omit with --finish)"
    )]
    pub code: Option<String>,

    #[arg(
        long,
        help = "Finish a staged handover when the old machine is unreachable after committing"
    )]
    pub finish: bool,

    #[arg(
        long,
        value_name = "DIR",
        help = "Target master state directory on this machine"
    )]
    pub state_dir: Option<PathBuf>,

    #[arg(
        long,
        value_name = "HOST:PORT",
        help = "Explicit old-master handover address (bypasses LAN UDP discovery)"
    )]
    pub host: Option<String>,

    #[arg(
        long,
        value_name = "ADDR",
        help = "Grid listen address this machine will serve the cluster on (default 0.0.0.0:8088)"
    )]
    pub listen: Option<String>,

    #[arg(
        long,
        help = "Allow taking over into a directory that already holds another master (renames the old directory aside, never deletes)"
    )]
    pub replace: bool,

    #[arg(
        long,
        value_name = "PATH",
        help = "Destination path for master_key.bin (default: ~/.oxideswarm/master_key.bin)"
    )]
    pub p2p_key_file: Option<PathBuf>,
}

#[derive(Parser, Debug, Clone)]
pub struct HandoverStatusArgs {
    #[arg(long, value_name = "DIR", help = "Master state directory to inspect")]
    pub state_dir: Option<PathBuf>,

    #[arg(long, help = "Format status as JSON")]
    pub json: bool,
}

#[derive(Parser, Debug, Clone)]
pub struct HandoverCancelArgs {
    #[arg(
        long,
        value_name = "DIR",
        help = "Master state directory to cancel handover on"
    )]
    pub state_dir: Option<PathBuf>,
}

#[derive(Parser, Debug, Clone)]
pub struct HandoverRetireArgs {
    #[arg(
        long,
        value_name = "DIR",
        help = "Moved master state directory to retire"
    )]
    pub state_dir: Option<PathBuf>,

    #[arg(
        long,
        value_name = "PATH",
        help = "Master P2P key file to delete (default: ~/.oxideswarm/master_key.bin)"
    )]
    pub p2p_key_file: Option<PathBuf>,
}

/// Entrypoint for `oxideswarm handover ...`.
pub async fn run_handover(
    args: HandoverArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let res = match args.command {
        HandoverCommand::Give(g) => run_give_cli(g, config_file.as_ref(), &secret_opts).await,
        HandoverCommand::Take(t) => run_take_cli(t, config_file.as_ref(), &secret_opts).await,
        HandoverCommand::Status(s) => run_status_cli(s, config_file.as_ref()),
        HandoverCommand::Cancel(c) => run_cancel_cli(c, config_file.as_ref()),
        HandoverCommand::Retire(r) => run_retire_cli(r, config_file.as_ref(), &secret_opts),
    };
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn require_state_dir(
    cli_flag: Option<PathBuf>,
    config_file: Option<&ConfigFile>,
) -> GridResult<PathBuf> {
    let master_cfg = config_file.and_then(|c| c.master.as_ref());
    resolve_state_dir_value(
        cli_flag,
        std::env::var("RUSTY_GRID_STATE_DIR").ok().as_deref(),
        master_cfg.and_then(|m| m.state_dir.as_deref()),
    )
    .ok_or_else(|| {
        GridError::Config(
            "no --state-dir configured (a master without --state-dir has nothing on disk; pass --state-dir DIR or set RUSTY_GRID_STATE_DIR)".into(),
        )
    })
}

fn prompt_yes_no_stdin(prompt: &str) -> GridResult<bool> {
    print!("{prompt}");
    io::stdout().flush().map_err(GridError::Io)?;
    let mut line = String::new();
    io::stdin().read_line(&mut line).map_err(GridError::Io)?;
    Ok(parse_yes_no_confirmation(&line))
}

async fn run_give_cli(
    args: HandoverGiveArgs,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
) -> GridResult<()> {
    let state_dir = require_state_dir(args.state_dir, config_file)?;
    let master_cfg = config_file.and_then(|c| c.master.as_ref());
    let listen_str = resolve_string(
        args.listen,
        &["RUSTY_GRID_MASTER_LISTEN", "RUSTY_GRID_LISTEN"],
        master_cfg.and_then(|m| m.listen.clone()),
        DEFAULT_MASTER_ADDR,
    );
    let old_master_listen = listen_str.parse::<SocketAddr>().ok();
    let advertise_host = args.host.clone();

    let opts = GiveOptions {
        state_dir,
        blob_dir: args.blob_dir,
        p2p_key_file: args.p2p_key_file,
        node_key_path: None,
        secret_file_path: None,
        old_master_listen,
        stop_timeout: Duration::from_secs(args.stop_timeout_secs.max(1)),
        control_accept_timeout: Duration::from_secs(600),
        data_step_timeout: protocol::HANDOVER_DATA_STEP_TIMEOUT,
        code_override: None,
        bind_ip_override: None,
        udp_port_override: None,
        post_commit_grace: Duration::from_secs(2),
        fault: None,
    };

    let outcome = run_give_with_hooks(
        opts,
        config_file,
        secret_opts,
        |code, ctrl_addr| {
            let hint = format_give_host_hint(ctrl_addr, advertise_host.as_deref());
            println!("Handover code: {code}");
            println!("On the new machine, run:");
            println!("  oxideswarm handover take {code}");
            println!("(If broadcasts are blocked, add: --host {hint})");
        },
        prompt_yes_no_stdin,
        || {
            eprintln!("Handover aborted before commit; the old master state is unchanged and may be started again.");
        },
    )
    .await?;

    if outcome.declined {
        println!("Handover cancelled; nothing was changed.");
        return Ok(());
    }
    if outcome.committed {
        let pause_ms = outcome.master_pause.map_or(0, |d| d.as_millis());
        println!(
            "Handover committed (epoch {}, pause {} ms). New master: {}",
            outcome.epoch,
            pause_ms,
            outcome.moved_to.join(", ")
        );
        println!(
            "Note: until you run `oxideswarm handover retire`, both machines still hold the cluster keys."
        );
    }
    Ok(())
}

async fn run_take_cli(
    args: HandoverTakeArgs,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
) -> GridResult<()> {
    let state_dir = require_state_dir(args.state_dir, config_file)?;
    let config_path = config_file
        .and_then(|c| c.source_path.0.clone())
        .or_else(|| crate::config::default_oxideswarm_dir().map(|d| d.join("rusty-grid.toml")));
    if args.finish {
        if args.code.is_some() {
            return Err(GridError::Config(
                "do not pass a code together with --finish".into(),
            ));
        }
        let outcome = run_take_finish(
            &state_dir,
            args.replace,
            args.p2p_key_file.as_deref(),
            secret_opts.file.as_deref(),
            config_path.as_deref(),
            prompt_yes_no_stdin,
        )?;
        println!(
            "Handover finished (epoch {}) at {}. Start the new master with `oxideswarm master --state-dir {}`.",
            outcome.epoch,
            outcome.state_dir.display(),
            outcome.state_dir.display()
        );
        return Ok(());
    }

    let raw_code = args.code.ok_or_else(|| {
        GridError::Config("missing handover code (or pass --finish for a staged handover)".into())
    })?;
    let code = PairCode::parse(&raw_code)
        .map_err(|e| GridError::Config(format!("invalid handover code: {e}")))?;

    let master_cfg = config_file.and_then(|c| c.master.as_ref());
    let listen_str = resolve_string(
        args.listen,
        &["RUSTY_GRID_MASTER_LISTEN", "RUSTY_GRID_LISTEN"],
        master_cfg.and_then(|m| m.listen.clone()),
        "0.0.0.0:8088",
    );
    let listen_addr: SocketAddr = listen_str
        .parse()
        .map_err(|e| GridError::Config(format!("invalid --listen address '{listen_str}': {e}")))?;

    let opts = TakeOptions {
        state_dir,
        p2p_key_path: args.p2p_key_file,
        secret_file_path: secret_opts.file.clone(),
        node_key_path: None,
        config_path,
        host: args.host,
        listen_addr,
        replace: args.replace,
        bind_ip_override: None,
        udp_port_override: None,
        free_disk_override: None,
        commit_poll_timeout: Duration::from_secs(15),
        commit_poll_interval: Duration::from_secs(1),
        fault: None,
    };

    let outcome = run_take_with_hooks(&code, opts, |digits| {
        println!("Check: {digits}");
        println!("Confirm on the old machine to begin transfer...");
    })
    .await?;

    if let Some(ref backup) = outcome.replaced_backup {
        println!(
            "Previous state directory renamed aside to {}",
            backup.display()
        );
    }
    println!(
        "Handover complete (epoch {}) at {}. Start the new master with `oxideswarm master --state-dir {}`.",
        outcome.epoch,
        outcome.state_dir.display(),
        outcome.state_dir.display()
    );
    Ok(())
}

/// Structured status output for `oxideswarm handover status` (design 0127 D7).
#[derive(Debug, Clone, serde::Serialize)]
pub struct HandoverStatusReport {
    pub state_dir: String,
    pub epoch: u64,
    pub role: String,
    pub moved_to: Vec<String>,
    pub at: u64,
    pub incoming_staging_dirs: Vec<String>,
    pub seen_workers: Vec<SeenWorkerRecord>,
}

pub(crate) fn inspect_handover_status(state_dir: &Path) -> GridResult<HandoverStatusReport> {
    let state = HandoverState::load(state_dir)
        .map_err(|e| GridError::Config(format!("cannot read handover state: {e}")))?;
    let incoming = list_sibling_incoming_dirs(state_dir)?
        .into_iter()
        .map(|(p, _)| p.display().to_string())
        .collect();
    let seen_workers = if state.role == HandoverRole::Moved {
        read_handover_seen_workers(state_dir)
    } else {
        Vec::new()
    };
    Ok(HandoverStatusReport {
        state_dir: state_dir.display().to_string(),
        epoch: state.epoch,
        role: state.role.as_str().to_string(),
        moved_to: state.moved_to,
        at: state.at,
        incoming_staging_dirs: incoming,
        seen_workers,
    })
}

fn run_status_cli(args: HandoverStatusArgs, config_file: Option<&ConfigFile>) -> GridResult<()> {
    let state_dir = require_state_dir(args.state_dir, config_file)?;
    let report = inspect_handover_status(&state_dir)?;
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    println!("State directory: {}", report.state_dir);
    println!("Role:            {}", report.role);
    println!("Epoch:           {}", report.epoch);
    if !report.moved_to.is_empty() {
        println!("Moved to:        {}", report.moved_to.join(", "));
    }
    if !report.incoming_staging_dirs.is_empty() {
        println!(
            "Staged incoming: {}",
            report.incoming_staging_dirs.join(", ")
        );
    }
    if report.role == "moved" {
        println!("Seen workers:    {}", report.seen_workers.len());
        for w in &report.seen_workers {
            match w.last_seen {
                Some(ts) => println!("  - {} (last seen unix {})", w.worker_id, ts),
                None => println!("  - {}", w.worker_id),
            }
        }
    }
    Ok(())
}

/// Cancels an uncommitted handover on either side (design 0127 D7).
pub(crate) fn cancel_handover_state_dir(state_dir: &Path) -> GridResult<Vec<PathBuf>> {
    if state_dir.exists() {
        let state = HandoverState::load(state_dir)
            .map_err(|e| GridError::Config(format!("cannot read handover state: {e}")))?;
        if state.role == HandoverRole::Moved {
            return Err(GridError::Config(
                "handover is already committed (`role: moved`); cannot cancel (use `handover retire` to remove old keys/state)"
                    .into(),
            ));
        }
    }
    let mut removed = Vec::new();
    let req_path = state_dir.join(HANDOVER_REQUEST_FILE);
    if let Ok(meta) = fs::symlink_metadata(&req_path) {
        if !is_link_or_reparse(&meta) && meta.is_file() {
            fs::remove_file(&req_path).map_err(GridError::Io)?;
            removed.push(req_path);
        }
    }
    for (dir, _) in list_sibling_incoming_dirs(state_dir)? {
        fs::remove_dir_all(&dir).map_err(GridError::Io)?;
        removed.push(dir);
    }
    if state_dir.is_dir() {
        if let Ok(st) = HandoverState::load(state_dir) {
            if st.role == HandoverRole::Incoming {
                fs::remove_dir_all(state_dir).map_err(GridError::Io)?;
                removed.push(state_dir.to_path_buf());
            }
        }
    }
    Ok(removed)
}

fn run_cancel_cli(args: HandoverCancelArgs, config_file: Option<&ConfigFile>) -> GridResult<()> {
    let state_dir = require_state_dir(args.state_dir, config_file)?;
    let removed = cancel_handover_state_dir(&state_dir)?;
    if removed.is_empty() {
        println!(
            "No uncommitted handover state found for {}.",
            state_dir.display()
        );
    } else {
        println!("Cancelled uncommitted handover and removed:");
        for p in removed {
            println!("  - {}", p.display());
        }
    }
    Ok(())
}

/// Retires a moved old master: removes cluster keys and old state files while keeping `node.key`
/// (design 0127 D7).
pub(crate) fn retire_moved_master<Confirm>(
    state_dir: &Path,
    p2p_key_override: Option<PathBuf>,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
    mut confirm: Confirm,
) -> GridResult<Vec<PathBuf>>
where
    Confirm: FnMut(&str) -> GridResult<bool>,
{
    let state = HandoverState::load(state_dir)
        .map_err(|e| GridError::Config(format!("cannot read handover state: {e}")))?;
    if state.role != HandoverRole::Moved {
        return Err(GridError::Config(format!(
            "cannot retire {}: role is '{}' (only a 'moved' master directory may be retired)",
            state_dir.display(),
            state.role
        )));
    }
    let paths = resolve_master_paths(
        state_dir.to_path_buf(),
        None,
        p2p_key_override,
        config_file,
        secret_opts,
    );

    let prompt = format!(
        "Retire moved master at {} (moved to {})?\n  \
         This deletes the cluster's keys (master_noise.key, master_key.bin, cluster.secret), \
         members.json, snapshots, journal, cache, and blobs from this machine.\n  \
         This machine's own node.key is kept so it stays an enrolled worker/client. Continue? [y/N] ",
        state_dir.display(),
        state.moved_to.join(", ")
    );
    if !confirm(&prompt)? {
        return Err(GridError::Config(
            "handover retire cancelled by operator".into(),
        ));
    }

    let mut removed = Vec::new();
    let files_to_delete = [
        paths.master_noise_key_path.clone(),
        paths.members_path.clone(),
        state_dir.join("snapshot.bin"),
        state_dir.join("journal.bin"),
        state_dir.join(ACTION_CACHE_FILE),
        state_dir.join(HANDOVER_SEEN_FILE),
        state_dir.join(HANDOVER_REQUEST_FILE),
        state_dir.join(rusty_grid_core::handover::HANDOVER_STATE_FILE),
    ];
    for p in files_to_delete {
        remove_regular_if_present(&p, &mut removed)?;
    }
    if let Some(ref p) = paths.p2p_key_path {
        remove_regular_if_present(p, &mut removed)?;
    }
    if let Some(ref p) = paths.secret_file_path {
        remove_regular_if_present(p, &mut removed)?;
    }

    // Remove `snapshot.moved-*.bin` backups.
    if let Ok(entries) = fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("snapshot.moved-") && name.ends_with(".bin") {
                remove_regular_if_present(&entry.path(), &mut removed)?;
            }
        }
    }

    for dir in [paths.blob_dir, state_dir.join(COLD_RESULTS_DIR)] {
        if let Ok(meta) = fs::symlink_metadata(&dir) {
            if !is_link_or_reparse(&meta) && meta.is_dir() {
                fs::remove_dir_all(&dir).map_err(GridError::Io)?;
                removed.push(dir);
            }
        }
    }
    Ok(removed)
}

fn remove_regular_if_present(path: &Path, removed: &mut Vec<PathBuf>) -> GridResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if !is_link_or_reparse(&meta) && meta.is_file() => {
            fs::remove_file(path).map_err(GridError::Io)?;
            removed.push(path.to_path_buf());
            Ok(())
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(GridError::Io(e)),
    }
}

fn run_retire_cli(
    args: HandoverRetireArgs,
    config_file: Option<&ConfigFile>,
    secret_opts: &SecretOpts,
) -> GridResult<()> {
    let state_dir = require_state_dir(args.state_dir, config_file)?;
    let removed = retire_moved_master(
        &state_dir,
        args.p2p_key_file,
        config_file,
        secret_opts,
        prompt_yes_no_stdin,
    )?;
    println!(
        "Retired old master ({} item(s) removed). This machine's node.key was kept.",
        removed.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
