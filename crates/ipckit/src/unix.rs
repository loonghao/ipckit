//! Unix-specific IPC utilities
//!
//! Provides Unix Domain Sockets and other Unix-specific IPC mechanisms.

use crate::endpoint::shorten_unix_socket_path;
use crate::error::{IpcError, Result};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Exclusive advisory `flock` guard held alongside a bound Unix domain socket
/// so concurrent `bind_exclusive` calls fail immediately with `AddrInUse`
/// without injecting probe connections into the live listener's accept queue.
pub struct SocketLockGuard {
    file: std::fs::File,
    lock_path: PathBuf,
}

impl SocketLockGuard {
    /// Unlink the sidecar `.lock` file while still holding the exclusive `flock`
    /// and then close the descriptor.
    pub fn cleanup_and_unlock(self) {
        let _ = std::fs::remove_file(&self.lock_path);
        drop(self.file);
    }
}

/// Unix Domain Socket server
pub struct UnixSocketServer {
    listener: UnixListener,
    path: PathBuf,
    lock_guard: Option<SocketLockGuard>,
}

/// Unix Domain Socket client connection
pub struct UnixSocketClient {
    stream: UnixStream,
}

/// Unix Domain Socket connection (from accept)
pub struct UnixSocketConnection {
    stream: UnixStream,
}

impl UnixSocketServer {
    /// Create a new Unix socket server at the given path
    pub fn bind<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref().to_path_buf();

        // Remove existing socket file if any
        let _ = std::fs::remove_file(&path);

        let listener = UnixListener::bind(&path).map_err(|e| match e.kind() {
            std::io::ErrorKind::PermissionDenied => {
                IpcError::PermissionDenied(path.display().to_string())
            }
            _ => IpcError::Io(e),
        })?;

        Ok(Self {
            listener,
            path,
            lock_guard: None,
        })
    }

    /// Accept a new connection
    pub fn accept(&self) -> Result<UnixSocketConnection> {
        let (stream, _) = self.listener.accept()?;
        Ok(UnixSocketConnection { stream })
    }

    /// Set the socket to non-blocking mode
    pub fn set_nonblocking(&self, nonblocking: bool) -> Result<()> {
        self.listener.set_nonblocking(nonblocking)?;
        Ok(())
    }

    /// Get the socket path
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Bind an exclusive Unix socket server without clobbering a live listener.
    ///
    /// - Shortens `path` into `std::env::temp_dir()` if it exceeds `sun_path` limits.
    /// - Creates missing parent directories with mode `0700`.
    /// - If `path` already exists, probes it with `connect_timeout(path, 50 ms)`:
    ///   - If a live server accepts (or backlog is saturated), returns
    ///     [`IpcError::AlreadyExists`] **without** unlinking the live socket!
    ///   - If stale (`ConnectionRefused` / `NotFound`), unlinks the stale socket
    ///     inode and binds cleanly.
    pub fn bind_exclusive<P: AsRef<Path>>(path: P) -> Result<Self> {
        let raw_path = path.as_ref();
        let (listener, bound_path, lock_guard) = bind_exclusive_locked(raw_path)
            .map_err(|e| IpcError::from_endpoint_io(&raw_path.display().to_string(), e))?;
        Ok(Self {
            listener,
            path: bound_path,
            lock_guard,
        })
    }

    /// Accept a new connection within `timeout`.
    pub fn accept_timeout(&self, timeout: Duration) -> Result<UnixSocketConnection> {
        let stream = accept_unix_timeout(&self.listener, timeout)
            .map_err(|e| IpcError::from_endpoint_io(&self.path.display().to_string(), e))?;
        Ok(UnixSocketConnection { stream })
    }
}

impl Drop for UnixSocketServer {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(guard) = self.lock_guard.take() {
            guard.cleanup_and_unlock();
        }
    }
}

impl UnixSocketClient {
    /// Connect to a Unix socket server
    pub fn connect<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        let stream = UnixStream::connect(path).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => IpcError::NotFound(path.display().to_string()),
            std::io::ErrorKind::PermissionDenied => {
                IpcError::PermissionDenied(path.display().to_string())
            }
            std::io::ErrorKind::ConnectionRefused => {
                IpcError::NotFound(format!("Connection refused: {}", path.display()))
            }
            _ => IpcError::Io(e),
        })?;

        Ok(Self { stream })
    }

    /// Set the socket to non-blocking mode
    pub fn set_nonblocking(&self, nonblocking: bool) -> Result<()> {
        self.stream.set_nonblocking(nonblocking)?;
        Ok(())
    }
}

