use serde_json::{Value, json};
use std::env;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod activity_options;
mod activity_payload;
mod background;
mod config;
mod control;
mod discord_socket;
mod games;

use discord_socket::SocketPaths;

use activity_options::{ActivityField, ActivityTimer};
use activity_payload::{build_activity_payload, build_set_activity};

const DEFAULT_DURATION_SECONDS: u64 = 60;

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;

const MAX_FRAME_SIZE: u32 = 1024 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const FALLBACK_READY_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

const MAX_RECONNECT_ATTEMPTS: u32 = 10;
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static SESSION_NONCE: AtomicU64 = AtomicU64::new(1);

enum ReaderEvent {
    Frame(Value),
    Closed,
    Error(io::Error),
}

fn send_frame(stream: &mut UnixStream, opcode: u32, payload: &[u8]) -> io::Result<()> {
    let length = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Frame too large"))?;

    if length > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC frame exceeds 1 MiB",
        ));
    }

    stream.write_all(&opcode.to_le_bytes())?;
    stream.write_all(&length.to_le_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

fn send_json(stream: &mut UnixStream, value: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(value).map_err(io::Error::other)?;
    send_frame(stream, FRAME, &payload)
}

fn send_json_shared(writer: &Arc<Mutex<UnixStream>>, value: &Value) -> io::Result<()> {
    let mut stream = writer
        .lock()
        .map_err(|_| io::Error::other("IPC writer mutex poisoned"))?;

    send_json(&mut stream, value)
}

fn read_frame(stream: &mut UnixStream) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header)?;

    let opcode = u32::from_le_bytes(header[0..4].try_into().unwrap());

    let length = u32::from_le_bytes(header[4..8].try_into().unwrap());

    if length > MAX_FRAME_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Discord IPC frame exceeds 1 MiB",
        ));
    }

    let mut payload = vec![0u8; length as usize];
    stream.read_exact(&mut payload)?;

    Ok((opcode, payload))
}

fn decode_rpc_frame(payload: &[u8]) -> io::Result<Value> {
    serde_json::from_slice(payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[derive(Debug)]
struct RpcRejection(Option<i64>);

impl std::fmt::Display for RpcRejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(code) => write!(formatter, "Discord RPC error: code {code}"),
            None => formatter.write_str("Discord RPC error: request rejected"),
        }
    }
}

impl std::error::Error for RpcRejection {}

fn rpc_rejection(value: &Value) -> io::Error {
    // Discord may echo activity fields or credentials in an error payload.
    io::Error::other(RpcRejection(value["data"]["code"].as_i64()))
}

fn is_disconnect_error(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
    )
}

fn is_retryable_error(kind: io::ErrorKind) -> bool {
    matches!(
        kind,
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::TimedOut
            | io::ErrorKind::WouldBlock
    )
}

fn retry_delay(retry_index: u32) -> Duration {
    let exponent = retry_index.min(5);
    let multiplier = 1u32 << exponent;

    INITIAL_RETRY_DELAY
        .saturating_mul(multiplier)
        .min(MAX_RETRY_DELAY)
}

fn wait_retry_delay(delay: Duration) -> bool {
    let deadline = Instant::now() + delay;

    loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            return false;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());

        if remaining.is_zero() {
            return true;
        }

        thread::sleep(remaining.min(POLL_INTERVAL));
    }
}

fn reader_loop(
    mut reader: UnixStream,
    writer: Arc<Mutex<UnixStream>>,
    tx: mpsc::Sender<ReaderEvent>,
) {
    loop {
        let (opcode, payload) = match read_frame(&mut reader) {
            Ok(frame) => frame,
            Err(error) => {
                let _ = tx.send(ReaderEvent::Error(error));
                break;
            }
        };

        match opcode {
            FRAME => {
                let value = match decode_rpc_frame(&payload) {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = tx.send(ReaderEvent::Error(error));
                        break;
                    }
                };

                // An ERROR with a nonce is the response to a specific command.
                let has_nonce = value["nonce"]
                    .as_str()
                    .is_some_and(|nonce| !nonce.is_empty());
                if value["evt"] == "ERROR" && !has_nonce {
                    let _ = tx.send(ReaderEvent::Error(rpc_rejection(&value)));
                    break;
                }

                if tx.send(ReaderEvent::Frame(value)).is_err() {
                    break;
                }
            }

            PING => {
                let result = writer
                    .lock()
                    .map_err(|_| io::Error::other("IPC writer mutex poisoned"))
                    .and_then(|mut stream| send_frame(&mut stream, PONG, &payload));

                if let Err(error) = result {
                    let _ = tx.send(ReaderEvent::Error(error));
                    break;
                }
            }

            CLOSE => {
                let _ = tx.send(ReaderEvent::Closed);
                break;
            }

            PONG => {}

            _ => {}
        }
    }
}

fn wait_for_nonce(
    rx: &mpsc::Receiver<ReaderEvent>,
    nonce: &str,
    timeout: Duration,
    interruptible: bool,
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;
    let timeout_message = format!("RPC acknowledgement timed out: {nonce}");

    loop {
        match recv_rpc_event(rx, deadline, interruptible, &timeout_message)? {
            ReaderEvent::Frame(value) => {
                if value["nonce"].as_str() == Some(nonce) && Instant::now() < deadline {
                    if value["evt"] == "ERROR" {
                        return Err(rpc_rejection(&value));
                    }
                    println!("[RPC] ACK: {nonce}");
                    return Ok(());
                }
            }

            ReaderEvent::Closed => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "Discord closed IPC before acknowledgement",
                ));
            }

            ReaderEvent::Error(error) => return Err(error),
        }
    }
}

fn recv_rpc_event(
    rx: &mpsc::Receiver<ReaderEvent>,
    deadline: Instant,
    interruptible: bool,
    timeout_message: &str,
) -> io::Result<ReaderEvent> {
    loop {
        if interruptible && INTERRUPTED.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Discord RPC wait interrupted by shutdown",
            ));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                timeout_message.to_owned(),
            ));
        }
        let wait = if interruptible {
            remaining.min(POLL_INTERVAL)
        } else {
            remaining
        };
        match rx.recv_timeout(wait) {
            Ok(event) => return Ok(event),
            Err(mpsc::RecvTimeoutError::Timeout) => {}

            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "IPC reader stopped",
                ));
            }
        }
    }
}

fn wait_until(
    rx: &mpsc::Receiver<ReaderEvent>,
    deadline: Option<Instant>,
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    loop {
        if cancelled() {
            return Ok(());
        }

        let timeout = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(());
                }
                remaining.min(POLL_INTERVAL)
            }
            None => POLL_INTERVAL,
        };

        match rx.recv_timeout(timeout) {
            Ok(ReaderEvent::Frame(_)) => {}

            Ok(ReaderEvent::Closed) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "Discord closed IPC during active session",
                ));
            }

            Ok(ReaderEvent::Error(error)) => return Err(error),

            Err(mpsc::RecvTimeoutError::Timeout) => {}

            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "IPC reader stopped",
                ));
            }
        }
    }
}
fn send_activity_and_wait(
    writer: &Arc<Mutex<UnixStream>>,
    rx: &mpsc::Receiver<ReaderEvent>,
    nonce: &str,
    activity: Option<Value>,
    deadline: Option<Instant>,
    interruptible: bool,
) -> io::Result<()> {
    let message = build_set_activity(std::process::id(), nonce, activity);
    send_json_shared(writer, &message)?;
    wait_for_nonce(rx, nonce, rpc_wait_budget(deadline), interruptible)
}

fn clear_activity(
    writer: &Arc<Mutex<UnixStream>>,
    rx: &mpsc::Receiver<ReaderEvent>,
    nonce: &str,
) -> io::Result<()> {
    // A terminating foreground session must never reconnect and publish again.
    send_activity_and_wait(writer, rx, nonce, None, None, false)
        .map_err(|error| io::Error::other(format!("Could not confirm activity clear: {error}")))?;
    println!("[RPC] Activity cleared");
    Ok(())
}

