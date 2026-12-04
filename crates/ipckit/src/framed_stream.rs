//! Bounded-timeout cross-platform byte/JSONL streams and zero-crash non-blocking
//! frame emitter (`LocalFrameStream`, `LocalFrameListener`, `NonBlockingFrameClient`).
//!
//! Designed for latency-critical host runtimes (Maya, Blender, Houdini, 3ds Max,
//! Unreal, gateways, and CLI tools) where IPC calls must never block a UI thread,
//! stall on a hung server, or panic inside restricted containers.

#[cfg(windows)]
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use crate::endpoint::expand_tilde_safe;
#[cfg(unix)]
use crate::endpoint::shorten_unix_socket_path;
use crate::error::{IpcError, Result};

/// Default maximum newline-delimited frame size (`256 KiB`).
pub const DEFAULT_MAX_FRAME_BYTES: usize = 262_144;

/// Default outbound queue capacity for [`NonBlockingFrameClient`].
pub const DEFAULT_QUEUE_CAPACITY: usize = 256;

/// Default bounded write timeout (`100 ms`).
pub const DEFAULT_WRITE_TIMEOUT: Duration = Duration::from_millis(100);

/// Default bounded connect timeout for the current platform (`2 ms` on Windows
/// named pipes, `50 ms` on Unix domain sockets).
#[cfg(windows)]
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(2);

/// Default bounded connect timeout for the current platform (`2 ms` on Windows
/// named pipes, `50 ms` on Unix domain sockets).
#[cfg(not(windows))]
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(50);

#[cfg(windows)]
const WINDOWS_PREALLOCATED_INSTANCES: usize = 4;

fn prepare_endpoint_path(endpoint: &str) -> Result<String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err(IpcError::InvalidName("endpoint cannot be empty".into()));
    }

    #[cfg(windows)]
    {
        if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
            Ok(expand_tilde_safe(trimmed).to_string_lossy().into_owned())
        } else {
            Ok(crate::endpoint::normalize_windows_pipe_name(trimmed))
        }
    }

    #[cfg(unix)]
    {
        let path = if trimmed == "~" || trimmed.starts_with("~/") || trimmed.starts_with("~\\") {
            expand_tilde_safe(trimmed)
        } else if trimmed.starts_with('/')
            || trimmed.starts_with("./")
            || trimmed.starts_with("../")
        {
            std::path::PathBuf::from(trimmed)
        } else {
            std::env::temp_dir().join(format!("{trimmed}.sock"))
        };
        Ok(shorten_unix_socket_path(&path)
            .to_string_lossy()
            .into_owned())
    }
}

/// Cross-platform local IPC frame listener backed by overlapped Windows Named
/// Pipes or Unix Domain Sockets.
pub struct LocalFrameListener {
    endpoint: String,
    #[cfg(windows)]
    ready_pipes: parking_lot::Mutex<VecDeque<crate::windows::OverlappedNamedPipe>>,
    #[cfg(unix)]
    listener: std::os::unix::net::UnixListener,
    #[cfg(unix)]
    cleanup_path: std::path::PathBuf,
    #[cfg(unix)]
    lock_guard: Option<crate::unix::SocketLockGuard>,
}

impl LocalFrameListener {
    /// Bind a listener at `endpoint`, enforcing exclusive ownership so a live
    /// daemon on the same endpoint is never clobbered.
    pub fn bind(endpoint: &str) -> Result<Self> {
        Self::bind_exclusive(endpoint)
    }

