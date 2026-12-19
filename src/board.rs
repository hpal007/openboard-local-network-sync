//! The board, only through the `openboard` command: what changed here, and taking in what changed
//! on the other devices. OpenBoard's change feed says what was edited and `openboard apply` merges:
//! the newest edit of each field wins and the others stay in History.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{log, now_ms};

const ME: &str = "local-network-sync";
/// How much goes over in one exchange; the rest follows in the next.
const BATCH_LINES: usize = 2000;
const BATCH_BYTES: usize = 32 << 20;
/// `openboard apply` refuses changes dated further ahead than this.
const MAX_AHEAD_MS: i64 = 24 * 60 * 60 * 1000;

/// Kinds of item and their section in an export, parents first.
const SECTIONS: [(&str, &str); 9] = [
    ("project", "projects"),
    ("lane", "lanes"),
    ("label", "labels"),
    ("cycle", "cycles"),
    ("module", "modules"),
    ("task", "tasks"),
    ("pin", "pins"),
    ("link", "links"),
    ("outside", "outside_links"),
];
/// Fields of an item that belong to this device, or that a change line doesn't compare.
const LOCAL: [&str; 3] = ["agent", "agent_session", "agent_claim"];
const NOT_COMPARED: [&str; 5] = ["id", "project_id", "created_at", "sort_order", "label_ids"];

