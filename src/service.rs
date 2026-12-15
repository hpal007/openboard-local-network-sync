//! Finding the other devices, pairing with them, answering them, and the rounds of sync.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use serde_json::{Value, json};

use crate::board::Board;
use crate::keep::Keep;
use crate::key::SyncKey;
use crate::pair::{self, Candidate, MAX_CODES, Met, Pairing, Say, Who};
use crate::wire::{self, Failure, Hello, Outcome};
use crate::{log, now_ms, random_name, say};

pub const PORT: u16 = 47322;
const SERVICE: &str = "_obdevicesync._tcp.local.";
const ROUND_EVERY: Duration = Duration::from_secs(20);
/// A round starts no new call after this.
const ROUND_BUDGET: Duration = Duration::from_secs(60);
const MAX_SESSIONS: usize = 8;
const MAX_SESSIONS_PER_ADDRESS: usize = 2;
/// "No route to host": what macOS answers while an app may not use the local network.
const NO_ROUTE: i32 = if cfg!(target_os = "macos") { 65 } else { 113 };

/// How long after the person pressed refresh this device keeps calling unpaired ones.
const LOOKING: Duration = Duration::from_secs(120);
/// How long two devices stay connected while nobody picks.
const PAIRING_TIME: Duration = Duration::from_secs(600);
/// Between what two pairing devices tell each other.
const PAIRING_BEAT: Duration = Duration::from_millis(500);
/// Files in the connector's folder: the menu asks with one, the run answers with the other.
const ASKED: &str = "pairing-asked.json";
const FOUND: &str = "pairing-found.json";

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
    /// The key shared with the paired devices; none until then.
    key: Option<SyncKey>,
    /// What's picked under Pair with.
    picked: String,
    pairing: Pairing,
    /// Devices on the network that aren't paired with any, by announcement: id and addresses.
    unpaired: HashMap<String, (String, Vec<SocketAddr>)>,
    nearby: HashMap<String, Nearby>,
    peers: HashMap<String, Peer>,
    sessions: HashMap<IpAddr, usize>,
    /// Addresses that finished an exchange, and when; a round calls them first.
    answered: HashMap<SocketAddr, Instant>,
    wake: bool,
    blocked: bool,
    cannot_listen: Option<String>,
    /// The connector was updated: another folder is in its place.
    replaced: bool,
    said: Value,
}

pub struct Service {
    pub board: Board,
    keep: Keep,
    folder: PathBuf,
    who: Who,
    me: Hello,
    state: Mutex<State>,
    signal: Condvar,
    started: Instant,
}

impl Service {
    /// `folder` is the connector's own, where OpenBoard keeps its settings; `picked` the one for
    /// Pair with.
    pub fn new(board: Board, folder: &Path, name: &str, picked: &str) -> Result<Arc<Self>, String> {
        let (run, keep) = (random_name(), Keep::new(&board.device, folder));
        let (me, who) = (Hello::new(&board, name, &run), Who::new(&run, name));
        let state = State { key: keep.load()?, picked: picked.into(), ..State::default() };
        let (state, signal, folder) = (Mutex::new(state), Condvar::new(), folder.to_path_buf());
        Ok(Arc::new(Self { board, keep, folder, who, me, state, signal, started: Instant::now() }))
    }

    pub fn key(&self) -> Option<SyncKey> {
        self.state().key.clone()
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
        // OpenBoard spins beside a running connector unless it has a progress. This one always runs, so
        // it shows a bar that stays still: full while in sync, empty while not connected.
        let progress = if in_sync(&state) { 1 } else { 0 };
        let said = json!({ "status": line, "progress": progress });
        if said != state.said {
            say(said.clone());
            state.said = said;
        }
    }

