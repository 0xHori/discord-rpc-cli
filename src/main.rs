use serde_json::{Value, json};
use std::env;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;

fn send_frame(stream: &mut UnixStream, opcode: u32, payload: &[u8]) -> io::Result<()> {
    stream.write_all(&opcode.to_le_bytes())?;
    stream.write_all(&(payload.len() as u32).to_le_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

fn send_json(stream: &mut UnixStream, value: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(value).map_err(io::Error::other)?;

    send_frame(stream, FRAME, &payload)
}

fn read_frame(stream: &mut UnixStream) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; 8];
    stream.read_exact(&mut header)?;

    let opcode = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let length = u32::from_le_bytes(header[4..8].try_into().unwrap());

    if length > 1024 * 1024 {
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
                    return Err(io::Error::other(format!("Discord RPC error: {}", value)));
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
                stream.set_read_timeout(Some(Duration::from_secs(15)))?;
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
    // The XDG_RUNTIME_DIR environment variable is preferred.
    // Fallback for standard Linux user runtime directories.
    std::process::Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(1000)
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

    let start = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();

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
        "nonce": format!("drc-{start}")
    });

    send_json(&mut stream, &activity)?;

    println!("[RPC] SET_ACTIVITY sent");
    println!("[RPC] Active for {seconds} seconds");

    thread::sleep(Duration::from_secs(seconds));

    let clear = json!({
        "cmd": "SET_ACTIVITY",
        "args": {
            "pid": std::process::id(),
            "activity": null
        },
        "nonce": format!("drc-clear-{start}")
    });

    send_json(&mut stream, &clear)?;

    println!("[RPC] CLEAR_ACTIVITY sent");

    let _ = send_frame(&mut stream, CLOSE, b"{}");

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
}
