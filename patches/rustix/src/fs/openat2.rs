use crate::fd::OwnedFd;
use crate::{backend, io, path};
use backend::fd::AsFd;
use backend::fs::types::{Mode, OFlags, ResolveFlags};

/// `openat2(dirfd, path, OpenHow { oflags, mode, resolve }, sizeof(OpenHow))`—
/// Opens a file with more options.
///
/// # References
///  - [Linux]
///
/// [Linux]: https://man7.org/linux/man-pages/man2/openat2.2.html
#[inline]
#[cfg(not(target_env = "ohos"))]
pub fn openat2<Fd: AsFd, P: path::Arg>(
    dirfd: Fd,
    path: P,
    oflags: OFlags,
    mode: Mode,
    resolve: ResolveFlags,
) -> io::Result<OwnedFd> {
    path.into_with_c_str(|path| {
        backend::fs::syscalls::openat2(dirfd.as_fd(), path, oflags, mode, resolve)
    })
}

/// `openat2` on OHOS reports `ENOSYS` without calling it.
///
/// The application sandbox's seccomp policy answers `openat2` (aarch64 number
/// 437) with `SIGSYS`, which ends the process, so there is no chance to learn
/// that the call is unavailable. Every caller treats `ENOSYS` as "no
/// `openat2`" and falls back to resolving the path one component at a time.
///
/// The parameters are taken by value and dropped rather than left out: the
/// generic bounds have to match the other definition, and `P` is not `Sized`
/// by default.
#[inline]
#[cfg(target_env = "ohos")]
pub fn openat2<Fd: AsFd, P: path::Arg>(
    dirfd: Fd,
    path: P,
    oflags: OFlags,
    mode: Mode,
    resolve: ResolveFlags,
) -> io::Result<OwnedFd> {
    let _ = (dirfd, path, oflags, mode, resolve);
    Err(io::Errno::NOSYS)
}
