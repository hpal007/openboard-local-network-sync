//! Devices in these tests are data files in a temporary folder, synced over this computer's own
//! loopback address with the real `openboard` command. `OPENBOARD` names the command to use.

use std::collections::HashSet;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::board::Board;
use crate::key::SyncKey;
use crate::service::{Service, own_devices};
use crate::wire::{self, Failure, Hello, Outcome};

struct Device {
    name: String,
    store: PathBuf,
    board: Arc<Board>,
    run: String,
}

fn openboard() -> PathBuf {
    let installed = || PathBuf::from(std::env::var_os("HOME").unwrap()).join(".local/bin/openboard");
    std::env::var_os("OPENBOARD").map_or_else(installed, PathBuf::from)
}

fn folder() -> PathBuf {
    let folder = std::env::temp_dir().join(format!("device-sync-test-{}", crate::random_name()));
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

impl Device {
    fn new(folder: &Path, name: &str) -> Self {
        let store = folder.join(format!("{name}.sqlite"));
        std::fs::File::create_new(&store).unwrap();
        Self::at(store, name)
    }

    fn at(store: PathBuf, name: &str) -> Self {
        let board = Arc::new(Board::open(openboard(), store.clone()).unwrap());
        Self { name: name.into(), store, board, run: crate::random_name() }
    }

    /// The connector started again: what it remembers comes from the board.
    fn restart(&mut self) {
        *self = Self::at(self.store.clone(), &self.name);
    }

    fn hello(&self) -> Hello {
        Hello::new(&self.board, &self.name, &self.run)
    }

    fn try_do(&self, args: &[&str]) -> Result<Value, String> {
        let command = Command::new(openboard()).args(args).env("OPENBOARD_STORE", &self.store).output().unwrap();
        if !command.status.success() {
            return Err(String::from_utf8_lossy(&command.stderr).into());
        }
        Ok(serde_json::from_slice(&command.stdout).unwrap_or_default())
    }

    #[track_caller]
    fn do_(&self, args: &[&str]) -> Value {
        self.try_do(args).unwrap_or_else(|error| panic!("{args:?}: {error}"))
    }

    fn import(&self, file: &Value) {
        let mut command = Command::new(openboard());
        let place = self.store.with_extension("json");
        std::fs::write(&place, file.to_string()).unwrap();
        let done = command.args(["import"]).arg(&place).env("OPENBOARD_STORE", &self.store).output().unwrap();
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
    }

    fn feed(&self) -> Vec<Value> {
        let changes = Command::new(openboard()).arg("changes").env("OPENBOARD_STORE", &self.store).output().unwrap();
        String::from_utf8(changes.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
    }

    /// The board as a person sees it: every item and its fields, with lists in their order.
    fn seen(&self) -> Value {
        let mut export = self.do_(&["export"]);
        let tasks = export["tasks"].as_array().unwrap().iter();
        let archived: HashSet<String> =
            tasks.filter(|task| !task["archived_at"].is_null()).map(|task| task["id"].to_string()).collect();
        let mut seen = json!({});
        for (section, rows) in export.as_object_mut().unwrap() {
            // Each device keeps its own History.
            let Some(rows) = rows.as_array_mut().filter(|_| section != "history") else { continue };
            let by = if ["pins", "links", "outside_links", "labels", "modules", "cycles"].contains(&section.as_str()) {
                "id"
            } else {
                "sort_order"
            };
            let names = ["id", "item_id", "source_item", "target_item", "task_id"];
            rows.retain(|row| !names.iter().any(|name| archived.contains(&row[*name].to_string())));
            rows.sort_by_key(|row| {
                let within = format!("{}{}", row["project_id"], row["lane_id"]);
                (within, row[by].as_f64().map(|n| (n * 1000.0) as i64), row["id"].to_string())
            });
            for row in rows.iter_mut() {
                let row = row.as_object_mut().unwrap();
                for field in ["sort_order", "agent", "agent_session", "agent_claim"] {
                    row.remove(field);
                }
                for field in ["updated_at", "completed_at"] {
                    if let Some(at) = row.get_mut(field) {
                        *at = json!(!at.is_null());
                    }
                }
                if let Some(Ok(mut ids)) =
                    row.get("label_ids").map(|ids| serde_json::from_value::<Vec<String>>(ids.clone()))
                {
                    ids.sort();
                    row["label_ids"] = json!(ids);
                }
            }
            seen[section] = json!(rows);
        }
        seen
    }
}

fn key() -> SyncKey {
    SyncKey::parse("0123-4567-89AB-CDEF-GHJK-MNPQ-RSTV-WXYZ").unwrap()
}

type Both = (Result<Outcome, Failure>, Result<Outcome, Failure>);

fn exchange_with(a: &Device, b: &Device, a_key: &SyncKey, b_key: &SyncKey) -> Both {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::scope(|scope| {
        let answered = scope.spawn(|| wire::answer(&b.board, b_key, &b.hello(), listener.accept().unwrap().0));
        (wire::call(&a.board, a_key, &a.hello(), address, &HashSet::new()), answered.join().unwrap())
    })
}

/// One exchange. Returns whether anything new went over, or more is waiting.
#[track_caller]
fn exchange(a: &Device, b: &Device) -> bool {
    let (called, answered) = exchange_with(a, b, &key(), &key());
    [called, answered].into_iter().fold(false, |news, outcome| match outcome {
        Ok(Outcome::Synced(_, taken)) => news || taken.new > 0 || taken.more,
        other => panic!("{other:?}"),
    })
}

#[track_caller]
fn settle(devices: &[&Device]) {
    for _ in 0..30 {
        let mut news = false;
        for (at, a) in devices.iter().enumerate() {
            for b in &devices[at + 1..] {
                news |= exchange(a, b);
            }
        }
        if !news {
            return;
        }
    }
    panic!("the devices never stopped sending");
}

/// Every item and field the same. The order of cards is checked apart (`STRICT_ORDER=1`): when two
/// devices add to one lane at the same time, OpenBoard can show the two in a different order.
#[track_caller]
fn assert_same(devices: &[&Device]) {
    for pair in devices.windows(2) {
        let (a, b) = (pair[0].seen(), pair[1].seen());
        for (section, rows) in a.as_object().unwrap() {
            let names = format!("{section}: {} and {}", pair[0].name, pair[1].name);
            let by_id = |rows: &Value| {
                let rows = rows.as_array().into_iter().flatten();
                rows.map(|row| (row["id"].to_string(), row.clone())).collect::<std::collections::BTreeMap<_, _>>()
            };
            let (left, right) = (by_id(rows), by_id(&b[section]));
            for id in left.keys().chain(right.keys()) {
                assert_eq!(left.get(id), right.get(id), "{names}");
            }
            if std::env::var_os("STRICT_ORDER").is_some() {
                assert!(*rows == b[section], "{names}: another order");
            }
        }
    }
}

fn sample() -> Value {
    let file = std::env::var("SAMPLE").expect("SAMPLE names OpenBoard's samples/sample-data.json");
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

#[test]
fn a_key_survives_being_typed() {
    let key = SyncKey::generate().unwrap();
    assert_eq!(key.display().len(), 39);
    assert_eq!(SyncKey::parse(&key.display().to_lowercase().replace('-', " ")).unwrap(), key);
    assert!(SyncKey::parse("ABCD").is_err());
    assert_ne!(key.tag("a"), key.tag("b"));
}

#[test]
fn only_this_persons_tailscale_devices_are_called() {
    let peer = |user: i64, online: bool, ip: &str, extra: Value| {
        let mut peer = json!({ "UserID": user, "Online": online, "TailscaleIPs": ["fd7a::1", ip] });
        peer.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        peer
    };
    let status = json!({ "Self": { "UserID": 1 }, "Peer": {
        "mine": peer(1, true, "100.64.0.1", json!({})),
        "off": peer(1, false, "100.64.0.2", json!({})),
        "coworker": peer(2, true, "100.64.0.3", json!({})),
        "shared": peer(1, true, "100.64.0.4", json!({ "ShareeNode": true })),
        "server": peer(1, true, "100.64.0.5", json!({ "Tags": ["tag:server"] })),
    } });
    assert_eq!(own_devices(&status), ["100.64.0.1".parse::<std::net::IpAddr>().unwrap()]);
}

#[test]
fn a_new_device_gets_everything_and_edits_go_both_ways() {
    let folder = folder();
    let (mac, air) = (Device::new(&folder, "mac"), Device::new(&folder, "air"));
    mac.import(&sample());
    settle(&[&mac, &air]);
    assert_same(&[&mac, &air]);

    let task = mac.do_(&["add", "WEB", "Buy milk", "--priority", "high"])["id"].as_str().unwrap().to_string();
    settle(&[&mac, &air]);
    // Different fields of one task, at the same time.
    mac.do_(&["edit", &task, "--title", "Buy oat milk"]);
    air.do_(&["edit", &task, "--notes", "Two cartons", "--status", "doing"]);
    // The same field: the later edit wins on both.
    mac.do_(&["edit", &task, "--priority", "low"]);
    air.do_(&["edit", &task, "--priority", "urgent"]);
    settle(&[&mac, &air]);
    assert_same(&[&mac, &air]);
    let seen = mac.do_(&["show", &task]);
    assert_eq!((&seen["title"], &seen["notes"]), (&json!("Buy oat milk"), &json!("Two cartons")));
    assert_eq!(seen["priority"], "urgent");

    // A quiet round sends and writes nothing.
    let before = [mac.feed().len(), air.feed().len()];
    assert!(!exchange(&mac, &air));
    assert_eq!([mac.feed().len(), air.feed().len()], before);
}

#[test]
fn what_is_deleted_stays_deleted_with_three_devices() {
    let folder = folder();
    let [a, b, mut c] = ["a", "b", "c"].map(|name| Device::new(&folder, name));
    a.import(&sample());
    settle(&[&a, &b, &c]);
    let task = a.do_(&["add", "WEB", "Temporary"])["id"].as_str().unwrap().to_string();
    settle(&[&a, &b, &c]);
    a.do_(&["delete", &task, "--yes"]);
    settle(&[&a, &b, &c]);
    assert_same(&[&a, &b, &c]);
    assert!(a.try_do(&["show", &task]).is_err(), "it came back");
    c.restart();
    settle(&[&c, &a]);
    assert!(a.try_do(&["show", &task]).is_err(), "it came back");
}

#[test]
fn an_item_edited_after_it_was_deleted_elsewhere_comes_back() {
    let folder = folder();
    let (mac, air) = (Device::new(&folder, "mac"), Device::new(&folder, "air"));
    mac.import(&sample());
    let add = ["add", "WEB", "Keep me", "--label", "Bug", "--notes", "Why"];
    let task = mac.do_(&add)["id"].as_str().unwrap().to_string();
    settle(&[&mac, &air]);
    mac.do_(&["delete", &task, "--yes"]);
    air.do_(&["edit", &task, "--title", "Still needed"]);
    settle(&[&mac, &air]);
    assert_eq!(mac.do_(&["show", &task])["title"], "Still needed");
    assert_same(&[&mac, &air]);
    // A new device reads of the delete first, from either of them.
    let (late, later) = (Device::new(&folder, "late"), Device::new(&folder, "later"));
    settle(&[&air, &late]);
    settle(&[&mac, &later]);
    assert_same(&[&mac, &air, &late, &later]);

    // Archived on purpose stays archived.
    mac.do_(&["delete", &task, "--yes"]);
    air.do_(&["archive", &task]);
    settle(&[&mac, &air, &late]);
    assert_eq!(air.do_(&["show", &task])["archived"], true);
    assert_same(&[&mac, &air, &late]);
}

#[test]
fn changes_travel_through_a_device_that_is_on() {
    let folder = folder();
    let [a, b, c] = ["a", "b", "c"].map(|name| Device::new(&folder, name));
    a.import(&sample());
    settle(&[&a, &b]);
    // C has never met A: it gets A's board, from before and after the feed, from B.
    settle(&[&b, &c]);
    assert_same(&[&a, &b, &c]);
    c.do_(&["add", "WEB", "From C"]);
    settle(&[&b, &c]);
    settle(&[&a, &b]);
    assert_same(&[&a, &b, &c]);
}

#[test]
fn a_device_that_was_off_for_a_while_catches_up() {
    let folder = folder();
    let (mac, mut air) = (Device::new(&folder, "mac"), Device::new(&folder, "air"));
    mac.import(&sample());
    settle(&[&mac, &air]);
    // More than one exchange's worth, with one big note.
    let calls: String = (0..1200)
        .map(|n| {
            let add = json!({ "tool": "create_task", "args": { "project": "WEB", "title": format!("Item {n}"), "label": ["Bug"] } });
            format!("{add}\n")
        })
        .collect();
    let mut batch = Command::new(openboard());
    batch.arg("batch").env("OPENBOARD_STORE", &mac.store).stdin(Stdio::piped()).stdout(Stdio::piped());
    let mut child = batch.spawn().unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), calls.as_bytes()).unwrap();
    let done = child.wait_with_output().unwrap();
    assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stdout));
    air.do_(&["add", "WEB", "Made while away"]);
    air.restart();
    settle(&[&mac, &air]);
    assert_same(&[&mac, &air]);
}

