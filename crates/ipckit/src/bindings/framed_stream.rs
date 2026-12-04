//! Python bindings for container-safe endpoint resolution, bounded-timeout
//! framed streams (`LocalFrameListener`, `LocalFrameStream`), and zero-crash
//! non-blocking JSONL client (`NonBlockingFrameClient`).

use std::io;
use std::sync::Arc;
use std::time::Duration;

use pyo3::exceptions::{PyIOError, PyOSError, PyTimeoutError, PyValueError};
use pyo3::prelude::*;

use super::json_utils::py_to_json_value;
use crate::endpoint::{
    expand_tilde_safe as rust_expand_tilde_safe,
    resolve_local_endpoint as rust_resolve_local_endpoint,
};
use crate::framed_stream::{
    LocalFrameListener as RustLocalFrameListener, LocalFrameStream as RustLocalFrameStream,
    NonBlockingFrameClient as RustNonBlockingFrameClient, NonBlockingFrameClientConfig,
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_MAX_FRAME_BYTES, DEFAULT_QUEUE_CAPACITY,
};

fn map_frame_io_err(err: io::Error) -> PyErr {
    match err.kind() {
        io::ErrorKind::TimedOut => PyTimeoutError::new_err(err.to_string()),
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => {
            PyValueError::new_err(err.to_string())
        }
        _ => PyIOError::new_err(err.to_string()),
    }
}

/// Expand a leading `~` or `~/` safely without failing in rootless containers
/// where `$HOME` and `$USERPROFILE` are unset.
#[pyfunction]
pub fn expand_tilde_safe(path: &str) -> String {
    rust_expand_tilde_safe(path).to_string_lossy().into_owned()
}

/// Resolve a local IPC endpoint with optional environment variable override,
/// container-safe tilde expansion, and Unix `sun_path` length bounding.
#[pyfunction]
#[pyo3(signature = (default_endpoint, env_override=None))]
pub fn resolve_local_endpoint(default_endpoint: &str, env_override: Option<&str>) -> String {
    rust_resolve_local_endpoint(default_endpoint, env_override)
}

/// Cross-platform bounded-timeout local IPC listener (Windows Overlapped Named
/// Pipe / Unix Domain Socket) with exclusive single-instance protection.
#[pyclass(name = "LocalFrameListener")]
pub struct PyLocalFrameListener {
    endpoint: String,
    inner: parking_lot::Mutex<Option<Arc<RustLocalFrameListener>>>,
}

#[pymethods]
impl PyLocalFrameListener {
    #[new]
    #[pyo3(signature = (endpoint, exclusive=true))]
    fn new(endpoint: &str, exclusive: bool) -> PyResult<Self> {
        let listener = if exclusive {
            RustLocalFrameListener::bind_exclusive(endpoint)?
        } else {
            RustLocalFrameListener::bind(endpoint)?
        };
        let ep = listener.endpoint().to_string();
        Ok(Self {
            endpoint: ep,
            inner: parking_lot::Mutex::new(Some(Arc::new(listener))),
        })
    }

    /// Bind a local frame listener at `endpoint`.
    #[staticmethod]
    fn bind(endpoint: &str) -> PyResult<Self> {
        Self::new(endpoint, true)
    }

    /// Bind an exclusive single-owner listener at `endpoint`, refusing with
    /// `FileExistsError` when another live listener owns the endpoint.
    #[staticmethod]
    fn bind_exclusive(endpoint: &str) -> PyResult<Self> {
        Self::new(endpoint, true)
    }

    /// Resolved platform endpoint path or pipe name.
    #[getter]
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Accept an incoming connection (releases the GIL while waiting).
    fn accept(&self, py: Python<'_>) -> PyResult<PyLocalFrameStream> {
        let listener = self
            .inner
            .lock()
            .as_ref()
            .cloned()
            .ok_or_else(|| PyOSError::new_err("LocalFrameListener is closed"))?;
        let stream = py.detach(|| listener.accept())?;
        Ok(PyLocalFrameStream::from_rust(stream))
    }

