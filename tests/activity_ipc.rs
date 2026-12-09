use serde_json::{Value, json};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BINARY: &str = env!("CARGO_BIN_EXE_discord-rpc-cli");
const APP_ID: &str = "123456789012345678";
const TIMEOUT: Duration = Duration::from_secs(8);
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct MockDiscord {
    dir: PathBuf,
    listener: UnixListener,
}

impl MockDiscord {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "drc-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&dir).unwrap();
        let listener = UnixListener::bind(dir.join("discord-ipc-0")).unwrap();
        listener.set_nonblocking(true).unwrap();
        Self { dir, listener }
    }

    fn spawn_cli(&self, arguments: &[&str]) -> Client {
        Client(
            Command::new(BINARY)
                .args(arguments)
                .env("XDG_RUNTIME_DIR", &self.dir)
                .env_remove("DISCORD_RPC_SOCKET")
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn handshake(&self) -> UnixStream {
        let mut stream = self.receive_handshake();
        send(&mut stream, &json!({"cmd": "DISPATCH", "evt": "READY"}));
        stream
    }

    fn receive_handshake(&self) -> UnixStream {
        self.receive_handshake_for(APP_ID)
    }

    fn receive_handshake_for(&self, app_id: &str) -> UnixStream {
        Self::receive_handshake_on(&self.listener, app_id)
    }

    fn receive_handshake_on(listener: &UnixListener, app_id: &str) -> UnixStream {
        let deadline = Instant::now() + TIMEOUT;
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("Could not accept CLI IPC connection: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(TIMEOUT)).unwrap();
        let (opcode, message) = receive(&mut stream);
        assert_eq!(opcode, 0);
        assert_eq!(message, json!({"v": 1, "client_id": app_id}));
        stream
    }
}

impl Drop for MockDiscord {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct Client(Child);

impl Client {
    fn finish(mut self) -> Output {
        let deadline = Instant::now() + TIMEOUT;
        let status = loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "CLI did not exit");
            thread::sleep(Duration::from_millis(5));
        };

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        self.0
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut stdout)
            .unwrap();
        self.0
            .stderr
            .take()
            .unwrap()
            .read_to_end(&mut stderr)
            .unwrap();
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn receive(stream: &mut UnixStream) -> (u32, Value) {
    let mut header = [0; 8];
    stream.read_exact(&mut header).unwrap();
    let opcode = u32::from_le_bytes(header[..4].try_into().unwrap());
    let length = u32::from_le_bytes(header[4..].try_into().unwrap());
    assert!(length <= 1024 * 1024);
    let mut bytes = vec![0; length as usize];
    stream.read_exact(&mut bytes).unwrap();
    (opcode, serde_json::from_slice(&bytes).unwrap())
}

fn send(stream: &mut UnixStream, message: &Value) {
    let bytes = serde_json::to_vec(message).unwrap();
    stream.write_all(&FRAME.to_le_bytes()).unwrap();
    stream
        .write_all(&u32::try_from(bytes.len()).unwrap().to_le_bytes())
        .unwrap();
    stream.write_all(&bytes).unwrap();
}

fn receive_activity(stream: &mut UnixStream, pid: u32, expected: Value) -> String {
    let (opcode, message) = receive(stream);
    assert_eq!(opcode, FRAME);
    assert_eq!(message["cmd"], "SET_ACTIVITY");
    assert_eq!(message["args"], json!({"pid": pid, "activity": expected}));
    message["nonce"].as_str().unwrap().to_owned()
}

fn acknowledge(stream: &mut UnixStream, nonce: &str) {
    send(stream, &json!({"cmd": "SET_ACTIVITY", "nonce": nonce}));
}

#[test]
fn games_run_publishes_the_catalog_game_and_clears_on_expiry() {
    let discord = MockDiscord::new();
    let client = discord.spawn_cli(&["games", "run", "Grand Theft Auto VI", "2"]);
    let pid = client.0.id();
    let mut stream = discord.receive_handshake_for("1445160676522856458");
    send(&mut stream, &json!({"cmd": "DISPATCH", "evt": "READY"}));

    let (opcode, publication) = receive(&mut stream);
    assert_eq!(opcode, FRAME);
    assert_eq!(publication["cmd"], "SET_ACTIVITY");
    assert_eq!(publication["args"]["pid"], pid);
    let activity = &publication["args"]["activity"];
    let start = activity["timestamps"]["start"].as_u64().unwrap();
    assert_eq!(activity, &json!({"timestamps": {"start": start}}));
    acknowledge(&mut stream, publication["nonce"].as_str().unwrap());

    let clear = receive_activity(&mut stream, pid, Value::Null);
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let output = client.finish();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn games_cycle_publishes_the_next_id_before_closing_the_previous_connection() {
    const OTHER_ID: &str = "1445160676522856458";
    let discord = MockDiscord::new();
    let client = discord.spawn_cli(&["games", "cycle", "--interval", "1", APP_ID, OTHER_ID]);
    let pid = client.0.id();
    let mut first = discord.handshake();
    let first_nonce = receive_cycle_publication(&mut first, pid);
    acknowledge(&mut first, &first_nonce);

    let mut second = discord.receive_handshake_for(OTHER_ID);
    send(&mut second, &json!({"cmd": "DISPATCH", "evt": "READY"}));
    let second_nonce = receive_cycle_publication(&mut second, pid);
    assert_ne!(first_nonce, second_nonce);
    first.set_nonblocking(true).unwrap();
    assert!(
        matches!(first.read(&mut [0]), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    );
    first.set_nonblocking(false).unwrap();

    acknowledge(&mut second, &second_nonce);
    assert_eq!(receive(&mut first).0, CLOSE);
    let clear = receive_activity(&mut second, pid, Value::Null);
    acknowledge(&mut second, &clear);
    assert_eq!(receive(&mut second).0, CLOSE);
    let output = client.finish();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn games_cycle_clears_the_current_activity_if_the_next_id_is_rejected() {
    const OTHER_ID: &str = "1445160676522856458";
    let discord = MockDiscord::new();
    let client = discord.spawn_cli(&["games", "cycle", "--interval", "1", APP_ID, OTHER_ID]);
    let pid = client.0.id();
    let mut first = discord.handshake();
    let first_nonce = receive_cycle_publication(&mut first, pid);
    acknowledge(&mut first, &first_nonce);

    let mut second = discord.receive_handshake_for(OTHER_ID);
    send(&mut second, &json!({"cmd": "DISPATCH", "evt": "READY"}));
    let rejected = receive_cycle_publication(&mut second, pid);
    send(
        &mut second,
        &json!({"cmd": "SET_ACTIVITY", "evt": "ERROR", "data": {"code": 4000}, "nonce": rejected}),
    );
    assert_eq!(receive(&mut second).0, CLOSE);

    let clear = receive_activity(&mut first, pid, Value::Null);
    acknowledge(&mut first, &clear);
    assert_eq!(receive(&mut first).0, CLOSE);

    let output = client.finish();
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains(OTHER_ID));
}

fn receive_cycle_publication(stream: &mut UnixStream, pid: u32) -> String {
    let (opcode, publication) = receive(stream);
    assert_eq!(opcode, FRAME);
    assert_eq!(publication["cmd"], "SET_ACTIVITY");
    assert_eq!(publication["args"]["pid"], pid);
    assert!(publication["args"]["activity"]["timestamps"]["start"].is_u64());
    publication["nonce"].as_str().unwrap().to_owned()
}

#[test]
fn doctor_probes_flatpak_after_a_native_socket_fails_to_send_ready() {
    let discord = MockDiscord::new();
    let native_path = discord.dir.join("discord-ipc-0");
    let flatpak_dir = discord.dir.join("app/com.discordapp.Discord");
    fs::create_dir_all(&flatpak_dir).unwrap();
    let flatpak_path = flatpak_dir.join("discord-ipc-0");
    fs::rename(&native_path, &flatpak_path).unwrap();
    let _stale_native = UnixListener::bind(&native_path).unwrap();

    let doctor = discord.spawn_cli(&["doctor", APP_ID]);
    let mut stream = discord.handshake();
    assert_eq!(receive(&mut stream).0, CLOSE);
    let result = doctor.finish();
    assert!(result.status.success(), "{result:?}");
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains(&format!("[IPC] Connected: {}", flatpak_path.display())));
    assert!(stdout.contains("Discord IPC handshake succeeded"));
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("Timed out waiting for Discord READY")
    );
}

#[test]
fn explicit_socket_disables_discovery() {
    let discord = MockDiscord::new();
    let explicit = discord.dir.join("missing.sock");
    let output = Command::new(BINARY)
        .args(["doctor", APP_ID])
        .env("XDG_RUNTIME_DIR", &discord.dir)
        .env("DISCORD_RPC_SOCKET", &explicit)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains(explicit.to_str().unwrap()));
    assert!(
        matches!(discord.listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    );
}

#[test]
fn finite_session_fails_if_discord_is_unavailable() {
    let discord = MockDiscord::new();
    fs::remove_file(discord.dir.join("discord-ipc-0")).unwrap();
    let output = discord.spawn_cli(&[APP_ID, "1"]).finish();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "Requested activity duration elapsed before Discord acknowledged publication"
        )
    );
}

