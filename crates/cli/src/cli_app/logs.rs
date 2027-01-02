//! Live task output streaming (`oxideswarm logs`) and shared streaming helpers (`AX-3d` / `AX-3e`).

use std::collections::VecDeque;
use std::io::Write;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use rusty_grid_core::cluster_auth::ClusterSecret;
use rusty_grid_core::error::GridError;
use rusty_grid_core::protocol::{ClientMessage, ClientResponse, OutputStream};
use rusty_grid_core::task::{TaskId, TaskStatus};

use crate::config::{resolve_string, ConfigFile, SecretSection, CLIENT_MASTER_ENV_VARS};
use crate::connect::{connect_master, report_master_failure, DEFAULT_MASTER_ADDR};
use crate::secret_cmd::{client_secret, peer_insecure, SecretOpts};

use super::{exchange, resolve_relay_url, LogsArgs};

/// Exit code returned when a streaming command (`submit --follow` or `logs`) is interrupted by `Ctrl+C`.
pub(crate) const CTRL_C_EXIT_CODE: u8 = 130;

/// Defensive memory cap for one `collect_task_output_snapshot` replay (8 MiB, well above the
/// master's default per-task ring buffer while bounding memory against misbehaving servers).
const MAX_SNAPSHOT_ACCUMULATED_BYTES: usize = 8 * 1024 * 1024;

/// Waits until `rx` observes `true`. Ignores `false` updates and pends forever if all senders
/// drop (`Err`), so `biased` `tokio::select!` loops neither livelock/busy-spin nor drop an
/// in-flight `recv_msg` future on a non-cancel wakeup or closed sender.
pub(crate) async fn wait_for_signal_true(rx: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Incremental lossy UTF-8 decoder that buffers trailing incomplete 1..=3 byte sequences across
/// arbitrary chunk boundaries (e.g. `16 KiB` live output frames) so multi-byte characters split
/// across chunks decode cleanly instead of producing spurious replacement characters.
#[derive(Debug, Default)]
pub(crate) struct StreamingUtf8Decoder {
    pending: Vec<u8>,
}

impl StreamingUtf8Decoder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Feeds the next chunk of raw bytes and returns the decoded UTF-8 prefix, retaining any
    /// trailing incomplete UTF-8 codepoint bytes (at most 3 bytes) for the next call.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        if bytes.is_empty() {
            return String::new();
        }
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        let mut offset = 0usize;
        while offset < self.pending.len() {
            match std::str::from_utf8(&self.pending[offset..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    offset = self.pending.len();
                    break;
                }
                Err(err) => {
                    let valid_end = offset + err.valid_up_to();
                    if valid_end > offset {
                        if let Ok(valid) = std::str::from_utf8(&self.pending[offset..valid_end]) {
                            out.push_str(valid);
                        }
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            out.push('\u{FFFD}');
                            offset = valid_end + invalid_len;
                        }
                        None => {
                            // Incomplete trailing UTF-8 sequence (1..=3 bytes): keep until next chunk.
                            offset = valid_end;
                            break;
                        }
                    }
                }
            }
        }
        if offset > 0 {
            self.pending.drain(..offset);
        }
        out
    }

    /// Flushes any remaining incomplete bytes at end-of-stream as lossy UTF-8 (`\u{FFFD}`).
    pub(crate) fn finish(&mut self) -> String {
        if self.pending.is_empty() {
            return String::new();
        }
        let s = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        s
    }
}

/// One buffered chunk received from `SubscribeTaskOutput` (or synthesized from `GetTaskResult`).
#[derive(Debug, Clone)]
pub(crate) struct OutputChunkItem {
    pub stream: OutputStream,
    pub seq: u64,
    pub attempt: u32,
    pub dropped_bytes: u64,
    pub bytes: Vec<u8>,
}

/// Summary of a completed or interrupted live output subscription.
#[derive(Debug, Default, Clone)]
pub(crate) struct LiveStreamOutcome {
    pub received_chunks: bool,
    pub dropped_bytes: u64,
    pub terminal_status: Option<TaskStatus>,
    pub last_seq: u64,
    pub interrupted: bool,
    pub timed_out: bool,
    pub connection_closed: bool,
    pub server_error: Option<String>,
}

/// Emits live or replayed chunks in either raw stdout/stderr mode or NDJSON `--json` mode.
pub(crate) struct LiveChunkEmitter {
    task_id: TaskId,
    json: bool,
    stdout_decoder: StreamingUtf8Decoder,
    stderr_decoder: StreamingUtf8Decoder,
    notified_drop: bool,
    last_attempt: Option<u32>,
    pub received_chunks: bool,
    pub dropped_bytes: u64,
    pub streamed_stdout_bytes: usize,
    pub streamed_stderr_bytes: usize,
}

impl LiveChunkEmitter {
    pub(crate) fn new(task_id: TaskId, json: bool) -> Self {
        Self {
            task_id,
            json,
            stdout_decoder: StreamingUtf8Decoder::new(),
            stderr_decoder: StreamingUtf8Decoder::new(),
            notified_drop: false,
            last_attempt: None,
            received_chunks: false,
            dropped_bytes: 0,
            streamed_stdout_bytes: 0,
            streamed_stderr_bytes: 0,
        }
    }

