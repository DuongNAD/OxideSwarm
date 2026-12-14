//! `oxideswarm mapreduce` command implementation and script helpers.

use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use rusty_grid_core::blob::open_regular_file_nofollow;
use rusty_grid_core::fs_safety::is_link_or_reparse;
use rusty_grid_core::mapreduce::{MapFunctionSpec, MapReduceJobSpec, ReduceFunctionSpec};
use rusty_grid_core::protocol::{ClientMessage, ClientResponse, MAX_FRAME_SIZE};

use crate::config::{
    resolve_string, resolve_u64, ConfigFile, SecretSection, CLIENT_MASTER_ENV_VARS,
};
use crate::connect::{connect_master, report_master_failure, DEFAULT_MASTER_ADDR};
use crate::members_cmd::sanitize_terminal_text;
use crate::secret_cmd::{client_secret, peer_insecure, SecretOpts};

use super::{exchange, resolve_relay_url, MapReduceArgs};

pub(super) const MAX_MAPREDUCE_SCRIPT_BYTES: usize = 64 * 1024;
const MAX_MAPREDUCE_INPUT_BYTES: usize = MAX_FRAME_SIZE;
const TRANSPORT_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

fn has_trailing_sep_or_dot(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() {
        return true;
    }
    let is_sep = |b: u8| b == b'/' || (cfg!(windows) && b == b'\\');
    if is_sep(bytes[bytes.len() - 1]) {
        return true;
    }
    if bytes == b"." || bytes == b".." {
        return true;
    }
    if bytes.len() >= 2 && bytes[bytes.len() - 1] == b'.' && is_sep(bytes[bytes.len() - 2]) {
        return true;
    }
    if bytes.len() >= 3
        && bytes[bytes.len() - 1] == b'.'
        && bytes[bytes.len() - 2] == b'.'
        && is_sep(bytes[bytes.len() - 3])
    {
        return true;
    }
    false
}

fn strip_trailing_seps(raw: &str) -> Option<&str> {
    let is_sep = |c: char| c == '/' || (cfg!(windows) && c == '\\');
    if !raw.chars().next_back().is_some_and(is_sep) {
        return None;
    }
    let trimmed = raw.trim_end_matches(is_sep);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn is_missing_or_inline_literal_err(err: &std::io::Error) -> bool {
    if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput) {
        return true;
    }
    #[cfg(windows)]
    {
        // Strings passed directly as inline datasets (e.g. containing `:`, `*`, `\n`, or exceeding
        // MAX_PATH) trigger Win32 path-syntax errors rather than NotFound.
        if matches!(err.raw_os_error(), Some(123 | 161 | 206)) {
            return true;
        }
    }
    false
}

fn is_builtin_mapper(s: &str) -> bool {
    matches!(s, "word_count" | "line_count" | "identity")
}

fn is_builtin_reducer(s: &str) -> bool {
    matches!(s, "sum" | "count" | "max" | "min" | "concat")
}

fn looks_like_script_path(s: &str) -> bool {
    s.contains('/') || s.contains('\\') || s.ends_with(".sh")
}

