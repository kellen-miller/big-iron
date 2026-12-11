//! A user-space Ethernet hub on a Unix stream socket, so virtual machines share one network
//! segment without administrator rights. Each QEMU process connects once with
//! `-netdev stream,addr.type=unix` and exchanges frames as a 4-byte big-endian length followed by
//! that many bytes. The hub copies every frame it receives to every other connection, unchanged.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};

/// The longest frame a connection may send. A longer length means the stream is corrupt.
const MAX_FRAME: usize = 65_535;

/// How often the listener checks whether the hub is stopping.
const ACCEPT_POLL: Duration = Duration::from_millis(50);

/// A running hub. Dropping it stops accepting, closes every connection and removes the socket
/// file.
pub(crate) struct Hub {
    socket: PathBuf,
    stopping: Arc<AtomicBool>,
    listener: Option<JoinHandle<()>>,
}

/// One connected client.
struct Peer {
    id: u64,
    stream: UnixStream,
}

/// The connections every reader forwards to.
type Peers = Arc<Mutex<Vec<Peer>>>;

impl Hub {
    /// Listens on `socket`, replacing a stale socket file, and starts the listener thread.
    ///
    /// # Errors
    ///
    /// Fails when a stale file cannot be removed or the socket cannot be bound.
    pub(crate) fn start(socket: &Path) -> Result<Hub> {
        match fs::remove_file(socket) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot remove stale {}", socket.display()));
            }
        }

        let listener = UnixListener::bind(socket)
            .with_context(|| format!("cannot listen on {}", socket.display()))?;
        // Non-blocking so the listener thread notices `stopping` without a wake-up connection.
        listener
            .set_nonblocking(true)
            .context("cannot make the hub listener non-blocking")?;

        let stopping = Arc::new(AtomicBool::new(false));
        let listener = thread::Builder::new()
            .name("hub-listener".to_owned())
            .spawn({
                let stopping = Arc::clone(&stopping);
                move || listen(&listener, &stopping)
            })
            .context("cannot start the hub listener thread")?;

        Ok(Hub {
            socket: socket.to_owned(),
            stopping,
            listener: Some(listener),
        })
    }

    /// The socket path clients connect to.
    pub(crate) fn socket(&self) -> &Path {
        &self.socket
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Relaxed);
        if let Some(listener) = self.listener.take()
            && listener.join().is_err()
        {
            eprintln!("hub: the listener thread panicked");
        }

        if let Err(error) = fs::remove_file(&self.socket)
            && error.kind() != ErrorKind::NotFound
        {
            eprintln!("hub: cannot remove {}: {error}", self.socket.display());
        }
    }
}

/// Accepts connections until `stopping` is set, starting one reader thread per connection, then
/// closes every connection and waits for the readers to finish.
fn listen(listener: &UnixListener, stopping: &AtomicBool) {
    let peers: Peers = Arc::default();
    let mut readers = Vec::new();
    let mut next_id = 0_u64;
    while !stopping.load(Ordering::Relaxed) {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                thread::sleep(ACCEPT_POLL);
                continue;
            }
            Err(error) => {
                eprintln!("hub: accept failed: {error}");
                thread::sleep(ACCEPT_POLL);
                continue;
            }
        };

        next_id += 1;
        if let Some(reader) = attach(stream, next_id, &peers) {
            readers.push(reader);
        }
    }

    // Shutting a socket down wakes its reader's blocked read with end of stream.
    for peer in lock(&peers).drain(..) {
        close(&peer);
    }

    for reader in readers {
        if reader.join().is_err() {
            eprintln!("hub: a reader thread panicked");
        }
    }
}

/// Adds an accepted connection to `peers` as connection `id` and starts its reader thread, which
/// is returned. A connection that cannot be set up, or whose reader cannot start, is dropped and
/// reported, and there is no reader.
fn attach(stream: UnixStream, id: u64, peers: &Peers) -> Option<thread::JoinHandle<()>> {
    // An accepted socket inherits non-blocking mode on some platforms; readers block.
    let reader_stream = match stream
        .set_nonblocking(false)
        .and_then(|()| stream.try_clone())
    {
        Ok(reader_stream) => reader_stream,
        Err(error) => {
            eprintln!("hub: cannot set up connection {id}: {error}");
            return None;
        }
    };
    lock(peers).push(Peer { id, stream });
    let spawned = thread::Builder::new()
        .name(format!("hub-reader-{id}"))
        .spawn({
            let peers = Arc::clone(peers);
            move || forward_frames(id, reader_stream, &peers)
        });
    match spawned {
        Ok(reader) => Some(reader),
        Err(error) => {
            eprintln!("hub: cannot start a reader for connection {id}: {error}");
            drop_peer(&mut lock(peers), id);
            None
        }
    }
}

