//! Loopback-only (`127.0.0.1:0`) newline-delimited JSON-RPC TCP server for
//! VeldMap's opt-in Dev Remote Control bridge.
//!
//! Security and concurrency invariants:
//! - Binds strictly to `127.0.0.1:0` and resets every accepted [`TcpStream`]
//!   back to blocking mode (`set_nonblocking(false)`) so Winsock/macOS sockets
//!   honor timeouts instead of returning immediate `WouldBlock`.
//! - Enforces a `64 KiB` line cap and a `2 s` overall read deadline in `100 ms`
//!   slices checking `shutdown_flag` (preventing Slowloris stalls and ensuring
//!   clean `< 100 ms` app shutdown).
//! - Rejects HTTP/unauthenticated traffic via constant-time 256-bit bearer
//!   token verification.
//! - Wakes the UI strictly via `ctx.request_repaint_of(ViewportId::ROOT)`
//!   without holding any bridge mutex.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use veldmap_core::sync::Wakeup;
use veldmap_storage::{
    from_json_str, generate_ephemeral_token, read_json_limited, to_json_string,
    write_json_durable_private,
};

use super::protocol::{
    DiscoveryRecord, MAX_DISCOVERY_FILE_BYTES, MAX_REQUEST_LINE_BYTES, PROTOCOL_VERSION,
    RemoteCommand, RemoteRequest, RemoteResponse, ct_eq_bytes,
};

const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const IO_SLICE_TIMEOUT: Duration = Duration::from_millis(100);
const REQUEST_READ_DEADLINE: Duration = Duration::from_secs(2);
const COMMAND_REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const STALE_PROBE_TIMEOUT: Duration = Duration::from_millis(50);

/// Single authenticated remote command waiting for UI-thread execution.
pub(super) struct QueuedCommand {
    pub(super) command: RemoteCommand,
    pub(super) reply_tx: SyncSender<RemoteResponse>,
    pub(super) cancelled: Arc<AtomicBool>,
}

/// Running loopback TCP listener thread and discovery-file owner.
pub(super) struct DevRemoteServer {
    #[cfg(test)]
    port: u16,
    endpoint_label: String,
    token: String,
    discovery_path: PathBuf,
    shutdown_flag: Arc<AtomicBool>,
    has_queued: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl DevRemoteServer {
    /// Bind `127.0.0.1:0`, write the private `dev-remote.json` discovery file,
    /// and spawn the background listener thread.
    pub(super) fn start(
        discovery_path: PathBuf,
        wakeup_root: Wakeup,
    ) -> Result<(Self, Receiver<QueuedCommand>), String> {
        // Warn if another live VeldMap instance currently owns the same
        // discovery path (stale crashed files get overwritten silently).
        if let Ok(existing) =
            read_json_limited::<DiscoveryRecord>(&discovery_path, MAX_DISCOVERY_FILE_BYTES)
        {
            let existing_addr = SocketAddr::from(([127, 0, 0, 1], existing.port));
            if TcpStream::connect_timeout(&existing_addr, STALE_PROBE_TIMEOUT).is_ok() {
                tracing::warn!(
                    path = %discovery_path.display(),
                    existing_pid = existing.pid,
                    existing_port = existing.port,
                    "Overwriting dev-remote discovery file owned by another live VeldMap instance; pass --dev-remote=<unique_path> to isolate concurrent sessions"
                );
            }
        }

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .map_err(|err| format!("failed to bind dev-remote loopback listener: {err}"))?;
        let port = listener
            .local_addr()
            .map_err(|err| format!("failed to query dev-remote local port: {err}"))?
            .port();
        listener
            .set_nonblocking(true)
            .map_err(|err| format!("failed to configure nonblocking listener: {err}"))?;

        let token = generate_ephemeral_token();
        let pid = std::process::id();
        let record = DiscoveryRecord {
            protocol_version: PROTOCOL_VERSION,
            pid,
            port,
            token: token.clone(),
        };
        write_json_durable_private(&discovery_path, &record).map_err(|err| {
            format!(
                "failed to write private dev-remote discovery file '{}': {err}",
                discovery_path.display()
            )
        })?;

        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<QueuedCommand>(1);
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let has_queued = Arc::new(AtomicBool::new(false));

        let thread_shutdown = Arc::clone(&shutdown_flag);
        let thread_has_queued = Arc::clone(&has_queued);
        let thread_token = token.clone();
        let thread = thread::Builder::new()
            .name("veldmap-dev-remote".to_owned())
            .spawn(move || {
                run_server_loop(
                    listener,
                    thread_token,
                    cmd_tx,
                    wakeup_root,
                    thread_shutdown,
                    thread_has_queued,
                );
            })
            .map_err(|err| {
                remove_owned_discovery_file(&discovery_path, pid, &token);
                format!("failed to spawn dev-remote server thread: {err}")
            })?;

        let endpoint_label = format!("127.0.0.1:{port}");
        tracing::info!(
            endpoint = %endpoint_label,
            discovery = %discovery_path.display(),
            "Dev remote control bridge listening"
        );

        Ok((
            Self {
                #[cfg(test)]
                port,
                endpoint_label,
                token,
                discovery_path,
                shutdown_flag,
                has_queued,
                thread: Some(thread),
            },
            cmd_rx,
        ))
    }

    /// Loopback port bound by this session.
    #[cfg(test)]
    pub(super) const fn port(&self) -> u16 {
        self.port
    }

    /// Human-readable `127.0.0.1:<port>` endpoint string for status bar and logs.
    pub(super) fn endpoint_label(&self) -> &str {
        &self.endpoint_label
    }

    /// Shared atomic flag set when a command has been queued for the UI thread.
    pub(super) fn has_queued_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.has_queued)
    }

    /// Step 1 of shutdown: signal the TCP server thread to stop accepting and
    /// abort any waiting I/O within `<= 100 ms`.
    pub(super) fn signal_shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::Release);
    }

    /// Step 2 of shutdown (called strictly *after* the UI executor has failed
    /// and dropped `active` + `cmd_rx`): join the TCP thread and remove our
    /// discovery file if it still belongs to this session.
    pub(super) fn join_and_cleanup(&mut self) {
        self.shutdown_flag.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        remove_owned_discovery_file(&self.discovery_path, std::process::id(), &self.token);
    }
}

