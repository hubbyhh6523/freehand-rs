//! Secure, opt-in IPC entry point for the independent health monitor.
//!
//! The wire format is one bounded JSON object per Unix-domain connection.  The
//! server never listens on TCP: filesystem permissions plus same-uid peer
//! credentials keep this a local protocol.  Registration and baseline state is
//! intentionally process-local; a monitor restart forgets pending bindings and
//! therefore cannot turn a missing observation into a healthy one.

use crate::gap_monitor::{BoundCall, RegisteredService};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const PROTOCOL_VERSION: u8 = 1;
const MAX_REQUEST_BYTES: usize = 8 * 1024;
const MAX_ENDPOINT_BYTES: usize = 1024;
const MAX_ID_BYTES: usize = 32;
const MAX_BOOT_TIMESTAMP_AGE: Duration = Duration::from_secs(5);
const MAX_CLOCK_SAMPLE_SKEW: Duration = Duration::from_millis(1);
const MAX_PENDING_REGISTRATIONS: usize = 1024;

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Register {
        endpoint: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_token: Option<String>,
    },
    Baseline {
        instance_id: String,
    },
    Timeout {
        call_token: String,
        triggered_at_boot_nanos: u64,
    },
    Observe {
        instance_id: String,
        // Kept for wire compatibility, but never used as ordering evidence:
        // wall clocks can step backwards or forwards independently.
        triggered_at_unix_nanos: i64,
        // This must be read from Linux CLOCK_BOOTTIME by the trigger caller.
        // It is the only timestamp accepted for baseline ordering.
        triggered_at_boot_nanos: Option<u64>,
    },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum Response {
    Ok {
        ok: bool,
        protocol: u8,
        status: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        instance_id: Option<String>,
    },
    Error {
        ok: bool,
        protocol: u8,
        error: String,
    },
}

impl Response {
    fn ok(status: &str) -> Self {
        Self::Ok {
            ok: true,
            protocol: PROTOCOL_VERSION,
            status: status.to_owned(),
            instance_id: None,
        }
    }

    fn registered(id: String) -> Self {
        Self::Ok {
            ok: true,
            protocol: PROTOCOL_VERSION,
            status: "registered".to_owned(),
            instance_id: Some(id),
        }
    }

    fn error(error: &str) -> Self {
        Self::Error {
            ok: false,
            protocol: PROTOCOL_VERSION,
            error: error.to_owned(),
        }
    }
}

struct PendingRegistration {
    service: RegisteredService,
    call_token: Option<String>,
}

struct BoundBaseline {
    call: BoundCall,
    boot_nanos: u64,
    call_token: Option<String>,
}

struct MonitorState {
    registrations: HashMap<String, PendingRegistration>,
    bound: HashMap<String, BoundBaseline>,
    tokens: HashMap<String, String>,
}