/// Reads frames from connection `id` and writes each one to every other connection until the
/// connection closes, fails, or sends a frame longer than [`MAX_FRAME`]. A connection that
/// cannot be written to is closed and dropped.
fn forward_frames(id: u64, mut stream: UnixStream, peers: &Mutex<Vec<Peer>>) {
    let reason = loop {
        let mut header = [0_u8; 4];
        if let Err(error) = stream.read_exact(&mut header) {
            break format!("read failed: {error}");
        }

        let length = u32::from_be_bytes(header) as usize;
        if length > MAX_FRAME {
            break format!("frame of {length} bytes is too long; the stream is corrupt");
        }

        // Header and body go out in one write so no other frame can land between them.
        let mut frame = vec![0_u8; 4 + length];
        frame[..4].copy_from_slice(&header);
        if let Err(error) = stream.read_exact(&mut frame[4..]) {
            break format!("read failed mid-frame: {error}");
        }

        lock(peers).retain(|peer| {
            if peer.id == id {
                return true;
            }

            match (&peer.stream).write_all(&frame) {
                Ok(()) => true,
                Err(error) => {
                    eprintln!(
                        "hub: dropping connection {}: write failed: {error}",
                        peer.id
                    );
                    close(peer);
                    false
                }
            }
        });
    };

    // A connection the hub already closed was removed by whoever closed it.
    let mut peers = lock(peers);
    if peers.iter().any(|peer| peer.id == id) {
        eprintln!("hub: dropping connection {id}: {reason}");
        drop_peer(&mut peers, id);
    }
}

/// Closes connection `id` and removes it from `peers`.
fn drop_peer(peers: &mut Vec<Peer>, id: u64) {
    peers.retain(|peer| {
        if peer.id == id {
            close(peer);
        }

        peer.id != id
    });
}

/// Shuts a connection down in both directions. The socket may already be closed by the client,
/// which is the state this asks for anyway, so a failure is ignored.
fn close(peer: &Peer) {
    if let Err(error) = peer.stream.shutdown(Shutdown::Both)
        && error.kind() != ErrorKind::NotConnected
    {
        eprintln!("hub: cannot shut down connection {}: {error}", peer.id);
    }
}

/// Locks the connection list. A reader that panicked leaves the list consistent, so a poisoned
/// lock is still usable.
fn lock(peers: &Mutex<Vec<Peer>>) -> MutexGuard<'_, Vec<Peer>> {
    peers.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Duration;

    use super::Hub;

    /// How long a client waits for a frame before the test fails.
    const READ_LIMIT: Duration = Duration::from_secs(5);

    /// How long a client waits to prove nothing arrives.
    const QUIET_LIMIT: Duration = Duration::from_millis(300);

    fn socket_path(name: &str) -> PathBuf {
        // Unix socket paths are limited to about 100 bytes, so not under target/.
        std::env::temp_dir().join(format!("big-iron-{name}-{}.sock", std::process::id()))
    }

    fn connect(hub: &Hub) -> UnixStream {
        let client = UnixStream::connect(hub.socket()).unwrap();
        client.set_read_timeout(Some(READ_LIMIT)).unwrap();
        client
    }

    fn framed(payload: &[u8]) -> Vec<u8> {
        let mut frame = u32::try_from(payload.len()).unwrap().to_be_bytes().to_vec();
        frame.extend_from_slice(payload);
        frame
    }

    fn read_frame(client: &mut UnixStream, expected_length: usize) -> Vec<u8> {
        let mut frame = vec![0_u8; expected_length];
        client.read_exact(&mut frame).unwrap();
        frame
    }

    fn assert_quiet(client: &mut UnixStream) {
        client.set_read_timeout(Some(QUIET_LIMIT)).unwrap();
        let mut byte = [0_u8; 1];
        let error = client.read(&mut byte).unwrap_err();
        assert!(
            matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut),
            "unexpected read result: {error}"
        );
        client.set_read_timeout(Some(READ_LIMIT)).unwrap();
    }

    /// The hub registers a connection on its listener thread, so a frame sent right after
    /// connecting could miss a client that is not registered yet.
    fn wait_for_registration() {
        thread::sleep(Duration::from_millis(300));
    }

    #[test]
    fn forwards_frames_to_every_other_connection() {
        let socket = socket_path("hub-test");
        let hub = Hub::start(&socket).unwrap();
        let mut first = connect(&hub);
        let mut second = connect(&hub);
        let mut third = connect(&hub);
        wait_for_registration();

        // One frame from the first client reaches the other two, and not the sender.
        let frame = framed(b"an ethernet frame");
        first.write_all(&frame).unwrap();
        assert_eq!(read_frame(&mut second, frame.len()), frame);
        assert_eq!(read_frame(&mut third, frame.len()), frame);
        assert_quiet(&mut first);

        // Closing one client does not disturb the other two.
        drop(first);
        let reply = framed(b"a reply");
        third.write_all(&reply).unwrap();
        assert_eq!(read_frame(&mut second, reply.len()), reply);
        assert_quiet(&mut third);

        // A frame split across two writes arrives whole.
        let split = framed(&[0xab; 1_500]);
        second.write_all(&split[..700]).unwrap();
        thread::sleep(Duration::from_millis(100));
        second.write_all(&split[700..]).unwrap();
        assert_eq!(read_frame(&mut third, split.len()), split);
        assert_quiet(&mut second);

        drop(hub);
        assert!(!socket.exists(), "the socket file outlived the hub");
    }

    #[test]
    fn drops_a_connection_that_sends_an_oversized_frame() {
        let socket = socket_path("hub-oversize-test");
        let hub = Hub::start(&socket).unwrap();
        let mut corrupt = connect(&hub);
        let mut healthy = connect(&hub);
        let mut other = connect(&hub);
        wait_for_registration();

        corrupt.write_all(&65_536_u32.to_be_bytes()).unwrap();
        let mut byte = [0_u8; 1];
        assert_eq!(
            corrupt.read(&mut byte).unwrap(),
            0,
            "the hub kept the connection"
        );

        let frame = framed(b"still works");
        healthy.write_all(&frame).unwrap();
        assert_eq!(read_frame(&mut other, frame.len()), frame);
    }
}
