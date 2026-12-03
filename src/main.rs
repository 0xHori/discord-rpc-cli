use serde_json::{Value, json};
use std::env;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;

const MAX_FRAME_SIZE: u32 = 1024 * 1024;
const RPC_TIMEOUT: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

const MAX_RECONNECT_ATTEMPTS: u32 = 10;
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(8);

static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static SESSION_NONCE: AtomicU64 = AtomicU64::new(1);

enum ReaderEvent {
    Frame(Value),
    Closed,
    Error(String),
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

fn read_event(stream: &mut UnixStream) -> io::Result<Value> {
    loop {
        let (opcode, payload) = read_frame(stream)?;

        match opcode {
            FRAME => {
                let value: Value = serde_json::from_slice(&payload).map_err(io::Error::other)?;

                if value["evt"] == "ERROR" {
                    return Err(io::Error::other(format!("Discord RPC error: {value}")));
                }

                return Ok(value);
            }

            PING => send_frame(stream, PONG, &payload)?,

            CLOSE => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "Discord closed IPC connection",
                ));
            }

            _ => {}
        }
    }
}

fn connect_discord() -> io::Result<UnixStream> {
    let runtime =
        env::var("XDG_RUNTIME_DIR").unwrap_or_else(|_| format!("/run/user/{}", libc_uid()));

    let mut last_error = None;

    for index in 0..10 {
        let path = format!("{runtime}/discord-ipc-{index}");

        match UnixStream::connect(&path) {
            Ok(stream) => {
                println!("[IPC] Connected: {path}");
                stream.set_read_timeout(Some(RPC_TIMEOUT))?;
                stream.set_write_timeout(Some(RPC_TIMEOUT))?;
                return Ok(stream);
            }
            Err(error) => {
                if error.kind() != io::ErrorKind::NotFound {
                    last_error = Some(error);
                }
            }
        }
    }

    Err(last_error
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "No Discord IPC socket found")))
}

fn libc_uid() -> u32 {
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(1000)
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
                let event = if is_disconnect_error(error.kind()) {
                    ReaderEvent::Closed
                } else {
                    ReaderEvent::Error(error.to_string())
                };

                let _ = tx.send(event);
                break;
            }
        };

        match opcode {
            FRAME => {
                let value: Value = match serde_json::from_slice(&payload) {
                    Ok(value) => value,
                    Err(error) => {
                        let _ = tx.send(ReaderEvent::Error(error.to_string()));
                        break;
                    }
                };

                if value["evt"] == "ERROR" {
                    let _ = tx.send(ReaderEvent::Error(format!("Discord RPC error: {value}")));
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
                    let _ = tx.send(ReaderEvent::Error(error.to_string()));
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
) -> io::Result<()> {
    let deadline = Instant::now() + timeout;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());

        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("RPC acknowledgement timed out: {nonce}"),
            ));
        }

        match rx.recv_timeout(remaining) {
            Ok(ReaderEvent::Frame(value)) => {
                if value["nonce"].as_str() == Some(nonce) {
                    println!("[RPC] ACK: {nonce}");
                    return Ok(());
                }
            }

            Ok(ReaderEvent::Closed) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "Discord closed IPC before acknowledgement",
                ));
            }

            Ok(ReaderEvent::Error(error)) => {
                return Err(io::Error::other(error));
            }

            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("RPC acknowledgement timed out: {nonce}"),
                ));
            }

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
    deadline: Instant,
    cancelled: impl Fn() -> bool,
) -> io::Result<()> {
    loop {
        if cancelled() {
            return Ok(());
        }

        let remaining = deadline.saturating_duration_since(Instant::now());

        if remaining.is_zero() {
            return Ok(());
        }

        match rx.recv_timeout(remaining.min(POLL_INTERVAL)) {
            Ok(ReaderEvent::Frame(_)) => {}

            Ok(ReaderEvent::Closed) => {
                return Err(io::Error::new(
                    io::ErrorKind::ConnectionAborted,
                    "Discord closed IPC during active session",
                ));
            }

            Ok(ReaderEvent::Error(error)) => {
                return Err(io::Error::other(error));
            }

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
fn run_session(
    writer: &Arc<Mutex<UnixStream>>,
    rx: &mpsc::Receiver<ReaderEvent>,
    duration: Duration,
    start: u64,
) -> io::Result<()> {
    let session_id = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);

    let activity_nonce = format!("drc-{}-{start}-{session_id}", std::process::id());

    let activity = json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": std::process::id(),
            "activity": {
                "timestamps": {
                    "start": start
                }
            }
        },
        "nonce": activity_nonce
    });

    send_json_shared(writer, &activity)?;

    println!("[RPC] SET_ACTIVITY sent");

    wait_for_nonce(rx, &activity_nonce, RPC_TIMEOUT)?;

    println!("[RPC] Activity acknowledged");
    println!("[RPC] Active for {:.1} seconds", duration.as_secs_f64());

    wait_until(rx, Instant::now() + duration, || {
        INTERRUPTED.load(Ordering::SeqCst)
    })?;

    if INTERRUPTED.load(Ordering::SeqCst) {
        println!("[RPC] Interrupt received; clearing activity");
    }

    let clear_nonce = format!("drc-clear-{}-{start}-{session_id}", std::process::id());

    let clear = json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": std::process::id(),
            "activity": null
        },
        "nonce": clear_nonce
    });

    send_json_shared(writer, &clear)?;

    println!("[RPC] CLEAR_ACTIVITY sent");

    wait_for_nonce(rx, &clear_nonce, RPC_TIMEOUT)?;

    println!("[RPC] Activity cleared");

    Ok(())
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

