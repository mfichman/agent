use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env, fs,
    fs::{File, OpenOptions, TryLockError},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{self, Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tempfile::{NamedTempFile, TempDir};

const TICK: Duration = Duration::from_millis(100);
const START_TIMEOUT: Duration = Duration::from_secs(15);
const CONTROL_TIMEOUT: Duration = Duration::from_secs(35);
const RUNTIME: &str = ".supervisor";
// Older Windows installs already use this path in the daemon's firewall rule.
#[cfg(windows)]
const DAEMON_EXECUTABLE: &str = "supervisor.exe";
#[cfg(not(windows))]
const DAEMON_EXECUTABLE: &str = "daemon";

#[derive(Serialize, Deserialize)]
struct Endpoint {
    address: SocketAddr,
    token: String,
}

#[derive(Serialize, Deserialize)]
enum Action {
    Open { executable: PathBuf },
    Restart { target: Target, executable: PathBuf },
    Stop,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Target {
    Daemon,
    Ui,
    All,
}

fn directory(data: &Path) -> Result<PathBuf> {
    fs::create_dir_all(data)?;
    let data = data.canonicalize()?;
    let runtime = data.join(RUNTIME);
    fs::create_dir_all(&runtime)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(runtime, fs::Permissions::from_mode(0o700))?;
    }
    Ok(data)
}

fn lock_file(data: &Path, name: &str) -> Result<File> {
    Ok(OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data.join(RUNTIME).join(name))?)
}

fn try_supervisor_lock(data: &Path) -> Result<Option<File>> {
    let lock = lock_file(data, "supervisor.lock")?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

pub fn lock_daemon(data: &Path) -> Result<File> {
    let lock = lock_file(data, "daemon.lock")?;
    lock.lock()?;
    Ok(lock)
}

pub fn daemon_ready(data: &Path) -> Result<()> {
    File::create(data.join(RUNTIME).join("daemon-ready"))?;
    Ok(())
}

pub fn watch_parent() {
    thread::spawn(|| {
        // The supervisor owns the only writer. Children exit even if it is killed.
        let _ = io::stdin().read(&mut [0]);
        process::exit(0);
    });
}

pub fn serve(data: &Path) -> Result<()> {
    let data = directory(data)?;
    let startup = lock_file(&data, "startup.lock")?;
    startup.lock()?;
    let lock =
        try_supervisor_lock(&data)?.context("A supervisor is already running for this data directory")?;
    drop(startup);
    run(data, lock)
}

pub fn background(data: &Path) -> Result<()> {
    let lock =
        try_supervisor_lock(data)?.context("A supervisor is already running for this data directory")?;
    run(data.into(), lock)
}

#[cfg(feature = "ui")]
pub fn open_window(data: &Path) -> Result<()> {
    let data = directory(data)?;
    let startup = lock_file(&data, "startup.lock")?;
    startup.lock()?;
    let runtime = data.join(RUNTIME);
    let launcher = env::current_exe()?;
    let mut child = if let Some(lock) = try_supervisor_lock(&data)? {
        remove_if_present(&runtime.join("endpoint.json"))?;
        let executable = runtime.join(format!("manager{}", env::consts::EXE_SUFFIX));
        // A running executable is locked on Windows. Keep the launcher and build output free.
        fs::copy(&launcher, &executable)?;
        let log = OpenOptions::new().create(true).append(true).open(runtime.join("supervisor.log"))?;
        let mut command = Command::new(executable);
        command.arg("--supervisor").arg(&data).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x00000008); // DETACHED_PROCESS
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        drop(lock); // startup.lock serializes launchers while the child takes supervisor.lock.
        Some(command.spawn()?)
    } else {
        None
    };
    let deadline = Instant::now() + START_TIMEOUT + TICK;
    loop {
        if let Some(connection) = connect(&data)? {
            return send(connection, Action::Open { executable: launcher });
        }
        if let Some(child) = &mut child {
            if let Some(status) = child.try_wait()? {
                bail!("Supervisor exited with {status}. See {}", runtime.join("supervisor.log").display());
            }
        }
        ensure!(Instant::now() < deadline, "Supervisor did not start for {}", data.display());
        thread::sleep(TICK);
    }
}

pub fn restart(data: &Path, target: &str) -> Result<()> {
    let target = match target {
        "daemon" => Target::Daemon,
        "ui" => Target::Ui,
        "all" => Target::All,
        _ => bail!("Use daemon, ui, or all"),
    };
    control(data, Action::Restart { target, executable: env::current_exe()? })
}

