//! The limit of open file descriptors of the process: [`raise_fd_limit`].

use std::io;

use crate::{Result, sys::cvt};

/// Raise the soft limit of the file descriptors that the process may have open to the hard limit,
/// and give the soft limit that it has then, `None` for none.
///
/// The next instance of a service takes the file descriptors of a hand-over out of the store under
/// its soft limit, and [`Store::take_over`](crate::Store::take_over) fails if they don't fit, so it
/// raises its limit first, before that. The hard limit, which `LimitNOFILE=` of the service sets,
/// bounds how many it can take.
///
/// The soft limit that systemd sets, 1024, holds a service to a few hundred clients, while the hard
/// one, 524288 under systemd, holds plenty. A process that waits on its file descriptors with
/// `select(2)` can't wait on those from 1024 on, so the limit is for those that wait with epoll or
/// `poll(2)`, as the async runtimes of Rust do.
pub fn raise_fd_limit() -> Result<Option<u64>> {
    let mut limit = fd_limit()?;
    let Some(current) = finite(limit.rlim_cur) else {
        return Ok(None);
    };
    if finite(limit.rlim_max).is_some_and(|maximum| maximum <= current) {
        return Ok(Some(current));
    }
    limit.rlim_cur = limit.rlim_max;
    set_fd_limit(&limit)?;

    Ok(finite(limit.rlim_cur))
}

/// The limits of the file descriptors that the process may have open, the soft one and the hard
/// one.
pub(crate) fn fd_limit() -> io::Result<libc::rlimit64> {
    let mut limit = libc::rlimit64 {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: The call writes an `rlimit64`, to `limit`, and nothing else.
    cvt(unsafe { libc::getrlimit64(libc::RLIMIT_NOFILE, &mut limit) })?;

    Ok(limit)
}

/// Set the limits of the file descriptors that the process may have open to `limit`.
pub(crate) fn set_fd_limit(limit: &libc::rlimit64) -> io::Result<()> {
    // SAFETY: The call reads an `rlimit64`, from `limit`, and writes no memory.
    cvt(unsafe { libc::setrlimit64(libc::RLIMIT_NOFILE, limit) })?;

    Ok(())
}

/// `limit`, a limit of [`fd_limit`], `None` where it is no limit.
fn finite(limit: libc::rlim64_t) -> Option<u64> {
    (limit != libc::RLIM64_INFINITY).then_some(limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::in_own_process;

    #[test]
    fn raised_to_the_hard_limit() {
        if !in_own_process(
            "limit::tests::raised_to_the_hard_limit",
            "ZOTER_TEST_LIMIT=1",
        ) {
            return;
        }
        let mut limit = fd_limit().unwrap();
        let Some(maximum) = finite(limit.rlim_max) else {
            // Nothing limits the file descriptors, once the soft limit is raised.
            assert_eq!(raise_fd_limit().unwrap(), None);

            return;
        };
        limit.rlim_cur = maximum.min(64);
        set_fd_limit(&limit).unwrap();

        assert_eq!(raise_fd_limit().unwrap(), Some(maximum));
        assert_eq!(fd_limit().unwrap().rlim_cur, maximum);
        // There is nothing more to raise.
        assert_eq!(raise_fd_limit().unwrap(), Some(maximum));
    }
}