type Item = (String, String);
type Mark = (i64, String);

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Want {
    /// Send what the feed has after this.
    pub since: i64,
    /// Send what was there before the feed, too.
    pub base: bool,
    /// Changes the asking device has from this one, as number and clock: the last one it read and
    /// the newest made here. If they aren't in this feed any more, it was put back from an older
    /// copy, and its new changes have the numbers of lost ones.
    pub had: Vec<Mark>,
    /// Items to send again: deleted here, but edited there later, so they stay.
    pub again: Vec<Item>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Batch {
    /// What the sender had before its feed started, as `create` lines with the oldest clock.
    pub base: Vec<Value>,
    /// The items asked for again: each as it is, then its changes.
    pub again: Vec<Value>,
    pub lines: Vec<Value>,
    /// Where the sender's feed was read up to.
    pub upto: Mark,
    pub more: bool,
    /// The sender's board was put back from an older copy: it can't sync until that's settled.
    pub older_copy: bool,
}

#[derive(Debug, Default)]
pub struct Taken {
    /// Changes this device hadn't seen.
    pub new: u64,
    pub more: bool,
    pub problem: Option<String>,
}

/// What this connector remembers about the feed, so an idle round needs no command.
#[derive(Default)]
struct Known {
    stamp: Option<Stamp>,
    /// The newest change in the feed.
    tip: i64,
    deleted: HashMap<Item, String>,
    /// The newest change of each item, and the newest that archived or restored it.
    edited: HashMap<Item, String>,
    archived: HashMap<Item, (String, bool)>,
    created: HashMap<Item, i64>,
    /// The first change of each item; for a project, of anything in it.
    first: HashMap<Item, i64>,
    /// The newest change made on each other device, by its number there.
    newest: HashMap<String, Mark>,
    /// Changes other devices named that are in this feed. It only grows, so once is enough.
    proven: HashSet<Mark>,
    /// How far each other device's feed was read, and whose base was taken in.
    read: HashMap<String, Mark>,
    bases: HashSet<String>,
    /// What to ask another device for again.
    missing: HashMap<String, BTreeSet<Item>>,
}

impl Known {
    /// Whether the feed never says the item was made, or only after changes that need it.
    fn is_late(&self, entity: &str, id: &str) -> bool {
        let item = (entity.to_string(), id.to_string());
        self.created.get(&item).is_none_or(|made| self.first.get(&item).is_some_and(|first| first < made))
    }
}

type Stamp = [Option<(SystemTime, u64)>; 2];

pub struct Board {
    openboard: PathBuf,
    store: PathBuf,
    pub device: String,
    /// The export format: two devices on different ones may not know each other's fields.
    pub format: i64,
    known: Mutex<Known>,
}

impl Board {
    pub fn open(openboard: PathBuf, store: PathBuf) -> Result<Self, String> {
        let mut board = Self { openboard, store, device: String::new(), format: 0, known: Mutex::default() };
        // With no lines it changes nothing and says which device this is.
        let answer: Value = parse(&board.call(&["apply"], Some(b""))?)?;
        board.device =
            answer["device"].as_str().filter(|id| !id.is_empty()).ok_or("OpenBoard gave no device id.")?.into();
        board.format = board.export()?["version"].as_i64().unwrap_or_default();
        let state: Value = parse(&board.call(&["connector-state", ME], None)?)?;
        {
            let mut known = board.known();
            for (key, value) in state["values"].as_object().into_iter().flatten() {
                if let (Some(device), Ok(mark)) = (key.strip_prefix("read."), serde_json::from_value(value.clone())) {
                    known.read.insert(device.into(), mark);
                } else if let (Some(device), Ok(items)) =
                    (key.strip_prefix("missing."), serde_json::from_value(value.clone()))
                {
                    known.missing.insert(device.into(), items);
                } else if let Some(device) = key.strip_prefix("base.") {
                    known.bases.insert(device.into());
                }
            }
        }
        board.tip()?;
        Ok(board)
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.openboard);
        command.args(args).env("OPENBOARD_STORE", &self.store).stderr(Stdio::piped()).stdout(Stdio::piped());
        command
    }

    fn call(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>, String> {
        let failed = |e: std::io::Error| format!("openboard {} couldn't run: {e}", args[0]);
        let stdin = if input.is_some() { Stdio::piped() } else { Stdio::null() };
        let mut child = self.command(args).stdin(stdin).spawn().map_err(failed)?;
        if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
            // If it stopped early, its answer says why.
            let _ = stdin.write_all(input);
        }
        let done = child.wait_with_output().map_err(failed)?;
        if !done.status.success() {
            return Err(format!("openboard {} failed: {}", args[0], String::from_utf8_lossy(&done.stderr).trim()));
        }
        Ok(done.stdout)
    }

    fn export(&self) -> Result<Value, String> {
        parse(&self.call(&["export"], None)?)
    }

    /// Reads the feed after `since` until `take` says to stop. Returns whether it stopped early.
    fn read_feed(&self, since: i64, mut take: impl FnMut(Value, usize) -> bool) -> Result<bool, String> {
        let since = since.to_string();
        let mut child = self
            .command(&["changes", "--since", &since])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("openboard changes couldn't run: {e}"))?;
        let mut stopped = false;
        let mut failed = None;
        for line in BufReader::new(child.stdout.take().expect("piped")).lines() {
            let parsed = line.map_err(|e| e.to_string()).and_then(|line| Ok((parse(line.as_bytes())?, line.len())));
            match parsed {
                Ok((line, size)) => stopped = !take(line, size),
                Err(error) => failed = Some(error),
            }
            if stopped || failed.is_some() {
                let _ = child.kill();
                break;
            }
        }
        let status = child.wait().map_err(|e| e.to_string())?;
        match failed {
            Some(error) => Err(error),
            None if !stopped && !status.success() => Err("openboard changes failed.".into()),
            None => Ok(stopped),
        }
    }

    /// When the data file was last written, from the file system: cheap enough to ask every second.
    fn stamp(&self) -> Stamp {
        let mut log = self.store.clone().into_os_string();
        log.push("-wal");
        [self.store.clone(), log.into()].map(|path| {
            let about = std::fs::metadata(path).ok()?;
            Some((about.modified().ok()?, about.len()))
        })
    }

    /// The newest change in the feed. Runs the command only when the data file was written.
    pub fn tip(&self) -> Result<i64, String> {
        let mut known = self.known();
        self.catch_up(&mut known)?;
        Ok(known.tip)
    }

    fn catch_up(&self, known: &mut Known) -> Result<(), String> {
        let stamp = self.stamp();
        if known.stamp.as_ref() == Some(&stamp) {
            return Ok(());
        }
        self.read_feed(known.tip, |line, _| {
            let seq = line["seq"].as_i64().unwrap_or_default();
            known.tip = known.tip.max(seq);
            if let Some((device, number)) = text(&line, "id").split_once(':')
                && let Ok(number) = number.parse::<i64>()
                && known.newest.get(device).is_none_or(|(newest, _)| *newest < number)
            {
                known.newest.insert(device.into(), (number, text(&line, "clock").into()));
            }
            let item = item_of(&line);
            match text(&line, "op") {
                "delete" => {
                    known.deleted.insert(item.clone(), text(&line, "clock").into());
                }
                "create" => {
                    known.deleted.remove(&item);
                    known.created.entry(item.clone()).or_insert(seq);
                }
                _ => {}
            }
            let clock = text(&line, "clock");
            if matches!(text(&line, "op"), "archive" | "restore") {
                let newest = known.archived.entry(item.clone()).or_default();
                if newest.0.as_str() < clock {
                    *newest = (clock.into(), text(&line, "op") == "archive");
                }
            }
            let newest = known.edited.entry(item.clone()).or_default();
            if newest.as_str() < clock {
                *newest = clock.into();
            }
            known.first.entry(item).or_insert(seq);
            known.first.entry(("project".into(), text(&line, "project_id").into())).or_insert(seq);
            true
        })?;
        known.stamp = Some(stamp);
        Ok(())
    }

    /// What to ask `peer` for.
    pub fn want(&self, peer: &str) -> Result<Want, String> {
        self.tip()?;
        let known = self.known();
        let read = known.read.get(peer).cloned();
        let since = read.as_ref().map_or(0, |(seq, _)| *seq);
        let had = read.into_iter().chain(known.newest.get(peer).cloned()).collect();
        let again = known.missing.get(peer).into_iter().flatten().cloned().collect();
        Ok(Want { since, base: !known.bases.contains(peer), had, again })
    }

    fn has(&self, mark: &Mark) -> Result<bool, String> {
        if self.known().proven.contains(mark) {
            return Ok(true);
        }
        let mut found = false;
        self.read_feed(mark.0 - 1, |line, _| {
            found = line["seq"].as_i64() == Some(mark.0) && text(&line, "clock") == mark.1;
            false
        })?;
        if found {
            self.known().proven.insert(mark.clone());
        }
        Ok(found)
    }

    /// What `peer` asked for, leaving out what it made itself.
    pub fn give(&self, peer: &str, want: Want) -> Result<Batch, String> {
        let tip = self.tip()?;
        for mark in &want.had {
            if !self.has(mark)? {
                return Ok(Batch { older_copy: true, ..Batch::default() });
            }
        }
        let mut batch = Batch { upto: (want.since, String::new()), ..Batch::default() };
        if want.base {
            batch.base = self.base()?;
        }
        if !want.again.is_empty() {
            batch.again = self.again(&want.again)?;
        }
        if want.since == tip {
            return Ok(batch);
        }
        let (mut bytes, mut read) = (0, 0);
        batch.more = self.read_feed(want.since, |line, size| {
            if read == BATCH_LINES || (read > 0 && bytes + size > BATCH_BYTES) {
                return false;
            }
            read += 1;
            batch.upto = (line["seq"].as_i64().unwrap_or(want.since), text(&line, "clock").into());
            if line["device"] != peer {
                bytes += size;
                batch.lines.push(line);
            }
            true
        })?;
        Ok(batch)
    }

    /// What was here before the feed, as `create` lines with the oldest clock there is, so any real
    /// edit wins. An item whose `create` comes too late in the feed (after changes that need it)
    /// counts too.
    fn base(&self) -> Result<Vec<Value>, String> {
        let export = self.export()?;
        let known = self.known();
        let project_of: HashMap<&str, &str> =
            rows(&export, "tasks").map(|task| (text(task, "id"), text(task, "project_id"))).collect();
        let mut lines = Vec::new();
        for (entity, section) in SECTIONS {
            for row in rows(&export, section) {
                let id = text(row, "id");
                let project = project_in(entity, row, &project_of);
                // The project's lanes, labels, and modules go with it: its other changes may name them.
                let with_project =
                    !["task", "pin", "link", "outside"].contains(&entity) && known.is_late("project", project);
                if !known.is_late(entity, id) && !with_project {
                    continue;
                }
                let made = format!("base-{entity}-{id}");
                let labels = (base_clock(1, &self.device), format!("{made}-labels"));
                lines.extend(self.as_lines(entity, row, project, &made, &labels));
            }
        }
        Ok(lines)
    }

    /// An item as it is here: a `create` line with the oldest clock, and its labels.
    fn as_lines(&self, entity: &str, row: &Value, project: &str, made: &str, labels: &(String, String)) -> Vec<Value> {
        let id = text(row, "id");
        let mut new = row.as_object().cloned().unwrap_or_default();
        let label_ids = new.remove("label_ids").filter(|ids| ids.as_array().is_some_and(|ids| !ids.is_empty()));
        for field in LOCAL {
            new.remove(field);
        }
        let line = |name: &str, clock: &str, op: &str, field: &str, new: Value| {
            json!({
                "id": format!("{}:{name}", self.device), "clock": clock,
                "at": row["created_at"].as_i64().unwrap_or_default(),
                "device": self.device, "actor": ME, "entity": entity, "entity_id": id,
                "project_id": project, "op": op, "field": field, "old": null, "new": new,
            })
        };
        let mut lines = vec![line(made, &base_clock(0, &self.device), "create", "", Value::Object(new))];
        if let Some(ids) = label_ids {
            lines.push(line(&labels.1, &labels.0, "set", "label_ids", sorted(&ids)));
        }
        lines
    }

    /// The items another device asked for, with what belongs to them, and every change they had, so
    /// each field has the same age there as here.
    fn again(&self, asked: &[Item]) -> Result<Vec<Value>, String> {
        let asked: HashSet<&Item> = asked.iter().collect();
        let has = |entity: &str, id: &str| asked.contains(&(entity.to_string(), id.to_string()));
        let export = self.export()?;
        let tip = self.tip()?;
        let project_of: HashMap<&str, &str> =
            rows(&export, "tasks").map(|task| (text(task, "id"), text(task, "project_id"))).collect();
        let mut items: HashMap<Item, (&Value, &str)> = HashMap::new();
        let mut order = Vec::new();
        for (entity, section) in SECTIONS {
            for row in rows(&export, section) {
                let id = text(row, "id");
                let project = project_in(entity, row, &project_of);
                let with_task = match entity {
                    "pin" => has("task", text(row, "item_id")),
                    "link" => has("task", text(row, "source_item")) || has("task", text(row, "target_item")),
                    "outside" => has("task", text(row, "task_id")),
                    _ => false,
                };
                if has(entity, id) || has("project", project) || with_task {
                    let item = (entity.to_string(), id.to_string());
                    items.insert(item.clone(), (row, project));
                    order.push(item);
                }
            }
        }
        let mut changes = Vec::new();
        let mut newest_of: HashMap<Item, String> = HashMap::new();
        let mut ordered: HashMap<String, String> = HashMap::new();
        self.read_feed(0, |line, _| {
            let item = item_of(&line);
            if item.0 == "lane" && text(&line, "op") == "order" {
                let newest = ordered.entry(item.1.clone()).or_default();
                if newest.as_str() < text(&line, "clock") {
                    *newest = text(&line, "clock").into();
                }
            }
            if items.contains_key(&item) {
                let newest = newest_of.entry(item).or_default();
                if newest.as_str() < text(&line, "clock") {
                    *newest = text(&line, "clock").into();
                }
                changes.push(line);
            }
            true
        })?;
        let mut lines = Vec::new();
        for item in &order {
            let (row, project) = items[item];
            let made = format!("again-{tip}-{}-{}", item.0, item.1);
            // Labels aren't part of a `create`, and a change older than the delete is passed over: this
            // sets them a moment after the edit that kept the item.
            let clock = newest_of.get(item).and_then(|clock| a_moment_later(clock, &self.device));
            let labels = (clock.unwrap_or_else(|| base_clock(1, &self.device)), format!("{made}-labels"));
            lines.extend(self.as_lines(&item.0, row, project, &made, &labels));
        }
        lines.extend(changes);
        // The other device may have had the order of a lane before the item that is in it.
        let tasks = order.iter().filter(|item| item.0 == "task").map(|item| items[item]);
        let lanes: BTreeMap<&str, &str> = tasks.map(|(task, project)| (text(task, "lane_id"), project)).collect();
        for (lane, project) in lanes {
            let mut there: Vec<&Value> = rows(&export, "tasks").filter(|task| task["lane_id"] == lane).collect();
            there.sort_by(|a, b| {
                a["sort_order"].as_f64().unwrap_or(0.0).total_cmp(&b["sort_order"].as_f64().unwrap_or(0.0))
            });
            let Some(clock) = ordered.get(lane).and_then(|clock| a_moment_later(clock, &self.device)) else { continue };
            lines.push(json!({
                "id": format!("{}:again-{tip}-order-{lane}", self.device), "clock": clock, "at": now_ms(),
                "device": self.device, "actor": ME, "entity": "lane", "entity_id": lane, "project_id": project,
                "op": "order", "field": "tasks", "old": null,
                "new": there.iter().map(|task| text(task, "id")).collect::<Vec<_>>(),
            }));
        }
        Ok(lines)
    }

    /// Merges what `peer` sent and remembers how far its feed was read. If this stops in between,
    /// the same changes come again, and OpenBoard passes over the ones it has.
    pub fn take(&self, peer: &str, batch: Batch) -> Result<Taken, String> {
        // One at a time, so a device that calls while being called doesn't send things in twice.
        let mut known = self.known();
        self.catch_up(&mut known)?;
        if batch.older_copy {
            return Ok(Taken {
                problem: Some("Its board was put back from an older copy. See the README.".into()),
                ..Taken::default()
            });
        }
        let mut taken = Taken { more: batch.more, ..Taken::default() };
        let mut upto = batch.upto;
        let mut lines = if batch.base.is_empty() { Vec::new() } else { self.worth_taking(batch.base)? };
        let before = known.read.get(peer).cloned().unwrap_or_default();
        let mut reached = before.clone();
        for line in batch.lines {
            let wall = text(&line, "clock").split('-').next().and_then(|wall| wall.parse::<i64>().ok());
            if wall.is_none_or(|wall| wall > now_ms() + MAX_AHEAD_MS) {
                // OpenBoard would refuse it for good. It and what follows come again next time.
                taken.problem = Some("Its changes are dated over a day ahead. Check the date on both devices.".into());
                taken.more = false;
                upto = reached;
                break;
            }
            let kept = self.kept(&known, &line);
            reached = (line["seq"].as_i64().unwrap_or_default(), text(&line, "clock").into());
            lines.push(line);
            lines.extend(kept);
        }
        // What was deleted here stays deleted: OpenBoard would make it again from an older `create`.
        lines.retain(|line| {
            let project = ("project".to_string(), text(line, "project_id").to_string());
            let gone = [known.deleted.get(&item_of(line)), known.deleted.get(&project)];
            text(line, "op") == "delete" || !gone.iter().flatten().any(|clock| clock.as_str() > text(line, "clock"))
        });
        let asked = known.missing.get(peer).cloned().unwrap_or_default();
        if !batch.again.is_empty() {
            lines.extend(self.not_here(batch.again)?);
        }
        let mut missing = BTreeSet::new();
        if !lines.is_empty() {
            let mut input = Vec::new();
            for line in &lines {
                serde_json::to_writer(&mut input, line).map_err(|e| e.to_string())?;
                input.push(b'\n');
            }
            let answer: Value = parse(&self.call(&["apply"], Some(&input))?)?;
            taken.new = answer["applied"].as_u64().unwrap_or(0) + answer["older"].as_u64().unwrap_or(0);
            for refusal in answer["refusals"].as_array().into_iter().flatten() {
                log(&format!("refused {}: {}", text(refusal, "id"), text(refusal, "reason")));
                let line = lines.iter().find(|line| line["id"] == refusal["id"] && line["op"] != "delete");
                missing.extend(line.into_iter().flat_map(needs));
            }
        }
        if !missing.is_empty() {
            let here = here(&self.export()?);
            // A pin or link to a task deleted here doesn't bring the task back; an edit of it does.
            missing.retain(|(item, named)| {
                !here.contains(item) && !(*named && item.0 == "task" && known.deleted.contains_key(item))
            });
        }
        let missing: BTreeSet<Item> = missing.into_iter().map(|(item, _)| item).collect();
        // Asked for the same already, and it didn't help.
        let missing = if missing == asked { BTreeSet::new() } else { missing };
        taken.more |= !missing.is_empty();
        let mut state = vec!["connector-state".to_string(), ME.to_string()];
        if before.0 < upto.0 {
            state.extend(["--set".into(), format!("read.{peer}={}", json!(upto))]);
            known.read.insert(peer.into(), upto);
        }
        if !known.bases.contains(peer) {
            state.extend(["--set".into(), format!("base.{peer}=true")]);
        }
        if missing != asked {
            state.extend(["--set".into(), format!("missing.{peer}={}", json!(missing))]);
            known.missing.insert(peer.into(), missing);
        }
        if state.len() > 2 {
            self.call(&state.iter().map(String::as_str).collect::<Vec<_>>(), None)?;
            known.bases.insert(peer.into());
        }
        Ok(taken)
    }

    /// For a delete of something edited here later: the item stays, and this says so in the feed, as
    /// a `restore` just after that edit. Without it, a device that takes in the delete and then the
    /// edit (a new one, say) would leave the item archived.
    fn kept(&self, known: &Known, line: &Value) -> Option<Value> {
        let item = item_of(line);
        let edited = known.edited.get(&item)?;
        let archived = known.archived.get(&item).is_some_and(|(_, archived)| *archived);
        let may = text(line, "op") == "delete" && matches!(item.0.as_str(), "task" | "project");
        if !may || archived || edited.as_str() <= text(line, "clock") || known.deleted.contains_key(&item) {
            return None;
        }
        // `apply` passes over lines of this device's own, so it goes in under an id made from it.
        let device: String =
            Sha256::digest(format!("device-sync {}", self.device))[..8].iter().map(|b| format!("{b:02x}")).collect();
        let clock = a_moment_later(edited, &device)?;
        Some(json!({
            "id": format!("{device}:kept-{}-{}-{clock}", item.0, item.1), "clock": clock, "at": now_ms(),
            "device": device, "actor": ME, "entity": item.0, "entity_id": item.1,
            "project_id": line["project_id"], "op": "restore", "field": "", "old": null, "new": null,
        }))
    }

    /// Items sent again, without the ones that are here after all.
    fn not_here(&self, again: Vec<Value>) -> Result<Vec<Value>, String> {
        let here = here(&self.export()?);
        let sent = format!("{}:again-", again.first().map_or("", |line| text(line, "device")));
        Ok(again
            .into_iter()
            .filter(|line| {
                !text(line, "id").starts_with(&sent) || line["op"] == "order" || !here.contains(&item_of(line))
            })
            .collect())
    }

    /// The lines of another device's base that say something new here. Both having an item from
    /// before the feed is common (the same file imported on both), and where they differ neither
    /// edit has a date: the device with the larger id wins, on both.
    fn worth_taking(&self, base: Vec<Value>) -> Result<Vec<Value>, String> {
        let export = self.export()?;
        let mut here: HashMap<Item, &Value> = HashMap::new();
        for (entity, section) in SECTIONS {
            here.extend(rows(&export, section).map(|row| ((entity.to_string(), text(row, "id").to_string()), row)));
        }
        Ok(base
            .into_iter()
            .filter(|line| {
                let Some(row) = here.get(&item_of(line)) else { return true };
                let same = match (text(line, "op"), line["new"].as_object()) {
                    ("create", Some(new)) => same_fields(new, row),
                    _ => sorted(&row["label_ids"]) == line["new"],
                };
                !same && text(line, "device") > self.device.as_str()
            })
            .collect())
    }
}

