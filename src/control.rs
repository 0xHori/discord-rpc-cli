use crate::{
    CliOptions, INTERRUPTED, POLL_INTERVAL, ReaderEvent, SESSION_NONCE, background,
    build_activity_payload, config, is_retryable_error, retry_delay, send_activity_and_wait,
    wait_until, with_discord_connection,
};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_REQUEST: usize = 1024;
const MAX_RESPONSE: u64 = 65_536;
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(20);

enum Operation {
    Start(String),
    Stop,
    Restart(Option<String>),
    Status,
    GetProfile,
    Update(String),
    Switch(String),
    Clear,
    ListProfiles,
}

struct Request {
    operation: Operation,
    reply: mpsc::Sender<io::Result<String>>,
    deadline: Instant,
    claimed: Arc<AtomicBool>,
}

struct PendingReply {
    stream: UnixStream,
    result: mpsc::Receiver<io::Result<String>>,
    deadline: Instant,
    claimed: Arc<AtomicBool>,
}

impl PendingReply {
    fn poll(&self, stopping: bool) -> Option<io::Result<String>> {
        match self.result.try_recv() {
            Ok(result) => return Some(result),
            Err(mpsc::TryRecvError::Empty) if !stopping && Instant::now() < self.deadline => {
                return None;
            }
            Err(_) => {}
        }

        // Either the worker starts the request or the listener cancels it.
        let started = self.claimed.swap(true, Ordering::AcqRel);
        let message = if started {
            "Control command outcome unknown; check STATUS before retrying"
        } else if stopping {
            "Background worker stopped before executing the control command"
        } else {
            "Control command expired before execution"
        };
        Some(Err(io::Error::other(message)))
    }
}

enum Flow {
    Continue,
    Reconnect,
    Stop,
}

#[derive(Clone, Copy)]
enum ActivityState {
    Pending,
    PublicationAttempted,
    Active,
    ClearPending,
    Cleared,
}

impl ActivityState {
    fn wants_activity(self) -> bool {
        matches!(
            self,
            Self::Pending | Self::PublicationAttempted | Self::Active
        )
    }

    fn needs_connection(self) -> bool {
        !matches!(self, Self::Cleared)
    }

    fn status(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Pending | Self::PublicationAttempted => "pending",
            Self::ClearPending => "clear-pending",
            Self::Cleared => "cleared",
        }
    }
}

struct RuntimeStatus {
    profile: String,
    activity: ActivityState,
}

struct Runtime<'a> {
    status: &'a Mutex<RuntimeStatus>,
    options: CliOptions,
    started: u64,
    pending_switch: Option<(String, CliOptions)>,
}

struct Discord<'a> {
    writer: &'a Arc<Mutex<UnixStream>>,
    rx: &'a mpsc::Receiver<ReaderEvent>,
}

impl Discord<'_> {
    fn publish(&self, activity: Option<serde_json::Value>, interruptible: bool) -> io::Result<()> {
        let id = SESSION_NONCE.fetch_add(1, Ordering::Relaxed);
        let nonce = format!("drc-control-{}-{id}", std::process::id());
        send_activity_and_wait(self.writer, self.rx, &nonce, activity, None, interruptible)
    }
}

pub(super) fn command(args: &[String]) -> io::Result<()> {
    let line = args.join(" ");
    parse_operation(&line)?;
    let stream = UnixStream::connect(socket_path(&background::runtime_directory()?))?;
    println!("{}", send_request(stream, &line)?);
    Ok(())
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum SwitchState {
    Confirmed,
    Queued,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct SwitchReceipt {
    profile: String,
    state: SwitchState,
}

pub(super) fn switch_command(args: &[String]) -> io::Result<()> {
    let (profile, json) = match args {
        [profile] => (profile, false),
        [profile, flag] if flag == "--json" => (profile, true),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Usage: discord-rpc-cli switch PROFILE [--json]",
            ));
        }
    };
    config::validate_profile_name(profile)?;
    let stream = UnixStream::connect(socket_path(&background::runtime_directory()?))?;
    let response = send_request(stream, &format!("SWITCH {profile}"))?;
    let receipt: SwitchReceipt = serde_json::from_str(&response)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid switch response"))?;
    if json {
        println!("{response}");
    } else {
        match receipt.state {
            SwitchState::Confirmed => {
                println!("Switched to {} (confirmed by Discord)", receipt.profile)
            }
            SwitchState::Queued => println!("Switch to {} queued", receipt.profile),
        }
    }
    Ok(())
}