    /// Runs until the app stops it.
    pub fn run(self: &Arc<Self>) {
        let (listening, finding, pairing) = (self.clone(), self.clone(), self.clone());
        std::thread::spawn(move || listening.listen());
        std::thread::spawn(move || finding.find(None));
        std::thread::spawn(move || pairing.watch_menu());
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
                let Ok(first) = first_word(&stream) else { return };
                if first == *pair::MAGIC {
                    return service.answer_pairing(stream);
                }
                let Some(key) = service.key() else { return };
                match wire::answer(&service.board, &key, &service.me, stream) {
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
    /// device's name and id travel only inside the encrypted hello. Before it's paired it has only
    /// a random id.
    fn find(&self, until: Option<Instant>) {
        while until.is_none_or(|until| Instant::now() < until) {
            let Ok(daemon) = ServiceDaemon::new() else {
                std::thread::sleep(Duration::from_secs(10));
                continue;
            };
            let (started, instance, salt) = (Instant::now(), random_name(), random_name());
            let key = self.key();
            let tag = key.as_ref().map(|key| key.tag(&salt));
            let host = format!("openboard-{instance}.local.");
            let words = match &tag {
                Some(tag) => vec![("g", tag.as_str()), ("s", salt.as_str())],
                None => vec![("p", self.who.id.as_str())],
            };
            // A check only looks; it doesn't answer, so it doesn't announce.
            if until.is_none()
                && let Ok(info) = ServiceInfo::new(SERVICE, &instance, &host, (), PORT, &words[..])
            {
                let _ = daemon.register(info.enable_addr_auto());
            }
            let Ok(events) = daemon.browse(SERVICE) else {
                let _ = daemon.shutdown();
                std::thread::sleep(Duration::from_secs(10));
                continue;
            };
            while started.elapsed() < Duration::from_secs(3600)
                && until.is_none_or(|until| Instant::now() < until)
                && self.key() == key
            {
                match events.recv_timeout(Duration::from_secs(1)) {
                    Ok(ServiceEvent::ServiceResolved(info)) if !info.get_fullname().starts_with(&instance) => {
                        let word = |key| info.get_property_val_str(key).unwrap_or("").to_string();
                        let port = info.get_port();
                        let addresses = info.get_addresses_v4().into_iter().map(|ip| (ip, port).into()).collect();
                        let name = info.get_fullname().to_string();
                        if !word("p").is_empty() {
                            self.state().unpaired.insert(name, (word("p"), addresses));
                        } else {
                            let nearby = Nearby { salt: word("s"), tag: word("g"), addresses };
                            self.state().nearby.insert(name, nearby);
                            self.sync_soon();
                        }
                    }
                    Ok(ServiceEvent::ServiceRemoved(_, name)) => {
                        let mut state = self.state();
                        state.nearby.remove(&name);
                        state.unpaired.remove(&name);
                    }
                    _ => {}
                }
            }
            let _ = daemon.shutdown();
            if until.is_none() {
                let mut state = self.state();
                state.nearby.clear();
                state.unpaired.clear();
            }
        }
    }

    /// The menu's lines, as the person sees them.
    #[cfg(test)]
    pub fn lines(&self) -> Vec<String> {
        self.state().pairing.candidates.values().map(Candidate::line).collect()
    }

    /// Follows what's picked under Pair with, and calls unpaired devices while the person looks for
    /// them. A paired device is never called this way, nor answers: its name stays private.
    fn watch_menu(self: &Arc<Self>) {
        let _ = std::fs::remove_file(self.folder.join(ASKED));
        let mine = identity(&self.folder);
        loop {
            if identity(&self.folder) != mine {
                self.state().replaced = true;
                self.sync_soon();
                return;
            }
            if let Some(picked) = picked(&self.folder) {
                self.pick(picked);
            }
            let asked = read_file(&self.folder.join(ASKED))["at"].as_i64().unwrap_or(0);
            if now_ms() - asked < LOOKING.as_millis() as i64 {
                self.look();
                let answer = {
                    let state = self.state();
                    let mut lines: Vec<String> = state.pairing.candidates.values().map(Candidate::line).collect();
                    lines.sort();
                    json!({ "at": now_ms(), "lines": lines, "problem": state.pairing.problem })
                };
                let _ = write_file(&self.folder.join(FOUND), &answer);
            }
            self.report();
            std::thread::sleep(PAIRING_BEAT);
        }
    }

    /// Takes in what's picked. None means unpaired: the key goes.
    pub fn pick(&self, picked: String) {
        let mut state = self.state();
        if picked != state.picked {
            state.pairing.problem = None;
        }
        state.picked = picked;
        if state.picked.is_empty() && state.key.is_some() {
            match self.keep.clear() {
                Ok(()) => {
                    log("unpaired");
                    state.key = None;
                    state.peers.clear();
                    state.answered.clear();
                }
                Err(error) => state.pairing.problem = Some(error),
            }
        }
    }

    /// Calls the unpaired devices on the network that this one isn't connected to.
    fn look(self: &Arc<Self>) {
        let found: Vec<(String, Vec<SocketAddr>)> = self.state().unpaired.values().cloned().collect();
        for (id, addresses) in found {
            if id == self.who.id {
                continue;
            }
            {
                let mut state = self.state();
                let pairing = &mut state.pairing;
                let lately = pairing.tried.get(&id).is_some_and(|at| at.elapsed() < Duration::from_secs(3));
                if lately || pairing.busy.contains(&id) || pairing.candidates.contains_key(&id) || !has_codes(pairing) {
                    continue;
                }
                pairing.tried.insert(id.clone(), Instant::now());
                pairing.busy.insert(id.clone());
                pairing.calling.insert(id.clone());
            }
            let service = self.clone();
            std::thread::spawn(move || {
                let time = Duration::from_millis(1500);
                let stream = addresses.iter().find_map(|address| TcpStream::connect_timeout(address, time).ok());
                let met = stream.and_then(|stream| pair::call(stream, &service.who).ok());
                {
                    let mut state = service.state();
                    state.pairing.calling.remove(&id);
                    state.pairing.codes += usize::from(met.is_some());
                }
                if let Some(met) = met.filter(|met| met.them.id == id) {
                    service.meet(met, true);
                }
                service.state().pairing.busy.remove(&id);
            });
        }
    }

    #[cfg(test)]
    pub fn call_pairing(&self, stream: TcpStream) -> Option<()> {
        let met = pair::call(stream, &self.who).ok()?;
        {
            let mut state = self.state();
            state.pairing.codes += 1;
            state.pairing.busy.insert(met.them.id.clone());
        }
        self.meet(met, true);
        Some(())
    }

    pub fn answer_pairing(&self, stream: TcpStream) {
        let mut welcomed = None;
        let met = pair::answer(stream, &self.who, |them| {
            let mut state = self.state();
            let unpaired = state.key.is_none();
            let pairing = &mut state.pairing;
            if !unpaired || them.id == self.who.id || !has_codes(pairing) {
                return false;
            }
            // Both called at once: the one with the smaller id gets through.
            let crossed = pairing.calling.contains(&them.id);
            if (crossed && self.who.id < them.id) || (!crossed && pairing.busy.contains(&them.id)) {
                return false;
            }
            // Counted before this device sends its half: from then on the caller knows the code, and it
            // could hang up and try again until the code is the one it needs.
            pairing.codes += 1;
            pairing.busy.insert(them.id.clone());
            welcomed = Some(them.id.clone());
            true
        });
        if let Ok(met) = met {
            self.meet(met, false);
        }
        if let Some(id) = welcomed {
            self.state().pairing.busy.remove(&id);
        }
    }

    /// Stays connected to a device until both people picked the other, then shares the key.
    fn meet(&self, met: Met, calling: bool) {
        let Met { channel, them, code } = met;
        let candidate = Candidate { name: them.name.clone(), code };
        let line = candidate.line();
        {
            let mut state = self.state();
            state.pairing.candidates.insert(them.id.clone(), candidate);
        }
        self.report();
        let result = self.agree(channel, &them, &line, calling);
        {
            let mut state = self.state();
            state.pairing.candidates.remove(&them.id);
            match result {
                Ok(Some(key)) => {
                    log(&format!("paired with {}", them.name));
                    state.key = Some(key);
                    state.pairing.problem = None;
                }
                Ok(None) => {}
                Err(problem) => state.pairing.problem = Some(problem),
            }
        }
        self.sync_soon();
        self.report();
    }

    /// The key once both picked, `None` when the other went away or nobody picked, and an error the
    /// person should see.
    fn agree(
        &self,
        mut channel: wire::Channel,
        them: &Who,
        line: &str,
        calling: bool,
    ) -> Result<Option<SyncKey>, String> {
        let started = Instant::now();
        // Set once both picked: the key when this device gives it, `None` when it gets it.
        let mut agreed: Option<Option<SyncKey>> = None;
        while started.elapsed() < PAIRING_TIME {
            channel.allow(Duration::from_secs(10));
            let (chosen, has_key) = {
                let state = self.state();
                (state.picked == line, state.key.is_some())
            };
            let key = agreed.as_ref().and_then(|key| key.as_ref()).map(SyncKey::display);
            let mine = Say { chosen, has_key, key, done: false };
            let theirs: Say = if calling {
                if channel.write(&mine).is_err() {
                    return Ok(None);
                }
                let Ok(theirs) = channel.read() else { return Ok(None) };
                theirs
            } else {
                let Ok(theirs) = channel.read::<Say>() else { return Ok(None) };
                // Its key may be in there; that is answered below, after it's saved.
                if theirs.key.is_none() && !theirs.done && channel.write(&mine).is_err() {
                    return Ok(None);
                }
                theirs
            };
            match &agreed {
                Some(Some(key)) if theirs.done => {
                    self.keep.save(key)?;
                    return Ok(Some(key.clone()));
                }
                Some(None) => {
                    if let Some(key) = theirs.key {
                        let key = SyncKey::parse(&key)?;
                        self.keep.save(&key)?;
                        let _ = channel.write(&Say { done: true, ..mine });
                        return Ok(Some(key));
                    }
                }
                Some(_) => {}
                None if theirs.key.is_some() => return Ok(None), // Not agreed: no key is taken.
                None if mine.chosen && theirs.chosen => {
                    let gives = match (mine.has_key, theirs.has_key) {
                        (true, true) => {
                            return Err(format!(
                                "This device and {} are both paired already. Choose None on one, then pair again.",
                                them.name
                            ));
                        }
                        (false, false) => self.who.id < them.id,
                        (mine, _) => mine,
                    };
                    agreed = Some(match self.key() {
                        Some(key) if gives => Some(key),
                        None if gives => Some(SyncKey::generate()?),
                        _ => None,
                    });
                    continue;
                }
                None => {}
            }
            std::thread::sleep(if calling { PAIRING_BEAT } else { Duration::ZERO });
        }
        Ok(None)
    }

    /// Syncs every so often, soon after a change here, and when another device sent something.
    fn rounds(&self) {
        let parent = parent();
        let mut seen = self.board.tip().unwrap_or_default();
        let mut changed: Option<Instant> = None;
        let mut last: Option<Instant> = None;
        let mut tailnet: Option<(Instant, Vec<SocketAddr>)> = None;
        loop {
            let woken = {
                let wait = Duration::from_secs(1);
                let waited = self.signal.wait_timeout_while(self.state(), wait, |state| !state.wake);
                std::mem::take(&mut waited.unwrap_or_else(|e| e.into_inner()).0.wake)
            };
            if parent != self::parent() {
                return; // The app is gone without stopping this.
            }
            if self.state().replaced {
                return; // An update took this folder's place; the app starts the new one.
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
    pub fn round(&self, tailnet: &[SocketAddr]) -> usize {
        let Some(key) = self.key() else { return 0 };
        let mut addresses: Vec<SocketAddr> = Vec::new();
        for nearby in self.state().nearby.values().filter(|nearby| key.tag(&nearby.salt) == nearby.tag) {
            addresses.extend(&nearby.addresses);
        }
        addresses.extend(tailnet);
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
            match wire::call(&self.board, &key, &self.me, address, &done) {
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
                    blocked |= failure.kind == Some(NO_ROUTE) && !tailnet.contains(&address);
                    self.state().answered.remove(&address);
                }
            }
        }
        self.state().blocked = blocked && done.is_empty();
        done.len()
    }

    /// For Test Connection: looks for a few seconds, calls what it finds, and says who answered.
    pub fn check(self: &Arc<Self>) -> Result<String, String> {
        let Some(key) = self.key() else {
            return Err("Not paired yet. Turn this on on both devices, press refresh under Pair with, and pick the other one on both.".into());
        };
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
            return Err(nobody(&state, &key));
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
        "A device nearby is paired with others, not with this one.".into()
    } else {
        "No paired device found. Local Network Sync has to be on there.".into()
    }
}

/// Whether this run may hand out another code.
fn has_codes(pairing: &mut Pairing) -> bool {
    if pairing.codes + pairing.calling.len() < MAX_CODES {
        return true;
    }
    pairing.problem = Some("Too many pairing attempts. Turn this off and on to try again.".into());
    false
}

/// What to do next to pair, if anything.
fn pairing_status(state: &State) -> Vec<String> {
    let pairing = &state.pairing;
    if let Some(problem) = &pairing.problem {
        return vec![problem.clone()];
    }
    let mut lines = Vec::new();
    for candidate in pairing.candidates.values() {
        lines.push(if candidate.line() == state.picked {
            format!("Now pick {} on {}", candidate.code, candidate.name)
        } else {
            format!("{} can pair: refresh Pair with", candidate.name)
        });
    }
    lines.sort();
    if lines.is_empty() && state.key.is_none() {
        lines.push(if state.picked.is_empty() {
            "Not paired yet: turn this on on the other device, then refresh Pair with".into()
        } else {
            "That code is no longer valid: refresh Pair with and pick again".into()
        });
    }
    lines
}

/// The first 8 bytes of a connection, left there to be read: which protocol it speaks.
fn first_word(stream: &TcpStream) -> std::io::Result<[u8; 8]> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut word = [0u8; 8];
    loop {
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        match stream.peek(&mut word)? {
            8 => return Ok(word),
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            _ if Instant::now() > deadline => return Err(std::io::ErrorKind::TimedOut.into()),
            _ => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// What's picked under Pair with now, from the settings OpenBoard keeps in the connector's folder: a
/// running connector isn't told of changes. `None` when they can't be read, as in an update.
fn picked(folder: &Path) -> Option<String> {
    let saved: Value = serde_json::from_slice(&std::fs::read(folder.join(".openboard/settings.json")).ok()?).ok()?;
    Some(saved["settings"]["pair"].as_str().unwrap_or_default().to_string())
}

/// Tells a folder from another one put in its place.
fn identity(folder: &Path) -> Option<u64> {
    #[cfg(unix)]
    return std::fs::metadata(folder).ok().map(|about| std::os::unix::fs::MetadataExt::ino(&about));
    #[cfg(not(unix))]
    return std::fs::metadata(folder).ok().map(|_| 0);
}

/// Written whole, then moved into place, so a reader never sees half.
fn write_file(path: &Path, value: &Value) -> std::io::Result<()> {
    let new = path.with_extension("new");
    std::fs::write(&new, value.to_string())?;
    std::fs::rename(new, path)
}

fn read_file(path: &Path) -> Value {
    std::fs::read(path).ok().and_then(|text| serde_json::from_slice(&text).ok()).unwrap_or_default()
}

/// Fills the Pair with menu: asks the run that's on to look, and lists who it found, with codes.
pub fn menu(folder: &Path) -> Result<Vec<String>, String> {
    let asked = now_ms();
    write_file(&folder.join(ASKED), &json!({ "at": asked })).map_err(|e| e.to_string())?;
    let started = Instant::now();
    let mut first_seen = None;
    loop {
        std::thread::sleep(Duration::from_millis(250));
        let found = read_file(&folder.join(FOUND));
        let answered = found["at"].as_i64().is_some_and(|at| at >= asked);
        if !answered && started.elapsed() > Duration::from_secs(5) {
            return Err("Turn Local Network Sync on first, here and on the other device.".into());
        }
        if answered {
            if let Some(problem) = found["problem"].as_str() {
                return Err(problem.into());
            }
            let lines: Vec<String> = serde_json::from_value(found["lines"].clone()).unwrap_or_default();
            // A moment more, for a second device.
            if !lines.is_empty() && first_seen.get_or_insert_with(Instant::now).elapsed() > Duration::from_millis(1500)
            {
                return Ok(lines);
            }
        }
        if started.elapsed() > Duration::from_secs(12) {
            return Err("No device to pair with found. Turn Local Network Sync on there, on the same Wi-Fi or network, and refresh again. On a Mac, OpenBoard has to be allowed in System Settings › Privacy & Security › Local Network.".into());
        }
    }
}

fn names<'a>(peers: impl Iterator<Item = &'a Peer>) -> String {
    let mut names: Vec<&str> = peers.map(|peer| peer.name.as_str()).collect();
    names.sort();
    names.join(", ")
}

fn is_recent(peer: &Peer) -> bool {
    peer.synced.is_some_and(|at| at.elapsed() < ROUND_EVERY * 6)
}

/// Whether a device synced lately and none has a problem.
fn in_sync(state: &State) -> bool {
    state.key.is_some()
        && state.peers.values().any(is_recent)
        && state.peers.values().all(|peer| peer.problem.is_none())
}

fn status(state: &State, running: Duration) -> String {
    let mut parts = pairing_status(state);
    if state.key.is_none() {
        if let Some(error) = &state.cannot_listen {
            parts.push(format!("Other devices can't reach this one ({error})"));
        }
        return parts.join(" · ");
    }
    let well = || state.peers.values().filter(|peer| peer.problem.is_none());
    if well().next().is_some() {
        // No time in it: each new line is stored, and OpenBoard shows when the connector ran.
        let (now, away): (Vec<&Peer>, Vec<&Peer>) = well().partition(|peer| is_recent(peer));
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
fn tailscale() -> Option<Vec<SocketAddr>> {
    let places = [
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/opt/homebrew/bin/tailscale",
        "/usr/local/bin/tailscale",
        "/usr/bin/tailscale",
        "/usr/sbin/tailscale",
    ];
    places.iter().filter(|place| std::path::Path::new(place).exists()).find_map(|place| {
        let output = Command::new(place).args(["status", "--json"]).output().ok().filter(|o| o.status.success())?;
        let devices = own_devices(&serde_json::from_slice(&output.stdout).ok()?);
        Some(devices.into_iter().map(|ip| (ip, PORT).into()).collect())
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