fn run_session(
    writer: &Arc<Mutex<UnixStream>>,
    rx: &mpsc::Receiver<ReaderEvent>,
    deadline: Option<Instant>,
    start: u64,
    activity_config: &ActivityConfig,
    update: Option<(Instant, &ActivityConfig)>,
    acknowledged: &mut bool,
) -> io::Result<()> {
    let interrupted = || INTERRUPTED.load(Ordering::SeqCst);
    if interrupted() || session_expired(deadline) {
        return Ok(());
    }

    let session_id = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
    let nonce_prefix = format!("drc-{}-{start}-{session_id}", std::process::id());
    let (active, pending_update) = match update {
        Some((at, config)) if at <= Instant::now() => (config, None),
        _ => (activity_config, update),
    };

    let publication = send_activity_and_wait(
        writer,
        rx,
        &nonce_prefix,
        Some(build_activity_payload(start, active)),
        deadline,
        true,
    );
    if let Err(error) = publication {
        if error.kind() == io::ErrorKind::Interrupted && interrupted() {
            return clear_activity(writer, rx, &format!("{nonce_prefix}-clear"));
        }
        // Discord may have applied the request before its ACK timed out.
        if error.kind() == io::ErrorKind::TimedOut
            && session_expired(deadline)
            && let Err(clear_error) = clear_activity(writer, rx, &format!("{nonce_prefix}-clear"))
        {
            eprintln!("[RPC] {clear_error}");
        }
        return Err(error);
    }
    *acknowledged = true;
    println!("[RPC] Activity acknowledged");
    println!("[RPC] Clear target PID: {}", std::process::id());
    if let Some(end) = deadline {
        println!(
            "[RPC] Active for {:.1} seconds",
            end.saturating_duration_since(Instant::now()).as_secs_f64()
        );
    } else {
        println!("[RPC] Active until interrupted");
    }

    if let Some((at, config)) = pending_update
        && deadline.is_none_or(|end| at < end)
    {
        wait_until(rx, Some(at), interrupted)?;
        if !interrupted() && deadline.is_none_or(|end| Instant::now() < end) {
            let nonce = format!("{nonce_prefix}-update");
            let result = send_activity_and_wait(
                writer,
                rx,
                &nonce,
                Some(build_activity_payload(start, config)),
                None,
                true,
            );
            match result {
                Ok(()) => println!("[RPC] Activity update acknowledged"),
                Err(error) if error.kind() == io::ErrorKind::Interrupted && interrupted() => {}
                Err(error) => return Err(error),
            }
        }
    }

    wait_until(rx, deadline, interrupted)?;

    if interrupted() {
        println!("[RPC] Interrupt received; clearing activity");
    }

    let clear_nonce = format!("{nonce_prefix}-clear");
    clear_activity(writer, rx, &clear_nonce)
}

fn close_connection(writer: &Arc<Mutex<UnixStream>>) -> io::Result<()> {
    let close_result = match writer.lock() {
        Ok(mut stream) => send_frame(&mut stream, CLOSE, b"{}"),
        Err(poisoned) => send_frame(&mut poisoned.into_inner(), CLOSE, b"{}"),
    };

    let shutdown_result = match writer.lock() {
        Ok(stream) => stream.shutdown(Shutdown::Both),
        Err(poisoned) => poisoned.into_inner().shutdown(Shutdown::Both),
    };

    close_result.and(shutdown_result)
}

struct DiscordConnection {
    writer: Arc<Mutex<UnixStream>>,
    rx: mpsc::Receiver<ReaderEvent>,
    reader: JoinHandle<()>,
}

impl DiscordConnection {
    fn open(path: &Path, app_id: &str, deadline: Instant) -> io::Result<Self> {
        let mut stream = UnixStream::connect(path)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "IPC discovery timed out",
            ));
        }
        stream.set_write_timeout(Some(remaining))?;
        let handshake = json!({"v": 1, "client_id": app_id});
        send_frame(
            &mut stream,
            HANDSHAKE,
            &serde_json::to_vec(&handshake).map_err(io::Error::other)?,
        )?;

        let reader = stream.try_clone()?;
        let writer = Arc::new(Mutex::new(stream));
        let (tx, rx) = mpsc::channel();
        let reader_writer = Arc::clone(&writer);
        let reader = thread::spawn(move || reader_loop(reader, reader_writer, tx));
        let connection = Self { writer, rx, reader };

        let ready = wait_for_ready(&connection.rx, Some(deadline)).and_then(|()| {
            connection
                .writer
                .lock()
                .map_err(|_| io::Error::other("IPC writer mutex poisoned"))?
                .set_write_timeout(Some(RPC_TIMEOUT))
        });
        if let Err(error) = ready {
            let _ = connection.close();
            return Err(error);
        }
        Ok(connection)
    }

    fn close(self) -> io::Result<()> {
        let cleanup = close_connection(&self.writer);
        let reader = self.reader.join();
        if let Err(error) = cleanup
            && !is_disconnect_error(error.kind())
        {
            return Err(io::Error::other(format!("IPC cleanup failed: {error}")));
        }
        if reader.is_err() {
            return Err(io::Error::other("IPC reader thread panicked"));
        }
        Ok(())
    }
}

fn find_discord_connection(
    paths: &SocketPaths,
    app_id: &str,
    deadline: Option<Instant>,
    diagnose: bool,
) -> io::Result<DiscordConnection> {
    let candidates = paths.candidates();
    let attempt_timeout = if candidates.len() > 1 {
        FALLBACK_READY_TIMEOUT
    } else {
        RPC_TIMEOUT
    };
    let deadline = Instant::now() + rpc_wait_budget(deadline);
    let mut last_error = None;
    for path in candidates {
        if INTERRUPTED.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "IPC discovery interrupted",
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "IPC discovery timed out",
            ));
        }
        match DiscordConnection::open(path, app_id, deadline.min(now + attempt_timeout)) {
            Ok(connection) => {
                println!("[IPC] Connected: {}", path.display());
                println!("[RPC] READY");
                return Ok(connection);
            }
            Err(error) => {
                let rejected = error
                    .get_ref()
                    .is_some_and(|source| source.is::<RpcRejection>());
                let error = io::Error::new(error.kind(), format!("{}: {error}", path.display()));
                if diagnose {
                    eprintln!("[IPC] {error}");
                }
                if paths.explicit || rejected || error.kind() == io::ErrorKind::Interrupted {
                    return Err(error);
                }
                last_error = Some(error);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "No Discord IPC socket found under {}",
                paths.runtime.display()
            ),
        )
    }))
}

fn with_discord_connection<T>(
    app_id: &str,
    deadline: Option<Instant>,
    session: impl FnOnce(&Arc<Mutex<UnixStream>>, &mpsc::Receiver<ReaderEvent>) -> io::Result<T>,
) -> io::Result<T> {
    let paths = SocketPaths::from_environment()?;
    let connection = find_discord_connection(&paths, app_id, deadline, false)?;
    println!("[RPC] Application ID: {app_id}");

    let result = session(&connection.writer, &connection.rx);
    let cleanup = connection.close();
    let result = result?;
    cleanup?;
    println!("[RPC] Disconnected");
    Ok(result)
}

fn doctor(args: &[String]) -> io::Result<()> {
    let app_id = match args {
        [] => None,
        [app_id] => {
            validate_application_id(app_id)?;
            Some(app_id.as_str())
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Usage: discord-rpc-cli doctor [APPLICATION_ID]",
            ));
        }
    };
    println!("discord-rpc-cli {}", env!("CARGO_PKG_VERSION"));
    let paths = SocketPaths::from_environment()?;
    println!("Runtime directory: {}", paths.runtime.display());
    let mut found_socket = false;
    for path in paths.candidates() {
        match path.metadata() {
            Ok(metadata) if metadata.file_type().is_socket() => {
                found_socket = true;
                println!("Socket: {}", path.display());
            }
            Ok(_) => eprintln!("{}: not a Unix socket", path.display()),
            Err(error) => eprintln!("{}: {error}", path.display()),
        }
    }

    if let Some(app_id) = app_id {
        let connection = find_discord_connection(&paths, app_id, None, true)?;
        connection.close()?;
        println!("Discord IPC handshake succeeded");
        return Ok(());
    }
    if !found_socket {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No Discord IPC socket found",
        ));
    }
    println!("Pass an Application ID to check the Discord IPC handshake.");
    Ok(())
}

fn wait_for_ready(rx: &mpsc::Receiver<ReaderEvent>, deadline: Option<Instant>) -> io::Result<()> {
    let deadline = Instant::now() + rpc_wait_budget(deadline);
    match recv_rpc_event(rx, deadline, true, "Timed out waiting for Discord READY")? {
        ReaderEvent::Frame(frame) if frame["evt"] == "READY" => Ok(()),
        ReaderEvent::Frame(frame) if frame["evt"] == "ERROR" => Err(rpc_rejection(&frame)),
        ReaderEvent::Frame(_) => Err(io::Error::other(
            "Expected READY, received an unexpected IPC frame",
        )),
        ReaderEvent::Error(error) => Err(error),
        ReaderEvent::Closed => Err(io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "Discord closed IPC before READY",
        )),
    }
}

fn rpc_wait_budget(deadline: Option<Instant>) -> Duration {
    deadline.map_or(RPC_TIMEOUT, |end| {
        end.saturating_duration_since(Instant::now())
            .min(RPC_TIMEOUT)
    })
}

fn session_expired(deadline: Option<Instant>) -> bool {
    deadline.is_some_and(|end| end <= Instant::now())
}

fn finish_expired_session(acknowledged: bool) -> io::Result<()> {
    if !acknowledged {
        return Err(io::Error::other(
            "Requested activity duration elapsed before Discord acknowledged publication",
        ));
    }
    println!("[RPC] Requested activity duration elapsed");
    Ok(())
}

fn runtime_deadline(start: Instant, seconds: u64) -> io::Result<Instant> {
    start
        .checked_add(Duration::from_secs(seconds))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Requested duration exceeds supported range",
            )
        })
}

