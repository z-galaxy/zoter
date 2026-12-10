//! The results of the system calls that zoter makes through libc, as `io::Result`s.

use std::io;

/// `result`, which a system call returned, as a `Result`: `-1` is the call failing, with the error
/// that `errno` holds then.
pub(crate) fn cvt(result: libc::c_int) -> io::Result<libc::c_int> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }

    Ok(result)
}

/// Call `f` again for as long as a signal interrupts it.
pub(crate) fn retry_on_intr<T, F>(mut f: F) -> io::Result<T>
where
    F: FnMut() -> io::Result<T>,
{
    loop {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => (),
            result => return result,
        }
    }
}