    /// Accept an incoming connection within `timeout_ms` milliseconds.
    fn accept_timeout(&self, py: Python<'_>, timeout_ms: u64) -> PyResult<PyLocalFrameStream> {
        let listener = self
            .inner
            .lock()
            .as_ref()
            .cloned()
            .ok_or_else(|| PyOSError::new_err("LocalFrameListener is closed"))?;
        let timeout = Duration::from_millis(timeout_ms);
        let stream = py.detach(|| listener.accept_timeout(timeout))?;
        Ok(PyLocalFrameStream::from_rust(stream))
    }

    /// Close the listener immediately.
    fn close(&self) {
        self.inner.lock().take();
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        self.close();
        false
    }
}

/// Cross-platform bounded-timeout byte & newline-delimited frame stream.
#[pyclass(name = "LocalFrameStream")]
pub struct PyLocalFrameStream {
    endpoint: String,
    inner: parking_lot::Mutex<Option<RustLocalFrameStream>>,
}

impl PyLocalFrameStream {
    pub(crate) fn from_rust(stream: RustLocalFrameStream) -> Self {
        let endpoint = stream.endpoint().to_string();
        Self {
            endpoint,
            inner: parking_lot::Mutex::new(Some(stream)),
        }
    }
}

#[pymethods]
impl PyLocalFrameStream {
    /// Connect to `endpoint` with an optional bounded `connect_timeout_ms`
    /// (`2 ms` default on Windows, `50 ms` default on Unix).
    #[staticmethod]
    #[pyo3(signature = (endpoint, connect_timeout_ms=None))]
    fn connect(py: Python<'_>, endpoint: &str, connect_timeout_ms: Option<u64>) -> PyResult<Self> {
        let timeout = connect_timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_CONNECT_TIMEOUT);
        let ep = endpoint.to_string();
        let stream = py.detach(move || RustLocalFrameStream::connect_timeout(&ep, timeout))?;
        Ok(Self::from_rust(stream))
    }

    /// Connect to `endpoint` with an explicit `timeout_ms` budget.
    #[staticmethod]
    fn connect_timeout(py: Python<'_>, endpoint: &str, timeout_ms: u64) -> PyResult<Self> {
        Self::connect(py, endpoint, Some(timeout_ms))
    }

    /// Resolved platform endpoint path or pipe name.
    #[getter]
    fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Write all `data` bytes within `timeout_ms` milliseconds (releases GIL).
    #[pyo3(signature = (data, timeout_ms=100))]
    fn write_all_timeout(&self, py: Python<'_>, data: Vec<u8>, timeout_ms: u64) -> PyResult<()> {
        let timeout = Duration::from_millis(timeout_ms);
        py.detach(|| {
            let mut guard = self.inner.lock();
            let stream = guard
                .as_mut()
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "stream is closed"))?;
            stream.write_all_timeout(&data, timeout)
        })
        .map_err(map_frame_io_err)
    }

    /// Write a UTF-8 frame (appending `\n` if absent) within `timeout_ms`.
    #[pyo3(signature = (frame, timeout_ms=100))]
    fn write_frame_timeout(&self, py: Python<'_>, frame: &str, timeout_ms: u64) -> PyResult<()> {
        let owned = frame.to_string();
        let timeout = Duration::from_millis(timeout_ms);
        py.detach(move || {
            let mut guard = self.inner.lock();
            let stream = guard
                .as_mut()
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "stream is closed"))?;
            stream.write_frame_timeout(&owned, timeout)
        })
        .map_err(map_frame_io_err)
    }

    /// Read one `\n`-terminated UTF-8 line within `timeout_ms` (releases GIL).
    ///
    /// Returns `None` if `timeout_ms` expires before a full line arrives.
    #[pyo3(signature = (timeout_ms, max_bytes=DEFAULT_MAX_FRAME_BYTES))]
    fn read_line_timeout(
        &self,
        py: Python<'_>,
        timeout_ms: u64,
        max_bytes: usize,
    ) -> PyResult<Option<String>> {
        let timeout = Duration::from_millis(timeout_ms);
        py.detach(|| {
            let mut guard = self.inner.lock();
            let stream = guard
                .as_mut()
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "stream is closed"))?;
            stream.read_line_timeout(timeout, max_bytes)
        })
        .map_err(map_frame_io_err)
    }

    /// Close the underlying OS handle / file descriptor immediately.
    fn close(&self) {
        self.inner.lock().take();
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        self.close();
        false
    }
}

