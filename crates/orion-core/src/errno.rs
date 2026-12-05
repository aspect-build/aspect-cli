//! Go's text for an OS error, as `os` and `syscall` print it: a
//! [`std::io::Error`] from the OS reads as Go's `syscall.Errno` string for its
//! error number, such as `operation not permitted` for `EPERM`, where Rust
//! words it its own way (`Operation not permitted (os error 1)`). The tables
//! are Go's `errors` arrays of `syscall` for darwin and linux
//! (`zerrors_<os>_arm64.go`, BSD-3-Clause) as of Go 1.25; on amd64 Go's table
//! stops one entry short (`EQFULL` on darwin, `EHWPOISON` on linux), which
//! then reads as `errno <n>`, as Go prints an error number its table lacks.
//!
//! The reference generators build with different Go releases: Gazelle v2
//! with go1.24.12, aspect-gazelle's prebuilt with go1.27.4. Their tables
//! differ in one entry: go1.24.12's linux/amd64 table reads `ESTALE` (116)
//! as `stale NFS file handle`, where Go 1.25's and both releases' linux/arm64
//! tables read `stale file handle`. So on linux/amd64 Orion words `ESTALE`
//! as aspect-gazelle does, not as Gazelle v2 does.

/// Go's text for `e`: its error number's, for an error from the OS, else
/// Rust's own text.
pub(crate) fn go_io_error(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(n) => go_errno(n),
        None => e.to_string(),
    }
}

/// Go's `syscall.Errno(n).Error()`.
pub(crate) fn go_errno(n: i32) -> String {
    usize::try_from(n)
        .ok()
        .filter(|&i| i < LEN)
        .map(|i| ERRORS[i])
        .filter(|s| !s.is_empty())
        .map_or_else(|| format!("errno {n}"), str::to_owned)
}

/// How many entries of [`ERRORS`] Go's table for the target has.
const LEN: usize = if cfg!(target_arch = "x86_64") {
    ERRORS.len() - 1
} else {
    ERRORS.len()
};

#[cfg(target_os = "macos")]
const ERRORS: [&str; 107] = [
    "",
    "operation not permitted",
    "no such file or directory",
    "no such process",
    "interrupted system call",
    "input/output error",
    "device not configured",
    "argument list too long",
    "exec format error",
    "bad file descriptor",
    "no child processes",
    "resource deadlock avoided",
    "cannot allocate memory",
    "permission denied",
    "bad address",
    "block device required",
    "resource busy",
    "file exists",
    "cross-device link",
    "operation not supported by device",
    "not a directory",
    "is a directory",
    "invalid argument",
    "too many open files in system",
    "too many open files",
    "inappropriate ioctl for device",
    "text file busy",
    "file too large",
    "no space left on device",
    "illegal seek",
    "read-only file system",
    "too many links",
    "broken pipe",
    "numerical argument out of domain",
    "result too large",
    "resource temporarily unavailable",
    "operation now in progress",
    "operation already in progress",
    "socket operation on non-socket",
    "destination address required",
    "message too long",
    "protocol wrong type for socket",
    "protocol not available",
    "protocol not supported",
    "socket type not supported",
    "operation not supported",
    "protocol family not supported",
    "address family not supported by protocol family",
    "address already in use",
    "can't assign requested address",
    "network is down",
    "network is unreachable",
    "network dropped connection on reset",
    "software caused connection abort",
    "connection reset by peer",
    "no buffer space available",
    "socket is already connected",
    "socket is not connected",
    "can't send after socket shutdown",
    "too many references: can't splice",
    "operation timed out",
    "connection refused",
    "too many levels of symbolic links",
    "file name too long",
    "host is down",
    "no route to host",
    "directory not empty",
    "too many processes",
    "too many users",
    "disc quota exceeded",
    "stale NFS file handle",
    "too many levels of remote in path",
    "RPC struct is bad",
    "RPC version wrong",
    "RPC prog. not avail",
    "program version wrong",
    "bad procedure for program",
    "no locks available",
    "function not implemented",
    "inappropriate file type or format",
    "authentication error",
    "need authenticator",
    "device power is off",
    "device error",
    "value too large to be stored in data type",
    "bad executable (or shared library)",
    "bad CPU type in executable",
    "shared library version mismatch",
    "malformed Mach-o file",
    "operation canceled",
    "identifier removed",
    "no message of desired type",
    "illegal byte sequence",
    "attribute not found",
    "bad message",
    "EMULTIHOP (Reserved)",
    "no message available on STREAM",
    "ENOLINK (Reserved)",
    "no STREAM resources",
    "not a STREAM",
    "protocol error",
    "STREAM ioctl timeout",
    "operation not supported on socket",
    "policy not found",
    "state not recoverable",
    "previous owner died",
    "interface output queue is full",
];