fn run(options: &CliOptions) -> io::Result<()> {
    let started_at = Instant::now();
    let SessionSchedule { deadline, update } = options.session_schedule(started_at)?;

    let activity_start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();

    let mut retries = 0u32;
    let mut acknowledged = false;

    loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            println!("[RPC] Interrupted; stopping supervisor");
            return Ok(());
        }

        if session_expired(deadline) {
            return finish_expired_session(acknowledged);
        }

        match with_discord_connection(&options.app_id, deadline, |writer, rx| {
            run_session(
                writer,
                rx,
                deadline,
                activity_start,
                &options.activity,
                update,
                &mut acknowledged,
            )
        }) {
            Ok(()) if !INTERRUPTED.load(Ordering::SeqCst) && session_expired(deadline) => {
                return finish_expired_session(acknowledged);
            }
            Ok(()) => return Ok(()),

            Err(error)
                if error.kind() == io::ErrorKind::Interrupted
                    && INTERRUPTED.load(Ordering::SeqCst) =>
            {
                return Ok(());
            }

            Err(error) if is_retryable_error(error.kind()) && session_expired(deadline) => {
                if INTERRUPTED.load(Ordering::SeqCst) {
                    return Ok(());
                }
                return finish_expired_session(acknowledged);
            }

            Err(error)
                if is_retryable_error(error.kind())
                    && (options.persistent || retries < MAX_RECONNECT_ATTEMPTS) =>
            {
                let delay = retry_delay(retries);
                let delay = deadline.map_or(delay, |end| {
                    delay.min(end.saturating_duration_since(Instant::now()))
                });
                retries = retries.saturating_add(1);

                eprintln!("[RPC] Connection lost: {error}");
                eprintln!(
                    "[RPC] Reconnect attempt {retries} in {:.2} seconds",
                    delay.as_secs_f64()
                );

                if !wait_retry_delay(delay) {
                    println!("[RPC] Interrupted while disconnected; stopping reconnect attempts");
                    return Ok(());
                }
            }

            Err(error) => {
                if is_retryable_error(error.kind()) {
                    eprintln!(
                        "[RPC] Reconnect limit reached after {MAX_RECONNECT_ATTEMPTS} retries: {error}"
                    );
                }
                return Err(error);
            }
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ActivityTimestamps {
    start: Option<u64>,
    end: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityButton {
    label: String,
    url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ActivityParty {
    id: Option<String>,
    size: Option<[i32; 2]>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ActivitySecrets {
    join: Option<String>,
    spectate: Option<String>,
    #[serde(rename = "match")]
    match_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ActivityConfig {
    instance: Option<bool>,
    secrets: ActivitySecrets,
    party: ActivityParty,
    timestamps: ActivityTimestamps,
    timer: Option<ActivityTimer>,
    buttons: Option<Vec<ActivityButton>>,
    details: Option<String>,
    state: Option<String>,
    large_image: Option<String>,
    large_text: Option<String>,
    small_image: Option<String>,
    small_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CliOptions {
    app_id: String,
    duration_seconds: u64,
    persistent: bool,
    activity: ActivityConfig,
    update: Option<ActivityUpdate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivityUpdate {
    after_seconds: u64,
    activity: ActivityConfig,
}

struct SessionSchedule<'a> {
    deadline: Option<Instant>,
    update: Option<(Instant, &'a ActivityConfig)>,
}

impl CliOptions {
    fn session_schedule(&self, started_at: Instant) -> io::Result<SessionSchedule<'_>> {
        let deadline = (!self.persistent)
            .then(|| runtime_deadline(started_at, self.duration_seconds))
            .transpose()?;
        let update = self
            .update
            .as_ref()
            .map(|update| {
                runtime_deadline(started_at, update.after_seconds).map(|at| (at, &update.activity))
            })
            .transpose()?;
        Ok(SessionSchedule { deadline, update })
    }
}

fn validate_activity_field(name: &str, value: &str, min: usize, max: usize) -> io::Result<()> {
    if value.trim().is_empty()
        || !(min..=max).contains(&value.chars().count())
        || value.chars().any(char::is_control)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid value for {name} (expected {min} to {max} characters)"),
        ));
    }
    Ok(())
}

impl ActivityConfig {
    fn buttons(&self) -> &[ActivityButton] {
        self.buttons.as_deref().unwrap_or_default()
    }

    fn overlay(self, higher: Self) -> Self {
        Self {
            details: higher.details.or(self.details),
            state: higher.state.or(self.state),
            large_image: higher.large_image.or(self.large_image),
            large_text: higher.large_text.or(self.large_text),
            small_image: higher.small_image.or(self.small_image),
            small_text: higher.small_text.or(self.small_text),
            instance: higher.instance.or(self.instance),
            buttons: higher.buttons.or(self.buttons),
            timer: higher.timer.or(self.timer),
            timestamps: ActivityTimestamps {
                start: higher.timestamps.start.or(self.timestamps.start),
                end: higher.timestamps.end.or(self.timestamps.end),
            },
            party: ActivityParty {
                id: higher.party.id.or(self.party.id),
                size: higher.party.size.or(self.party.size),
            },
            secrets: ActivitySecrets {
                join: higher.secrets.join.or(self.secrets.join),
                spectate: higher.secrets.spectate.or(self.secrets.spectate),
                match_id: higher.secrets.match_id.or(self.secrets.match_id),
            },
        }
    }

    fn validate(&self) -> io::Result<()> {
        for (name, value, min, max) in [
            ("--details", &self.details, 1, 128),
            ("--state", &self.state, 1, 128),
            ("--large-image", &self.large_image, 1, 256),
            ("--large-text", &self.large_text, 1, 128),
            ("--small-image", &self.small_image, 1, 256),
            ("--small-text", &self.small_text, 1, 128),
            ("--party-id", &self.party.id, 2, 128),
        ] {
            if let Some(value) = value {
                validate_activity_field(name, value, min, max)?;
            }
        }

        let ActivityTimestamps { start, end } = self.timestamps;
        if self.timer.is_some() && (start.is_some() || end.is_some()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A timer mode cannot be combined with explicit start or end timestamps",
            ));
        }
        if start == Some(0) || end == Some(0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--start and --end must be positive Unix timestamps",
            ));
        }
        if let (Some(start), Some(end)) = (start, end)
            && end <= start
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--end must be greater than --start",
            ));
        }

        if let Some([current, maximum]) = self.party.size
            && (current <= 0 || current > maximum)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--party-size requires positive values with CURRENT <= MAX",
            ));
        }

        if self.buttons().len() > 2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "At most two --button options are allowed",
            ));
        }
        for button in self.buttons() {
            validate_activity_field("--button label", &button.label, 1, 32)?;
            validate_activity_field("--button URL", &button.url, 1, 512)?;
            validate_button_url(&button.url)?;
        }

        for (name, value) in [
            ("--join-secret", &self.secrets.join),
            ("--spectate-secret", &self.secrets.spectate),
            ("--match-secret", &self.secrets.match_id),
        ] {
            if let Some(value) = value
                && (value.trim().is_empty()
                    || value.len() > 128
                    || value.chars().any(char::is_control))
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{name} expects a non-blank value of at most 128 bytes without control characters"
                    ),
                ));
            }
        }
        if self.secrets.join.is_some() && (self.party.id.is_none() || self.party.size.is_none()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--join-secret requires --party-id and --party-size",
            ));
        }
        if self.secrets.match_id.is_some() && self.instance != Some(true) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "--match-secret requires --instance true",
            ));
        }
        Ok(())
    }
}

fn parse_timestamp(option: &str, value: &str) -> io::Result<u64> {
    value
        .parse::<u64>()
        .ok()
        .filter(|&timestamp| timestamp > 0 && value.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{option} expects a positive Unix timestamp in seconds"),
            )
        })
}

fn validate_button_url(address: &str) -> io::Result<()> {
    let valid_authority = address
        .split_once("://")
        .is_some_and(|(_, rest)| !rest.is_empty() && !rest.starts_with(['/', '?', '#']));
    let valid_url = valid_authority
        && !address.contains('\\')
        && !address.chars().any(char::is_whitespace)
        && url::Url::parse(address).is_ok_and(|parsed| {
            matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some()
        });
    if !valid_url {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--button URL must be an absolute HTTP or HTTPS URL",
        ));
    }
    Ok(())
}

fn parse_party_count(value: &str) -> io::Result<i32> {
    value
        .parse::<i32>()
        .ok()
        .filter(|&count| count > 0 && value.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "--party-size expects two positive 32-bit integers",
            )
        })
}

fn parse_cli_args(args: &[String]) -> io::Result<CliOptions> {
    parse_cli_with_activity(args, ActivityConfig::default())
}

fn parse_cli_with_activity(args: &[String], activity: ActivityConfig) -> io::Result<CliOptions> {
    let Some(index) = args
        .iter()
        .skip(1)
        .position(|arg| arg == "--update-after")
        .map(|index| index + 1)
    else {
        return parse_activity_args(args, activity);
    };

    let mut options = parse_activity_args(&args[..index], activity)?;
    let after_seconds = args
        .get(index + 1)
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|&seconds| {
            seconds > 0 && (options.persistent || seconds < options.duration_seconds)
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "--update-after expects a positive delay (smaller than the duration in timed mode)",
            )
        })?;
    let update_args = &args[index + 2..];
    if !update_args.first().is_some_and(|arg| arg.starts_with("--")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--update-after requires activity options after the delay",
        ));
    }

    if update_args.iter().any(|arg| arg == "--forever") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--forever must appear before --update-after",
        ));
    }

    let mut replacement = vec!["discord-rpc-cli".into(), options.app_id.clone()];
    replacement.extend_from_slice(update_args);
    options.update = Some(ActivityUpdate {
        after_seconds,
        activity: parse_activity_args(&replacement, ActivityConfig::default())?.activity,
    });
    Ok(options)
}