impl MonitorState {
    fn new() -> Self {
        Self {
            registrations: HashMap::new(),
            bound: HashMap::new(),
            tokens: HashMap::new(),
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == MAX_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn token_event(token: &str) -> Option<crate::gap_delivery::Id> {
    if !valid_id(token) {
        return None;
    }
    let mut id = [0u8; 16];
    for (i, byte) in id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&token[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(crate::gap_delivery::Id(id))
}

fn request_allowed(request: &Request) -> bool {
    match request {
        Request::Register {
            endpoint,
            call_token,
        } => {
            call_token.as_deref().is_none_or(valid_id)
                && !endpoint.is_empty()
                && endpoint.len() <= MAX_ENDPOINT_BYTES
                && crate::gap_probe::endpoint_allowed(endpoint)
        }
        Request::Timeout { call_token, .. } => valid_id(call_token),
        Request::Baseline { instance_id } | Request::Observe { instance_id, .. } => {
            valid_id(instance_id)
        }
    }
}

/// Read Linux's clock that is monotonic across suspend and has one origin for
/// the whole boot.  There is deliberately no wall-clock fallback: a fallback
/// cannot prove that a baseline preceded a trigger.
#[cfg(target_os = "linux")]
pub(crate) fn boot_nanos_now() -> Option<u64> {
    let mut timestamp = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `timestamp` is a valid writable timespec and clock_gettime only
    // writes that object.
    let result = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut timestamp) };
    if result != 0 || timestamp.tv_sec < 0 || !(0..1_000_000_000).contains(&timestamp.tv_nsec) {
        return None;
    }
    let seconds = u64::try_from(timestamp.tv_sec).ok()?;
    seconds
        .checked_mul(1_000_000_000)?
        .checked_add(u64::try_from(timestamp.tv_nsec).ok()?)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn boot_nanos_now() -> Option<u64> {
    None
}

/// Convert a boot-clock trigger timestamp to this process's `Instant` only
/// after checking it against the same boot clock. The caller bounds the gap
/// between the `Instant` and boot-clock samples, including time spent asleep.
/// The estimate can be earlier than the trigger by at most that sampling gap.
fn trigger_instant(
    triggered_boot_nanos: u64,
    now_boot_nanos: u64,
    now_instant: Instant,
) -> Option<Instant> {
    let age = Duration::from_nanos(now_boot_nanos.checked_sub(triggered_boot_nanos)?);
    if age > MAX_BOOT_TIMESTAMP_AGE {
        return None;
    }
    now_instant.checked_sub(age)
}

async fn handle_request(
    request: Request,
    state: &mut MonitorState,
    log_directory: &Path,
) -> Response {
    if !request_allowed(&request) {
        return Response::error("invalid_request");
    }
    // Translate token triggers into the existing single-use ordered observe path.
    let request = match request {
        Request::Timeout {
            call_token,
            triggered_at_boot_nanos,
        } => {
            let Some(event) = token_event(&call_token) else {
                return Response::error("invalid_request");
            };
            match crate::gap_delivery::has_timeout(log_directory, event, triggered_at_boot_nanos) {
                Ok(true) => return Response::ok("scheduled"),
                Err(_) => return Response::error("delivery_unknown"),
                Ok(false) => {}
            }
            let Some(instance_id) = state.tokens.get(&call_token).cloned() else {
                return Response::error("unknown_call");
            };
            Request::Observe {
                instance_id,
                triggered_at_unix_nanos: 0,
                triggered_at_boot_nanos: Some(triggered_at_boot_nanos),
            }
        }
        other => other,
    };
    match request {
        Request::Timeout { .. } => unreachable!(),
        Request::Register {
            endpoint,
            call_token,
        } => {
            if state.registrations.len() + state.bound.len() >= MAX_PENDING_REGISTRATIONS {
                return Response::error("too_many_registrations");
            }
            if call_token
                .as_ref()
                .is_some_and(|token| state.tokens.contains_key(token))
            {
                return Response::error("duplicate_call");
            }
            match RegisteredService::register(endpoint, log_directory.to_path_buf()) {
                Ok(service) => {
                    let id = service.instance_id().to_owned();
                    if let Some(token) = &call_token {
                        state.tokens.insert(token.clone(), id.clone());
                    }
                    state.registrations.insert(
                        id.clone(),
                        PendingRegistration {
                            service,
                            call_token,
                        },
                    );
                    Response::registered(id)
                }
                Err(_) => Response::error("registration_failed"),
            }
        }
        Request::Baseline { instance_id } => {
            let Some(pending) = state.registrations.remove(&instance_id) else {
                // This also covers a monitor restart: no in-memory binding is
                // treated as eligible, even if an old receipt log exists.
                return Response::error("unknown_instance");
            };
            if let Some(token) = &pending.call_token {
                state.tokens.remove(token);
            }
            let baseline = match pending.call_token.as_deref().and_then(token_event) {
                Some(event) => pending.service.baseline_for_event(event).await,
                None => pending.service.baseline().await,
            };
            match baseline {
                Ok(bound) => {
                    let Some(boot_nanos) = boot_nanos_now() else {
                        return Response::error("baseline_unknown");
                    };
                    if let Some(token) = &pending.call_token {
                        state.tokens.insert(token.clone(), instance_id.clone());
                    }
                    state.bound.insert(
                        instance_id,
                        BoundBaseline {
                            call: bound,
                            boot_nanos,
                            call_token: pending.call_token,
                        },
                    );
                    Response::ok("baseline_confirmed")
                }
                Err(_) => Response::error("baseline_unknown"),
            }
        }
        Request::Observe {
            instance_id,
            triggered_at_unix_nanos: _,
            triggered_at_boot_nanos,
        } => {
            let Some(bound) = state.bound.remove(&instance_id) else {
                return Response::error("unknown_instance");
            };
            if let Some(token) = &bound.call_token {
                state.tokens.remove(token);
            }
            let Some(triggered_boot_nanos) = triggered_at_boot_nanos else {
                // Old wall-clock-only requests cannot establish ordering.
                return Response::error("unknown");
            };
            let Some(before_boot_nanos) = boot_nanos_now() else {
                return Response::error("unknown");
            };
            let now_instant = Instant::now();
            let Some(now_boot_nanos) = boot_nanos_now() else {
                return Response::error("unknown");
            };
            let Some(sample_gap) = now_boot_nanos.checked_sub(before_boot_nanos) else {
                return Response::error("unknown");
            };
            if Duration::from_nanos(sample_gap) > MAX_CLOCK_SAMPLE_SKEW {
                return Response::error("unknown");
            }
            if triggered_boot_nanos <= bound.boot_nanos {
                return Response::error("unknown");
            }
            let Some(triggered) =
                trigger_instant(triggered_boot_nanos, now_boot_nanos, now_instant)
            else {
                return Response::error("unknown");
            };
            match bound.call.trigger(triggered, Some(triggered_boot_nanos)) {
                Ok(scheduled) => {
                    // The caller receives an acknowledgement without waiting
                    // for any future probe or delivery window.
                    tokio::spawn(async move {
                        let _ = scheduled.deliver().await;
                    });
                    Response::ok("scheduled")
                }
                Err(_) => Response::error("delivery_unknown"),
            }
        }
    }
}

#[cfg(unix)]
fn absolute_path(path: &Path) -> io::Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

#[cfg(unix)]
fn secure_parent(path: &Path) -> io::Result<PathBuf> {
    let absolute = absolute_path(path)?;
    let parent = absolute
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "socket has no parent"))?;
    let mut current = PathBuf::from("/");
    for component in parent.components() {
        use std::path::Component;
        if let Component::Normal(part) = component {
            current.push(part);
            let metadata = std::fs::symlink_metadata(&current)?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe socket parent",
                ));
            }
            let mode = metadata.mode();
            // A root-owned 0755 ancestor is safe: it cannot be replaced by
            // the caller.  Reject writable ancestors unless they are sticky,
            // while the final socket itself is always created as 0600.
            if mode & 0o022 != 0 && mode & 0o1000 == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe socket parent",
                ));
            }
        }
    }
    Ok(absolute)
}