#[test]
fn strangers_and_other_keys_get_nothing() {
    let folder = folder();
    let (mac, air) = (Device::new(&folder, "mac"), Device::new(&folder, "air"));
    mac.import(&sample());
    let (called, answered) = exchange_with(&air, &mac, &SyncKey::generate().unwrap(), &key());
    for failure in [called.unwrap_err(), answered.unwrap_err()] {
        assert!(failure.them.is_none(), "{failure:?}");
    }
    assert!(air.feed().is_empty());

    // Something else on the port, before it has the key, can't ask for a big message.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address: SocketAddr = listener.local_addr().unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut stream = TcpStream::connect(address).unwrap();
            std::io::Write::write_all(&mut stream, b"OBDSYNC1aaaaaaaaaaaaaaaa\x7f\xff\xff\xff").unwrap();
            let _ = std::io::Read::read_to_end(&mut stream, &mut Vec::new());
        });
        let failure = wire::answer(&mac.board, &key(), &mac.hello(), listener.accept().unwrap().0).unwrap_err();
        assert_eq!(failure.error, "message too large");
    });
}

#[test]
fn a_copy_of_the_board_and_one_put_back_from_a_backup_are_named() {
    let folder = folder();
    let (mac, air) = (Device::new(&folder, "mac"), Device::new(&folder, "air"));
    mac.import(&sample());
    settle(&[&mac, &air]);
    let backup = folder.join("backup.sqlite");
    let vacuum = format!("VACUUM INTO '{}'", backup.display());
    assert!(Command::new("sqlite3").arg(&mac.store).arg(vacuum).status().unwrap().success());
    mac.do_(&["add", "WEB", "After the backup"]);
    settle(&[&mac, &air]);

    let copy = Device::at(backup.clone(), "copy");
    assert!(copy.hello().problem(&mac.hello()).unwrap().contains("is a copy"));

    // The backup stands in for the Mac now, and makes a change that takes a number used before.
    copy.do_(&["add", "WEB", "Made on the backup"]);
    let before = air.seen();
    let (called, answered) = exchange_with(&copy, &air, &key(), &key());
    assert!(called.is_err() || answered.is_err(), "{called:?} {answered:?}");
    assert_eq!(air.seen(), before);
}