    /// Bind an exclusive single-owner listener at `endpoint`:
    /// - **Windows**: creates the initial pipe instance with
    ///   `FILE_FLAG_FIRST_PIPE_INSTANCE` (returning [`IpcError::AlreadyExists`]
    ///   when another process already owns the pipe) plus pre-allocated spare
    ///   instances so back-to-back client connections never see `ERROR_PIPE_BUSY`.
    /// - **Unix**: probes any existing socket file with a `50 ms` non-blocking
    ///   connect — refusing with [`IpcError::AlreadyExists`] if a live server
    ///   responds, and only unlinking confirmed stale sockets (`ConnectionRefused`
    ///   / `NotFound`). Creates missing parent directories with mode `0700`.
    pub fn bind_exclusive(endpoint: &str) -> Result<Self> {
        let resolved = prepare_endpoint_path(endpoint)?;

        #[cfg(windows)]
        {
            let first = crate::windows::OverlappedNamedPipe::create_server(&resolved, true, 0)
                .map_err(|e| IpcError::from_endpoint_io(&resolved, e))?;
            let actual_name = first.name().to_string();
            let mut ready = VecDeque::with_capacity(WINDOWS_PREALLOCATED_INSTANCES);
            ready.push_back(first);
            for _ in 1..WINDOWS_PREALLOCATED_INSTANCES {
                if let Ok(extra) =
                    crate::windows::OverlappedNamedPipe::create_server(&actual_name, false, 0)
                {
                    ready.push_back(extra);
                }
            }
            Ok(Self {
                endpoint: actual_name,
                ready_pipes: parking_lot::Mutex::new(ready),
            })
        }

        #[cfg(unix)]
        {
            let (listener, bound_path, lock_guard) = crate::unix::bind_exclusive_locked(&resolved)
                .map_err(|e| IpcError::from_endpoint_io(&resolved, e))?;
            let actual = bound_path.to_string_lossy().into_owned();
            Ok(Self {
                endpoint: actual,
                listener,
                cleanup_path: bound_path,
                lock_guard,
            })
        }
    }

    /// Resolved platform endpoint string (`\\.\pipe\...` or socket filesystem path).
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Block until a client connects and return a [`LocalFrameStream`].
    pub fn accept(&self) -> Result<LocalFrameStream> {
        #[cfg(windows)]
        {
            self.accept_windows_inner(None)
        }
        #[cfg(unix)]
        {
            let (stream, _) = self
                .listener
                .accept()
                .map_err(|e| IpcError::from_endpoint_io(&self.endpoint, e))?;
            let inner = crate::unix::UnixFrameStream::from_stream(stream, self.endpoint.clone())
                .map_err(|e| IpcError::from_endpoint_io(&self.endpoint, e))?;
            Ok(LocalFrameStream {
                endpoint: self.endpoint.clone(),
                inner,
            })
        }
    }

    /// Wait up to `timeout` for a client connection; returns [`IpcError::Timeout`]
    /// if no client connects within the budget.
    pub fn accept_timeout(&self, timeout: Duration) -> Result<LocalFrameStream> {
        #[cfg(windows)]
        {
            self.accept_windows_inner(Some(timeout))
        }
        #[cfg(unix)]
        {
            let stream = crate::unix::accept_unix_timeout(&self.listener, timeout)
                .map_err(|e| IpcError::from_endpoint_io(&self.endpoint, e))?;
            let inner = crate::unix::UnixFrameStream::from_stream(stream, self.endpoint.clone())
                .map_err(|e| IpcError::from_endpoint_io(&self.endpoint, e))?;
            Ok(LocalFrameStream {
                endpoint: self.endpoint.clone(),
                inner,
            })
        }
    }

    #[cfg(windows)]
    fn accept_windows_inner(&self, timeout: Option<Duration>) -> Result<LocalFrameStream> {
        let pipe = {
            let mut guard = self.ready_pipes.lock();
            match guard.pop_front() {
                Some(p) => p,
                None => {
                    crate::windows::OverlappedNamedPipe::create_server(&self.endpoint, false, 0)
                        .map_err(|e| IpcError::from_endpoint_io(&self.endpoint, e))?
                }
            }
        };

        match pipe.accept_timeout(timeout) {
            Ok(()) => {
                // Replenish spare server pipe instance so concurrent clients
                // never encounter ERROR_PIPE_BUSY.
                if let Ok(replacement) =
                    crate::windows::OverlappedNamedPipe::create_server(&self.endpoint, false, 0)
                {
                    self.ready_pipes.lock().push_back(replacement);
                }
                Ok(LocalFrameStream {
                    endpoint: self.endpoint.clone(),
                    inner: pipe,
                })
            }
            Err(err) => {
                if err.kind() == io::ErrorKind::TimedOut {
                    self.ready_pipes.lock().push_front(pipe);
                }
                Err(IpcError::from_endpoint_io(&self.endpoint, err))
            }
        }
    }
}

#[cfg(unix)]
impl Drop for LocalFrameListener {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.cleanup_path);
        if let Some(guard) = self.lock_guard.take() {
            guard.cleanup_and_unlock();
        }
    }
}