pub(super) fn current_profile(directory: &Path, pid: u32) -> io::Result<String> {
    send_request(verified_control_stream(directory, pid)?, "GET PROFILE")
}

pub(super) struct ActivityStatus {
    pub profile: String,
    pub activity: &'static str,
}

pub(super) fn activity_status(directory: &Path, pid: u32) -> io::Result<ActivityStatus> {
    let response = send_request(verified_control_stream(directory, pid)?, "STATUS")?;
    parse_activity_status(&response, pid)
}

fn parse_activity_status(response: &str, pid: u32) -> io::Result<ActivityStatus> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "Invalid worker status response");
    let mut fields = response.split_ascii_whitespace();
    if fields
        .next()
        .and_then(|field| field.strip_prefix("pid="))
        .and_then(|value| value.parse::<u32>().ok())
        != Some(pid)
    {
        return Err(invalid());
    }
    let profile = fields
        .next()
        .and_then(|field| field.strip_prefix("profile="))
        .filter(|profile| !profile.is_empty())
        .ok_or_else(invalid)?;
    let activity = match fields.next() {
        Some("activity=pending") => "pending",
        Some("activity=active") => "active",
        Some("activity=clear-pending") => "clear-pending",
        Some("activity=cleared") => "cleared",
        _ => return Err(invalid()),
    };
    if fields.next().is_some() {
        return Err(invalid());
    }
    Ok(ActivityStatus {
        profile: profile.to_owned(),
        activity,
    })
}

fn verified_control_stream(directory: &Path, pid: u32) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(socket_path(directory))?;
    let peer = peer_credentials(&stream)?;
    if peer.uid != effective_uid() || u32::try_from(peer.pid).ok() != Some(pid) {
        return Err(io::Error::other(
            "Control socket does not belong to the recorded background process",
        ));
    }
    Ok(stream)
}

