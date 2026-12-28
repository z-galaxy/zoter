//! Sockets whose queues hold file descriptors: [`Queue`], which takes any number of them through
//! the store as one.

use std::{
    io,
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
};

use libc::c_int;
use zocket::{Message, Socket};

use crate::{
    Error, Result,
    notifier::MAX_FDS,
    sys::{cvt, retry_on_intr},
};

/// A unix socket that holds file descriptors in its queue, and so takes any number of them through
/// the store as one: [`push`](Self::push) them into it, store the socket that
/// [`into_socket`](Self::into_socket) gives, and [`take`] takes them out of it in the next
/// instance of the service.
///
/// systemd passes the next instance the name of each file descriptor that it passes in one
/// environment variable, `$LISTEN_FDNAMES`, of which Linux takes 128 KiB at most
/// (`MAX_ARG_STRLEN`): it fails to start the next instance with more, as it does with more file
/// descriptors than the soft limit of open files of the service takes, and it keeps no more than
/// `FileDescriptorStoreMax=` of them. A file descriptor that comes with a datagram over a unix
/// socket stays in the queue of the socket until someone receives the datagram, whoever holds the
/// socket meanwhile, so the store keeps those of the queue with the socket, as one. Unlike the
/// store, which keeps one file descriptor of each open file description, the queue keeps each as it
/// is.
///
/// The queue takes as many datagrams as the send buffer of the socket has room for: a few hundred
/// of [`MAX_FDS`] file descriptors each, some 70000 of them, with the size that Linux gives it by
/// default.
#[derive(Debug)]
pub(crate) struct Queue {
    /// The end that the file descriptors are pushed into.
    sending: OwnedFd,
    /// The end whose queue holds them.
    queue: OwnedFd,
}

impl Queue {
    /// An empty queue.
    pub(crate) fn new() -> io::Result<Self> {
        // A socket of sequenced packets keeps the datagrams apart, and in order, and tells that the
        // queue ended once the end that they were pushed into is closed. It doesn't block, so that
        // a push to a full queue fails, rather than wait for room that never comes.
        let (sending, queue) = socketpair(libc::SOCK_NONBLOCK)?;

        Ok(Self { sending, queue })
    }

    /// Push `fds`, [`MAX_FDS`] of them at most, as those from `index` on, if the queue has room for
    /// them, which this tells: [`take`] gives them back with `index`.
    ///
    /// The queue takes duplicates of them, each as it is. Those that nobody took out by then close
    /// with the last file descriptor of the socket that [`into_socket`](Self::into_socket) gives,
    /// as when the manager removes it from the store. This fails with `E2BIG` for more than
    /// [`MAX_FDS`] file descriptors, and pushes none of them then.
    pub(crate) fn push(&self, index: u64, fds: &[BorrowedFd<'_>]) -> io::Result<bool> {
        if fds.len() > MAX_FDS {
            return Err(io::Error::from_raw_os_error(libc::E2BIG));
        }

        let index = index.to_le_bytes();
        let message = Message::new(&index).with_fds(fds);
        match retry_on_intr(|| Socket::new(&self.sending).send(&message)) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The socket whose queue holds what was pushed, for the store to keep, and to pass on to the
    /// next instance.
    ///
    /// The end that the file descriptors were pushed into closes, so that nothing more comes, which
    /// tells [`take`] where the queue ends.
    pub(crate) fn into_socket(self) -> OwnedFd {
        self.queue
    }
}

/// Take the file descriptors out of the queue of `socket`, which [`Queue::into_socket`] gave, as
/// the next instance of the service does with the socket that it was passed.
///
/// `each` gets those of each datagram, in the order that they were pushed in, with the index that
/// they were pushed as, and whether all of them came: the kernel closes those that the process
/// can't have, as when it has as many open as its limit of open files takes, or a security module
/// denies it one, and gives those before them alone. They are close-on-exec.
///
/// It stops at the end of the queue. It fails with [`Error::InvalidHandover`] on a datagram that no
/// [`Queue`] pushed. The file descriptors of that datagram are closed, and those after it stay in
/// the queue and are closed with the socket.
pub(crate) fn take<F>(socket: BorrowedFd<'_>, mut each: F) -> Result<()>
where
    F: FnMut(u64, Vec<OwnedFd>, bool),
{
    // The end that the file descriptors were pushed into may be open still, somewhere, so a read
    // past the last datagram would wait for one that never comes, on a queue that blocks, as those
    // of zoter 0.2 and before do.
    set_nonblocking(socket)?;
    loop {
        let mut index = [0; INDEX_LEN];
        let message = match Socket::new(socket).recv(&mut index) {
            Ok(message) => message,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // The end that the file descriptors were pushed into is open still, somewhere, and
            // nothing more is queued.
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        // Past the last datagram, as the end that they were pushed into is closed: every datagram
        // that a queue pushed has an index.
        if message.bytes().is_empty() {
            return Ok(());
        }
        if message.bytes().len() != INDEX_LEN || message.is_truncated() {
            return Err(Error::InvalidHandover(
                "a datagram that no queue of file descriptors pushed".to_owned(),
            ));
        }

        let all_came = !message.is_control_truncated();
        let fds = message.into_fds();
        each(u64::from_le_bytes(index), fds, all_came);
    }
}

/// Two connected unix sockets of sequenced packets, close-on-exec, made with the `SOCK_*` flags
/// `flags` as well.
fn socketpair(flags: c_int) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [-1; 2];
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC | flags;
    // SAFETY: The call writes two file descriptors, to `fds`, and nothing else.
    cvt(unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) })?;

    // SAFETY: The call opened both, and nothing else owns them.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// Make the socket `fd` non-blocking.
fn set_nonblocking(fd: BorrowedFd<'_>) -> io::Result<()> {
    let nonblocking: c_int = 1;
    // SAFETY: The call reads an `int`, from `nonblocking`, and writes no memory.
    cvt(unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONBIO, &raw const nonblocking) })?;

