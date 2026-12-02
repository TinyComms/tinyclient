//! Local socket IPC for chatd: one filesystem path on Unix, the matching named pipe on Windows.

use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{GenericFilePath, Listener, ListenerOptions, Stream};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Binds the chat socket at `path` (`chat_sock_path()`).
pub struct ChatListener(Listener);

/// One client connection to chatd.
pub struct ChatStream {
    stream: Stream,
    /// Named pipes have no timeouts of their own: a read waits for data, up to this, by looking.
    #[cfg(windows)]
    read_timeout: std::cell::Cell<Option<Duration>>,
}

impl ChatListener {
    /// Removes a stale socket file, then listens. The directory is made if it is missing.
    pub fn bind(path: &Path) -> io::Result<Self> {
        #[cfg(not(windows))]
        {
            check_sun_path(path)?;
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
        }
        #[cfg(not(windows))]
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
        let owned = socket_path(path);
        let name = owned.to_fs_name::<GenericFilePath>()?;
        let options = ListenerOptions::new().name(name);
        // Only the account that owns the pipe may open it, not every account on this computer.
        #[cfg(windows)]
        let options = {
            use interprocess::os::windows::{local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor};
            options.security_descriptor(SecurityDescriptor::deserialize(widestring::u16cstr!("D:P(A;;GA;;;OW)"))?)
        };
        let listener = options.create_sync()?;
        // Explicit, not whatever the umask leaves: only this user can connect. The folder above
        // is owner-only as well, so the socket is never reachable in the time between the two.
        #[cfg(not(windows))]
        crate::private::tighten_file(path);
        Ok(Self(listener))
    }

    pub fn accept(&self) -> io::Result<ChatStream> {
        Ok(ChatStream::new(self.0.accept()?))
    }
}

impl ChatStream {
    fn new(stream: Stream) -> Self {
        Self {
            stream,
            #[cfg(windows)]
            read_timeout: std::cell::Cell::new(None),
        }
    }

    pub fn connect(path: &Path) -> io::Result<Self> {
        #[cfg(not(windows))]
        check_sun_path(path)?;
        let owned = socket_path(path);
        let name = owned.to_fs_name::<GenericFilePath>()?;
        let stream = Stream::connect(name)?;
        // A pipe's name is anyone's to take while chatd is not running: nothing is written to
        // one another account serves.
        #[cfg(windows)]
        if !served_by_this_user(&stream) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the chat pipe is served by another account"));
        }
        Ok(Self::new(stream))
    }

    /// A read that waits longer fails with `WouldBlock` on Unix and `TimedOut` on Windows.
    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        #[cfg(windows)]
        {
            self.read_timeout.set(timeout);
            Ok(())
        }
        #[cfg(not(windows))]
        self.stream.set_recv_timeout(timeout)
    }

    /// Windows does without: a frame is small, and chatd reads each one whole as it comes.
    pub fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        #[cfg(windows)]
        {
            let _ = timeout;
            Ok(())
        }
        #[cfg(not(windows))]
        self.stream.set_send_timeout(timeout)
    }

    /// Waits until the pipe holds something to read, it broke, or `timeout` passed. Looking
    /// costs a system call; the pause between looks grows to 10 ms.
    #[cfg(windows)]
    fn wait_for_data(&self, timeout: Duration) -> io::Result<()> {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        use windows_sys::Win32::System::Pipes::PeekNamedPipe;
        let Stream::NamedPipe(pipe) = &self.stream;
        let handle = pipe.as_handle().as_raw_handle();
        let deadline = std::time::Instant::now() + timeout;
        let mut pause = Duration::from_millis(1);
        loop {
            let mut available = 0u32;
            // SAFETY: `handle` is this stream's open pipe; only the count of waiting bytes is asked.
            let looked = unsafe { PeekNamedPipe(handle, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut available, std::ptr::null_mut()) };
            // A pipe that broke is the read's to report.
            if looked == 0 || available > 0 {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "chatd did not answer in time"));
            }
            std::thread::sleep(pause.min(left));
            pause = (pause * 2).min(Duration::from_millis(10));
        }
    }
}

impl io::Read for ChatStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        #[cfg(windows)]
        if let Some(timeout) = self.read_timeout.get() {
            self.wait_for_data(timeout)?;
        }
        self.stream.read(buf)
    }
}