#[test]
fn finite_session_fails_at_deadline_while_waiting_for_ready() {
    let discord = MockDiscord::new();
    let client = discord.spawn_cli(&[APP_ID, "2"]);
    let mut stream = discord.receive_handshake();
    assert_eq!(receive(&mut stream).0, CLOSE);
    let output = client.finish();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "Requested activity duration elapsed before Discord acknowledged publication"
        )
    );
}

#[test]
fn finite_session_clears_unconfirmed_publication_after_deadline() {
    let discord = MockDiscord::new();
    let client = discord.spawn_cli(&[APP_ID, "2", "--start", "42"]);
    let mut stream = discord.handshake();
    let publication = receive_activity(
        &mut stream,
        client.0.id(),
        json!({"timestamps": {"start": 42}}),
    );
    let clear = receive_activity(&mut stream, client.0.id(), Value::Null);
    assert_ne!(clear, publication);
    acknowledge(&mut stream, &publication);
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let output = client.finish();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(
            "Requested activity duration elapsed before Discord acknowledged publication"
        )
    );
}

#[test]
fn explicit_clear_uses_the_publishing_process_and_waits_for_matching_ack() {
    let discord = MockDiscord::new();
    let client = discord.spawn_cli(&[APP_ID, "30", "--details", "Lobby", "--start", "42"]);
    let pid = client.0.id();
    let mut stream = discord.handshake();
    let first = receive_activity(
        &mut stream,
        pid,
        json!({"details": "Lobby", "timestamps": {"start": 42}}),
    );
    acknowledge(&mut stream, &first);

    let result = Command::new(BINARY)
        .args(["clear", &pid.to_string()])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let clear = receive_activity(&mut stream, pid, Value::Null);
    assert_ne!(first, clear);
    acknowledge(&mut stream, &first);
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let output = client.finish();
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(&format!("ACK: {clear}")), "{stdout}");
    assert_eq!(stdout.matches("[RPC] Activity cleared").count(), 1);
}