impl Read for UnixSocketClient {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for UnixSocketClient {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

impl Read for UnixSocketConnection {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for UnixSocketConnection {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

/// Create a pair of connected Unix sockets
///
/// This is useful for parent-child process communication.
pub fn socketpair() -> Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0i32; 2];
    let ret = unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_STREAM, 0, fds.as_mut_ptr()) };

    if ret < 0 {
        return Err(IpcError::Io(std::io::Error::last_os_error()));
    }

    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn duration_to_poll_ms(dur: Duration) -> libc::c_int {
    if dur.is_zero() {
        0
    } else {
        dur.as_millis()
            .max(1)
            .min(u128::from(libc::c_int::MAX as u32)) as libc::c_int
    }
}

/// Non-blocking `AF_UNIX` `connect` with a strict `timeout` bound using
/// `libc::fcntl(O_NONBLOCK)` + `libc::poll`, restoring blocking mode before
/// returning.
///
/// Prevents callers from blocking indefinitely when a container or local daemon
/// socket has a saturated listen backlog.
pub fn connect_timeout<P: AsRef<Path>>(path: P, timeout: Duration) -> io::Result<UnixStream> {
    let short_path = shorten_unix_socket_path(path.as_ref());
    let bytes = short_path.as_os_str().as_bytes();
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid unix socket path",
        ));
    }

    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "unix socket path exceeds sun_path limit ({} >= {})",
                bytes.len(),
                addr.sun_path.len()
            ),
        ));
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            addr.sun_path.as_mut_ptr().cast::<u8>(),
            bytes.len(),
        );
    }
    let addr_len =
        (std::mem::offset_of!(libc::sockaddr_un, sun_path) + bytes.len() + 1) as libc::socklen_t;

    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let owned_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let fd = owned_fd.as_raw_fd();

    // Ensure FD_CLOEXEC so child processes do not inherit IPC sockets.
    let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if fd_flags >= 0 {
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) };
    }

    let orig_fl = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if orig_fl < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, orig_fl | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }

    let deadline = Instant::now() + timeout;
    loop {
        let rc = unsafe {
            libc::connect(
                fd,
                (&addr as *const libc::sockaddr_un).cast::<libc::sockaddr>(),
                addr_len,
            )
        };
        if rc == 0 {
            break;
        }

        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::EINPROGRESS) | Some(libc::EINTR) => {
                loop {
                    let now = Instant::now();
                    if now >= deadline && !timeout.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("unix socket connect timed out: {}", short_path.display()),
                        ));
                    }
                    let wait_ms = duration_to_poll_ms(deadline.saturating_duration_since(now));
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let prc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                    if prc == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("unix socket connect timed out: {}", short_path.display()),
                        ));
                    }
                    if prc < 0 {
                        let perr = io::Error::last_os_error();
                        if perr.raw_os_error() == Some(libc::EINTR) {
                            continue;
                        }
                        return Err(perr);
                    }

                    let mut so_err: libc::c_int = 0;
                    let mut opt_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                    let grc = unsafe {
                        libc::getsockopt(
                            fd,
                            libc::SOL_SOCKET,
                            libc::SO_ERROR,
                            (&mut so_err as *mut libc::c_int).cast(),
                            &mut opt_len,
                        )
                    };
                    if grc < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if so_err != 0 {
                        return Err(io::Error::from_raw_os_error(so_err));
                    }
                    break;
                }
                break;
            }
            // Linux AF_UNIX returns EAGAIN when the peer's listen backlog is full.
            Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "unix socket listen backlog full beyond {timeout:?}: {}",
                            short_path.display()
                        ),
                    ));
                }
                let sleep_for = deadline
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(1));
                std::thread::sleep(sleep_for);
            }
            _ => return Err(err),
        }
    }

    if unsafe { libc::fcntl(fd, libc::F_SETFL, orig_fl & !libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(UnixStream::from(owned_fd))
}

fn lock_path_for(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn acquire_socket_lock(socket_path: &Path) -> io::Result<Option<SocketLockGuard>> {
    let lock_path = lock_path_for(socket_path);
    for _ in 0..4 {
        let file = match std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&lock_path)
        {
            Ok(f) => f,
            // Fall back to connect-probing if the parent directory is read-only.
            Err(err)
                if err.kind() == io::ErrorKind::PermissionDenied
                    || err.raw_os_error() == Some(libc::EROFS) =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err),
        };

        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "unix socket already bound by a live listener: {}",
                        socket_path.display()
                    ),
                ));
            }
            return Err(err);
        }

        let fd_meta = file.metadata()?;
        match std::fs::metadata(&lock_path) {
            Ok(path_meta)
                if fd_meta.dev() == path_meta.dev() && fd_meta.ino() == path_meta.ino() =>
            {
                return Ok(Some(SocketLockGuard { file, lock_path }));
            }
            Ok(_) | Err(_) => continue,
        }
    }
    Ok(None)
}

