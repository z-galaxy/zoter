# zoter — design

A crate for services that systemd runs to restart without dropping their clients: the instance
that stops hands its state and the connections of its clients over to the next one, through the
file descriptor store (the store) that systemd keeps for the service across its restarts. It is
what busd does today, taken out of busd so that any service can do it, zlink-based ones first,
and the interface through which zbus and zlink hand their connections over.

## The problem

busd restarts without its clients noticing anything but a pause. Most of the code that does that
is not about D-Bus at all:

- `src/systemd.rs` (busd): the protocols of systemd, which its module docs say have "nothing of
  the bus in them": the file descriptors (FDs) that systemd passes (`take_listen_fds`), the
  notification socket (`Notifier`, with `notify`, `store`, `remove` and `barrier`),
  `$FDSTORE` (`fd_store_max`), sealed memfds that are read in place (`memfd`, `memfd_filled`,
  `view_memfd`), and the sockets whose queues hold any number of FDs (`FdQueue`,
  `take_queued`).
- `src/bus/systemd.rs` (busd): how a hand-over is laid out in the store, and the rules that keep
  it within the limits of systemd and of the next instance: one memfd that holds the state and
  the record of each client, each record where the state says, read in place; the FDs of the
  clients spread over as many queue sockets as the store has room for; the clients fitted under
  the limit of open FDs of the next instance (`fit`); FDs reserved from the start, so that
  storing can't fail for want of them (`Reserve`); the stored FDs told apart from the sockets of
  socket activation by their names, and removed from the store as the next instance takes them;
  and a barrier before the process exits.
- `tests/fdstore.rs` (busd): a fake service manager, which owns the notification socket, keeps
  the store, and starts busd as systemd does, with `$LISTEN_FDS` and the passed FDs.

What is about D-Bus is the state of the bus (`src/bus/handover.rs`), how the bus pauses and
settles (`src/peers/handover.rs`), and the hand-over of each connection, which zbus does
(`zbus::connection::Handover`): it takes a connection apart into a record of bytes and FDs
(`saved_len`, `save`, `fds`), and puts it back together from them (`restore`). That pair is the
interface between a protocol and the store: zlink needs the same for Varlink, and the store
needs nothing else of either.

