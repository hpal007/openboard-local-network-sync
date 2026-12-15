//! Pairing: two devices make sure they talk to each other and not to someone in between, then share
//! the key. Each shows the other with a six-digit code in a menu, and the person picks it on both
//! after seeing that the codes match.
//!
//! The caller commits to its half before it sees the other's, so nobody can steer the code: someone
//! in between gets one guess in a million for each pair of codes. `MAX_CODES` bounds how many codes
//! one run hands out, counting the ones a caller hung up on, so trying many doesn't help either.

use std::collections::{HashMap, HashSet};
use std::io::{Error, Result as Io};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use chacha20poly1305::aead::KeyInit;
use chacha20poly1305::{ChaCha20Poly1305, Key};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::wire::{Channel, read_by, write_by};

pub const MAGIC: &[u8; 8] = b"OBDPAIR1";
const HANDSHAKE: Duration = Duration::from_secs(10);
const MAX_HELLO: usize = 1 << 10;
/// Codes one run hands out before pairing needs turning off and on.
pub const MAX_CODES: usize = 10;

/// Who is pairing. The id is random for each run.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Who {
    pub id: String,
    pub name: String,
}

impl Who {
    /// A name fit for a menu: one short line, and no long numbers that could pass for a code.
    pub fn new(id: &str, name: &str) -> Self {
        let mut name: String =
            name.chars().filter(|c| c.is_alphanumeric() || " -_.,'’()&+".contains(*c)).take(40).collect();
        if name.chars().filter(|c| c.is_numeric()).count() > 4 {
            name.retain(|c| !c.is_numeric());
        }
        let name = name.trim();
        Self { id: id.chars().take(32).collect(), name: if name.is_empty() { "A device" } else { name }.into() }
    }
}

#[derive(Serialize, Deserialize)]
struct Commit {
    who: Who,
    hash: [u8; 32],
}

#[derive(Serialize, Deserialize)]
struct Half {
    public: [u8; 32],
    nonce: [u8; 32],
}

impl Half {
    fn new() -> Io<(StaticSecret, Self)> {
        let (mut secret, mut nonce) = ([0u8; 32], [0u8; 32]);
        for bytes in [&mut secret, &mut nonce] {
            getrandom::fill(bytes).map_err(|e| Error::other(e.to_string()))?;
        }
        let secret = StaticSecret::from(secret);
        let public = PublicKey::from(&secret).to_bytes();
        Ok((secret, Self { public, nonce }))
    }

    fn hash(&self) -> [u8; 32] {
        digest(&[b"openboard pairing commit", &self.public, &self.nonce])
    }
}

/// Hashes parts with their lengths, so no two lists of parts look alike.
fn digest(parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

fn send<T: Serialize>(stream: &mut TcpStream, message: &T, deadline: Instant) -> Io<()> {
    let body = serde_json::to_vec(message)?;
    write_by(stream, &[&(body.len() as u32).to_be_bytes()[..], &body].concat(), deadline)
}

fn receive<T: DeserializeOwned>(stream: &mut TcpStream, deadline: Instant) -> Io<T> {
    let mut length = [0u8; 4];
    read_by(stream, &mut length, deadline)?;
    let length = u32::from_be_bytes(length) as usize;
    if length > MAX_HELLO {
        return Err(Error::other("message too large"));
    }
    let mut body = vec![0u8; length];
    read_by(stream, &mut body, deadline)?;
    Ok(serde_json::from_slice(&body)?)
}

/// An encrypted connection to a device whose code the person hasn't checked yet.
pub struct Met {
    pub channel: Channel,
    pub them: Who,
    pub code: String,
}

impl std::fmt::Debug for Met {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Met({}, {})", self.them.name, self.code)
    }
}