/// Bind an exclusive Unix domain socket listener safely and return its sidecar
/// advisory `flock` guard alongside `(UnixListener, PathBuf)`.
pub fn bind_exclusive_locked<P: AsRef<Path>>(
    path: P,
) -> io::Result<(UnixListener, PathBuf, Option<SocketLockGuard>)> {
    let short_path = shorten_unix_socket_path(path.as_ref());

    if let Some(parent) = short_path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
    }

    if let Ok(meta) = std::fs::symlink_metadata(&short_path) {
        if !meta.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "refusing to unlink non-socket file at {}",
                    short_path.display()
                ),
            ));
        }
    }

    // Acquire non-blocking advisory flock first so live ipckit listeners reject
    // concurrent `bind_exclusive` calls without queuing phantom probe sockets.
    let lock_guard = acquire_socket_lock(&short_path)?;

    if let Ok(meta) = std::fs::symlink_metadata(&short_path) {
        if !meta.file_type().is_socket() {
            if let Some(guard) = lock_guard {
                guard.cleanup_and_unlock();
            }
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "refusing to unlink non-socket file at {}",
                    short_path.display()
                ),
            ));
        }

        match connect_timeout(&short_path, Duration::from_millis(50)) {
            Ok(_live_peer) => {
                if let Some(guard) = lock_guard {
                    guard.cleanup_and_unlock();
                }
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "unix socket already bound by a live listener: {}",
                        short_path.display()
                    ),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                if let Some(guard) = lock_guard {
                    guard.cleanup_and_unlock();
                }
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!(
                        "unix socket already bound (accept backlog busy): {}",
                        short_path.display()
                    ),
                ));
            }
            Err(err)
                if err.kind() == io::ErrorKind::ConnectionRefused
                    || err.kind() == io::ErrorKind::NotFound =>
            {
                let _ = std::fs::remove_file(&short_path);
            }
            Err(err) => {
                if let Some(guard) = lock_guard {
                    guard.cleanup_and_unlock();
                }
                return Err(err);
            }
        }
    }

    match UnixListener::bind(&short_path) {
        Ok(listener) => Ok((listener, short_path, lock_guard)),
        Err(err) => {
            if let Some(guard) = lock_guard {
                guard.cleanup_and_unlock();
            }
            Err(err)
        }
    }
}

/// Bind an exclusive Unix domain socket listener safely:
/// - Creates missing parent directories with mode `0700`.
/// - Probes existing socket paths via `connect_timeout(path, 50 ms)`:
///   - Live server (`Ok` or `TimedOut` on full backlog) -> returns
///     `io::ErrorKind::AddrInUse` **without** deleting the live socket file!
///   - Stale socket (`ConnectionRefused` / `NotFound`) -> unlinks the stale
///     socket file and binds cleanly.
pub fn bind_exclusive<P: AsRef<Path>>(path: P) -> io::Result<(UnixListener, PathBuf)> {
    let (listener, short_path, lock_guard) = bind_exclusive_locked(path)?;
    if let Some(guard) = lock_guard {
        guard.cleanup_and_unlock();
    }
    Ok((listener, short_path))
}