Nothing of it has shipped yet (busd's commit 53d15a5 says no release hands over), so the names it
stores under, the layout of the memfd, busd's state and zbus's API can all change.

## Goals

- Give a service everything of a restart through the store that is not about its own protocol:
  the passed FDs, the notifications, the layout of a hand-over in the store, and its limits.
- Define the interface between a protocol and the store once, as two traits, `Save` and
  `Restore`, which zbus and zlink implement for their hand-overs of connections, so that a
  service hands those over as they are, and so that each protocol has one API for its records.
- Keep what busd learnt: the FDs of a hand-over go in queue sockets (so the store takes any
  number of them, each FD as it is, and `$LISTEN_FDNAMES` stays short, z-galaxy/busd#438); the
  state is in one sealed memfd that is written and read in place; storing can't fail for want of
  FDs; the next instance removes what it takes from the store before anything else. All but
  busd's fitting of its clients under the limit of open FDs of the next instance, which left out
  those that didn't fit: a hand-over is stored whole, or storing fails, and taken over whole, or
  taking over fails (see "Decisions").
- One API for every runtime: it is synchronous, and blocks only at exit, as the barrier waits for
  the service manager. Pausing a server, and timing it out, is the async work of its caller,
  which zbus and zlink do for their services.
- Let services test their restarts without systemd: the fake service manager of busd's tests,
  made generic.

## Non-goals

- The hand-over of a connection itself, which is about the protocol: zbus has it for D-Bus, and
  zlink gets one for Varlink (see "The other crates").
- Signals, timeouts, and pausing a server in general: those take a runtime.
- Restarts that don't go through systemd, such as a service that executes itself anew, or hands
  over to a process that it starts. The layout of a hand-over doesn't depend on the store, so a
  later version could add those.

## The life of a service

```rust
fn main() -> zoter::Result<()> {
    // The next instance takes the FDs of the hand-over out of the queue sockets under this limit.
    zoter::raise_fd_limit()?;
    // SAFETY: No other thread runs yet, so none reads or writes the environment meanwhile, and
    // nothing took the FDs that systemd passed.
    let passed = unsafe { zoter::Passed::from_env() }?;

    runtime.block_on(serve(passed))
}

async fn serve(mut passed: zoter::Passed) -> zoter::Result<()> {
    // Fails with `Error::NoManager` without `$NOTIFY_SOCKET`, as when systemd didn't start the
    // service, which serves without a hand-over then. Fails otherwise if systemd keeps no store
    // for the service that can hold a hand-over, or passed it no socket of socket activation.
    let mut store = match zoter::Store::from_env("example", Some(&passed)) {
        Ok(store) => store,
        Err(zoter::Error::NoManager) => return serve_without_a_store(passed).await,
        Err(e) => return Err(e),
    };
    // Takes the FDs stored under `example/` out of `passed`, removes them from the store, and
    // reads the hand-over that they hold, if any. Tells systemd that the service has started.
    let restored = store.take_over(&mut passed)?;
    // What is left in `passed` is the sockets of socket activation, by the names of their units.
    let listener = passed.take("example.socket");
    let mut server = match restored {
        Some(mut restored) => {
            let state = State::decode(restored.state())?;
            // Each connection comes back as the protocol restores it, from its record and FDs.
            let connections = restored
                .take_items()
                .map(|item| Ok((item.id, item.restore::<Connection>()?)))
                .collect::<zoter::Result<Vec<_>>>()?;

            Server::restore(state, connections, listener)
        }
        None => Server::new(listener),
    };

    sigterm.await;
    // The service's own async work: stop taking requests, finish those it took, and take each
    // connection apart. Bounded by a timeout of the service's choosing.
    let (state, connections) = server.pause().await?;
    // Lays the hand-over out in the store, waits for systemd to have dealt with it, and returns.
    let items = connections.iter().map(|(id, connection)| (*id, connection));
    let stored = store.hand_over(state.encode(), items)?;

    Ok(())
}
```

systemd starts the next instance with the sockets of socket activation and what was stored, and
`Store::take_over` gives back what `Store::hand_over` stored. The unit needs
`FileDescriptorStoreMax=` of 2 at least (the state memfd and one queue socket), systemd 254 or
later (for `$FDSTORE`), and a socket unit, so that systemd keeps the listening socket, and the
clients that connect meanwhile, while no instance runs, with `Requires=` on it in the unit of the
service, as systemd otherwise starts the service without the socket where the socket unit isn't
active. Without any of the three there is no `Store`: `Store::from_env` fails. Its error tells a
process that systemd takes no notifications from (`Error::NoManager`), as one that it doesn't run,
from a service that it does take them from but keeps no store for, as one of `Type=notify`
(`Error::NoStore`), and from a service that has a store but was passed no socket
(`Error::NoSocket`). A service that also runs without systemd goes on without a hand-over on the
first.

A D-Bus service has no socket unit: it connects to a bus, and its clients wait for it in the bus.
It passes `Store::from_env` `None` in place of what systemd passed, which skips the check for a
socket, and it has to be bus-activatable in place of the socket unit (decision 12).

## API

All of it is in the crate root. The crate builds nothing on platforms other than Linux, where
systemd is.

### `Save` and `Restore`: what can be handed over

```rust
/// What can be handed over: a record of bytes, and the FDs that go with it.
pub trait Save {
    /// The exact length of the record, or `None` for what can't be saved, as the hand-over of a
    /// connection over a socket that only goes on in this process: a hand-over of it fails.
    fn saved_len(&self) -> Option<usize>;
    /// Copy the record into `dest`, which is `saved_len` bytes long, at any address, such as its
    /// place in a memfd mapped into memory.
    fn save(&self, dest: &mut [u8]) -> zoter::Result<()>;
    /// The FDs, in the order that `Restore::restore` takes them.
    fn fds(&self) -> Vec<BorrowedFd<'_>>;
}

/// What can be restored from the record that `Save::save` copied, and the FDs of `Save::fds`.
pub trait Restore: Sized {
    type Error;

    fn restore(record: &[u8], fds: Vec<OwnedFd>) -> Result<Self, Self::Error>;
}
```

The names are those of the zbus methods that the traits replace. `Save` takes no generics and
returns no `impl Trait`, so that a hand-over can hold items of different types as `dyn Save`.
`Save` is implemented for `[u8]` and `Vec<u8>` (a record with no FDs), for `OwnedFd` and
`BorrowedFd` (one FD with an empty record), and for `&T` and `Box<T>`. `Restore` is implemented
for `Vec<u8>` and `OwnedFd`, with `zoter::Error` as their `Error`. It is also implemented for
`(Vec<u8>, Vec<OwnedFd>)`, which gives a record and its FDs unchanged and can't fail. Records are
copied once, from the item into the memfd, and read back in place. zbus's records are a multiple
of 8 bytes long, and each record starts at a multiple of 8.

### `Passed`: what systemd passed to this process

```rust
/// The FDs that the service manager passed to this process, with their names: the sockets of
/// socket activation, with the `FileDescriptorName=` of their units, and the FDs of the store.
#[derive(Debug, Default)]
pub struct Passed { /* Vec<(String, OwnedFd)> */ }

impl Passed {
    /// Take them as `sd_listen_fds(3)` does, and remove `$LISTEN_PID`, `$LISTEN_FDS`,
    /// `$LISTEN_FDNAMES` and `$LISTEN_PIDFDID` from the environment, so that no later call takes
    /// them again, and no process that this one starts inherits them. They are close-on-exec.
    ///
    /// # Safety
    ///
    /// No other thread may read or write the environment meanwhile, as for
    /// `std::env::remove_var`: call it before the process starts any other thread. Nothing else
    /// in the process may own the FDs that the environment tells of, as an `sd_listen_fds(0)`
    /// that took them before does: those go to `Passed::new`.
    pub unsafe fn from_env() -> zoter::Result<Self>;
    /// FDs passed some other way, with their names.
    pub fn new(fds: Vec<(String, OwnedFd)>) -> Self;
    /// Take the first FD named `name`.
    pub fn take(&mut self, name: &str) -> Option<OwnedFd>;
    /// Take every FD named `name`, in their order.
    pub fn take_all(&mut self, name: &str) -> Vec<OwnedFd>;
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&str, BorrowedFd<'_>)>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
    pub fn into_vec(self) -> Vec<(String, OwnedFd)>;
}
```

`from_env` is the one `unsafe` function of the API. Edition 2024 makes `std::env::remove_var`
unsafe, as it is unsound while another thread reads the environment, and the alternative of
leaving the variables there lets a later `sd_listen_fds` in the same process, or the process
executing itself anew, take FDs that are long closed, or other ones under their numbers. It also
takes the FDs as its own, by their numbers, which is only sound if nothing else in the process
owns them already, as something does that took them before.

### `Notifier`: the notification socket, private

This is busd's `Notifier` with `zoter::Result` in place of `io::Result`:
`from_env() -> zoter::Result<Option<Self>>`, `new(address)`, `notify(&str)`,
`store(name, &[BorrowedFd])`, `remove(name)` and `barrier(Duration)`. `store` always sends
`FDPOLL=0`, so that systemd doesn't close a stored socket whose peer hung up before the next
instance read what the peer sent.

It is private to the crate: a `Store` tells systemd everything that a restart takes, so a service
never sends a notification itself, and needs to know of none.

### `Store`: the store of the service, under a key

```rust
/// The store of the service, for handing it over to its next instance under `key`.
///
/// It keeps a few FDs open from its creation on, which it gives up for those that storing a
/// hand-over opens, so that storing can't fail for want of FDs, however many the service has open
/// by then.
#[derive(Debug)]
pub struct Store { /* notifier, key, $FDSTORE, the reserved FDs */ }

impl Store {
    /// The store that systemd keeps for the service, which `$NOTIFY_SOCKET` reaches and which
    /// takes `$FDSTORE` FDs. It fails with `Error::NoManager` if `$NOTIFY_SOCKET` is unset or
    /// empty: systemd takes no notifications from the process, as when it doesn't run it. It
    /// fails with `Error::NoStore` if `$FDSTORE` is unset or not a number, and with
    /// `Error::StoreTooSmall` if it is less than 2 (the state memfd and a queue socket). Given
    /// `passed`, what systemd passed the service, it fails with `Error::NoSocket` if that was
    /// created with nothing but what is stored under the key, if that. A service whose clients
    /// wait in a bus, such as a D-Bus service, passes `None`, which skips the check (decision 12).
    pub fn from_env(key: &str, passed: Option<&Passed>) -> zoter::Result<Self>;
    /// Take over from the previous instance: take the FDs stored under the key out of `passed`,
    /// remove them from the store, and read the whole hand-over that they hold, if any. It fails
    /// with `Error::Io` of `EMFILE` if the FDs don't fit under the process's soft limit of open
    /// FDs. It fails with `Error::InvalidHandover` if FDs of the state or of an item are missing
    /// for another reason. Whatever comes of it, it tells systemd that the service has started.
    pub fn take_over(&mut self, passed: &mut Passed) -> zoter::Result<Option<Restored>>;
    /// Hand over to the next instance: store `state`, and `items`, each under an id that the crate
    /// doesn't look at, so that the state can refer to it, for the next instance, and wait for
    /// systemd to have dealt with it.
    pub fn hand_over<S, I, T>(self, state: S, items: I) -> zoter::Result<Stored>
    where
        S: Save,
        I: IntoIterator<Item = (u64, T)>,
        T: Save;
}
```

`take_over` removes the FDs from the store before it looks at them, as busd does, so that a
hand-over that the next instance fails on, or crashes on, isn't found by the one after it.

The service found out whether it can hand over as it created the store, so it gives `hand_over`
all of the hand-over at once, once it stopped serving: its state and its items. Items of different
types go as `&dyn Save` or `Box<dyn Save>`.

`hand_over` either stores the state and every item, or fails. It fails with `Error::Unsaved` if the
state or an item can't be saved, or if its `save` fails. The error names the id of the item, and
it happens before anything is stored. It fails with `Error::StoreFull` if the FDs don't fit in the
store, and the message names `FileDescriptorStoreMax=`. It fails with the error of queueing or
storing the FDs. It makes no prediction about the next instance: otherwise the caller would have
to describe that instance's limit of open FDs, including FDs that it opens later. The `Stored`
that it returns tells what was stored:

```rust
#[derive(Debug)]
pub struct Stored { /* how many items and FDs were stored */ }
```

### `Restored`: what the previous instance handed over

```rust
/// What the previous instance handed over: its state, and its items, each with its record and
/// its FDs. The records are read in place, in a mapping of the memfd that goes with this.
#[derive(Debug)]
pub struct Restored { /* the mapped memfd, the table, the FDs */ }

impl Restored {
    pub fn state(&self) -> &[u8];
    pub fn take_state_fds(&mut self) -> Vec<OwnedFd>;
    /// The items, in the order that they were handed over.
    pub fn take_items(&mut self) -> impl Iterator<Item = RestoredItem<'_>>;
}

#[derive(Debug)]
pub struct RestoredItem<'r> {
    pub id: u64,
    pub record: &'r [u8],
    pub fds: Vec<OwnedFd>,
}

impl RestoredItem<'_> {
    /// Restore `T` from the record and the FDs, as `T::restore` does.
    pub fn restore<T: Restore>(self) -> Result<T, T::Error>;
}
```

### `raise_fd_limit`

```rust
/// Raise the soft limit of open FDs of the process to the hard one, and give the new soft limit,
/// `None` for none.
pub fn raise_fd_limit() -> zoter::Result<Option<u64>>;
```

The next instance takes the FDs of a hand-over out of the queue sockets under its soft limit, the
kernel closes those that don't fit, and `take_over` then fails with `EMFILE`, so it raises the
limit first. The hard limit, `LimitNOFILE=` of the service, bounds how many it can take.

### `Error`: what went wrong

```rust
/// The error type of the crate's API.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// An I/O error, including `EMFILE` when the FDs of a hand-over don't fit under the limit of
    /// open files.
    Io(io::Error),
    /// `$LISTEN_PID`, `$LISTEN_FDS`, `$LISTEN_FDNAMES` or `$NOTIFY_SOCKET` has an invalid value.
    Environment(String),
    /// A store key that zoter does not accept.
    InvalidName(String),
    /// No service manager takes notifications from the process.
    NoManager,
    /// systemd keeps no store for the service.
    NoStore,
    /// The store takes fewer FDs than any hand-over needs.
    StoreTooSmall { max: usize },
    /// The store has no room for the FDs of this hand-over.
    StoreFull,
    /// The state (`item` is `None`) or an item can't be saved, or its `Save::save` failed
    /// (`source` holds the error).
    Unsaved { item: Option<u64>, source: Option<Box<Error>> },
    /// A hand-over that this version cannot make sense of.
    InvalidHandover(String),
    /// A hand-over that a later version laid out.
    UnsupportedHandover(String),
    /// The service manager did not process the messages sent to it in time.
    TimedOut,
}

pub type Result<T> = std::result::Result<T, Error>;
```

The variants are the cases that a caller tells apart. `NoManager` is the case of a process that
systemd doesn't run, or takes no notifications from, which a service that also runs without
systemd goes on from. Some name a unit setting to change (`NoStore`, `StoreTooSmall`,
`StoreFull`). Some mean that the next instance starts afresh without the hand-over
(`InvalidHandover`, `UnsupportedHandover`). `Io` is the error that the system returned. If there
is a setting to change, the message names it. Each variant converts into an
`io::Error` of a matching kind (`InvalidData`, `InvalidInput`, `Unsupported`, `StorageFull` or
`TimedOut`), and `Io` converts into the wrapped error itself. So a service whose functions return
`io::Result` can use `?` on an `Error` too.

## What the store holds

The FDs of a hand-over are stored under names of the key: `<key>/state` for the memfd, and
`<key>/fds` for each queue socket. The key is 1 to 200 printable ASCII characters other than `:`
(as for any name of the store) and `/`. A name that starts with `<key>/` is the crate's, the
names of another version of the crate included: `take_over` removes all of them from the store,
and closes those that it doesn't know. The sockets of socket activation can't be mistaken for
them: their names are those of their units by default, and a unit name has no `/`.

Two keys keep two hand-overs apart, as of a service that hands over its D-Bus connection through
zbus and its Varlink connections through zlink: each takes two or more FDs of the store.

The memfd holds, little-endian, with offsets from its start:

```text
header   magic `zoter\0\0\0`, major version, length of the header, features that a reader must
         know, total length, number of items, number of FDs, where the record and the FDs of
         the state are
table    for each item: its id, where its record is (offset, length), and where its FDs are
         (index of the first, how many)
records  that of the state, then those of the items, each at an offset that is a multiple of 8
```

As for zbus's records: a reader refuses a later major version, skips the fields that a later minor
version adds at the end of the header, and refuses a record that needs a feature it doesn't know.
The memfd is written in place, through a shared mapping whose memory is allocated first
(`MADV_POPULATE_WRITE`), so that a lack of memory fails the hand-over rather than kill the
process, and sealed against writes and resizing. The next instance maps it private and
read-only, and gives the records out of the mapping.

The FDs of the state and of the items follow each other in one list, in order, each with its index
in it. The queue sockets hold them in datagrams of up to 253 (`SCM_MAX_FD`), each with the index of
its first FD, so the order of the queue sockets doesn't matter, and each takes some 70000 FDs with
the default size of its send buffer. The store keeps one FD of each open file description, while a
queue keeps each FD as it is, so two FDs of one file, such as one that a client sent twice, go to
the next instance as two. The memfd is stored first, then the queue sockets.

## When things fail

Creating the store:

- systemd takes no notifications from the process (`$NOTIFY_SOCKET` is unset or empty), as when
  it doesn't run it: `Store::from_env` fails with `Error::NoManager`.
- systemd takes notifications from the service, but keeps no store for it (`$FDSTORE` is unset or
  not a number): `Store::from_env` fails with `Error::NoStore`.
- The store takes fewer than 2 FDs: `Store::from_env` fails with `Error::StoreTooSmall`. One
  check judges the number, for it and for `testing::store` alike, so a `$FDSTORE` of 0, which
  systemd never sets, fails as a size of 0 does.
- systemd passed the service nothing but what is stored under the key, if that, so no socket of
  socket activation: `Store::from_env`, given what systemd passed, fails with `Error::NoSocket`,
  after the checks above. It goes by what `passed` was created with, whatever was taken out of it
  since, and counts a name under another key as a socket. Given `None`, it makes the other checks
  alone, in the same order.

If any of these checks fails, the service has no `Store`, so it neither takes over nor hands
over.

Taking over:

- No `<key>/state`: nothing was handed over (`Ok(None)`), and queue sockets without it are closed.
- A memfd that isn't a hand-over: `Error::InvalidHandover`. A memfd of a later major version:
  `Error::UnsupportedHandover`. In both cases every FD of the hand-over is closed, which
  disconnects the peers. The FDs are already out of the store.
- FDs that the kernel closed, such as those over the process's limit of open FDs: `Error::Io` of
  `EMFILE`, with a warning that names `LimitNOFILE=`. Every FD of the hand-over is closed.
- FDs of the state or of an item that are missing for another reason: `Error::InvalidHandover`.
  Every FD of the hand-over is closed.
- FDs that no item has: closed.
- systemd can't be told that the service has started: a warning. The service keeps what it took
  over.

Handing over:

- A state or an item that can't be saved, or whose `save` fails: `Error::Unsaved`. Nothing is
  stored.
- Creating, filling or storing the memfd fails: an error, and all of the hand-over is dropped.
- FDs that don't fit in the store (`FileDescriptorStoreMax=` too low): `Error::StoreFull`, with a
  message that names the setting. Queueing or storing the FDs fails: that error. What was stored
  up to then stays in the store. The next instance fails to take it over, and removes it.
- systemd takes longer than 5 s to process the messages: `Error::TimedOut`.

The warnings go through `tracing`, behind a default feature of the same name, as zbus and zruntime
have it; the counts are in `Stored`, and the errors say what failed, for the caller to log its own
way.

## Testing

Behind a `testing` feature, `zoter::testing::Manager` is busd's fake service manager, made
generic. It binds a notification socket and serves it on a thread of its own, keeping the store as
systemd does (one FD of each open file description, `FDSTOREREMOVE`, closing the pipe of a
`BARRIER`), and records the other states. It holds the sockets of socket activation that the test
gives it, under their names, and starts a service as systemd does: `Manager::command(program)`
gives a `std::process::Command` with `$NOTIFY_SOCKET`, `$FDSTORE`, `$LISTEN_FDS` and
`$LISTEN_FDNAMES` set, the passed FDs from 3 on, and `$LISTEN_PID` set to the PID of the service.
It leaves `$FDSTORE` unset for a store that takes no FDs, as systemd does.
For a service that runs in the test process, `testing::store` gives the store that
`Store::from_env` would, out of `Manager::notify_socket` and `Manager::store_max`, and
`Manager::passed` gives what `Passed::from_env` would. Tests wait for a state
(`wait_for("READY=1", timeout)`), wait for the manager to have dealt with what a service sent
(`barrier(timeout)`), look at the store, and empty it, as a stop does. busd and zlink test their
restarts with it. They build the crate as a dependency, as its own integration test and benchmark
do, where `cfg(test)` is off: hence a feature.

It calls `dup2` onto FDs that the child doesn't own yet, and `kcmp(2)`, to tell FDs of one open
file description apart as systemd does, through `libc`, as the crate makes all the system calls that
std and zocket don't make.

## Platform, MSRV, dependencies

- Linux only, where systemd is: elsewhere the crate is empty, and its users depend on it under
  `[target.'cfg(target_os = "linux")'.dependencies]`. zlink-core, which builds for `no_std`,
  depends on it in its `std` layer only.
- Edition 2024, MSRV 1.88, which zlink has (busd and zbus have 1.89).
- `libc`, for the system calls that std and zocket don't make, and `zocket`, which passes FDs over
  sockets, on Linux; `tracing` (optional, default).
- License: MIT, as the other z-galaxy crates.

## The other crates

Until their next releases, zbus, zlink and busd depend on the crate through git, all with the same
reference (`branch = "main"`, as busd depends on zbus already), so that Cargo resolves one copy of
it, and the impls of zbus and zlink are of the traits that busd and the services use. The crate
lands first; zbus and busd then follow, in that order, and zlink alongside them.

### zbus

- What the `handover` feature adds goes from every unix target (z-galaxy/zbus@f738dfc) to Linux
  only. A hand-over has one use, a restart through the store, and its one user, busd, hands over
  on Linux only, the hand-over within one process (`Bus::hand_over`, then `Bus::take_over`)
  included, and so do its tests. The feature still builds everywhere, and adds nothing outside
  Linux, as it adds nothing outside unix today. Restarts on other platforms, should they come,
  would widen it again, with the crate.
- `connection::Handover` implements `zoter::Save` and `zoter::Restore`, which take the place
  of its own `saved_len`, `save`, `fds` and `restore`, so that it has one API for its record. The
  feature depends on the crate. `MessageStream::hand_over`, `Builder::take_over` and
  `Connection::prepare_hand_over` stay as they are, but for the platforms: they are about D-Bus.
- D-Bus services: on 9 Nov 2026, when this was written, only a connection whose messages all went
  through the stream of `Builder::build_message_stream` could be handed over, which suited a bus,
  but not a service with an object server and proxies. Since zbus 6.4.0 (20 Nov 2026), zbus hands
  such a service over too, through `Connection::hand_over`: the object server stops dispatching
  method calls, those under way are answered, and the connection is taken apart, with the calls
  not yet dispatched among its messages. What becomes of the names and the match rules that the
  bus keeps for the connection is zbus's to say, in the docs of its `connection::handover` module,
  under "What a bus keeps"
  (https://docs.rs/zbus/latest/zbus/connection/handover/index.html#what-a-bus-keeps). A D-Bus
  service has no socket unit, so it passes `Store::from_env` `None` (decision 12). Up to zbus 6.7,
  the method handed the connection back (`Connection::hand_over(self) -> Result<Handover>`), for
  the service to store as an item of its hand-over, with its own state. For zbus 6.8.0,
  z-galaxy/zbus#2230 (16 Dec 2026) has zbus store it itself, given the store
  (`Connection::hand_over(self, store) -> Result<Stored>`, and `MessageStream::hand_over`
  likewise), with the states of the service's interfaces in its record, and has
  `Builder::take_over` go on from what the store kept, so `connection::Handover` is zbus's own.

### zlink

With a feature on Linux, with `std`, as the hand-over of zbus is:

- `zlink_core::connection::Handover`, implementing `zoter::Save` and `zoter::Restore`: the
  socket, what was read and not received yet, with its FDs (`ReadConnection::into_read_half`
  takes that out already), and what was enqueued and not written yet, with its FDs, in a record
  of zlink's own.
- `Connection::hand_over(self) -> Result<Handover>`, for a connection between calls, and
  `Connection::take_over(handover)`, which needs the socket made from an FD, which the runtime
  crates' sockets do (`Stream: TryFrom<std::os::unix::net::UnixStream>`). A peer that doesn't read
  holds a flush up, so `WriteConnection` keeps what a write cut off in the middle left, for the
  hand-over to take, as zbus does.
- `Server::run_until(self, stop) -> Result<Stopped<..>>`: once `stop` resolves, the server takes
  no more connections or calls, answers the calls under way, and gives back its listener, its
  service and its connections, which are between calls. That is also the graceful shutdown of
  z-galaxy/zlink#83: drop what it gives back. A connection whose replies still stream (`more`),
  or that was upgraded, is closed, as nothing generic hands those over; a later version can let a
  service hand them over. `Server` gets a way to serve connections that were taken over along
  with those it accepts.
- A service hands its connections over as items of its hand-over (`Store::hand_over`), under
  their ids, and its own state its own way: `Stopped` gives the service back for that.

### busd

- `src/systemd.rs` goes: busd uses `zoter::{Passed, Store}`.
- `src/bus/systemd.rs` keeps the bus's side: `Bus::for_systemd` takes over through
  `Store::take_over`, decodes its state, restores each client's connection with
  `RestoredItem::restore::<connection::Handover>`, by id, and listens on the one socket of socket
  activation left in `Passed`. `Bus::hand_over_to_systemd` keeps busd's own rule (no hand-over
  without socket activation) and timeout, and stores each client's `connection::Handover` under
  its id, through `Store::hand_over`. `queue`, `take_queued`, `take_fds`, `bytes_at`, `Reserve`,
  `StoredFds` and their constants go to the crate, and `fit` goes. Its module docs keep what is
  the bus's, and point to the crate's for the rest.
- The state loses `Stored` (where each record and its FDs are), which the crate's table says now,
  and its version goes to 2. The stored names become `busd/state` and `busd/fds`.
- The in-process hand-over (`Bus::hand_over`, then `Bus::take_over`), which the tests and the
  benchmark use without systemd, stays as it is: it hands Rust values over, with no memfd.
- `tests/fdstore.rs` uses `zoter::testing::Manager` rather than a fake of its own. The benchmark
  keeps a fake systemd of its own, and creates its stores with `zoter::testing::store`.
- `raise_fd_limit` stays in busd, which runs on macOS too and caps the limit there.

## Name

`zoter`, never capitalized, as zbus isn't: after Soter, the Greek daimon of safety, preservation,
and deliverance from harm, which is what it gives the clients of a service as the service
restarts. It is free on crates.io, and its repository is `z-galaxy/zoter`.

## Decisions

1. `Passed::from_env` is `unsafe`, as it removes the variables, rather than leave them and stop a
   second take with a static flag.
2. zbus's hand-over becomes Linux-only, as zlink's is, and the traits `Save` and `Restore` replace
   zbus's own methods of `connection::Handover`.
3. The fake service manager is in the crate, behind `testing`, rather than in a crate of its own.
4. The memfd and queue-socket helpers are private: the hand-over is what services need.
5. Stored names: `<key>/state` and `<key>/fds`.
6. Warnings go through `tracing`, a default feature.
7. zlink closes the connections whose replies stream, and the upgraded ones, as it hands over,
   rather than wait for them: a later version can let a service hand them over.
8. A hand-over is stored whole or `Store::hand_over` fails, and taken over whole or
   `Store::take_over` fails. The first version fitted the items under the limit of open FDs of the
   next instance, with the FDs that each would open there and those to keep spare described by the
   caller (`set_extra_fds_per_item`, `set_spare_fds`, `Store::set_fd_limit`), and left out what
   didn't fit, couldn't be saved or was missing (`Stored::left_out`, `LeftOut`,
   `Restored::left_out`). That went: a caller can't well describe FDs that it opens later, and
   clients that are dropped silently are a footgun, where an error says which setting to raise.
9. The hand-over goes through the `Store` itself (`Store::hand_over`). The first version had
   `Store::handover` start a `Handover`, before the service stopped serving, so that the service
   found out first if it couldn't hand over. Creating the `Store` tells that now, which left
   `Handover` nothing to do, so it went.
10. `Store::take_over` tells systemd that the service has started (`READY=1`), whatever comes of
    the take-over, so that a service tells systemd nothing itself. The first version left that to
    the service, through the notifier of its store. Taking over comes before the service serves,
    which socket activation makes up for: the clients wait in sockets that systemd keeps. A
    service that binds a socket of its own after it took over has started, for systemd, a moment
    before it listens.
11. `Notifier` is private. The first version had it in the API, for a service to tell systemd that
    it's ready, among other things, and to store file descriptors of its own. `Store::take_over`
    tells the former now, and nothing called for the rest. `Store::new`, which took a `Notifier`,
    went with it: only tests and benchmarks created a `Store` that way, so `testing::store` does
    it for them, from the address of the notification socket. Tests wait for the fake manager
    with `Manager::barrier` in place of `Manager::notifier`.
12. `Store::from_env`, given what systemd passed, needs socket activation (`Error::NoSocket`).
    `READY=1` is sent at take-over, which is before the service listens unless systemd holds its
    socket, so that the units ordered after the service, and its `ExecStartPost=`, would otherwise
    find no socket to connect to. A readiness call of the service's own, to send `READY=1` once it
    listens, was decided against: it is one more thing for a service to call in the right order,
    and it exposes the notification, which decision 11 keeps private. The service unit needs
    `Requires=` on the socket unit, as systemd.socket(5) says: "No implicit WantedBy= or
    RequiredBy= dependency from the socket to the service is added. This means that the service may
    be started without the socket".

    A D-Bus service has no socket unit, as it connects to a bus, which its clients send their calls
    to it through, so zoter 0.2's `Store::from_env`, which always checked for a socket, refused it a
    store. From 0.3 on, `Store::from_env` takes what systemd passed as an `Option`, and gives a
    D-Bus service, which passes `None`, a store without the check. A second constructor without the
    check was weighed, and gave way to the one constructor, so that a service has one way to create
    its store, and says in that call whether its clients wait for it in a socket. That costs a minor
    version of zoter, which is at 0.x, and a change to the services that create a store, which pass
    `Some(&passed)` where they passed `&passed`. On a restart, the next instance of a D-Bus service
    goes on with the connection of the previous one, and so with its names, and the calls that come
    meanwhile wait in that connection. On a start afresh, `READY=1` comes before it has its name, so
    bus activation takes the place of the socket unit: a D-Bus service file whose `SystemdService=`
    names the unit lets the bus hold the calls to the name until the service has it, but for those
    that ask it not to start a service (`NO_AUTO_START`), which fail meanwhile. The unit is of
    `Type=notify`: systemd takes a unit of `Type=dbus` for started only once its name changes owner,
    which no restart through the store makes it do. A readiness call stays decided against, for the
    reasons above, and `from_env` keeps its check for the services that pass it what systemd passed
    them, which guards those that have a socket of their own.

## The plan

1. This repository: the scaffolding, from zruntime (CI, release-plz, commitlint, git hooks,
   rustfmt, editorconfig, codespell, renovate, AGENTS.md and CLAUDE.md, CONTRIBUTING.md,
   SECURITY.md, the license, the README); then `Save` and `Restore`; then `Passed` and `Notifier`,
   moved from busd with their tests; then the memfd, the queue sockets, `Store` and `Restored`;
   then `testing`, and an example service that restarts with its clients, which the tests run
   under the fake manager.
2. zbus: the hand-over becomes Linux-only, and `connection::Handover` implements the traits, in
   place of its own methods.
3. busd: on the crate and on zbus's impls.
4. zlink: the hand-over of a connection, then `Server::run_until` and serving the connections that
   were taken over.
5. zbus: the hand-over of a D-Bus service's connection, with its object server, names and match
   rules, after a design of its own.