/// Test Connection runs beside the connector that's on, and finds it on the network too.
#[test]
fn a_check_that_reaches_this_device_itself_is_no_problem() {
    let mac = Device::new(&folder(), "mac");
    let check = Device::at(mac.store.clone(), "mac");
    let (called, answered) = exchange_with(&check, &mac, &key(), &key());
    assert!(matches!((&called, &answered), (Ok(Outcome::Myself), Ok(Outcome::Myself))), "{called:?} {answered:?}");
}

#[test]
fn a_second_call_in_one_round_ends_quietly() {
    let folder = folder();
    let (mac, air) = (Device::new(&folder, "mac"), Device::new(&folder, "air"));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::scope(|scope| {
        let answered = scope.spawn(|| wire::answer(&air.board, &key(), &air.hello(), listener.accept().unwrap().0));
        let done = HashSet::from([air.board.device.clone()]);
        assert!(matches!(wire::call(&mac.board, &key(), &mac.hello(), address, &done), Ok(Outcome::AlreadyDone)));
        assert!(matches!(answered.join().unwrap(), Ok(Outcome::AlreadyDone)));
    });
}

/// The whole service, as OpenBoard runs it, minus Bonjour and Tailscale.
#[test]
fn a_round_calls_the_devices_typed_in_settings() {
    let folder = folder();
    let (mac, air) = (Device::new(&folder, "mac"), Device::new(&folder, "air"));
    mac.import(&sample());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let open = |device: &Device| Board::open(openboard(), device.store.clone()).unwrap();
    let answering = Service::new(open(&air), key(), "air", Vec::new());
    std::thread::spawn(move || answering.serve(listener));
    let calling = Service::new(open(&mac), key(), "mac", vec![address, "no-such-device.invalid".into()]);
    for _ in 0..4 {
        assert_eq!(calling.round(&[]), 1);
    }
    assert_same(&[&mac, &air]);
}

