//! Windows-specific IPC utilities
//!
//! Provides Named Pipes and other Windows-specific IPC mechanisms.

use crate::error::{IpcError, Result};
use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::Pipes::*;
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// Windows Named Pipe handle wrapper
pub struct PipeHandle {
    handle: HANDLE,
}

impl PipeHandle {
    /// Create a new pipe handle
    pub fn new(handle: HANDLE) -> Self {
        Self { handle }
    }

    /// Get the raw handle
    pub fn as_raw(&self) -> HANDLE {
        self.handle
    }

    /// Check if the handle is valid
    pub fn is_valid(&self) -> bool {
        !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE
    }
}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        if self.is_valid() {
            unsafe { CloseHandle(self.handle) };
        }
    }
}

unsafe impl Send for PipeHandle {}
unsafe impl Sync for PipeHandle {}

/// Windows Named Pipe server
pub struct NamedPipeServer {
    handle: PipeHandle,
    name: String,
}

/// Windows Named Pipe client
pub struct NamedPipeClient {
    handle: PipeHandle,
    name: String,
}

fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn pipe_name(name: &str) -> String {
    if name.starts_with(r"\\.\pipe\") {
        name.to_string()
    } else {
        format!(r"\\.\pipe\{}", name)
    }
}

impl NamedPipeServer {
    /// Create a new named pipe server
    ///
    /// # Arguments
    /// * `name` - The pipe name (will be prefixed with `\\.\pipe\` if not already)
    /// * `max_instances` - Maximum number of instances (use 0 for unlimited)
    pub fn create(name: &str, max_instances: u32) -> Result<Self> {
        let pipe_name = pipe_name(name);
        let wide_name = to_wide(&pipe_name);

        let instances = if max_instances == 0 {
            PIPE_UNLIMITED_INSTANCES
        } else {
            max_instances
        };

        let handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                instances,
                4096, // Output buffer size
                4096, // Input buffer size
                0,    // Default timeout
                ptr::null(),
            )
        };

        if handle == INVALID_HANDLE_VALUE {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }

        Ok(Self {
            handle: PipeHandle::new(handle),
            name: pipe_name,
        })
    }

    /// Wait for a client to connect
    pub fn wait_for_connection(&self) -> Result<()> {
        let ret = unsafe { ConnectNamedPipe(self.handle.as_raw(), ptr::null_mut()) };

        if ret == 0 {
            let err = std::io::Error::last_os_error();
            // ERROR_PIPE_CONNECTED (535) means client already connected
            if err.raw_os_error() != Some(535) {
                return Err(IpcError::Io(err));
            }
        }

        Ok(())
    }

    /// Disconnect the current client
    pub fn disconnect(&self) -> Result<()> {
        let ret = unsafe { DisconnectNamedPipe(self.handle.as_raw()) };
        if ret == 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    }

    /// Get the pipe name
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Flush the pipe buffers
    pub fn flush(&self) -> Result<()> {
        let ret = unsafe { FlushFileBuffers(self.handle.as_raw()) };
        if ret == 0 {
            return Err(IpcError::Io(std::io::Error::last_os_error()));
        }
        Ok(())
    }
}

impl Read for NamedPipeServer {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut bytes_read: u32 = 0;
        let ret = unsafe {
            ReadFile(
                self.handle.as_raw(),
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                &mut bytes_read,
                ptr::null_mut(),
            )
        };

        if ret == 0 {
            let err = std::io::Error::last_os_error();
            // ERROR_BROKEN_PIPE means the client disconnected
            if err.raw_os_error() == Some(109) {
                return Ok(0);
            }
            return Err(err);
        }

        Ok(bytes_read as usize)
    }
}

impl Write for NamedPipeServer {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut bytes_written: u32 = 0;
        let ret = unsafe {
            WriteFile(
                self.handle.as_raw(),
                buf.as_ptr() as *const _,
                buf.len() as u32,
                &mut bytes_written,
                ptr::null_mut(),
            )
        };

        if ret == 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(bytes_written as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        NamedPipeServer::flush(self).map_err(|e| match e {
            IpcError::Io(e) => e,
            _ => std::io::Error::other(e.to_string()),
        })
    }
}

