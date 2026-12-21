//! Opening the shared system index, and noticing when root has replaced it.
//!
//! The index may only be read with the group that the binary is installed setgid to. This process gives
//! up that group for good right after opening the index, so it could not open a newer one later. Programs
//! that keep running therefore start a small helper process first. It keeps the group, but the only thing
//! it ever does is to open this one file and hand it over through a private socket. Nothing is gained by
//! taking over that socket: it only gives what this process has already read.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

use crate::index::format::{IndexError, IndexFile};
use crate::security::{SYSTEM_DB_PATH, drop_privileges_permanently, has_elevated_egid};

const SYSTEM_DB_PATH_C: &std::ffi::CStr = c"/var/cache/flocate/index.floc";
const OPEN_FLAGS: libc::c_int = libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// Identifies a version of an index file: inode, time of change and size.
pub type Fingerprint = (u64, i64, i64, u64);

pub fn fingerprint(meta: &std::fs::Metadata) -> Fingerprint {
    (meta.ino(), meta.mtime(), meta.mtime_nsec(), meta.len())
}

/// Finds newer versions of the system index.
pub struct SystemIndexWatcher {
    /// `None` if this process may open the index itself, or never could.
    helper: Option<OwnedFd>,
    seen: Option<Fingerprint>,
}

impl SystemIndexWatcher {
    /// The system index, if it was replaced since the last call. An unreadable or removed one is ignored.
    pub fn newer(&mut self) -> Option<IndexFile> {
        let file = match &self.helper {
            None => open_file().ok()?,
            Some(socket) => match request_file(socket.as_raw_fd()) {
                Ok(file) => file?,
                Err(_) => {
                    self.helper = None; // it is gone: keep what we have
                    return None;
                }
            },
        };
        let found = fingerprint(&file.metadata().ok()?);
        if self.seen.replace(found) == Some(found) {
            return None;
        }
        IndexFile::from_file(file).ok()
    }
}

/// Open ONLY the hardcoded system index, then permanently drop elevated privileges BEFORE returning or
/// validating it. With `watch`, also return a way to get newer versions. Must be called before any thread
/// is started.
pub fn open_system_index_and_drop(
    watch: bool,
) -> (Result<IndexFile, IndexError>, Option<SystemIndexWatcher>) {
    struct DropGuard;
    impl Drop for DropGuard {
        fn drop(&mut self) {
            if let Err(msg) = drop_privileges_permanently() {
                eprintln!("flocate: fatal security error: {msg}");
                std::process::abort();
            }
        }
    }

    let (opened, helper) = {
        let _guard = DropGuard;
        let helper = if watch && has_elevated_egid() {
            start_helper().ok()
        } else {
            None
        };
        (open_file(), helper)
    };
    // Privileges are now permanently dropped.

    let seen = opened
        .as_ref()
        .ok()
        .and_then(|f| f.metadata().ok())
        .map(|m| fingerprint(&m));
    let index = match opened {
        Ok(file) => IndexFile::from_file(file),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Err(IndexError::NotFound(SYSTEM_DB_PATH.to_string()))
        }
        Err(e) => Err(IndexError::Io(e)),
    };
    (index, watch.then_some(SystemIndexWatcher { helper, seen }))
}

fn open_file() -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_FLAGS)
        .open(SYSTEM_DB_PATH)
}

/// Start the process that keeps the group, and return the socket to it. It ends with this process.
fn start_helper() -> io::Result<OwnedFd> {
    let mut fds: [RawFd; 2] = [-1; 2];
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    // SAFETY: `fds` has room for two descriptors, which are owned from here on.
    let (ours, theirs) = unsafe {
        if libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) != 0 {
            return Err(io::Error::last_os_error());
        }
        (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
    };
    // SAFETY: there is only one thread, and the child only makes system calls until it exits.
    match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error()),
        0 => unsafe {
            // Otherwise the end of this process would not be noticed.
            libc::close(ours.as_raw_fd());
            // Not stopped by Ctrl+C in an editor, and does not keep the terminal or a pipe open.
            libc::setsid();
            let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC);
            for fd in 0..3 {
                if null < 0 || libc::dup2(null, fd) < 0 {
                    libc::close(fd);
                }
            }
            serve(theirs.as_raw_fd(), SYSTEM_DB_PATH_C)
        },
        _ => {}
    }
    let timeout = libc::timeval {
        tv_sec: 2,
        tv_usec: 0,
    };
    // SAFETY: the option value is a `timeval` of the given size.
    unsafe {
        libc::setsockopt(
            ours.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const timeout).cast(),
            size_of::<libc::timeval>() as libc::socklen_t,
        );
    }
    Ok(ours)
}

/// Room for one descriptor, aligned like `cmsghdr`.
#[repr(align(8))]
struct ControlBuffer([u8; 64]);

