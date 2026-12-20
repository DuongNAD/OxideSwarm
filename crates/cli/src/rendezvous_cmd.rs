//! Standalone HTTP Rendezvous Registry CLI (`oxideswarm rendezvous`, `FEAT-7`).

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Args;
use rusty_grid_master::{
    remove_port_file, spawn_rendezvous_server, write_port_file, KeyedRendezvousConfig,
    DEFAULT_MAX_LEASES, DEFAULT_MAX_TTL_SECS,
};

use crate::config::SecretSection;
use crate::secret_cmd::SecretOpts;

#[derive(Args, Debug, Clone)]
pub struct RendezvousArgs {
    /// Socket address for the standalone HTTP rendezvous registry server
    #[arg(
        short,
        long,
        default_value = "127.0.0.1:8090",
        env = "OXIDESWARM_RENDEZVOUS_LISTEN",
        help = "Socket address for the standalone HTTP rendezvous registry server"
    )]
    pub listen: String,

    /// File path where bound port number is written
    #[arg(
        long,
        help = "File path where bound port number is written (useful for ephemeral port 0)"
    )]
    pub port_file: Option<PathBuf>,

    /// Maximum number of distinct cluster leases kept concurrently in memory
    #[arg(
        long,
        default_value_t = DEFAULT_MAX_LEASES,
        help = "Maximum number of concurrent cluster leases kept in memory"
    )]
    pub max_leases: usize,

    /// Maximum TTL (in seconds) accepted on registration
    #[arg(
        long,
        default_value_t = DEFAULT_MAX_TTL_SECS,
        help = "Maximum lease TTL (in seconds) accepted on registration"
    )]
    pub max_ttl_secs: u64,

    /// Allow unsigned leases in the default slot (unsafe on non-loopback without --insecure)
    #[arg(
        long,
        help = "Allow unsigned leases in the default slot (unsafe on non-loopback without --insecure)"
    )]
    pub allow_unsigned: bool,

    /// Acknowledge allowing unsigned leases on a non-loopback bind address
    #[arg(
        long,
        help = "Allow --allow-unsigned on a non-loopback --listen address"
    )]
    pub insecure: bool,
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = sigterm.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Validates CLI arguments for `oxideswarm rendezvous` before binding any socket or writing
/// `--port-file`, returning actionable guidance for invalid inputs (`V-W5`).
pub(crate) fn validate_rendezvous_args(args: &RendezvousArgs) -> Result<SocketAddr, String> {
    if args.max_leases == 0 {
        return Err(
            "--max-leases must be >= 1 (pass a positive lease cap, e.g. --max-leases 64)"
                .to_string(),
        );
    }
    if args.max_ttl_secs == 0 {
        return Err(
            "--max-ttl-secs must be >= 1 (pass a positive TTL in seconds, e.g. --max-ttl-secs 300)"
                .to_string(),
        );
    }

    let listen_addr: SocketAddr = args.listen.trim().parse().map_err(|e| {
        format!(
            "Invalid --listen address '{}': {e} (expected IP:PORT, e.g. 127.0.0.1:8090 or 0.0.0.0:8090)",
            args.listen
        )
    })?;

    if args.allow_unsigned && !listen_addr.ip().is_loopback() && !args.insecure {
        return Err(format!(
            "Refusing to run `oxideswarm rendezvous --allow-unsigned` on non-loopback address {listen_addr} without --insecure. Unsigned leases let any reachable host overwrite the default discovery slot; bind to 127.0.0.1:<port>, remove --allow-unsigned, or pass --insecure to acknowledge the risk."
        ));
    }

    if let Some(ref port_path) = args.port_file {
        let raw = port_path.to_string_lossy();
        let trimmed = raw.trim();
        let has_trailing_sep = raw.ends_with('/') || raw.ends_with('\\');
        if trimmed.is_empty() || has_trailing_sep {
            return Err(format!(
                "Invalid --port-file '{}': pass a non-empty file path (not a directory), e.g. --port-file rendezvous.port",
                port_path.display()
            ));
        }
    }

    Ok(listen_addr)
}