#[cfg(unix)]
fn validate_log_directory(path: &Path) -> io::Result<()> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "log directory must be absolute",
        ));
    }
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.file_type().is_symlink()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o7077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe log directory",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn prepare_socket_path(path: &Path) -> io::Result<()> {
    use std::os::unix::net::UnixStream;

    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(());
    };
    if metadata.file_type().is_symlink()
        || !metadata.file_type().is_socket()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe existing monitor socket",
        ));
    }
    match UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "monitor socket is already active",
        )),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            std::fs::remove_file(path)?;
            Ok(())
        }
        Err(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "monitor socket cannot be reclaimed",
        )),
    }
}

#[cfg(unix)]
async fn serve(socket_path: PathBuf, log_directory: PathBuf) -> io::Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    let socket_path = secure_parent(&socket_path)?;
    validate_log_directory(&log_directory)?;
    prepare_socket_path(&socket_path)?;
    let listener = UnixListener::bind(&socket_path)?;
    std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
    let mut state = MonitorState::new();

    loop {
        let (stream, _) = listener.accept().await?;
        if !same_user(&stream) {
            continue;
        }
        let (read, mut write) = stream.into_split();
        let reader = BufReader::new(read);
        let mut line = Vec::new();
        let mut limited = reader.take((MAX_REQUEST_BYTES + 1) as u64);
        let read_result =
            tokio::time::timeout(Duration::from_secs(2), limited.read_until(b'\n', &mut line))
                .await;
        let response = if read_result.is_err()
            || read_result.is_ok_and(|result| result.is_err())
            || line.len() > MAX_REQUEST_BYTES
            || !line.ends_with(b"\n")
        {
            Response::error("invalid_request")
        } else {
            match serde_json::from_slice::<Request>(&line[..line.len() - 1]) {
                Ok(request) => handle_request(request, &mut state, &log_directory).await,
                Err(_) => Response::error("invalid_request"),
            }
        };
        let mut output =
            serde_json::to_vec(&response).unwrap_or_else(|_| b"{\"ok\":false}\n".to_vec());
        output.push(b'\n');
        let _ = write.write_all(&output).await;
    }
}

