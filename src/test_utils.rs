//! What the unit tests share.

use std::{
    env, io,
    os::fd::{AsRawFd, BorrowedFd, OwnedFd, RawFd},
    path::{Path, PathBuf},
    process::{self, Command},
    sync::atomic::{AtomicUsize, Ordering},
};

/// The two ends of a pipe, read first, both close-on-exec.
pub(crate) fn pipe() -> (OwnedFd, OwnedFd) {
    let (read, write) = io::pipe().unwrap();

    (read.into(), write.into())
}

/// The next byte that `fd` gives.
pub(crate) fn read_byte(fd: &OwnedFd) -> u8 {
    let mut byte = 0;
    // SAFETY: The call writes one byte at most, to `byte`, and nothing else.
    let read = unsafe { libc::read(fd.as_raw_fd(), (&raw mut byte).cast(), 1) };
    assert_eq!(read, 1, "{}", io::Error::last_os_error());

    byte
}

/// Write `byte` to `fd`.
pub(crate) fn write_byte(fd: &OwnedFd, byte: u8) {
    // SAFETY: The call reads one byte, from `byte`, and writes no memory.
    let written = unsafe { libc::write(fd.as_raw_fd(), (&raw const byte).cast(), 1) };
    assert_eq!(written, 1, "{}", io::Error::last_os_error());
}

/// Whether `fd` closes on exec.
pub(crate) fn is_cloexec(fd: BorrowedFd<'_>) -> bool {
    // SAFETY: The call reads and writes no memory.
    let flags = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) };
    assert!(flags >= 0, "{}", io::Error::last_os_error());

    flags & libc::FD_CLOEXEC != 0
}

/// A name that no other test, or run of the tests, uses.
pub(crate) fn unique_name() -> String {
    // The tests of a process run on threads of their own, at once.
    static NEXT: AtomicUsize = AtomicUsize::new(0);

    format!(
        "zoter-{}-{}",
        process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A path in the temporary directory that no other test uses.
pub(crate) fn unique_path() -> PathBuf {
    env::temp_dir().join(unique_name())
}

/// Whether `fd` is open in this process.
pub(crate) fn is_open(fd: RawFd) -> bool {
    Path::new(&format!("/proc/self/fd/{fd}")).exists()
}

/// Whether this is the process that the test `test`, its path in the crate, runs itself in.
///
/// Some tests take file descriptors from 3 on, change the environment, or fork children that don't
/// exec. Such a child holds all the file descriptors of the process until it exits. No test can do
/// any of this among the threads of the others, so each runs in a process of its own. A shell
/// makes that process the way that systemd makes a service: it opens the file descriptors 3 and 4,
/// and exports `exports`, in which `$$` is the PID of the process, which `exec` keeps. It closes 5,
/// which a test needs closed, as the process may inherit any descriptor that another test has open
/// at the time and that isn't close-on-exec.
///
/// In that process, this is true, and the test goes on. Anywhere else, it runs the test there,
/// and checks that it passed, and the test is done.
pub(crate) fn in_own_process(test: &str, exports: &str) -> bool {
    if env::var_os(OWN_PROCESS).is_some() {
        return true;
    }

    let script = format!(
        r#"export {exports}; exec "$0" --exact "$1" --nocapture 3</dev/null 4</dev/null 5<&-"#
    );
    let output = Command::new("sh")
        .args(["-c", &script])
        .arg(env::current_exe().unwrap())
        .arg(test)
        .env(OWN_PROCESS, "1")
        .output()
        .unwrap();
    // A process that finds no test of that name succeeds all the same.
    let passed = String::from_utf8_lossy(&output.stdout).contains(&format!("test {test} ... ok"));
    assert!(output.status.success() && passed, "{output:?}");

    false
}

const OWN_PROCESS: &str = "ZOTER_TEST_OWN_PROCESS";
