//! Local Network Sync: an OpenBoard connector that keeps a board the same on a person's own devices. They
//! find each other on the local network or over Tailscale and swap changes directly, encrypted with
//! a key they make when they are paired. No account and no server. See README.md.

mod board;
mod keep;
mod key;
mod pair;
mod service;
#[cfg(test)]
mod tests;
mod wire;

use std::io::Read;
use std::process::{Command, ExitCode};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use board::Board;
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
        ["options", "devices"] => {
            let folder = std::env::current_dir().map_err(|e| e.to_string());
            folder.and_then(|folder| service::menu(&folder)).map_err(|e| (e, None)).map(|lines| {
                let options: Vec<Value> = lines.iter().map(|line| json!({ "value": line, "label": line })).collect();
                say(json!({ "options": options }));
            })
        }
        _ => Err(("OpenBoard runs this: run, check, or options devices.".into(), None)),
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
    let others = settings["other_devices"].as_array().into_iter().flatten();
    let others = others.filter_map(|other| Some(other.as_str()?.trim().to_string())).filter(|o| !o.is_empty());
    let name = settings["device_name"].as_str().map(str::trim).filter(|name| !name.is_empty());
    let name = name.map_or_else(computer_name, str::to_string);
    let place = |variable| std::env::var_os(variable).ok_or_else(|| (format!("{variable} isn't set."), None));
    let board = Board::open(place("OPENBOARD")?.into(), place("OPENBOARD_STORE")?.into()).map_err(|e| (e, None))?;
    let picked = settings["pair"].as_str().unwrap_or_default();
    let folder = std::env::current_dir().map_err(|e| (e.to_string(), None))?;
    Service::new(board, &folder, &name, picked, others.collect()).map_err(|e| (e, None))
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