    pub(crate) fn emit_chunk(
        &mut self,
        stream: OutputStream,
        seq: u64,
        attempt: u32,
        dropped_bytes: u64,
        bytes: &[u8],
    ) {
        self.received_chunks = true;
        self.dropped_bytes = self.dropped_bytes.max(dropped_bytes);
        match stream {
            OutputStream::Stdout => {
                self.streamed_stdout_bytes = self.streamed_stdout_bytes.saturating_add(bytes.len());
            }
            OutputStream::Stderr => {
                self.streamed_stderr_bytes = self.streamed_stderr_bytes.saturating_add(bytes.len());
            }
        }

        if self.json {
            let text = match stream {
                OutputStream::Stdout => self.stdout_decoder.push(bytes),
                OutputStream::Stderr => self.stderr_decoder.push(bytes),
            };
            if !text.is_empty() || dropped_bytes > 0 {
                let line = serde_json::json!({
                    "event": "output",
                    "task_id": self.task_id.to_string(),
                    "stream": stream_label(stream),
                    "seq": seq,
                    "attempt": attempt,
                    "dropped_bytes": dropped_bytes,
                    "text": text,
                });
                let mut out = std::io::stdout().lock();
                let _ = writeln!(out, "{line}");
                let _ = out.flush();
            }
            return;
        }

        if dropped_bytes > 0 && !self.notified_drop {
            self.notified_drop = true;
            eprintln!(
                "[oxideswarm] live output truncated ({dropped_bytes} bytes dropped from buffer)"
            );
        }
        if let Some(prev) = self.last_attempt {
            if attempt > prev {
                eprintln!(
                    "[oxideswarm] task {task_id} retry attempt {attempt} started",
                    task_id = self.task_id
                );
            }
        } else if attempt > 1 {
            eprintln!(
                "[oxideswarm] task {task_id} streaming attempt {attempt}",
                task_id = self.task_id
            );
        }
        self.last_attempt = Some(attempt);

        match stream {
            OutputStream::Stdout => {
                let mut out = std::io::stdout().lock();
                let _ = out.write_all(bytes);
                let _ = out.flush();
            }
            OutputStream::Stderr => {
                let mut err = std::io::stderr().lock();
                let _ = err.write_all(bytes);
                let _ = err.flush();
            }
        }
    }

    /// Flushes any trailing incomplete UTF-8 sequence buffered in `--json` mode.
    pub(crate) fn finish_decoders(&mut self) {
        if !self.json {
            return;
        }
        let tail_out = self.stdout_decoder.finish();
        if !tail_out.is_empty() {
            let line = serde_json::json!({
                "event": "output",
                "task_id": self.task_id.to_string(),
                "stream": "stdout",
                "dropped_bytes": self.dropped_bytes,
                "text": tail_out,
            });
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
        let tail_err = self.stderr_decoder.finish();
        if !tail_err.is_empty() {
            let line = serde_json::json!({
                "event": "output",
                "task_id": self.task_id.to_string(),
                "stream": "stderr",
                "dropped_bytes": self.dropped_bytes,
                "text": tail_err,
            });
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}");
            let _ = out.flush();
        }
    }
}

pub(crate) fn stream_label(stream: OutputStream) -> &'static str {
    match stream {
        OutputStream::Stdout => "stdout",
        OutputStream::Stderr => "stderr",
    }
}

/// Returns the suffix of `chunks` containing at most `max_bytes` total bytes, preserving chunk
/// order and trimming the earliest retained chunk if it straddles the cutoff.
pub(crate) fn slice_tail_bytes(
    chunks: &[OutputChunkItem],
    max_bytes: usize,
) -> Vec<OutputChunkItem> {
    if max_bytes == 0 || chunks.is_empty() {
        return Vec::new();
    }
    let mut remaining = max_bytes;
    let mut kept_rev: Vec<OutputChunkItem> = Vec::new();
    for chunk in chunks.iter().rev() {
        if chunk.bytes.is_empty() {
            continue;
        }
        if chunk.bytes.len() <= remaining {
            remaining -= chunk.bytes.len();
            kept_rev.push(chunk.clone());
            if remaining == 0 {
                break;
            }
        } else {
            let start = chunk.bytes.len() - remaining;
            let mut trimmed = chunk.clone();
            trimmed.bytes = chunk.bytes[start..].to_vec();
            kept_rev.push(trimmed);
            break;
        }
    }
    kept_rev.reverse();
    kept_rev
}

