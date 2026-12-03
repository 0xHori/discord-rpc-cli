use serde_json::{json, Value};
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

fn send_frame(
    stream: &mut UnixStream,
    opcode: u32,
    payload: &[u8],
) -> io::Result<()> {
    stream.write_all(&opcode.to_le_bytes())?;
    stream.write_all(&(payload.len() as u32).to_le_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

fn send_json(stream: &mut UnixStream, value: &Value) -> io::Result<()> {
    let payload = serde_json::to_vec(value)
        .map_err(io::Error::other)?;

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
                let value: Value = serde_json::from_slice(&payload)
                    .map_err(io::Error::other)?;

                if value["evt"] == "ERROR" {
                    return Err(io::Error::other(format!(
                        "Discord RPC error: {}",
                        value
                    )));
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
    let runtime = env::var("XDG_RUNTIME_DIR")
        .unwrap_or_else(|_| format!("/run/user/{}", unsafe {
            libc_uid()
        }));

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
        .and_then(|output| {
            String::from_utf8(output.stdout).ok()
        })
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
        &serde_json::to_vec(&handshake)
            .map_err(io::Error::other)?,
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

fn main() {
    let args: Vec<String> = env::args().collect();

    if args.len() < 2 || args.len() > 3 {
        eprintln!(
            "Usage: drc rpc-test <application-id> [seconds]"
        );
        std::process::exit(1);
    }

    let app_id = if args[1] == "rpc-test" {
        args.get(2).map(String::as_str)
    } else {
        Some(args[1].as_str())
    };

    let app_id = match app_id {
        Some(id) => id,
        None => {
            eprintln!("Missing application ID");
            std::process::exit(1);
        }
    };

    let seconds = args
        .get(3)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(60);

    if !app_id.chars().all(|c| c.is_ascii_digit())
        || app_id.is_empty()
        || seconds == 0
    {
        eprintln!("Invalid application ID or duration");
        std::process::exit(1);
    }

    if let Err(error) = run(app_id, seconds) {
        eprintln!("[ERROR] {error}");
        std::process::exit(1);
    }
}