#[test]
fn cli_updates_then_clears_on_the_same_connection() {
    let discord = MockDiscord::new();
    let client = discord.spawn_cli(&[
        APP_ID,
        "4",
        "--details",
        "Lobby",
        "--start",
        "42",
        "--update-after",
        "2",
        "--state",
        "Round 1",
        "--start",
        "42",
    ]);
    let pid = client.0.id();
    let mut stream = discord.handshake();
    let initial = receive_activity(
        &mut stream,
        pid,
        json!({"details": "Lobby", "timestamps": {"start": 42}}),
    );
    acknowledge(&mut stream, &initial);

    let update = receive_activity(
        &mut stream,
        pid,
        json!({"state": "Round 1", "timestamps": {"start": 42}}),
    );
    assert_ne!(update, initial);
    acknowledge(&mut stream, &update);

    let clear = receive_activity(&mut stream, pid, Value::Null);
    assert_ne!(clear, initial);
    assert_ne!(clear, update);
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);

    let output = client.finish();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn disconnected_clear_fails_without_republishing_activity() {
    let discord = MockDiscord::new();
    let client = discord.spawn_cli(&[APP_ID, "30", "--details", "Lobby", "--start", "42"]);
    let pid = client.0.id();
    let mut stream = discord.handshake();
    let first = receive_activity(
        &mut stream,
        pid,
        json!({"details": "Lobby", "timestamps": {"start": 42}}),
    );
    acknowledge(&mut stream, &first);
    let result = Command::new(BINARY)
        .args(["clear", &pid.to_string()])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    receive_activity(&mut stream, pid, Value::Null);
    drop(stream);

    let output = client.finish();
    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Could not confirm activity clear"),
        "{stderr}"
    );
    assert!(
        matches!(discord.listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    );
}

#[test]
fn profile_run_loads_toml_and_publishes_to_discord() {
    let discord = MockDiscord::new();
    let config_home = discord.dir.join("config");
    let profiles = config_home.join("discord-rpc-cli/profiles");
    fs::create_dir_all(&profiles).unwrap();
    fs::write(profiles.join("work.toml"), format!(
        "schema_version = 1\napplication_id = '{APP_ID}'\nduration_seconds = 1\n\n[activity]\ndetails = 'Editing'\n[activity.timestamps]\nstart = 42\n",
    )).unwrap();

    let client = Client(
        Command::new(BINARY)
            .args(["profile", "run", "work"])
            .env("XDG_RUNTIME_DIR", &discord.dir)
            .env_remove("DISCORD_RPC_SOCKET")
            .env("XDG_CONFIG_HOME", &config_home)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = client.0.id();
    let mut stream = discord.handshake();
    let publish = receive_activity(
        &mut stream,
        pid,
        json!({"details": "Editing", "timestamps": {"start": 42}}),
    );
    acknowledge(&mut stream, &publish);
    let clear = receive_activity(&mut stream, pid, Value::Null);
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let output = client.finish();
    assert!(output.status.success(), "{output:?}");
}

const WORK_PROFILE: &str = "schema_version = 1\napplication_id = '123456789012345678'\n";

fn config_fixture(discord: &MockDiscord) -> PathBuf {
    let path = discord.dir.join("config/discord-rpc-cli");
    fs::create_dir_all(path.join("profiles")).unwrap();
    path
}

fn config_cli(discord: &MockDiscord, arguments: &[&str]) -> Command {
    let mut command = Command::new(BINARY);
    command
        .args(arguments)
        .env("XDG_CONFIG_HOME", discord.dir.join("config"))
        .env("XDG_RUNTIME_DIR", &discord.dir)
        .env_remove("DISCORD_RPC_SOCKET");
    command
}

#[test]
fn cli_uses_absolute_xdg_and_falls_back_to_home_for_relative_xdg() {
    let discord = MockDiscord::new();
    let xdg = config_fixture(&discord);
    let home = discord.dir.join("home");
    let fallback = home.join(".config/discord-rpc-cli/profiles");
    fs::create_dir_all(&fallback).unwrap();
    fs::write(xdg.join("profiles/xdg.toml"), WORK_PROFILE).unwrap();
    fs::write(fallback.join("home.toml"), WORK_PROFILE).unwrap();

    let absolute = config_cli(&discord, &["profile", "list"])
        .env("HOME", &home)
        .output()
        .unwrap();
    assert!(absolute.status.success(), "{absolute:?}");
    assert_eq!(absolute.stdout, b"xdg\n");

    let relative = config_cli(&discord, &["profile", "list"])
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", "relative")
        .output()
        .unwrap();
    assert!(relative.status.success(), "{relative:?}");
    assert_eq!(relative.stdout, b"home\n");
}

#[test]
fn cli_loads_default_profile_and_publishes_layered_activity() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    fs::write(
        directory.join("config.toml"),
        r#"
schema_version = 1
default_profile = "work"
[defaults]
duration_seconds = 30
[defaults.activity]
details = "Global details"
state = "Global state"
[defaults.activity.timestamps]
start = 42
[[defaults.activity.buttons]]
label = "Global button"
url = "https://example.com"
"#,
    )
    .unwrap();
    fs::write(
        directory.join("profiles/work.toml"),
        format!(
            "{WORK_PROFILE}{}",
            r#"
duration_seconds = 1
[activity]
details = "Profile details"
buttons = []
"#
        ),
    )
    .unwrap();

    let mut command = config_cli(&discord, &["--profile", "--state", "CLI state"]);
    let client = Client(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = client.0.id();
    let mut stream = discord.handshake();
    let set = receive_activity(
        &mut stream,
        pid,
        json!({
            "details": "Profile details",
            "state": "CLI state",
            "timestamps": {"start": 42},
        }),
    );
    acknowledge(&mut stream, &set);
    let clear = receive_activity(&mut stream, pid, Value::Null);
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let output = client.finish();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn cli_reports_configuration_errors_before_opening_ipc() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    let missing_default = config_cli(&discord, &["--profile"]).output().unwrap();
    assert!(!missing_default.status.success(), "{missing_default:?}");
    assert!(
        String::from_utf8_lossy(&missing_default.stderr).contains("No default profile configured")
    );

    let missing_profile = config_cli(&discord, &["profile", "run", "missing"])
        .output()
        .unwrap();
    assert!(!missing_profile.status.success(), "{missing_profile:?}");
    assert!(String::from_utf8_lossy(&missing_profile.stderr).contains("Profile file not found"));

    let path = directory.join("profiles/work.toml");
    let invalid = "schema_version = 1\napplication_id = [";
    fs::write(&path, invalid).unwrap();
    let broken_profile = config_cli(&discord, &["profile", "run", "work"])
        .output()
        .unwrap();
    assert!(!broken_profile.status.success(), "{broken_profile:?}");
    assert!(String::from_utf8_lossy(&broken_profile.stderr).contains("work.toml"));
    assert_eq!(fs::read_to_string(path).unwrap(), invalid);
    assert!(
        matches!(discord.listener.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock)
    );
}

#[test]
fn cli_migrates_config_and_profile_with_backups() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    let cases: [(&[&str], &str, &str); 2] = [
        (
            &["config", "migrate"],
            "config.toml",
            "# Global\ndefault_profile = 'work'\n",
        ),
        (
            &["profile", "migrate", "work"],
            "profiles/work.toml",
            "# Profile\napplication_id = '123'\n",
        ),
    ];
    for (command, file, original) in cases {
        let path = directory.join(file);
        let backup = directory.join(format!("{file}.bak"));
        fs::write(&path, original).unwrap();

        let first = config_cli(&discord, command).output().unwrap();
        assert!(first.status.success(), "{first:?}");
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
        let updated = format!("schema_version = 1\n{original}");
        assert_eq!(fs::read_to_string(&path).unwrap(), updated);

        let second = config_cli(&discord, command).output().unwrap();
        assert!(second.status.success(), "{second:?}");
        assert!(String::from_utf8_lossy(&second.stdout).contains("Already on schema 1"));
        assert_eq!(fs::read_to_string(&path).unwrap(), updated);
        assert_eq!(fs::read_to_string(&backup).unwrap(), original);
    }
}