impl NamedPipeClient {
    /// Connect to an existing named pipe
    pub fn connect(name: &str) -> Result<Self> {
        let pipe_name = pipe_name(name);
        let wide_name = to_wide(&pipe_name);

        let handle = unsafe {
            CreateFileW(
                wide_name.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                ptr::null(),
                OPEN_EXISTING,
                0,
                INVALID_HANDLE_VALUE,
            )
        };

        if handle == INVALID_HANDLE_VALUE {
            let err = std::io::Error::last_os_error();
            return Err(match err.raw_os_error() {
                Some(2) => IpcError::NotFound(pipe_name), // ERROR_FILE_NOT_FOUND
                Some(5) => IpcError::PermissionDenied(pipe_name), // ERROR_ACCESS_DENIED
                Some(231) => IpcError::InvalidState("All pipe instances are busy".into()), // ERROR_PIPE_BUSY
                _ => IpcError::Io(err),
            });
        }

        Ok(Self {
            handle: PipeHandle::new(handle),
            name: pipe_name,
        })
    }

    /// Connect with timeout (in milliseconds)
    pub fn connect_with_timeout(name: &str, timeout_ms: u32) -> Result<Self> {
        let pipe_name = pipe_name(name);
        let wide_name = to_wide(&pipe_name);

        // Wait for the pipe to become available
        let ret = unsafe { WaitNamedPipeW(wide_name.as_ptr(), timeout_ms) };

        if ret == 0 {
            let err = std::io::Error::last_os_error();
            return Err(match err.raw_os_error() {
                Some(2) => IpcError::NotFound(pipe_name),
                Some(121) => IpcError::Timeout, // ERROR_SEM_TIMEOUT
                _ => IpcError::Io(err),
            });
        }

        Self::connect(name)
    }

    /// Get the pipe name
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl Read for NamedPipeClient {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut bytes_read: u32 = 0;
        let ret = unsafe {
            ReadFile(
                self.handle.as_raw(),
                buf.as_mut_ptr() as *mut _,
                buf.len() as u32,
                &mut bytes_read,
                ptr::null_mut(),
            )
        };

        if ret == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(109) {
                return Ok(0);
            }
            return Err(err);
        }

        Ok(bytes_read as usize)
    }
}

impl Write for NamedPipeClient {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut bytes_written: u32 = 0;
        let ret = unsafe {
            WriteFile(
                self.handle.as_raw(),
                buf.as_ptr() as *const _,
                buf.len() as u32,
                &mut bytes_written,
                ptr::null_mut(),
            )
        };