pub fn call(mut stream: TcpStream, me: &Who) -> Io<Met> {
    let deadline = Instant::now() + HANDSHAKE;
    write_by(&mut stream, MAGIC, deadline)?;
    let (secret, mine) = Half::new()?;
    send(&mut stream, &Commit { who: me.clone(), hash: mine.hash() }, deadline)?;
    let them: Who = receive(&mut stream, deadline)?;
    let theirs: Half = receive(&mut stream, deadline)?;
    send(&mut stream, &mine, deadline)?;
    finish(stream, secret, [me, &them], [&mine, &theirs], true)
}

/// Answers after `welcome` agreed to this caller.
pub fn answer(mut stream: TcpStream, me: &Who, welcome: impl FnOnce(&Who) -> bool) -> Io<Met> {
    let deadline = Instant::now() + HANDSHAKE;
    read_by(&mut stream, &mut [0u8; 8], deadline)?;
    let Commit { who: them, hash } = receive(&mut stream, deadline)?;
    if !welcome(&them) {
        return Err(Error::other("not now"));
    }
    let (secret, mine) = Half::new()?;
    send(&mut stream, me, deadline)?;
    send(&mut stream, &mine, deadline)?;
    let theirs: Half = receive(&mut stream, deadline)?;
    if theirs.hash() != hash {
        return Err(Error::other("changed its half"));
    }
    finish(stream, secret, [&them, me], [&theirs, &mine], false)
}

/// `who` and `halves` are the caller's first. Both devices get the same code only if they saw the
/// same names, keys, and nonces.
fn finish(stream: TcpStream, secret: StaticSecret, who: [&Who; 2], halves: [&Half; 2], calling: bool) -> Io<Met> {
    let (other, them) = if calling { (halves[1], who[1]) } else { (halves[0], who[0]) };
    let shared = secret.diffie_hellman(&PublicKey::from(other.public));
    if !shared.was_contributory() {
        return Err(Error::other("a bad key"));
    }
    let seen = digest(&[
        who[0].id.as_bytes(),
        who[0].name.as_bytes(),
        who[1].id.as_bytes(),
        who[1].name.as_bytes(),
        &halves[0].public,
        &halves[0].nonce,
        &halves[1].public,
        &halves[1].nonce,
    ]);
    let make = |label: &[u8]| digest(&[label, shared.as_bytes(), &seen]);
    let cipher = |label: &[u8]| ChaCha20Poly1305::new(Key::from_slice(&make(label)));
    let (up, down) = (cipher(b"up"), cipher(b"down"));
    let (send, recv) = if calling { (up, down) } else { (down, up) };
    let number = u64::from_be_bytes(make(b"code")[..8].try_into().expect("8 bytes")) % 1_000_000;
    let code = format!("{:03} {:03}", number / 1000, number % 1000);
    Ok(Met { channel: Channel::with_keys(stream, send, recv), them: Who::new(&them.id, &them.name), code })
}

/// What the two tell each other twice a second until both people picked.
#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct Say {
    /// The person picked the other device here.
    pub chosen: bool,
    pub has_key: bool,
    pub key: Option<String>,
    /// The key arrived and is saved.
    pub done: bool,
}

/// A device in the menu.
pub struct Candidate {
    pub name: String,
    pub code: String,
}

impl Candidate {
    /// The menu's line, and the setting's value once picked. The code is first, where a name can't
    /// push a made-up one in front of it.
    pub fn line(&self) -> String {
        format!("{} · {}", self.code, self.name)
    }
}

/// Pairing as the service keeps it.
#[derive(Default)]
pub struct Pairing {
    /// Connected devices waiting for the person, by id.
    pub candidates: HashMap<String, Candidate>,
    /// Being called or answered now.
    pub busy: HashSet<String>,
    /// Devices this one is calling: of two that call each other at once, the one with the smaller
    /// id gets through, so they end with one code.
    pub calling: HashSet<String>,
    /// When a device was last called.
    pub tried: HashMap<String, Instant>,
    pub codes: usize,
    pub problem: Option<String>,
}
