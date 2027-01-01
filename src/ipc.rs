//! Cross-platform local IPC between the daemon and CLI/launcher processes.
//!
//! - Unix: Unix domain sockets with peer UID verification.
//! - Windows: Overlapped Named Pipes with an explicit protected DACL granting
//!   access only to the current `TokenUser` SID, and `FILE_FLAG_FIRST_PIPE_INSTANCE`
//!   to prevent squatting.

use crate::paths::Paths;

#[cfg(unix)]
mod imp {
    use std::fs;
    use std::io::{self, Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::time::Duration;

    use anyhow::{Context, Result};

    use super::Paths;

    pub struct Listener(UnixListener);

    pub struct Stream(UnixStream);

    impl Listener {
        pub fn bind(paths: &Paths) -> Result<Self> {
            let sock = paths.socket();
            let _ = fs::remove_file(&sock);
            let listener =
                UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
            Ok(Self(listener))
        }

        pub fn accept(&self) -> io::Result<Stream> {
            let (s, _) = self.0.accept()?;
            Ok(Stream(s))
        }

        pub fn from_unix_listener(listener: UnixListener) -> Self {
            Self(listener)
        }

        pub fn into_unix_listener(self) -> UnixListener {
            self.0
        }
    }

    impl AsRawFd for Listener {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl FromRawFd for Listener {
        unsafe fn from_raw_fd(fd: RawFd) -> Self {
            Self(unsafe { UnixListener::from_raw_fd(fd) })
        }
    }

    impl Stream {
        pub fn try_clone(&self) -> io::Result<Self> {
            self.0.try_clone().map(Self)
        }

        pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
            self.0.set_read_timeout(dur)
        }

        pub fn same_user(&self) -> bool {
            same_user_unix(&self.0)
        }

        pub fn from_unix_stream(stream: UnixStream) -> Self {
            Self(stream)
        }

        pub fn into_unix_stream(self) -> UnixStream {
            self.0
        }
    }

    impl Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.0.flush()
        }
    }

    impl AsRawFd for Stream {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_raw_fd()
        }
    }

    impl FromRawFd for Stream {
        unsafe fn from_raw_fd(fd: RawFd) -> Self {
            Self(unsafe { UnixStream::from_raw_fd(fd) })
        }
    }

    pub fn bind(paths: &Paths) -> Result<Listener> {
        Listener::bind(paths)
    }

    /// Connect to the daemon, accepting only a peer running as this user.
    pub fn connect(paths: &Paths) -> Option<Stream> {
        let s = UnixStream::connect(paths.socket()).ok()?;
        same_user_unix(&s).then_some(Stream(s))
    }

    #[cfg(target_os = "macos")]
    pub fn same_user_unix(s: &UnixStream) -> bool {
        let (mut uid, mut gid) = (0, 0);
        // getpeereid writes the peer IDs for a connected Unix domain socket.
        let rc = unsafe { libc::getpeereid(s.as_raw_fd(), &mut uid, &mut gid) };
        rc == 0 && uid == rustix::process::getuid().as_raw()
    }

    #[cfg(target_os = "linux")]
    pub fn same_user_unix(s: &UnixStream) -> bool {
        rustix::net::sockopt::socket_peercred(s).is_ok_and(|c| c.uid == rustix::process::getuid())
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::OsStr;
    use std::fs;
    use std::io::{self, Read, Write};
    use std::ptr;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use anyhow::{Context, Result};
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_OPERATION_ABORTED,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ,
        GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, READ_CONTROL, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
        WriteFile,
    };
    use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT, WaitNamedPipeW,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, INFINITE, WaitForSingleObject,
    };

    use crate::win_sec::{OwnedSecurityAttributes, to_wide_null};

    use super::Paths;

    const PIPE_BUF_SIZE: u32 = 65536;
    const CONNECT_BUSY_TIMEOUT: Duration = Duration::from_millis(250);
    const PIPE_PREFIX: &str = r"\\.\pipe\agy-accounts-";
    static PIPE_SEQ: AtomicU64 = AtomicU64::new(0);

    struct OwnedHandle(HANDLE);

    // Win32 overlapped pipe handles can be shared across threads when each I/O
    // call uses its own stack OVERLAPPED and event handle.
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct EventHandle(HANDLE);

    impl EventHandle {
        fn create_manual_reset() -> io::Result<Self> {
            let h = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(h))
        }
    }

    impl Drop for EventHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn create_pipe_instance(wide_name: &[u16], first: bool) -> Result<OwnedHandle> {
        let sa = OwnedSecurityAttributes::current_user_pipe(GENERIC_READ | GENERIC_WRITE)?;
        let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
        if first {
            open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT;
        let h = unsafe {
            CreateNamedPipeW(
                wide_name.as_ptr(),
                open_mode,
                pipe_mode,
                PIPE_UNLIMITED_INSTANCES,
                PIPE_BUF_SIZE,
                PIPE_BUF_SIZE,
                0,
                sa.as_ptr(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error()).context("CreateNamedPipeW");
        }
        Ok(OwnedHandle(h))
    }

    pub struct Listener {
        pipe_name: String,
        wide_name: Vec<u16>,
        next_pipe: Mutex<Option<OwnedHandle>>,
    }

    impl Listener {
        fn bind_exact(pipe_name: String) -> Result<Self> {
            let wide_name = to_wide_null(OsStr::new(&pipe_name));
            let first = create_pipe_instance(&wide_name, true)
                .with_context(|| format!("bind pipe {pipe_name}"))?;
            Ok(Self {
                pipe_name,
                wide_name,
                next_pipe: Mutex::new(Some(first)),
            })
        }

        /// Bind a fresh per-start unique Named Pipe and publish its name inside
        /// the protected `paths.runtime` directory, preventing a local user
        /// from squatting a predictable pipe name to block daemon startup.
        pub fn bind(paths: &Paths) -> Result<Self> {
            fs::create_dir_all(&paths.runtime)
                .with_context(|| format!("create runtime dir {}", paths.runtime.display()))?;
            let pipe_file = paths.pipe_file();
            crate::paths::check_file(&pipe_file)?;

            let base = paths.pipe_name()?;
            let mut last_err = None;
            for _ in 0..8 {
                let seq = PIPE_SEQ.fetch_add(1, Ordering::Relaxed);
                let nanos = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos());
                let name = format!("{base}-{}-{nanos:x}-{seq:x}", std::process::id());
                match Self::bind_exact(name) {
                    Ok(listener) => {
                        crate::atomic::write_atomic(&pipe_file, listener.pipe_name.as_bytes())
                            .with_context(|| format!("publish pipe name {}", pipe_file.display()))?;
                        return Ok(listener);
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            Err(last_err.unwrap())
        }

        pub fn pipe_name(&self) -> &str {
            &self.pipe_name
        }

        pub fn accept(&self) -> io::Result<Stream> {
            let pipe = {
                let mut slot = self.next_pipe.lock().unwrap();
                match slot.take() {
                    Some(h) => h,
                    None => create_pipe_instance(&self.wide_name, false)
                        .map_err(|e| io::Error::other(format!("{e:#}")))?,
                }
            };

            let event = EventHandle::create_manual_reset()?;
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = event.0;

            let ok = unsafe { ConnectNamedPipe(pipe.0, &mut ov) };
            if ok == 0 {
                let err = unsafe { GetLastError() };
                match err {
                    ERROR_PIPE_CONNECTED => {}
                    ERROR_IO_PENDING => {
                        let mut transferred: u32 = 0;
                        let res = unsafe { GetOverlappedResult(pipe.0, &ov, &mut transferred, 1) };
                        if res == 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    _ => return Err(io::Error::from_raw_os_error(err as i32)),
                }
            }

            // Immediately create the next listening instance so concurrent
            // clients never observe ERROR_FILE_NOT_FOUND between accepts.
            if let Ok(replacement) = create_pipe_instance(&self.wide_name, false) {
                *self.next_pipe.lock().unwrap() = Some(replacement);
            }

            Ok(Stream {
                handle: Arc::new(pipe),
                read_timeout: Mutex::new(None),
                #[cfg(test)]
                on_read_pending: Arc::new(Mutex::new(None)),
            })
        }

        #[cfg(test)]
        pub(crate) fn current_raw_handle(&self) -> HANDLE {
            self.next_pipe
                .lock()
                .unwrap()
                .as_ref()
                .map_or(INVALID_HANDLE_VALUE, |h| h.0)
        }
    }

    pub struct Stream {
        handle: Arc<OwnedHandle>,
        read_timeout: Mutex<Option<Duration>>,
        #[cfg(test)]
        on_read_pending: Arc<Mutex<Option<std::sync::mpsc::Sender<()>>>>,
    }

    impl Stream {
        pub fn try_clone(&self) -> io::Result<Self> {
            let timeout = *self.read_timeout.lock().unwrap();
            Ok(Self {
                handle: Arc::clone(&self.handle),
                read_timeout: Mutex::new(timeout),
                #[cfg(test)]
                on_read_pending: Arc::clone(&self.on_read_pending),
            })
        }

        #[cfg(test)]
        pub(crate) fn set_on_read_pending(&self, tx: std::sync::mpsc::Sender<()>) {
            *self.on_read_pending.lock().unwrap() = Some(tx);
        }

        pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
            *self.read_timeout.lock().unwrap() = dur;
            Ok(())
        }

        /// Verify the opened pipe instance is owned by the current `TokenUser` SID.
        pub fn same_user(&self) -> bool {
            let Ok(owner) = (unsafe { crate::win_sec::kernel_object_owner_sid(self.handle.0) })
            else {
                return false;
            };
            let Ok(me) = crate::win_sec::current_user_sid_bytes() else {
                return false;
            };
            crate::win_sec::equal_sid(&owner, &me)
        }
    }

    impl Read for Stream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let event = EventHandle::create_manual_reset()?;
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = event.0;

            let len = buf.len().min(u32::MAX as usize) as u32;
            let mut read_bytes: u32 = 0;
            let ok = unsafe {
                ReadFile(
                    self.handle.0,
                    buf.as_mut_ptr(),
                    len,
                    &mut read_bytes,
                    &mut ov,
                )
            };
            if ok != 0 {
                return Ok(read_bytes as usize);
            }

            let err = unsafe { GetLastError() };
            match err {
                ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => return Ok(0),
                ERROR_IO_PENDING => {
                    #[cfg(test)]
                    if let Some(tx) = self.on_read_pending.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                }
                _ => return Err(io::Error::from_raw_os_error(err as i32)),
            }

            let timeout_ms = match *self.read_timeout.lock().unwrap() {
                Some(d) => d.as_millis().min(u32::MAX as u128 - 1) as u32,
                None => INFINITE,
            };
            let wait = unsafe { WaitForSingleObject(event.0, timeout_ms) };
            if wait == WAIT_TIMEOUT {
                // Cancel this specific overlapped read and wait for completion
                // before `ov` and `buf` go out of scope.
                unsafe {
                    CancelIoEx(self.handle.0, &ov);
                }
                let mut transferred: u32 = 0;
                let res = unsafe { GetOverlappedResult(self.handle.0, &ov, &mut transferred, 1) };
                if res != 0 {
                    return Ok(transferred as usize);
                }
                let cancel_err = unsafe { GetLastError() };
                return match cancel_err {
                    ERROR_OPERATION_ABORTED => Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "pipe read timed out",
                    )),
                    ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => Ok(0),
                    _ => Err(io::Error::from_raw_os_error(cancel_err as i32)),
                };
            }
            if wait != WAIT_OBJECT_0 {
                return Err(io::Error::last_os_error());
            }

            let mut transferred: u32 = 0;
            let res = unsafe { GetOverlappedResult(self.handle.0, &ov, &mut transferred, 0) };
            if res != 0 {
                return Ok(transferred as usize);
            }
            let res_err = unsafe { GetLastError() };
            match res_err {
                ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED => Ok(0),
                _ => Err(io::Error::from_raw_os_error(res_err as i32)),
            }
        }
    }

    impl Write for Stream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let event = EventHandle::create_manual_reset()?;
            let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
            ov.hEvent = event.0;

            let len = buf.len().min(u32::MAX as usize) as u32;
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    self.handle.0,
                    buf.as_ptr(),
                    len,
                    &mut written,
                    &mut ov,
                )
            };
            if ok != 0 {
                return Ok(written as usize);
            }

            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err as i32));
            }
            let mut transferred: u32 = 0;
            let res = unsafe { GetOverlappedResult(self.handle.0, &ov, &mut transferred, 1) };
            if res == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(transferred as usize)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn bind(paths: &Paths) -> Result<Listener> {
        Listener::bind(paths)
    }

    pub fn connect(paths: &Paths) -> Option<Stream> {
        let pipe_file = paths.pipe_file();
        if !crate::paths::check_file(&pipe_file).ok()? {
            return None;
        }
        let pipe_name = fs::read_to_string(&pipe_file).ok()?;
        let pipe_name = pipe_name.trim();
        if !pipe_name.starts_with(PIPE_PREFIX) {
            return None;
        }
        connect_exact(pipe_name)
    }

    fn connect_exact(pipe_name: &str) -> Option<Stream> {
        let wide = to_wide_null(OsStr::new(pipe_name));
        let deadline = Instant::now() + CONNECT_BUSY_TIMEOUT;
        loop {
            let h = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE | READ_CONTROL,
                    0,
                    ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    ptr::null_mut(),
                )
            };
            if h != INVALID_HANDLE_VALUE {
                let stream = Stream {
                    handle: Arc::new(OwnedHandle(h)),
                    read_timeout: Mutex::new(None),
                    #[cfg(test)]
                    on_read_pending: Arc::new(Mutex::new(None)),
                };
                if !stream.same_user() {
                    return None;
                }
                return Some(stream);
            }
            let err = unsafe { GetLastError() };
            if err == ERROR_PIPE_BUSY && Instant::now() < deadline {
                let remaining = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis()
                    .clamp(1, 50) as u32;
                unsafe {
                    WaitNamedPipeW(wide.as_ptr(), remaining);
                }
                continue;
            }
            return None;
        }
    }

    #[cfg(test)]
    pub(crate) fn bind_exact_for_test(pipe_name: String) -> Result<Listener> {
        Listener::bind_exact(pipe_name)
    }
}