/// Cross-platform bounded-timeout IPC byte & newline-delimited frame stream.
pub struct LocalFrameStream {
    endpoint: String,
    #[cfg(windows)]
    inner: crate::windows::OverlappedNamedPipe,
    #[cfg(unix)]
    inner: crate::unix::UnixFrameStream,
}

impl LocalFrameStream {
    /// Connect to `endpoint` using the platform default connect timeout
    /// (`2 ms` on Windows, `50 ms` on Unix).
    pub fn connect(endpoint: &str) -> Result<Self> {
        Self::connect_timeout(endpoint, DEFAULT_CONNECT_TIMEOUT)
    }

    /// Connect to `endpoint` with an explicit `connect_timeout` bound.
    pub fn connect_timeout(endpoint: &str, connect_timeout: Duration) -> Result<Self> {
        let resolved = prepare_endpoint_path(endpoint)?;

        #[cfg(windows)]
        {
            let pipe =
                crate::windows::OverlappedNamedPipe::connect_timeout(&resolved, connect_timeout)
                    .map_err(|e| IpcError::from_endpoint_io(&resolved, e))?;
            Ok(Self {
                endpoint: pipe.name().to_string(),
                inner: pipe,
            })
        }

        #[cfg(unix)]
        {
            let stream = crate::unix::UnixFrameStream::connect_timeout(&resolved, connect_timeout)
                .map_err(|e| IpcError::from_endpoint_io(&resolved, e))?;
            Ok(Self {
                endpoint: stream.path().to_string(),
                inner: stream,
            })
        }
    }

    /// Resolved endpoint path/pipe name.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Write all `bytes` within `timeout`, cancelling any pending OS I/O on
    /// timeout instead of stalling the caller thread.
    pub fn write_all_timeout(&mut self, bytes: &[u8], timeout: Duration) -> io::Result<()> {
        self.inner.write_all_timeout(bytes, timeout)
    }

    /// Write a single newline-delimited UTF-8 frame within `timeout` (appending
    /// `\n` if `frame` does not already end with `\n`).
    pub fn write_frame_timeout(&mut self, frame: &str, timeout: Duration) -> io::Result<()> {
        if frame.ends_with('\n') {
            self.write_all_timeout(frame.as_bytes(), timeout)
        } else {
            let mut owned = String::with_capacity(frame.len() + 1);
            owned.push_str(frame);
            owned.push('\n');
            self.write_all_timeout(owned.as_bytes(), timeout)
        }
    }

    /// Read a single `\n`-terminated UTF-8 frame within `timeout`, enforcing
    /// `max_bytes` per frame.
    ///
    /// - `Ok(Some(line))`: a complete line (with trailing `\n`) arrived in time.
    /// - `Ok(None)`: `timeout` elapsed with no complete line; connection stays open.
    /// - `Err(BrokenPipe)`: peer closed the stream.
    /// - `Err(InvalidData)`: frame exceeded `max_bytes` or contained invalid UTF-8.
    pub fn read_line_timeout(
        &mut self,
        timeout: Duration,
        max_bytes: usize,
    ) -> io::Result<Option<String>> {
        self.inner.read_line_timeout(timeout, max_bytes)
    }
}

/// Pluggable frame transport trait used by [`NonBlockingFrameClient`] so unit
/// tests and embedded loopback harnesses can inject mock streams alongside OS
/// pipes and sockets.
pub trait FrameTransport: Send + 'static {
    /// Write a complete newline-terminated UTF-8 frame.
    fn write_frame(&mut self, frame: &str) -> io::Result<()>;

    /// Read a single newline-terminated UTF-8 frame within `timeout`.
    fn read_line_timeout(
        &mut self,
        timeout: Duration,
        max_bytes: usize,
    ) -> io::Result<Option<String>>;
}

struct OsFrameTransport {
    stream: LocalFrameStream,
    write_timeout: Duration,
}

impl FrameTransport for OsFrameTransport {
    fn write_frame(&mut self, frame: &str) -> io::Result<()> {
        self.stream.write_frame_timeout(frame, self.write_timeout)
    }

    fn read_line_timeout(
        &mut self,
        timeout: Duration,
        max_bytes: usize,
    ) -> io::Result<Option<String>> {
        self.stream.read_line_timeout(timeout, max_bytes)
    }
}