impl Drop for DevRemoteServer {
    fn drop(&mut self) {
        self.join_and_cleanup();
    }
}

fn remove_owned_discovery_file(path: &Path, expected_pid: u32, expected_token: &str) {
    let Ok(record) = read_json_limited::<DiscoveryRecord>(path, MAX_DISCOVERY_FILE_BYTES) else {
        return;
    };
    if record.pid == expected_pid && ct_eq_bytes(record.token.as_bytes(), expected_token.as_bytes())
    {
        let _ = fs::remove_file(path);
    }
}

fn run_server_loop(
    listener: TcpListener,
    expected_token: String,
    cmd_tx: SyncSender<QueuedCommand>,
    wakeup_root: Wakeup,
    shutdown_flag: Arc<AtomicBool>,
    has_queued: Arc<AtomicBool>,
) {
    while !shutdown_flag.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                handle_client(
                    stream,
                    &expected_token,
                    &cmd_tx,
                    &wakeup_root,
                    &shutdown_flag,
                    &has_queued,
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL_INTERVAL);
            }
            Err(err) => {
                if !shutdown_flag.load(Ordering::Acquire) {
                    tracing::warn!(error = %err, "dev-remote accept error");
                    thread::sleep(ACCEPT_POLL_INTERVAL);
                }
            }
        }
    }
}

enum LineReadOutcome {
    Line(String),
    Eof,
    ShuttingDown,
    Error(String),
}

/// Read a single bounded UTF-8 newline-delimited request line in `100 ms`
/// timeout slices with an overall deadline so Slowloris peers cannot wedge the
/// accept loop or delay shutdown.
///
/// Permits up to `max_bytes` payload bytes plus an optional `\n` or `\r\n`
/// line terminator so a valid `max_bytes`-byte JSON payload terminated by
/// `\r\n` is accepted while any payload `> max_bytes` is rejected.
fn read_bounded_line(
    stream: &TcpStream,
    max_bytes: usize,
    deadline: Instant,
    shutdown_flag: &AtomicBool,
) -> LineReadOutcome {
    let mut reader = BufReader::new(stream);
    let mut buf = Vec::with_capacity(256);
    // Allow up to `max_bytes` payload bytes + `\r\n` (2 bytes) + 1 sentinel byte.
    let wire_cap = max_bytes.saturating_add(3);

    loop {
        if shutdown_flag.load(Ordering::Acquire) {
            return LineReadOutcome::ShuttingDown;
        }
        if Instant::now() >= deadline {
            return LineReadOutcome::Error("request read timed out".to_owned());
        }
        let remaining_cap = wire_cap.saturating_sub(buf.len());
        if remaining_cap == 0 {
            return LineReadOutcome::Error(format!("request exceeds {max_bytes}-byte line limit"));
        }

        let mut limited = reader.by_ref().take(remaining_cap as u64);
        match limited.read_until(b'\n', &mut buf) {
            Ok(0) => {
                if buf.is_empty() {
                    return LineReadOutcome::Eof;
                }
                break;
            }
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    break;
                }
                if buf.len() > max_bytes + 1 || (buf.len() > max_bytes && !buf.ends_with(b"\r")) {
                    return LineReadOutcome::Error(format!(
                        "request exceeds {max_bytes}-byte line limit"
                    ));
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                continue;
            }
            Err(err) => {
                return LineReadOutcome::Error(format!("socket read failed: {err}"));
            }
        }
    }

    // Strip at most one trailing `\n` and one preceding `\r`, then enforce `max_bytes`.
    if buf.ends_with(b"\n") {
        buf.pop();
        if buf.ends_with(b"\r") {
            buf.pop();
        }
    }
    if buf.len() > max_bytes {
        return LineReadOutcome::Error(format!("request exceeds {max_bytes}-byte line limit"));
    }

    match String::from_utf8(buf) {
        Ok(line) => LineReadOutcome::Line(line),
        Err(_) => LineReadOutcome::Error("request is not valid UTF-8".to_owned()),
    }
}