fn parse_activity_args(args: &[String], mut activity: ActivityConfig) -> io::Result<CliOptions> {
    let rpc_test = args.get(1).map(String::as_str) == Some("rpc-test");
    let id_index = if rpc_test { 2 } else { 1 };

    let app_id = args
        .get(id_index)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Missing application ID"))?;

    let mut positional = vec![
        args.first()
            .cloned()
            .unwrap_or_else(|| "discord-rpc-cli".into()),
    ];

    if rpc_test {
        positional.push("rpc-test".into());
    }

    positional.push(app_id.clone());

    let mut index = id_index + 1;

    // Clippy-compliant let-chain.
    if let Some(value) = args.get(index)
        && !value.starts_with("--")
    {
        positional.push(value.clone());
        index += 1;
    }

    let (parsed_id, duration_seconds) = parse_args(&positional)?;
    let mut persistent = false;
    let mut seen = std::collections::HashSet::new();

    while index < args.len() {
        let option = args[index].as_str();

        if !option.starts_with("--") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Unexpected argument: {option}"),
            ));
        }

        let first = seen.insert(option);
        if option == "--button" && first {
            activity.buttons = Some(Vec::new());
        }
        if !matches!(option, "--button" | "--unset") && !first {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Duplicate option: {option}"),
            ));
        }

        index += 1;

        if option == "--forever" {
            persistent = true;
            continue;
        }

        let value = args.get(index).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Missing value for {option}"),
            )
        })?;

        if value.starts_with("--") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Missing value for {option}"),
            ));
        }

        match option {
            "--unset" => {
                ActivityField::parse(value)?.clear(&mut activity);
                if value == "buttons" {
                    seen.remove("--button");
                }
                index += 1;
                continue;
            }
            "--timer" => {
                activity.timer = Some(match value.as_str() {
                    "elapsed" => ActivityTimer::Elapsed,
                    "none" => ActivityTimer::None,
                    "countdown" => {
                        let seconds = args
                            .get(index + 1)
                            .and_then(|value| value.parse().ok())
                            .ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    "Countdown expects a positive 32-bit number of seconds",
                                )
                            })?;
                        index += 1;
                        ActivityTimer::Countdown { seconds }
                    }
                    _ => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--timer expects elapsed, countdown SECONDS, or none",
                        ));
                    }
                });
                index += 1;
                continue;
            }
            "--start" | "--end" => {
                let timestamp = Some(parse_timestamp(option, value)?);
                if option == "--start" {
                    activity.timestamps.start = timestamp;
                } else {
                    activity.timestamps.end = timestamp;
                }
                index += 1;
                continue;
            }
            "--instance" => {
                let instance = value.parse::<bool>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--instance expects true or false",
                    )
                })?;
                activity.instance = Some(instance);
                index += 1;
                continue;
            }
            "--join-secret" | "--spectate-secret" | "--match-secret" => {
                let secret = Some(value.clone());
                match option {
                    "--join-secret" => activity.secrets.join = secret,
                    "--spectate-secret" => activity.secrets.spectate = secret,
                    _ => activity.secrets.match_id = secret,
                }
                index += 1;
                continue;
            }
            "--party-id" => {
                activity.party.id = Some(value.trim().to_owned());
                index += 1;
                continue;
            }
            "--party-size" => {
                let maximum = args
                    .get(index + 1)
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--party-size requires CURRENT and MAX",
                        )
                    })?;
                let current = parse_party_count(value)?;
                let maximum = parse_party_count(maximum)?;
                activity.party.size = Some([current, maximum]);
                index += 2;
                continue;
            }
            "--button" => {
                let address = args
                    .get(index + 1)
                    .filter(|address| !address.starts_with("--"))
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "Missing URL for --button")
                    })?;
                activity
                    .buttons
                    .get_or_insert_with(Vec::new)
                    .push(ActivityButton {
                        label: value.trim().to_owned(),
                        url: address.trim().to_owned(),
                    });
                index += 2;
                continue;
            }
            _ => {}
        }

        let target = match option {
            "--details" => &mut activity.details,
            "--state" => &mut activity.state,
            "--large-image" => &mut activity.large_image,
            "--large-text" => &mut activity.large_text,
            "--small-image" => &mut activity.small_image,
            "--small-text" => &mut activity.small_text,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Unknown option: {option}"),
                ));
            }
        };

        *target = Some(value.trim().to_owned());
        index += 1;
    }

    activity.validate()?;

    Ok(CliOptions {
        app_id: parsed_id.to_string(),
        duration_seconds,
        persistent,
        activity,
        update: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InfoCommand {
    Help,
    Version,
}

fn info_command(args: &[String]) -> Option<InfoCommand> {
    if args.len() != 2 {
        return None;
    }

    match args[1].as_str() {
        "-h" | "--help" => Some(InfoCommand::Help),
        "-V" | "--version" => Some(InfoCommand::Version),
        _ => None,
    }
}

fn print_help() {
    println!(
        "discord-rpc-cli {version}

A lightweight Discord Rich Presence client for Linux using Discord IPC.

USAGE:
   discord-rpc-cli <application-id> [seconds] [options]
   discord-rpc-cli rpc-test <application-id> [seconds] [options]
   discord-rpc-cli clear <pid>
   discord-rpc-cli doctor [application-id]
   discord-rpc-cli games search <query> [--json]
   discord-rpc-cli games show <application-id> [--json]
   discord-rpc-cli games run <name-or-id> [seconds|--forever]
   discord-rpc-cli games cycle [--interval seconds] [--repeat] <id> <id> ...
   discord-rpc-cli games cycle [--interval seconds] [--repeat] --file <path>
   discord-rpc-cli background start <profile>
   discord-rpc-cli background stop|status [--json]
   discord-rpc-cli start <profile>
   discord-rpc-cli stop
   discord-rpc-cli restart [profile]
   discord-rpc-cli switch <profile> [--json]
   discord-rpc-cli status [--json]
   discord-rpc-cli control STATUS|STOP|CLEAR|LIST PROFILES
   discord-rpc-cli control START|UPDATE|SWITCH <profile>
   discord-rpc-cli control RESTART [profile]
   discord-rpc-cli --profile [name] [seconds] [options]
   discord-rpc-cli profile list
   discord-rpc-cli profile show <name> [--show-secrets]
   discord-rpc-cli profile edit|delete|migrate <name>
   discord-rpc-cli config migrate
   discord-rpc-cli profile run <name> [seconds] [options]
   discord-rpc-cli profile validate|preview <name> [seconds] [options]
   discord-rpc-cli profile create <name> <application-id>
   discord-rpc-cli profile clone <source> <target>
   discord-rpc-cli profile default [<name>|--clear]

OPTIONS:
   -h, --help           Print this help message
   -V, --version        Print version information
   --details TEXT       Activity details
   --state TEXT         Activity state
   --large-image KEY    Large image asset key
   --large-text TEXT    Large image tooltip
   --small-image KEY    Small image asset key
   --small-text TEXT    Small image tooltip
   --start UNIX        Start timestamp in Unix seconds
   --end UNIX          End timestamp in Unix seconds
   --timer MODE        elapsed, countdown SECONDS, or none
   --unset FIELD       Remove an activity field (repeatable)
   --button LABEL URL  HTTP(S) button, repeatable up to twice
   --party-id ID       Party identifier (2-128 characters)
   --party-size CURRENT MAX
                       Current and maximum party size
   --instance BOOL     Mark the activity as an instance (true or false)
   --join-secret TEXT  Join secret (requires --party-id and --party-size)
   --spectate-secret TEXT
                       Spectate secret
   --match-secret TEXT Match secret (requires --instance true)
   --forever           Keep running until interrupted
   --update-after SECONDS OPTIONS
                       Replace activity after SECONDS with the following options

ARGUMENTS:
   <application-id>     Discord application ID
   [seconds]            Activity duration (default: 60)
   <pid>                PID of the running discord-rpc-cli publishing the activity

EXAMPLES:
   discord-rpc-cli 123456789012345678
   discord-rpc-cli 123456789012345678 300
   discord-rpc-cli 123456789012345678 --details \"Playing Minecraft\"
   discord-rpc-cli 123456789012345678 --details \"Playing\" --state \"Survival\"",
        version = env!("CARGO_PKG_VERSION")
    );
}

fn describe_runtime_error(error: &io::Error) -> String {
    let details = error.to_string();

    match error.kind() {
        io::ErrorKind::NotFound => {
            format!("Discord IPC socket was not found. Start Discord and try again. {details}")
        }
        io::ErrorKind::PermissionDenied => {
            format!("Permission denied while accessing Discord IPC: {details}")
        }
        io::ErrorKind::ConnectionRefused => {
            format!("Discord IPC refused the connection: {details}. Restart Discord and try again.")
        }
        io::ErrorKind::TimedOut => format!(
            "Timed out while waiting for Discord IPC. Check whether Discord is responsive. {details}"
        ),
        io::ErrorKind::InvalidInput => details,
        io::ErrorKind::InvalidData => {
            format!("Discord sent an invalid IPC frame: {details}")
        }
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::NotConnected
        | io::ErrorKind::UnexpectedEof => {
            format!("Discord IPC connection was interrupted: {details}")
        }
        _ if details.contains("Discord RPC error:") => {
            format!("Discord rejected the RPC request: {details}")
        }
        _ if details.contains("Expected READY") => {
            format!("Discord IPC handshake failed: {details}")
        }
        _ => details,
    }
}

fn validate_application_id(app_id: &str) -> io::Result<()> {
    if app_id.is_empty() || !app_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Application ID must contain only digits",
        ));
    }
    Ok(())
}

