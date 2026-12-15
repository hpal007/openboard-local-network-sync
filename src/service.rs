//! Finding the other devices, answering them, and the rounds of sync.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, TcpListener, ToSocketAddrs};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde_json::{Value, json};

use crate::board::Board;
use crate::key::SyncKey;
use crate::wire::{self, Failure, Hello, Outcome};
use crate::{log, random_name, say};

pub const PORT: u16 = 47322;
const SERVICE: &str = "_obdevicesync._tcp.local.";
const ROUND_EVERY: Duration = Duration::from_secs(20);
/// A round starts no new call after this.
const ROUND_BUDGET: Duration = Duration::from_secs(60);
const MAX_SESSIONS: usize = 8;
const MAX_SESSIONS_PER_ADDRESS: usize = 2;
/// "No route to host": what macOS answers while an app may not use the local network.
const NO_ROUTE: i32 = if cfg!(target_os = "macos") { 65 } else { 113 };

struct Nearby {
    salt: String,
    tag: String,
    addresses: Vec<SocketAddr>,
}

struct Peer {
    name: String,
    problem: Option<String>,
    synced: Option<Instant>,
}

#[derive(Default)]
struct State {
    nearby: HashMap<String, Nearby>,
    peers: HashMap<String, Peer>,
    sessions: HashMap<IpAddr, usize>,
    /// Addresses that finished an exchange, and when; a round calls them first.
    answered: HashMap<SocketAddr, Instant>,
    wake: bool,
    blocked: bool,
    cannot_listen: Option<String>,
    said: String,
}

pub struct Service {
    pub board: Board,
    key: SyncKey,
    me: Hello,
    others: Vec<String>,
    state: Mutex<State>,
    signal: Condvar,
    started: Instant,
}