fn write_response_line(stream: &mut TcpStream, response: &RemoteResponse) {
    let Ok(mut wire) = to_json_string(response) else {
        return;
    };
    wire.push('\n');
    let _ = stream.write_all(wire.as_bytes());
    let _ = stream.flush();
}

fn handle_client(
    mut stream: TcpStream,
    expected_token: &str,
    cmd_tx: &SyncSender<QueuedCommand>,
    wakeup_root: &Wakeup,
    shutdown_flag: &AtomicBool,
    has_queued: &AtomicBool,
) {
    // Winsock and macOS inherit `nonblocking = true` from the listener; reset
    // immediately so `set_read_timeout` / `set_write_timeout` are respected.
    if stream.set_nonblocking(false).is_err() {
        return;
    }
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(IO_SLICE_TIMEOUT));
    let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));

    let line = match read_bounded_line(
        &stream,
        MAX_REQUEST_LINE_BYTES,
        Instant::now() + REQUEST_READ_DEADLINE,
        shutdown_flag,
    ) {
        LineReadOutcome::Line(s) => s,
        LineReadOutcome::Eof => return,
        LineReadOutcome::ShuttingDown => {
            let _ = stream.set_write_timeout(Some(IO_SLICE_TIMEOUT));
            write_response_line(
                &mut stream,
                &RemoteResponse::err("VeldMap is shutting down"),
            );
            return;
        }
        LineReadOutcome::Error(msg) => {
            write_response_line(&mut stream, &RemoteResponse::err(msg));
            return;
        }
    };

    let req: RemoteRequest = match from_json_str(&line) {
        Ok(req) => req,
        Err(err) => {
            write_response_line(
                &mut stream,
                &RemoteResponse::err(format!("invalid JSON request: {err}")),
            );
            return;
        }
    };

    if !ct_eq_bytes(req.token.as_bytes(), expected_token.as_bytes()) {
        write_response_line(
            &mut stream,
            &RemoteResponse::err("unauthorized: invalid session token"),
        );
        return;
    }

    let (reply_tx, reply_rx) = mpsc::sync_channel::<RemoteResponse>(1);
    let cancelled = Arc::new(AtomicBool::new(false));
    let queued = QueuedCommand {
        command: req.command,
        reply_tx,
        cancelled: Arc::clone(&cancelled),
    };

    match cmd_tx.try_send(queued) {
        Ok(()) => {
            has_queued.store(true, Ordering::Release);
            // Wake the root viewport without holding any bridge mutex.
            (wakeup_root)();
        }
        Err(TrySendError::Full(_)) => {
            write_response_line(
                &mut stream,
                &RemoteResponse::err("busy: another remote command is already in flight"),
            );
            return;
        }
        Err(TrySendError::Disconnected(_)) => {
            let _ = stream.set_write_timeout(Some(IO_SLICE_TIMEOUT));
            write_response_line(
                &mut stream,
                &RemoteResponse::err("VeldMap is shutting down"),
            );
            return;
        }
    }

    let reply_deadline = Instant::now() + COMMAND_REPLY_TIMEOUT;
    let response = loop {
        if shutdown_flag.load(Ordering::Acquire) {
            cancelled.store(true, Ordering::Release);
            let _ = stream.set_write_timeout(Some(IO_SLICE_TIMEOUT));
            break RemoteResponse::err("VeldMap is shutting down");
        }
        let now = Instant::now();
        if now >= reply_deadline {
            cancelled.store(true, Ordering::Release);
            break RemoteResponse::err("timed out waiting for VeldMap UI thread response");
        }
        let slice = IO_SLICE_TIMEOUT.min(reply_deadline.saturating_duration_since(now));
        match reply_rx.recv_timeout(slice) {
            Ok(resp) => break resp,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                cancelled.store(true, Ordering::Release);
                break RemoteResponse::err("VeldMap closed before completing the command");
            }
        }
    };

    write_response_line(&mut stream, &response);
}