#[test]
fn cli_rejects_an_invalid_profile_edit_and_keeps_source() {
    use std::os::unix::fs::PermissionsExt;

    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    let path = directory.join("profiles/work.toml");
    fs::write(&path, WORK_PROFILE).unwrap();
    let editor = discord.dir.join("test-editor");
    fs::write(&editor, "#!/bin/sh\nprintf 'invalid = [\\n' > \"$1\"\n").unwrap();
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o700)).unwrap();

    let output = config_cli(&discord, &["profile", "edit", "work"])
        .env("VISUAL", &editor)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(fs::read_to_string(&path).unwrap(), WORK_PROFILE);
    assert_eq!(fs::read_dir(directory.join("profiles")).unwrap().count(), 1);
}

#[test]
fn persistent_profile_reconnects_with_the_latest_activity() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    fs::write(
        directory.join("profiles/work.toml"),
        format!(
            "{WORK_PROFILE}{}",
            r#"
duration_seconds = 1
[activity]
details = "Editing"
[activity.timestamps]
start = 42
"#
        ),
    )
    .unwrap();

    let mut command = config_cli(
        &discord,
        &[
            "profile",
            "run",
            "work",
            "--forever",
            "--update-after",
            "2",
            "--state",
            "Building",
            "--start",
            "42",
        ],
    );
    let client = Client(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = client.0.id();
    let mut first = discord.handshake();
    let publish = receive_activity(
        &mut first,
        pid,
        json!({"details": "Editing", "timestamps": {"start": 42}}),
    );
    acknowledge(&mut first, &publish);

    let latest = json!({"state": "Building", "timestamps": {"start": 42}});
    let update = receive_activity(&mut first, pid, latest.clone());
    acknowledge(&mut first, &update);
    drop(first);

    let mut second = discord.handshake();
    let restored = receive_activity(&mut second, pid, latest);
    assert_ne!(restored, update);
    acknowledge(&mut second, &restored);

    let requested = Command::new(BINARY)
        .args(["clear", &pid.to_string()])
        .output()
        .unwrap();
    assert!(requested.status.success(), "{requested:?}");
    let clear = receive_activity(&mut second, pid, Value::Null);
    acknowledge(&mut second, &clear);
    assert_eq!(receive(&mut second).0, CLOSE);
    let output = client.finish();
    assert!(output.status.success(), "{output:?}");
}

struct BackgroundGuard<'a>(&'a MockDiscord);

impl Drop for BackgroundGuard<'_> {
    fn drop(&mut self) {
        let _ = config_cli(self.0, &["background", "stop"]).output();
    }
}