    Ok(())
}

/// How long the index is that a [`Queue`] pushes with each datagram, ahead of its file
/// descriptors: a `u64`, little-endian.
const INDEX_LEN: usize = size_of::<u64>();

#[cfg(test)]
mod tests {
    use std::{
        os::fd::AsFd,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::{
        limit::{fd_limit, set_fd_limit},
        test_utils::{in_own_process, is_cloexec, pipe, read_byte, write_byte},
    };

    /// What goes into a queue comes out of it as it went, in order, with the index that it went
    /// as, the same file descriptor twice included, and close-on-exec.
    #[test]
    fn round_trip() {
        let (read_a, write_a) = pipe();
        let (read_b, write_b) = pipe();
        let queue = Queue::new().unwrap();

        assert!(queue.push(7, &[write_a.as_fd(), write_b.as_fd()]).unwrap());
        assert!(queue.push(9, &[]).unwrap());
        // Which the store would keep once.
        assert!(queue.push(10, &[write_a.as_fd(), write_a.as_fd()]).unwrap());
        let socket = queue.into_socket();

        let mut taken = Vec::new();
        take(socket.as_fd(), |index, fds, complete| {
            assert!(complete, "not all of those at {index} came");
            taken.push((index, fds));
        })
        .unwrap();
        let [(7, first), (9, none), (10, second)] = &taken[..] else {
            panic!("{taken:?} came");
        };
        assert!(none.is_empty());
        // These are the pipes that went, in the order that they went.
        let pairs = [
            (&first[..], [(&read_a, b'a'), (&read_b, b'b')]),
            (&second[..], [(&read_a, b'c'), (&read_a, b'd')]),
        ];
        for (fds, reads) in pairs {
            assert_eq!(fds.len(), reads.len());
            for (fd, (read, byte)) in fds.iter().zip(reads) {
                write_byte(fd, byte);
                assert_eq!(read_byte(read), byte);
                assert!(is_cloexec(fd.as_fd()));
            }
        }
        // Nothing more comes.
        take(socket.as_fd(), |index, _, _| panic!("{index} came twice")).unwrap();
    }

    /// A queue takes as many datagrams as the send buffer of its socket has room for, and then
    /// tells that it is full, rather than take more, while those that it took come out all the
    /// same.
    #[test]
    fn fills_up() {
        let queue = Queue::new().unwrap();
        // The kernel gives it the smallest buffer that it gives any, of a few kilobytes.
        set_option(&queue.sending, libc::SO_SNDBUF, 1 as c_int);
        let (_read, write) = pipe();

        let mut pushed = 0;
        while queue.push(pushed, &[write.as_fd()]).unwrap() {
            pushed += 1;
            assert!(
                pushed < 1000,
                "the queue took more than its buffer has room for"
            );
        }
        assert!(pushed > 0);
        assert!(!queue.push(pushed, &[write.as_fd(); MAX_FDS]).unwrap());
        let socket = queue.into_socket();

        let mut indexes = Vec::new();
        take(socket.as_fd(), |index, fds, complete| {
            assert!(complete && fds.len() == 1, "{index}: {fds:?}");
            indexes.push(index);
        })
        .unwrap();
        assert!(indexes.into_iter().eq(0..pushed));
    }

    /// A queue takes no more file descriptors with a datagram than fit in a message, and none of
    /// them then.
    #[test]
    fn takes_max_fds_at_most() {
        let queue = Queue::new().unwrap();
        let (_read, write) = pipe();

        let error = queue.push(0, &[write.as_fd(); MAX_FDS + 1]).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::E2BIG));
        assert!(queue.push(1, &[write.as_fd(); MAX_FDS]).unwrap());
        let socket = queue.into_socket();