/// Returns the suffix of `chunks` containing the last `max_lines` newline-delimited lines,
/// matching `tail -n <LINES>` semantics when trailing newlines are present.
pub(crate) fn slice_tail_lines(
    chunks: &[OutputChunkItem],
    max_lines: usize,
) -> Vec<OutputChunkItem> {
    if max_lines == 0 || chunks.is_empty() {
        return Vec::new();
    }
    let total_len: usize = chunks.iter().map(|c| c.bytes.len()).sum();
    if total_len == 0 {
        return Vec::new();
    }

    // Flatten a lightweight index of newline positions across chunks.
    let mut newline_positions: Vec<usize> = Vec::new();
    let mut cursor = 0usize;
    let mut last_byte = 0u8;
    for chunk in chunks {
        for (idx, &b) in chunk.bytes.iter().enumerate() {
            if b == b'\n' {
                newline_positions.push(cursor + idx);
            }
            last_byte = b;
        }
        cursor += chunk.bytes.len();
    }

    let trailing_newline = last_byte == b'\n';
    // Number of newlines strictly before the kept suffix:
    // - If input ends with `\n` ("a\nb\nc\n", 3 newlines) and max_lines = 2,
    //   we want to start right after the 1st newline (index 3 - 1 - 2 = 0 -> "b\nc\n").
    // - If input does NOT end with `\n` ("a\nb\nc", 2 newlines) and max_lines = 2,
    //   we want to start right after the 1st newline (index 2 - 2 = 0 -> "b\nc").
    let effective_breaks = if trailing_newline {
        newline_positions.len().saturating_sub(1)
    } else {
        newline_positions.len()
    };
    let start_offset = if effective_breaks < max_lines {
        0
    } else {
        let break_idx = effective_breaks - max_lines;
        newline_positions[break_idx] + 1
    };

    let mut out = Vec::new();
    let mut pos = 0usize;
    for chunk in chunks {
        let end = pos + chunk.bytes.len();
        if end <= start_offset {
            pos = end;
            continue;
        }
        if pos >= start_offset {
            out.push(chunk.clone());
        } else {
            let cut = start_offset - pos;
            let mut trimmed = chunk.clone();
            trimmed.bytes = chunk.bytes[cut..].to_vec();
            out.push(trimmed);
        }
        pos = end;
    }
    out
}

/// Applies `--tail` / `--tail-bytes` selection to a buffered chunk slice.
fn apply_tail_filter(
    chunks: &[OutputChunkItem],
    tail_lines: Option<usize>,
    tail_bytes: Option<usize>,
) -> Vec<OutputChunkItem> {
    if let Some(lines) = tail_lines {
        slice_tail_lines(chunks, lines)
    } else if let Some(bytes) = tail_bytes {
        slice_tail_bytes(chunks, bytes)
    } else {
        chunks.to_vec()
    }
}

/// Streams `SubscribeTaskOutput` on a dedicated connection until `TaskOutputEnd`, connection close,
/// deadline expiration, or `ctrl_c_rx` signal.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn stream_task_output_live(
    master_addr: &str,
    secret: Option<&ClusterSecret>,
    task_id: TaskId,
    after_seq: Option<u64>,
    follow: bool,
    deadline: Option<Instant>,
    mut ctrl_c_rx: tokio::sync::watch::Receiver<bool>,
    emitter: &mut LiveChunkEmitter,
) -> Result<LiveStreamOutcome, GridError> {
    let mut transport = connect_master(master_addr, secret).await?;
    transport
        .send_msg(&ClientMessage::SubscribeTaskOutput {
            task_id,
            after_seq,
            follow,
        })
        .await?;

    let mut outcome = LiveStreamOutcome::default();
    loop {
        if *ctrl_c_rx.borrow() {
            outcome.interrupted = true;
            break;
        }
        if let Some(dl) = deadline {
            if Instant::now() >= dl {
                outcome.timed_out = true;
                break;
            }
        }

        let next_msg = if let Some(dl) = deadline {
            let remaining = dl.saturating_duration_since(Instant::now());
            tokio::select! {
                biased;
                _ = wait_for_signal_true(&mut ctrl_c_rx) => {
                    outcome.interrupted = true;
                    break;
                }
                res = tokio::time::timeout(remaining, transport.recv_msg::<ClientResponse>()) => {
                    match res {
                        Ok(inner) => inner,
                        Err(_) => {
                            outcome.timed_out = true;
                            break;
                        }
                    }
                }
            }
        } else {
            tokio::select! {
                biased;
                _ = wait_for_signal_true(&mut ctrl_c_rx) => {
                    outcome.interrupted = true;
                    break;
                }
                inner = transport.recv_msg::<ClientResponse>() => inner,
            }
        };

        match next_msg {
            Ok(Some(ClientResponse::TaskOutputChunk {
                stream,
                seq,
                attempt,
                dropped_bytes,
                bytes,
                ..
            })) => {
                outcome.received_chunks = true;
                outcome.last_seq = outcome.last_seq.max(seq);
                outcome.dropped_bytes = outcome.dropped_bytes.max(dropped_bytes);
                emitter.emit_chunk(stream, seq, attempt, dropped_bytes, bytes.as_bytes());
            }
            Ok(Some(ClientResponse::TaskOutputEnd {
                dropped_bytes,
                terminal_status,
                ..
            })) => {
                outcome.dropped_bytes = outcome.dropped_bytes.max(dropped_bytes);
                outcome.terminal_status = terminal_status;
                break;
            }
            Ok(Some(ClientResponse::Error { message })) => {
                outcome.server_error = Some(message);
                break;
            }
            Ok(Some(_other)) => {
                outcome.connection_closed = true;
                break;
            }
            Ok(None) => {
                outcome.connection_closed = true;
                break;
            }
            Err(e) => {
                transport.close().await;
                return Err(GridError::from(e));
            }
        }
    }

    transport.close().await;
    Ok(outcome)
}

