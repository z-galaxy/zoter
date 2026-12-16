//! A service that restarts the way that systemd restarts it, through its file descriptor store,
//! with its client connected throughout: one that systemd passes a socket of socket activation, and
//! one that connects to a bus that its clients wait in, as a D-Bus service does.
//!
//! The test is the service manager, through `zoter::testing::Manager`, and the test binary is the
//! service too: `restart` runs itself as the service of either test, with `ROLE` set, and with
//! `BUS` set too for the service without a socket.
#![cfg(all(target_os = "linux", feature = "testing"))]

use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Stdio},
    thread,
    time::{Duration, Instant},
};

use zoter::{Passed, Store, testing::Manager};

/// A client connects to a service, which hands it over to its next instance as it stops, with the
/// count of the requests that it answered. While no instance runs, the client sends its next
/// request, which waits in its socket, and the next instance answers it on the same connection,
/// with the count that it took over, and removes what it took from the store.
#[test]
fn restart() {
    if env::var_os(ROLE).is_some() {
        return serve();
    }

    let mut manager = Manager::new().unwrap();
    let path = env::temp_dir().join(format!("zoter-restart-{}", std::process::id()));
    let listener = UnixListener::bind(&path).unwrap();
    let _removed = Removed(path.clone());
    manager.add_socket(SOCKET, OwnedFd::from(listener));

    let mut first = spawn(&manager, None);
    manager.wait_for("READY=1", WAIT).unwrap();
    let mut client = UnixStream::connect(&path).unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    let mut replies = BufReader::new(client.try_clone().unwrap());
    client.write_all(b"a\n").unwrap();
    assert_eq!(read_line(&mut replies), "1:a");
    stop(&mut first);
    assert_eq!(manager.stored_names(), ["echo/state", "echo/fds"]);

    client.write_all(b"b\n").unwrap();
    let mut second = spawn(&manager, None);
    manager.wait_for("READY=1", WAIT).unwrap();
    assert_eq!(read_line(&mut replies), "2:b");
    assert!(manager.stored_names().is_empty());
    assert_eq!(manager.take_removed(), ["echo/fds", "echo/state"]);
    stop(&mut second);
}

/// A service that systemd passes no socket, as a D-Bus service has none, connects to a bus, which
/// the test stands in for, and hands its connection over to its next instance as it stops, with
/// the count of the requests that it answered. While no instance runs, the bus sends the next
/// request, which waits in the connection, and the next instance answers it on the same
/// connection, with the count that it took over, without connecting again.
#[test]
fn restart_without_a_socket() {
    let manager = Manager::new().unwrap();
    let path = env::temp_dir().join(format!("zoter-restart-bus-{}", std::process::id()));
    let bus = UnixListener::bind(&path).unwrap();
    let _removed = Removed(path.clone());
    bus.set_nonblocking(true).unwrap();

    let mut first = spawn(&manager, Some(&path));
    manager.wait_for("READY=1", WAIT).unwrap();
    let mut service = accept(&bus);
    service.set_read_timeout(Some(WAIT)).unwrap();
    let mut replies = BufReader::new(service.try_clone().unwrap());
    service.write_all(b"a\n").unwrap();
    assert_eq!(read_line(&mut replies), "1:a");
    stop(&mut first);
    assert_eq!(manager.stored_names(), ["echo/state", "echo/fds"]);

    service.write_all(b"b\n").unwrap();
    let mut second = spawn(&manager, Some(&path));
    manager.wait_for("READY=1", WAIT).unwrap();
    assert_eq!(read_line(&mut replies), "2:b");
    assert!(manager.stored_names().is_empty());
    assert_eq!(manager.take_removed(), ["echo/fds", "echo/state"]);
    stop(&mut second);
    let error = bus.accept().unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::WouldBlock, "{error}");
}

