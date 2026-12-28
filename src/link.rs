//! Head poses from the bridge, plus managed bridge launch and cable-disconnect recovery.
//!
//! PengVIn gives the title a network of its own, so a UDP socket made in here is on another
//! loopback than the bridge's and hears nothing. `network = true` in `mod.toml` does not change
//! that; it lets a program PengVIn starts for the mod use the machine's network. So poses arrive on
//! a Unix datagram socket, which is a file and reachable from both sides, and a small relay started
//! through PengVIn passes on what the bridge sends to UDP 127.0.0.1:4242.
//!
//! A second small supervisor started the same way runs `viture_udp_bridge` with its SDK
//! `LD_LIBRARY_PATH` on the host, restarts it cleanly when the cable disconnects or the binary exits,
//! and tears down its entire process group when the mod shuts down or the title crashes.
//!
//! A bridge can also send its packets straight to the socket and needs no relay for it.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, ErrorKind, PipeWriter, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::*};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::math::{parse, Angles};

pub const PORT: u16 = 4242;
pub const DEFAULT_BRIDGE_BIN: &str = "~/viture-sdk/viture_udp_bridge";
pub const DEFAULT_SDK_LIBS: &str = "~/viture-sdk/viture_one_linux_sdk_1.0.7/libs";
const SOCKET: &str = "viture-headtrack.sock";
const BRIDGE_CONF: &str = "bridge.conf";
/// A pose older than this is no longer where the head is.
const FRESH: Duration = Duration::from_millis(500);
/// How soon the receiver sees that it should end.
const WAKE: Duration = Duration::from_millis(100);
/// How long to wait at startup for an already-running external bridge before auto-starting ours.
const PROBE_WAIT: Duration = Duration::from_millis(800);
/// Silence after poses were flowing before restarting the managed bridge.
const DISCONNECT_WAIT: Duration = Duration::from_millis(2000);
/// Silence before taking over if an external (manually started) bridge stops sending.
const EXTERNAL_TAKEOVER_WAIT: Duration = Duration::from_secs(3);
/// Grace period after launching/restarting the bridge so the SDK can open USB and start streaming.
const STARTUP_GRACE: Duration = Duration::from_secs(6);
/// Maximum interval between watchdog restart attempts while the headset stays unplugged.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(10);
/// Wait before relaunching the Python supervisor itself if it ended unexpectedly.
const SUPERVISOR_RETRY: Duration = Duration::from_secs(10);
/// Maximum buffered supervisor/SDK log lines waiting for `tick()`.
const MAX_EVENTS: usize = 32;
/// Initial and maximum backoff when retrying the UDP relay after bind/spawn failure.
const RELAY_RETRY_INITIAL: Duration = Duration::from_secs(5);
const RELAY_RETRY_MAX: Duration = Duration::from_secs(30);
/// Shared-memory status written by XRLinuxDriver and maximum age before treating it as stale.
pub const XR_DRIVER_STATE_PATH: &str = "/dev/shm/xr_driver_state";
const XR_STATE_MAX_AGE: Duration = Duration::from_secs(10);
const XR_STATE_MAX_BYTES: u64 = 65_536;
const VITURE_VID: &str = "35ca";

/// Passes datagrams from 127.0.0.1:`argv[1]` to the Unix socket `argv[2]` until its input, a pipe
/// only this process holds the other end of, closes: with the mod, or with the title if it dies.
const RELAY: &str = r#"
import select, socket, sys
udp = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
try:
    udp.bind(('127.0.0.1', int(sys.argv[1])))
except OSError as e:
    sys.exit(f'cannot listen on UDP 127.0.0.1:{sys.argv[1]}: {e.strerror}')
out = socket.socket(socket.AF_UNIX, socket.SOCK_DGRAM)
out.setblocking(False)
try:
    sys.stderr.write('RELAY:ready\n')
    sys.stderr.flush()
except OSError:
    pass
while True:
    ready = select.select([udp, sys.stdin.fileno()], [], [])[0]
    if sys.stdin.fileno() in ready:
        break
    try:
        packet = udp.recv(512)
    except OSError:
        continue
    try:
        out.sendto(packet, sys.argv[2])
    except OSError:
        pass
"#;

/// Supervises `viture_udp_bridge` (`argv[1]`) with SDK libs (`argv[2]`) on the host network.
///
/// Control protocol on stdin (pipe held by `Link`):
/// - EOF: game/mod closed or crashed -> stop child process group cleanly and exit 0.
/// - `r`: restart child process group cleanly (handles hung USB handle after cable replug).
///
/// Event protocol on stderr (one flushed line each):
/// - `BRIDGE:started` / `BRIDGE:restarted`
/// - `BRIDGE:exited rc=<n> retry_in=<t>s`
/// - `SDK:<capped stderr line>`
/// - `FATAL:<unrecoverable configuration or exec error>`
const BRIDGE_SUPERVISOR: &str = r#"
import glob, os, pwd, select, signal, subprocess, sys, time

MAX_SDK_LINES = 8
stopping = False

def _on_signal(_signum, _frame):
    global stopping
    stopping = True

for _sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(_sig, _on_signal)

def emit(line):
    try:
        sys.stderr.write(line.replace('\r', ' ').replace('\n', ' ').strip() + '\n')
        sys.stderr.flush()
    except OSError:
        pass

def expand_path(path):
    if path.startswith('~/') or path == '~':
        home = os.environ.get('HOME')
        if not home:
            try:
                home = pwd.getpwuid(os.getuid()).pw_dir
            except KeyError:
                home = ''
        if home:
            return home if path == '~' else os.path.join(home, path[2:])
    return path

def resolve_libs(bridge_bin, hint):
    env_libs = os.environ.get('VITURE_SDK_LIBS', '').strip()
    if env_libs:
        cand = expand_path(env_libs)
        if os.path.isdir(cand):
            return cand
    if hint:
        cand = expand_path(hint)
        if os.path.isdir(cand):
            return cand
    base = os.path.dirname(bridge_bin)
    matches = sorted(glob.glob(os.path.join(base, 'viture_*linux_sdk*', 'libs')), reverse=True)
    for cand in matches:
        if os.path.isdir(cand):
            return cand
    fallback = os.path.join(base, 'libs')
    if os.path.isdir(fallback):
        return fallback
    return ''

def drain_err(err_fd, buf, shown):
    if err_fd is None:
        return None, buf, shown
    eof = False
    while True:
        try:
            chunk = os.read(err_fd, 4096)
        except BlockingIOError:
            break
        except OSError:
            eof = True
            break
        if not chunk:
            eof = True
            break
        buf += chunk
        while b'\n' in buf:
            raw, buf = buf.split(b'\n', 1)
            line = raw.decode('utf-8', 'replace').strip()
            if line and shown < MAX_SDK_LINES:
                emit('SDK:' + line[:200])
                shown += 1
        if len(buf) > 4096:
            line = buf.decode('utf-8', 'replace').strip()
            if line and shown < MAX_SDK_LINES:
                emit('SDK:' + line[:200])
                shown += 1
            buf = b''
    if eof:
        if buf:
            line = buf.decode('utf-8', 'replace').strip()
            if line and shown < MAX_SDK_LINES:
                emit('SDK:' + line[:200])
                shown += 1
            buf = b''
        return None, buf, shown
    return err_fd, buf, shown

