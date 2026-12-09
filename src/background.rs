use crate::{INTERRUPTED, config, control, discord_socket};
use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(25);
const START_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

pub(super) fn command(args: &[String]) -> io::Result<()> {
    if let [action, flags @ ..] = args
        && action == "status"
    {
        return match flags {
            [] => status(&runtime_directory()?, false),
            [flag] if flag == "--json" => status(&runtime_directory()?, true),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Usage: discord-rpc-cli status [--json]",
            )),
        };
    }
    let directory = runtime_directory()?;
    if matches!(args.first().map(String::as_str), Some("start" | "restart")) {
        discord_socket::SocketPaths::from_environment()?;
    }

    let launcher = lock_file(&directory, "launcher.lock")?;
    launcher.lock()?;
    match args {
        [action, profile] if action == "start" => {
            ensure_stopped(&directory)?;
            config::load_named_profile(profile)?;
            start(&directory, profile)
        }
        [action] if action == "stop" => stop(&directory),
        [action] if action == "restart" => restart(&directory, None),
        [action, profile] if action == "restart" => restart(&directory, Some(profile)),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Usage: discord-rpc-cli start PROFILE | stop | restart [PROFILE] | status [--json]",
        )),
    }
}

fn status(directory: &Path, json: bool) -> io::Result<()> {
    let record = if instance_running(directory)? {
        Some(read_pid(directory)?.ok_or_else(|| {
            io::Error::other("Background process is starting or its PID record is missing")
        })?)
    } else {
        None
    };
    if json {
        return print_json_status(directory, record);
    }
    if let Some(record) = record {
        let profile = running_profile(directory, &record)?;
        println!("Running (PID {})", record.pid);
        println!("Profile: {profile}");
    } else {
        println!("Stopped");
    }
    println!("Log: {}", directory.join("runtime.log").display());
    Ok(())
}

fn print_json_status(directory: &Path, record: Option<PidRecord>) -> io::Result<()> {
    let (pid, profile, activity) = if let Some(record) = record {
        let status = control::activity_status(directory, record.pid)?;
        (
            Some(record.pid),
            Some(status.profile),
            Some(status.activity),
        )
    } else {
        (None, None, None)
    };
    let log_path = directory.join("runtime.log");
    println!(
        "{}",
        serde_json::json!({
            "running": pid.is_some(),
            "pid": pid,
            "profile": profile,
            "activity": activity,
            "log_path": log_path.to_string_lossy(),
        })
    );
    Ok(())
}

fn ensure_stopped(directory: &Path) -> io::Result<()> {
    if instance_running(directory)? {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "A background instance is already running",
        ));
    }
    Ok(())
}

fn restart(directory: &Path, requested: Option<&str>) -> io::Result<()> {
    let profile = match requested {
        Some(profile) => profile.to_owned(),
        None if instance_running(directory)? => {
            let record = read_pid(directory)?
                .ok_or_else(|| io::Error::other("Background PID record is missing"))?;
            running_profile(directory, &record).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("Cannot read the running profile: {error}; pass restart PROFILE"),
                )
            })?
        }
        None => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "No background instance is running; pass restart PROFILE",
            ));
        }
    };
    config::load_named_profile(&profile)?;
    stop(directory)?;
    start(directory, &profile)
}

pub(super) fn worker(args: &[String]) -> io::Result<()> {
    let [profile] = args else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Background worker expects one profile",
        ));
    };
    let directory = runtime_directory()?;
    let instance = lock_file(&directory, "instance.lock")?;
    instance.try_lock().map_err(io::Error::from)?;

    let options = config::load_named_profile(profile)?;
    ctrlc::set_handler(|| INTERRUPTED.store(true, Ordering::SeqCst)).map_err(io::Error::other)?;

    let server = control::Server::bind(&directory, profile.clone())?;
    write_pid(&directory)?;

    let result = server.run(options);
    let cleanup = fs::remove_file(directory.join("pid"));
    result.and(cleanup)
}