/// Fetches all currently buffered chunks (`follow: false`) for `task_id`.
pub(crate) async fn collect_task_output_snapshot(
    master_addr: &str,
    secret: Option<&ClusterSecret>,
    task_id: TaskId,
    after_seq: Option<u64>,
) -> Result<(Vec<OutputChunkItem>, LiveStreamOutcome), GridError> {
    let mut transport = connect_master(master_addr, secret).await?;
    transport
        .send_msg(&ClientMessage::SubscribeTaskOutput {
            task_id,
            after_seq,
            follow: false,
        })
        .await?;

    let mut chunks: VecDeque<OutputChunkItem> = VecDeque::new();
    let mut accumulated_bytes: usize = 0;
    let mut outcome = LiveStreamOutcome::default();
    loop {
        match tokio::time::timeout(
            Duration::from_secs(10),
            transport.recv_msg::<ClientResponse>(),
        )
        .await
        {
            Ok(Ok(Some(ClientResponse::TaskOutputChunk {
                stream,
                seq,
                attempt,
                dropped_bytes,
                bytes,
                ..
            }))) => {
                outcome.received_chunks = true;
                outcome.last_seq = outcome.last_seq.max(seq);
                outcome.dropped_bytes = outcome.dropped_bytes.max(dropped_bytes);
                let raw = bytes.as_bytes().to_vec();
                accumulated_bytes = accumulated_bytes.saturating_add(raw.len());
                chunks.push_back(OutputChunkItem {
                    stream,
                    seq,
                    attempt,
                    dropped_bytes,
                    bytes: raw,
                });
                while accumulated_bytes > MAX_SNAPSHOT_ACCUMULATED_BYTES && chunks.len() > 1 {
                    if let Some(evicted) = chunks.pop_front() {
                        accumulated_bytes = accumulated_bytes.saturating_sub(evicted.bytes.len());
                        outcome.dropped_bytes = outcome
                            .dropped_bytes
                            .saturating_add(evicted.bytes.len() as u64);
                    }
                }
            }
            Ok(Ok(Some(ClientResponse::TaskOutputEnd {
                dropped_bytes,
                terminal_status,
                ..
            }))) => {
                outcome.dropped_bytes = outcome.dropped_bytes.max(dropped_bytes);
                outcome.terminal_status = terminal_status;
                break;
            }
            Ok(Ok(Some(ClientResponse::Error { message }))) => {
                outcome.server_error = Some(message);
                break;
            }
            Ok(Ok(Some(_))) | Ok(Ok(None)) => {
                outcome.connection_closed = true;
                break;
            }
            Ok(Err(e)) => {
                transport.close().await;
                return Err(GridError::from(e));
            }
            Err(_) => {
                outcome.timed_out = true;
                break;
            }
        }
    }
    transport.close().await;
    Ok((Vec::from(chunks), outcome))
}

/// Builds a bounded lossy UTF-8 tail excerpt (`max_bytes` and `max_lines`) from buffered live
/// output chunks for MCP `Q55` running-task summaries (`4 KiB` / `80` lines by default).
pub(crate) async fn fetch_live_tail_excerpt(
    master_addr: &str,
    secret: Option<&ClusterSecret>,
    task_id: TaskId,
    max_bytes: usize,
    max_lines: usize,
) -> Option<String> {
    let (chunks, outcome) = collect_task_output_snapshot(master_addr, secret, task_id, None)
        .await
        .ok()?;
    if outcome.server_error.is_some() || chunks.is_empty() {
        return None;
    }
    let line_bounded = slice_tail_lines(&chunks, max_lines);
    let byte_bounded = slice_tail_bytes(&line_bounded, max_bytes);
    let mut decoder = StreamingUtf8Decoder::new();
    let mut combined = String::new();
    for chunk in &byte_bounded {
        combined.push_str(&decoder.push(&chunk.bytes));
    }
    combined.push_str(&decoder.finish());
    Some(combined)
}

pub(super) async fn run_logs(
    args: LogsArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let relay_url = match resolve_relay_url(
        args.relay_url.clone(),
        config_file.as_ref().and_then(|c| c.status_relay_url()),
        crate::connect::client_p2p_minimal_requested(),
    ) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::FAILURE;
        }
    };
    crate::connect::with_client_relay_url(relay_url, run_logs_inner(args, config_file, secret_opts))
        .await
}

