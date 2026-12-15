//! The encrypted exchange between two devices: the channel, the hello, and one sync each way.

use std::collections::HashSet;
use std::io::{Error, ErrorKind, Read, Result as Io, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use chacha20poly1305::aead::Aead;
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::board::{Batch, Board, Taken, Want};
use crate::key::SyncKey;

pub const MAGIC: &[u8; 8] = b"OBDSYNC1";
/// Bump when a message changes: devices on different versions say to update instead of syncing.
const PROTOCOL: u32 = 1;
/// The largest message before the other device has proven it has the key, and after.
const HELLO_FRAME: usize = 4 << 10;
const MAX_FRAME: usize = 16 << 20;
/// A batch goes in pieces, so one long note doesn't need one long message.
const PIECE: usize = 4 << 20;
const MAX_BATCH: usize = 256 << 20;
const HANDSHAKE: Duration = Duration::from_secs(10);
const MESSAGE_TIME: Duration = Duration::from_secs(60);

/// An encrypted connection. Each message is a length and a sealed body; a wrong key fails the
/// first one. Until the other side proves it has the key, messages are small and everything must
/// finish within `HANDSHAKE`, so a stranger that trickles bytes is cut off.
pub struct Channel {
    stream: TcpStream,
    send: ChaCha20Poly1305,
    recv: ChaCha20Poly1305,
    sent: u64,
    received: u64,
    deadline: Instant,
    trusted: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Hello {
    pub device: String,
    pub name: String,
    protocol: u32,
    /// OpenBoard's export format: what its change lines may hold.
    format: i64,
    /// Random for each run, to tell a copy of this board on another device from this one itself.
    run: String,
}

impl Hello {
    pub fn new(board: &Board, name: &str, run: &str) -> Self {
        let (device, name, run) = (board.device.clone(), name.into(), run.into());
        Self { device, name, run, protocol: PROTOCOL, format: board.format }
    }

    /// Why these two can't sync, to show beside the other device's name.
    pub fn problem(&self, me: &Hello) -> Option<String> {
        let older = |theirs_is_newer| if theirs_is_newer { "this device" } else { &self.name };
        if self.device == me.device {
            Some("Its board is a copy of this one, with the same device id. See the README.".into())
        } else if self.protocol != me.protocol {
            Some(format!("Update Local Network Sync on {}.", older(self.protocol > me.protocol)))
        } else if self.format != me.format {
            Some(format!("Update OpenBoard on {}.", older(self.format > me.format)))
        } else {
            None
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Pieces {
    bytes: usize,
}

fn other(message: &str) -> Error {
    Error::other(message)
}

fn nonce(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    nonce
}

fn time_left(deadline: Instant) -> Io<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() { Err(Error::new(ErrorKind::TimedOut, "took too long")) } else { Ok(left) }
}

/// Fills `buf` before `deadline`, however slowly the bytes come.
pub fn read_by(stream: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> Io<()> {
    let mut filled = 0;
    while filled < buf.len() {
        stream.set_read_timeout(Some(time_left(deadline)?))?;
        match stream.read(&mut buf[filled..]) {
            Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
            Ok(n) => filled += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub fn write_by(stream: &mut TcpStream, mut buf: &[u8], deadline: Instant) -> Io<()> {
    while !buf.is_empty() {
        stream.set_write_timeout(Some(time_left(deadline)?))?;
        match stream.write(buf) {
            Ok(0) => return Err(ErrorKind::WriteZero.into()),
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Channel {
    /// For pairing, where the two devices made the keys themselves. Messages stay small.
    pub fn with_keys(stream: TcpStream, send: ChaCha20Poly1305, recv: ChaCha20Poly1305) -> Self {
        Self { stream, send, recv, sent: 0, received: 0, deadline: Instant::now(), trusted: false }
    }

    /// How long the next messages may take.
    pub fn allow(&mut self, time: Duration) {
        self.deadline = Instant::now() + time;
    }

    /// Each side sends 16 random bytes; with the shared key they make this connection's two keys.
    fn open(mut stream: TcpStream, key: &SyncKey, calling: bool) -> Io<Self> {
        let deadline = Instant::now() + HANDSHAKE;
        let (mut mine, mut theirs) = ([0u8; 24], [0u8; 24]);
        mine[..8].copy_from_slice(MAGIC);
        getrandom::fill(&mut mine[8..]).map_err(|e| other(&e.to_string()))?;
        if calling {
            write_by(&mut stream, &mine, deadline)?;
        }
        read_by(&mut stream, &mut theirs, deadline)?;
        if theirs[..8] != *MAGIC {
            return Err(other("not Local Network Sync"));
        }
        if !calling {
            write_by(&mut stream, &mine, deadline)?;
        }
        let (client, server) = if calling { (&mine[8..], &theirs[8..]) } else { (&theirs[8..], &mine[8..]) };
        let up = key.session_key(b"device-sync up", client, server);
        let down = key.session_key(b"device-sync down", client, server);
        let (send, recv) = if calling { (up, down) } else { (down, up) };
        Ok(Self { stream, send, recv, sent: 0, received: 0, deadline, trusted: false })
    }

    /// Whether both ends are this device: this very run, or Test Connection reaching the run that's on.
    /// A copy of the board on another computer has the same device id, but calls from elsewhere.
    fn reached_myself(&self, me: &Hello, them: &Hello) -> bool {
        let ends = (self.stream.local_addr(), self.stream.peer_addr());
        let here = matches!(ends, (Ok(local), Ok(peer)) if local.ip() == peer.ip());
        them.run == me.run || (here && them.device == me.device)
    }

    fn start_message(&mut self) {
        if self.trusted {
            self.deadline = Instant::now() + MESSAGE_TIME;
        }
    }

    fn write_raw(&mut self, body: &[u8]) -> Io<()> {
        self.start_message();
        let sealed =
            self.send.encrypt(Nonce::from_slice(&nonce(self.sent)), body).map_err(|_| other("could not encrypt"))?;
        self.sent += 1;
        let mut frame = (sealed.len() as u32).to_be_bytes().to_vec();
        frame.extend_from_slice(&sealed);
        write_by(&mut self.stream, &frame, self.deadline)
    }

    fn read_raw(&mut self) -> Io<Vec<u8>> {
        self.start_message();
        let mut length = [0u8; 4];
        read_by(&mut self.stream, &mut length, self.deadline)?;
        let length = u32::from_be_bytes(length) as usize;
        if length > if self.trusted { MAX_FRAME } else { HELLO_FRAME } {
            return Err(other("message too large"));
        }
        let mut sealed = vec![0u8; length];
        read_by(&mut self.stream, &mut sealed, self.deadline)?;
        let body = self.recv.decrypt(Nonce::from_slice(&nonce(self.received)), sealed.as_slice());
        self.received += 1;
        body.map_err(|_| other("a different sync key"))
    }

    pub fn write<T: Serialize>(&mut self, message: &T) -> Io<()> {
        self.write_raw(&serde_json::to_vec(message)?)
    }

    pub fn read<T: DeserializeOwned>(&mut self) -> Io<T> {
        Ok(serde_json::from_slice(&self.read_raw()?)?)
    }

    fn write_batch(&mut self, batch: &Batch) -> Io<()> {
        let body = serde_json::to_vec(batch)?;
        if body.len() > MAX_BATCH {
            return Err(other("too much to send at once"));
        }
        self.write(&Pieces { bytes: body.len() })?;
        body.chunks(PIECE).try_for_each(|piece| self.write_raw(piece))
    }

    fn read_batch(&mut self) -> Io<Batch> {
        let Pieces { bytes } = self.read()?;
        if bytes > MAX_BATCH {
            return Err(other("too much at once"));
        }
        let mut body = Vec::new();
        while body.len() < bytes {
            let piece = self.read_raw()?;
            if piece.is_empty() || body.len() + piece.len() > bytes {
                return Err(other("not what was announced"));
            }
            body.extend(piece);
        }
        Ok(serde_json::from_slice(&body)?)
    }
}

/// Why an exchange failed, with the other device's hello once it arrived.
#[derive(Debug)]
pub struct Failure {
    pub them: Option<Hello>,
    pub error: String,
    pub kind: Option<i32>,
}

impl Failure {
    fn early(error: Error) -> Self {
        Self { them: None, kind: error.raw_os_error(), error: error.to_string() }
    }
}

#[derive(Debug)]
pub enum Outcome {
    Synced(Hello, Taken),
    AlreadyDone,
    Myself,
}

/// Calls the device at `address` and syncs both ways, unless it's one of the `done`.
pub fn call(
    board: &Board,
    key: &SyncKey,
    me: &Hello,
    address: SocketAddr,
    done: &HashSet<String>,
) -> Result<Outcome, Failure> {
    let stream = TcpStream::connect_timeout(&address, Duration::from_millis(1500)).map_err(Failure::early)?;
    let mut channel = Channel::open(stream, key, true).map_err(Failure::early)?;
    channel.write(me).map_err(Failure::early)?;
    let them: Hello = channel.read().map_err(Failure::early)?;
    if channel.reached_myself(me, &them) {
        return Ok(Outcome::Myself);
    }
    if done.contains(&them.device) {
        return Ok(Outcome::AlreadyDone);
    }
    exchange(board, me, them, channel, true)
}

/// Answers a device that called. Nothing is read from the board until it has proven it has the key.
pub fn answer(board: &Board, key: &SyncKey, me: &Hello, stream: TcpStream) -> Result<Outcome, Failure> {
    let mut channel = Channel::open(stream, key, false).map_err(Failure::early)?;
    let them: Hello = channel.read().map_err(Failure::early)?;
    channel.write(me).map_err(Failure::early)?;
    if channel.reached_myself(me, &them) {
        return Ok(Outcome::Myself);
    }
    exchange(board, me, them, channel, false)
}

fn exchange(board: &Board, me: &Hello, them: Hello, mut channel: Channel, calling: bool) -> Result<Outcome, Failure> {
    channel.trusted = true;
    let result = match them.problem(me) {
        Some(problem) => Err(problem),
        None => swap(board, &them.device, &mut channel, calling),
    };
    match result {
        Ok(None) => Ok(Outcome::AlreadyDone),
        Ok(Some(Taken { problem: Some(error), .. })) | Err(error) => {
            Err(Failure { them: Some(them), error, kind: None })
        }
        Ok(Some(taken)) => Ok(Outcome::Synced(them, taken)),
    }
}

/// Both ways at once. `None` when the caller hung up after the hello: it had reached this device at
/// another address just before.
fn swap(board: &Board, peer: &str, channel: &mut Channel, calling: bool) -> Result<Option<Taken>, String> {
    let failed = |e: Error| e.to_string();
    // The two sides never send a batch at the same time, so neither waits on a full connection.
    let theirs = if calling {
        channel.write(&board.want(peer)?).map_err(failed)?;
        let want: Want = channel.read().map_err(failed)?;
        channel.write_batch(&board.give(peer, want)?).map_err(failed)?;
        channel.read_batch().map_err(failed)?
    } else {
        let want: Want = match channel.read() {
            Err(error) if matches!(error.kind(), ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset) => {
                return Ok(None);
            }
            other => other.map_err(failed)?,
        };
        channel.write(&board.want(peer)?).map_err(failed)?;
        let theirs = channel.read_batch().map_err(failed)?;
        channel.write_batch(&board.give(peer, want)?).map_err(failed)?;
        theirs
    };
    board.take(peer, theirs).map(Some)
}
