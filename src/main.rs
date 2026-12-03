use serde_json::{Value, json};
use std::env;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, Ordering};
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

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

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

    for index in 0..10 {
        let path = format!("{runtime}/discord-ipc-{index}");

        match UnixStream::connect(&path) {
            Ok(stream) => {
                println!("[IPC] Connected: {path}");
                stream.set_read_timeout(Some(RPC_TIMEOUT))?;
                stream.set_write_timeout(Some(RPC_TIMEOUT))?;
                return Ok(stream);
            }
            Err(_) => continue,
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "No Discord IPC socket found",
    ))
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
    seconds: u64,
) -> io::Result<()> {
    let start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();

    let activity_nonce = format!("drc-{}-{start}", std::process::id());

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
    println!("[RPC] Active for {seconds} seconds");

    wait_until(rx, Instant::now() + Duration::from_secs(seconds), || {
        INTERRUPTED.load(Ordering::SeqCst)
    })?;

    if INTERRUPTED.load(Ordering::SeqCst) {
        println!("[RPC] Interrupt received; clearing activity");
    }

    let clear_nonce = format!("drc-clear-{}-{start}", std::process::id());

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

    {
        let mut stream = writer
            .lock()
            .map_err(|_| io::Error::other("IPC writer mutex poisoned"))?;

        send_frame(&mut stream, CLOSE, b"{}")?;
    }

    println!("[RPC] CLOSE sent");

    Ok(())
}

fn run(app_id: &str, seconds: u64) -> io::Result<()> {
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

    let session_result = run_session(&writer, &rx, seconds);

    if let Ok(stream) = writer.lock() {
        let _ = stream.shutdown(Shutdown::Both);
    }

    let reader_result = reader_handle.join();

    session_result?;

    if reader_result.is_err() {
        return Err(io::Error::other("IPC reader thread panicked"));
    }

    println!("[RPC] Disconnected");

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
        eprintln!("[ERROR] {error}");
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
}