/// Configuration for [`NonBlockingFrameClient`].
#[derive(Debug, Clone)]
pub struct NonBlockingFrameClientConfig {
    /// Bounded connect budget per underlying stream (`2 ms` Windows / `50 ms` Unix).
    pub connect_timeout: Duration,
    /// Bounded write budget per frame (`100 ms` default).
    pub write_timeout: Duration,
    /// Bounded `mpsc::sync_channel` capacity for fire-and-forget emissions.
    pub queue_capacity: usize,
    /// Maximum allowed UTF-8 byte length per outbound or inbound frame.
    pub max_frame_bytes: usize,
    /// OS thread name for the background emitter worker.
    pub thread_name: String,
}

impl Default for NonBlockingFrameClientConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            write_timeout: DEFAULT_WRITE_TIMEOUT,
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            thread_name: "ipckit-frame-emit".to_string(),
        }
    }
}

struct ConnectedClientInner {
    endpoint: String,
    tx: mpsc::SyncSender<String>,
    sync_transport: Mutex<Box<dyn FrameTransport>>,
    max_frame_bytes: usize,
}

/// Reusable zero-crash, non-blocking JSONL / line-framed IPC client.
///
/// - [`NonBlockingFrameClient::noop`] returns a permanently disconnected client
///   whose [`is_connected`](Self::is_connected) / [`emit_line`](Self::emit_line)
///   fast path executes a single relaxed `AtomicBool` load (`< 2 ns`).
/// - [`NonBlockingFrameClient::try_connect`] **never** panics or returns `Err`:
///   if the endpoint is missing, permission-denied, malformed, or if spawning
///   the emitter thread fails (e.g. container `pids.max` cgroup exhaustion), it
///   gracefully degrades to [`noop`](Self::noop).
/// - Outbound fire-and-forget frames flow over a bounded `mpsc::sync_channel`
///   (drop-on-full; transitions `connected` to `false` on peer disconnect).
/// - Synchronous request/response calls ([`request_line`](Self::request_line))
///   use a second dedicated mutex-guarded stream so outbound event bursts never
///   interfere with tight request timeouts (such as `15 ms` `YieldOverlay`).
#[derive(Clone)]
pub struct NonBlockingFrameClient {
    connected: Arc<AtomicBool>,
    inner: Option<Arc<ConnectedClientInner>>,
}

impl NonBlockingFrameClient {
    /// Return a permanently disconnected headless no-op client (`< 2 ns` check).
    pub fn noop() -> Self {
        Self {
            connected: Arc::new(AtomicBool::new(false)),
            inner: None,
        }
    }

    /// Connect to `endpoint` using the platform default connect timeout (`2 ms`
    /// on Windows, `50 ms` on Unix), degrading to [`noop`](Self::noop) on any
    /// failure.
    pub fn try_connect_default(endpoint: &str) -> Self {
        Self::try_connect(endpoint, DEFAULT_CONNECT_TIMEOUT)
    }

    /// Attempt to connect to `endpoint` within `connect_timeout`.
    ///
    /// Never panics or errors: returns [`noop`](Self::noop) if the daemon is
    /// absent, permission is denied, the path is invalid, or OS thread creation
    /// fails (`pids.max` exhaustion).
    pub fn try_connect(endpoint: &str, connect_timeout: Duration) -> Self {
        let cfg = NonBlockingFrameClientConfig {
            connect_timeout,
            ..NonBlockingFrameClientConfig::default()
        };
        Self::try_connect_with_config(endpoint, cfg)
    }

    /// Attempt to connect to `endpoint` with custom [`NonBlockingFrameClientConfig`].
    pub fn try_connect_with_config(endpoint: &str, config: NonBlockingFrameClientConfig) -> Self {
        if endpoint.trim().is_empty() {
            return Self::noop();
        }
        let Ok(emit_stream) = LocalFrameStream::connect_timeout(endpoint, config.connect_timeout)
        else {
            return Self::noop();
        };
        let resolved_endpoint = emit_stream.endpoint().to_string();
        let Ok(sync_stream) =
            LocalFrameStream::connect_timeout(&resolved_endpoint, config.connect_timeout)
        else {
            return Self::noop();
        };

        let emit_transport = Box::new(OsFrameTransport {
            stream: emit_stream,
            write_timeout: config.write_timeout,
        });
        let sync_transport = Box::new(OsFrameTransport {
            stream: sync_stream,
            write_timeout: config.write_timeout,
        });

        Self::from_transports_with_config(resolved_endpoint, emit_transport, sync_transport, config)
    }