fn project_in<'a>(entity: &str, row: &'a Value, project_of: &HashMap<&str, &'a str>) -> &'a str {
    match entity {
        "project" => text(row, "id"),
        "link" => project_of.get(text(row, "source_item")).copied().unwrap_or_default(),
        "outside" => project_of.get(text(row, "task_id")).copied().unwrap_or_default(),
        _ => text(row, "project_id"),
    }
}

/// Every item in an export.
fn here(export: &Value) -> HashSet<Item> {
    let items = |(entity, section): (&str, &str)| {
        rows(export, section).map(|row| (entity.to_string(), text(row, "id").to_string())).collect::<Vec<_>>()
    };
    SECTIONS.into_iter().flat_map(items).collect()
}

/// What has to be here for `line` to be taken in: its item, and what it names (marked so).
fn needs(line: &Value) -> impl Iterator<Item = (Item, bool)> {
    const NAMES: [(&str, &str); 7] = [
        ("lane", "lane_id"),
        ("module", "module_id"),
        ("cycle", "cycle_id"),
        ("task", "source_item"),
        ("task", "target_item"),
        ("task", "item_id"),
        ("task", "task_id"),
    ];
    let field = text(line, "field").to_string();
    let named = NAMES.into_iter().filter_map(move |(entity, name)| {
        let id = if field == name { line["new"].as_str() } else { line["new"][name].as_str() };
        id.map(|id| ((entity.to_string(), id.to_string()), true))
    });
    let project = ("project".to_string(), text(line, "project_id").to_string());
    named.chain([(item_of(line), false), (project, true)]).filter(|((_, id), _)| !id.is_empty())
}

fn a_moment_later(clock: &str, device: &str) -> Option<String> {
    let (wall, rest) = clock.split_once('-')?;
    let counter = u32::from_str_radix(rest.split_once('-')?.0, 16).ok()? + 1;
    (counter <= 0xffff).then(|| format!("{wall}-{counter:04x}-{device}"))
}

fn same_fields(new: &Map<String, Value>, row: &Value) -> bool {
    new.iter()
        .all(|(field, value)| NOT_COMPARED.contains(&field.as_str()) || row.get(field).unwrap_or(&Value::Null) == value)
}

fn base_clock(counter: u32, device: &str) -> String {
    format!("{:013}-{counter:04x}-{device}", 1)
}

fn sorted(ids: &Value) -> Value {
    let mut ids: Vec<String> = serde_json::from_value(ids.clone()).unwrap_or_default();
    ids.sort();
    json!(ids)
}

fn rows<'a>(export: &'a Value, section: &str) -> impl Iterator<Item = &'a Value> {
    export[section].as_array().into_iter().flatten()
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

fn item_of(line: &Value) -> Item {
    (text(line, "entity").into(), text(line, "entity_id").into())
}

fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("OpenBoard's answer couldn't be read: {e}"))
}