fn run_connection(app_id: &str, duration: Duration, activity_start: u64) -> io::Result<()> {
    let mut stream = connect_discord()?;

    let handshake = json!({
        "v": 1,
        "client_id": app_id
    });

    send_frame(
        &mut stream,
        HANDSHAKE,
        &serde_json::to_vec(&handshake).map_err(io::Error::other)?,
    )?;

    println!("[RPC] Handshake sent");

    let ready = read_event(&mut stream)?;

    if ready["evt"] != "READY" {
        return Err(io::Error::other(format!(
            "Expected READY, received: {ready}"
        )));
    }

    println!("[RPC] READY");
    println!("[RPC] Application ID: {app_id}");

    stream.set_read_timeout(None)?;

    let reader = stream.try_clone()?;
    let writer = Arc::new(Mutex::new(stream));

    let (tx, rx) = mpsc::channel();

    let reader_writer = Arc::clone(&writer);

    let reader_handle: JoinHandle<()> = thread::spawn(move || {
        reader_loop(reader, reader_writer, tx);
    });

    let session_result = run_session(&writer, &rx, duration, activity_start);

    let cleanup_result = close_connection(&writer);

    let reader_result = reader_handle.join();

    session_result?;
    cleanup_result?;

    if reader_result.is_err() {
        return Err(io::Error::other("IPC reader thread panicked"));
    }

    println!("[RPC] Disconnected");

    Ok(())
}

fn run(app_id: &str, seconds: u64) -> io::Result<()> {
    let deadline = Instant::now()
        .checked_add(Duration::from_secs(seconds))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Requested duration exceeds supported range",
            )
        })?;

    let activity_start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();

    let mut retries = 0u32;

    loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            println!("[RPC] Interrupted; stopping supervisor");
            return Ok(());
        }

        let remaining = deadline.saturating_duration_since(Instant::now());

        if remaining.is_zero() {
            println!("[RPC] Requested activity duration elapsed");
            return Ok(());
        }

        match run_connection(app_id, remaining, activity_start) {
            Ok(()) => return Ok(()),

            Err(error) if is_retryable_error(error.kind()) && retries < MAX_RECONNECT_ATTEMPTS => {
                let delay = retry_delay(retries);
                retries += 1;

                eprintln!("[RPC] Connection lost: {error}");
                eprintln!(
                    "[RPC] Reconnect attempt {retries}/{MAX_RECONNECT_ATTEMPTS} in {:.2} seconds",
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
    discord-rpc-cli <application-id> [seconds]
    discord-rpc-cli rpc-test <application-id> [seconds]

OPTIONS:
    -h, --help       Print this help message
    -V, --version    Print version information

ARGUMENTS:
    <application-id>    Discord application ID (digits only)
    [seconds]           Activity duration in seconds (default: 60)

EXAMPLES:
    discord-rpc-cli 123456789012345678
    discord-rpc-cli 123456789012345678 300
    discord-rpc-cli rpc-test 123456789012345678 60

NOTES:
    Discord must be running in the current graphical user session.
    Press Ctrl+C to clear the activity and disconnect gracefully.",
        version = env!("CARGO_PKG_VERSION")
    );
}

fn describe_runtime_error(error: &io::Error) -> String {
    let details = error.to_string();

    match error.kind() {
        io::ErrorKind::NotFound => {
            "Discord IPC socket was not found. Start Discord and try again.".to_string()
        }
        io::ErrorKind::PermissionDenied => {
            format!("Permission denied while accessing Discord IPC: {details}")
        }
        io::ErrorKind::ConnectionRefused => {
            format!("Discord IPC refused the connection: {details}. Restart Discord and try again.")
        }
        io::ErrorKind::TimedOut => {
            "Timed out while waiting for Discord IPC. Check whether Discord is responsive."
                .to_string()
        }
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
        _ if details.starts_with("Expected READY") => {
            format!("Discord IPC handshake failed: {details}")
        }
        _ => details,
    }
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

    if app_id.is_empty() || !app_id.chars().all(|c| c.is_ascii_digit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Application ID must contain only digits",
        ));
    }

    let seconds = if args.len() == id_index + 2 {
        args[id_index + 1]
            .parse::<u64>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Invalid duration"))?
    } else {
        60
    };

    if seconds == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Duration must be greater than zero",
        ));
    }

    Ok((app_id, seconds))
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

    let (app_id, seconds) = match parse_args(&args) {
        Ok(values) => values,
        Err(error) => {
            eprintln!("[ERROR] {error}");
            std::process::exit(1);
        }
    };

    if let Err(error) = ctrlc::set_handler(|| {
        INTERRUPTED.store(true, Ordering::SeqCst);
    }) {
        eprintln!("[ERROR] Cannot install signal handler: {error}");

        std::process::exit(1);
    }

    if let Err(error) = run(app_id, seconds) {
        eprintln!("[ERROR] {}", describe_runtime_error(&error));
        std::process::exit(1);
    }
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
            "data": {"message": "test error"}
        });

        send_json(&mut peer, &error).unwrap();

        match rx.recv().unwrap() {
            ReaderEvent::Error(message) => {
                assert!(message.contains("test error"));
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

        assert!(wait_for_nonce(&rx, "test-nonce", Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn active_session_ignores_unrelated_frames() {
        let (tx, rx) = mpsc::channel();

        tx.send(ReaderEvent::Frame(json!({
            "evt": "SOME_OTHER_EVENT"
        })))
        .unwrap();

        assert!(wait_until(&rx, Instant::now() + Duration::from_millis(20), || false,).is_ok());
    }

    #[test]
    fn active_session_exits_on_cancellation() {
        let (_tx, rx) = mpsc::channel();
        let start = Instant::now();

        assert!(wait_until(&rx, start + Duration::from_secs(5), || true,).is_ok());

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
            ReaderEvent::Closed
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