pub use imp::{Listener, Stream, bind, connect};
#[cfg(unix)]
pub use imp::same_user_unix;

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::path::PathBuf;
    use std::ptr;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        EXPLICIT_ACCESS_W, GetExplicitEntriesFromAclW, GetSecurityInfo, SE_KERNEL_OBJECT,
        TRUSTEE_IS_SID,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetLengthSid, PSECURITY_DESCRIPTOR, PSID,
    };

    struct TempPaths(Paths);

    impl Drop for TempPaths {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0.home);
        }
    }

    fn test_paths(tag: &str) -> TempPaths {
        let base = std::env::temp_dir().join(format!("agy-ipc-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        TempPaths(Paths::from_home(base).unwrap())
    }

    #[test]
    fn named_pipe_duplex_try_clone_and_timeout() {
        let tp = test_paths("duplex");
        let paths = &tp.0;
        let listener = Arc::new(bind(paths).unwrap());

        // Binding the exact same pipe name again must fail (FILE_FLAG_FIRST_PIPE_INSTANCE).
        assert!(imp::bind_exact_for_test(listener.pipe_name().to_string()).is_err());

        let srv_listener = Arc::clone(&listener);
        let server = thread::spawn(move || {
            let mut s = srv_listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "ping\n");
            s.write_all(b"pong\n").unwrap();
            // Keep connection open briefly while client tests read timeout.
            thread::sleep(Duration::from_millis(250));
            s.write_all(b"late\n").unwrap();
        });

        let client = connect(paths).expect("connect to named pipe");
        let mut writer = client.try_clone().unwrap();
        let mut reader = BufReader::new(client);

        writer.write_all(b"ping\n").unwrap();
        let mut reply = String::new();
        reader.read_line(&mut reply).unwrap();
        assert_eq!(reply, "pong\n");

        // Verify read timeout returns TimedOut without deadlocking writer.
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(60)))
            .unwrap();
        let mut buf = [0u8; 16];
        let err = reader.read(&mut buf).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);

        // Clear timeout and receive the late message.
        reader.get_ref().set_read_timeout(None).unwrap();
        reply.clear();
        reader.read_line(&mut reply).unwrap();
        assert_eq!(reply, "late\n");

        server.join().unwrap();
    }

    #[test]
    fn named_pipe_overlapped_concurrent_read_and_write_on_clones() {
        use std::sync::mpsc;

        let tp = test_paths("overlapped");
        let paths = &tp.0;
        let listener = Arc::new(bind(paths).unwrap());

        let srv_listener = Arc::clone(&listener);
        let server = thread::spawn(move || {
            let mut s = srv_listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "ping\n");
            s.write_all(b"pong\n").unwrap();
        });

        let client = connect(paths).expect("connect to named pipe");
        assert!(client.same_user());
        let mut writer = client.try_clone().unwrap();
        let mut reader = BufReader::new(client);
        reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();

        let (pending_tx, pending_rx) = mpsc::channel();
        reader.get_ref().set_on_read_pending(pending_tx);
        let (reply_tx, reply_rx) = mpsc::channel();
        let reader_thread = thread::spawn(move || {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            reply_tx.send(line).unwrap();
        });

        // Wait until production Read::read deterministically enters ERROR_IO_PENDING.
        pending_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("ReadFile must enter ERROR_IO_PENDING before writer sends");
        // A synchronous pipe handle would deadlock here while ReadFile is pending.
        writer.write_all(b"ping\n").unwrap();

        let reply = reply_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("concurrent read on cloned stream should complete");
        assert_eq!(reply, "pong\n");

        reader_thread.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn connect_rejects_pipe_not_owned_by_current_user() {
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Security::{
            InitializeSecurityDescriptor, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl, SetSecurityDescriptorOwner,
            WinBuiltinAdministratorsSid,
        };
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
        };
        use windows_sys::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
        };
        use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;

        let tp = test_paths("foreign-owner");
        let paths = &tp.0;
        let pipe_name = paths.pipe_name().unwrap();
        let wide = crate::win_sec::to_wide_null(std::ffi::OsStr::new(&pipe_name));

        // Build a pipe whose owner is BUILTIN\Administrators (distinct from TokenUser).
        let admins_sid = crate::win_sec::well_known_sid_bytes(WinBuiltinAdministratorsSid).unwrap();
        let mut aligned_admins = vec![0u32; admins_sid.len().div_ceil(4)];
        unsafe {
            ptr::copy_nonoverlapping(
                admins_sid.as_ptr(),
                aligned_admins.as_mut_ptr().cast::<u8>(),
                admins_sid.len(),
            );
        }
        let mut sd: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
        let sd_ptr: PSECURITY_DESCRIPTOR = (&mut sd as *mut SECURITY_DESCRIPTOR).cast();
        assert_ne!(
            unsafe { InitializeSecurityDescriptor(sd_ptr, SECURITY_DESCRIPTOR_REVISION) },
            0
        );
        assert_ne!(
            unsafe { SetSecurityDescriptorOwner(sd_ptr, aligned_admins.as_mut_ptr() as PSID, 0) },
            0
        );
        // NULL DACL grants everyone access so CreateFileW succeeds and owner check is exercised.
        assert_ne!(
            unsafe { SetSecurityDescriptorDacl(sd_ptr, 1, ptr::null(), 0) },
            0
        );
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd_ptr,
            bInheritHandle: 0,
        };
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                &sa,
            )
        };
        assert_ne!(handle, INVALID_HANDLE_VALUE);

        // Publish the foreign pipe name in daemon.pipe and verify connect rejects it.
        std::fs::create_dir_all(&paths.runtime).unwrap();
        std::fs::write(paths.pipe_file(), pipe_name.as_bytes()).unwrap();
        let rejected = connect(paths).is_none();

        // Meanwhile, our own bind(paths) chooses a fresh unique pipe name and
        // succeeds even while the predictable base name is squatted.
        let our_listener = bind(paths).expect("bind must bypass squatted base pipe name");
        assert_ne!(our_listener.pipe_name(), pipe_name);
        let srv = thread::spawn(move || {
            let _ = our_listener.accept();
        });
        assert!(connect(paths).is_some());
        srv.join().unwrap();

        unsafe {
            CloseHandle(handle);
        }
        assert!(rejected, "connect must reject a pipe owned by another SID");
    }

    #[test]
    fn named_pipe_dacl_grants_only_current_user_sid() {
        let tp = test_paths("dacl");
        let paths = &tp.0;
        let listener = bind(paths).unwrap();
        let handle = listener.current_raw_handle();

        let mut dacl: *mut ACL = ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut sd,
            )
        };
        assert_eq!(rc, 0, "GetSecurityInfo failed: {rc}");
        assert!(!dacl.is_null());

        let mut count: u32 = 0;
        let mut entries: *mut EXPLICIT_ACCESS_W = ptr::null_mut();
        let rc = unsafe { GetExplicitEntriesFromAclW(dacl, &mut count, &mut entries) };
        assert_eq!(rc, 0, "GetExplicitEntriesFromAclW failed: {rc}");
        assert_eq!(count, 1, "expected exactly one ACE in pipe DACL");

        let user_sid = crate::win_sec::current_user_sid_bytes().unwrap();
        unsafe {
            let ea = &*entries;
            assert_eq!(ea.Trustee.TrusteeForm, TRUSTEE_IS_SID);
            let ace_sid_ptr = ea.Trustee.ptstrName as PSID;
            let ace_len = GetLengthSid(ace_sid_ptr) as usize;
            let ace_sid = std::slice::from_raw_parts(ace_sid_ptr.cast::<u8>(), ace_len);
            assert!(crate::win_sec::equal_sid(ace_sid, &user_sid));
            LocalFree(entries.cast());
            LocalFree(sd);
        }
    }

    #[test]
    fn connect_returns_none_when_no_listener() {
        let paths = Paths {
            real_gemini: PathBuf::from(r"C:\nonexistent-agy\.gemini"),
            real: PathBuf::from(r"C:\nonexistent-agy\.gemini\antigravity-cli"),
            root: PathBuf::from(format!(r"C:\nonexistent-agy-{}\.agy-accounts", std::process::id())),
            runtime: PathBuf::from(r"C:\nonexistent-agy\.agy-accounts\run"),
            home: PathBuf::from(r"C:\nonexistent-agy"),
        };
        assert!(connect(&paths).is_none());
    }
}