fn send_request(mut stream: UnixStream, line: &str) -> io::Result<String> {
    stream.set_read_timeout(Some(RESPONSE_TIMEOUT + Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    writeln!(stream, "{line}")?;
    let mut response = String::new();
    stream
        .take(MAX_RESPONSE + 1)
        .read_to_string(&mut response)?;
    if response.len() as u64 > MAX_RESPONSE {
        return Err(io::Error::other("Control response is too large"));
    }
    let response = response.trim_end_matches('\n');
    if let Some(message) = response.strip_prefix("OK ") {
        Ok(message.to_owned())
    } else {
        Err(io::Error::other(
            response
                .strip_prefix("ERR ")
                .unwrap_or("Invalid control response"),
        ))
    }
}

pub(super) struct Server {
    path: PathBuf,
    status: Arc<Mutex<RuntimeStatus>>,
    requests: mpsc::Receiver<Request>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Server {
    pub(super) fn bind(directory: &Path, profile: String) -> io::Result<Self> {
        let path = socket_path(directory);
        let listener = bind_listener(&path)?;
        if let Err(error) = fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
            .and_then(|()| listener.set_nonblocking(true))
        {
            let _ = fs::remove_file(&path);
            return Err(error);
        }

        let (sender, requests) = mpsc::sync_channel(1);
        let status = Arc::new(Mutex::new(RuntimeStatus {
            profile,
            activity: ActivityState::Pending,
        }));
        let listener_status = Arc::clone(&status);
        let stopping = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stopping);
        let worker = thread::spawn(move || {
            let mut pending: Option<PendingReply> = None;
            let mut stop_reply: Option<UnixStream> = None;
            loop {
                let stopping = flag.load(Ordering::Acquire);
                if let Some(result) = pending.as_ref().and_then(|reply| reply.poll(stopping)) {
                    let mut reply = pending.take().expect("polled a pending response");
                    let _ = write_response(&mut reply.stream, result);
                }
                if stopping {
                    if let Some(mut stream) = stop_reply.take() {
                        let activity = listener_status
                            .lock()
                            .expect("status mutex poisoned")
                            .activity;
                        let result = match activity {
                            ActivityState::Pending | ActivityState::Cleared => {
                                Ok("Stopping".into())
                            }
                            _ => Err(io::Error::other(
                                "Background worker stopped, but Discord did not confirm activity clear",
                            )),
                        };
                        let _ = write_response(&mut stream, result);
                    }
                    break;
                }

                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = serve(
                            stream,
                            &sender,
                            &listener_status,
                            &mut pending,
                            &mut stop_reply,
                        );
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(POLL_INTERVAL)
                    }
                    Err(error) => {
                        eprintln!("[Control] {error}");
                        break;
                    }
                }
            }
        });
        Ok(Self {
            path,
            status,
            requests,
            stopping,
            worker: Some(worker),
        })
    }

    pub(super) fn run(&self, options: CliOptions) -> io::Result<()> {
        let mut runtime = Runtime {
            status: &self.status,
            options,
            started: session_start_timestamp()?,
            pending_switch: None,
        };
        let mut next_connect = Instant::now();
        let mut retries = 0u32;

        while !INTERRUPTED.load(Ordering::SeqCst) {
            if runtime.activity().needs_connection() && Instant::now() >= next_connect {
                let app_id = runtime.options.app_id.clone();
                let result = with_discord_connection(&app_id, None, |writer, rx| {
                    let discord = Discord { writer, rx };
                    if !INTERRUPTED.load(Ordering::SeqCst) {
                        match runtime.sync_activity(&discord) {
                            Ok(Flow::Reconnect) => return Ok(Flow::Reconnect),
                            Ok(_) => {}
                            Err(error)
                                if error.kind() == io::ErrorKind::Interrupted
                                    && INTERRUPTED.load(Ordering::SeqCst) => {}
                            Err(error) => return Err(error),
                        }
                    }
                    retries = 0;
                    let result = self.live(&mut runtime, &discord);
                    let mut status = runtime.status();
                    if matches!(status.activity, ActivityState::Active) {
                        status.activity = ActivityState::PublicationAttempted;
                    }
                    result
                });
                match result {
                    Ok(Flow::Stop) => return Ok(()),
                    Ok(Flow::Continue | Flow::Reconnect) => {
                        next_connect = Instant::now();
                        continue;
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::Interrupted
                            && INTERRUPTED.load(Ordering::SeqCst) =>
                    {
                        return Ok(());
                    }
                    Err(error) if is_retryable_error(error.kind()) => {
                        if INTERRUPTED.load(Ordering::SeqCst) {
                            return Ok(());
                        }
                        if !runtime.activity().needs_connection() {
                            continue;
                        }
                        let delay = retry_delay(retries);
                        retries = retries.saturating_add(1);
                        next_connect = Instant::now() + delay;
                        eprintln!(
                            "[RPC] Connection lost: {error}; retry in {:.2} seconds",
                            delay.as_secs_f64()
                        );
                    }
                    Err(error) => return Err(error),
                }
            }

            let delay = if runtime.activity().needs_connection() {
                next_connect
                    .saturating_duration_since(Instant::now())
                    .min(POLL_INTERVAL)
            } else {
                POLL_INTERVAL
            };
            match self.requests.recv_timeout(delay) {
                Ok(request) => match runtime.handle(request, None) {
                    Flow::Stop => return Ok(()),
                    Flow::Reconnect => {
                        next_connect = Instant::now();
                        retries = 0;
                    }
                    Flow::Continue => {}
                },
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("Control listener stopped"));
                }
            }
        }
        Ok(())
    }

    fn live(&self, runtime: &mut Runtime, discord: &Discord<'_>) -> io::Result<Flow> {
        loop {
            if INTERRUPTED.load(Ordering::SeqCst) {
                runtime.clear(Some(discord))?;
                return Ok(Flow::Stop);
            }
            if let Ok(request) = self.requests.try_recv() {
                match runtime.handle(request, Some(discord)) {
                    Flow::Continue => {}
                    flow => return Ok(flow),
                }
            }
            wait_until(discord.rx, Some(Instant::now() + POLL_INTERVAL), || false)?;
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        let _ = fs::remove_file(&self.path);
    }
}

