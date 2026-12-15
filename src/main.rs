//! Local Network Sync: an OpenBoard connector that keeps a board the same on a person's own devices. They
//! find each other on the local network or over Tailscale and swap changes directly, encrypted with
//! a key they share. No account and no server. See README.md.

mod board;
mod key;
mod service;
#[cfg(test)]
mod tests;
mod wire;

use std::io::{Read, Write};
use std::process::{Command, ExitCode, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use board::Board;
use key::SyncKey;
use service::Service;

/// A line for OpenBoard (a status, an error).
fn say(message: Value) {
    println!("{message}");
}

/// A line for the connector's log.
fn log(message: &str) {
    eprintln!("{message}");
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn random_name() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A failure, and the setting to fix if one is at fault.
type Problem = (String, Option<&'static str>);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let result = match words[..] {
        ["run"] => set_up().map(|service| service.run()),
        ["check"] => {
            let answer = set_up().and_then(|service| service.check().map_err(|e| (e, None)));
            let (ok, message) = match answer {
                Ok(message) => (true, message),
                Err((message, _)) => (false, message),
            };
            say(json!({ "ok": ok, "message": message }));
            return ExitCode::SUCCESS;
        }
        ["action", "new-key"] => copy_new_key().map_err(|e| (e, None)),
        ["new-key"] => SyncKey::generate().map(|key| println!("{}", key.display())).map_err(|e| (e, None)),
        _ => Err(("OpenBoard runs this. To make a key by hand: device-sync new-key".into(), None)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err((error, setting)) => {
            say(match setting {
                Some(setting) => json!({ "error": error, "setting": setting }),
                None => json!({ "error": error }),
            });
            ExitCode::FAILURE
        }
    }
}

fn set_up() -> Result<std::sync::Arc<Service>, Problem> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).map_err(|e| (e.to_string(), None))?;
    let input: Value = serde_json::from_str(&input).unwrap_or_default();
    let settings = &input["settings"];
    let key = SyncKey::parse(settings["key"].as_str().unwrap_or_default()).map_err(|e| (e, Some("key")))?;
    let others = settings["other_devices"].as_array().into_iter().flatten();
    let others = others.filter_map(|other| Some(other.as_str()?.trim().to_string())).filter(|o| !o.is_empty());
    let name = settings["device_name"].as_str().map(str::trim).filter(|name| !name.is_empty());
    let name = name.map_or_else(computer_name, str::to_string);
    let place = |variable| std::env::var_os(variable).ok_or_else(|| (format!("{variable} isn't set."), None));
    let board = Board::open(place("OPENBOARD")?.into(), place("OPENBOARD_STORE")?.into()).map_err(|e| (e, None))?;
    Ok(Service::new(board, key, &name, others.collect()))
}

fn computer_name() -> String {
    let ask = |program: &str, args: &[&str]| {
        let output = Command::new(program).args(args).output().ok()?;
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string()).filter(|name| !name.is_empty())
    };
    ask("/usr/sbin/scutil", &["--get", "ComputerName"])
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok().map(|name| name.trim().to_string()))
        .or_else(|| ask("hostname", &[]))
        .unwrap_or_else(|| "A device".into())
}

/// Puts a new key on the clipboard. It isn't printed: what a connector says is kept in a file.
fn copy_new_key() -> Result<(), String> {
    let key = SyncKey::generate()?.display();
    for (program, args) in [("pbcopy", &[][..]), ("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])] {
        let Ok(mut child) = Command::new(program).args(args).stdin(Stdio::piped()).spawn() else { continue };
        let sent = child.stdin.take().is_some_and(|mut stdin| stdin.write_all(key.as_bytes()).is_ok());
        if sent && child.wait().is_ok_and(|status| status.success()) {
            say(
                json!({ "status": "A new key is on the clipboard. Paste it as the sync key here and on your other devices." }),
            );
            return Ok(());
        }
    }
    Err("No clipboard here. Run `device-sync new-key` in a terminal instead.".into())
}