const FD_LEN: libc::c_uint = size_of::<RawFd>() as libc::c_uint;

/// Build the message that carries one byte and possibly a descriptor, and pass it to `call`.
unsafe fn with_message<T>(
    byte: &mut u8,
    control: &mut ControlBuffer,
    call: impl FnOnce(&mut libc::msghdr) -> T,
) -> T {
    let mut iov = libc::iovec {
        iov_base: (&raw mut *byte).cast(),
        iov_len: 1,
    };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.0.as_mut_ptr().cast();
    msg.msg_controllen = unsafe { libc::CMSG_SPACE(FD_LEN) } as _;
    call(&mut msg)
}

/// The helper: answer every byte with the opened `path`, or with a byte alone if it cannot be opened.
unsafe fn serve(socket: RawFd, path: &std::ffi::CStr) -> ! {
    unsafe {
        loop {
            let mut byte = 0u8;
            let got = libc::recv(socket, (&raw mut byte).cast(), 1, 0);
            if got < 0 && *libc::__errno_location() == libc::EINTR {
                continue;
            }
            if got != 1 {
                libc::_exit(0);
            }
            let file = libc::open(path.as_ptr(), libc::O_RDONLY | OPEN_FLAGS);
            let mut control = ControlBuffer([0; 64]);
            with_message(&mut byte, &mut control, |msg| {
                if file < 0 {
                    msg.msg_control = std::ptr::null_mut();
                    msg.msg_controllen = 0;
                } else {
                    let header = libc::CMSG_FIRSTHDR(msg);
                    (*header).cmsg_level = libc::SOL_SOCKET;
                    (*header).cmsg_type = libc::SCM_RIGHTS;
                    (*header).cmsg_len = libc::CMSG_LEN(FD_LEN) as _;
                    libc::CMSG_DATA(header)
                        .cast::<RawFd>()
                        .write_unaligned(file);
                }
                libc::sendmsg(socket, msg, libc::MSG_NOSIGNAL);
            });
            if file >= 0 {
                libc::close(file);
            }
        }
    }
}

/// Ask the helper for the index. `Ok(None)` if there is none, and an error if the helper does not answer.
fn request_file(socket: RawFd) -> io::Result<Option<File>> {
    let mut byte = 1u8;
    let mut control = ControlBuffer([0; 64]);
    // SAFETY: the buffers outlive the calls, and a received descriptor is owned by nobody else.
    unsafe {
        if libc::send(socket, (&raw const byte).cast(), 1, libc::MSG_NOSIGNAL) != 1 {
            return Err(io::Error::last_os_error());
        }
        with_message(&mut byte, &mut control, |msg| {
            loop {
                match libc::recvmsg(socket, msg, libc::MSG_CMSG_CLOEXEC) {
                    1 => break,
                    0 => return Err(io::ErrorKind::UnexpectedEof.into()),
                    _ => {
                        let e = io::Error::last_os_error();
                        if e.kind() != io::ErrorKind::Interrupted {
                            return Err(e);
                        }
                    }
                }
            }
            let header = libc::CMSG_FIRSTHDR(msg);
            if header.is_null()
                || (*header).cmsg_level != libc::SOL_SOCKET
                || (*header).cmsg_type != libc::SCM_RIGHTS
            {
                return Ok(None);
            }
            Ok(Some(File::from_raw_fd(
                libc::CMSG_DATA(header).cast::<RawFd>().read_unaligned(),
            )))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn both_paths_are_the_same() {
        assert_eq!(SYSTEM_DB_PATH_C.to_str().unwrap(), SYSTEM_DB_PATH);
    }

    #[test]
    fn files_are_handed_over_and_replaced_ones_are_found() {
        let dir = std::env::temp_dir().join(format!("flocate-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("index");
        let mut fds: [RawFd; 2] = [-1; 2];
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        unsafe {
            let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
            assert_eq!(
                libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()),
                0
            );
            let child = libc::fork();
            assert!(child >= 0);
            if child == 0 {
                libc::close(fds[0]);
                serve(fds[1], &c_path);
            }
            libc::close(fds[1]);

            let read = || {
                request_file(fds[0]).unwrap().map(|mut f| {
                    let mut text = String::new();
                    f.read_to_string(&mut text).unwrap();
                    text
                })
            };
            assert_eq!(read(), None);
            for text in ["first", "second"] {
                std::fs::write(dir.join("new"), text).unwrap();
                std::fs::rename(dir.join("new"), &path).unwrap();
                assert_eq!(read().as_deref(), Some(text));
            }

            // It ends when the socket is closed.
            libc::close(fds[0]);
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &mut status, 0), child);
            assert!(libc::WIFEXITED(status));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