impl Service {
    pub fn new(board: Board, key: SyncKey, name: &str, others: Vec<String>) -> Arc<Self> {
        let me = Hello::new(&board, name, &random_name());
        let (state, signal) = (Mutex::default(), Condvar::new());
        Arc::new(Self { board, key, me, others, state, signal, started: Instant::now() })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sync_soon(&self) {
        self.state().wake = true;
        self.signal.notify_all();
    }

    fn record(&self, device: &str, name: &str, problem: Option<String>) {
        let mut state = self.state();
        let peer =
            state.peers.entry(device.into()).or_insert_with(|| Peer { name: name.into(), problem: None, synced: None });
        if problem != peer.problem
            && let Some(problem) = &problem
        {
            log(&format!("{name}: {problem}"));
        }
        if problem.is_none() {
            if peer.synced.is_none() {
                log(&format!("synced with {name}"));
            }
            peer.synced = Some(Instant::now());
        }
        (peer.name, peer.problem) = (name.into(), problem);
        drop(state);
        self.report();
    }

    /// The line OpenBoard shows on the connector's row, when it changed.
    fn report(&self) {
        let mut state = self.state();
        let line = status(&state, self.started.elapsed());
        if line != state.said {
            say(json!({ "status": line }));
            state.said = line;
        }
    }

    /// Runs until the app stops it.
    pub fn run(self: &Arc<Self>) {
        let (listening, finding) = (self.clone(), self.clone());
        std::thread::spawn(move || listening.listen());
        std::thread::spawn(move || finding.find(None));
        self.rounds();
    }

    fn listen(self: &Arc<Self>) {
        loop {
            match TcpListener::bind(("0.0.0.0", PORT)) {
                Ok(listener) => {
                    self.state().cannot_listen = None;
                    self.serve(listener);
                }
                Err(error) => {
                    self.state().cannot_listen = Some(error.to_string());
                    self.report();
                }
            }
            std::thread::sleep(Duration::from_secs(10));
        }
    }

    pub fn serve(self: &Arc<Self>, listener: TcpListener) {
        while let Ok((stream, address)) = listener.accept() {
            let Some(session) = Session::begin(self, address.ip()) else { continue };
            std::thread::spawn(move || {
                let service = &session.service;
                match wire::answer(&service.board, &service.key, &service.me, stream) {
                    Ok(Outcome::Synced(them, taken)) => {
                        service.record(&them.device, &them.name, None);
                        if taken.new > 0 || taken.more {
                            // Pass what came in on to the other devices, and get the rest.
                            service.sync_soon();
                        }
                    }
                    Err(Failure { them: Some(them), error, .. }) => {
                        service.record(&them.device, &them.name, Some(error));
                    }
                    _ => {}
                }
            });
        }
    }

    /// Announces this device on the network and keeps a list of the others there. The announcement
    /// has the key's group hashed with a fresh salt under a random name, both new every hour: the
    /// device's name and id travel only inside the encrypted hello.
    fn find(&self, until: Option<Instant>) {
        while until.is_none_or(|until| Instant::now() < until) {
            let Ok(daemon) = ServiceDaemon::new() else {
                std::thread::sleep(Duration::from_secs(10));
                continue;
            };
            let (started, instance, salt) = (Instant::now(), random_name(), random_name());
            let tag = self.key.tag(&salt);
            let host = format!("openboard-{instance}.local.");
            let words = [("g", tag.as_str()), ("s", salt.as_str())];
            // A check only looks; it doesn't answer, so it doesn't announce.
            if until.is_none()
                && let Ok(info) = ServiceInfo::new(SERVICE, &instance, &host, (), PORT, &words[..])
            {
                let _ = daemon.register(info.enable_addr_auto());
            }
            let Ok(events) = daemon.browse(SERVICE) else { continue };
            while started.elapsed() < Duration::from_secs(3600) && until.is_none_or(|until| Instant::now() < until) {
                match events.recv_timeout(Duration::from_secs(1)) {
                    Ok(ServiceEvent::ServiceResolved(info)) if !info.get_fullname().starts_with(&instance) => {
                        let word = |key| info.get_property_val_str(key).unwrap_or("").to_string();
                        let port = info.get_port();
                        let addresses = info.get_addresses_v4().into_iter().map(|ip| (ip, port).into()).collect();
                        let nearby = Nearby { salt: word("s"), tag: word("g"), addresses };
                        self.state().nearby.insert(info.get_fullname().to_string(), nearby);
                        self.sync_soon();
                    }
                    Ok(ServiceEvent::ServiceRemoved(_, name)) => {
                        self.state().nearby.remove(&name);
                    }
                    _ => {}
                }
            }
            let _ = daemon.shutdown();
            if until.is_none() {
                self.state().nearby.clear();
            }
        }
    }

    /// Syncs every so often, soon after a change here, and when another device sent something.
    fn rounds(&self) {
        let parent = parent();
        let mut seen = self.board.tip().unwrap_or_default();
        let mut changed: Option<Instant> = None;
        let mut last: Option<Instant> = None;
        let mut tailnet: Option<(Instant, Vec<IpAddr>)> = None;
        loop {
            let woken = {
                let wait = Duration::from_secs(1);
                let waited = self.signal.wait_timeout_while(self.state(), wait, |state| !state.wake);
                std::mem::take(&mut waited.unwrap_or_else(|e| e.into_inner()).0.wake)
            };
            if parent != self::parent() {
                return; // The app is gone without stopping this.
            }
            match self.board.tip() {
                Ok(tip) if tip != seen => {
                    seen = tip;
                    changed.get_or_insert_with(Instant::now);
                }
                Ok(_) => {}
                Err(error) => log(&error),
            }
            let due = woken
                || last.is_none_or(|at| at.elapsed() >= ROUND_EVERY)
                || changed.is_some_and(|at| at.elapsed() >= Duration::from_millis(800));
            if !due {
                continue;
            }
            if tailnet.as_ref().is_none_or(|(at, _)| at.elapsed() >= Duration::from_secs(60)) {
                tailnet = Some((Instant::now(), tailscale().unwrap_or_default()));
            }
            self.round(tailnet.as_ref().map_or(&[], |(_, found)| found));
            (last, changed) = (Some(Instant::now()), None);
            self.report();
        }
    }

    /// Calls every device found. Returns how many synced.
    pub fn round(&self, tailnet: &[IpAddr]) -> usize {
        let mut addresses: Vec<SocketAddr> = Vec::new();
        for nearby in self.state().nearby.values().filter(|nearby| self.key.tag(&nearby.salt) == nearby.tag) {
            addresses.extend(&nearby.addresses);
        }
        addresses.extend(tailnet.iter().map(|ip| SocketAddr::new(*ip, PORT)));
        for typed in &self.others {
            let found = typed.to_socket_addrs().or_else(|_| (typed.as_str(), PORT).to_socket_addrs());
            match found.ok().and_then(|mut all| all.next()) {
                Some(address) => addresses.push(address),
                None => log(&format!("{typed}: not found")),
            }
        }
        {
            // Entries that accept and then stall only get the time left after devices known to answer.
            let state = self.state();
            addresses.sort_by_key(|address| std::cmp::Reverse(state.answered.get(address).copied()));
        }
        let (mut done, mut tried, started) = (HashSet::new(), HashSet::new(), Instant::now());
        let mut blocked = false;
        for address in addresses {
            if !tried.insert(address) {
                continue;
            }
            if started.elapsed() > ROUND_BUDGET {
                break;
            }
            match wire::call(&self.board, &self.key, &self.me, address, &done) {
                Ok(Outcome::Synced(them, taken)) => {
                    self.record(&them.device, &them.name, None);
                    self.state().answered.insert(address, Instant::now());
                    done.insert(them.device);
                    if taken.more || taken.new > 0 {
                        self.sync_soon();
                    }
                }
                Ok(_) => {}
                Err(Failure { them: Some(them), error, .. }) => self.record(&them.device, &them.name, Some(error)),
                Err(failure) => {
                    blocked |= failure.kind == Some(NO_ROUTE) && !tailnet.contains(&address.ip());
                    self.state().answered.remove(&address);
                }
            }
        }
        self.state().blocked = blocked && done.is_empty();
        done.len()
    }

    /// For Test Connection: looks for a few seconds, calls what it finds, and says who answered.
    pub fn check(self: &Arc<Self>) -> Result<String, String> {
        self.find(Some(Instant::now() + Duration::from_secs(8)));
        self.round(&tailscale().unwrap_or_default());
        let state = self.state();
        let problems: Vec<String> = state
            .peers
            .values()
            .filter_map(|peer| Some(format!("{}: {}", peer.name, peer.problem.as_ref()?)))
            .collect();
        if !problems.is_empty() {
            return Err(problems.join(" "));
        }
        if state.peers.is_empty() {
            return Err(nobody(&state, &self.key));
        }
        Ok(format!("Reached {}.", names(state.peers.values())))
    }
}

/// Why no device was reached, as far as it can be told.
fn nobody(state: &State, key: &SyncKey) -> String {
    if state.blocked {
        "macOS blocks the local network. Allow OpenBoard in System Settings › Privacy & Security › Local Network."
            .into()
    } else if state.nearby.values().any(|nearby| key.tag(&nearby.salt) != nearby.tag) {
        "A device nearby uses a different sync key.".into()
    } else {
        "No other device found. Local Network Sync has to be on there, with the same key.".into()
    }
}

fn names<'a>(peers: impl Iterator<Item = &'a Peer>) -> String {
    let mut names: Vec<&str> = peers.map(|peer| peer.name.as_str()).collect();
    names.sort();
    names.join(", ")
}