impl Runtime<'_> {
    fn status(&self) -> MutexGuard<'_, RuntimeStatus> {
        self.status.lock().expect("status mutex poisoned")
    }

    fn activity(&self) -> ActivityState {
        self.status().activity
    }

    fn sync_activity(&mut self, discord: &Discord<'_>) -> io::Result<Flow> {
        match self.activity() {
            ActivityState::Pending
            | ActivityState::PublicationAttempted
            | ActivityState::Active => {
                self.status().activity = ActivityState::PublicationAttempted;
                discord.publish(
                    Some(build_activity_payload(self.started, &self.options.activity)),
                    true,
                )?;
                self.status().activity = ActivityState::Active;
                println!("[RPC] Activity acknowledged");
            }
            ActivityState::ClearPending => {
                self.clear(Some(discord))?;
                if let Some((profile, options)) = self.pending_switch.take() {
                    self.start_profile(profile, options)?;
                    return Ok(Flow::Reconnect);
                }
            }
            ActivityState::Cleared => {}
        }
        Ok(Flow::Continue)
    }

    fn handle(&mut self, request: Request, discord: Option<&Discord<'_>>) -> Flow {
        if INTERRUPTED.load(Ordering::SeqCst) {
            let _ = request.reply.send(Err(io::Error::other(
                "Background worker stopped before executing the control command",
            )));
            return Flow::Continue;
        }
        if request.claimed.swap(true, Ordering::AcqRel) || Instant::now() >= request.deadline {
            let _ = request.reply.send(Err(io::Error::other(
                "Control command expired before execution",
            )));
            return Flow::Continue;
        }

        let (result, flow) = match request.operation {
            Operation::Clear => {
                self.pending_switch = None;
                (
                    self.clear(discord).map(|()| match self.activity() {
                        ActivityState::ClearPending => "Clear queued".into(),
                        _ => "Cleared".into(),
                    }),
                    Flow::Continue,
                )
            }
            Operation::ListProfiles => (
                config::profile_names().map(|names| names.join(" ")),
                Flow::Continue,
            ),
            Operation::Update(profile) => (self.update(profile, discord), Flow::Continue),
            Operation::Switch(profile) => self.switch(profile, discord),
            Operation::Start(_) if self.activity().wants_activity() => (
                Err(io::Error::other("An activity is already active or pending")),
                Flow::Continue,
            ),
            Operation::Start(profile) | Operation::Restart(Some(profile)) => {
                self.replace(profile, discord)
            }
            Operation::Restart(None) => {
                let profile = self.status().profile.clone();
                self.replace(profile, discord)
            }
            Operation::Status | Operation::GetProfile | Operation::Stop => {
                unreachable!("status queries and STOP are handled by the listener")
            }
        };
        let _ = request.reply.send(result);
        flow
    }

    fn clear(&mut self, discord: Option<&Discord<'_>>) -> io::Result<()> {
        match self.activity() {
            ActivityState::Pending | ActivityState::Cleared => {
                self.status().activity = ActivityState::Cleared;
            }
            ActivityState::PublicationAttempted
            | ActivityState::Active
            | ActivityState::ClearPending => {
                self.status().activity = ActivityState::ClearPending;
                if let Some(discord) = discord {
                    let interruptible = !INTERRUPTED.load(Ordering::SeqCst);
                    discord.publish(None, interruptible).map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!("Could not confirm activity clear: {error}"),
                        )
                    })?;
                    self.status().activity = ActivityState::Cleared;
                    println!("[RPC] Activity cleared");
                }
            }
        }
        Ok(())
    }

    fn update(&mut self, profile: String, discord: Option<&Discord<'_>>) -> io::Result<String> {
        if !self.activity().wants_activity() {
            return Err(io::Error::other("No active or pending activity; use START"));
        }
        let options = config::load_named_profile(&profile)?;
        if options.app_id != self.options.app_id {
            return Err(io::Error::other(
                "UPDATE requires the same application ID; use RESTART",
            ));
        }
        self.apply_update(profile, options, discord)?;
        Ok(if discord.is_some() {
            "Updated".into()
        } else {
            "Update queued".into()
        })
    }

    fn apply_update(
        &mut self,
        profile: String,
        options: CliOptions,
        discord: Option<&Discord<'_>>,
    ) -> io::Result<()> {
        if let Some(discord) = discord {
            discord.publish(
                Some(build_activity_payload(self.started, &options.activity)),
                true,
            )?;
        }
        self.options = options;
        self.status().profile = profile;
        Ok(())
    }

    fn switch(
        &mut self,
        profile: String,
        discord: Option<&Discord<'_>>,
    ) -> (io::Result<String>, Flow) {
        let options = match config::load_named_profile(&profile) {
            Ok(options) => options,
            Err(error) => return (Err(error), Flow::Continue),
        };
        let (result, state, flow) =
            if self.activity().wants_activity() && self.options.app_id == options.app_id {
                let state = if discord.is_some() {
                    SwitchState::Confirmed
                } else {
                    SwitchState::Queued
                };
                (
                    self.apply_update(profile.clone(), options, discord),
                    state,
                    Flow::Continue,
                )
            } else if discord.is_none()
                && matches!(
                    self.activity(),
                    ActivityState::PublicationAttempted | ActivityState::ClearPending
                )
            {
                self.status().activity = ActivityState::ClearPending;
                self.pending_switch = Some((profile.clone(), options));
                (Ok(()), SwitchState::Queued, Flow::Reconnect)
            } else {
                (
                    self.replace_with(profile.clone(), options, discord),
                    SwitchState::Queued,
                    Flow::Reconnect,
                )
            };
        if let Err(error) = result {
            return (Err(error), Flow::Continue);
        }
        (
            serde_json::to_string(&SwitchReceipt { profile, state }).map_err(io::Error::other),
            flow,
        )
    }

    fn replace(
        &mut self,
        profile: String,
        discord: Option<&Discord<'_>>,
    ) -> (io::Result<String>, Flow) {
        let result = config::load_named_profile(&profile)
            .and_then(|options| self.replace_with(profile, options, discord))
            .map(|()| "Start queued".into());
        let flow = if result.is_ok() {
            Flow::Reconnect
        } else {
            Flow::Continue
        };
        (result, flow)
    }

    fn replace_with(
        &mut self,
        profile: String,
        options: CliOptions,
        discord: Option<&Discord<'_>>,
    ) -> io::Result<()> {
        self.clear(discord)?;
        if matches!(self.activity(), ActivityState::ClearPending) {
            return Err(io::Error::other(
                "Previous activity clear is queued; try again after it is confirmed",
            ));
        }
        self.start_profile(profile, options)
    }

    fn start_profile(&mut self, profile: String, options: CliOptions) -> io::Result<()> {
        self.started = session_start_timestamp()?;
        self.pending_switch = None;
        self.options = options;
        let mut status = self.status();
        status.profile = profile;
        status.activity = ActivityState::Pending;
        Ok(())
    }
}

