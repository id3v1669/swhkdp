use clap::Parser;
use environ::Env;
use nix::sys::stat::{Mode, umask};
use nix::unistd::Uid;
use std::io::{self, Read};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{
    env, fs,
    fs::{DirBuilder, OpenOptions},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    os::unix::net::{UnixListener, UnixStream},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio, exit, id},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System, UpdateKind};

mod environ;

/// IPC Server for swhkdp
#[derive(Parser)]
#[command(version, about, long_about = None)]
struct Args {
    /// Set a custom log file. (Defaults to /tmp/swhks-<uid>/swhks-current_unix_time.log)
    #[arg(short, long, value_name = "FILE")]
    log: Option<PathBuf>,

    /// Enable Debug Mode
    #[arg(short, long)]
    debug: bool,
}

fn main() -> std::io::Result<()> {
    let args = Args::parse();
    if args.debug {
        env_logger::Builder::from_env(env_logger::Env::default().filter_or("RUST_LOG", "debug"))
            .init();
    } else {
        env_logger::Builder::from_env(env_logger::Env::default().filter_or("RUST_LOG", "warn"))
            .init();
    }

    log::debug!("Setting process umask.");
    umask(Mode::S_IWGRP | Mode::S_IWOTH);

    // This is used to initialize the environment variables only once
    let environ = Env::construct();

    environ.ensure_paths_exist().unwrap_or_else(|e| {
        eprintln!("Failed to create/verify necessary directories: {e}");
        std::process::exit(1);
    });

    let (pid_file_path, sock_file_path) = get_file_paths(&environ);

    let log_path: Option<PathBuf> = if let Some(path) = args.log {
        if let Some(p) = path.parent()
            && !p.as_os_str().is_empty()
            && !p.exists()
            && let Err(e) = DirBuilder::new().recursive(true).mode(0o700).create(p)
        {
            log::error!("Failed to create log dir: {e}");
        }
        Some(path)
    } else {
        let time = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(n) => n.as_secs().to_string(),
            Err(_) => {
                log::error!("SystemTime before UnixEpoch!");
                exit(1);
            }
        };
        let dir = PathBuf::from(format!("/tmp/swhks-{}", Uid::current()));
        match prepare_log_dir(&dir) {
            Ok(()) => Some(dir.join(format!("swhks-{time}.log"))),
            Err(e) => {
                log::error!(
                    "Refusing log dir {}: {e}; command output will not be logged",
                    dir.display()
                );
                None
            }
        }
    };

    if Path::new(&pid_file_path).exists() {
        log::debug!("Reading {pid_file_path} file and checking for running instances.");
        let swhks_pid = match fs::read_to_string(&pid_file_path) {
            Ok(swhks_pid) => swhks_pid,
            Err(e) => {
                log::error!("Unable to read {e} to check all running instances");
                exit(1);
            }
        };
        log::debug!("Previous PID: {swhks_pid}");

        let mut sys = match System::new_with_specifics(
            RefreshKind::nothing()
                .with_processes(ProcessRefreshKind::nothing().with_exe(UpdateKind::Always)),
        ) {
            Ok(sys) => sys,
            Err(e) => {
                log::error!("Unable to list processes to check all running instances: {e}");
                exit(1);
            }
        };
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
        );
        for (pid, process) in sys.processes() {
            if pid.to_string() == swhks_pid && process.exe() == env::current_exe().ok().as_deref() {
                log::error!("Server is already running!");
                exit(1);
            }
        }
    }

    if Path::new(&sock_file_path).exists() {
        log::debug!("Sockfile exists, attempting to remove it.");
        match fs::remove_file(&sock_file_path) {
            Ok(_) => {
                log::debug!("Removed old socket file");
            }
            Err(e) => {
                log::error!("Error removing the socket file!: {e}");
                log::error!("You can manually remove the socket file: {sock_file_path}");
                exit(1);
            }
        };
    }

    match fs::write(&pid_file_path, id().to_string()) {
        Ok(_) => {}
        Err(e) => {
            log::error!("Unable to write to {pid_file_path}: {e}");
            exit(1);
        }
    }

    let listener = UnixListener::bind(sock_file_path)?;
    let log_path: Option<Arc<Path>> = log_path.map(Arc::from);
    loop {
        match listener.accept() {
            Ok((socket, address)) => {
                // Keep slow clients from blocking new connections.
                if ACTIVE_CLIENTS.fetch_add(1, Ordering::AcqRel) >= MAX_CONCURRENT_CLIENTS {
                    ACTIVE_CLIENTS.fetch_sub(1, Ordering::AcqRel);
                    log::warn!("Connection limit reached; refusing client {address:?}");
                    continue;
                }
                let slot = ClientSlot;
                let log_path = log_path.clone();
                let peer = address.clone();
                if let Err(e) = thread::Builder::new().spawn(move || {
                    let _slot = slot;
                    handle_client(socket, peer, log_path.as_deref());
                }) {
                    log::error!("Could not start a thread for client {address:?}: {e}");
                }
            }
            Err(e) => log::error!("accept function failed: {e:?}"),
        }
    }
}