    /// Construct a connected client from custom [`FrameTransport`] instances
    /// using default configuration.
    pub fn from_transports(
        endpoint: impl Into<String>,
        emit_transport: Box<dyn FrameTransport>,
        sync_transport: Box<dyn FrameTransport>,
    ) -> Self {
        Self::from_transports_with_config(
            endpoint,
            emit_transport,
            sync_transport,
            NonBlockingFrameClientConfig::default(),
        )
    }

    /// Construct a connected client from custom [`FrameTransport`] instances and
    /// explicit [`NonBlockingFrameClientConfig`].
    pub fn from_transports_with_config(
        endpoint: impl Into<String>,
        emit_transport: Box<dyn FrameTransport>,
        sync_transport: Box<dyn FrameTransport>,
        config: NonBlockingFrameClientConfig,
    ) -> Self {
        Self::from_transports_inner(
            endpoint.into(),
            emit_transport,
            sync_transport,
            config,
            |name, task| {
                std::thread::Builder::new()
                    .name(name)
                    .spawn(task)
                    .map(|_| ())
            },
        )
    }

    fn from_transports_inner<S>(
        endpoint: String,
        mut emit_transport: Box<dyn FrameTransport>,
        sync_transport: Box<dyn FrameTransport>,
        config: NonBlockingFrameClientConfig,
        spawner: S,
    ) -> Self
    where
        S: FnOnce(String, Box<dyn FnOnce() + Send + 'static>) -> io::Result<()>,
    {
        let capacity = config.queue_capacity.max(1);
        let max_frame_bytes = config.max_frame_bytes.max(1);
        let connected = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::sync_channel::<String>(capacity);

        let worker_connected = Arc::clone(&connected);
        let spawn_res = spawner(
            config.thread_name,
            Box::new(move || {
                while let Ok(frame) = rx.recv() {
                    if emit_transport.write_frame(&frame).is_err() {
                        worker_connected.store(false, Ordering::Relaxed);
                        break;
                    }
                }
            }),
        );

        if spawn_res.is_err() {
            // Container cgroup `pids.max` or RLIMIT_NPROC exhaustion: degrade
            // cleanly to disconnected no-op without panicking!
            return Self::noop();
        }

        Self {
            connected,
            inner: Some(Arc::new(ConnectedClientInner {
                endpoint,
                tx,
                sync_transport: Mutex::new(sync_transport),
                max_frame_bytes,
            })),
        }
    }

    /// Fast relaxed atomic check (`< 2 ns`) indicating whether a live peer
    /// connection is active.
    #[inline(always)]
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Connected endpoint path/pipe name, or `None` when disconnected/no-op.
    pub fn endpoint(&self) -> Option<&str> {
        if !self.is_connected() {
            return None;
        }
        self.inner.as_ref().map(|i| i.endpoint.as_str())
    }

    /// Explicitly mark this client handle disconnected and drop queued work.
    pub fn disconnect(&self) {
        self.connected.store(false, Ordering::Relaxed);
    }

    /// Zero-allocation headless no-op emitter: skips `build` completely when
    /// disconnected (`< 2 ns`).
    #[inline(always)]
    pub fn emit_with<F: FnOnce() -> String>(&self, build: F) -> bool {
        if !self.is_connected() {
            return false;
        }
        let line = build();
        self.emit_line(&line)
    }

    /// Serialize `value` as a single JSONL frame and enqueue it non-blockingly.
    /// Does zero work when disconnected.
    #[inline(always)]
    pub fn emit_json<T: serde::Serialize>(&self, value: &T) -> bool {
        if !self.is_connected() {
            return false;
        }
        let Ok(mut line) = serde_json::to_string(value) else {
            return false;
        };
        line.push('\n');
        self.emit_owned_frame(line)
    }

    /// Enqueue a UTF-8 frame for fire-and-forget background emission.
    ///
    /// Never blocks: returns `false` immediately if disconnected, if `frame`
    /// exceeds `max_frame_bytes`, or if the bounded queue is full.
    #[inline(always)]
    pub fn emit_line(&self, frame: &str) -> bool {
        if !self.is_connected() {
            return false;
        }
        self.emit_line_slow(frame)
    }

    #[cold]
    fn emit_line_slow(&self, frame: &str) -> bool {
        let mut owned = String::with_capacity(frame.len() + usize::from(!frame.ends_with('\n')));
        owned.push_str(frame);
        if !owned.ends_with('\n') {
            owned.push('\n');
        }
        self.emit_owned_frame(owned)
    }

    #[cold]
    fn emit_owned_frame(&self, owned: String) -> bool {
        let Some(inner) = &self.inner else {
            return false;
        };
        if owned.len() > inner.max_frame_bytes {
            return false;
        }
        match inner.tx.try_send(owned) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => false,
            Err(mpsc::TrySendError::Disconnected(_)) => {
                self.connected.store(false, Ordering::Relaxed);
                false
            }
        }
    }

