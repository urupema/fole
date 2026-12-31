// SPDX-License-Identifier: BSD-3-Clause

//! Unix-socket transport: one request and one reply per connection.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, ErrorKind, Read, Write},
    net::Shutdown,
    os::fd::AsRawFd,
    os::unix::{
        fs::{FileTypeExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nix::sys::socket::{self, sockopt::PeerCredentials};

use super::{
    state_file::check_directory, Broker, BrokerError, Refusal, Reply, Request, MAX_REQUEST_BYTES,
};

/// How long one peer may take to send its whole request, and then to accept the reply.
const PEER_TIMEOUT: Duration = Duration::from_secs(2);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections served at once per UID, so that one UID cannot crowd out the others.
/// All UIDs without a role share one allowance.
const MAX_CONNECTIONS_PER_PEER: usize = 8;
const MAX_REPLY_BYTES: usize = 64 * 1024;

/// Serves a [`Broker`] on a socket path until dropped.
///
/// Dropping it waits for requests in progress. It leaves the dead socket file behind,
/// which the next server on this path replaces.
pub struct BrokerServer {
    listener: Arc<UnixListener>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl BrokerServer {
    /// Listens on `path`, whose directory must be writable by the broker's user only.
    ///
    /// Every local user who can reach the path may connect. Access is decided per
    /// request from the UID that the kernel recorded for the connection.
    pub fn start(broker: Arc<Broker>, path: PathBuf) -> Result<Self, BrokerError> {
        check_directory(&path)?;
        remove_dead_socket(&path)?;
        let listener = Arc::new(UnixListener::bind(&path)?);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::Builder::new().name("fole-broker".into()).spawn({
            let (listener, stop) = (Arc::clone(&listener), Arc::clone(&stop));
            move || accept(&broker, &listener, &stop)
        })?;
        Ok(Self {
            listener,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for BrokerServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wakes the blocked accept call.
        let _ = socket::shutdown(self.listener.as_raw_fd(), socket::Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn remove_dead_socket(path: &Path) -> Result<(), BrokerError> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.file_type().is_socket() => {
            return Err(io::Error::from(ErrorKind::AlreadyExists).into());
        }
        Ok(_) => {}
    }
    match UnixStream::connect(path) {
        Err(error) if error.kind() == ErrorKind::ConnectionRefused => Ok(fs::remove_file(path)?),
        Err(error) => Err(error.into()),
        Ok(_) => Err(BrokerError::AlreadyRunning),
    }
}

type Connections = Mutex<BTreeMap<Option<u32>, usize>>;

/// One counted connection of a peer.
struct Slot<'a> {
    connections: &'a Connections,
    peer: Option<u32>,
}

impl<'a> Slot<'a> {
    fn take(connections: &'a Connections, peer: Option<u32>) -> Option<Self> {
        let mut counts = connections.lock().unwrap_or_else(PoisonError::into_inner);
        let count = counts.entry(peer).or_default();
        if *count == MAX_CONNECTIONS_PER_PEER {
            return None;
        }
        *count += 1;
        Some(Self { connections, peer })
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        let mut counts = self
            .connections
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.peer) {
            *count -= 1;
        }
    }
}

fn accept(broker: &Broker, listener: &UnixListener, stop: &AtomicBool) {
    let connections = Connections::default();
    thread::scope(|scope| {
        while !stop.load(Ordering::SeqCst) {
            let Ok((stream, _)) = listener.accept() else {
                // For example out of descriptors. Do not spin until some are free.
                if !stop.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(50));
                }
                continue;
            };
            let Ok(uid) = peer_uid(&stream) else {
                continue;
            };
            let peer = broker.knows(uid).then_some(uid);
            let Some(slot) = Slot::take(&connections, peer) else {
                continue;
            };
            // If no thread can start, the connection closes without a reply.
            let _ = thread::Builder::new().spawn_scoped(scope, move || {
                let _slot = slot;
                serve(broker, stream, uid);
            });
        }
    });
}

fn serve(broker: &Broker, mut stream: UnixStream, uid: u32) {
    let request = read_to_end(&mut stream, PEER_TIMEOUT, MAX_REQUEST_BYTES);
    let result = if broker.knows(uid) {
        request
            .map_err(|_| Refusal::Malformed)
            .and_then(|bytes| Request::parse(&bytes))
            .and_then(|request| broker.handle(uid, &request))
    } else {
        Err(Refusal::Unauthorized)
    };
    // The change stands if the peer is gone. It retries with the same key or demand.
    let _ = stream
        .set_write_timeout(Some(PEER_TIMEOUT))
        .and_then(|()| stream.write_all(Reply::encode_result(&result).as_bytes()));
}

/// Reads until the peer ends its message, within one deadline for the whole message.
///
/// An overlong message is an error, but is read on for a while because closing a
/// socket with unread data would also discard the reply.
fn read_to_end(stream: &mut UnixStream, timeout: Duration, limit: usize) -> io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut message = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ErrorKind::TimedOut.into());
        }
        stream.set_read_timeout(Some(remaining))?;
        match stream.read(&mut buffer) {
            Ok(0) if message.len() > limit => return Err(ErrorKind::InvalidData.into()),
            Ok(0) => return Ok(message),
            Ok(_) if message.len() > 16 * limit => return Err(ErrorKind::InvalidData.into()),
            Ok(count) => message.extend_from_slice(&buffer[..count]),
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// The effective UID that the kernel recorded when the peer connected or listened.
fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    Ok(socket::getsockopt(stream, PeerCredentials)?.uid())
}

/// The client got no permission from the broker.
#[derive(Debug)]
pub enum ClientError {
    /// The request has no valid wire form. Nothing was sent.
    InvalidRequest,
    /// Another user listens on the socket. Nothing was sent.
    UntrustedBroker {
        /// The listener's UID.
        uid: u32,
    },
    /// The outcome is unknown. Repeat the same request, with the same key.
    Transport(io::Error),
    /// The reply is not a version 1 message. The outcome is unknown.
    InvalidReply,
    /// The broker refused the request.
    Refused(Refusal),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "device broker request failed: {self:?}")
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(error: io::Error) -> Self {
        Self::Transport(error)
    }
}

/// Sends requests to a broker, one connection each.
#[derive(Debug, Clone)]
pub struct BrokerClient {
    path: PathBuf,
    broker_uid: u32,
}

impl BrokerClient {
    /// `broker_uid` is the only user trusted to answer on `path`.
    pub fn new(path: PathBuf, broker_uid: u32) -> Self {
        Self { path, broker_uid }
    }

    /// Sends one request and waits for its reply. Only `Ok` permits anything.
    pub fn request(&self, request: &Request) -> Result<Reply, ClientError> {
        let message = request.encode();
        if Request::parse(message.as_bytes()).as_ref() != Ok(request) {
            return Err(ClientError::InvalidRequest);
        }
        let mut stream = UnixStream::connect(&self.path)?;
        let uid = peer_uid(&stream)?;
        if uid != self.broker_uid {
            return Err(ClientError::UntrustedBroker { uid });
        }
        stream.set_write_timeout(Some(CLIENT_TIMEOUT))?;
        stream.write_all(message.as_bytes())?;
        stream.shutdown(Shutdown::Write)?;
        let reply = read_to_end(&mut stream, CLIENT_TIMEOUT, MAX_REPLY_BYTES)?;
        Reply::parse_result(&reply)
            .ok_or(ClientError::InvalidReply)?
            .map_err(ClientError::Refused)
    }
}