/// Accept a single connection from `listener` within `timeout` using `libc::poll`.
pub fn accept_unix_timeout(listener: &UnixListener, timeout: Duration) -> io::Result<UnixStream> {
    let deadline = Instant::now() + timeout;
    let fd = listener.as_raw_fd();
    loop {
        let now = Instant::now();
        if now >= deadline && !timeout.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "unix listener accept timed out",
            ));
        }
        let wait_ms = duration_to_poll_ms(deadline.saturating_duration_since(now));
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
        if rc == 0 {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "unix listener accept timed out",
            ));
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }

        listener.set_nonblocking(true)?;
        let res = listener.accept();
        let _ = listener.set_nonblocking(false);
        match res {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Unix domain socket byte/line stream with bounded write and line-read timeouts.
pub struct UnixFrameStream {
    stream: UnixStream,
    path: String,
    read_buf: Vec<u8>,
}

impl UnixFrameStream {
    /// Wrap an accepted `UnixStream`.
    pub fn from_stream(stream: UnixStream, path: String) -> io::Result<Self> {
        stream.set_nonblocking(false)?;
        Ok(Self {
            stream,
            path,
            read_buf: Vec::with_capacity(512),
        })
    }

    /// Connect to `path` with a strict `timeout` bound.
    pub fn connect_timeout<P: AsRef<Path>>(path: P, timeout: Duration) -> io::Result<Self> {
        let short_path = shorten_unix_socket_path(path.as_ref());
        let stream = connect_timeout(&short_path, timeout)?;
        Ok(Self {
            stream,
            path: short_path.to_string_lossy().into_owned(),
            read_buf: Vec::with_capacity(512),
        })
    }

    /// Connected socket path.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Write all `bytes` within `timeout`.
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
                    "unix socket write timed out",
                ));
            }
            let rem = if timeout.is_zero() {
                Duration::from_millis(1)
            } else {
                deadline
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1))
            };
            self.stream.set_write_timeout(Some(rem))?;
            match self.stream.write(&bytes[offset..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "unix socket write returned 0 bytes",
                    ));
                }
                Ok(n) => offset += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::TimedOut =>
                {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "unix socket write timed out",
                    ));
                }
                Err(err) => return Err(err),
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

    /// Read a `\n`-terminated UTF-8 line within `timeout`, enforcing `max_bytes`.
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
            let rem = deadline
                .saturating_duration_since(now)
                .max(Duration::from_millis(1));
            self.stream.set_read_timeout(Some(rem))?;

            match self.stream.read(&mut chunk) {
                Ok(0) => {
                    if self.read_buf.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "unix socket peer closed connection",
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
                Ok(n) => {
                    self.read_buf.extend_from_slice(&chunk[..n]);
                    if let Some(line) = self.take_buffered_line(max_bytes)? {
                        return Ok(Some(line));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err)
                    if err.kind() == io::ErrorKind::WouldBlock
                        || err.kind() == io::ErrorKind::TimedOut =>
                {
                    return Ok(None);
                }
                Err(err) => return Err(err),
            }
        }
    }
}

/// Signal handling utilities
pub mod signal {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    /// A flag that can be set by a signal handler
    pub struct SignalFlag {
        flag: Arc<AtomicBool>,
    }

    impl SignalFlag {
        /// Create a new signal flag
        pub fn new() -> Self {
            Self {
                flag: Arc::new(AtomicBool::new(false)),
            }
        }

        /// Check if the flag is set
        pub fn is_set(&self) -> bool {
            self.flag.load(Ordering::SeqCst)
        }

        /// Clear the flag
        pub fn clear(&self) {
            self.flag.store(false, Ordering::SeqCst);
        }

        /// Set the flag
        pub fn set(&self) {
            self.flag.store(true, Ordering::SeqCst);
        }

        /// Get a clone of the internal flag for use in signal handlers
        pub fn clone_flag(&self) -> Arc<AtomicBool> {
            self.flag.clone()
        }
    }

    impl Default for SignalFlag {
        fn default() -> Self {
            Self::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn test_unix_socket() {
        let path = format!("/tmp/test_socket_{}", std::process::id());

        let handle = thread::spawn({
            let path = path.clone();
            move || {
                let server = UnixSocketServer::bind(&path).unwrap();
                let mut conn = server.accept().unwrap();
                let mut buf = [0u8; 32];
                let n = conn.read(&mut buf).unwrap();
                assert_eq!(&buf[..n], b"Hello!");
                conn.write_all(b"World!").unwrap();
            }
        });

        thread::sleep(std::time::Duration::from_millis(100));

        let mut client = UnixSocketClient::connect(&path).unwrap();
        client.write_all(b"Hello!").unwrap();
        let mut buf = [0u8; 32];
        let n = client.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"World!");

        handle.join().unwrap();
    }

    #[test]
    fn test_socketpair() {
        let (fd1, fd2) = socketpair().unwrap();

        let handle = thread::spawn(move || {
            use std::os::unix::io::AsRawFd;
            let fd = fd2.as_raw_fd();
            let msg = b"Hello from child!";
            unsafe {
                libc::write(fd, msg.as_ptr() as *const _, msg.len());
            }
        });

        use std::os::unix::io::AsRawFd;
        let fd = fd1.as_raw_fd();
        let mut buf = [0u8; 32];
        let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut _, buf.len()) };
        assert!(n > 0);
        assert_eq!(&buf[..n as usize], b"Hello from child!");

        handle.join().unwrap();
    }
}