    /// Send `frame` over the dedicated synchronous request channel and read one
    /// `\n`-terminated response line within `timeout`.
    ///
    /// - When disconnected / [`noop`](Self::noop), returns `Ok(None)` in `< 2 ns`.
    /// - When `timeout` elapses on a silent server, returns `Ok(None)` while
    ///   keeping the connection open.
    /// - When an underlying I/O error or peer disconnect occurs, transitions
    ///   `is_connected()` to `false` and returns `Err(io::Error)`.
    pub fn request_line(&self, frame: &str, timeout: Duration) -> io::Result<Option<String>> {
        if !self.is_connected() {
            return Ok(None);
        }
        let Some(inner) = &self.inner else {
            return Ok(None);
        };

        let mut payload = String::with_capacity(frame.len() + usize::from(!frame.ends_with('\n')));
        payload.push_str(frame);
        if !payload.ends_with('\n') {
            payload.push('\n');
        }
        if payload.len() > inner.max_frame_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "outbound frame exceeds max_frame_bytes ({})",
                    inner.max_frame_bytes
                ),
            ));
        }

        let mut transport = inner
            .sync_transport
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        if let Err(err) = transport.write_frame(&payload) {
            self.connected.store(false, Ordering::Relaxed);
            return Err(err);
        }

        match transport.read_line_timeout(timeout, inner.max_frame_bytes) {
            Ok(opt_line) => Ok(opt_line),
            Err(err) => {
                if err.kind() != io::ErrorKind::InvalidData {
                    self.connected.store(false, Ordering::Relaxed);
                }
                Err(err)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(windows))]
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicUsize;
    use std::time::Instant;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(1);

    fn unique_test_endpoint(tag: &str) -> String {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        #[cfg(windows)]
        {
            format!(r"\\.\pipe\ipckit-{tag}-{pid}-{n}")
        }
        #[cfg(unix)]
        {
            std::env::temp_dir()
                .join(format!("ipckit-{tag}-{pid}-{n}.sock"))
                .to_string_lossy()
                .into_owned()
        }
    }

    struct BlockingMockTransport {
        gate_rx: Option<mpsc::Receiver<()>>,
        fail_writes: bool,
        sent: Arc<Mutex<Vec<String>>>,
        replies: VecDeque<String>,
    }

    impl FrameTransport for BlockingMockTransport {
        fn write_frame(&mut self, frame: &str) -> io::Result<()> {
            if let Some(rx) = &self.gate_rx {
                let _ = rx.recv();
            }
            if self.fail_writes {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "simulated broken pipe",
                ));
            }
            self.sent.lock().unwrap().push(frame.to_string());
            Ok(())
        }

        fn read_line_timeout(
            &mut self,
            _timeout: Duration,
            _max_bytes: usize,
        ) -> io::Result<Option<String>> {
            if self.fail_writes {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "simulated broken pipe",
                ));
            }
            Ok(self.replies.pop_front())
        }
    }

    #[test]
    fn noop_client_skips_closure_and_never_errors() {
        let client = NonBlockingFrameClient::noop();
        assert!(!client.is_connected());
        assert!(client.endpoint().is_none());

        let mut invoked = false;
        let sent = client.emit_with(|| {
            invoked = true;
            r#"{"cmd":"emit"}"#.to_string()
        });
        assert!(!sent);
        assert!(!invoked, "noop emit_with must not evaluate closure");
        assert!(!client.emit_line(r#"{"cmd":"emit"}"#));
        assert_eq!(
            client
                .request_line(r#"{"cmd":"ping"}"#, Duration::from_millis(15))
                .unwrap(),
            None
        );
    }

    #[test]
    fn try_connect_missing_and_spawn_failure_degrade_to_noop() {
        let missing = unique_test_endpoint("absent");
        let client = NonBlockingFrameClient::try_connect(&missing, Duration::from_millis(5));
        assert!(!client.is_connected());
        assert!(client.endpoint().is_none());

        // Simulate cgroup pids.max exhaustion (`thread::Builder::spawn` returning EAGAIN).
        let sent = Arc::new(Mutex::new(Vec::new()));
        let spawn_failed_client = NonBlockingFrameClient::from_transports_inner(
            "mock://pids-exhausted".to_string(),
            Box::new(BlockingMockTransport {
                gate_rx: None,
                fail_writes: false,
                sent: Arc::clone(&sent),
                replies: VecDeque::new(),
            }),
            Box::new(BlockingMockTransport {
                gate_rx: None,
                fail_writes: false,
                sent,
                replies: VecDeque::new(),
            }),
            NonBlockingFrameClientConfig::default(),
            |_name, _task| {
                Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "Resource temporarily unavailable (pids.max)",
                ))
            },
        );
        assert!(!spawn_failed_client.is_connected());
        assert!(!spawn_failed_client.emit_line("{\"test\":1}"));
    }

    #[test]
    fn client_drops_on_full_queue_and_transitions_disconnected_on_broken_pipe() {
        let (gate_tx, gate_rx) = mpsc::channel::<()>();
        let sent = Arc::new(Mutex::new(Vec::new()));
        let cfg = NonBlockingFrameClientConfig {
            queue_capacity: 2,
            ..NonBlockingFrameClientConfig::default()
        };

        let client = NonBlockingFrameClient::from_transports_with_config(
            "mock://bounded",
            Box::new(BlockingMockTransport {
                gate_rx: Some(gate_rx),
                fail_writes: false,
                sent: Arc::clone(&sent),
                replies: VecDeque::new(),
            }),
            Box::new(BlockingMockTransport {
                gate_rx: None,
                fail_writes: true,
                sent: Arc::clone(&sent),
                replies: VecDeque::new(),
            }),
            cfg,
        );

        // 1 item may be pulled by worker + 2 buffered in sync_channel(2); flood 16 frames
        // to prove try_send drops cleanly without blocking or flipping `connected`!
        let mut accepted = 0usize;
        let mut dropped = 0usize;
        for i in 0..16 {
            if client.emit_line(&format!(r#"{{"seq":{i}}}"#)) {
                accepted += 1;
            } else {
                dropped += 1;
            }
        }
        assert!(accepted >= 2);
        assert!(dropped > 0, "bounded queue must drop overflow frames");
        assert!(
            client.is_connected(),
            "queue-full drop must not mark client disconnected"
        );

        // Unblock worker cleanly.
        drop(gate_tx);

        // Trigger a broken-pipe failure on sync_transport -> must mark disconnected!
        let err = client
            .request_line(r#"{"cmd":"ping"}"#, Duration::from_millis(10))
            .expect_err("broken sync transport must return Err");
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            !client.is_connected(),
            "transport I/O error must transition client to disconnected"
        );
        assert!(!client.emit_line(r#"{"after":"disconnect"}"#));
    }

    #[test]
    fn bind_exclusive_rejects_second_live_listener_without_clobbering() {
        let ep = unique_test_endpoint("exclusive");
        let primary = LocalFrameListener::bind_exclusive(&ep).expect("primary bind_exclusive");

        // Second bind_exclusive on the same live endpoint must fail with AlreadyExists / AddrInUse!
        let err = match LocalFrameListener::bind_exclusive(&ep) {
            Ok(_) => panic!("second bind_exclusive must not clobber live listener"),
            Err(e) => e,
        };
        assert!(
            err.is_addr_in_use(),
            "expected AlreadyExists / AddrInUse, got: {err:?}"
        );

        // Primary listener must STILL accept client connections cleanly afterwards
        // with zero phantom probe connections in its accept queue!
        let ep_client = primary.endpoint().to_string();
        let server_thread = std::thread::spawn(move || {
            let mut srv = primary
                .accept_timeout(Duration::from_secs(2))
                .expect("primary accept");
            let line = srv
                .read_line_timeout(Duration::from_secs(1), DEFAULT_MAX_FRAME_BYTES)
                .expect("srv read")
                .expect("srv line");
            assert_eq!(line, "{\"ping\":1}\n");
            srv.write_frame_timeout("{\"pong\":1}", Duration::from_secs(1))
                .expect("srv write");
        });

        let mut cli =
            LocalFrameStream::connect(&ep_client).expect("client connect to live primary");
        cli.write_frame_timeout("{\"ping\":1}", Duration::from_secs(1))
            .expect("cli write");
        let reply = cli
            .read_line_timeout(Duration::from_secs(1), DEFAULT_MAX_FRAME_BYTES)
            .expect("cli read")
            .expect("cli reply");
        assert_eq!(reply, "{\"pong\":1}\n");
        server_thread.join().unwrap();

        // After primary listener dropped, re-binding the endpoint must succeed!
        let rebound = LocalFrameListener::bind_exclusive(&ep).expect("rebind after primary drop");
        drop(rebound);
    }

    #[cfg(unix)]
    #[test]
    fn unix_bind_exclusive_cleans_up_stale_socket_and_sets_0700_parent() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let nested_sock = dir.path().join("runtime-0700").join("stale.sock");
        std::fs::DirBuilder::new()
            .recursive(true)
            .create(nested_sock.parent().unwrap())
            .unwrap();
        // Create a real AF_UNIX socket inode and leak the fd-closed file on disk by
        // binding std::os::unix::net::UnixListener and dropping it WITHOUT unlinking.
        {
            let raw_listener = std::os::unix::net::UnixListener::bind(&nested_sock).unwrap();
            drop(raw_listener);
        }
        assert!(
            nested_sock.exists(),
            "stale socket inode must remain on disk"
        );

        // bind_exclusive must detect ConnectionRefused, unlink stale inode, and bind!
        let sock_str = nested_sock.to_string_lossy().into_owned();
        let listener = LocalFrameListener::bind_exclusive(&sock_str)
            .expect("bind_exclusive should recover stale socket");
        drop(listener);

        // Also verify missing parent directory creation uses mode 0700.
        let fresh_sock = dir.path().join("fresh-parent").join("daemon.sock");
        let fresh_listener =
            LocalFrameListener::bind_exclusive(&fresh_sock.to_string_lossy()).unwrap();
        let mode = std::fs::metadata(fresh_sock.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        drop(fresh_listener);
    }

    #[test]
    fn read_line_timeout_honors_15ms_budget_against_silent_server() {
        let ep = unique_test_endpoint("silent15ms");
        let listener = LocalFrameListener::bind_exclusive(&ep).expect("bind silent server");
        let connect_ep = listener.endpoint().to_string();

        let (release_tx, release_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            // Accept both emit_stream and sync_stream for NonBlockingFrameClient,
            // then hold both open silently without ever replying.
            let _s1 = listener
                .accept_timeout(Duration::from_secs(2))
                .expect("accept 1");
            let _s2 = listener
                .accept_timeout(Duration::from_secs(2))
                .expect("accept 2");
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });

        let client = NonBlockingFrameClient::try_connect(&connect_ep, Duration::from_millis(200));
        assert!(
            client.is_connected(),
            "client should connect to silent server"
        );

        let start = Instant::now();
        let res = client
            .request_line(
                r#"{"cmd":"yield_overlay","token":1}"#,
                Duration::from_millis(15),
            )
            .expect("silent timeout must return Ok(None), not I/O Err");
        let elapsed = start.elapsed();

        assert_eq!(res, None, "silent server must time out with None");
        assert!(
            elapsed < Duration::from_millis(120),
            "15 ms read_line_timeout stalled for {elapsed:?}"
        );
        assert!(
            client.is_connected(),
            "timeout on live server must keep client connected"
        );

        // Now drop the server streams and verify the next request detects disconnect!
        let _ = release_tx.send(());
        server.join().unwrap();

        let disconnect_res =
            client.request_line(r#"{"cmd":"ping","token":2}"#, Duration::from_millis(50));
        assert!(
            disconnect_res.is_err(),
            "closed server must return Err on next request"
        );
        assert!(!client.is_connected());
    }
}