pub fn stop(data: &Path) -> Result<()> {
    let data = data.canonicalize()?;
    let startup = lock_file(&data, "startup.lock")?;
    startup.lock()?;
    control(&data, Action::Stop)?;
    // Wait for endpoint cleanup before another launcher can start the supervisor again.
    lock_file(&data, "supervisor.lock")?.lock()?;
    Ok(())
}

fn control(data: &Path, action: Action) -> Result<()> {
    let connection =
        connect(&data.canonicalize()?)?.context("No supervisor is running for this data directory")?;
    send(connection, action)
}

fn connect(data: &Path) -> Result<Option<(TcpStream, Endpoint)>> {
    let bytes = match fs::read(data.join(RUNTIME).join("endpoint.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let endpoint: Endpoint = serde_json::from_slice(&bytes)?;
    ensure!(endpoint.address.ip().is_loopback(), "Invalid supervisor address");
    match TcpStream::connect_timeout(&endpoint.address, TICK) {
        Ok(stream) => Ok(Some((stream, endpoint))),
        Err(_) => Ok(None),
    }
}

fn send((mut stream, endpoint): (TcpStream, Endpoint), action: Action) -> Result<()> {
    stream.set_write_timeout(Some(START_TIMEOUT))?;
    stream.set_read_timeout(Some(CONTROL_TIMEOUT))?;
    write_message(&mut stream, &(endpoint.token, action))?;
    read_message::<std::result::Result<(), String>>(&stream)?.map_err(anyhow::Error::msg)
}

fn write_message(stream: &mut TcpStream, message: &impl Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    Ok(stream.write_all(&bytes)?)
}

fn read_message<T: serde::de::DeserializeOwned>(stream: &TcpStream) -> Result<T> {
    let mut bytes = Vec::new();
    BufReader::new(stream.take(32 * 1024)).read_until(b'\n', &mut bytes)?;
    ensure!(bytes.ends_with(b"\n"), "Incomplete supervisor message");
    Ok(serde_json::from_slice(&bytes)?)
}

fn run(data: PathBuf, _lock: File) -> Result<()> {
    let runtime = data.join(RUNTIME);
    let endpoint_path = runtime.join("endpoint.json");
    remove_if_present(&endpoint_path)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let mut token = [0; 32];
    getrandom::fill(&mut token).map_err(|error| anyhow::anyhow!("Supervisor key: {error}"))?;
    let endpoint = Endpoint { address: listener.local_addr()?, token: URL_SAFE_NO_PAD.encode(token) };
    let program = Arc::new(Program { path: env::current_exe()?, ui: cfg!(feature = "ui"), _staging: None });
    let daemon = Worker::start_daemon(&data, program.clone())?;
    let mut supervisor = Supervisor { data, daemon, ui_program: program, windows: BTreeMap::new() };

    let mut file = NamedTempFile::new_in(&runtime)?;
    serde_json::to_writer(&mut file, &endpoint)?;
    file.persist(&endpoint_path)?;
    let result = supervisor.run(listener, &endpoint.token);
    remove_if_present(&endpoint_path)?;
    result
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

struct Program {
    path: PathBuf,
    ui: bool,
    _staging: Option<TempDir>,
}

fn worker_command(path: &Path) -> Command {
    let mut command = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    command.stdin(Stdio::null());
    command
}

impl Program {
    fn stage(data: &Path, source: &Path, needs_ui: bool) -> Result<Arc<Self>> {
        let staging = tempfile::Builder::new().prefix("build-").tempdir_in(data.join(RUNTIME))?;
        let path = staging.path().join(format!("agent{}", env::consts::EXE_SUFFIX));
        fs::copy(source, &path).with_context(|| format!("Cannot stage {}", source.display()))?;
        let check = worker_command(&path).arg("--worker-version").output()?;
        let version = String::from_utf8_lossy(&check.stdout);
        let ui = version.trim() == "agent-worker-1 ui";
        ensure!(
            check.status.success() && (ui || (!needs_ui && version.trim() == "agent-worker-1 host")),
            "{} cannot run the selected workers",
            source.display()
        );
        Ok(Arc::new(Self { path, ui, _staging: Some(staging) }))
    }
}

struct Worker {
    child: Child,
    program: Arc<Program>,
}

impl Worker {
    fn start(data: &Path, executable: &Path, role: &str, window: Option<usize>) -> Result<Child> {
        let mut command = worker_command(executable);
        command.arg(role).arg(data).stdin(Stdio::piped());
        if let Some(window) = window {
            command.arg(window.to_string());
        }
        command.spawn().with_context(|| format!("Starting {role}"))
    }

    fn start_window(data: &Path, program: Arc<Program>, slot: usize) -> Result<Self> {
        let child = Self::start(data, &program.path, "--worker-ui", Some(slot))?;
        Ok(Self { child, program })
    }

    fn start_daemon(data: &Path, program: Arc<Program>) -> Result<Self> {
        let runtime = data.join(RUNTIME);
        let executable = runtime.join(DAEMON_EXECUTABLE);
        {
            // Wait out any worker left by an interrupted supervisor. Windows locks running
            // executables and keys application firewall rules by the executable's path.
            let _lock = lock_daemon(data)?;
            let copy = NamedTempFile::new_in(&runtime)?;
            fs::copy(&program.path, copy.path()).context("Copying the daemon executable")?;
            copy.persist(&executable).context("Installing the daemon executable")?;
        }
        let ready = runtime.join("daemon-ready");
        remove_if_present(&ready)?;
        let child = Self::start(data, &executable, "--worker-daemon", None)?;
        let mut worker = Self { child, program };
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Some(status) = worker.child.try_wait()? {
                bail!("Daemon exited before it was ready ({status})");
            }
            if ready.is_file() {
                remove_if_present(&ready)?;
                return Ok(worker);
            }
            ensure!(Instant::now() < deadline, "Daemon did not become ready");
            thread::sleep(TICK);
        }
    }

    fn stop(&mut self) -> Result<()> {
        let _ = self.child.kill();
        self.child.wait()?;
        Ok(())
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

struct Supervisor {
    data: PathBuf,
    daemon: Worker,
    ui_program: Arc<Program>,
    windows: BTreeMap<usize, Worker>,
}

impl Supervisor {
    fn run(&mut self, listener: TcpListener, token: &str) -> Result<()> {
        loop {
            if let Some(status) = self.daemon.child.try_wait()? {
                eprintln!("Daemon exited with {status}; restarting");
                thread::sleep(Duration::from_secs(1));
                self.daemon = Worker::start_daemon(&self.data, self.daemon.program.clone())?;
            }
            self.windows.retain(|_, window| match window.child.try_wait() {
                Ok(None) => true,
                Ok(Some(_)) => false,
                Err(error) => {
                    eprintln!("Checking desktop window: {error}");
                    true
                }
            });
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(TICK);
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            stream.set_nonblocking(false)?;
            stream.set_read_timeout(Some(Duration::from_secs(1)))?;
            stream.set_write_timeout(Some(Duration::from_secs(1)))?;
            let Ok((key, action)) = read_message::<(String, Action)>(&stream) else { continue };
            if key != token {
                continue;
            }
            let stop = matches!(action, Action::Stop);
            let result = match action {
                Action::Open { executable } => self.open_window(&executable),
                Action::Restart { target, executable } => self.restart(target, &executable),
                Action::Stop => {
                    self.windows.clear();
                    self.daemon.stop()
                }
            };
            let _ = write_message(&mut stream, &result.map_err(|error| format!("{error:#}")));
            if stop {
                return Ok(());
            }
        }
    }

    fn open_window(&mut self, executable: &Path) -> Result<()> {
        if !self.ui_program.ui {
            self.ui_program = Program::stage(&self.data, executable, true)?;
        }
        let slot = (1..).find(|slot| !self.windows.contains_key(slot)).unwrap();
        let window = Worker::start_window(&self.data, self.ui_program.clone(), slot)?;
        self.windows.insert(slot, window);
        Ok(())
    }

    fn restart(&mut self, target: Target, executable: &Path) -> Result<()> {
        let update_ui = matches!(target, Target::Ui | Target::All);
        let needs_ui = matches!(target, Target::Ui) || (update_ui && !self.windows.is_empty());
        let program = Program::stage(&self.data, executable, needs_ui)?;
        if matches!(target, Target::Daemon | Target::All) {
            self.daemon.stop()?;
            match Worker::start_daemon(&self.data, program.clone()) {
                Ok(daemon) => self.daemon = daemon,
                Err(error) => {
                    self.daemon = Worker::start_daemon(&self.data, self.daemon.program.clone())
                        .with_context(|| {
                            format!("Update failed ({error:#}) and the previous daemon could not restart")
                        })?;
                    return Err(error.context("Update failed; restarted the previous daemon"));
                }
            }
        }
        if update_ui && program.ui {
            for (slot, worker) in &mut self.windows {
                worker.stop()?;
                *worker = Worker::start_window(&self.data, program.clone(), *slot)?;
            }
            self.ui_program = program;
        }
        Ok(())
    }
}