fn session_start_timestamp() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(io::Error::other)
}

fn socket_path(directory: &Path) -> PathBuf {
    directory.with_extension("sock")
}

fn bind_listener(path: &Path) -> io::Result<UnixListener> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if !metadata.file_type().is_socket() || metadata.uid() != effective_uid() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Control socket path is occupied",
            ));
        }
        match UnixStream::connect(path) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Control socket is already active",
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                fs::remove_file(path)?
            }
            Err(error) => return Err(error),
        }
    }
    UnixListener::bind(path)
}

fn parse_operation(line: &str) -> io::Result<Operation> {
    if line.len() >= MAX_REQUEST || line.contains(['\n', '\r', '\0']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Invalid control request",
        ));
    }
    let words: Vec<_> = line.split_ascii_whitespace().collect();
    match words.as_slice() {
        ["START", profile] => Ok(Operation::Start((*profile).into())),
        ["STOP"] => Ok(Operation::Stop),
        ["RESTART"] => Ok(Operation::Restart(None)),
        ["RESTART", profile] => Ok(Operation::Restart(Some((*profile).into()))),
        ["STATUS"] => Ok(Operation::Status),
        ["GET", "PROFILE"] => Ok(Operation::GetProfile),
        ["UPDATE", profile] => Ok(Operation::Update((*profile).into())),
        ["SWITCH", profile] => Ok(Operation::Switch((*profile).into())),
        ["CLEAR"] => Ok(Operation::Clear),
        ["LIST", "PROFILES"] => Ok(Operation::ListProfiles),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Unknown control command or incorrect arguments",
        )),
    }
}