/// Reusable zero-crash, non-blocking JSONL / line-framed IPC client.
#[pyclass(name = "NonBlockingFrameClient")]
pub struct PyNonBlockingFrameClient {
    inner: RustNonBlockingFrameClient,
}

#[pymethods]
impl PyNonBlockingFrameClient {
    /// Return a permanently disconnected headless no-op client (`< 2 ns` check).
    #[staticmethod]
    fn noop() -> Self {
        Self {
            inner: RustNonBlockingFrameClient::noop(),
        }
    }

    /// Attempt to connect to `endpoint`; never raises — degrades to `noop()` on
    /// any connection or thread-spawn failure.
    #[staticmethod]
    #[pyo3(signature = (endpoint, connect_timeout_ms=None, queue_capacity=DEFAULT_QUEUE_CAPACITY, max_frame_bytes=DEFAULT_MAX_FRAME_BYTES))]
    fn try_connect(
        py: Python<'_>,
        endpoint: &str,
        connect_timeout_ms: Option<u64>,
        queue_capacity: usize,
        max_frame_bytes: usize,
    ) -> Self {
        let ep = endpoint.to_string();
        let cfg = NonBlockingFrameClientConfig {
            connect_timeout: connect_timeout_ms
                .map(Duration::from_millis)
                .unwrap_or(DEFAULT_CONNECT_TIMEOUT),
            queue_capacity,
            max_frame_bytes,
            ..NonBlockingFrameClientConfig::default()
        };
        let inner =
            py.detach(move || RustNonBlockingFrameClient::try_connect_with_config(&ep, cfg));
        Self { inner }
    }

    /// Fast atomic check indicating whether a live peer connection is active.
    #[getter]
    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    /// Connected endpoint path/pipe name, or `None` in headless no-op mode.
    #[getter]
    fn endpoint(&self) -> Option<String> {
        self.inner.endpoint().map(str::to_owned)
    }

    /// Enqueue a UTF-8 frame for fire-and-forget emission without blocking.
    fn emit_line(&self, frame: &str) -> bool {
        self.inner.emit_line(frame)
    }

    /// Serialize `obj` to JSONL in Rust and enqueue it without blocking.
    /// Does zero work when disconnected.
    fn emit_json(&self, obj: &Bound<'_, PyAny>) -> PyResult<bool> {
        if !self.inner.is_connected() {
            return Ok(false);
        }
        let value = py_to_json_value(obj)?;
        Ok(self.inner.emit_json(&value))
    }

    /// Send `frame` over the dedicated synchronous request stream and await a
    /// single `\n`-terminated response line within `timeout_ms` (releases GIL).
    #[pyo3(signature = (frame, timeout_ms=15))]
    fn request_line(
        &self,
        py: Python<'_>,
        frame: &str,
        timeout_ms: u64,
    ) -> PyResult<Option<String>> {
        if !self.inner.is_connected() {
            return Ok(None);
        }
        let client = self.inner.clone();
        let owned = frame.to_string();
        let timeout = Duration::from_millis(timeout_ms);
        py.detach(move || client.request_line(&owned, timeout))
            .map_err(map_frame_io_err)
    }

    /// Disconnect this client handle.
    fn close(&self) {
        self.inner.disconnect();
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    #[pyo3(signature = (_exc_type=None, _exc_val=None, _exc_tb=None))]
    fn __exit__(
        &self,
        _exc_type: Option<&Bound<'_, PyAny>>,
        _exc_val: Option<&Bound<'_, PyAny>>,
        _exc_tb: Option<&Bound<'_, PyAny>>,
    ) -> bool {
        self.close();
        false
    }
}