#[allow(clippy::zombie_processes)] // The detached worker outlives the launcher.
fn start(directory: &Path, profile: &str) -> io::Result<()> {
    let log_path = directory.join("runtime.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)?;
    let mut command = Command::new(env::current_exe()?);
    command
        .args(["__background_worker", profile])
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log));

    // SAFETY: setsid and errno access are safe in the child before exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }

    let mut child = command.spawn()?;
    match wait_for_start(directory, &mut child) {
        Ok(pid) => {
            println!("Started (PID {pid})");
            println!("Log: {}", log_path.display());
            Ok(())
        }
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(io::Error::new(
                error.kind(),
                format!("{error}. Log: {}", log_path.display()),
            ))
        }
    }
}

fn wait_for_start(directory: &Path, child: &mut Child) -> io::Result<u32> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "Background process exited with {status}"
            )));
        }
        if let Ok(Some(record)) = read_pid(directory)
            && record.pid == child.id()
            && process_start(record.pid).is_ok_and(|value| value == record.started)
            && instance_running(directory)?
        {
            return Ok(record.pid);
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Background process did not initialize",
            ));
        }
        thread::sleep(POLL);
    }
}

fn stop(directory: &Path) -> io::Result<()> {
    if !instance_running(directory)? {
        println!("Stopped");
        return Ok(());
    }

    let record =
        read_pid(directory)?.ok_or_else(|| io::Error::other("Background PID record is missing"))?;
    let pid = record.pid;
    if let Err(error) = signal_process(pid, record.started)
        && instance_running(directory)?
    {
        return Err(error);
    }

    let deadline = Instant::now() + STOP_TIMEOUT;
    while instance_running(directory)? {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "PID {pid} did not stop in {} seconds. Log: {}",
                    STOP_TIMEOUT.as_secs(),
                    directory.join("runtime.log").display(),
                ),
            ));
        }
        thread::sleep(POLL);
    }
    println!("Stopped");
    Ok(())
}

fn write_pid(directory: &Path) -> io::Result<()> {
    let pid = std::process::id();
    let started = process_start(pid)?;
    let temp_record = directory.join("pid.pending");
    fs::write(&temp_record, format!("{pid} {started}\n"))?;
    fs::rename(&temp_record, directory.join("pid"))
}

pub(super) fn runtime_directory() -> io::Result<PathBuf> {
    let directory = discord_socket::runtime_directory().join("discord-rpc-cli");
    match fs::DirBuilder::new().mode(0o700).create(&directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let metadata = fs::symlink_metadata(&directory)?;
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Background directory must be private and owned by this user: {}",
                directory.display(),
            ),
        ));
    }
    Ok(directory)
}

fn lock_file(directory: &Path, name: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(directory.join(name))
}

fn instance_running(directory: &Path) -> io::Result<bool> {
    let lock = lock_file(directory, "instance.lock")?;
    match lock.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

struct PidRecord {
    pid: u32,
    started: u64,
    legacy_profile: Option<String>,
}

fn running_profile(directory: &Path, record: &PidRecord) -> io::Result<String> {
    if let Some(profile) = &record.legacy_profile {
        return Ok(profile.clone());
    }
    control::current_profile(directory, record.pid)
}

fn read_pid(directory: &Path) -> io::Result<Option<PidRecord>> {
    let contents = match fs::read_to_string(directory.join("pid")) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut fields = contents.split_whitespace();
    let pid = fields
        .next()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|&value| value > 0);
    let started = fields.next().and_then(|value| value.parse::<u64>().ok());
    let legacy_profile = fields.next().map(str::to_owned);
    match (pid, started, fields.next()) {
        (Some(pid), Some(started), None) => Ok(Some(PidRecord {
            pid,
            started,
            legacy_profile,
        })),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid background PID record",
        )),
    }
}

fn process_start(pid: u32) -> io::Result<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // The part after the command name starts at field 3. Start time is field 22.
    stat.rsplit_once(") ")
        .and_then(|(_, rest)| rest.split_whitespace().nth(19))
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "Missing process start time"))
}

fn signal_process(pid: u32, started: u64) -> io::Result<()> {
    // SAFETY: pidfd_open takes a PID and zero flags, and returns a new descriptor.
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful pidfd_open returns an owned descriptor representable as an int.
    let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
    if process_start(pid)? != started {
        return Err(io::Error::other("Background process identity changed"));
    }
    // SAFETY: the pidfd is valid and a null siginfo pointer requests the default signal metadata.
    let sent = unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            fd.as_raw_fd(),
            libc::SIGINT,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    };
    if sent == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