fn parse_args(args: &[String]) -> io::Result<(&str, u64)> {
    let rpc_test = args.get(1).map(String::as_str) == Some("rpc-test");

    let id_index = if rpc_test { 2 } else { 1 };

    if args.len() < id_index + 1 || args.len() > id_index + 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Usage: discord-rpc-cli <application-id> [seconds] | rpc-test <application-id> [seconds]",
        ));
    }

    let app_id = args[id_index].as_str();

    validate_application_id(app_id)?;

    let seconds = if args.len() == id_index + 2 {
        args[id_index + 1]
            .parse::<u64>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid duration"))?
    } else {
        DEFAULT_DURATION_SECONDS
    };

    if seconds == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Duration must be greater than zero",
        ));
    }

    Ok((app_id, seconds))
}

fn request_clear(args: &[String]) -> io::Result<()> {
    let [_, _, pid] = args else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Usage: discord-rpc-cli clear <pid>",
        ));
    };
    let pid = pid
        .parse::<i32>()
        .ok()
        .filter(|&value| value > 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "PID must be a positive process ID",
            )
        })?;

    let executable = std::fs::read_link(format!("/proc/{pid}/exe"))
        .map_err(|error| io::Error::other(format!("Cannot inspect process {pid}: {error}")))?;
    if executable != env::current_exe()? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "PID must belong to a running instance of this discord-rpc-cli executable",
        ));
    }

    let status = std::process::Command::new("kill")
        .args(["-s", "INT", "--", &pid.to_string()])
        .status()?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "Could not request activity clear for PID {pid}"
        )));
    }
    println!("[RPC] Clear requested for PID {pid}");
    Ok(())
}