async fn run_logs_inner(
    args: LogsArgs,
    config_file: Option<ConfigFile>,
    secret_opts: SecretOpts,
) -> ExitCode {
    let status_cfg = config_file.as_ref().and_then(|c| c.status.clone());
    let master_addr = resolve_string(
        args.master,
        CLIENT_MASTER_ENV_VARS,
        status_cfg.as_ref().and_then(|s| s.target_master()),
        DEFAULT_MASTER_ADDR,
    );
    let secret = match client_secret(
        &secret_opts,
        config_file.as_ref(),
        SecretSection::Status,
        &master_addr,
        peer_insecure(args.insecure, status_cfg.as_ref().and_then(|s| s.insecure)),
    ) {
        Ok(secret) => secret,
        Err(code) => return code,
    };
    let had_secret = secret.is_some();
    let task_id = TaskId(args.task_id);

    // `Ctrl+C` during `oxideswarm logs` detaches locally and exits 130 WITHOUT cancelling the task.
    let (ctrl_c_tx, ctrl_c_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = ctrl_c_tx.send(true);
        }
    });

    let mut emitter = LiveChunkEmitter::new(task_id, args.json);
    let has_tail = args.tail.is_some() || args.tail_bytes.is_some();

    let outcome =
        if has_tail {
            let (snapshot, snap_outcome) =
                match collect_task_output_snapshot(&master_addr, secret.as_ref(), task_id, None)
                    .await
                {
                    Ok(pair) => pair,
                    Err(e) => {
                        return report_master_failure(
                            &master_addr,
                            had_secret,
                            "Failed to subscribe to task output",
                            &e,
                        );
                    }
                };
            if let Some(ref msg) = snap_outcome.server_error {
                if msg.contains("not found") {
                    return report_logs_error(args.json, msg);
                }
                snap_outcome
            } else {
                let selected = apply_tail_filter(&snapshot, args.tail, args.tail_bytes);
                for chunk in &selected {
                    emitter.emit_chunk(
                        chunk.stream,
                        chunk.seq,
                        chunk.attempt,
                        chunk.dropped_bytes,
                        &chunk.bytes,
                    );
                }
                if args.follow
                    && !snap_outcome.connection_closed
                    && snap_outcome.terminal_status.is_none()
                {
                    let after = (snap_outcome.last_seq > 0).then_some(snap_outcome.last_seq);
                    match stream_task_output_live(
                        &master_addr,
                        secret.as_ref(),
                        task_id,
                        after,
                        true,
                        None,
                        ctrl_c_rx.clone(),
                        &mut emitter,
                    )
                    .await
                    {
                        Ok(mut live) => {
                            live.received_chunks |= snap_outcome.received_chunks;
                            live.dropped_bytes = live.dropped_bytes.max(snap_outcome.dropped_bytes);
                            live
                        }
                        Err(e) => {
                            return report_master_failure(
                                &master_addr,
                                had_secret,
                                "Live output stream failed",
                                &e,
                            );
                        }
                    }
                } else {
                    snap_outcome
                }
            }
        } else {
            match stream_task_output_live(
                &master_addr,
                secret.as_ref(),
                task_id,
                None,
                args.follow,
                None,
                ctrl_c_rx.clone(),
                &mut emitter,
            )
            .await
            {
                Ok(outcome) => outcome,
                Err(e) => {
                    return report_master_failure(
                        &master_addr,
                        had_secret,
                        "Failed to subscribe to task output",
                        &e,
                    );
                }
            }
        };

    if outcome.interrupted {
        emitter.finish_decoders();
        return ExitCode::from(CTRL_C_EXIT_CODE);
    }

    if let Some(ref msg) = outcome.server_error {
        if msg.contains("not found") {
            return report_logs_error(args.json, msg);
        }
    }

    // Transparent fallback to `GetTaskResult` when no live chunks were buffered (v11 worker,
    // omitted `"live-output"` extension, live buffering disabled, or aged past 30s grace window).
    let should_fallback = !outcome.received_chunks
        && (outcome.terminal_status.is_some() || outcome.server_error.is_some());

    let mut source = "live";
    let mut final_status = outcome.terminal_status;

    if should_fallback {
        match fetch_result_for_logs_fallback(
            &master_addr,
            secret.as_ref(),
            had_secret,
            task_id,
            args.follow,
            ctrl_c_rx.clone(),
        )
        .await
        {
            FallbackFetch::Completed(result) => {
                source = "result";
                final_status = Some(emit_result_fallback_chunks(
                    &result,
                    args.tail,
                    args.tail_bytes,
                    &mut emitter,
                ));
            }
            FallbackFetch::TerminalNoResult(status) => {
                final_status = Some(status);
            }
            FallbackFetch::NotReady => {}
            FallbackFetch::Interrupted => {
                emitter.finish_decoders();
                return ExitCode::from(CTRL_C_EXIT_CODE);
            }
            FallbackFetch::Failed(code) => return code,
        }
    }

    emitter.finish_decoders();

    if args.follow && final_status.is_none() {
        let message = if outcome.connection_closed {
            "master closed the connection before the task reached a terminal state"
        } else {
            "live output stream ended before the task reached a terminal state"
        };
        return report_logs_error(args.json, message);
    }
    if outcome.connection_closed {
        return report_logs_error(
            args.json,
            "master closed the connection before finishing task output",
        );
    }

    if args.json {
        let end = serde_json::json!({
            "event": "end",
            "task_id": task_id.to_string(),
            "source": source,
            "dropped_bytes": emitter.dropped_bytes,
            "terminal_status": final_status.map(|s| format!("{s:?}")),
        });
        println!("{end}");
    }
    ExitCode::SUCCESS
}