        let mut taken = Vec::new();
        take(socket.as_fd(), |index, fds, _| {
            taken.push((index, fds.len()))
        })
        .unwrap();
        assert_eq!(taken, [(1, MAX_FDS)]);
    }

    /// The queue ends where nothing more is queued, even while the end that the file descriptors
    /// were pushed into is open still.
    #[test]
    fn open_still() {
        let queue = Queue::new().unwrap();
        let (_read, write) = pipe();
        assert!(queue.push(3, &[write.as_fd()]).unwrap());

        let mut taken = Vec::new();
        take(queue.queue.as_fd(), |index, fds, _| {
            taken.push((index, fds.len()))
        })
        .unwrap();
        assert_eq!(taken, [(3, 1)]);
    }

    /// A queue that blocks, as those of zoter 0.2 and before do, ends where nothing more is queued
    /// all the same, while the end that the file descriptors were pushed into is open still.
    #[test]
    fn blocking_and_open_still() {
        let (sending, queue) = socketpair(0).unwrap();
        // A read past the last datagram ends with the timeout, rather than wait for ever, if the
        // queue still blocks.
        let timeout = libc::timeval {
            tv_sec: 10,
            tv_usec: 0,
        };
        set_option(&queue, libc::SO_RCVTIMEO, timeout);
        let queue = Queue { sending, queue };
        let (_read, write) = pipe();
        assert!(queue.push(3, &[write.as_fd()]).unwrap());

        let start = Instant::now();
        let mut taken = Vec::new();
        take(queue.queue.as_fd(), |index, fds, _| {
            taken.push((index, fds.len()))
        })
        .unwrap();
        assert_eq!(taken, [(3, 1)]);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "the read past the last datagram waited"
        );
    }

    /// Taking file descriptors out of a socket that no queue filled fails on a datagram without an
    /// index, rather than give its file descriptors with one that means nothing.
    #[test]
    fn other_datagrams_are_refused() {
        for datagram in [&b"an index and more"[..], b"short"] {
            let (sending, socket) = socketpair(0).unwrap();
            let sent = Socket::new(&sending).send(&Message::new(datagram)).unwrap();
            assert_eq!(sent, datagram.len());

            let error = take(socket.as_fd(), |index, _, _| panic!("{index} came")).unwrap_err();
            assert!(
                matches!(error, Error::InvalidHandover(_)),
                "{datagram:?}: {error:?}"
            );
        }
    }

    /// The file descriptors of a datagram that the process can't have close, and the queue tells
    /// that not all of them came, while it gives those that did.
    #[test]
    fn without_room_for_all() {
        let test = "queue::tests::without_room_for_all";
        if !in_own_process(test, "ZOTER_TEST_LOW_NOFILE=1") {
            return;
        }

        let queue = Queue::new().unwrap();
        let (_read, write) = pipe();
        assert!(queue.push(0, &[write.as_fd(); 8]).unwrap());
        let socket = queue.into_socket();
        // Room for 2 file descriptors more than are open, or 3 once the directory closes.
        let open = std::fs::read_dir("/proc/self/fd").unwrap().count() as u64;
        let mut limit = fd_limit().unwrap();
        limit.rlim_cur = open + 2;
        set_fd_limit(&limit).unwrap();

        let mut taken = Vec::new();
        take(socket.as_fd(), |index, fds, complete| {
            taken.push((index, fds.len(), complete))
        })
        .unwrap();
        let [(0, came, false)] = taken[..] else {
            panic!("{taken:?} came");
        };
        assert!(0 < came && came < 8, "{came} came");
    }

    /// Set the option `option` of the socket level of `socket` to `value`.
    fn set_option<T>(socket: &OwnedFd, option: c_int, value: T) {
        let len = libc::socklen_t::try_from(size_of::<T>()).unwrap();
        // SAFETY: The call reads `len` bytes, the `T` of `value`, and writes no memory.
        let set = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                (&raw const value).cast(),
                len,
            )
        };
        assert_eq!(set, 0, "{}", io::Error::last_os_error());
    }
}