#[test]
fn background_lifecycle_rejects_duplicate_instances() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    fs::write(
        directory.join("profiles/work.toml"),
        format!(
            "{WORK_PROFILE}{}",
            r#"
[activity]
details = "Editing"
[activity.timestamps]
start = 42
"#
        ),
    )
    .unwrap();

    let launched = config_cli(&discord, &["background", "start", "work"])
        .output()
        .unwrap();
    assert!(launched.status.success(), "{launched:?}");
    let _guard = BackgroundGuard(&discord);
    let status = config_cli(&discord, &["background", "status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let stdout = String::from_utf8_lossy(&status.stdout);
    let pid: u32 = stdout
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Running (PID ")
        .unwrap()
        .strip_suffix(')')
        .unwrap()
        .parse()
        .unwrap();
    let mut stream = discord.handshake();
    let set = receive_activity(
        &mut stream,
        pid,
        json!({"details": "Editing", "timestamps": {"start": 42}}),
    );
    acknowledge(&mut stream, &set);

    let duplicate = config_cli(&discord, &["background", "start", "work"])
        .output()
        .unwrap();
    assert!(!duplicate.status.success(), "{duplicate:?}");
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already running"));

    let mut stop = config_cli(&discord, &["background", "stop"]);
    let client = Client(
        stop.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let clear = receive_activity(&mut stream, pid, Value::Null);
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let stopped = client.finish();
    assert!(stopped.status.success(), "{stopped:?}");
    assert_eq!(stopped.stdout, b"Stopped\n");
    assert!(!discord.dir.join("discord-rpc-cli/pid").exists());
    let log = fs::read_to_string(discord.dir.join("discord-rpc-cli/runtime.log")).unwrap();
    assert!(log.contains("[RPC] Activity cleared"));
}

#[test]
fn background_status_ignores_stale_pid_without_an_instance_lock() {
    let discord = MockDiscord::new();
    let first = config_cli(&discord, &["background", "status"])
        .output()
        .unwrap();
    assert!(first.status.success(), "{first:?}");
    fs::write(discord.dir.join("discord-rpc-cli/pid"), "1 0\n").unwrap();

    let status = config_cli(&discord, &["background", "status"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(status.stdout.starts_with(b"Stopped\n"));
    let status = config_cli(&discord, &["background", "status", "--json"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(status.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap(),
        json!({
            "running": false, "pid": null, "profile": null, "activity": null,
            "log_path": discord.dir.join("discord-rpc-cli/runtime.log")
        })
    );
    let stop = config_cli(&discord, &["background", "stop"])
        .output()
        .unwrap();
    assert!(stop.status.success(), "{stop:?}");
    assert_eq!(stop.stdout, b"Stopped\n");
}

#[test]
fn top_level_restart_restores_profile() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    fs::write(
        directory.join("profiles/work.toml"),
        format!(
            "{WORK_PROFILE}{}",
            r#"
[activity]
details = "Editing"
[activity.timestamps]
start = 42
"#
        ),
    )
    .unwrap();
    fs::write(
        directory.join("profiles/build.toml"),
        format!(
            "{WORK_PROFILE}\n[activity]\ndetails = 'Building'\n[activity.timestamps]\nstart = 42\n"
        ),
    )
    .unwrap();

    let launched = config_cli(&discord, &["start", "work"]).output().unwrap();
    assert!(launched.status.success(), "{launched:?}");
    let _guard = BackgroundGuard(&discord);
    let status = config_cli(&discord, &["status"]).output().unwrap();
    assert!(status.status.success(), "{status:?}");
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(stdout.contains("Profile: work"), "{stdout}");
    let first_pid: u32 = stdout
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Running (PID ")
        .unwrap()
        .strip_suffix(')')
        .unwrap()
        .parse()
        .unwrap();

    let expected = json!({"details": "Editing", "timestamps": {"start": 42}});
    let mut first = discord.handshake();
    let nonce = receive_activity(&mut first, first_pid, expected);
    acknowledge(&mut first, &nonce);

    let invalid = config_cli(&discord, &["restart", "missing"])
        .output()
        .unwrap();
    assert!(!invalid.status.success(), "{invalid:?}");
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("Profile file not found"));
    let unchanged = config_cli(&discord, &["status"]).output().unwrap();
    assert_eq!(unchanged.stdout, status.stdout);

    let update = Client(
        config_cli(&discord, &["control", "UPDATE", "build"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let expected = json!({"details": "Building", "timestamps": {"start": 42}});
    let activity_update = receive_activity(&mut first, first_pid, expected.clone());
    acknowledge(&mut first, &activity_update);
    let updated = update.finish();
    assert!(updated.status.success(), "{updated:?}");

    let mut restart = config_cli(&discord, &["restart"]);
    let client = Client(
        restart
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let clear = receive_activity(&mut first, first_pid, Value::Null);
    acknowledge(&mut first, &clear);
    assert_eq!(receive(&mut first).0, CLOSE);

    let restarted = client.finish();
    assert!(restarted.status.success(), "{restarted:?}");
    let output = String::from_utf8_lossy(&restarted.stdout);
    let new_pid: u32 = output
        .lines()
        .find_map(|line| line.strip_prefix("Started (PID "))
        .unwrap()
        .strip_suffix(')')
        .unwrap()
        .parse()
        .unwrap();
    assert_ne!(first_pid, new_pid);
    let mut second = discord.handshake();
    let restored = receive_activity(&mut second, new_pid, expected);
    acknowledge(&mut second, &restored);

    let mut stop = config_cli(&discord, &["stop"]);
    let client = Client(
        stop.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let clear = receive_activity(&mut second, new_pid, Value::Null);
    acknowledge(&mut second, &clear);
    assert_eq!(receive(&mut second).0, CLOSE);
    let stopped = client.finish();
    assert!(stopped.status.success(), "{stopped:?}");
    assert_eq!(stopped.stdout, b"Stopped\n");
}

#[test]
fn restart_without_a_running_profile_requires_a_name() {
    let discord = MockDiscord::new();
    let restart = config_cli(&discord, &["restart"]).output().unwrap();
    assert!(!restart.status.success(), "{restart:?}");
    assert!(String::from_utf8_lossy(&restart.stderr).contains("No background instance is running"));
    let status = config_cli(&discord, &["status"]).output().unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(status.stdout.starts_with(b"Stopped\n"));
}

#[test]
fn control_socket_updates_and_clears_live_activity() {
    use std::os::unix::fs::PermissionsExt;

    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    for (name, details) in [("work", "Editing"), ("build", "Building")] {
        fs::write(directory.join(format!("profiles/{name}.toml")), format!(
            "{WORK_PROFILE}\n[activity]\ndetails = '{details}'\n[activity.timestamps]\nstart = 42\n",
        )).unwrap();
    }
    let start = config_cli(&discord, &["start", "work"]).output().unwrap();
    assert!(start.status.success(), "{start:?}");
    let _guard = BackgroundGuard(&discord);
    let output = String::from_utf8_lossy(&start.stdout);
    let pid: u32 = output
        .lines()
        .next()
        .unwrap()
        .strip_prefix("Started (PID ")
        .unwrap()
        .strip_suffix(')')
        .unwrap()
        .parse()
        .unwrap();
    let path = discord.dir.join("discord-rpc-cli.sock");
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let mut stream = discord.receive_handshake();
    let status = config_cli(&discord, &["control", "STATUS"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("profile=work activity=pending"));
    let status = config_cli(&discord, &["status", "--json"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(status.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap(),
        json!({
            "running": true, "pid": pid, "profile": "work", "activity": "pending",
            "log_path": discord.dir.join("discord-rpc-cli/runtime.log")
        })
    );
    send(&mut stream, &json!({"cmd": "DISPATCH", "evt": "READY"}));

    let initial = receive_activity(
        &mut stream,
        pid,
        json!({"details": "Editing", "timestamps": {"start": 42}}),
    );
    acknowledge(&mut stream, &initial);

    let list = config_cli(&discord, &["control", "LIST", "PROFILES"])
        .output()
        .unwrap();
    assert!(list.status.success(), "{list:?}");
    assert_eq!(list.stdout, b"build work\n");

    let mut invalid = UnixStream::connect(&path).unwrap();
    invalid.set_read_timeout(Some(TIMEOUT)).unwrap();
    invalid.write_all(&vec![b'X'; 1025]).unwrap();
    let mut reply = String::new();
    BufReader::new(&invalid).read_line(&mut reply).unwrap();
    assert!(reply.starts_with("ERR "), "{reply}");

    let runtime_directory = discord.dir.join("discord-rpc-cli");
    let pid_path = runtime_directory.join("pid");
    let identity = fs::read_to_string(&pid_path).unwrap();
    assert_eq!(identity.split_whitespace().count(), 2);
    // A worker that rewrites its PID record on profile changes would fail here.
    fs::create_dir(runtime_directory.join("pid.pending")).unwrap();

    let build_activity = json!({"details": "Building", "timestamps": {"start": 42}});
    let rejected_update = Client(
        config_cli(&discord, &["control", "UPDATE", "build"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let rejected_nonce = receive_activity(&mut stream, pid, build_activity.clone());
    let rejection = json!({
        "cmd": "SET_ACTIVITY",
        "evt": "ERROR",
        "nonce": rejected_nonce,
        "data": {"code": 4000, "message": "mock activity rejected: secret-echo"}
    });
    send(&mut stream, &rejection);
    let rejected = rejected_update.finish();
    assert!(!rejected.status.success(), "{rejected:?}");
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(stderr.contains("Discord RPC error: code 4000"));
    assert!(!stderr.contains("secret-echo"));
    let status = config_cli(&discord, &["control", "STATUS"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("profile=work activity=active"));

    let mut update = config_cli(&discord, &["control", "UPDATE", "build"]);
    let update = Client(
        update
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let nonce = receive_activity(&mut stream, pid, build_activity);
    let status = config_cli(&discord, &["control", "STATUS"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("profile=work activity=active"));
    send(&mut stream, &rejection);
    acknowledge(&mut stream, &nonce);
    let result = update.finish();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(result.stdout, b"Updated\n");

    let status = config_cli(&discord, &["status"]).output().unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("Profile: build"));

    let mut clear = config_cli(&discord, &["control", "CLEAR"]);
    let clear = Client(
        clear
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let nonce = receive_activity(&mut stream, pid, Value::Null);
    acknowledge(&mut stream, &nonce);
    assert!(clear.finish().status.success());
    let status = config_cli(&discord, &["control", "STATUS"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("profile=build activity=cleared"));

    let restart = config_cli(&discord, &["control", "START", "work"])
        .output()
        .unwrap();
    assert!(restart.status.success(), "{restart:?}");
    assert_eq!(fs::read_to_string(&pid_path).unwrap(), identity);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let mut next = discord.handshake();
    let nonce = receive_activity(
        &mut next,
        pid,
        json!({"details": "Editing", "timestamps": {"start": 42}}),
    );
    acknowledge(&mut next, &nonce);

    let mut stop = config_cli(&discord, &["control", "STOP"]);
    let stop = Client(
        stop.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let nonce = receive_activity(&mut next, pid, Value::Null);
    acknowledge(&mut next, &nonce);
    assert_eq!(receive(&mut next).0, CLOSE);
    assert!(stop.finish().status.success());
}

#[test]
fn background_clear_remains_pending_until_a_matching_ack() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    fs::write(
        directory.join("profiles/work.toml"),
        format!("{WORK_PROFILE}\n[activity.timestamps]\nstart = 42\n"),
    )
    .unwrap();

    let launched = config_cli(&discord, &["start", "work"]).output().unwrap();
    assert!(launched.status.success(), "{launched:?}");
    let _guard = BackgroundGuard(&discord);
    let record = fs::read_to_string(discord.dir.join("discord-rpc-cli/pid")).unwrap();
    let pid: u32 = record.split_whitespace().next().unwrap().parse().unwrap();

    let mut stream = discord.handshake();
    let published = receive_activity(&mut stream, pid, json!({"timestamps": {"start": 42}}));
    acknowledge(&mut stream, &published);

    let first = config_cli(&discord, &["control", "CLEAR"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let unacknowledged = receive_activity(&mut stream, pid, Value::Null);
    // The CLI's normal RPC timeout exceeds Client::finish's test deadline.
    let timed_out = first.wait_with_output().unwrap();
    assert!(!timed_out.status.success(), "{timed_out:?}");
    assert!(String::from_utf8_lossy(&timed_out.stderr).contains("acknowledgement timed out"));

    let status = config_cli(&discord, &["control", "STATUS"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    assert!(String::from_utf8_lossy(&status.stdout).contains("activity=clear-pending"));

    let retry = Client(
        config_cli(&discord, &["control", "CLEAR"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let retry_nonce = receive_activity(&mut stream, pid, Value::Null);
    assert_ne!(retry_nonce, unacknowledged);
    acknowledge(&mut stream, &unacknowledged);
    drop(stream);
    let disconnected = retry.finish();
    assert!(!disconnected.status.success(), "{disconnected:?}");
    assert!(
        String::from_utf8_lossy(&disconnected.stderr).contains("Could not confirm activity clear")
    );

    let mut reconnected = discord.handshake();
    let confirmed = receive_activity(&mut reconnected, pid, Value::Null);
    assert_ne!(confirmed, retry_nonce);
    acknowledge(&mut reconnected, &confirmed);

    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = config_cli(&discord, &["control", "STATUS"])
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        let stdout = String::from_utf8_lossy(&status.stdout);
        if stdout.contains("activity=cleared") {
            break;
        }
        assert!(Instant::now() < deadline, "{stdout}");
    }

    let stopped = config_cli(&discord, &["control", "STOP"]).output().unwrap();
    assert!(stopped.status.success(), "{stopped:?}");
    assert_eq!(receive(&mut reconnected).0, CLOSE);
}

#[test]
fn background_stop_interrupts_the_ready_wait() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    fs::write(directory.join("profiles/work.toml"), WORK_PROFILE).unwrap();
    let start = config_cli(&discord, &["start", "work"]).output().unwrap();
    assert!(start.status.success(), "{start:?}");
    let _guard = BackgroundGuard(&discord);
    let mut stream = discord.receive_handshake();

    let stop = Client(
        config_cli(&discord, &["control", "STOP"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    assert_eq!(receive(&mut stream).0, CLOSE);
    let stopped = stop.finish();
    assert!(stopped.status.success(), "{stopped:?}");
}

#[test]
fn background_stop_clears_activity_without_waiting_for_update_ack() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    for profile in ["work", "build"] {
        fs::write(
            directory.join(format!("profiles/{profile}.toml")),
            WORK_PROFILE,
        )
        .unwrap();
    }
    let start = config_cli(&discord, &["start", "work"]).output().unwrap();
    assert!(start.status.success(), "{start:?}");
    let _guard = BackgroundGuard(&discord);
    let mut stream = discord.handshake();
    let (_, initial) = receive(&mut stream);
    let pid = initial["args"]["pid"].as_u64().unwrap().try_into().unwrap();
    acknowledge(&mut stream, initial["nonce"].as_str().unwrap());

    let update = Client(
        config_cli(&discord, &["control", "UPDATE", "build"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let (_, unconfirmed) = receive(&mut stream);
    assert_eq!(unconfirmed["cmd"], "SET_ACTIVITY");
    let stop = Client(
        config_cli(&discord, &["control", "STOP"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let clear = receive_activity(&mut stream, pid, Value::Null);
    acknowledge(&mut stream, unconfirmed["nonce"].as_str().unwrap());
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let updated = update.finish();
    assert!(!updated.status.success(), "{updated:?}");
    let stopped = stop.finish();
    assert!(stopped.status.success(), "{stopped:?}");
}

#[test]
fn background_timer_survives_update_and_reconnect_but_restarts_with_session() {
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    fs::write(directory.join("profiles/work.toml"), WORK_PROFILE).unwrap();
    let start = config_cli(&discord, &["start", "work"]).output().unwrap();
    assert!(start.status.success(), "{start:?}");
    let _guard = BackgroundGuard(&discord);
    let mut stream = discord.handshake();
    let (_, initial) = receive(&mut stream);
    let pid = initial["args"]["pid"].as_u64().unwrap().try_into().unwrap();
    let started = initial["args"]["activity"]["timestamps"]["start"]
        .as_u64()
        .unwrap();
    let expected = json!({"timestamps": {"start": started}});
    acknowledge(&mut stream, initial["nonce"].as_str().unwrap());

    let deadline = Instant::now() + TIMEOUT;
    while SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        <= started
    {
        assert!(Instant::now() < deadline, "wall clock did not advance");
        thread::sleep(Duration::from_millis(10));
    }
    let update = Client(
        config_cli(&discord, &["control", "UPDATE", "work"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let nonce = receive_activity(&mut stream, pid, expected.clone());
    acknowledge(&mut stream, &nonce);
    assert!(update.finish().status.success());
    drop(stream);

    let mut reconnected = discord.handshake();
    let nonce = receive_activity(&mut reconnected, pid, expected);
    acknowledge(&mut reconnected, &nonce);
    let restart = Client(
        config_cli(&discord, &["control", "RESTART"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let clear = receive_activity(&mut reconnected, pid, Value::Null);
    acknowledge(&mut reconnected, &clear);
    assert_eq!(receive(&mut reconnected).0, CLOSE);
    assert!(restart.finish().status.success());

    let mut restarted = discord.handshake();
    let (_, activity) = receive(&mut restarted);
    assert_eq!(activity["cmd"], "SET_ACTIVITY");
    assert_eq!(activity["args"]["pid"], pid);
    assert!(
        activity["args"]["activity"]["timestamps"]["start"]
            .as_u64()
            .unwrap()
            > started
    );
    acknowledge(&mut restarted, activity["nonce"].as_str().unwrap());

    let stop = Client(
        config_cli(&discord, &["control", "STOP"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let clear = receive_activity(&mut restarted, pid, Value::Null);
    acknowledge(&mut restarted, &clear);
    assert_eq!(receive(&mut restarted).0, CLOSE);
    assert!(stop.finish().status.success());
}

#[test]
fn switch_confirms_same_application_and_queues_a_new_application() {
    const OTHER_APP_ID: &str = "987654321098765432";
    let discord = MockDiscord::new();
    let directory = config_fixture(&discord);
    fs::write(directory.join("profiles/work.toml"), WORK_PROFILE).unwrap();
    fs::write(
        directory.join("profiles/build.toml"),
        format!("{WORK_PROFILE}\n[activity]\ndetails = 'Building'\n"),
    )
    .unwrap();
    fs::write(
        directory.join("profiles/game.toml"),
        format!("schema_version = 1\napplication_id = '{OTHER_APP_ID}'\n[activity.timer]\nmode = 'none'\n"),
    )
    .unwrap();
    let spawn = |arguments: &[&str]| {
        Client(
            config_cli(&discord, arguments)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };

    let started = config_cli(&discord, &["start", "work"]).output().unwrap();
    assert!(started.status.success(), "{started:?}");
    let _guard = BackgroundGuard(&discord);
    let mut stream = discord.handshake();
    let (_, initial) = receive(&mut stream);
    let pid = initial["args"]["pid"].as_u64().unwrap().try_into().unwrap();
    let started_at = initial["args"]["activity"]["timestamps"]["start"]
        .as_u64()
        .unwrap();
    acknowledge(&mut stream, initial["nonce"].as_str().unwrap());

    let same = spawn(&["control", "SWITCH", "build"]);
    let nonce = receive_activity(
        &mut stream,
        pid,
        json!({"details": "Building", "timestamps": {"start": started_at}}),
    );
    acknowledge(&mut stream, &nonce);
    let same = same.finish();
    assert!(same.status.success(), "{same:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&same.stdout).unwrap(),
        json!({"profile": "build", "state": "confirmed"})
    );

    let changed = spawn(&["switch", "game", "--json"]);
    let clear = receive_activity(&mut stream, pid, Value::Null);
    acknowledge(&mut stream, &clear);
    assert_eq!(receive(&mut stream).0, CLOSE);
    let changed = changed.finish();
    assert!(changed.status.success(), "{changed:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&changed.stdout).unwrap(),
        json!({"profile": "game", "state": "queued"})
    );

    let mut next = discord.receive_handshake_for(OTHER_APP_ID);
    send(&mut next, &json!({"cmd": "DISPATCH", "evt": "READY"}));
    let activity = receive_activity(&mut next, pid, json!({}));
    acknowledge(&mut next, &activity);

    let path = discord.dir.join("discord-ipc-0");
    fs::remove_file(&path).unwrap();
    drop(next);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let status = spawn(&["status", "--json"]).finish();
        assert!(status.status.success(), "{status:?}");
        let status: Value = serde_json::from_slice(&status.stdout).unwrap();
        if status["activity"] == "pending" {
            break;
        }
        assert!(Instant::now() < deadline, "{status}");
    }
    let offline = spawn(&["switch", "work", "--json"]).finish();
    assert!(offline.status.success(), "{offline:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&offline.stdout).unwrap(),
        json!({"profile": "work", "state": "queued"})
    );

    let listener = UnixListener::bind(&path).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut previous = MockDiscord::receive_handshake_on(&listener, OTHER_APP_ID);
    send(&mut previous, &json!({"cmd": "DISPATCH", "evt": "READY"}));
    let clear = receive_activity(&mut previous, pid, Value::Null);
    acknowledge(&mut previous, &clear);
    assert_eq!(receive(&mut previous).0, CLOSE);

    let mut next = MockDiscord::receive_handshake_on(&listener, APP_ID);
    send(&mut next, &json!({"cmd": "DISPATCH", "evt": "READY"}));
    let (_, activity) = receive(&mut next);
    assert_eq!(activity["cmd"], "SET_ACTIVITY");
    assert_eq!(activity["args"]["pid"], pid);
    assert!(activity["args"]["activity"]["timestamps"]["start"].is_u64());
    acknowledge(&mut next, activity["nonce"].as_str().unwrap());

    let stop = spawn(&["control", "STOP"]);
    let clear = receive_activity(&mut next, pid, Value::Null);
    acknowledge(&mut next, &clear);
    assert_eq!(receive(&mut next).0, CLOSE);
    assert!(stop.finish().status.success());
}