        if ret == 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(bytes_written as usize)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let ret = unsafe { FlushFileBuffers(self.handle.as_raw()) };
        if ret == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

// Note: Mailslot functionality removed for simplicity
// Use Named Pipes for bidirectional communication instead

// ============================================================================
// Helper functions for local_socket module (native backend)
// ============================================================================

/// Create a named pipe for server use (used by local_socket native backend)
pub fn create_named_pipe_for_server(name: &str) -> Result<PipeHandle> {
    let pipe_name = pipe_name(name);
    let wide_name = to_wide(&pipe_name);

    let handle = unsafe {
        CreateNamedPipeW(
            wide_name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            ptr::null(),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        return Err(IpcError::Io(std::io::Error::last_os_error()));
    }

    Ok(PipeHandle::new(handle))
}

/// Wait for a client to connect to the pipe handle
pub fn wait_for_client_handle(handle: &PipeHandle) -> Result<()> {
    let ret = unsafe { ConnectNamedPipe(handle.as_raw(), ptr::null_mut()) };

    if ret == 0 {
        let err = std::io::Error::last_os_error();
        // ERROR_PIPE_CONNECTED (535) means client already connected
        if err.raw_os_error() != Some(535) {
            return Err(IpcError::Io(err));
        }
    }

    Ok(())
}

/// Connect to an existing named pipe (used by local_socket native backend)
pub fn connect_to_named_pipe(name: &str) -> Result<PipeHandle> {
    let pipe_name = pipe_name(name);
    let wide_name = to_wide(&pipe_name);

    let handle = unsafe {
        CreateFileW(
            wide_name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            ptr::null(),
            OPEN_EXISTING,
            0,
            INVALID_HANDLE_VALUE,
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        let err = std::io::Error::last_os_error();
        return Err(match err.raw_os_error() {
            Some(2) => IpcError::NotFound(pipe_name),
            Some(5) => IpcError::PermissionDenied(pipe_name),
            _ => IpcError::Io(err),
        });
    }

    Ok(PipeHandle::new(handle))
}

/// Read from a pipe handle
pub fn read_pipe(handle: &PipeHandle, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut bytes_read: u32 = 0;
    let ret = unsafe {
        ReadFile(
            handle.as_raw(),
            buf.as_mut_ptr() as *mut _,
            buf.len() as u32,
            &mut bytes_read,
            ptr::null_mut(),
        )
    };

    if ret == 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(109) {
            return Ok(0);
        }
        return Err(err);
    }

    Ok(bytes_read as usize)
}

/// Write to a pipe handle
pub fn write_pipe(handle: &PipeHandle, buf: &[u8]) -> std::io::Result<usize> {
    let mut bytes_written: u32 = 0;
    let ret = unsafe {
        WriteFile(
            handle.as_raw(),
            buf.as_ptr() as *const _,
            buf.len() as u32,
            &mut bytes_written,
            ptr::null_mut(),
        )
    };

    if ret == 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(bytes_written as usize)
}

// ============================================================================
// Hardened Overlapped Named Pipe (`FILE_FLAG_OVERLAPPED`)
// ============================================================================

struct EventGuard(HANDLE);

impl EventGuard {
    fn create_manual_reset() -> io::Result<Self> {
        let handle = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }
}

impl Drop for EventGuard {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

fn duration_to_wait_ms(dur: Duration) -> u32 {
    if dur.is_zero() {
        return 0;
    }
    let ms = dur.as_millis();
    if ms == 0 {
        1
    } else {
        ms.min(u128::from(u32::MAX - 1)) as u32
    }
}

fn map_win32_pipe_io_error(err: io::Error) -> io::Error {
    match err.raw_os_error().map(|c| c as u32) {
        Some(ERROR_BROKEN_PIPE) | Some(ERROR_NO_DATA) => {
            io::Error::new(io::ErrorKind::BrokenPipe, err)
        }
        Some(ERROR_FILE_NOT_FOUND) => io::Error::new(io::ErrorKind::NotFound, err),
        Some(ERROR_ACCESS_DENIED) => io::Error::new(io::ErrorKind::PermissionDenied, err),
        Some(ERROR_SEM_TIMEOUT) => io::Error::new(io::ErrorKind::TimedOut, err),
        _ => err,
    }
}

/// Overlapped Windows Named Pipe supporting strict bounded-timeout connect,
/// accept, write, and newline-delimited frame reads (`CancelIoEx` + `OVERLAPPED`).
///
/// Unlike synchronous `ReadFile`/`WriteFile` handles, an [`OverlappedNamedPipe`]
/// never hangs a caller thread if a peer freezes mid-frame.
pub struct OverlappedNamedPipe {
    handle: PipeHandle,
    name: String,
    read_buf: Vec<u8>,
}

impl OverlappedNamedPipe {
    /// Connect to a named pipe server with a default `2 ms` busy-wait budget.
    pub fn connect(name: &str) -> io::Result<Self> {
        Self::connect_timeout(name, Duration::from_millis(2))
    }

    /// Connect to a named pipe server with `FILE_FLAG_OVERLAPPED` and a strict
    /// `connect_timeout` bound on `WaitNamedPipeW`.
    pub fn connect_timeout(name: &str, connect_timeout: Duration) -> io::Result<Self> {
        let full_name = pipe_name(name);
        let wide_name = to_wide(&full_name);
        let flags = FILE_ATTRIBUTE_NORMAL
            | FILE_FLAG_OVERLAPPED
            | SECURITY_SQOS_PRESENT
            | SECURITY_IDENTIFICATION;

        let deadline = Instant::now() + connect_timeout;
        let handle = loop {
            let h = unsafe {
                CreateFileW(
                    wide_name.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    flags,
                    ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE && !h.is_null() {
                break h;
            }

            let err = io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0) as u32;
            if raw == ERROR_PIPE_BUSY {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("named pipe busy beyond {connect_timeout:?}: {full_name}"),
                    ));
                }
                let wait_ms = duration_to_wait_ms(deadline.saturating_duration_since(now)).max(1);
                let ok = unsafe { WaitNamedPipeW(wide_name.as_ptr(), wait_ms) };
                if ok != 0 {
                    continue;
                }
                let wait_err = io::Error::last_os_error();
                if wait_err.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!("named pipe not found: {full_name}"),
                    ));
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("named pipe busy beyond {connect_timeout:?}: {full_name}"),
                ));
            }
            return Err(map_win32_pipe_io_error(err));
        };

        let mode: u32 = PIPE_READMODE_BYTE;
        unsafe {
            let _ = SetNamedPipeHandleState(handle, &mode, ptr::null(), ptr::null());
        }

        Ok(Self {
            handle: PipeHandle::new(handle),
            name: full_name,
            read_buf: Vec::with_capacity(512),
        })
    }

    /// Create a server-side overlapped named pipe instance.
    ///
    /// When `first_instance` is `true`, passes `FILE_FLAG_FIRST_PIPE_INSTANCE`
    /// so that if another daemon already owns `name`, `io::ErrorKind::AddrInUse`
    /// is returned atomically without clobbering the live server.
    pub fn create_server(name: &str, first_instance: bool, max_instances: u32) -> io::Result<Self> {
        let full_name = pipe_name(name);
        let wide_name = to_wide(&full_name);

        let instances = if max_instances == 0 || max_instances >= PIPE_UNLIMITED_INSTANCES {
            PIPE_UNLIMITED_INSTANCES
        } else {
            max_instances
        };

        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first_instance {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }

        let pipe_mode =
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;

        let handle = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                open_mode,
                pipe_mode,
                instances,
                16 * 1024,
                16 * 1024,
                0,
                ptr::null(),
            )
        };

        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0) as u32;
            if raw == ERROR_PIPE_BUSY {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("named pipe already in use (busy): {full_name}"),
                ));
            }
            if first_instance && raw == ERROR_ACCESS_DENIED {
                // On Windows, `FILE_FLAG_FIRST_PIPE_INSTANCE` fails with
                // `ERROR_ACCESS_DENIED` when an instance of the pipe already exists.
                // Probe `WaitNamedPipeW` to confirm the pipe exists in `\\.\pipe\`.
                let wait_ok = unsafe { WaitNamedPipeW(wide_name.as_ptr(), 1) };
                let probe_raw = io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
                let pipe_exists = wait_ok != 0 || probe_raw != ERROR_FILE_NOT_FOUND;
                if pipe_exists {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!("named pipe already exists: {full_name}"),
                    ));
                }
            }
            return Err(map_win32_pipe_io_error(err));
        }

        Ok(Self {
            handle: PipeHandle::new(handle),
            name: full_name,
            read_buf: Vec::with_capacity(512),
        })
    }

    /// Wait for a client to connect to this server pipe instance, optionally
    /// bounded by `timeout`.
    pub fn accept_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        let guard = EventGuard::create_manual_reset()?;
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = guard.0;

        let ret = unsafe { ConnectNamedPipe(self.handle.as_raw(), &mut ov) };
        if ret != 0 {
            return Ok(());
        }

        let err = io::Error::last_os_error();
        let raw = err.raw_os_error().unwrap_or(0) as u32;
        if raw == ERROR_PIPE_CONNECTED {
            return Ok(());
        }
        if raw != ERROR_IO_PENDING {
            return Err(map_win32_pipe_io_error(err));
        }

        let wait_ms = timeout.map(duration_to_wait_ms).unwrap_or(INFINITE);
        let wait = unsafe { WaitForSingleObject(guard.0, wait_ms) };
        if wait == WAIT_OBJECT_0 {
            let mut transferred = 0u32;
            let ok = unsafe { GetOverlappedResult(self.handle.as_raw(), &ov, &mut transferred, 1) };
            if ok == 0 {
                let gerr = io::Error::last_os_error();
                if gerr.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) {
                    return Ok(());
                }
                return Err(map_win32_pipe_io_error(gerr));
            }
            Ok(())
        } else if wait == WAIT_TIMEOUT {
            unsafe {
                let _ = CancelIoEx(self.handle.as_raw(), &ov);
                let mut drained = 0u32;
                let _ = GetOverlappedResult(self.handle.as_raw(), &ov, &mut drained, 1);
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("accept timed out on named pipe: {}", self.name),
            ))
        } else {
            unsafe {
                let _ = CancelIoEx(self.handle.as_raw(), &ov);
                let mut drained = 0u32;
                let _ = GetOverlappedResult(self.handle.as_raw(), &ov, &mut drained, 1);
            }
            Err(io::Error::other(
                "WaitForSingleObject failed during ConnectNamedPipe",
            ))
        }
    }

    /// Full `\\.\pipe\...` endpoint name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Write all `bytes` using overlapped Win32 I/O within `timeout`.
    pub fn write_all_timeout(&mut self, bytes: &[u8], timeout: Duration) -> io::Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        let deadline = Instant::now() + timeout;
        let mut offset = 0usize;

        while offset < bytes.len() {
            let now = Instant::now();
            if offset > 0 && now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "overlapped pipe write timed out",
                ));
            }
            let wait_ms = if timeout.is_zero() {
                0
            } else {
                duration_to_wait_ms(deadline.saturating_duration_since(now)).max(1)
            };

            let guard = EventGuard::create_manual_reset()?;
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = guard.0;

            let slice = &bytes[offset..];
            let chunk_len = slice.len().min(u32::MAX as usize) as u32;
            let mut written = 0u32;
            let ret = unsafe {
                WriteFile(
                    self.handle.as_raw(),
                    slice.as_ptr().cast(),
                    chunk_len,
                    &mut written,
                    &mut ov,
                )
            };

            if ret != 0 {
                if written == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "overlapped pipe write returned 0 bytes",
                    ));
                }
                offset += written as usize;
                continue;
            }

            let err = io::Error::last_os_error();
            let raw = err.raw_os_error().unwrap_or(0) as u32;
            if raw != ERROR_IO_PENDING {
                return Err(map_win32_pipe_io_error(err));
            }

            let wait = unsafe { WaitForSingleObject(guard.0, wait_ms) };
            if wait == WAIT_OBJECT_0 {
                let mut transferred = 0u32;
                let ok =
                    unsafe { GetOverlappedResult(self.handle.as_raw(), &ov, &mut transferred, 1) };
                if ok == 0 {
                    return Err(map_win32_pipe_io_error(io::Error::last_os_error()));
                }
                if transferred == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "overlapped pipe write transferred 0 bytes",
                    ));
                }
                offset += transferred as usize;
            } else {
                unsafe {
                    let _ = CancelIoEx(self.handle.as_raw(), &ov);
                    let mut drained = 0u32;
                    let _ = GetOverlappedResult(self.handle.as_raw(), &ov, &mut drained, 1);
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "overlapped pipe write timed out",
                ));
            }
        }
        Ok(())
    }

    fn take_buffered_line(&mut self, max_bytes: usize) -> io::Result<Option<String>> {
        if let Some(pos) = self.read_buf.iter().position(|&b| b == b'\n') {
            if pos + 1 > max_bytes {
                self.read_buf.drain(..=pos);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("IPC frame exceeds max_bytes ({max_bytes})"),
                ));
            }
            let line_bytes: Vec<u8> = self.read_buf.drain(..=pos).collect();
            let line = String::from_utf8(line_bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(Some(line));
        }
        Ok(None)
    }

    /// Read a single `\n`-terminated UTF-8 line within `timeout`, enforcing
    /// `max_bytes` per frame.
    ///
    /// - Returns `Ok(Some(line))` (including trailing `\n`) when a complete
    ///   line is received before `timeout`.
    /// - Returns `Ok(None)` when `timeout` expires without a complete line;
    ///   any partial bytes read before cancellation remain buffered for the
    ///   next read.
    /// - Returns `Err(BrokenPipe)` when the peer closes the pipe, or
    ///   `Err(InvalidData)` if a frame exceeds `max_bytes` or is invalid UTF-8.
    pub fn read_line_timeout(
        &mut self,
        timeout: Duration,
        max_bytes: usize,
    ) -> io::Result<Option<String>> {
        let max_bytes = max_bytes.max(1);
        if let Some(line) = self.take_buffered_line(max_bytes)? {
            return Ok(Some(line));
        }

        let deadline = Instant::now() + timeout;
        let mut chunk = [0u8; 4096];

        loop {
            if self.read_buf.len() >= max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("IPC frame exceeds max_bytes ({max_bytes})"),
                ));
            }

            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let wait_ms = duration_to_wait_ms(deadline.saturating_duration_since(now)).max(1);

            let guard = EventGuard::create_manual_reset()?;
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = guard.0;

            let mut read_bytes = 0u32;
            let ret = unsafe {
                ReadFile(
                    self.handle.as_raw(),
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut read_bytes,
                    &mut ov,
                )
            };

            let n = if ret != 0 {
                read_bytes as usize
            } else {
                let err = io::Error::last_os_error();
                let raw = err.raw_os_error().unwrap_or(0) as u32;
                if raw == ERROR_MORE_DATA {
                    read_bytes as usize
                } else if raw == ERROR_BROKEN_PIPE || raw == ERROR_NO_DATA {
                    0
                } else if raw == ERROR_IO_PENDING {
                    let wait = unsafe { WaitForSingleObject(guard.0, wait_ms) };
                    if wait == WAIT_OBJECT_0 {
                        let mut transferred = 0u32;
                        let ok = unsafe {
                            GetOverlappedResult(self.handle.as_raw(), &ov, &mut transferred, 1)
                        };
                        if ok != 0 {
                            transferred as usize
                        } else {
                            let gerr = io::Error::last_os_error();
                            let graw = gerr.raw_os_error().unwrap_or(0) as u32;
                            if graw == ERROR_MORE_DATA {
                                transferred as usize
                            } else if graw == ERROR_BROKEN_PIPE || graw == ERROR_NO_DATA {
                                0
                            } else {
                                return Err(map_win32_pipe_io_error(gerr));
                            }
                        }
                    } else if wait == WAIT_TIMEOUT {
                        unsafe {
                            let _ = CancelIoEx(self.handle.as_raw(), &ov);
                            let mut drained = 0u32;
                            let _ = GetOverlappedResult(self.handle.as_raw(), &ov, &mut drained, 1);
                            if drained > 0 {
                                let len = (drained as usize).min(chunk.len());
                                self.read_buf.extend_from_slice(&chunk[..len]);
                            }
                        }
                        if let Some(line) = self.take_buffered_line(max_bytes)? {
                            return Ok(Some(line));
                        }
                        return Ok(None);
                    } else {
                        unsafe {
                            let _ = CancelIoEx(self.handle.as_raw(), &ov);
                            let mut drained = 0u32;
                            let _ = GetOverlappedResult(self.handle.as_raw(), &ov, &mut drained, 1);
                        }
                        return Err(io::Error::other(
                            "WaitForSingleObject failed during pipe ReadFile",
                        ));
                    }
                } else {
                    return Err(map_win32_pipe_io_error(err));
                }
            };

            if n == 0 {
                if self.read_buf.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "named pipe peer closed connection",
                    ));
                }
                if self.read_buf.len() > max_bytes {
                    self.read_buf.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("IPC frame exceeds max_bytes ({max_bytes})"),
                    ));
                }
                let tail = std::mem::take(&mut self.read_buf);
                let line = String::from_utf8(tail)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                return Ok(Some(line));
            }

            self.read_buf.extend_from_slice(&chunk[..n]);
            if let Some(line) = self.take_buffered_line(max_bytes)? {
                return Ok(Some(line));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_named_pipe() {
        let name = format!("test_pipe_{}", std::process::id());

        let handle = thread::spawn({
            let name = name.clone();
            move || {
                let mut server = NamedPipeServer::create(&name, 1).unwrap();
                server.wait_for_connection().unwrap();
                let mut buf = [0u8; 32];
                let n = server.read(&mut buf).unwrap();
                assert_eq!(&buf[..n], b"Hello!");
                server.write_all(b"World!").unwrap();
            }
        });

        thread::sleep(std::time::Duration::from_millis(100));

        let mut client = NamedPipeClient::connect(&name).unwrap();
        client.write_all(b"Hello!").unwrap();
        let mut buf = [0u8; 32];
        let n = client.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"World!");

        handle.join().unwrap();
    }
}
