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
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PROTOCOL_VERSION: u8 = 1;
const MAX_REQUEST_BYTES: usize = 8 * 1024;
const MAX_ENDPOINT_BYTES: usize = 1024;
const MAX_ID_BYTES: usize = 32;
const MAX_FUTURE_SKEW: Duration = Duration::from_secs(5);
const MAX_PENDING_REGISTRATIONS: usize = 1024;

#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Register {
        endpoint: String,
    },
    Baseline {
        instance_id: String,
    },
    Observe {
        instance_id: String,
        triggered_at_unix_nanos: i64,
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
}

struct MonitorState {
    registrations: HashMap<String, PendingRegistration>,
    bound: HashMap<String, BoundCall>,
}

impl MonitorState {
    fn new() -> Self {
        Self {
            registrations: HashMap::new(),
            bound: HashMap::new(),
        }
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == MAX_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn request_allowed(request: &Request) -> bool {
    match request {
        Request::Register { endpoint } => {
            !endpoint.is_empty()
                && endpoint.len() <= MAX_ENDPOINT_BYTES
                && crate::gap_probe::endpoint_allowed(endpoint)
        }
        Request::Baseline { instance_id } | Request::Observe { instance_id, .. } => {
            valid_id(instance_id)
        }
    }
}

fn unix_nanos_now() -> Option<i64> {
    let duration = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    i64::try_from(duration.as_nanos()).ok()
}

/// Convert the caller's wall-clock timestamp to this process's monotonic clock.
/// The timestamp is captured by the timeout caller, rather than when a later
/// receipt or probe happens, so all windows remain anchored to the true trigger.
fn trigger_instant(nanos: i64) -> Option<Instant> {
    if nanos < 0 {
        return None;
    }
    let event = UNIX_EPOCH.checked_add(Duration::from_nanos(nanos as u64))?;
    let wall_now = SystemTime::now();
    let monotonic_now = Instant::now();
    match event.duration_since(wall_now) {
        Ok(ahead) if ahead > MAX_FUTURE_SKEW => None,
        Ok(ahead) => monotonic_now.checked_add(ahead),
        Err(_) => monotonic_now.checked_sub(wall_now.duration_since(event).ok()?),
    }
}

async fn handle_request(
    request: Request,
    state: &mut MonitorState,
    log_directory: &Path,
) -> Response {
    if !request_allowed(&request) {
        return Response::error("invalid_request");
    }
    match request {
        Request::Register { endpoint } => {
            if state.registrations.len() >= MAX_PENDING_REGISTRATIONS {
                return Response::error("too_many_registrations");
            }
            match RegisteredService::register(endpoint, log_directory.to_path_buf()) {
                Ok(service) => {
                    let id = service.instance_id().to_owned();
                    state
                        .registrations
                        .insert(id.clone(), PendingRegistration { service });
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
            match pending.service.baseline().await {
                Ok(bound) => {
                    state.bound.insert(instance_id, bound);
                    Response::ok("baseline_confirmed")
                }
                Err(_) => Response::error("baseline_unknown"),
            }
        }
        Request::Observe {
            instance_id,
            triggered_at_unix_nanos,
        } => {
            let Some(bound) = state.bound.remove(&instance_id) else {
                return Response::error("unknown_instance");
            };
            let Some(triggered) = trigger_instant(triggered_at_unix_nanos) else {
                return Response::error("invalid_trigger_time");
            };
            match bound.trigger(triggered) {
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
        return result == 0
            && unsafe { credentials.assume_init() }.uid == unsafe { libc::geteuid() };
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

fn usage() {
    eprintln!(
        "usage: freehand health-monitor <start|register|baseline|observe> ...\n\n\
         start --socket PATH --log-dir PATH\n\
         register --socket PATH --endpoint http://127.0.0.1:PORT/health\n\
         baseline --socket PATH --instance-id ID\n\
         observe --socket PATH --instance-id ID --triggered-at-unix-nanos N"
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
            match client_request(Path::new(&socket), &Request::Register { endpoint }) {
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
            let (Some(socket), Some(instance_id), Some(timestamp)) = (
                value_after(args, "--socket"),
                value_after(args, "--instance-id"),
                value_after(args, "--triggered-at-unix-nanos"),
            ) else {
                usage();
                return 2;
            };
            let Ok(triggered_at_unix_nanos) = timestamp.parse() else {
                usage();
                return 2;
            };
            match client_request(
                Path::new(&socket),
                &Request::Observe {
                    instance_id,
                    triggered_at_unix_nanos,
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
    fn trigger_timestamp_is_converted_without_receipt_time_drift() {
        let now = unix_nanos_now().unwrap();
        let instant = trigger_instant(now).unwrap();
        assert!(instant.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn future_trigger_is_rejected() {
        let now = unix_nanos_now().unwrap();
        let future =
            now + i64::try_from((MAX_FUTURE_SKEW + Duration::from_secs(1)).as_nanos()).unwrap();
        assert!(trigger_instant(future).is_none());
    }

    #[test]
    fn registration_is_loopback_only() {
        assert!(request_allowed(&Request::Register {
            endpoint: "http://127.0.0.1:1234/health".to_owned(),
        }));
        assert!(request_allowed(&Request::Register {
            endpoint: "http://[::1]:1234/health".to_owned(),
        }));
        assert!(!request_allowed(&Request::Register {
            endpoint: "http://example.com:1234/health".to_owned(),
        }));
        assert!(!request_allowed(&Request::Register {
            endpoint: "https://127.0.0.1:1234/health".to_owned(),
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