const MAX_CONCURRENT_CLIENTS: usize = 32;
static ACTIVE_CLIENTS: AtomicUsize = AtomicUsize::new(0);
const CLIENT_READ_DEADLINE: Duration = Duration::from_secs(30);

struct ClientSlot;

impl Drop for ClientSlot {
    fn drop(&mut self) {
        ACTIVE_CLIENTS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn handle_client(
    mut socket: UnixStream,
    peer: std::os::unix::net::SocketAddr,
    log_path: Option<&Path>,
) {
    let deadline = Instant::now() + CLIENT_READ_DEADLINE;
    let mut command_bytes = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let remaining = match deadline.checked_duration_since(Instant::now()) {
            Some(d) if !d.is_zero() => d,
            _ => {
                log::warn!("Client {peer:?} took too long to send a command");
                return;
            }
        };
        if let Err(e) = socket.set_read_timeout(Some(remaining)) {
            log::error!("Could not set a read timeout for client {peer:?}: {e}");
            return;
        }
        match socket.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => command_bytes.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                log::warn!("Client {peer:?} took too long to send a command");
                return;
            }
            Err(e) => {
                log::error!("Could not read a command from client {peer:?}: {e}");
                return;
            }
        }
    }

    let command = match String::from_utf8(command_bytes) {
        Ok(command) => command,
        Err(e) => {
            log::warn!("Ignoring non-UTF-8 command from client {peer:?}: {e}");
            return;
        }
    };

    if command.trim().is_empty() {
        log::debug!("Ignoring empty command from client {peer:?}");
        return;
    }

    run_system_command(&command, log_path);
    log::debug!("Received {}-byte command from client {peer:?}", command.len());
}

fn get_file_paths(env: &Env) -> (String, String) {
    let pid_file_path = format!("{}/swhks.pid", env.runtime_dir.to_string_lossy());
    let sock_file_path = format!("{}/swhkdp.sock", env.runtime_dir.to_string_lossy());

    (pid_file_path, sock_file_path)
}

fn prepare_log_dir(dir: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let meta = fs::symlink_metadata(dir)?;
    if !meta.file_type().is_dir() {
        return Err(io::Error::other("not a directory"));
    }
    if meta.uid() != Uid::current().as_raw() {
        return Err(io::Error::other("owned by another user"));
    }
    if meta.mode() & 0o777 != 0o700 {
        return Err(io::Error::other(format!("mode is {:o}, expected 700", meta.mode() & 0o777)));
    }
    Ok(())
}

fn run_system_command(command: &str, log_path: Option<&Path>) {
    let Some(log_path) = log_path else {
        return spawn_command(command, Stdio::null(), Stdio::null());
    };
    let (stdout, stderr) =
        match OpenOptions::new().append(true).create(true).mode(0o600).open(log_path) {
            Ok(file) => match file.try_clone() {
                Ok(clone) => (Stdio::from(file), Stdio::from(clone)),
                Err(e) => {
                    _ = Command::new("notify-send").arg(format!("ERROR {e}")).spawn();

                    (Stdio::null(), Stdio::null())
                }
            },
            Err(e) => {
                _ = Command::new("notify-send").arg(format!("ERROR {e}")).spawn();

                (Stdio::null(), Stdio::null())
            }
        };
    spawn_command(command, stdout, stderr);
}

fn spawn_command(command: &str, stdout: Stdio, stderr: Stdio) {
    match Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(stdout)
        .stderr(stderr)
        .process_group(0)
        .spawn()
    {
        Ok(mut child) => {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(e) => {
            log::error!("Failed to execute {command}");
            log::error!("Error: {e}");
        }
    }
}