fn status(state: &State, running: Duration) -> String {
    let mut parts = Vec::new();
    let well = || state.peers.values().filter(|peer| peer.problem.is_none());
    if well().next().is_some() {
        // No time in it: each new line is stored, and OpenBoard shows when the connector ran.
        let recent = |peer: &&Peer| peer.synced.is_some_and(|at| at.elapsed() < ROUND_EVERY * 6);
        let (now, away): (Vec<&Peer>, Vec<&Peer>) = well().partition(|peer| recent(peer));
        if !now.is_empty() {
            parts.push(format!("In sync with {}", names(now.into_iter())));
        }
        if !away.is_empty() {
            parts.push(format!("{} away", names(away.into_iter())));
        }
    }
    let mut problems: Vec<String> =
        state.peers.values().filter_map(|peer| Some(format!("{}: {}", peer.name, peer.problem.as_ref()?))).collect();
    problems.sort();
    parts.extend(problems);
    if let Some(error) = &state.cannot_listen {
        parts.push(format!("Other devices can't reach this one ({error})"));
    }
    if state.blocked {
        parts.push("Allow OpenBoard in System Settings › Privacy & Security › Local Network".into());
    } else if state.peers.is_empty() && running > Duration::from_secs(60) {
        parts.push("No other device found yet. On a Mac, check that OpenBoard is allowed in System Settings › Privacy & Security › Local Network".into());
    } else if state.peers.is_empty() {
        parts.push("Looking for your other devices…".into());
    }
    parts.join(" · ")
}

/// A device talking to this one; the count goes down when it ends.
struct Session {
    service: Arc<Service>,
    address: IpAddr,
}

impl Session {
    fn begin(service: &Arc<Service>, address: IpAddr) -> Option<Self> {
        let mut state = service.state();
        let here = state.sessions.get(&address).copied().unwrap_or(0);
        if state.sessions.values().sum::<usize>() >= MAX_SESSIONS || here >= MAX_SESSIONS_PER_ADDRESS {
            return None;
        }
        state.sessions.insert(address, here + 1);
        Some(Self { service: service.clone(), address })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let mut state = self.service.state();
        if let Some(count) = state.sessions.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                state.sessions.remove(&self.address);
            }
        }
    }
}

fn parent() -> u32 {
    #[cfg(unix)]
    return std::os::unix::process::parent_id();
    #[cfg(not(unix))]
    return 0;
}

/// This person's other devices on Tailscale that are online, if it's installed and running.
fn tailscale() -> Option<Vec<IpAddr>> {
    let places = [
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/usr/bin/tailscale",
        "/usr/sbin/tailscale",
    ];
    places.iter().filter(|place| std::path::Path::new(place).exists()).find_map(|place| {
        let output = Command::new(place).args(["status", "--json"]).output().ok().filter(|o| o.status.success())?;
        Some(own_devices(&serde_json::from_slice(&output.stdout).ok()?))
    })
}

/// Only the same user's own devices: not a coworker's on a work network, not one shared in from
/// another network, and not a tagged server.
pub fn own_devices(status: &Value) -> Vec<IpAddr> {
    let Some(me) = status["Self"]["UserID"].as_i64() else { return Vec::new() };
    let peers = status["Peer"].as_object().into_iter().flat_map(|peers| peers.values());
    peers
        .filter(|peer| peer["Online"] == true && peer["UserID"].as_i64() == Some(me) && peer["ShareeNode"] != true)
        .filter(|peer| peer["Tags"].as_array().is_none_or(Vec::is_empty))
        .filter_map(|peer| {
            let addresses = peer["TailscaleIPs"].as_array()?;
            addresses.iter().filter_map(|ip| ip.as_str()?.parse().ok()).find(IpAddr::is_ipv4)
        })
        .collect()
}