#[cfg(unix)]
fn same_user(stream: &tokio::net::UnixStream) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::mem::MaybeUninit;
        use std::os::unix::io::AsRawFd;
        let mut credentials = MaybeUninit::<libc::ucred>::uninit();
        let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        let result = unsafe {
            libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                credentials.as_mut_ptr().cast(),
                &mut length,
            )
        };
        result == 0 && unsafe { credentials.assume_init() }.uid == unsafe { libc::geteuid() }
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        // The socket is mode 0600 and its parents are checked above.  On
        // platforms without SO_PEERCRED, the filesystem boundary is the local
        // authentication mechanism.
        let _ = stream;
        true
    }
}

#[cfg(not(unix))]
async fn serve(_socket_path: PathBuf, _log_directory: PathBuf) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "secure local monitor IPC unavailable",
    ))
}

/// Per-bash opt-in. Only the operator-provided monitor socket enables it;
/// creating a call never registers or probes anything.
#[cfg(target_os = "linux")]
pub(crate) struct BashMonitorCall {
    socket: PathBuf,
    intent_directory: PathBuf,
    token: String,
}

#[cfg(target_os = "linux")]
impl BashMonitorCall {
    pub(crate) fn from_socket(socket: PathBuf) -> Option<Self> {
        use ring::rand::{SecureRandom, SystemRandom};
        use std::os::unix::ffi::OsStrExt;
        if !socket.is_absolute() || socket.as_os_str().as_bytes().len() > 100 {
            return None;
        }
        let mut bytes = [0u8; 16];
        SystemRandom::new().fill(&mut bytes).ok()?;
        let token = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let intent_directory = std::env::var_os("FREEHAND_HEALTH_MONITOR_INTENT_DIR")
            .map(PathBuf::from)
            .or_else(|| socket.parent().map(Path::to_path_buf))?;
        Some(Self {
            socket,
            intent_directory,
            token,
        })
    }