pub(super) fn read_mapreduce_script(
    kind: &str,
    cmd_flag: &str,
    path_str: &str,
) -> Result<String, String> {
    let path = Path::new(path_str);
    if has_trailing_sep_or_dot(path) {
        return Err(format!(
            "Failed to read {kind} script '{path_str}': refusing path with trailing separator or dot component"
        ));
    }
    let meta = std::fs::symlink_metadata(path)
        .map_err(|e| format!("Failed to read {kind} script '{path_str}': {e}"))?;
    if is_link_or_reparse(&meta) {
        return Err(format!(
            "Failed to read {kind} script '{path_str}': refusing to follow symbolic link or reparse point"
        ));
    }
    if !meta.is_file() {
        return Err(format!(
            "Failed to read {kind} script '{path_str}': path is not a regular file"
        ));
    }
    if meta.len() > MAX_MAPREDUCE_SCRIPT_BYTES as u64 {
        return Err(format!(
            "Failed to read {kind} script '{path_str}': script size ({} bytes) exceeds maximum inline MapReduce script size ({} bytes); use {cmd_flag} or stage the script onto workers",
            meta.len(),
            MAX_MAPREDUCE_SCRIPT_BYTES
        ));
    }
    let (file, opened_meta) = open_regular_file_nofollow(path)
        .map_err(|e| format!("Failed to read {kind} script '{path_str}': {e}"))?;
    if opened_meta.len() > MAX_MAPREDUCE_SCRIPT_BYTES as u64 {
        return Err(format!(
            "Failed to read {kind} script '{path_str}': script size ({} bytes) exceeds maximum inline MapReduce script size ({} bytes); use {cmd_flag} or stage the script onto workers",
            opened_meta.len(),
            MAX_MAPREDUCE_SCRIPT_BYTES
        ));
    }
    let mut buf = Vec::with_capacity((opened_meta.len() as usize).min(MAX_MAPREDUCE_SCRIPT_BYTES));
    file.take(MAX_MAPREDUCE_SCRIPT_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Failed to read {kind} script '{path_str}': {e}"))?;
    if buf.len() > MAX_MAPREDUCE_SCRIPT_BYTES {
        return Err(format!(
            "Failed to read {kind} script '{path_str}': script size ({} bytes) exceeds maximum inline MapReduce script size ({} bytes); use {cmd_flag} or stage the script onto workers",
            buf.len(),
            MAX_MAPREDUCE_SCRIPT_BYTES
        ));
    }
    String::from_utf8(buf)
        .map_err(|e| format!("Failed to read {kind} script '{path_str}': invalid UTF-8: {e}"))
}

fn load_mapreduce_inputs_with_limit(
    inputs: &[String],
    chunks_per_file: usize,
    max_total_bytes: usize,
) -> Result<Vec<String>, String> {
    if inputs.is_empty() {
        return Err("--input requires at least one input dataset or file".to_string());
    }
    if chunks_per_file == 0 {
        return Err("--chunks must be at least 1".to_string());
    }
    let mut chunks = Vec::new();
    let mut total_bytes: usize = 0;

    for inp in inputs {
        if let Some(stripped) = strip_trailing_seps(inp) {
            if let Ok(meta) = std::fs::symlink_metadata(Path::new(stripped)) {
                if is_link_or_reparse(&meta) {
                    return Err(format!(
                        "Failed to read input file '{inp}': refusing to follow symbolic link or reparse point"
                    ));
                }
                return Err(format!(
                    "Failed to read input file '{inp}': path has a trailing separator and is not a regular file"
                ));
            }
        }
        let p = Path::new(inp);
        match std::fs::symlink_metadata(p) {
            Ok(meta) => {
                if is_link_or_reparse(&meta) {
                    return Err(format!(
                        "Failed to read input file '{}': refusing to follow symbolic link or reparse point",
                        p.display()
                    ));
                }
                if !meta.is_file() {
                    return Err(format!(
                        "Failed to read input file '{}': path is not a regular file",
                        p.display()
                    ));
                }
                let remaining = max_total_bytes.saturating_sub(total_bytes);
                if meta.len() > remaining as u64 {
                    return Err(format!(
                        "Failed to read input file '{}': input size ({} bytes) exceeds remaining MapReduce input limit ({} bytes max)",
                        p.display(),
                        meta.len(),
                        max_total_bytes
                    ));
                }
                let (file, opened_meta) = open_regular_file_nofollow(p)
                    .map_err(|e| format!("Failed to read input file '{}': {e}", p.display()))?;
                if opened_meta.len() > remaining as u64 {
                    return Err(format!(
                        "Failed to read input file '{}': input size ({} bytes) exceeds remaining MapReduce input limit ({} bytes max)",
                        p.display(),
                        opened_meta.len(),
                        max_total_bytes
                    ));
                }
                let mut buf = Vec::with_capacity((opened_meta.len() as usize).min(remaining));
                file.take(remaining as u64 + 1)
                    .read_to_end(&mut buf)
                    .map_err(|e| format!("Failed to read input file '{}': {e}", p.display()))?;
                if buf.len() > remaining {
                    return Err(format!(
                        "Failed to read input file '{}': input exceeded MapReduce input limit ({} bytes max)",
                        p.display(),
                        max_total_bytes
                    ));
                }
                let content = String::from_utf8(buf).map_err(|e| {
                    format!(
                        "Failed to read input file '{}': invalid UTF-8: {e}",
                        p.display()
                    )
                })?;
                total_bytes = total_bytes.saturating_add(content.len());
                let lines: Vec<&str> = content.lines().collect();
                if lines.is_empty() {
                    chunks.push(String::new());
                } else {
                    let chunk_size = lines.len().div_ceil(chunks_per_file);
                    for chunk_slice in lines.chunks(chunk_size.max(1)) {
                        chunks.push(chunk_slice.join("\n"));
                    }
                }
            }
            Err(e) if is_missing_or_inline_literal_err(&e) => {
                let next_total = total_bytes.saturating_add(inp.len());
                if next_total > max_total_bytes {
                    return Err(format!(
                        "Inline MapReduce input exceeds maximum input limit ({max_total_bytes} bytes)"
                    ));
                }
                total_bytes = next_total;
                chunks.push(inp.clone());
            }
            Err(e) => {
                return Err(format!("Failed to read input file '{}': {e}", p.display()));
            }
        }
    }

    Ok(chunks)
}

fn format_mapreduce_failure_lines(
    result: &rusty_grid_core::mapreduce::MapReduceResult,
) -> Vec<String> {
    let mut lines = vec![
        "=== MapReduce Job FAILED ===".to_string(),
        format!("Job ID:           {}", result.job_id),
        format!(
            "Status:           {}",
            sanitize_terminal_text(&result.status)
        ),
        format!(
            "Map Tasks:        {}/{}",
            result.map_tasks_completed, result.map_tasks_total
        ),
        format!(
            "Reduce Tasks:     {}/{}",
            result.reduce_tasks_completed, result.reduce_tasks_total
        ),
    ];
    if let Some(error) = &result.error {
        lines.push(format!(
            "Error:            {}",
            sanitize_terminal_text(error)
        ));
    }
    lines
}

fn format_mapreduce_success_lines(
    result: &rusty_grid_core::mapreduce::MapReduceResult,
) -> Vec<String> {
    let mut lines = vec![
        "=== MapReduce Job Completed ===".to_string(),
        format!("Job ID:           {}", result.job_id),
        format!(
            "Status:           {}",
            sanitize_terminal_text(&result.status)
        ),
        format!(
            "Map Tasks:        {}/{}",
            result.map_tasks_completed, result.map_tasks_total
        ),
        format!(
            "Reduce Tasks:     {}/{}",
            result.reduce_tasks_completed, result.reduce_tasks_total
        ),
        format!("Execution Time:   {}ms", result.execution_time_ms),
        format!(
            "\nAggregated Results ({} unique keys):",
            result.output.len()
        ),
    ];
    for (key, val) in &result.output {
        lines.push(format!(
            "  {}: {}",
            sanitize_terminal_text(key),
            sanitize_terminal_text(&val.to_string())
        ));
    }
    lines
}

pub(super) fn split_command_line(cmd: &str) -> Result<(String, Vec<String>), String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut token_started = false;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\\' if !in_single => {
                let should_escape = if in_double {
                    matches!(chars.peek(), Some('"' | '\\'))
                } else {
                    chars.peek().is_some_and(|next| {
                        *next == '"' || *next == '\'' || *next == '\\' || next.is_whitespace()
                    })
                };
                if should_escape {
                    if let Some(escaped_ch) = chars.next() {
                        current.push(escaped_ch);
                    }
                } else {
                    current.push('\\');
                }
                token_started = true;
            }
            '\'' if !in_double => {
                in_single = !in_single;
                token_started = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                token_started = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if token_started {
                    tokens.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            c => {
                current.push(c);
                token_started = true;
            }
        }
    }
    if in_single || in_double {
        return Err("unclosed quote in command string".to_string());
    }
    if token_started {
        tokens.push(current);
    }
    let mut iter = tokens.into_iter();
    let program = iter
        .next()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| "command cannot be empty".to_string())?;
    Ok((program, iter.collect()))
}