impl io::Write for ChatStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// The user a process runs as: its token's user data, in aligned storage the SID points into.
#[cfg(windows)]
fn token_user(process: windows_sys::Win32::Foundation::HANDLE) -> Option<Vec<usize>> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY};
    use windows_sys::Win32::System::Threading::OpenProcessToken;
    let mut token = std::ptr::null_mut();
    // SAFETY: `process` is an open process handle and `token` receives a handle closed below.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let mut len = 0;
    // SAFETY: the first call only asks for the size; the second writes at most `len` bytes
    // into storage that large.
    let data = unsafe {
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
        let mut data = vec![0usize; (len as usize).div_ceil(std::mem::size_of::<usize>())];
        let ok = len > 0 && GetTokenInformation(token, TokenUser, data.as_mut_ptr().cast(), len, &mut len) != 0;
        CloseHandle(token);
        ok.then_some(data)
    };
    data
}

/// True when the process serving this pipe runs as the same user as this one, by the server
/// process id the system reports for the handle.
#[cfg(windows)]
fn served_by_this_user(stream: &Stream) -> bool {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::Security::{EqualSid, TOKEN_USER};
    use windows_sys::Win32::System::Pipes::GetNamedPipeServerProcessId;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    let Stream::NamedPipe(pipe) = stream;
    let mut pid = 0;
    // SAFETY: the handle is this stream's open pipe; the process handle is closed before
    // returning; each buffer holds a TOKEN_USER whose SID points inside it and outlives the
    // comparison.
    unsafe {
        if GetNamedPipeServerProcessId(pipe.as_handle().as_raw_handle(), &mut pid) == 0 {
            return false;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let same = match (token_user(GetCurrentProcess()), token_user(process)) {
            (Some(ours), Some(theirs)) => EqualSid((*ours.as_ptr().cast::<TOKEN_USER>()).User.Sid, (*theirs.as_ptr().cast::<TOKEN_USER>()).User.Sid) != 0,
            _ => false,
        };
        CloseHandle(process);
        same
    }
}

/// A Unix socket path longer than `sun_path` cannot be bound or connected. Said here, by name,
/// instead of as the system's generic failure.
#[cfg(not(windows))]
fn check_sun_path(path: &Path) -> io::Result<()> {
    let len = path.as_os_str().len();
    if len < crate::SUN_PATH_MAX {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("socket path is {len} bytes; this system allows {} ({})", crate::SUN_PATH_MAX - 1, path.display()),
    ))
}

/// Unix keeps the filesystem socket path. Windows named pipes are `\\.\pipe\...`, so the logical
/// `chat.sock` path is hashed into a pipe name. The `PathBuf` has to outlive the `Name` borrow.
fn socket_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        path.as_os_str().hash(&mut hasher);
        PathBuf::from(format!(r"\\.\pipe\tinyclient-{:016x}", hasher.finish()))
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn the_chat_socket_is_for_its_owner_alone_and_still_answers() {
        let dir = std::env::temp_dir().join(format!("protocol-ipc-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        crate::private::dir(&dir).unwrap();
        let path = dir.join(crate::CHAT_SOCK_NAME);
        let listener = ChatListener::bind(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let client = std::thread::spawn({
            let path = path.clone();
            move || ChatStream::connect(&path).map(drop)
        });
        assert!(listener.accept().is_ok());
        assert!(client.join().unwrap().is_ok());
        // A stale socket from a chatd that died is replaced, and the new one is owner-only too. A
        // chatd that dies runs no destructor, so the listener is forgotten, not dropped: dropping
        // it lets interprocess unlink the socket file (it reclaims the name), and there would be
        // no stale file left to replace.
        std::mem::forget(listener);
        assert!(path.exists(), "the stale socket is still there");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
        let _again = ChatListener::bind(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn the_chat_pipe_is_for_its_owner_alone_and_still_answers() {
        let path = std::env::temp_dir().join(format!("protocol-ipc-{}", std::process::id())).join(crate::CHAT_SOCK_NAME);
        let listener = ChatListener::bind(&path).unwrap();
        let client = std::thread::spawn(move || ChatStream::connect(&path).map(drop));
        assert!(listener.accept().is_ok());
        // This process serves the pipe, so the check for who serves it passes.
        assert!(client.join().unwrap().is_ok());
    }
}