    pub(crate) fn from_env() -> Option<Self> {
        Self::from_socket(PathBuf::from(std::env::var_os(
            "FREEHAND_HEALTH_MONITOR_SOCKET",
        )?))
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// Capture the timeout before scheduling IO; cleanup never waits on it.
    /// A crash before the detached task persists its intent remains unobservable.
    pub(crate) fn on_timeout(self) {
        let Some(triggered_at_boot_nanos) = boot_nanos_now() else {
            return;
        };
        tokio::spawn(async move {
            self.deliver_timeout(triggered_at_boot_nanos).await;
        });
    }

    async fn deliver_timeout(self, triggered_at_boot_nanos: u64) {
        use crate::gap_intent::{self, State};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let directory = self.intent_directory.clone();
        let token = self.token.clone();
        // Do not send at all until the intent has been fsynced. A failed or
        // cancelled write may still have persisted and is never called lost.
        if !matches!(
            tokio::task::spawn_blocking(move || gap_intent::append(
                &directory,
                &token,
                State::Intent
            ))
            .await,
            Ok(Ok(()))
        ) {
            return;
        }
        let result = tokio::time::timeout(Duration::from_secs(1), async {
            let mut stream = match tokio::net::UnixStream::connect(&self.socket).await {
                Ok(stream) => stream,
                // No byte has been written for this single attempt.
                Err(_) => return Some(State::Lost),
            };
            let mut bytes = serde_json::to_vec(&Request::Timeout {
                call_token: self.token.clone(),
                triggered_at_boot_nanos,
            })
            .ok()?;
            bytes.push(b'\n');
            if stream.write_all(&bytes).await.is_err() {
                return None;
            }
            let mut line = Vec::new();
            let mut reader = BufReader::new(stream).take((MAX_REQUEST_BYTES + 1) as u64);
            reader.read_until(b'\n', &mut line).await.ok()?;
            if line.len() > MAX_REQUEST_BYTES || !line.ends_with(b"\n") {
                return None;
            }
            match serde_json::from_slice::<Response>(&line).ok()? {
                Response::Ok {
                    ok: true,
                    protocol: PROTOCOL_VERSION,
                    status,
                    ..
                } if status == "scheduled" => Some(State::Delivered),
                _ => None,
            }
        })
        .await;
        if let Ok(Some(state)) = result {
            let _ = tokio::task::spawn_blocking(move || {
                gap_intent::append(&self.intent_directory, &self.token, state)
            })
            .await;
        }
    }
}

fn usage() {
    eprintln!(
        "usage: freehand health-monitor <start|register|baseline|observe> ...\n\n\
         start --socket PATH --log-dir PATH\n\
         register --socket PATH --endpoint http://127.0.0.1:PORT/health\n\
         baseline --socket PATH --instance-id ID\n\
         observe --socket PATH --instance-id ID --triggered-at-unix-nanos N \
         --triggered-at-boot-nanos N"
    );
}

fn value_after(args: &[String], name: &str) -> Option<String> {
    args.windows(2)
        .find(|pair| pair[0] == name)
        .map(|pair| pair[1].clone())
}

#[cfg(unix)]
fn client_request(socket: &Path, request: &Request) -> io::Result<Response> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket)?;
    let mut bytes = serde_json::to_vec(request)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid request"))?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    let mut response = String::new();
    BufReader::new(stream).read_line(&mut response)?;
    serde_json::from_str(&response)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid monitor response"))
}

#[cfg(not(unix))]
fn client_request(_socket: &Path, _request: &Request) -> io::Result<Response> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "secure local monitor IPC unavailable",
    ))
}

fn print_response(response: Response) -> i32 {
    match serde_json::to_string(&response) {
        Ok(text) => println!("{text}"),
        Err(_) => return 1,
    }
    match response {
        Response::Ok { .. } => 0,
        Response::Error { .. } => 2,
    }
}

#[cfg(unix)]
fn start_server(socket: PathBuf, log_directory: PathBuf) -> i32 {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(_) => return 2,
    };
    let mut command = Command::new(executable);
    command
        .arg("__health_monitor__")
        .arg("serve")
        .arg("--socket")
        .arg(&socket)
        .arg("--log-dir")
        .arg(&log_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Do not leave the monitor in the bash process group.  It must survive the
    // registering shell's timeout and cleanup path independently.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    match command.spawn() {
        Ok(child) => {
            println!("{{\"ok\":true,\"pid\":{}}}", child.id());
            0
        }
        Err(_) => 2,
    }
}

#[cfg(not(unix))]
fn start_server(_socket: PathBuf, _log_directory: PathBuf) -> i32 {
    eprintln!("secure local monitor IPC unavailable");
    2
}