fn main() {
    let args: Vec<String> = env::args().collect();

    match info_command(&args) {
        Some(InfoCommand::Help) => {
            print_help();
            return;
        }
        Some(InfoCommand::Version) => {
            println!("discord-rpc-cli {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        None => {}
    }

    let command = args.get(1).map(String::as_str);
    let games_run = command == Some("games") && args.get(2).is_some_and(|value| value == "run");
    let background_result = match command {
        Some("doctor") => Some(doctor(&args[2..])),
        Some("games") if !games_run => Some(games::command(&args[2..])),
        Some("background") => Some(background::command(&args[2..])),
        Some("control") => Some(control::command(&args[2..])),
        Some("switch") => Some(control::switch_command(&args[2..])),
        Some("start" | "stop" | "restart" | "status") => Some(background::command(&args[1..])),
        Some("__background_worker") => Some(background::worker(&args[2..])),
        _ => None,
    };
    if let Some(result) = background_result {
        if let Err(error) = result {
            eprintln!("[ERROR] {error}");
            let diagnostic = matches!(command, Some("doctor" | "games" | "status"))
                || (command == Some("background")
                    && args.get(2).is_some_and(|action| action == "status"));
            let exit_code = if diagnostic && error.kind() == io::ErrorKind::InvalidInput {
                2
            } else {
                1
            };
            std::process::exit(exit_code);
        }
        return;
    }

    if args.get(1).is_some_and(|arg| arg == "clear") {
        if let Err(error) = request_clear(&args) {
            eprintln!("[ERROR] {error}");
            std::process::exit(1);
        }
        return;
    }

    let parsed = match command {
        Some("games") => games::run_options(&args[3..]),
        Some("--profile") => config::load_cli_options(&args[2..]),
        Some("config") => match config::config_command(&args[2..]) {
            Ok(()) => return,
            Err(error) => Err(error),
        },
        Some("profile") => match config::profile_command(&args[2..]) {
            Ok(Some(options)) => Ok(options),
            Ok(None) => return,
            Err(error) => Err(error),
        },
        _ => parse_cli_args(&args),
    };
    let options = match parsed {
        Ok(options) => options,
        Err(error) => {
            eprintln!("[ERROR] {error}");
            eprintln!("Run discord-rpc-cli --help for usage.");
            std::process::exit(1);
        }
    };

    if let Err(error) = install_interrupt_handler().and_then(|()| run(&options)) {
        eprintln!("[ERROR] {}", describe_runtime_error(&error));
        std::process::exit(1);
    }
}

fn install_interrupt_handler() -> io::Result<()> {
    ctrlc::set_handler(|| INTERRUPTED.store(true, Ordering::SeqCst))
        .map_err(|error| io::Error::other(format!("Cannot install signal handler: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parses_direct_syntax() {
        let args = arguments(&["drc", "1445160676522856458"]);
        let (id, seconds) = parse_args(&args).unwrap();
        assert_eq!(id, "1445160676522856458");
        assert_eq!(seconds, 60);
    }

    #[test]
    fn parses_direct_custom_duration() {
        let args = arguments(&["drc", "1445160676522856458", "300"]);
        let (id, seconds) = parse_args(&args).unwrap();
        assert_eq!(id, "1445160676522856458");
        assert_eq!(seconds, 300);
    }

    #[test]
    fn parses_rpc_test_syntax() {
        let args = arguments(&["drc", "rpc-test", "1445160676522856458"]);
        let (id, seconds) = parse_args(&args).unwrap();
        assert_eq!(id, "1445160676522856458");
        assert_eq!(seconds, 60);
    }

    #[test]
    fn parses_rpc_test_custom_duration() {
        let args = arguments(&["drc", "rpc-test", "359510373361254400", "300"]);
        let (id, seconds) = parse_args(&args).unwrap();
        assert_eq!(id, "359510373361254400");
        assert_eq!(seconds, 300);
    }

    #[test]
    fn rejects_invalid_application_id() {
        let args = arguments(&["drc", "not-an-id"]);
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn rejects_zero_duration() {
        let args = arguments(&["drc", "1445160676522856458", "0"]);
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn rejects_invalid_duration() {
        let args = arguments(&["drc", "rpc-test", "1445160676522856458", "invalid"]);
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn rejects_extra_arguments() {
        let args = arguments(&["drc", "rpc-test", "1445160676522856458", "60", "extra"]);
        assert!(parse_args(&args).is_err());
    }

    #[test]
    fn ipc_frame_round_trip() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        send_frame(&mut sender, FRAME, b"test").unwrap();

        let (opcode, payload) = read_frame(&mut receiver).unwrap();

        assert_eq!(opcode, FRAME);
        assert_eq!(payload, b"test");
    }

    #[test]
    fn ipc_reader_answers_ping() {
        let (mut peer, worker) = UnixStream::pair().unwrap();
        let reader = worker.try_clone().unwrap();
        let writer = Arc::new(Mutex::new(worker));
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            reader_loop(reader, writer, tx);
        });

        send_frame(&mut peer, PING, b"ping").unwrap();

        let (opcode, payload) = read_frame(&mut peer).unwrap();

        assert_eq!(opcode, PONG);
        assert_eq!(payload, b"ping");

        send_frame(&mut peer, CLOSE, b"{}").unwrap();

        assert!(matches!(rx.recv().unwrap(), ReaderEvent::Closed));
        handle.join().unwrap();
    }

    #[test]
    fn ipc_reader_handles_close() {
        let (mut peer, worker) = UnixStream::pair().unwrap();
        let reader = worker.try_clone().unwrap();
        let writer = Arc::new(Mutex::new(worker));
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            reader_loop(reader, writer, tx);
        });

        send_frame(&mut peer, CLOSE, b"{}").unwrap();

        assert!(matches!(rx.recv().unwrap(), ReaderEvent::Closed));
        handle.join().unwrap();
    }

    #[test]
    fn ipc_reader_handles_rpc_error() {
        let (mut peer, worker) = UnixStream::pair().unwrap();
        let reader = worker.try_clone().unwrap();
        let writer = Arc::new(Mutex::new(worker));
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            reader_loop(reader, writer, tx);
        });

        let error = json!({
            "evt": "ERROR",
            "data": {"code": 4000, "message": "echoed-token", "secrets": {"join": "private-key"}}
        });

        send_json(&mut peer, &error).unwrap();

        match rx.recv().unwrap() {
            ReaderEvent::Error(error) => {
                assert_eq!(error.to_string(), "Discord RPC error: code 4000");
            }
            _ => panic!("Expected RPC error event"),
        }

        handle.join().unwrap();
    }

    #[test]
    fn ipc_nonce_acknowledgement() {
        let (tx, rx) = mpsc::channel();

        tx.send(ReaderEvent::Frame(json!({
            "cmd": "SET_ACTIVITY",
            "nonce": "test-nonce"
        })))
        .unwrap();

        assert!(wait_for_nonce(&rx, "test-nonce", Duration::from_secs(1), false).is_ok());
    }

    #[test]
    fn ipc_acknowledgement_preserves_retryable_read_error() {
        let (peer, worker) = UnixStream::pair().unwrap();
        worker
            .set_read_timeout(Some(Duration::from_millis(30)))
            .unwrap();
        let reader = worker.try_clone().unwrap();
        let writer = Arc::new(Mutex::new(worker));
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || reader_loop(reader, writer, tx));

        let error = wait_for_nonce(&rx, "test-nonce", Duration::from_secs(2), false).unwrap_err();
        drop(peer);
        handle.join().unwrap();
        assert!(matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        ));
        assert!(error.raw_os_error().is_some());
        assert!(is_retryable_error(error.kind()));
    }

    #[test]
    fn active_session_ignores_unrelated_frames() {
        let (tx, rx) = mpsc::channel();

        tx.send(ReaderEvent::Frame(json!({
            "evt": "SOME_OTHER_EVENT"
        })))
        .unwrap();

        assert!(
            wait_until(
                &rx,
                Some(Instant::now() + Duration::from_millis(20)),
                || false
            )
            .is_ok()
        );
    }

    #[test]
    fn active_session_exits_on_cancellation() {
        let (_tx, rx) = mpsc::channel();
        let start = Instant::now();

        assert!(wait_until(&rx, None, || true).is_ok());

        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn ipc_frame_rejects_oversized_payload() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();

        sender.write_all(&FRAME.to_le_bytes()).unwrap();
        sender
            .write_all(&(MAX_FRAME_SIZE + 1).to_le_bytes())
            .unwrap();

        let error = read_frame(&mut receiver).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn ipc_reader_handles_eof() {
        let (peer, worker) = UnixStream::pair().unwrap();

        let reader = worker.try_clone().unwrap();
        let writer = Arc::new(Mutex::new(worker));
        let (tx, rx) = mpsc::channel();

        let handle = thread::spawn(move || {
            reader_loop(reader, writer, tx);
        });

        drop(peer);

        assert!(matches!(
            rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            ReaderEvent::Error(error) if error.kind() == io::ErrorKind::UnexpectedEof
        ));

        handle.join().unwrap();
    }
    #[test]
    fn rejects_oversized_outgoing_frame() {
        let (mut sender, _receiver) = UnixStream::pair().unwrap();
        let payload = vec![0u8; MAX_FRAME_SIZE as usize + 1];

        let error = send_frame(&mut sender, FRAME, &payload).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(error.to_string().contains("1 MiB"));
    }

    #[test]
    fn read_frame_rejects_truncated_header() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();

        sender.write_all(&[1, 0, 0, 0]).unwrap();
        sender.shutdown(Shutdown::Write).unwrap();

        let error = read_frame(&mut receiver).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn read_frame_rejects_truncated_payload() {
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();

        sender.write_all(&FRAME.to_le_bytes()).unwrap();
        sender.write_all(&5u32.to_le_bytes()).unwrap();
        sender.write_all(b"ab").unwrap();
        sender.shutdown(Shutdown::Write).unwrap();

        let error = read_frame(&mut receiver).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn disconnect_error_classification_is_correct() {
        for kind in [
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::NotConnected,
        ] {
            assert!(is_disconnect_error(kind), "{kind:?}");
        }

        for kind in [
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
            io::ErrorKind::InvalidData,
            io::ErrorKind::PermissionDenied,
        ] {
            assert!(!is_disconnect_error(kind), "{kind:?}");
        }
    }

    #[test]
    fn retry_classifier_accepts_transient_errors() {
        let kinds = [
            io::ErrorKind::NotFound,
            io::ErrorKind::ConnectionRefused,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::NotConnected,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::TimedOut,
            io::ErrorKind::WouldBlock,
        ];

        for kind in kinds {
            assert!(is_retryable_error(kind), "{kind:?}");
        }
    }

    #[test]
    fn retry_classifier_rejects_permanent_errors() {
        let kinds = [
            io::ErrorKind::InvalidInput,
            io::ErrorKind::InvalidData,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Unsupported,
            io::ErrorKind::Other,
        ];

        for kind in kinds {
            assert!(!is_retryable_error(kind), "{kind:?}");
        }
    }

    #[test]
    fn retry_backoff_increases_exponentially() {
        assert_eq!(retry_delay(0), Duration::from_millis(250));
        assert_eq!(retry_delay(1), Duration::from_millis(500));
        assert_eq!(retry_delay(2), Duration::from_secs(1));
        assert_eq!(retry_delay(3), Duration::from_secs(2));
        assert_eq!(retry_delay(4), Duration::from_secs(4));
        assert_eq!(retry_delay(5), Duration::from_secs(8));
    }

    #[test]
    fn retry_backoff_never_exceeds_maximum() {
        for attempt in 0..100 {
            assert!(retry_delay(attempt) <= MAX_RETRY_DELAY);
        }
        assert_eq!(retry_delay(5), retry_delay(99));
    }

    #[test]
    fn connection_cleanup_sends_close_and_shuts_down_socket() {
        let (mut peer, stream) = UnixStream::pair().unwrap();
        let writer = Arc::new(Mutex::new(stream));

        close_connection(&writer).unwrap();

        let (opcode, payload) = read_frame(&mut peer).unwrap();
        assert_eq!(opcode, CLOSE);
        assert_eq!(payload, b"{}");

        let error = read_frame(&mut peer).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn connection_cleanup_recovers_poisoned_writer_mutex() {
        let (mut peer, stream) = UnixStream::pair().unwrap();
        let writer = Arc::new(Mutex::new(stream));
        let poison_writer = Arc::clone(&writer);

        let handle = thread::spawn(move || {
            let _guard = poison_writer.lock().unwrap();
            panic!("intentional mutex poisoning for cleanup regression test");
        });
        assert!(handle.join().is_err());

        close_connection(&writer).unwrap();

        let (opcode, payload) = read_frame(&mut peer).unwrap();
        assert_eq!(opcode, CLOSE);
        assert_eq!(payload, b"{}");

        let error = read_frame(&mut peer).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn info_command_accepts_help_aliases() {
        for flag in ["-h", "--help"] {
            let args = vec!["discord-rpc-cli".to_string(), flag.to_string()];
            assert_eq!(info_command(&args), Some(InfoCommand::Help));
        }
    }

    #[test]
    fn info_command_accepts_version_aliases() {
        for flag in ["-V", "--version"] {
            let args = vec!["discord-rpc-cli".to_string(), flag.to_string()];
            assert_eq!(info_command(&args), Some(InfoCommand::Version));
        }
    }

    #[test]
    fn info_command_does_not_accept_extra_arguments() {
        for flag in ["--help", "--version"] {
            let args = vec![
                "discord-rpc-cli".to_string(),
                flag.to_string(),
                "unexpected".to_string(),
            ];
            assert_eq!(info_command(&args), None);
        }
    }

    #[test]
    fn info_command_ignores_normal_rpc_invocations() {
        let direct = vec![
            "discord-rpc-cli".to_string(),
            "123456789012345678".to_string(),
        ];
        let test_mode = vec![
            "discord-rpc-cli".to_string(),
            "rpc-test".to_string(),
            "123456789012345678".to_string(),
        ];

        assert_eq!(info_command(&direct), None);
        assert_eq!(info_command(&test_mode), None);
    }

    #[test]
    fn runtime_error_explains_missing_discord_ipc() {
        let error = io::Error::new(io::ErrorKind::NotFound, "No Discord IPC socket found");
        let message = describe_runtime_error(&error);
        assert!(message.contains("Start Discord"));
        assert!(message.contains("IPC socket"));
    }

    #[test]
    fn runtime_error_explains_permission_denied() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "access denied");
        let message = describe_runtime_error(&error);
        assert!(message.contains("Permission denied"));
        assert!(message.contains("access denied"));
    }

    #[test]
    fn runtime_error_explains_connection_refused() {
        let error = io::Error::new(io::ErrorKind::ConnectionRefused, "connection refused");
        let message = describe_runtime_error(&error);
        assert!(message.contains("Restart Discord"));
        assert!(message.contains("connection refused"));
    }

    #[test]
    fn runtime_error_explains_timeout() {
        let error = io::Error::new(io::ErrorKind::TimedOut, "timed out");
        let message = describe_runtime_error(&error);
        assert!(message.contains("Timed out"));
        assert!(message.contains("responsive"));
    }

    #[test]
    fn runtime_error_preserves_rpc_rejection_details() {
        let error = io::Error::other("Discord RPC error: invalid activity");
        let message = describe_runtime_error(&error);
        assert!(message.contains("Discord rejected the RPC request"));
        assert!(message.contains("invalid activity"));
    }

    #[test]
    fn runtime_error_identifies_handshake_failure() {
        let error = io::Error::other("Expected READY, received: {}");
        let message = describe_runtime_error(&error);
        assert!(message.contains("handshake failed"));
        assert!(message.contains("Expected READY"));
    }

    #[test]
    fn runtime_error_identifies_interrupted_connection() {
        let error = io::Error::new(io::ErrorKind::ConnectionReset, "connection reset");
        let message = describe_runtime_error(&error);
        assert!(message.contains("connection was interrupted"));
    }

    #[test]
    fn runtime_error_preserves_invalid_argument_message() {
        let error = io::Error::new(io::ErrorKind::InvalidInput, "Invalid duration");
        assert_eq!(describe_runtime_error(&error), "Invalid duration");
    }
}

#[cfg(test)]
mod activity_config_tests {
    use super::*;

    fn parse_activity(options: &[&str]) -> io::Result<ActivityConfig> {
        let mut invocation = vec!["drc", "123456789012345678"];
        invocation.extend_from_slice(options);
        parse_cli_args(&args(&invocation)).map(|cli| cli.activity)
    }

    #[test]
    fn persistent_mode_accepts_an_update_after_the_timed_duration() {
        let options = parse_cli_args(&args(&[
            "drc",
            "123",
            "1",
            "--forever",
            "--update-after",
            "5",
            "--state",
            "Round 1",
        ]))
        .unwrap();
        assert!(options.persistent);
        assert_eq!(options.update.unwrap().after_seconds, 5);
        assert!(parse_cli_args(&args(&["drc", "123", "--forever", "--forever"])).is_err());
        assert!(
            parse_cli_args(&args(&[
                "drc",
                "123",
                "--update-after",
                "5",
                "--forever",
                "--state",
                "Round 1",
            ]))
            .is_err()
        );
    }

    #[test]
    fn parses_update_as_a_complete_replacement() {
        let options = parse_cli_args(&args(&[
            "drc",
            "rpc-test",
            "123456789012345678",
            "10",
            "--details",
            "Playing",
            "--state",
            "Lobby",
            "--update-after",
            "3",
            "--state",
            "In game",
        ]))
        .unwrap();
        let update = options.update.unwrap();
        assert_eq!(update.after_seconds, 3);
        assert_eq!(options.activity.details.as_deref(), Some("Playing"));
        assert_eq!(update.activity.state.as_deref(), Some("In game"));
        assert!(update.activity.details.is_none());
    }

    #[test]
    fn rejects_invalid_update_arguments() {
        for tail in [
            &["--update-after"][..],
            &["--update-after", "0", "--details", "Playing"][..],
            &["--update-after", "10", "--details", "Playing"][..],
            &["--update-after", "2"][..],
            &["--update-after", "2", "--instance", "maybe"][..],
            &[
                "--update-after",
                "2",
                "--details",
                "One",
                "--update-after",
                "3",
                "--details",
                "Two",
            ][..],
        ] {
            let mut invocation = vec!["drc", "123456789012345678", "10"];
            invocation.extend_from_slice(tail);
            assert!(parse_cli_args(&args(&invocation)).is_err(), "{tail:?}");
        }
    }

    #[test]
    fn updates_and_clears_on_the_same_ipc_stream() {
        let initial = parse_activity(&["--details", "Lobby"]).unwrap();
        let updated = parse_activity(&["--state", "In game"]).unwrap();
        let (mut peer, worker) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let writer = Arc::new(Mutex::new(worker));
        let (tx, rx) = mpsc::channel();

        let server = thread::spawn(move || {
            let mut nonces = std::collections::HashSet::new();
            for expected in [
                json!({"details": "Lobby", "timestamps": {"start": 42}}),
                json!({"state": "In game", "timestamps": {"start": 42}}),
                Value::Null,
            ] {
                let (opcode, payload) = read_frame(&mut peer).unwrap();
                assert_eq!(opcode, FRAME);
                let message: Value = serde_json::from_slice(&payload).unwrap();
                assert_eq!(message["cmd"], "SET_ACTIVITY");
                assert_eq!(message["args"]["activity"], expected);
                let nonce = message["nonce"].as_str().unwrap();
                assert!(nonces.insert(nonce.to_owned()));
                tx.send(ReaderEvent::Frame(json!({"nonce": nonce})))
                    .unwrap();
            }
        });

        let update_at = Instant::now() + Duration::from_millis(500);
        let mut acknowledged = false;
        let result = run_session(
            &writer,
            &rx,
            Some(Instant::now() + Duration::from_millis(750)),
            42,
            &initial,
            Some((update_at, &updated)),
            &mut acknowledged,
        );
        server.join().unwrap();
        result.unwrap();
        assert!(acknowledged);
    }

    #[test]
    fn builds_full_set_activity_message() {
        let config = parse_activity(&[
            "--details",
            "Playing \"Arena\" 🎮",
            "--state",
            "Round 1",
            "--large-image",
            "arena",
            "--large-text",
            "Arena",
            "--small-image",
            "rank",
            "--small-text",
            "Gold",
            "--start",
            "100",
            "--end",
            "200",
            "--party-id",
            "lobby-42",
            "--party-size",
            "2",
            "5",
            "--instance",
            "true",
            "--join-secret",
            "join-key",
            "--spectate-secret",
            "spectate-key",
            "--match-secret",
            "match-key",
            "--button",
            "Project",
            "https://example.com",
            "--button",
            "Docs",
            "https://example.com/docs",
        ])
        .unwrap();

        let message = build_set_activity(42, "set-1", Some(build_activity_payload(60, &config)));
        let encoded = serde_json::to_vec(&message).unwrap();
        let decoded: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(
            decoded,
            json!({
                "cmd": "SET_ACTIVITY",
                "nonce": "set-1",
                "args": {
                    "pid": 42,
                    "activity": {
                        "details": "Playing \"Arena\" 🎮",
                        "state": "Round 1",
                        "assets": {
                            "large_image": "arena", "large_text": "Arena",
                            "small_image": "rank", "small_text": "Gold",
                        },
                        "timestamps": {"start": 100, "end": 200},
                        "party": {"id": "lobby-42", "size": [2, 5]},
                        "instance": true,
                        "secrets": {
                            "join": "join-key", "spectate": "spectate-key", "match": "match-key",
                        },
                        "buttons": [
                            {"label": "Project", "url": "https://example.com"},
                            {"label": "Docs", "url": "https://example.com/docs"},
                        ],
                    },
                },
            }),
        );
    }

    #[test]
    fn builds_clear_activity_message_with_explicit_null() {
        assert_eq!(
            build_set_activity(42, "clear-1", None),
            json!({"cmd": "SET_ACTIVITY", "nonce": "clear-1",
                   "args": {"pid": 42, "activity": null}}),
        );
    }

    #[test]
    fn validates_activity_config_without_cli_arguments() {
        let mut config = ActivityConfig::default();
        assert!(config.validate().is_ok());

        config.details = Some(" ".into());
        assert!(config.validate().is_err());
        config.details = Some("x".repeat(129));
        assert!(config.validate().is_err());
        config.details = Some("Playing".into());

        config.timestamps.start = Some(0);
        assert!(config.validate().is_err());
        config.timestamps.start = Some(100);
        config.timestamps.end = Some(99);
        assert!(config.validate().is_err());
        config.timestamps.end = Some(200);

        config.party.size = Some([3, 2]);
        assert!(config.validate().is_err());
        config.party.size = Some([2, 3]);

        config.secrets.join = Some("join-key".into());
        assert!(config.validate().is_err());
        config.party.id = Some("lobby-42".into());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn validates_buttons_constructed_without_cli_arguments() {
        let mut config = ActivityConfig::default();
        config
            .buttons
            .get_or_insert_with(Vec::new)
            .push(ActivityButton {
                label: "Project".into(),
                url: "ftp://example.com".into(),
            });
        assert!(config.validate().is_err());

        config.buttons.as_mut().unwrap()[0].url = "https://example.com".into();
        config.buttons.as_mut().unwrap()[0].label = "x".repeat(33);
        assert!(config.validate().is_err());

        config.buttons.as_mut().unwrap()[0].label = "Project".into();
        let button = config.buttons()[0].clone();
        config
            .buttons
            .get_or_insert_with(Vec::new)
            .push(button.clone());
        assert!(config.validate().is_ok());
        config.buttons.get_or_insert_with(Vec::new).push(button);
        assert!(config.validate().is_err());
    }

    #[test]
    fn serializes_instance_and_all_secrets() {
        let config = parse_activity(&[
            "--match-secret",
            "match-key",
            "--join-secret",
            "join-key",
            "--instance",
            "true",
            "--party-id",
            "lobby-42",
            "--spectate-secret",
            "spectate-key",
            "--party-size",
            "2",
            "5",
        ])
        .unwrap();

        let payload = build_activity_payload(42, &config);
        assert_eq!(payload["instance"], json!(true));
        assert_eq!(payload["party"], json!({"id": "lobby-42", "size": [2, 5]}));
        assert_eq!(
            payload["secrets"],
            json!({
                "join": "join-key",
                "spectate": "spectate-key",
                "match": "match-key",
            })
        );
    }

    #[test]
    fn serializes_explicit_false_and_spectate_without_party() {
        let config =
            parse_activity(&["--instance", "false", "--spectate-secret", "spectate-key"]).unwrap();
        let payload = build_activity_payload(42, &config);
        assert_eq!(payload["instance"], json!(false));
        assert_eq!(payload["secrets"], json!({"spectate": "spectate-key"}));
        assert!(payload.get("party").is_none());
    }

    #[test]
    fn rejects_incompatible_advanced_activity_fields() {
        for options in [
            &["--join-secret", "token"][..],
            &["--join-secret", "token", "--party-id", "lobby-42"][..],
            &["--join-secret", "token", "--party-size", "2", "5"][..],
            &["--match-secret", "token"][..],
            &["--match-secret", "token", "--instance", "false"][..],
        ] {
            assert!(parse_activity(options).is_err());
        }
    }

    #[test]
    fn rejects_invalid_instance_and_secrets() {
        let too_long = "é".repeat(65);
        for options in [
            &["--instance"][..],
            &["--instance", "yes"][..],
            &["--instance", "true", "--instance", "false"][..],
            &["--spectate-secret", " "][..],
            &["--spectate-secret", "token\n"][..],
            &["--spectate-secret", too_long.as_str()][..],
            &["--spectate-secret", "one", "--spectate-secret", "two"][..],
        ] {
            assert!(parse_activity(options).is_err());
        }

        let limit = "é".repeat(64);
        let config = parse_activity(&["--spectate-secret", limit.as_str()]).unwrap();
        assert_eq!(
            build_activity_payload(42, &config)["secrets"]["spectate"],
            limit
        );
    }

    #[test]
    fn serializes_party_with_other_activity_fields() {
        let config = parse_activity(&[
            "--party-size",
            "2",
            "5",
            "--details",
            "Playing",
            "--party-id",
            "  lobby-42  ",
            "--button",
            "Project",
            "https://example.com",
            "--start",
            "100",
        ])
        .unwrap();

        let payload = build_activity_payload(42, &config);
        assert_eq!(payload["party"], json!({"id": "lobby-42", "size": [2, 5]}));
        assert_eq!(payload["details"], "Playing");
        assert_eq!(payload["timestamps"], json!({"start": 100}));
        assert_eq!(payload["buttons"][0]["label"], "Project");
    }

    #[test]
    fn serializes_party_id_and_size_independently() {
        for (options, expected) in [
            (&["--party-id", "lobby-42"][..], json!({"id": "lobby-42"})),
            (&["--party-size", "5", "5"][..], json!({"size": [5, 5]})),
        ] {
            let config = parse_activity(options).unwrap();
            assert_eq!(build_activity_payload(42, &config)["party"], expected);
        }
    }

    #[test]
    fn rejects_invalid_party_sizes() {
        for options in [
            &["--party-size"][..],
            &["--party-size", "2"][..],
            &["--party-size", "2", "--end", "200"][..],
            &["--party-size", "0", "5"][..],
            &["--party-size", "1", "0"][..],
            &["--party-size", "-1", "5"][..],
            &["--party-size", "1.5", "5"][..],
            &["--party-size", "6", "5"][..],
            &["--party-size", "1", "2147483648"][..],
            &["--party-size", "1", "2", "--party-size", "2", "3"][..],
        ] {
            assert!(parse_activity(options).is_err(), "{options:?}");
        }
    }

    #[test]
    fn rejects_invalid_party_ids() {
        let long_id = "x".repeat(129);
        for options in [
            &["--party-id"][..],
            &["--party-id", " "][..],
            &["--party-id", "x"][..],
            &["--party-id", "ab\ncd"][..],
            &["--party-id", long_id.as_str()][..],
            &["--party-id", "first", "--party-id", "second"][..],
        ] {
            assert!(parse_activity(options).is_err(), "{options:?}");
        }
    }

    #[test]
    fn serializes_explicit_timestamps() {
        for (options, expected) in [
            (&["--start", "100"][..], json!({"start": 100})),
            (&["--end", "200"][..], json!({"end": 200})),
            (
                &["--start", "100", "--end", "200"][..],
                json!({"start": 100, "end": 200}),
            ),
        ] {
            let config = parse_activity(options).unwrap();
            assert_eq!(build_activity_payload(42, &config)["timestamps"], expected);
        }
    }

    #[test]
    fn rejects_invalid_timestamps() {
        for options in [
            &["--start", "0"][..],
            &["--end", "1.5"][..],
            &["--end", "18446744073709551616"][..],
            &["--end", "100", "--start", "100"][..],
            &["--start", "200", "--end", "100"][..],
            &["--start", "100", "--start", "200"][..],
        ] {
            assert!(parse_activity(options).is_err(), "{options:?}");
        }
    }

    #[test]
    fn serializes_buttons_in_command_line_order() {
        let config = parse_activity(&[
            "--button",
            "Project",
            "https://example.com/project",
            "--details",
            "Playing",
            "--button",
            "Docs",
            "http://example.com/docs?q=1",
        ])
        .unwrap();
        let payload = build_activity_payload(42, &config);
        assert_eq!(payload["details"], "Playing");
        assert_eq!(
            payload["buttons"],
            json!([
                {"label": "Project", "url": "https://example.com/project"},
                {"label": "Docs", "url": "http://example.com/docs?q=1"},
            ])
        );
    }

    #[test]
    fn rejects_invalid_buttons() {
        let long_label = "x".repeat(33);
        let long_address = format!("https://example.com/{}", "x".repeat(513));
        for options in [
            &["--button", "Project"][..],
            &["--button", "Project", "--end", "200"][..],
            &["--button", " ", "https://example.com"][..],
            &["--button", long_label.as_str(), "https://example.com"][..],
            &["--button", "Project", long_address.as_str()][..],
            &["--button", "Project", "https:///example.com"][..],
            &["--button", "Project", "https://"][..],
            &["--button", "Project", "ftp://example.com"][..],
            &[
                "--button",
                "A",
                "https://example.com",
                "--button",
                "B",
                "https://example.com",
                "--button",
                "C",
                "https://example.com",
            ][..],
        ] {
            assert!(parse_activity(options).is_err(), "{options:?}");
        }
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn parses_details_and_state() {
        let o = parse_cli_args(&args(&[
            "drc",
            "123456789012345678",
            "--details",
            "Playing Minecraft",
            "--state",
            "Survival",
        ]))
        .unwrap();

        assert_eq!(o.duration_seconds, 60);
        assert_eq!(o.activity.details.as_deref(), Some("Playing Minecraft"));
        assert_eq!(o.activity.state.as_deref(), Some("Survival"));
    }

    #[test]
    fn parses_image_options() {
        let o = parse_cli_args(&args(&[
            "drc",
            "123456789012345678",
            "--large-image",
            "minecraft",
            "--large-text",
            "World",
            "--small-image",
            "avatar",
            "--small-text",
            "Player",
        ]))
        .unwrap();

        assert_eq!(o.activity.large_image.as_deref(), Some("minecraft"));
        assert_eq!(o.activity.large_text.as_deref(), Some("World"));
        assert_eq!(o.activity.small_image.as_deref(), Some("avatar"));
        assert_eq!(o.activity.small_text.as_deref(), Some("Player"));
    }

    #[test]
    fn preserves_legacy_duration() {
        let o = parse_cli_args(&args(&[
            "drc",
            "123456789012345678",
            "300",
            "--details",
            "Playing",
        ]))
        .unwrap();

        assert_eq!(o.duration_seconds, 300);
    }

    #[test]
    fn preserves_rpc_test_syntax() {
        let o = parse_cli_args(&args(&[
            "drc",
            "rpc-test",
            "123456789012345678",
            "120",
            "--state",
            "Testing",
        ]))
        .unwrap();

        assert_eq!(o.duration_seconds, 120);
    }

    #[test]
    fn rejects_unknown_option() {
        assert!(
            parse_cli_args(&args(&["drc", "123456789012345678", "--unknown", "value",])).is_err()
        );
    }

    #[test]
    fn rejects_missing_value() {
        assert!(parse_cli_args(&args(&["drc", "123456789012345678", "--details",])).is_err());
    }

    #[test]
    fn rejects_duplicate_option() {
        assert!(
            parse_cli_args(&args(&[
                "drc",
                "123456789012345678",
                "--details",
                "One",
                "--details",
                "Two",
            ]))
            .is_err()
        );
    }

    #[test]
    fn rejects_empty_value() {
        assert!(parse_cli_args(&args(&["drc", "123456789012345678", "--details", " ",])).is_err());
    }

    #[test]
    fn rejects_oversized_value() {
        let values = vec![
            "drc".to_string(),
            "123456789012345678".to_string(),
            "--details".to_string(),
            "x".repeat(129),
        ];
        assert!(parse_cli_args(&values).is_err());
    }

    #[test]
    fn rejects_control_characters() {
        assert!(
            parse_cli_args(&args(&[
                "drc",
                "123456789012345678",
                "--details",
                "Invalid\nText",
            ]))
            .is_err()
        );
    }

    #[test]
    fn builds_activity_payload() {
        let config = ActivityConfig {
            details: Some("Playing".into()),
            state: Some("Survival".into()),
            large_image: Some("world".into()),
            large_text: Some("My world".into()),
            small_image: None,
            small_text: None,
            ..ActivityConfig::default()
        };

        let payload = build_activity_payload(12345, &config);

        assert_eq!(payload["timestamps"]["start"], 12345);
        assert_eq!(payload["details"], "Playing");
        assert_eq!(payload["state"], "Survival");
        assert_eq!(payload["assets"]["large_image"], "world");
        assert_eq!(payload["assets"]["large_text"], "My world");
        assert!(payload["assets"].get("small_image").is_none());
    }

    #[test]
    fn empty_config_preserves_timestamp_payload() {
        assert_eq!(
            build_activity_payload(12345, &ActivityConfig::default()),
            json!({"timestamps": {"start": 12345}})
        );
    }
}