/// Serve as the service: take over from the previous instance, if any, or else accept a client, or
/// connect to the bus that `BUS` names, if any, and answer a request with the count of those
/// answered. Then hand the connection over to the next instance once the standard input ends, as
/// this one stops.
fn serve() {
    // SAFETY: The test runs in a process of its own, whose other threads don't read or write the
    // environment, and where nothing took the file descriptors that the manager passed.
    let mut passed = unsafe { Passed::from_env() }.unwrap();
    let bus = env::var_os(BUS);
    let mut store = match bus {
        Some(_) => Store::from_env(KEY, None),
        None => Store::from_env(KEY, Some(&passed)),
    }
    .unwrap();
    let restored = store.take_over(&mut passed).unwrap();
    // systemd passes the socket each time the service starts, whatever it took over.
    let listener = bus
        .is_none()
        .then(|| UnixListener::from(passed.take(SOCKET).unwrap()));
    // The store took the rest.
    assert!(passed.is_empty());
    let (mut count, client) = match restored {
        Some(mut restored) => {
            let count = u64::from_le_bytes(restored.state().try_into().unwrap());
            let item = restored.take_items().next().unwrap();
            assert_eq!(item.id, CLIENT);

            (count, UnixStream::from(item.restore::<OwnedFd>().unwrap()))
        }
        None => match listener {
            Some(listener) => (0, listener.accept().unwrap().0),
            None => (0, UnixStream::connect(bus.unwrap()).unwrap()),
        },
    };

    let mut request = String::new();
    BufReader::new(&client).read_line(&mut request).unwrap();
    count += 1;
    writeln!(&client, "{count}:{}", request.trim_end()).unwrap();

    // The standard input ends as the test stops this instance.
    io::stdin().read_to_end(&mut Vec::new()).unwrap();
    let state = count.to_le_bytes();
    let stored = store
        .hand_over(&state[..], [(CLIENT, client.as_fd())])
        .unwrap();
    assert_eq!((stored.items(), stored.fds()), (1, 1));
}

/// Start the service, as the manager does, with the path of the bus to connect to, if any: the test
/// binary, which runs `restart` alone, which serves as the service.
fn spawn(manager: &Manager, bus: Option<&Path>) -> Child {
    let mut command = manager.command(env::current_exe().unwrap()).unwrap();
    command
        .args(["--exact", "restart", "--nocapture"])
        .env(ROLE, "service")
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    if let Some(bus) = bus {
        command.env(BUS, bus);
    }

    command.spawn().unwrap()
}

/// The connection that the service makes to `bus`, which doesn't block.
fn accept(bus: &UnixListener) -> UnixStream {
    let start = Instant::now();
    loop {
        match bus.accept() {
            // Unlike the listener, the connection blocks, as Linux has it.
            Ok((connection, _)) => return connection,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && start.elapsed() < WAIT => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("the service didn't connect to the bus: {e}"),
        }
    }
}

/// Stop the service, which hands over, and check that it went well.
fn stop(service: &mut Child) {
    drop(service.stdin.take());
    let status = service.wait().unwrap();
    assert!(status.success(), "{status}");
}

/// The next line that `replies` gives, without its end.
fn read_line(replies: &mut BufReader<UnixStream>) -> String {
    let mut line = String::new();
    replies.read_line(&mut line).unwrap();

    line.trim_end().to_owned()
}

/// A file that is removed when dropped. Create it only after `bind` succeeds: runs of the test in
/// different PID namespaces can share a process ID and a temporary directory, so a socket that is
/// there already may be another run's.
struct Removed(PathBuf);

impl Drop for Removed {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What tells the test binary to serve as the service.
const ROLE: &str = "ZOTER_TEST_ROLE";
/// The path of the bus that a service without a socket connects to.
const BUS: &str = "ZOTER_TEST_BUS";
/// The name of the socket of socket activation.
const SOCKET: &str = "echo.socket";
/// The key that the service hands over under.
const KEY: &str = "echo";
/// The id of the client among the items of the hand-over.
const CLIENT: u64 = 7;
/// How long the test waits for what should come soon, rather than hang if it never does.
const WAIT: Duration = Duration::from_secs(10);