fn emit_result_fallback_chunks(
    result: &rusty_grid_core::task::TaskResult,
    tail_lines: Option<usize>,
    tail_bytes: Option<usize>,
    emitter: &mut LiveChunkEmitter,
) -> TaskStatus {
    let mut synth = Vec::new();
    if !result.stdout.is_empty() {
        synth.push(OutputChunkItem {
            stream: OutputStream::Stdout,
            seq: 1,
            attempt: 1,
            dropped_bytes: 0,
            bytes: result.stdout.as_bytes().to_vec(),
        });
    }
    if !result.stderr.is_empty() {
        synth.push(OutputChunkItem {
            stream: OutputStream::Stderr,
            seq: 2,
            attempt: 1,
            dropped_bytes: 0,
            bytes: result.stderr.as_bytes().to_vec(),
        });
    }
    let selected = apply_tail_filter(&synth, tail_lines, tail_bytes);
    for chunk in &selected {
        emitter.emit_chunk(chunk.stream, chunk.seq, chunk.attempt, 0, &chunk.bytes);
    }
    if result.is_success() {
        TaskStatus::Completed
    } else if result.exit_code == 130 {
        TaskStatus::Cancelled
    } else {
        TaskStatus::Failed
    }
}

#[derive(Debug)]
enum FallbackFetch {
    Completed(Box<rusty_grid_core::task::TaskResult>),
    TerminalNoResult(TaskStatus),
    NotReady,
    Interrupted,
    Failed(ExitCode),
}