/// Random edits and random meetings: whatever happens, the devices end up the same. Two devices
/// delete tasks too; three only archive them, because of a limit in OpenBoard (see the README).
#[test]
fn random_edits_end_up_the_same_everywhere() {
    let runs = std::env::var("RUNS").ok().and_then(|runs| runs.parse().ok()).unwrap_or(3);
    let first = std::env::var("SEED").ok().and_then(|seed| seed.parse().ok()).unwrap_or(1);
    for seed in first..first + runs {
        println!("seed {seed}");
        random_run(seed, 2);
        random_run(seed, 3);
    }
}

fn random_run(seed: u64, count: usize) {
    let folder = folder();
    let mut devices: Vec<Device> = ["a", "b", "c"][..count].iter().map(|name| Device::new(&folder, name)).collect();
    devices[0].import(&sample());
    settle(&devices.iter().collect::<Vec<_>>());
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut roll = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below as u64) as usize
    };
    for step in 0..40 {
        let at = roll(count);
        if roll(8) == 0 {
            let other = (at + 1 + roll(count - 1)) % count;
            exchange(&devices[at], &devices[other]);
            continue;
        }
        if roll(15) == 0 {
            devices[at].restart();
        }
        let device = &devices[at];
        let projects = device.do_(&["projects"]);
        let projects = projects.as_array().or_else(|| projects["projects"].as_array()).unwrap();
        let project = projects[roll(projects.len())]["key"].as_str().unwrap().to_string();
        let tasks = device.do_(&["tasks", &project, "--all"]);
        let tasks = tasks.as_array().or_else(|| tasks["tasks"].as_array()).cloned().unwrap_or_default();
        let task = (!tasks.is_empty()).then(|| tasks[roll(tasks.len())]["id"].as_str().unwrap().to_string());
        let word = format!("{seed}-{step}");
        let status = ["backlog", "todo", "doing", "done"][roll(4)];
        let args: Vec<&str> = match (roll(10), &task) {
            (0 | 1, _) | (_, None) => vec!["add", &project, &word, "--status", status],
            (2, Some(task)) => vec!["edit", task, "--title", &word],
            (3, Some(task)) => vec!["edit", task, "--notes", &word, "--priority", ["low", "high", "urgent"][roll(3)]],
            (4 | 5, Some(task)) => vec!["edit", task, "--status", status],
            (6, Some(task)) => vec!["archive", task],
            (7, Some(task)) => vec!["delete", task, "--yes"],
            (8, _) => vec!["label-add", &project, &word],
            (_, _) => vec!["module-add", &project, &word],
        };
        if let Err(error) = device.try_do(&args) {
            panic!("{args:?}: {error}");
        }
    }
    let all: Vec<&Device> = devices.iter().collect();
    settle(&all);
    assert_same(&all);
}

/// Two data files already in use, copied first: `BOARD_A=… BOARD_B=… cargo test -- --ignored`.
#[test]
#[ignore = "needs two copies of real data files"]
fn two_boards_in_use_end_up_the_same() {
    let [a, b] = ["BOARD_A", "BOARD_B"].map(|name| Device::at(std::env::var(name).unwrap().into(), name));
    let before = [a.feed().len(), b.feed().len()];
    settle(&[&a, &b]);
    println!("changes before {before:?}, after {:?}", [a.feed().len(), b.feed().len()]);
    assert_same(&[&a, &b]);
}
