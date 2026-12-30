use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const MAX_IPC_LINE_BYTES: u64 = 8 * 1024 * 1024;
const SERVER_IO_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Returns `$XDG_RUNTIME_DIR/covalence.sock` (fallback `/tmp/covalence-<uid>.sock`).
pub fn default_socket_path() -> PathBuf {
    if let Ok(dir) = std::env::var("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join("covalence.sock");
        }
    }
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/tmp/covalence-{uid}.sock"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcRequest {
    pub tool: String,
    #[serde(default)]
    pub args: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    #[serde(default)]
    pub result: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl IpcResponse {
    pub fn ok(result: Value) -> Self {
        Self {
            ok: true,
            result,
            error: None,
        }
    }

    pub fn err(error: impl Into<String>) -> Self {
        Self {
            ok: false,
            result: Value::Null,
            error: Some(error.into()),
        }
    }
}

#[derive(Debug, Clone)]
pub enum IpcCallError {
    /// Socket does not exist or no running instance is accepting connections.
    Unavailable(String),
    /// Connected to a live instance, but transport/serialization failed.
    Failed(String),
}

impl IpcCallError {
    pub fn into_message(self) -> String {
        match self {
            Self::Unavailable(msg) | Self::Failed(msg) => msg,
        }
    }
}

impl std::fmt::Display for IpcCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(msg) | Self::Failed(msg) => f.write_str(msg),
        }
    }
}

/// Strictly local-only non-blocking Unix domain socket IPC server (`0600` mode).
///
/// Designed for event-loop integration via `as_raw_fd()` with `calloop` / `poll`
/// (zero busy polling).
pub struct IpcServer {
    listener: UnixListener,
    path: PathBuf,
}

impl IpcServer {
    pub fn bind_default() -> io::Result<Self> {
        Self::bind(default_socket_path())
    }

    pub fn bind(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                fs::create_dir_all(parent)?;
            }
        }

        if let Ok(meta) = fs::symlink_metadata(&path) {
            if !meta.file_type().is_socket() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("refusing to remove non-socket path {}", path.display()),
                ));
            }
            // If another live server is listening, refuse to hijack its socket.
            if UnixStream::connect(&path).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("IPC socket {} is already in use", path.display()),
                ));
            }
            fs::remove_file(&path)?;
        }

        let listener = UnixListener::bind(&path)?;
        let perms = fs::Permissions::from_mode(0o600);
        fs::set_permissions(&path, perms)?;
        listener.set_nonblocking(true)?;

        Ok(Self { listener, path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn as_raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }

    /// Accepts all currently pending connections without blocking and handles newline-delimited
    /// JSON requests. Returns the number of requests processed.
    pub fn accept_and_handle(
        &self,
        mut handler: impl FnMut(IpcRequest) -> IpcResponse,
    ) -> io::Result<usize> {
        let mut handled = 0_usize;
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    if let Ok(n) = handle_stream(stream, &mut handler) {
                        handled += n;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => return Err(e),
            }
        }
        Ok(handled)
    }
}

impl AsRawFd for IpcServer {
    fn as_raw_fd(&self) -> RawFd {
        self.listener.as_raw_fd()
    }
}

impl std::os::fd::AsFd for IpcServer {
    fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
        self.listener.as_fd()
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn handle_stream(
    stream: UnixStream,
    handler: &mut impl FnMut(IpcRequest) -> IpcResponse,
) -> io::Result<usize> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(SERVER_IO_TIMEOUT))?;
    stream.set_write_timeout(Some(SERVER_IO_TIMEOUT))?;

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = BufWriter::with_capacity(64 * 1024, stream);
    let mut line = String::new();
    let mut count = 0_usize;

    loop {
        line.clear();
        let n = (&mut reader).take(MAX_IPC_LINE_BYTES).read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let resp = match serde_json::from_str::<IpcRequest>(trimmed) {
            Ok(req) => {
                count += 1;
                handler(req)
            }
            Err(e) => IpcResponse::err(format!("invalid IPC request JSON: {e}")),
        };

        serde_json::to_writer(&mut writer, &resp)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        writer.write_all(b"\n")?;
        writer.flush()?;
    }

    Ok(count)
}

/// Client used by `covalence --mcp` to attach live to a running GUI instance.
pub struct IpcClient;

impl IpcClient {
    pub fn call(socket_path: impl AsRef<Path>, req: &IpcRequest) -> Result<IpcResponse, String> {
        Self::call_typed(socket_path, req).map_err(IpcCallError::into_message)
    }