def stop_child(proc):
    if proc is None:
        return
    if proc.stderr is not None:
        try:
            proc.stderr.close()
        except OSError:
            pass
        proc.stderr = None
    if proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except OSError:
        return
    deadline = time.monotonic() + 1.0
    while proc.poll() is None and time.monotonic() < deadline:
        time.sleep(0.05)
    if proc.poll() is None:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        try:
            proc.wait(timeout=1.0)
        except Exception:
            pass

def wait_or_eof(stdin_fd, seconds):
    deadline = time.monotonic() + seconds
    saw_restart = False
    while not stopping:
        left = deadline - time.monotonic()
        if left <= 0:
            break
        try:
            ready = select.select([stdin_fd], [], [], left)[0]
        except (InterruptedError, OSError):
            continue
        if stdin_fd in ready:
            try:
                data = os.read(stdin_fd, 256)
            except OSError:
                return True, saw_restart
            if not data:
                return True, saw_restart
            if b'r' in data:
                saw_restart = True
    return stopping, saw_restart

env_bin = os.environ.get('VITURE_BRIDGE_BIN', '').strip()
arg_bin = sys.argv[1] if len(sys.argv) > 1 else ''
arg_libs = sys.argv[2] if len(sys.argv) > 2 else ''
bridge_bin = expand_path(env_bin or arg_bin)
if not bridge_bin or not os.path.isfile(bridge_bin) or not os.access(bridge_bin, os.X_OK):
    emit(f'FATAL:bridge binary not found or not executable: {bridge_bin}')
    sys.exit(2)

sdk_libs = resolve_libs(bridge_bin, arg_libs)
if not sdk_libs:
    emit(f'SDK:SDK libs folder not found near {bridge_bin}; relying on system library paths')

def launch(restarted):
    env = dict(os.environ)
    if sdk_libs:
        prev = env.get('LD_LIBRARY_PATH', '')
        env['LD_LIBRARY_PATH'] = f'{sdk_libs}:{prev}' if prev else sdk_libs
    try:
        proc = subprocess.Popen(
            [bridge_bin],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            env=env,
            start_new_session=True,
        )
    except OSError as e:
        emit(f'FATAL:failed to execute {bridge_bin}: {e}')
        sys.exit(2)
    err_fd = proc.stderr.fileno()
    try:
        os.set_blocking(err_fd, False)
    except OSError:
        pass
    emit('BRIDGE:restarted' if restarted else 'BRIDGE:started')
    return proc, err_fd, time.monotonic(), 0, b''

stdin_fd = sys.stdin.fileno()
proc = None
err_fd = None
err_buf = b''
sdk_lines = 0
started_at = 0.0
backoff = 0.5
next_spawn = None
last_rc = None
repeat_exits = 0

try:
    proc, err_fd, started_at, sdk_lines, err_buf = launch(False)
    while not stopping:
        read_fds = [stdin_fd]
        if err_fd is not None:
            read_fds.append(err_fd)
        timeout = 0.25
        if proc is None and next_spawn is not None:
            timeout = max(0.01, min(0.25, next_spawn - time.monotonic()))
        try:
            ready = select.select(read_fds, [], [], timeout)[0]
        except (InterruptedError, OSError):
            continue

        if stdin_fd in ready:
            try:
                data = os.read(stdin_fd, 256)
            except OSError:
                stopping = True
                break
            if not data:
                stopping = True
                break
            if b'r' in data:
                stop_child(proc)
                proc = None
                err_fd = None
                err_buf = b''
                sdk_lines = 0
                should_stop, _ = wait_or_eof(stdin_fd, 0.3)
                if should_stop:
                    break
                proc, err_fd, started_at, sdk_lines, err_buf = launch(True)
                backoff = 0.5
                next_spawn = None
                continue

        if err_fd is not None and err_fd in ready:
            err_fd, err_buf, sdk_lines = drain_err(err_fd, err_buf, sdk_lines)

        if proc is not None and proc.poll() is not None:
            err_fd, err_buf, sdk_lines = drain_err(err_fd, err_buf, sdk_lines)
            rc = proc.returncode
            lived = time.monotonic() - started_at
            if proc.stderr is not None:
                try:
                    proc.stderr.close()
                except OSError:
                    pass
                proc.stderr = None
            proc = None
            err_fd = None
            err_buf = b''
            sdk_lines = 0
            if lived >= 10.0:
                backoff = 0.5
                last_rc = None
                repeat_exits = 0
            else:
                backoff = min(backoff * 2.0, 10.0)
            next_spawn = time.monotonic() + backoff
            if rc != last_rc:
                emit(f'BRIDGE:exited rc={rc} retry_in={backoff:.1f}s')
                last_rc = rc
                repeat_exits = 1
            else:
                repeat_exits += 1
                if repeat_exits % 10 == 0:
                    emit(f'BRIDGE:exited rc={rc} retry_in={backoff:.1f}s (repeated {repeat_exits}x)')
                else:
                    emit(f'BRIDGE:exited_quiet rc={rc} retry_in={backoff:.1f}s')

        if not stopping and proc is None and next_spawn is not None and time.monotonic() >= next_spawn:
            proc, err_fd, started_at, sdk_lines, err_buf = launch(False)
            next_spawn = None
finally:
    stop_child(proc)
"#;

/// Bridge binary and SDK library path configuration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BridgeConfig {
    pub binary: String,
    pub sdk_libs: String,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            binary: DEFAULT_BRIDGE_BIN.to_owned(),
            sdk_libs: DEFAULT_SDK_LIBS.to_owned(),
        }
    }
}

impl BridgeConfig {
    /// Parses `bridge = ...` and `libs = ...` overrides from optional config text.
    pub fn apply_conf(&mut self, text: &str) {
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches('"').trim_matches('\'').trim();
            if value.is_empty() {
                continue;
            }
            match key.trim() {
                "bridge" => self.binary = value.to_owned(),
                "libs" => self.sdk_libs = value.to_owned(),
                _ => {}
            }
        }
    }

    /// Resolves defaults, optional `<data_dir>/bridge.conf`, and env overrides.
    pub fn resolve(data_dir: &Path) -> Self {
        let mut cfg = Self::default();
        if let Ok(text) = std::fs::read_to_string(data_dir.join(BRIDGE_CONF)) {
            cfg.apply_conf(&text);
        }
        if let Some(bin) = std::env::var_os("VITURE_BRIDGE_BIN").and_then(|v| v.into_string().ok()) {
            let bin = bin.trim();
            if !bin.is_empty() {
                cfg.binary = bin.to_owned();
            }
        }
        if let Some(libs) = std::env::var_os("VITURE_SDK_LIBS").and_then(|v| v.into_string().ok()) {
            let libs = libs.trim();
            if !libs.is_empty() {
                cfg.sdk_libs = libs.to_owned();
            }
        }
        cfg
    }
}