#[cfg(not(target_os = "macos"))]
const ERRORS: [&str; 134] = [
    "",
    "operation not permitted",
    "no such file or directory",
    "no such process",
    "interrupted system call",
    "input/output error",
    "no such device or address",
    "argument list too long",
    "exec format error",
    "bad file descriptor",
    "no child processes",
    "resource temporarily unavailable",
    "cannot allocate memory",
    "permission denied",
    "bad address",
    "block device required",
    "device or resource busy",
    "file exists",
    "invalid cross-device link",
    "no such device",
    "not a directory",
    "is a directory",
    "invalid argument",
    "too many open files in system",
    "too many open files",
    "inappropriate ioctl for device",
    "text file busy",
    "file too large",
    "no space left on device",
    "illegal seek",
    "read-only file system",
    "too many links",
    "broken pipe",
    "numerical argument out of domain",
    "numerical result out of range",
    "resource deadlock avoided",
    "file name too long",
    "no locks available",
    "function not implemented",
    "directory not empty",
    "too many levels of symbolic links",
    "",
    "no message of desired type",
    "identifier removed",
    "channel number out of range",
    "level 2 not synchronized",
    "level 3 halted",
    "level 3 reset",
    "link number out of range",
    "protocol driver not attached",
    "no CSI structure available",
    "level 2 halted",
    "invalid exchange",
    "invalid request descriptor",
    "exchange full",
    "no anode",
    "invalid request code",
    "invalid slot",
    "",
    "bad font file format",
    "device not a stream",
    "no data available",
    "timer expired",
    "out of streams resources",
    "machine is not on the network",
    "package not installed",
    "object is remote",
    "link has been severed",
    "advertise error",
    "srmount error",
    "communication error on send",
    "protocol error",
    "multihop attempted",
    "RFS specific error",
    "bad message",
    "value too large for defined data type",
    "name not unique on network",
    "file descriptor in bad state",
    "remote address changed",
    "can not access a needed shared library",
    "accessing a corrupted shared library",
    ".lib section in a.out corrupted",
    "attempting to link in too many shared libraries",
    "cannot exec a shared library directly",
    "invalid or incomplete multibyte or wide character",
    "interrupted system call should be restarted",
    "streams pipe error",
    "too many users",
    "socket operation on non-socket",
    "destination address required",
    "message too long",
    "protocol wrong type for socket",
    "protocol not available",
    "protocol not supported",
    "socket type not supported",
    "operation not supported",
    "protocol family not supported",
    "address family not supported by protocol",
    "address already in use",
    "cannot assign requested address",
    "network is down",
    "network is unreachable",
    "network dropped connection on reset",
    "software caused connection abort",
    "connection reset by peer",
    "no buffer space available",
    "transport endpoint is already connected",
    "transport endpoint is not connected",
    "cannot send after transport endpoint shutdown",
    "too many references: cannot splice",
    "connection timed out",
    "connection refused",
    "host is down",
    "no route to host",
    "operation already in progress",
    "operation now in progress",
    "stale file handle",
    "structure needs cleaning",
    "not a XENIX named type file",
    "no XENIX semaphores available",
    "is a named type file",
    "remote I/O error",
    "disk quota exceeded",
    "no medium found",
    "wrong medium type",
    "operation canceled",
    "required key not available",
    "key has expired",
    "key has been revoked",
    "key was rejected by service",
    "owner died",
    "state not recoverable",
    "operation not possible due to RF-kill",
    "memory page has hardware error",
];

#[cfg(test)]
mod tests {
    use super::*;

    fn text(errno: i32) -> String {
        go_io_error(&std::io::Error::from_raw_os_error(errno))
    }

    #[test]
    fn os_errors_read_as_go_prints_them() {
        for (errno, want) in [
            (libc::ENOENT, "no such file or directory"),
            (libc::EPERM, "operation not permitted"),
            (libc::EACCES, "permission denied"),
            (libc::EISDIR, "is a directory"),
            (libc::ENOTDIR, "not a directory"),
            (libc::ELOOP, "too many levels of symbolic links"),
            (libc::ENAMETOOLONG, "file name too long"),
            (libc::EROFS, "read-only file system"),
            (libc::ENOSPC, "no space left on device"),
            (libc::EEXIST, "file exists"),
        ] {
            assert_eq!(text(errno), want, "errno {errno}");
        }
        let edquot = if cfg!(target_os = "macos") {
            "disc quota exceeded"
        } else {
            "disk quota exceeded"
        };
        assert_eq!(text(libc::EDQUOT), edquot);
    }

    #[test]
    fn an_error_number_without_text_reads_as_its_number() {
        assert_eq!(go_errno(0), "errno 0");
        assert_eq!(go_errno(-1), "errno -1");
        assert_eq!(go_errno(100_000), "errno 100000");
    }

    #[test]
    fn an_error_not_from_the_os_keeps_its_text() {
        let e = std::io::Error::new(std::io::ErrorKind::InvalidData, "bad data");
        assert_eq!(go_io_error(&e), "bad data");
    }
}