/// Runs `oxideswarm rendezvous` (`FEAT-7`).
pub async fn run_rendezvous(args: RendezvousArgs, secret_opts: SecretOpts) -> ExitCode {
    let listen_addr = match validate_rendezvous_args(&args) {
        Ok(addr) => addr,
        Err(msg) => {
            eprintln!("{msg}");
            return ExitCode::FAILURE;
        }
    };

    // Only pin a ClusterSecret when explicitly requested via `--secret` or `--secret-file`.
    // Never auto-load `~/.oxideswarm/cluster.secret` here so a standalone registry can serve
    // multiple independent clusters via self-authenticating Ed25519 `key_signature` leases.
    let cluster_secret = if secret_opts.value.is_some() || secret_opts.file.is_some() {
        match secret_opts.resolve_with(None, SecretSection::Master, |_| None, None) {
            Ok(secret) => secret,
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let config = KeyedRendezvousConfig {
        max_leases: args.max_leases,
        max_ttl_secs: args.max_ttl_secs,
        allow_unsigned: args.allow_unsigned,
        cluster_secret,
    };

    let handle = match spawn_rendezvous_server(listen_addr, config).await {
        Ok(h) => h,
        Err(e) => {
            eprintln!("Failed to start rendezvous server on {listen_addr}: {e} (check whether another process is already bound to that port or try --listen 127.0.0.1:0)");
            return ExitCode::FAILURE;
        }
    };

    let local_addr = handle.local_addr();
    if let Some(ref port_path) = args.port_file {
        if let Err(e) = write_port_file(port_path, local_addr.port()).await {
            eprintln!(
                "Failed to write rendezvous port file {}: {e}",
                port_path.display()
            );
            handle.shutdown().await;
            return ExitCode::FAILURE;
        }
    }

    println!("OxideSwarm Rendezvous registry listening on http://{local_addr}");
    let _ = std::io::stdout().flush();

    wait_for_shutdown_signal().await;

    if let Some(ref port_path) = args.port_file {
        remove_port_file(port_path).await;
    }
    handle.shutdown().await;
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_args() -> RendezvousArgs {
        RendezvousArgs {
            listen: "127.0.0.1:8090".to_string(),
            port_file: None,
            max_leases: DEFAULT_MAX_LEASES,
            max_ttl_secs: DEFAULT_MAX_TTL_SECS,
            allow_unsigned: false,
            insecure: false,
        }
    }

    #[test]
    fn validate_rendezvous_args_accepts_loopback_and_ipv6() {
        let addr = validate_rendezvous_args(&valid_args()).expect("valid default args");
        assert_eq!(addr, "127.0.0.1:8090".parse::<SocketAddr>().unwrap());

        let mut v6 = valid_args();
        v6.listen = " [::1]:0 ".to_string();
        v6.allow_unsigned = true;
        let addr6 = validate_rendezvous_args(&v6).expect("loopback IPv6 unsigned allowed");
        assert!(addr6.ip().is_loopback());
    }

    #[test]
    fn validate_rendezvous_args_rejects_zero_limits_and_bad_listen_with_hints() {
        let mut zero_leases = valid_args();
        zero_leases.max_leases = 0;
        let err = validate_rendezvous_args(&zero_leases).unwrap_err();
        assert!(err.contains("--max-leases must be >= 1"));
        assert!(err.contains("--max-leases 64"));

        let mut zero_ttl = valid_args();
        zero_ttl.max_ttl_secs = 0;
        let err = validate_rendezvous_args(&zero_ttl).unwrap_err();
        assert!(err.contains("--max-ttl-secs must be >= 1"));
        assert!(err.contains("--max-ttl-secs 300"));

        let mut bad_listen = valid_args();
        bad_listen.listen = "not-a-socket".to_string();
        let err = validate_rendezvous_args(&bad_listen).unwrap_err();
        assert!(err.contains("Invalid --listen address"));
        assert!(err.contains("127.0.0.1:8090"));
    }

    #[test]
    fn validate_rendezvous_args_guards_non_loopback_unsigned_unless_insecure() {
        let mut args = valid_args();
        args.listen = "0.0.0.0:8090".to_string();
        args.allow_unsigned = true;
        let err = validate_rendezvous_args(&args).unwrap_err();
        assert!(err.contains("without --insecure"));
        assert!(err.contains("127.0.0.1:<port>"));

        args.insecure = true;
        let addr = validate_rendezvous_args(&args).expect("--insecure allows non-loopback");
        assert_eq!(addr.port(), 8090);
    }

    #[test]
    fn validate_rendezvous_args_rejects_empty_or_directory_port_file() {
        for bad in ["", "   ", "dir/", "dir\\"] {
            let mut args = valid_args();
            args.port_file = Some(PathBuf::from(bad));
            let err = validate_rendezvous_args(&args).unwrap_err();
            assert!(
                err.contains("Invalid --port-file") && err.contains("rendezvous.port"),
                "unexpected error for {bad:?}: {err}"
            );
        }
    }

    #[tokio::test]
    async fn run_rendezvous_returns_failure_before_binding_on_invalid_args() {
        let mut args = valid_args();
        args.port_file = Some(PathBuf::from(""));
        let code = run_rendezvous(args, SecretOpts::default()).await;
        assert_eq!(code, ExitCode::FAILURE);
    }
}