/// Real-time status/error line reported by the bridge supervisor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeEvent {
    Info(String),
    Warn(String),
    Error(String),
}

#[derive(Default)]
struct Shared {
    supervisor_gen: std::sync::atomic::AtomicU64,
    relay_gen: std::sync::atomic::AtomicU64,
    stop: AtomicBool,
    relay_ready: AtomicBool,
    relay_ended: AtomicBool,
    relay_had_failure: AtomicBool,
    relay_recovered: AtomicBool,
    bridge_alive: AtomicBool,
    bridge_fatal: AtomicBool,
    bridge_spawned: AtomicBool,
    bridge_ended: AtomicBool,
    latest: Mutex<Option<(Angles, Instant)>>,
    /// Why the relay ended, to be told once.
    trouble: Mutex<Option<String>>,
    /// Buffered events from the bridge supervisor.
    events: Mutex<VecDeque<BridgeEvent>>,
}

impl Shared {
    fn push_event(&self, event: BridgeEvent) {
        let mut queue = lock(&self.events);
        if queue.len() >= MAX_EVENTS {
            queue.pop_front();
        }
        queue.push_back(event);
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct Link {
    supervisor_gen: u64,
    shared: Arc<Shared>,
    path: PathBuf,
    receiver: Option<JoinHandle<()>>,
    /// The relay runs while this is open.
    relay: Option<PipeWriter>,
    /// The bridge supervisor runs while this is open; writing `r\n` restarts `viture_udp_bridge`.
    bridge: Option<PipeWriter>,
}

/// Where the socket goes: the user's own runtime folder, or else the mod's data folder.
pub fn socket_path(runtime: Option<PathBuf>, data: &Path) -> PathBuf {
    runtime.filter(|dir| dir.is_absolute() && dir.is_dir()).unwrap_or_else(|| data.to_owned()).join(SOCKET)
}

/// Binds `path`, taking over the socket a title that crashed left there and nothing else.
fn bind(path: &Path) -> io::Result<UnixDatagram> {
    match std::fs::symlink_metadata(path) {
        Ok(found) if found.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => return Err(io::Error::new(ErrorKind::AlreadyExists, "something else has that name")),
        Err(_) => {}
    }
    let socket = UnixDatagram::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    socket.set_read_timeout(Some(WAKE))?;
    Ok(socket)
}

fn receive(socket: &UnixDatagram, shared: &Shared) {
    let mut packet = [0u8; 512];
    while !shared.stop.load(Acquire) {
        match socket.recv(&mut packet) {
            Ok(got) => {
                if let Some(pose) = parse(&packet[..got]) {
                    *lock(&shared.latest) = Some((pose, Instant::now()));
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {}
            Err(_) => std::thread::sleep(WAKE),
        }
    }
}

fn handle_bridge_line(shared: &Shared, line: &str) {
    let line = line.trim();
    if line.is_empty() {
        return;
    }
    if line == "BRIDGE:started" || line == "BRIDGE:restarted" {
        shared.bridge_alive.store(true, Release);
        shared.bridge_spawned.store(true, Release);
    } else if line.starts_with("BRIDGE:exited_quiet") {
        shared.bridge_alive.store(false, Release);
    } else if let Some(rest) = line.strip_prefix("BRIDGE:exited") {
        shared.bridge_alive.store(false, Release);
        shared.push_event(BridgeEvent::Info(format!("viture_udp_bridge exited ({})", rest.trim())));
    } else if let Some(msg) = line.strip_prefix("FATAL:") {
        shared.bridge_alive.store(false, Release);
        shared.bridge_fatal.store(true, Release);
        shared.push_event(BridgeEvent::Error(format!("auto-bridge stopped: {}", msg.trim())));
    } else if let Some(msg) = line.strip_prefix("SDK:") {
        shared.push_event(BridgeEvent::Warn(format!("viture_udp_bridge: {}", msg.trim())));
    } else {
        shared.push_event(BridgeEvent::Warn(format!("bridge supervisor: {line}")));
    }
}

impl Link {
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let socket = bind(&path)?;
        let shared = Arc::new(Shared::default());
        let theirs = shared.clone();
        let receiver = std::thread::Builder::new()
            .name("viture-headtrack".into())
            .spawn(move || receive(&socket, &theirs))?;
        Ok(Self { supervisor_gen: 0, shared, path, receiver: Some(receiver), relay: None, bridge: None })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Starts the relay with `start`, given its command line and its input, which returns the read
    /// end of the relay's errors.
    pub fn start_relay<E: Read + Send + 'static>(
        &mut self,
        port: u16,
        start: impl FnOnce(&[&str], BorrowedFd<'_>) -> io::Result<E>,
    ) -> io::Result<()> {
        let Some(path) = self.path.to_str().map(str::to_owned) else {
            return Err(io::Error::new(ErrorKind::InvalidInput, "the socket's path is not UTF-8"));
        };
        self.stop_relay();
        let gen = self.shared.relay_gen.fetch_add(1, AcqRel).wrapping_add(1);
        let (theirs, ours) = io::pipe()?;
        let errors = match start(&["python3", "-I", "-S", "-c", RELAY, &port.to_string(), &path], theirs.as_fd()) {
            Ok(errors) => errors,
            Err(err) => {
                self.shared.relay_had_failure.store(true, Release);
                return Err(err);
            }
        };
        self.relay = Some(ours);
        let shared = self.shared.clone();
        // Not joined: it ends when the relay does, and touches nothing of the host's.
        std::thread::Builder::new().name("viture-relay".into()).spawn(move || {
            let mut said = Vec::new();
            for line in BufReader::new(errors).lines() {
                match line {
                    Ok(line) => {
                        if shared.stop.load(Acquire) || shared.relay_gen.load(Acquire) != gen {
                            return;
                        }
                        let trimmed = line.trim();
                        if trimmed == "RELAY:ready" {
                            shared.relay_ready.store(true, Release);
                            if shared.relay_had_failure.swap(false, AcqRel) {
                                shared.relay_recovered.store(true, Release);
                            }
                        } else if !trimmed.is_empty() {
                            said.push(trimmed.to_owned());
                        }
                    }
                    Err(_) => break,
                }
            }
            if shared.relay_gen.load(Acquire) == gen && !shared.stop.load(Acquire) {
                shared.relay_ready.store(false, Release);
                shared.relay_had_failure.store(true, Release);
                *lock(&shared.trouble) = Some(said.join("\n"));
                shared.relay_ended.store(true, Release);
            }
        })?;
        Ok(())
    }

    /// Closes any running relay pipe without clearing prior failure history (for recovery logs).
    pub fn stop_relay(&mut self) {
        self.shared.relay_gen.fetch_add(1, AcqRel);
        self.relay = None;
        self.shared.relay_ready.store(false, Release);
        self.shared.relay_ended.store(false, Release);
    }

    pub fn relay_running(&self) -> bool {
        self.relay.is_some()
    }

    pub fn relay_ready(&self) -> bool {
        self.shared.relay_ready.load(Acquire)
    }

    pub fn poll_relay_ended(&mut self) -> bool {
        if self.shared.relay_ended.swap(false, AcqRel) {
            self.relay = None;
            return true;
        }
        false
    }

    pub fn take_relay_recovered(&self) -> bool {
        self.shared.relay_recovered.swap(false, AcqRel)
    }

    /// Starts the bridge supervisor with `start`, launching `config.binary` on the host with
    /// `LD_LIBRARY_PATH` pointing at `config.sdk_libs` (or auto-detected `viture_*linux_sdk*/libs`).
    pub fn start_bridge<E: Read + Send + 'static>(
        &mut self,
        config: &BridgeConfig,
        start: impl FnOnce(&[&str], BorrowedFd<'_>) -> io::Result<E>,
    ) -> io::Result<()> {
        self.stop_bridge();
        let gen = self.supervisor_gen.wrapping_add(1);
        self.supervisor_gen = gen;
        self.shared.supervisor_gen.store(gen, Release);
        let (theirs, ours) = io::pipe()?;
        let argv = ["python3", "-I", "-S", "-c", BRIDGE_SUPERVISOR, &config.binary, &config.sdk_libs];
        let errors = start(&argv, theirs.as_fd())?;
        self.bridge = Some(ours);
        let shared = self.shared.clone();
        // Not joined: it ends when the supervisor closes stderr, and touches nothing of the host's.
        std::thread::Builder::new().name("viture-bridge".into()).spawn(move || {
            for line in BufReader::new(errors).lines() {
                match line {
                    Ok(line) => {
                        if !shared.stop.load(Acquire) && shared.supervisor_gen.load(Acquire) == gen {
                            handle_bridge_line(&shared, &line);
                        }
                    }
                    Err(_) => break,
                }
            }
            if shared.supervisor_gen.load(Acquire) == gen {
                shared.bridge_alive.store(false, Release);
                if !shared.stop.load(Acquire) {
                    shared.bridge_ended.store(true, Release);
                    if !shared.bridge_fatal.load(Acquire) {
                        shared.push_event(BridgeEvent::Warn("bridge supervisor ended; will retry".into()));
                    }
                }
            }
        })?;
        Ok(())
    }

    /// Asks the running bridge supervisor to cleanly kill and respawn `viture_udp_bridge`.
    /// Returns `false` if no live supervisor pipe is available.
    pub fn restart_bridge(&mut self) -> bool {
        let Some(pipe) = self.bridge.as_mut() else {
            return false;
        };
        if pipe.write_all(b"r\n").and_then(|()| pipe.flush()).is_err() {
            self.bridge = None;
            self.shared.bridge_alive.store(false, Release);
            return false;
        }
        true
    }

    /// Stops the bridge supervisor and its `viture_udp_bridge` child process group.
    pub fn stop_bridge(&mut self) {
        self.supervisor_gen = self.supervisor_gen.wrapping_add(1);
        self.shared.supervisor_gen.store(self.supervisor_gen, Release);
        self.bridge = None;
        self.shared.bridge_alive.store(false, Release);
        self.shared.bridge_fatal.store(false, Release);
        self.shared.bridge_spawned.store(false, Release);
        self.shared.bridge_ended.store(false, Release);
    }

    pub fn bridge_running(&self) -> bool {
        self.bridge.is_some()
    }

    pub fn bridge_alive(&self) -> bool {
        self.shared.bridge_alive.load(Acquire)
    }

    pub fn bridge_fatal(&self) -> bool {
        self.shared.bridge_fatal.load(Acquire)
    }

    pub fn take_bridge_spawned(&self) -> bool {
        self.shared.bridge_spawned.swap(false, AcqRel)
    }

    pub fn poll_bridge_ended(&mut self) -> bool {
        if self.shared.bridge_ended.swap(false, AcqRel) {
            self.bridge = None;
            return true;
        }
        false
    }

    pub fn drain_bridge_events(&self) -> Vec<BridgeEvent> {
        lock(&self.shared.events).drain(..).collect()
    }

    /// The head's pose, if the bridge is sending.
    pub fn pose(&self) -> Option<Angles> {
        let latest = *lock(&self.shared.latest);
        latest.filter(|(_, at)| at.elapsed() < FRESH).map(|(pose, _)| pose)
    }

    /// Why the relay ended, once.
    pub fn trouble(&self) -> Option<String> {
        lock(&self.shared.trouble).take()
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.shared.stop.store(true, Release);
        self.bridge = None;
        self.relay = None;
        if let Some(receiver) = self.receiver.take() {
            let _ = receiver.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WatchdogMode {
    Probing,
    External,
    Managed,
    Fatal,
    Disabled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchdogAction {
    None,
    Start { took_over_external: bool },
    Restart { first_in_outage: bool },
    Stop,
    YieldToXrDriver,
}

/// Exponential backoff schedule for retrying the UDP 4242 relay after failure.
#[derive(Debug)]
pub struct RelayRetry {
    next_try: Option<Instant>,
    backoff: Duration,
}

impl Default for RelayRetry {
    fn default() -> Self {
        Self { next_try: None, backoff: RELAY_RETRY_INITIAL }
    }
}

impl RelayRetry {
    pub fn on_failed(&mut self, now: Instant) -> Duration {
        let wait = self.backoff;
        self.next_try = Some(now + wait);
        self.backoff = (self.backoff * 2).min(RELAY_RETRY_MAX);
        wait
    }

    pub fn on_ready(&mut self) {
        self.next_try = None;
        self.backoff = RELAY_RETRY_INITIAL;
    }

    pub fn is_due(&self, now: Instant) -> bool {
        self.next_try.is_some_and(|at| now >= at)
    }
}

/// Parses XRLinuxDriver shared-memory `key=value` state for an active VITURE device.
pub fn xr_driver_has_viture(text: &str) -> bool {
    text.lines().any(|raw| {
        let Some((k, v)) = raw.split_once('=') else {
            return false;
        };
        matches!(k.trim(), "connected_device_brand" | "connected_device_model")
            && v.trim().to_ascii_lowercase().contains("viture")
    })
}

/// Returns true if `path` exists, was updated recently, and lists a connected VITURE device.
pub fn xr_driver_viture_active(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() > XR_STATE_MAX_BYTES {
        return false;
    }
    let fresh = meta.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age <= XR_STATE_MAX_AGE);
    if !fresh {
        return false;
    }
    std::fs::read_to_string(path).is_ok_and(|text| xr_driver_has_viture(&text))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbStatus {
    NotFound,
    PermissionDenied,
    Accessible,
}

fn is_permission_denied(path: &Path) -> bool {
    matches!(
        std::fs::OpenOptions::new().read(true).write(true).open(path),
        Err(e) if e.kind() == ErrorKind::PermissionDenied
    )
}

fn probe_sys_usb(sys_usb: &Path, dev_usb: &Path) -> UsbStatus {
    let Ok(entries) = std::fs::read_dir(sys_usb) else {
        return UsbStatus::NotFound;
    };
    let mut found = false;
    for entry in entries.flatten() {
        let dir = entry.path();
        let Ok(vendor) = std::fs::read_to_string(dir.join("idVendor")) else {
            continue;
        };
        if !vendor.trim().eq_ignore_ascii_case(VITURE_VID) {
            continue;
        }
        found = true;
        let bus = std::fs::read_to_string(dir.join("busnum")).ok().and_then(|s| s.trim().parse::<u32>().ok());
        let dev = std::fs::read_to_string(dir.join("devnum")).ok().and_then(|s| s.trim().parse::<u32>().ok());
        if let (Some(bus), Some(dev)) = (bus, dev) {
            let node = dev_usb.join(format!("{bus:03}")).join(format!("{dev:03}"));
            if node.exists() && is_permission_denied(&node) {
                return UsbStatus::PermissionDenied;
            }
        }
    }
    if found { UsbStatus::Accessible } else { UsbStatus::NotFound }
}

fn probe_hidraw(sys_hidraw: &Path, dev_dir: &Path) -> UsbStatus {
    let Ok(entries) = std::fs::read_dir(sys_hidraw) else {
        return UsbStatus::NotFound;
    };
    let mut found = false;
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path().join("device").join("uevent")) else {
            continue;
        };
        let is_viture = text.lines().any(|line| {
            line.strip_prefix("HID_ID=").is_some_and(|val| {
                let mut parts = val.trim().split(':');
                let _bus = parts.next();
                parts.next().is_some_and(|vid| vid.trim_start_matches('0').eq_ignore_ascii_case(VITURE_VID))
            })
        });
        if !is_viture {
            continue;
        }
        found = true;
        let node = dev_dir.join(entry.file_name());
        if node.exists() && is_permission_denied(&node) {
            return UsbStatus::PermissionDenied;
        }
    }
    if found { UsbStatus::Accessible } else { UsbStatus::NotFound }
}

fn probe_usb_at(sys_usb: &Path, dev_usb: &Path, sys_hidraw: &Path, dev_dir: &Path) -> UsbStatus {
    let usb = probe_sys_usb(sys_usb, dev_usb);
    let hid = probe_hidraw(sys_hidraw, dev_dir);
    if usb == UsbStatus::PermissionDenied || hid == UsbStatus::PermissionDenied {
        UsbStatus::PermissionDenied
    } else if usb == UsbStatus::Accessible || hid == UsbStatus::Accessible {
        UsbStatus::Accessible
    } else {
        UsbStatus::NotFound
    }
}

/// Inspects `/sys` and `/dev` (without claiming any interface) to diagnose missing or blocked glasses.
pub fn probe_viture_usb() -> UsbStatus {
    probe_usb_at(
        Path::new("/sys/bus/usb/devices"),
        Path::new("/dev/bus/usb"),
        Path::new("/sys/class/hidraw"),
        Path::new("/dev"),
    )
}

/// Builds the single-command `udev` install line pointing at the mod's bundled `70-viture.rules`.
pub fn udev_install_command(mod_dir: &str) -> String {
    let rules = if mod_dir.trim().is_empty() {
        "~/.local/share/PengVIn/mods/viture-headtrack/70-viture.rules".to_owned()
    } else {
        let path = Path::new(mod_dir.trim()).join("70-viture.rules");
        let escaped = path.to_string_lossy().replace('\'', "'\\''");
        format!("'{escaped}'")
    };
    format!(
        "sudo install -m 0644 {rules} /etc/udev/rules.d/ && sudo udevadm control --reload-rules && sudo udevadm trigger --action=add --subsystem-match=usb --subsystem-match=hidraw"
    )
}

#[derive(Clone, Copy, Debug)]
pub struct BridgeSnapshot {
    pub auto_bridge: bool,
    pub pose_present: bool,
    pub xr_driver_active: bool,
    pub bridge_running: bool,
    pub bridge_alive: bool,
    pub bridge_fatal: bool,
    pub bridge_spawned: bool,
    pub bridge_ended: bool,
}

/// Pure state machine that decides when to start, restart, or stop the managed bridge.
#[derive(Debug)]
pub struct Watchdog {
    started_at: Instant,
    mode: WatchdogMode,
    last_pose_at: Option<Instant>,
    last_action_at: Option<Instant>,
    silent_attempts: u32,
}

impl Watchdog {
    pub fn new(now: Instant) -> Self {
        Self {
            started_at: now,
            mode: WatchdogMode::Probing,
            last_pose_at: None,
            last_action_at: None,
            silent_attempts: 0,
        }
    }

    pub fn update(&mut self, now: Instant, s: BridgeSnapshot) -> WatchdogAction {
        if !s.auto_bridge {
            let was_disabled = self.mode == WatchdogMode::Disabled;
            self.mode = WatchdogMode::Disabled;
            self.last_action_at = None;
            self.silent_attempts = 0;
            return if !was_disabled && (s.bridge_running || s.bridge_fatal) { WatchdogAction::Stop } else { WatchdogAction::None };
        }
        if self.mode == WatchdogMode::Disabled {
            self.mode = WatchdogMode::Probing;
            self.started_at = now;
            self.last_action_at = None;
            self.silent_attempts = 0;
        }
        if s.bridge_spawned {
            self.last_action_at = Some(now);
        }
        if s.bridge_fatal {
            self.mode = WatchdogMode::Fatal;
            return WatchdogAction::None;
        }
        if self.mode == WatchdogMode::Fatal {
            return WatchdogAction::None;
        }
        // Yield even if poses are still arriving or the supervisor is waiting to respawn.
        if self.mode == WatchdogMode::Managed && s.xr_driver_active {
            *self = Self::new(now);
            return if s.bridge_running { WatchdogAction::YieldToXrDriver } else { WatchdogAction::None };
        }
        if s.pose_present {
            self.last_pose_at = Some(now);
            self.silent_attempts = 0;
            if self.mode == WatchdogMode::Probing {
                self.mode = WatchdogMode::External;
            }
            return WatchdogAction::None;
        }

        match self.mode {
            WatchdogMode::Probing => {
                if s.xr_driver_active {
                    return WatchdogAction::None;
                }
                if now.saturating_duration_since(self.started_at) >= PROBE_WAIT {
                    self.mode = WatchdogMode::Managed;
                    self.last_action_at = Some(now);
                    return WatchdogAction::Start { took_over_external: false };
                }
                WatchdogAction::None
            }
            WatchdogMode::External => {
                if s.xr_driver_active {
                    return WatchdogAction::None;
                }
                if self.last_pose_at.is_some_and(|at| now.saturating_duration_since(at) >= EXTERNAL_TAKEOVER_WAIT) {
                    self.mode = WatchdogMode::Managed;
                    self.last_action_at = Some(now);
                    return WatchdogAction::Start { took_over_external: true };
                }
                WatchdogAction::None
            }
            WatchdogMode::Managed => {
                if s.bridge_ended {
                    self.last_action_at = Some(now);
                    return WatchdogAction::None;
                }
                if !s.bridge_running {
                    let ready = self
                        .last_action_at
                        .is_none_or(|at| now.saturating_duration_since(at) >= SUPERVISOR_RETRY);
                    if ready {
                        self.last_action_at = Some(now);
                        return WatchdogAction::Start { took_over_external: false };
                    }
                    return WatchdogAction::None;
                }
                if !s.bridge_alive {
                    return WatchdogAction::None;
                }
                let last_action = self.last_action_at.unwrap_or(self.started_at);
                let streaming_stopped = self.last_pose_at.is_some_and(|pose_at| pose_at > last_action);
                let due = if streaming_stopped {
                    let pose_at = self.last_pose_at.unwrap();
                    now.saturating_duration_since(pose_at) >= DISCONNECT_WAIT
                } else {
                    let extra = Duration::from_secs(2 * u64::from(self.silent_attempts.saturating_sub(1)));
                    let wait = (STARTUP_GRACE + extra).min(MAX_RETRY_WAIT);
                    now.saturating_duration_since(last_action) >= wait
                };
                if due {
                    let first_in_outage = self.silent_attempts == 0;
                    self.silent_attempts = self.silent_attempts.saturating_add(1);
                    self.last_action_at = Some(now);
                    WatchdogAction::Restart { first_in_outage }
                } else {
                    WatchdogAction::None
                }
            }
            WatchdogMode::Fatal | WatchdogMode::Disabled => WatchdogAction::None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::process::{Child, Command, Stdio};

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("viture-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn until<T>(mut check: impl FnMut() -> Option<T>) -> T {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(got) = check() {
                return got;
            }
            assert!(Instant::now() < end, "nothing within 10 s");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn spawn(child: &mut Option<Child>, argv: &[&str], input: BorrowedFd<'_>) -> io::Result<std::process::ChildStderr> {
        let mut started = Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::from(input.try_clone_to_owned()?))
            .stderr(Stdio::piped())
            .spawn()?;
        let errors = started.stderr.take().unwrap();
        *child = Some(started);
        Ok(errors)
    }

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn poses_sent_to_the_socket_arrive_and_grow_old() {
        let dir = folder("direct");
        let link = Link::open(socket_path(Some(dir.clone()), Path::new("/nowhere"))).unwrap();
        assert_eq!(std::fs::metadata(link.path()).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(link.pose(), None);
        let bridge = UnixDatagram::unbound().unwrap();
        for packet in ["1,2,3", "nan,0,0", "junk"] {
            bridge.send_to(packet.as_bytes(), link.path()).unwrap();
        }
        assert_eq!(until(|| link.pose()), Angles { yaw: 1.0, pitch: 2.0, roll: 3.0 });
        std::thread::sleep(FRESH + WAKE);
        assert_eq!(link.pose(), None, "a bridge that stopped is not a head held still");

        let path = link.path().to_owned();
        let closing = Instant::now();
        drop(link);
        assert!(closing.elapsed() < Duration::from_secs(1));
        assert!(!path.exists());
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn a_socket_left_behind_is_taken_over_and_a_file_is_not() {
        let dir = folder("stale");
        let path = dir.join(SOCKET);
        drop(UnixDatagram::bind(&path).unwrap());
        assert!(path.exists());
        drop(Link::open(path.clone()).unwrap());
        std::fs::write(&path, "mine").unwrap();
        assert!(Link::open(path.clone()).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"mine");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_socket_goes_to_the_runtime_folder_when_there_is_one() {
        let dir = folder("where");
        let data = Path::new("/data");
        for (runtime, want) in [
            (Some(dir.clone()), dir.join(SOCKET)),
            (Some("relative".into()), data.join(SOCKET)),
            (Some("/no/such/folder".into()), data.join(SOCKET)),
            (None, data.join(SOCKET)),
        ] {
            assert_eq!(socket_path(runtime, data), want);
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn the_relay_passes_udp_on_and_ends_with_the_link() {
        let dir = folder("relay");
        let mut link = Link::open(dir.join(SOCKET)).unwrap();
        let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut child = None;
        link.start_relay(port, |argv, input| spawn(&mut child, argv, input)).unwrap();
        let bridge = UdpSocket::bind("127.0.0.1:0").unwrap();
        let pose = until(|| {
            let _ = bridge.send_to(b"-4.5,6,0", ("127.0.0.1", port));
            link.pose()
        });
        assert_eq!(pose, Angles { yaw: -4.5, pitch: 6.0, roll: 0.0 });

        // OpenTrack uses the same live relay when XRLinuxDriver takes over.
        let packet = [0.0_f64, 0.0, 0.0, 12.0, -5.0, 1.5].map(f64::to_le_bytes).concat();
        let expected = Angles { yaw: 12.0, pitch: -5.0, roll: 1.5 };
        until(|| {
            bridge.send_to(&packet, ("127.0.0.1", port)).unwrap();
            (link.pose() == Some(expected)).then_some(())
        });
        assert_eq!(link.trouble(), None);
        drop(link);
        let mut child = child.unwrap();
        assert!(until(|| child.try_wait().unwrap()).success());
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn a_port_in_use_is_told_once_and_the_socket_still_works() {
        let dir = folder("taken");
        let mut link = Link::open(dir.join(SOCKET)).unwrap();
        let holder = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let mut child = None;
        link.start_relay(port, |argv, input| spawn(&mut child, argv, input)).unwrap();
        let why = until(|| link.trouble());
        assert!(why.contains("Address already in use"), "{why}");
        assert_eq!(link.trouble(), None);
        UnixDatagram::unbound().unwrap().send_to(b"1,1,1", link.path()).unwrap();
        until(|| link.pose());
        assert!(!child.unwrap().wait().unwrap().success());
        drop(link);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn the_bridge_supervisor_starts_restarts_and_stops_cleanly() {
        let dir = folder("sup");
        let libs = dir.join("viture_one_linux_sdk_1.0.7").join("libs");
        std::fs::create_dir_all(&libs).unwrap();
        let log_file = dir.join("runs.log");
        let fake = dir.join("fake_bridge");
        write_script(
            &fake,
            &format!(
                "#!/usr/bin/env python3\nimport os, signal, sys, time\nwith open({:?}, 'a') as f:\n    f.write(f'{{os.getpid()}}|{{os.environ.get(\"LD_LIBRARY_PATH\", \"\")}}\\n')\nsignal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\nwhile True:\n    time.sleep(0.05)\n",
                log_file
            ),
        );
        let cfg = BridgeConfig {
            binary: fake.to_string_lossy().into_owned(),
            sdk_libs: libs.to_string_lossy().into_owned(),
        };
        let mut link = Link::open(dir.join(SOCKET)).unwrap();
        let mut child = None;
        link.start_bridge(&cfg, |argv, input| spawn(&mut child, argv, input)).unwrap();
        let first_line = until(|| {
            let text = std::fs::read_to_string(&log_file).ok()?;
            text.lines().next().map(str::to_owned)
        });
        assert!(first_line.contains(&*libs.to_string_lossy()), "{first_line}");
        until(|| link.bridge_alive().then_some(()));
        assert!(link.restart_bridge());
        let second_pid = until(|| {
            let text = std::fs::read_to_string(&log_file).ok()?;
            let mut lines = text.lines();
            let first = lines.next()?.split('|').next()?;
            let second = lines.next()?.split('|').next()?;
            (first != second).then(|| second.to_owned())
        });
        drop(link);
        let mut sup = child.unwrap();
        assert!(until(|| sup.try_wait().unwrap()).success());
        assert!(!Path::new(&format!("/proc/{second_pid}")).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn missing_bridge_binary_reports_fatal_once() {
        let dir = folder("missing");
        let cfg = BridgeConfig {
            binary: dir.join("nope").to_string_lossy().into_owned(),
            sdk_libs: String::new(),
        };
        let mut link = Link::open(dir.join(SOCKET)).unwrap();
        let mut child = None;
        link.start_bridge(&cfg, |argv, input| spawn(&mut child, argv, input)).unwrap();
        until(|| link.bridge_fatal().then_some(()));
        let events = link.drain_bridge_events();
        assert!(events.iter().any(|e| matches!(e, BridgeEvent::Error(_))), "{events:?}");
        assert!(!child.unwrap().wait().unwrap().success());
        drop(link);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn bridge_conf_parses_overrides() {
        let mut cfg = BridgeConfig::default();
        cfg.apply_conf("# comment\nbridge = \"/opt/viture/bridge\"\nlibs = '/opt/viture/libs'\nignored = 1\n");
        assert_eq!(cfg.binary, "/opt/viture/bridge");
        assert_eq!(cfg.sdk_libs, "/opt/viture/libs");
    }

    #[test]
    fn watchdog_probes_external_and_recovers_after_disconnect() {
        let t0 = Instant::now();
        let snap = |auto, pose, running, alive, fatal, spawned, ended| BridgeSnapshot {
            auto_bridge: auto,
            pose_present: pose,
            xr_driver_active: false,
            bridge_running: running,
            bridge_alive: alive,
            bridge_fatal: fatal,
            bridge_spawned: spawned,
            bridge_ended: ended,
        };

        // External bridge already running at startup -> never spawns managed bridge.
        let mut wd = Watchdog::new(t0);
        assert_eq!(wd.update(t0 + Duration::from_millis(200), snap(true, true, false, false, false, false, false)), WatchdogAction::None);
        assert_eq!(wd.update(t0 + Duration::from_secs(2), snap(true, false, false, false, false, false, false)), WatchdogAction::None);
        assert_eq!(
            wd.update(t0 + Duration::from_secs(4), snap(true, false, false, false, false, false, false)),
            WatchdogAction::Start { took_over_external: true }
        );

        // No external bridge -> auto-starts after PROBE_WAIT, waits STARTUP_GRACE, then restarts with backoff.
        let mut wd = Watchdog::new(t0);
        assert_eq!(wd.update(t0 + Duration::from_millis(400), snap(true, false, false, false, false, false, false)), WatchdogAction::None);
        assert_eq!(
            wd.update(t0 + Duration::from_millis(900), snap(true, false, false, false, false, false, false)),
            WatchdogAction::Start { took_over_external: false }
        );
        // Active stream starts, then cable unplugs.
        assert_eq!(wd.update(t0 + Duration::from_secs(2), snap(true, true, true, true, false, false, false)), WatchdogAction::None);
        assert_eq!(wd.update(t0 + Duration::from_secs(3), snap(true, false, true, true, false, false, false)), WatchdogAction::None);
        assert_eq!(
            wd.update(t0 + Duration::from_secs(4), snap(true, false, true, true, false, false, false)),
            WatchdogAction::Restart { first_in_outage: true }
        );
        // Does not kill freshly restarted bridge before STARTUP_GRACE.
        assert_eq!(wd.update(t0 + Duration::from_secs(7), snap(true, false, true, true, false, false, false)), WatchdogAction::None);
        // Retries gently if still unplugged.
        assert_eq!(
            wd.update(t0 + Duration::from_secs(10), snap(true, false, true, true, false, false, false)),
            WatchdogAction::Restart { first_in_outage: false }
        );
        // Does not send restart while child is already exited (supervisor handles respawn backoff).
        assert_eq!(wd.update(t0 + Duration::from_secs(30), snap(true, false, true, false, false, false, false)), WatchdogAction::None);
        // Reconnect resets outage state.
        assert_eq!(wd.update(t0 + Duration::from_secs(31), snap(true, true, true, true, false, false, false)), WatchdogAction::None);
        assert_eq!(
            wd.update(t0 + Duration::from_secs(33), snap(true, false, true, true, false, false, false)),
            WatchdogAction::Restart { first_in_outage: true }
        );
        // Disabling stops managed bridge.
        assert_eq!(wd.update(t0 + Duration::from_secs(34), snap(false, false, true, true, false, false, false)), WatchdogAction::Stop);
        // Disabling after a fatal error (even with no running process) emits Stop to clear bridge_fatal.
        assert_eq!(wd.update(t0 + Duration::from_secs(35), snap(true, false, false, false, true, false, false)), WatchdogAction::None);
        assert_eq!(wd.update(t0 + Duration::from_secs(36), snap(false, false, false, false, true, false, false)), WatchdogAction::Stop);
        assert_eq!(wd.update(t0 + Duration::from_secs(37), snap(false, false, false, false, true, false, false)), WatchdogAction::None);
    }

    #[test]
    fn quiet_exit_clears_bridge_alive() {
        let shared = Shared::default();
        handle_bridge_line(&shared, "BRIDGE:started");
        assert!(shared.bridge_alive.load(Acquire));
        handle_bridge_line(&shared, "BRIDGE:exited_quiet rc=1 retry_in=2.0s");
        assert!(!shared.bridge_alive.load(Acquire));
    }

    #[test]
    fn relay_retries_after_port_is_freed() {
        let dir = folder("relay-retry");
        let mut link = Link::open(dir.join(SOCKET)).unwrap();
        let holder = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = holder.local_addr().unwrap().port();
        let mut first = None;
        link.start_relay(port, |argv, input| spawn(&mut first, argv, input)).unwrap();
        let why = until(|| link.trouble());
        assert!(why.contains("Address already in use"), "{why}");
        until(|| link.poll_relay_ended().then_some(()));
        assert!(!first.unwrap().wait().unwrap().success());

        drop(holder);
        let mut second = None;
        link.start_relay(port, |argv, input| spawn(&mut second, argv, input)).unwrap();
        until(|| link.relay_ready().then_some(()));
        assert!(link.take_relay_recovered());
        assert!(!link.take_relay_recovered());

        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let pose = until(|| {
            let _ = sender.send_to(b"-2.0,3.5,0.25", ("127.0.0.1", port));
            link.pose()
        });
        assert_eq!(pose, Angles { yaw: -2.0, pitch: 3.5, roll: 0.25 });
        drop(link);
        assert!(until(|| second.as_mut().unwrap().try_wait().unwrap()).success());
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn relay_retry_backoff_caps_and_resets() {
        let t0 = Instant::now();
        let mut r = RelayRetry::default();
        assert!(!r.is_due(t0));
        assert_eq!(r.on_failed(t0), Duration::from_secs(5));
        assert!(!r.is_due(t0 + Duration::from_secs(4)));
        assert!(r.is_due(t0 + Duration::from_secs(5)));
        assert_eq!(r.on_failed(t0 + Duration::from_secs(5)), Duration::from_secs(10));
        assert_eq!(r.on_failed(t0 + Duration::from_secs(15)), Duration::from_secs(20));
        assert_eq!(r.on_failed(t0 + Duration::from_secs(35)), Duration::from_secs(30));
        assert_eq!(r.on_failed(t0 + Duration::from_secs(65)), Duration::from_secs(30));
        r.on_ready();
        assert!(!r.is_due(t0 + Duration::from_secs(200)));
        assert_eq!(r.on_failed(t0 + Duration::from_secs(200)), Duration::from_secs(5));
    }

    #[test]
    fn xr_driver_state_detects_viture_and_ignores_others_or_stale() {
        assert!(xr_driver_has_viture("heartbeat=123\nconnected_device_brand=VITURE\nconnected_device_model=Pro XR\n"));
        assert!(xr_driver_has_viture("connected_device_model=Viture One"));
        assert!(!xr_driver_has_viture("connected_device_brand=XREAL\nconnected_device_model=Air 2\n"));
        assert!(!xr_driver_has_viture("connected_device_brand=\nconnected_device_model=\n"));

        let dir = folder("xr-state");
        let path = dir.join("xr_driver_state");
        std::fs::write(&path, "connected_device_brand=VITURE\n").unwrap();
        assert!(xr_driver_viture_active(&path));
        std::fs::write(&path, "connected_device_brand=XREAL\n").unwrap();
        assert!(!xr_driver_viture_active(&path));
        assert!(!xr_driver_viture_active(&dir.join("missing")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn usb_probe_reports_missing_denied_and_accessible() {
        let dir = folder("usb-probe");
        let (sys_usb, dev_usb) = (dir.join("sys_usb"), dir.join("dev_usb"));
        let (sys_hid, dev_dir) = (dir.join("sys_hid"), dir.join("dev"));
        for p in [&sys_usb, &dev_usb, &sys_hid, &dev_dir] {
            std::fs::create_dir_all(p).unwrap();
        }
        assert_eq!(probe_usb_at(&sys_usb, &dev_usb, &sys_hid, &dev_dir), UsbStatus::NotFound);

        let dev = sys_usb.join("1-2");
        std::fs::create_dir_all(&dev).unwrap();
        std::fs::write(dev.join("idVendor"), "35ca\n").unwrap();
        std::fs::write(dev.join("busnum"), "1\n").unwrap();
        std::fs::write(dev.join("devnum"), "5\n").unwrap();
        let node = dev_usb.join("001").join("005");
        std::fs::create_dir_all(node.parent().unwrap()).unwrap();
        std::fs::write(&node, b"").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(probe_usb_at(&sys_usb, &dev_usb, &sys_hid, &dev_dir), UsbStatus::Accessible);

        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root ignores mode 0000; only assert PermissionDenied when running unprivileged.
        if is_permission_denied(&node) {
            assert_eq!(probe_usb_at(&sys_usb, &dev_usb, &sys_hid, &dev_dir), UsbStatus::PermissionDenied);
        }

        let hid = sys_hid.join("hidraw9").join("device");
        std::fs::create_dir_all(&hid).unwrap();
        std::fs::write(hid.join("uevent"), "HID_ID=0003:000035CA:00001019\n").unwrap();
        let hnode = dev_dir.join("hidraw9");
        std::fs::write(&hnode, b"").unwrap();
        std::fs::set_permissions(&node, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&hnode, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(probe_usb_at(&sys_usb, &dev_usb, &sys_hid, &dev_dir), UsbStatus::Accessible);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn udev_command_quotes_mod_dir_and_triggers_add() {
        let cmd = udev_install_command("/home/user/my mods/viture-headtrack");
        assert!(cmd.contains("'/home/user/my mods/viture-headtrack/70-viture.rules'"), "{cmd}");
        assert!(cmd.contains("--action=add --subsystem-match=usb --subsystem-match=hidraw"), "{cmd}");
        let quoted = udev_install_command("/home/user/o'reilly/viture-headtrack");
        assert!(quoted.contains(r"'/home/user/o'\''reilly/viture-headtrack/70-viture.rules'"), "{quoted}");
        let fallback = udev_install_command("");
        assert!(fallback.contains("~/.local/share/PengVIn/mods/viture-headtrack/70-viture.rules"), "{fallback}");
    }

    #[test]
    fn watchdog_defers_to_active_xr_driver() {
        let t0 = Instant::now();
        let snap = |pose, xr| BridgeSnapshot {
            auto_bridge: true,
            pose_present: pose,
            xr_driver_active: xr,
            bridge_running: false,
            bridge_alive: false,
            bridge_fatal: false,
            bridge_spawned: false,
            bridge_ended: false,
        };
        let mut wd = Watchdog::new(t0);
        assert_eq!(wd.update(t0 + Duration::from_secs(5), snap(false, true)), WatchdogAction::None);
        assert_eq!(wd.update(t0 + Duration::from_secs(6), snap(false, false)), WatchdogAction::Start { took_over_external: false });

        let mut wd = Watchdog::new(t0);
        assert_eq!(wd.update(t0 + Duration::from_millis(100), snap(true, true)), WatchdogAction::None);
        assert_eq!(wd.update(t0 + Duration::from_secs(10), snap(false, true)), WatchdogAction::None);
        assert_eq!(wd.update(t0 + Duration::from_secs(11), snap(false, false)), WatchdogAction::Start { took_over_external: true });
    }

    #[test]
    fn watchdog_yields_a_managed_bridge_when_xr_driver_appears() {
        let t0 = Instant::now();
        let idle = BridgeSnapshot {
            auto_bridge: true,
            pose_present: false,
            xr_driver_active: false,
            bridge_running: false,
            bridge_alive: false,
            bridge_fatal: false,
            bridge_spawned: false,
            bridge_ended: false,
        };

        // Yield both during streaming and while the supervisor waits to respawn.
        for streaming in [true, false] {
            let mut wd = Watchdog::new(t0);
            assert_eq!(wd.update(t0 + PROBE_WAIT, idle), WatchdogAction::Start { took_over_external: false });
            let handoff = BridgeSnapshot {
                pose_present: streaming,
                xr_driver_active: true,
                bridge_running: true,
                bridge_alive: streaming,
                ..idle
            };
            assert_eq!(wd.update(t0 + Duration::from_secs(2), handoff), WatchdogAction::YieldToXrDriver);
            let waiting = BridgeSnapshot { xr_driver_active: true, ..idle };
            assert_eq!(wd.update(t0 + Duration::from_secs(20), waiting), WatchdogAction::None);

            // External poses still work and prevent takeover after XRLinuxDriver goes away.
            let external = BridgeSnapshot { pose_present: true, ..waiting };
            let last_pose = t0 + Duration::from_secs(21);
            assert_eq!(wd.update(last_pose, external), WatchdogAction::None);
            assert_eq!(wd.update(last_pose + Duration::from_secs(1), idle), WatchdogAction::None);
            assert_eq!(
                wd.update(last_pose + EXTERNAL_TAKEOVER_WAIT, idle),
                WatchdogAction::Start { took_over_external: true }
            );
        }
    }
}