/// Public CLI surface.  `start` launches a detached monitor; the other
/// commands are deliberately one-request calls suitable for explicit bash
/// registration and timeout hooks.
pub(crate) fn cli(args: &[String]) -> i32 {
    let Some(command) = args.first().map(String::as_str) else {
        usage();
        return 2;
    };
    match command {
        "start" => {
            let Some(socket) = value_after(args, "--socket") else {
                usage();
                return 2;
            };
            let Some(log_directory) = value_after(args, "--log-dir") else {
                usage();
                return 2;
            };
            start_server(PathBuf::from(socket), PathBuf::from(log_directory))
        }
        "register" => {
            let (Some(socket), Some(endpoint)) = (
                value_after(args, "--socket"),
                value_after(args, "--endpoint"),
            ) else {
                usage();
                return 2;
            };
            let call_token = std::env::var("FREEHAND_HEALTH_CALL_TOKEN").ok();
            match client_request(
                Path::new(&socket),
                &Request::Register {
                    endpoint,
                    call_token,
                },
            ) {
                Ok(response) => print_response(response),
                Err(_) => 2,
            }
        }
        "baseline" => {
            let (Some(socket), Some(instance_id)) = (
                value_after(args, "--socket"),
                value_after(args, "--instance-id"),
            ) else {
                usage();
                return 2;
            };
            match client_request(Path::new(&socket), &Request::Baseline { instance_id }) {
                Ok(response) => print_response(response),
                Err(_) => 2,
            }
        }
        "observe" => {
            let (Some(socket), Some(instance_id), Some(timestamp), Some(boot_timestamp)) = (
                value_after(args, "--socket"),
                value_after(args, "--instance-id"),
                value_after(args, "--triggered-at-unix-nanos"),
                value_after(args, "--triggered-at-boot-nanos"),
            ) else {
                usage();
                return 2;
            };
            let (Ok(triggered_at_unix_nanos), Ok(triggered_at_boot_nanos)) =
                (timestamp.parse(), boot_timestamp.parse())
            else {
                usage();
                return 2;
            };
            match client_request(
                Path::new(&socket),
                &Request::Observe {
                    instance_id,
                    triggered_at_unix_nanos,
                    triggered_at_boot_nanos: Some(triggered_at_boot_nanos),
                },
            ) {
                Ok(response) => print_response(response),
                Err(_) => 2,
            }
        }
        _ => {
            usage();
            2
        }
    }
}