pub(super) async fn run_mapreduce(
    args: MapReduceArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let relay_url = match resolve_relay_url(
        args.relay_url.clone(),
        config_file.as_ref().and_then(|c| c.submit_relay_url()),
        crate::connect::client_p2p_minimal_requested(),
    ) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    crate::connect::with_client_relay_url(
        relay_url,
        run_mapreduce_inner(args, config_file, secret_opts),
    )
    .await
}

async fn run_mapreduce_inner(
    args: MapReduceArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    if args.chunks == 0 {
        eprintln!("--chunks must be at least 1");
        return ExitCode::FAILURE;
    }
    if args.timeout_secs == Some(0) {
        eprintln!("--timeout-secs must be at least 1");
        return ExitCode::FAILURE;
    }

    // Validate local inputs, scripts, and command strings before opening any network connection.
    let chunks =
        match load_mapreduce_inputs_with_limit(&args.input, args.chunks, MAX_MAPREDUCE_INPUT_BYTES)
        {
            Ok(chunks) => chunks,
            Err(msg) => {
                eprintln!("{msg}");
                return ExitCode::FAILURE;
            }
        };

    let mapper_spec = if let Some(ref cmd) = args.map_cmd {
        match split_command_line(cmd) {
            Ok((program, cmd_args)) => MapFunctionSpec::Command {
                program,
                args: cmd_args,
            },
            Err(e) => {
                eprintln!("Invalid --map-cmd '{cmd}': {e}");
                return ExitCode::FAILURE;
            }
        }
    } else if is_builtin_mapper(&args.mapper) {
        MapFunctionSpec::Builtin {
            operator: args.mapper,
        }
    } else if looks_like_script_path(&args.mapper) {
        match read_mapreduce_script("mapper", "--map-cmd", &args.mapper) {
            Ok(script) => MapFunctionSpec::ShellScript { script },
            Err(msg) => {
                eprintln!("{msg}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        MapFunctionSpec::Builtin {
            operator: args.mapper,
        }
    };

    let reducer_spec = if let Some(ref cmd) = args.reduce_cmd {
        match split_command_line(cmd) {
            Ok((program, cmd_args)) => ReduceFunctionSpec::Command {
                program,
                args: cmd_args,
            },
            Err(e) => {
                eprintln!("Invalid --reduce-cmd '{cmd}': {e}");
                return ExitCode::FAILURE;
            }
        }
    } else if is_builtin_reducer(&args.reducer) {
        ReduceFunctionSpec::Builtin {
            operator: args.reducer,
        }
    } else if looks_like_script_path(&args.reducer) {
        match read_mapreduce_script("reducer", "--reduce-cmd", &args.reducer) {
            Ok(script) => ReduceFunctionSpec::ShellScript { script },
            Err(msg) => {
                eprintln!("{msg}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        ReduceFunctionSpec::Builtin {
            operator: args.reducer,
        }
    };

    let submit_cfg = config_file.as_ref().and_then(|c| c.submit.clone());
    let master_addr = resolve_string(
        args.master,
        CLIENT_MASTER_ENV_VARS,
        submit_cfg.as_ref().and_then(|s| s.target_master()),
        DEFAULT_MASTER_ADDR,
    );
    let secret = match client_secret(
        &secret_opts,
        config_file.as_ref(),
        SecretSection::Submit,
        &master_addr,
        peer_insecure(args.insecure, submit_cfg.as_ref().and_then(|s| s.insecure)),
    ) {
        Ok(secret) => secret,
        Err(code) => return code,
    };

    let mut transport = match connect_master(&master_addr, secret.as_ref()).await {
        Ok(t) => t,
        Err(e) => {
            return report_master_failure(
                &master_addr,
                secret.is_some(),
                "Failed to connect to Master",
                &e,
            )
        }
    };

    let timeout_secs = resolve_u64(
        args.timeout_secs,
        &[],
        submit_cfg.as_ref().and_then(|s| s.timeout_secs),
        60,
    )
    .max(1);
    let job = MapReduceJobSpec::new(
        "cli_mapreduce_job",
        chunks,
        mapper_spec,
        reducer_spec,
        args.chunks,
        1,
        timeout_secs,
    );

    let msg = ClientMessage::SubmitMapReduce { job };
    let code = match exchange(
        &mut transport,
        &master_addr,
        secret.is_some(),
        &msg,
        "Failed to dispatch MapReduce job to Master",
    )
    .await
    {
        Err(code) => code,
        Ok(ClientResponse::MapReduceCompleted { result }) => {
            // The master answers a job that failed (a mapper exited non-zero, output was cut off,
            // a reducer failed) with a result whose status is not "Completed": report it as a failure.
            let succeeded = result.status == "Completed";
            if args.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&result).unwrap_or_else(|_| "{}".to_string())
                );
            } else if !succeeded {
                for line in format_mapreduce_failure_lines(&result) {
                    eprintln!("{line}");
                }
            } else {
                for line in format_mapreduce_success_lines(&result) {
                    println!("{line}");
                }
            }
            if succeeded {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Ok(ClientResponse::Error { message }) => {
            if args.json {
                println!("{}", serde_json::json!({ "error": message }));
            } else {
                eprintln!(
                    "MapReduce execution error: {}",
                    sanitize_terminal_text(&message)
                );
            }
            ExitCode::FAILURE
        }
        Ok(other) => {
            let msg = format!("Unexpected Master response: {other:?}");
            if args.json {
                println!("{}", serde_json::json!({ "error": msg }));
            } else {
                eprintln!("{}", sanitize_terminal_text(&msg));
            }
            ExitCode::FAILURE
        }
    };
    let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, transport.close()).await;
    code
}

#[cfg(test)]
mod e5_mapreduce_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn base_args(master: String) -> MapReduceArgs {
        MapReduceArgs {
            master: Some(master),
            relay_url: None,
            input: vec!["hello world".to_string()],
            mapper: "word_count".to_string(),
            map_cmd: None,
            reducer: "sum".to_string(),
            reduce_cmd: None,
            chunks: 1,
            timeout_secs: Some(30),
            insecure: false,
            json: false,
        }
    }

    #[test]
    fn read_mapreduce_script_rejects_non_regular_and_link_or_reparse() {
        let dir = tempfile::tempdir().unwrap();
        let sub_dir = dir.path().join("not_a_file.sh");
        std::fs::create_dir(&sub_dir).unwrap();
        let err =
            read_mapreduce_script("mapper", "--map-cmd", sub_dir.to_str().unwrap()).unwrap_err();
        assert!(
            err.contains("regular file"),
            "expected explicit regular-file refusal for directory, got: {err}"
        );

        #[cfg(unix)]
        {
            let real = dir.path().join("real.sh");
            std::fs::write(&real, "cat\n").unwrap();
            let link = dir.path().join("link.sh");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let err =
                read_mapreduce_script("mapper", "--map-cmd", link.to_str().unwrap()).unwrap_err();
            assert!(
                err.contains("symbolic link") || err.contains("reparse"),
                "expected symlink refusal, got: {err}"
            );
        }

        #[cfg(windows)]
        {
            let target = dir.path().join("target_dir");
            std::fs::create_dir(&target).unwrap();
            let junction = dir.path().join("junction.sh");
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    junction.to_str().unwrap(),
                    target.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J must succeed on Windows");
            let err = read_mapreduce_script("mapper", "--map-cmd", junction.to_str().unwrap())
                .unwrap_err();
            assert!(
                err.contains("symbolic link") || err.contains("reparse"),
                "expected reparse-point refusal for NTFS junction, got: {err}"
            );
        }
    }

    #[tokio::test]
    async fn run_mapreduce_rejects_bad_cli_inputs_before_connecting_to_master() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let accepted = Arc::new(AtomicBool::new(false));
        let accepted_srv = Arc::clone(&accepted);
        let srv = tokio::spawn(async move {
            if listener.accept().await.is_ok() {
                accepted_srv.store(true, Ordering::SeqCst);
            }
        });

        let secret_opts = SecretOpts {
            value: None,
            file: None,
        };

        // 1. Unclosed quote in --map-cmd must fail offline without connecting.
        let mut bad_cmd = base_args(addr.clone());
        bad_cmd.map_cmd = Some("'unclosed".to_string());
        assert_eq!(
            run_mapreduce(bad_cmd, None, secret_opts.clone()).await,
            ExitCode::FAILURE
        );
        assert!(
            !accepted.load(Ordering::SeqCst),
            "invalid --map-cmd must fail before connecting to master"
        );

        // 2. --timeout-secs 0 must fail offline without connecting.
        let mut zero_timeout = base_args(addr.clone());
        zero_timeout.timeout_secs = Some(0);
        assert_eq!(
            run_mapreduce(zero_timeout, None, secret_opts.clone()).await,
            ExitCode::FAILURE
        );
        assert!(
            !accepted.load(Ordering::SeqCst),
            "--timeout-secs 0 must fail before connecting to master"
        );

        // 3. Empty --input list must fail offline without connecting.
        let mut empty_input = base_args(addr.clone());
        empty_input.input.clear();
        assert_eq!(
            run_mapreduce(empty_input, None, secret_opts.clone()).await,
            ExitCode::FAILURE
        );
        assert!(
            !accepted.load(Ordering::SeqCst),
            "empty --input must fail before connecting to master"
        );

        // 4. Directory passed as --input must fail offline without connecting.
        let dir = tempfile::tempdir().unwrap();
        let mut dir_input = base_args(addr.clone());
        dir_input.input = vec![dir.path().to_string_lossy().to_string()];
        assert_eq!(
            run_mapreduce(dir_input, None, secret_opts).await,
            ExitCode::FAILURE
        );
        assert!(
            !accepted.load(Ordering::SeqCst),
            "directory --input must fail before connecting to master"
        );

        srv.abort();
    }

    #[test]
    fn load_mapreduce_inputs_enforces_size_limit_link_refusal_and_inline_literals() {
        let dir = tempfile::tempdir().unwrap();
        let small = dir.path().join("small.txt");
        std::fs::write(&small, "a\nb\nc\nd\n").unwrap();

        // Splits regular file across requested chunks
        let chunks =
            load_mapreduce_inputs_with_limit(&[small.to_string_lossy().to_string()], 2, 1024)
                .unwrap();
        assert_eq!(chunks, vec!["a\nb", "c\nd"]);

        // Rejects file exceeding byte limit
        let err = load_mapreduce_inputs_with_limit(&[small.to_string_lossy().to_string()], 2, 4)
            .unwrap_err();
        assert!(err.contains("exceeds"), "got: {err}");

        // Rejects aggregate exceeding byte limit across multiple inputs
        let err = load_mapreduce_inputs_with_limit(
            &[
                small.to_string_lossy().to_string(),
                small.to_string_lossy().to_string(),
            ],
            2,
            10,
        )
        .unwrap_err();
        assert!(err.contains("exceeds"), "got: {err}");

        // Preserves inline literal strings including Windows-invalid path characters
        let inline =
            load_mapreduce_inputs_with_limit(&["key:val\nline2*?".to_string()], 2, 1024).unwrap();
        assert_eq!(inline, vec!["key:val\nline2*?"]);

        #[cfg(windows)]
        {
            let target = dir.path().join("target_input");
            std::fs::create_dir(&target).unwrap();
            let junction = dir.path().join("input_junction");
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    junction.to_str().unwrap(),
                    target.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success());
            let err = load_mapreduce_inputs_with_limit(
                &[junction.to_string_lossy().to_string()],
                1,
                1024,
            )
            .unwrap_err();
            assert!(
                err.contains("symbolic link") || err.contains("reparse"),
                "got: {err}"
            );
        }
    }

    #[test]
    fn format_mapreduce_report_sanitizes_terminal_escapes() {
        let mut output = std::collections::HashMap::new();
        output.insert(
            "bad\x1b[31mkey".to_string(),
            serde_json::Value::String("val\u{009b}2J\u{202e}ok".to_string()),
        );
        let res = rusty_grid_core::mapreduce::MapReduceResult {
            job_id: uuid::Uuid::nil(),
            status: "Completed\x1b[32m".to_string(),
            output,
            map_tasks_total: 1,
            map_tasks_completed: 1,
            reduce_tasks_total: 1,
            reduce_tasks_completed: 1,
            execution_time_ms: 42,
            error: Some("err\x1b]0;pwn\x07boom".to_string()),
        };

        let ok_lines = format_mapreduce_success_lines(&res).join("\n");
        assert!(
            !ok_lines.contains('\x1b'),
            "ESC leaked in success lines: {ok_lines:?}"
        );
        assert!(
            !ok_lines.contains('\u{009b}'),
            "CSI leaked in success lines: {ok_lines:?}"
        );
        assert!(
            !ok_lines.contains('\u{202e}'),
            "BiDi override leaked in success lines: {ok_lines:?}"
        );
        assert!(ok_lines.contains("bad[31mkey"));
        assert!(ok_lines.contains("val"));
        assert!(ok_lines.contains("ok"));

        let fail_lines = format_mapreduce_failure_lines(&res).join("\n");
        assert!(
            !fail_lines.contains('\x1b'),
            "ESC leaked in failure lines: {fail_lines:?}"
        );
        assert!(
            !fail_lines.contains('\x07'),
            "BEL leaked in failure lines: {fail_lines:?}"
        );
        assert!(fail_lines.contains("err]0;pwnboom"));
    }

    #[test]
    fn bug109_load_mapreduce_inputs_refuses_zero_chunks_and_trailing_sep_links() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input.txt");
        std::fs::write(&file, "alpha\nbeta\n").unwrap();

        let err = load_mapreduce_inputs_with_limit(&[file.to_string_lossy().to_string()], 0, 1024)
            .unwrap_err();
        assert!(
            err.contains("at least 1"),
            "zero chunks_per_file must fail cleanly instead of panicking, got: {err}"
        );

        let trailing_script = format!("{}/", file.display());
        let script_err =
            read_mapreduce_script("mapper", "--map-cmd", &trailing_script).unwrap_err();
        assert!(
            script_err.contains("trailing separator"),
            "trailing separator script path must be refused explicitly, got: {script_err}"
        );
        let dot_script = format!("{}/.", dir.path().display());
        assert!(read_mapreduce_script("mapper", "--map-cmd", &dot_script).is_err());

        // Existing file/dir with trailing separator is refused rather than treated as inline text.
        let trailing_input_err =
            load_mapreduce_inputs_with_limit(&[trailing_script], 1, 1024).unwrap_err();
        assert!(
            trailing_input_err.contains("trailing separator"),
            "got: {trailing_input_err}"
        );

        // Non-existent literal string ending in '/' is still preserved as an inline dataset.
        let inline_slash =
            load_mapreduce_inputs_with_limit(&["nonexistent/literal/".to_string()], 1, 1024)
                .unwrap();
        assert_eq!(inline_slash, vec!["nonexistent/literal/"]);

        #[cfg(unix)]
        {
            let real_dir = dir.path().join("real_dir");
            std::fs::create_dir(&real_dir).unwrap();
            let dir_link = dir.path().join("dir_link");
            std::os::unix::fs::symlink(&real_dir, &dir_link).unwrap();
            let link_trailing = format!("{}/", dir_link.display());

            let link_input_err =
                load_mapreduce_inputs_with_limit(std::slice::from_ref(&link_trailing), 1, 1024)
                    .unwrap_err();
            assert!(
                link_input_err.contains("symbolic link"),
                "trailing-sep symlink dir must be refused as symlink, got: {link_input_err}"
            );
            let link_script_err =
                read_mapreduce_script("mapper", "--map-cmd", &link_trailing).unwrap_err();
            assert!(
                link_script_err.contains("trailing separator"),
                "got: {link_script_err}"
            );

            // Named FIFO must fail immediately without blocking via O_NONBLOCK.
            let fifo = dir.path().join("input.fifo");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .expect("invoke mkfifo");
            assert!(status.success(), "mkfifo must succeed");
            assert!(open_regular_file_nofollow(&fifo).is_err());
            let fifo_script_err =
                read_mapreduce_script("mapper", "--map-cmd", fifo.to_str().unwrap()).unwrap_err();
            assert!(
                fifo_script_err.contains("not a regular file"),
                "got: {fifo_script_err}"
            );
            let fifo_input_err =
                load_mapreduce_inputs_with_limit(&[fifo.to_string_lossy().to_string()], 1, 1024)
                    .unwrap_err();
            assert!(
                fifo_input_err.contains("not a regular file"),
                "got: {fifo_input_err}"
            );
        }
    }
}