fn serve(
    mut stream: UnixStream,
    sender: &mpsc::SyncSender<Request>,
    status: &Mutex<RuntimeStatus>,
    pending: &mut Option<PendingReply>,
    stop_reply: &mut Option<UnixStream>,
) -> io::Result<()> {
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    if peer_credentials(&stream)?.uid != effective_uid() {
        return writeln!(stream, "ERR Unauthorized peer");
    }
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    let operation = match read_request(&stream) {
        Ok(operation) => operation,
        Err(error) => return write_response(&mut stream, Err(error)),
    };
    let result = match operation {
        Operation::Status => {
            let status = status.lock().expect("status mutex poisoned");
            Ok(format!(
                "pid={} profile={} activity={}",
                std::process::id(),
                status.profile,
                status.activity.status()
            ))
        }
        Operation::GetProfile => Ok(status
            .lock()
            .expect("status mutex poisoned")
            .profile
            .clone()),
        Operation::Stop if stop_reply.is_some() => {
            Err(io::Error::other("Background worker is already stopping"))
        }
        Operation::Stop => {
            *stop_reply = Some(stream);
            INTERRUPTED.store(true, Ordering::SeqCst);
            return Ok(());
        }
        _ if INTERRUPTED.load(Ordering::SeqCst) => {
            Err(io::Error::other("Background worker is stopping"))
        }
        _ if pending.is_some() => Err(io::Error::other("Background worker is busy")),
        operation => {
            let (reply, result) = mpsc::channel();
            let deadline = Instant::now() + RESPONSE_TIMEOUT;
            let claimed = Arc::new(AtomicBool::new(false));
            let request = Request {
                operation,
                reply,
                deadline,
                claimed: Arc::clone(&claimed),
            };
            if sender.try_send(request).is_err() {
                return write_response(
                    &mut stream,
                    Err(io::Error::other("Background worker is busy or stopped")),
                );
            }
            *pending = Some(PendingReply {
                stream,
                result,
                deadline,
                claimed,
            });
            return Ok(());
        }
    };
    write_response(&mut stream, result)
}

fn write_response(stream: &mut UnixStream, result: io::Result<String>) -> io::Result<()> {
    let (prefix, message) = match result {
        Ok(message) => ("OK", message),
        Err(error) => ("ERR", error.to_string()),
    };
    writeln!(stream, "{prefix} {}", message.replace(['\n', '\r'], " "))
}

fn read_request(stream: &UnixStream) -> io::Result<Operation> {
    let mut line = Vec::new();
    BufReader::new(stream)
        .take(MAX_REQUEST as u64 + 1)
        .read_until(b'\n', &mut line)?;
    if line.len() > MAX_REQUEST || line.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected one newline-terminated command of at most 1024 bytes",
        ));
    }
    let line = std::str::from_utf8(&line).map_err(io::Error::other)?;
    parse_operation(line)
}

fn effective_uid() -> libc::uid_t {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() }
}

fn peer_credentials(stream: &UnixStream) -> io::Result<libc::ucred> {
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: credentials and length are valid writable buffers for SO_PEERCRED.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(credentials)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_worker_status_only_for_the_expected_process() {
        let response = "pid=42 profile=work activity=clear-pending";
        let status = parse_activity_status(response, 42).unwrap();
        assert_eq!(status.profile, "work");
        assert_eq!(status.activity, "clear-pending");
        assert!(parse_activity_status(response, 43).is_err());
        assert!(parse_activity_status("pid=42 profile=work activity=unknown", 42).is_err());
    }

    #[test]
    fn expired_control_request_does_not_clear_activity() {
        let status = Mutex::new(RuntimeStatus {
            profile: "work".into(),
            activity: ActivityState::Pending,
        });
        let mut runtime = Runtime {
            status: &status,
            options: crate::parse_cli_args(&["drc".into(), "123456789012345678".into()]).unwrap(),
            started: 42,
            pending_switch: None,
        };
        let (reply, result) = mpsc::channel();
        let (stream, _peer) = UnixStream::pair().unwrap();
        let deadline = Instant::now();
        let claimed = Arc::new(AtomicBool::new(false));
        let pending = PendingReply {
            stream,
            result,
            deadline,
            claimed: Arc::clone(&claimed),
        };
        let error = pending.poll(false).unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "Control command expired before execution"
        );

        let flow = runtime.handle(
            Request {
                operation: Operation::Clear,
                reply,
                deadline,
                claimed,
            },
            None,
        );
        assert!(matches!(flow, Flow::Continue));
        assert!(matches!(runtime.activity(), ActivityState::Pending));
    }
}