async fn fetch_result_for_logs_fallback(
    master_addr: &str,
    secret: Option<&ClusterSecret>,
    had_secret: bool,
    task_id: TaskId,
    follow: bool,
    mut ctrl_c_rx: tokio::sync::watch::Receiver<bool>,
) -> FallbackFetch {
    let mut transport = match connect_master(master_addr, secret).await {
        Ok(t) => t,
        Err(e) => {
            return FallbackFetch::Failed(report_master_failure(
                master_addr,
                had_secret,
                "Failed to connect to Master for result fallback",
                &e,
            ));
        }
    };
    let msg = ClientMessage::GetTaskResult { task_id };
    loop {
        if *ctrl_c_rx.borrow() {
            transport.close().await;
            return FallbackFetch::Interrupted;
        }
        let resp = match exchange(
            &mut transport,
            master_addr,
            had_secret,
            &msg,
            "Failed to fetch task result",
        )
        .await
        {
            Ok(r) => r,
            Err(code) => {
                transport.close().await;
                return FallbackFetch::Failed(code);
            }
        };
        match resp {
            ClientResponse::TaskCompleted { result, .. } => {
                transport.close().await;
                return FallbackFetch::Completed(Box::new(result));
            }
            ClientResponse::TaskStatusInfo { status, .. } => {
                if status.is_terminal() {
                    transport.close().await;
                    return FallbackFetch::TerminalNoResult(status);
                }
                if !follow {
                    transport.close().await;
                    return FallbackFetch::NotReady;
                }
                tokio::select! {
                    biased;
                    _ = wait_for_signal_true(&mut ctrl_c_rx) => {
                        transport.close().await;
                        return FallbackFetch::Interrupted;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
            ClientResponse::Error { message } => {
                transport.close().await;
                eprintln!("Error: {message}");
                return FallbackFetch::Failed(ExitCode::FAILURE);
            }
            other => {
                transport.close().await;
                eprintln!("Unexpected response: {other:?}");
                return FallbackFetch::Failed(ExitCode::FAILURE);
            }
        }
    }
}

fn report_logs_error(json: bool, message: &str) -> ExitCode {
    if json {
        println!("{}", serde_json::json!({ "error": message }));
    } else {
        eprintln!("Error: {message}");
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_grid_core::protocol::{MessageTransport, PROTOCOL_VERSION_MIN_COMPATIBLE};
    use rusty_grid_core::task::Bytes as TaskBytes;
    use tokio::net::{TcpListener, TcpStream};
    use uuid::Uuid;

    async fn accept_hello(transport: &mut MessageTransport<TcpStream>) {
        let hello: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
        assert!(matches!(hello, ClientMessage::Hello));
        transport
            .send_msg(&ClientResponse::Hello {
                min_compatible_version: PROTOCOL_VERSION_MIN_COMPATIBLE,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn stream_task_output_live_handles_closed_ctrl_c_and_false_updates_without_livelock() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task_id = TaskId(Uuid::new_v4());

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            assert!(matches!(req, ClientMessage::SubscribeTaskOutput { .. }));
            // Yield briefly so the client enters the select! loop with a closed/updated receiver.
            tokio::time::sleep(Duration::from_millis(25)).await;
            transport
                .send_msg(&ClientResponse::TaskOutputChunk {
                    task_id,
                    stream: OutputStream::Stdout,
                    seq: 1,
                    attempt: 1,
                    dropped_bytes: 0,
                    bytes: TaskBytes::from_static(b"hello-live\n"),
                })
                .await
                .unwrap();
            transport
                .send_msg(&ClientResponse::TaskOutputEnd {
                    task_id,
                    dropped_bytes: 0,
                    terminal_status: Some(TaskStatus::Completed),
                })
                .await
                .unwrap();
        });

        // Case 1: dropped watch sender must not livelock `stream_task_output_live`.
        let (tx, rx) = tokio::sync::watch::channel(false);
        drop(tx);
        let mut emitter = LiveChunkEmitter::new(task_id, false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            stream_task_output_live(&addr, None, task_id, None, true, None, rx, &mut emitter),
        )
        .await
        .expect("closed ctrl_c_rx must not livelock stream_task_output_live")
        .expect("live stream should succeed");
        server.await.unwrap();
        assert!(!outcome.interrupted);
        assert!(outcome.received_chunks);
        assert_eq!(outcome.last_seq, 1);
        assert_eq!(outcome.terminal_status, Some(TaskStatus::Completed));
        assert_eq!(emitter.streamed_stdout_bytes, b"hello-live\n".len());
    }

    #[tokio::test]
    async fn stream_task_output_live_ignores_false_watch_send_without_dropping_in_flight_frame() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task_id = TaskId(Uuid::new_v4());
        let (tx, rx) = tokio::sync::watch::channel(false);

        let tx_bg = tx.clone();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let _req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            // Send a non-cancel `false` update while the client is awaiting `recv_msg`.
            tokio::time::sleep(Duration::from_millis(15)).await;
            let _ = tx_bg.send(false);
            tokio::time::sleep(Duration::from_millis(15)).await;
            transport
                .send_msg(&ClientResponse::TaskOutputChunk {
                    task_id,
                    stream: OutputStream::Stdout,
                    seq: 1,
                    attempt: 1,
                    dropped_bytes: 0,
                    bytes: TaskBytes::from_static(b"intact-frame\n"),
                })
                .await
                .unwrap();
            transport
                .send_msg(&ClientResponse::TaskOutputEnd {
                    task_id,
                    dropped_bytes: 0,
                    terminal_status: Some(TaskStatus::Completed),
                })
                .await
                .unwrap();
        });

        let mut emitter = LiveChunkEmitter::new(task_id, false);
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            stream_task_output_live(&addr, None, task_id, None, true, None, rx, &mut emitter),
        )
        .await
        .expect("false update must not stall stream")
        .expect("live stream should preserve intact frame");
        drop(tx);
        server.await.unwrap();
        assert!(!outcome.interrupted);
        assert!(outcome.received_chunks);
        assert_eq!(outcome.terminal_status, Some(TaskStatus::Completed));
        assert_eq!(emitter.streamed_stdout_bytes, b"intact-frame\n".len());
    }

    #[tokio::test]
    async fn fetch_result_for_logs_fallback_exits_promptly_on_terminal_cancelled_status() {
        let _env_guard = crate::test_env_lock::lock_read_async().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let task_id = TaskId(Uuid::new_v4());

        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            assert!(matches!(req, ClientMessage::GetTaskResult { .. }));
            transport
                .send_msg(&ClientResponse::TaskStatusInfo {
                    task_id,
                    status: TaskStatus::Cancelled,
                    state_name: "cancelled".to_string(),
                    assigned_worker: None,
                    error: Some("cancelled by user".to_string()),
                })
                .await
                .unwrap();
        });

        let (tx, rx) = tokio::sync::watch::channel(false);
        drop(tx);
        let res = tokio::time::timeout(
            Duration::from_secs(3),
            fetch_result_for_logs_fallback(&addr, None, false, task_id, true, rx),
        )
        .await
        .expect("terminal TaskStatusInfo under follow=true must not hang");
        server.await.unwrap();
        assert!(matches!(
            res,
            FallbackFetch::TerminalNoResult(TaskStatus::Cancelled)
        ));
    }

    #[tokio::test]
    async fn bug181_logs_follow_returns_nonzero_when_master_closes_before_terminal_state() {
        struct IsolatedHomeGuard {
            saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
            _dir: tempfile::TempDir,
        }
        impl IsolatedHomeGuard {
            fn new() -> Self {
                const VARS: &[&str] = &[
                    "OXIDESWARM_HOME",
                    "OXIDESWARM_SECRET",
                    "OXIDESWARM_SECRET_FILE",
                    "OXIDESWARM_CONFIG",
                    "RUSTY_GRID_CONFIG",
                    "RUSTY_GRID_MASTER_KEY",
                    "RUSTY_GRID_AUTH",
                    "RUSTY_GRID_STATE_DIR",
                    "RUSTY_GRID_WIRE_CODEC",
                ];
                let dir = tempfile::tempdir().unwrap();
                let saved: Vec<_> = VARS.iter().map(|&k| (k, std::env::var_os(k))).collect();
                for &k in VARS {
                    std::env::remove_var(k);
                }
                std::env::set_var("OXIDESWARM_HOME", dir.path().join("empty_oxideswarm"));
                crate::connect::set_default_client_v3_auth(None);
                crate::connect::set_default_client_local_v3_fallback(None);
                Self { saved, _dir: dir }
            }
        }
        impl Drop for IsolatedHomeGuard {
            fn drop(&mut self) {
                crate::connect::set_default_client_v3_auth(None);
                crate::connect::set_default_client_local_v3_fallback(None);
                for (k, v) in &self.saved {
                    match v {
                        Some(val) => std::env::set_var(k, val),
                        None => std::env::remove_var(k),
                    }
                }
            }
        }

        let _env_guard = crate::test_env_lock::lock_async().await;
        let _home_guard = IsolatedHomeGuard::new();
        let task_id = TaskId(Uuid::new_v4());

        // Case 1: Master streams one chunk and abruptly closes TCP (EOF, e.g. member revoked).
        let listener1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr1 = listener1.local_addr().unwrap().to_string();
        let srv1 = tokio::spawn(async move {
            let (sock, _) = listener1.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            assert!(matches!(
                req,
                ClientMessage::SubscribeTaskOutput { follow: true, .. }
            ));
            transport
                .send_msg(&ClientResponse::TaskOutputChunk {
                    task_id,
                    stream: OutputStream::Stdout,
                    seq: 1,
                    attempt: 1,
                    dropped_bytes: 0,
                    bytes: TaskBytes::from_static(b"partial-line\n"),
                })
                .await
                .unwrap();
            // Drop socket abruptly without sending TaskOutputEnd.
        });

        let code1 = crate::connect::with_client_v3_auth(None, async {
            run_logs_inner(
                LogsArgs {
                    task_id: task_id.0,
                    master: Some(addr1),
                    relay_url: None,
                    follow: true,
                    tail: None,
                    tail_bytes: None,
                    json: false,
                    insecure: true,
                },
                None,
                SecretOpts::default(),
            )
            .await
        })
        .await;
        srv1.await.unwrap();
        assert_eq!(
            code1,
            ExitCode::FAILURE,
            "logs --follow must exit non-zero on abrupt master close before terminal state"
        );

        // Case 2: Master sends TaskOutputEnd with terminal_status=None (e.g. master shutdown
        // while task is still running).
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap().to_string();
        let srv2 = tokio::spawn(async move {
            let (sock, _) = listener2.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let _req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            transport
                .send_msg(&ClientResponse::TaskOutputEnd {
                    task_id,
                    dropped_bytes: 0,
                    terminal_status: None,
                })
                .await
                .unwrap();
        });

        let code2 = crate::connect::with_client_v3_auth(None, async {
            run_logs_inner(
                LogsArgs {
                    task_id: task_id.0,
                    master: Some(addr2),
                    relay_url: None,
                    follow: true,
                    tail: None,
                    tail_bytes: None,
                    json: false,
                    insecure: true,
                },
                None,
                SecretOpts::default(),
            )
            .await
        })
        .await;
        srv2.await.unwrap();
        assert_eq!(
            code2,
            ExitCode::FAILURE,
            "logs --follow must exit non-zero when TaskOutputEnd arrives without terminal_status"
        );

        // Case 3: Master streams a chunk and sends TaskOutputEnd with terminal_status=Some(Completed) -> exit 0.
        let listener3 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr3 = listener3.local_addr().unwrap().to_string();
        let srv3 = tokio::spawn(async move {
            let (sock, _) = listener3.accept().await.unwrap();
            let mut transport = MessageTransport::new(sock);
            accept_hello(&mut transport).await;
            let _req: ClientMessage = transport.recv_msg().await.unwrap().unwrap();
            transport
                .send_msg(&ClientResponse::TaskOutputChunk {
                    task_id,
                    stream: OutputStream::Stdout,
                    seq: 1,
                    attempt: 1,
                    dropped_bytes: 0,
                    bytes: TaskBytes::from_static(b"done-line\n"),
                })
                .await
                .unwrap();
            transport
                .send_msg(&ClientResponse::TaskOutputEnd {
                    task_id,
                    dropped_bytes: 0,
                    terminal_status: Some(TaskStatus::Completed),
                })
                .await
                .unwrap();
        });

        let code3 = crate::connect::with_client_v3_auth(None, async {
            run_logs_inner(
                LogsArgs {
                    task_id: task_id.0,
                    master: Some(addr3),
                    relay_url: None,
                    follow: true,
                    tail: None,
                    tail_bytes: None,
                    json: false,
                    insecure: true,
                },
                None,
                SecretOpts::default(),
            )
            .await
        })
        .await;
        srv3.await.unwrap();
        assert_eq!(
            code3,
            ExitCode::SUCCESS,
            "logs --follow must still exit 0 when task reaches a terminal state"
        );
    }
}