    pub fn call_typed(
        socket_path: impl AsRef<Path>,
        req: &IpcRequest,
    ) -> Result<IpcResponse, IpcCallError> {
        let path = socket_path.as_ref();
        let stream = UnixStream::connect(path).map_err(|e| {
            IpcCallError::Unavailable(format!(
                "cannot connect to Covalence IPC socket {}: {e}",
                path.display()
            ))
        })?;
        stream
            .set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))
            .map_err(|e| IpcCallError::Failed(format!("failed to set write timeout: {e}")))?;
        stream
            .set_read_timeout(Some(CLIENT_READ_TIMEOUT))
            .map_err(|e| IpcCallError::Failed(format!("failed to set read timeout: {e}")))?;

        {
            let mut writer = BufWriter::new(&stream);
            serde_json::to_writer(&mut writer, req).map_err(|e| {
                IpcCallError::Failed(format!("failed to serialize IPC request: {e}"))
            })?;
            writer
                .write_all(b"\n")
                .map_err(|e| IpcCallError::Failed(format!("failed to write IPC request: {e}")))?;
            writer
                .flush()
                .map_err(|e| IpcCallError::Failed(format!("failed to flush IPC request: {e}")))?;
        }

        let mut reader = BufReader::new(stream).take(MAX_IPC_LINE_BYTES);
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| IpcCallError::Failed(format!("failed to read IPC response: {e}")))?;
        if n == 0 {
            return Err(IpcCallError::Failed(
                "IPC server closed connection without responding".to_string(),
            ));
        }

        serde_json::from_str::<IpcResponse>(line.trim())
            .map_err(|e| IpcCallError::Failed(format!("invalid IPC response JSON: {e}")))
    }
}

/// Attempts to forward one or more PDF paths to an already-running Covalence GUI instance via its
/// local Unix domain socket so they open as new Waybar tabs instead of spawning a second window.
/// Returns `true` if a live instance accepted the tabs, `false` if no instance is running.
pub fn try_forward_open_tabs(socket_path: &Path, pdf_paths: &[PathBuf]) -> bool {
    if pdf_paths.is_empty() || !socket_path.exists() {
        return false;
    }
    let resolved: Vec<String> = pdf_paths
        .iter()
        .map(|p| {
            std::fs::canonicalize(p)
                .unwrap_or_else(|_| {
                    if p.is_absolute() {
                        p.clone()
                    } else {
                        std::env::current_dir()
                            .map(|cwd| cwd.join(p))
                            .unwrap_or_else(|_| p.clone())
                    }
                })
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let req = IpcRequest {
        tool: "covalence/open_tabs".to_string(),
        args: serde_json::json!({ "paths": resolved }),
    };
    matches!(IpcClient::call_typed(socket_path, &req), Ok(resp) if resp.ok)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::thread;

    #[test]
    fn default_socket_path_ends_with_sock() {
        let p = default_socket_path();
        assert_eq!(p.extension().and_then(|e| e.to_str()), Some("sock"));
    }

    #[test]
    fn bind_sets_0600_mode_and_cleans_up_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("test.sock");
        {
            let server = IpcServer::bind(&sock).unwrap();
            assert!(server.as_raw_fd() >= 0);
            assert_eq!(server.path(), sock.as_path());

            let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);

            // Non-blocking accept returns 0 immediately when idle.
            assert_eq!(
                server.accept_and_handle(|_| IpcResponse::ok(json!({}))).unwrap(),
                0
            );

            // Double bind against a live server is refused.
            let dup = IpcServer::bind(&sock);
            assert!(dup.is_err());
        }
        assert!(!sock.exists());
    }

    #[test]
    fn bind_removes_stale_socket_safely() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("stale.sock");

        // Create and forget a UnixListener so the socket file stays stale on disk.
        let stale = UnixListener::bind(&sock).unwrap();
        drop(stale);
        assert!(sock.exists());

        let server = IpcServer::bind(&sock).unwrap();
        assert!(server.path().exists());
    }

    #[test]
    fn bind_refuses_to_remove_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("not_a_socket");
        fs::write(&file, b"keep me").unwrap();
        assert!(IpcServer::bind(&file).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"keep me");
    }

    #[test]
    fn ipc_round_trip_ok_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("roundtrip.sock");
        let server = IpcServer::bind(&sock).unwrap();

        let sock_client = sock.clone();
        let handle = thread::spawn(move || {
            let r1 = IpcClient::call(
                &sock_client,
                &IpcRequest {
                    tool: "get_document_overview".to_string(),
                    args: json!({}),
                },
            )
            .unwrap();
            let r2 = IpcClient::call(
                &sock_client,
                &IpcRequest {
                    tool: "boom".to_string(),
                    args: json!({}),
                },
            )
            .unwrap();
            (r1, r2)
        });

        let mut total = 0;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while total < 2 && std::time::Instant::now() < deadline {
            total += server
                .accept_and_handle(|req| match req.tool.as_str() {
                    "get_document_overview" => IpcResponse::ok(json!({ "page_count": 3 })),
                    other => IpcResponse::err(format!("unknown: {other}")),
                })
                .unwrap();
            if total < 2 {
                thread::sleep(Duration::from_millis(5));
            }
        }

        let (r1, r2) = handle.join().unwrap();
        assert_eq!(total, 2);
        assert!(r1.ok);
        assert_eq!(r1.result["page_count"], 3);
        assert!(r1.error.is_none());

        assert!(!r2.ok);
        assert_eq!(r2.error.as_deref(), Some("unknown: boom"));
    }
}