/// Entry point used only by the detached child process.
pub(crate) fn hidden(args: &[String]) -> i32 {
    if args.first().map(String::as_str) != Some("serve") {
        usage();
        return 2;
    }
    let (Some(socket), Some(log_directory)) = (
        value_after(args, "--socket"),
        value_after(args, "--log-dir"),
    ) else {
        usage();
        return 2;
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(_) => return 2,
    };
    match runtime.block_on(serve(PathBuf::from(socket), PathBuf::from(log_directory))) {
        Ok(()) => 0,
        Err(_) => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_trigger_conversion_checks_age_and_future() {
        let now = Instant::now();
        let boot_now = 10_000_000_000;
        assert_eq!(trigger_instant(boot_now, boot_now, now), Some(now));
        assert_eq!(
            trigger_instant(boot_now - 1_000_000_000, boot_now, now),
            now.checked_sub(Duration::from_secs(1))
        );
        assert!(trigger_instant(boot_now + 1, boot_now, now).is_none());
        assert!(trigger_instant(boot_now - 5_000_000_001, boot_now, now).is_none());
        assert_eq!(
            trigger_instant(boot_now - 5_000_000_000, boot_now, now),
            now.checked_sub(MAX_BOOT_TIMESTAMP_AGE)
        );
    }

    #[test]
    fn legacy_wire_request_has_no_boot_timestamp() {
        let request: Request = serde_json::from_str(
            r#"{"op":"observe","instance_id":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","triggered_at_unix_nanos":1}"#,
        )
        .unwrap();
        assert!(matches!(
            request,
            Request::Observe {
                triggered_at_boot_nanos: None,
                ..
            }
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn observe_requires_fresh_trigger_after_baseline_and_consumes_binding() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        for case in ["legacy", "equal", "earlier", "stale", "future", "valid"] {
            // A stale post-baseline timestamp is impossible in the first six
            // seconds after boot; the conversion unit test covers it anyway.
            if case == "stale" && boot_nanos_now().unwrap() <= 6_000_000_000 {
                continue;
            }
            let dir = std::env::temp_dir().join(format!(
                "freehand-ipc-observe-{}-{case}",
                std::process::id()
            ));
            std::fs::create_dir(&dir).unwrap();
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut state = MonitorState::new();
            let registered = handle_request(
                Request::Register {
                    endpoint: format!("http://{}/health", listener.local_addr().unwrap()),
                    call_token: None,
                },
                &mut state,
                &dir,
            )
            .await;
            let Response::Ok {
                instance_id: Some(id),
                ..
            } = registered
            else {
                panic!("registration failed: {registered:?}");
            };
            let server_id = id.clone();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 1024];
                assert!(stream.read(&mut request).await.unwrap() > 0);
                let body = format!(r#"{{"instance_id":"{server_id}"}}"#);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            let response = handle_request(
                Request::Baseline {
                    instance_id: id.clone(),
                },
                &mut state,
                &dir,
            )
            .await;
            assert!(
                matches!(response, Response::Ok { ref status, .. } if status == "baseline_confirmed")
            );
            server.await.unwrap();
            let baseline = state.bound[&id].boot_nanos;
            let timestamp = match case {
                "legacy" => None,
                "equal" => Some(baseline),
                "earlier" => Some(baseline.saturating_sub(1)),
                "stale" => {
                    // Simulate a baseline older than the five-second request limit.
                    let now = boot_nanos_now().unwrap();
                    let trigger = now.checked_sub(6_000_000_000).unwrap();
                    state.bound.get_mut(&id).unwrap().boot_nanos = trigger - 1;
                    Some(trigger)
                }
                "future" => Some(boot_nanos_now().unwrap() + 1_000_000_000),
                "valid" => {
                    let mut now = boot_nanos_now().unwrap();
                    while now <= baseline {
                        now = boot_nanos_now().unwrap();
                    }
                    Some(now)
                }
                _ => unreachable!(),
            };
            let observe = || Request::Observe {
                instance_id: id.clone(),
                triggered_at_unix_nanos: -1,
                triggered_at_boot_nanos: timestamp,
            };
            let response = handle_request(observe(), &mut state, &dir).await;
            if case == "valid" {
                assert!(
                    matches!(response, Response::Ok { ref status, .. } if status == "scheduled"),
                    "{response:?}"
                );
            } else {
                assert!(
                    matches!(response, Response::Error { ref error, .. } if error == "unknown"),
                    "{case}: {response:?}"
                );
            }
            let second = handle_request(observe(), &mut state, &dir).await;
            assert!(
                matches!(second, Response::Error { ref error, .. } if error == "unknown_instance")
            );
            let text = std::fs::read_to_string(dir.join("health-events.jsonl")).unwrap();
            let records: Vec<serde_json::Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(records.len(), if case == "valid" { 3 } else { 2 });
            if case == "valid" {
                assert_eq!(records[2]["slot"], "timeout");
            }
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn registration_is_loopback_only() {
        assert!(request_allowed(&Request::Register {
            endpoint: "http://127.0.0.1:1234/health".to_owned(),
            call_token: None,
        }));
        assert!(request_allowed(&Request::Register {
            endpoint: "http://[::1]:1234/health".to_owned(),
            call_token: None,
        }));
        assert!(!request_allowed(&Request::Register {
            endpoint: "http://example.com:1234/health".to_owned(),
            call_token: None,
        }));
        assert!(!request_allowed(&Request::Register {
            endpoint: "https://127.0.0.1:1234/health".to_owned(),
            call_token: None,
        }));
    }

    #[test]
    fn protocol_rejects_unknown_fields() {
        assert!(serde_json::from_str::<Request>(
            r#"{"op":"register","endpoint":"http://127.0.0.1:1/health","extra":1}"#
        )
        .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn stale_owned_socket_is_reclaimed_but_regular_file_is_not() {
        use std::os::unix::net::UnixListener;
        let directory =
            std::env::temp_dir().join(format!("freehand-health-ipc-socket-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let socket = directory.join("monitor.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        drop(listener);
        prepare_socket_path(&socket).unwrap();
        assert!(!socket.exists());
        std::fs::write(&socket, b"not a socket").unwrap();
        assert!(prepare_socket_path(&socket).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
