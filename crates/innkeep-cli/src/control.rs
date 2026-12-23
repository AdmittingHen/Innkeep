// SPDX-License-Identifier: GPL-2.0-or-later
//! A running VM's control channel, used by `innkeep stop` and the manager:
//! a TCP listener on 127.0.0.1 whose port and a random token are written to
//! a file (readable only by its owner). Each connection sends one line,
//! `TOKEN COMMAND`, and gets one line back: `ok` or `error: ...`.
//!
//! Commands: `powerbutton` (press the ACPI power button: the guest shuts
//! down cleanly), `poweroff` (stop at once), `reset`, `ping`, and for the
//! guest agent: `agent` (its status), `clipboard-get`, `clipboard-set
//! TEXT`, `resize WIDTH HEIGHT`; `display-size WIDTH HEIGHT` (virtio-gpu,
//! else the agent). Replies are `ok`, `ok RESULT` or
//! `error: MESSAGE`; clipboard text travels with `\n` and `\\` escaped.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use innkeep_core::devices::PowerButton;
use innkeep_core::RunOutcome;

/// Files to remove when the VM process ends (control file, run marker).
static CLEANUP: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

pub fn remove_at_exit(path: PathBuf) {
    CLEANUP.lock().expect("cleanup lock").push(path);
}

/// Removes the files registered with [`remove_at_exit`].
pub fn cleanup() {
    for p in CLEANUP.lock().expect("cleanup lock").drain(..) {
        let _ = std::fs::remove_file(p);
    }
}

fn token() -> Result<String, String> {
    let mut b = [0u8; 16];
    getrandom::getrandom(&mut b).map_err(|e| format!("no random numbers: {e}"))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?.write_all(text.as_bytes())
}

/// What the control channel can act on.
pub struct Controls {
    pub button: Option<PowerButton>,
    pub done: mpsc::Sender<Result<RunOutcome, String>>,
    pub agent: Option<crate::agent::Agent>,
    pub display: Option<innkeep_core::display::Display>,
}

pub fn escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

pub fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            match it.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some(o) => out.push(o),
                None => {}
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Starts the control listener and writes `path`.
pub fn start(path: &Path, controls: Controls) -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("control channel: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token = token()?;
    write_private(path, &format!("{port} {token}\n"))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    remove_at_exit(path.to_path_buf());
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            let controls = std::sync::Arc::new(controls);
            for conn in listener.incoming().flatten() {
                // Agent requests can wait for the guest: don't hold up others.
                let (c, t) = (std::sync::Arc::clone(&controls), token.clone());
                std::thread::spawn(move || {
                    let _ = handle(conn, &t, &c);
                });
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn handle(conn: TcpStream, token: &str, c: &Controls) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(&conn).take_line(&mut line)?;
    let line = line.trim_end_matches(['\n', '\r']);
    let mut parts = line.splitn(3, ' ');
    let reply = if parts.next() != Some(token) {
        Err("bad token".to_string())
    } else {
        let cmd = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("");
        run(cmd, rest, c)
    };
    let reply = match reply {
        Ok(r) if r.is_empty() => "ok".to_string(),
        Ok(r) => format!("ok {r}"),
        Err(e) => format!("error: {e}"),
    };
    (&conn).write_all(format!("{reply}\n").as_bytes())
}

fn run(cmd: &str, rest: &str, c: &Controls) -> Result<String, String> {
    let agent = || c.agent.as_ref().ok_or("this VM has no guest agent channel");
    match cmd {
        "ping" => Ok(String::new()),
        "powerbutton" => {
            c.button
                .as_ref()
                .ok_or("this VM has no ACPI power button")?
                .press();
            Ok(String::new())
        }
        "poweroff" => {
            let _ = c
                .done
                .send(Ok(RunOutcome::Shutdown("powered off from the host".into())));
            Ok(String::new())
        }
        "reset" => {
            let _ = c.done.send(Ok(RunOutcome::Reset));
            Ok(String::new())
        }
        "agent" => Ok(agent()?.status()),
        "display-size" => {
            let mut it = rest.split_whitespace().map(str::parse::<u32>);
            let (Some(Ok(w)), Some(Ok(h))) = (it.next(), it.next()) else {
                return Err("display-size WIDTH HEIGHT".into());
            };
            let d = c.display.as_ref().ok_or("this VM has no display")?;
            if d.can_resize() {
                d.request_size(w, h);
                Ok(String::new())
            } else if let Some(a) = c.agent.as_ref().filter(|a| a.connected()) {
                a.resize(w, h, true).map(|_| String::new())
            } else {
                Err(
                    "this VM's display can't change size (use virtio-gpu, or the guest agent)"
                        .into(),
                )
            }
        }
        "clipboard-get" => agent()?.guest_clipboard().map(|t| escape(&t)),
        "clipboard-set" => agent()?
            .set_guest_clipboard(&unescape(rest))
            .map(|_| String::new()),
        "resize" => {
            let mut it = rest.split_whitespace().map(str::parse::<u32>);
            let (Some(Ok(w)), Some(Ok(h))) = (it.next(), it.next()) else {
                return Err("resize WIDTH HEIGHT".into());
            };
            agent()?.resize(w, h, true).map(|_| String::new())
        }
        _ => Err(format!("unknown command {cmd}")),
    }
}

trait TakeLine {
    fn take_line(&mut self, out: &mut String) -> std::io::Result<()>;
}

impl<R: BufRead> TakeLine for R {
    /// Reads one line of at most 256 bytes.
    fn take_line(&mut self, out: &mut String) -> std::io::Result<()> {
        std::io::Read::take(self, 256).read_line(out).map(|_| ())
    }
}

/// Sends `command` to the VM whose control file is `path`; returns the
/// reply's result.
pub fn send(path: &Path, command: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut it = text.split_whitespace();
    let (Some(port), Some(token)) = (it.next(), it.next()) else {
        return Err(format!("{} is malformed", path.display()));
    };
    let addr = format!("127.0.0.1:{port}");
    let mut conn = TcpStream::connect_timeout(
        &addr
            .parse()
            .map_err(|_| format!("{} is malformed", path.display()))?,
        Duration::from_secs(3),
    )
    .map_err(|e| format!("cannot reach the VM: {e}"))?;
    conn.set_read_timeout(Some(Duration::from_secs(15)))
        .map_err(|e| e.to_string())?;
    conn.write_all(format!("{token} {command}\n").as_bytes())
        .map_err(|e| format!("cannot reach the VM: {e}"))?;
    let mut reply = String::new();
    BufReader::new(conn)
        .take_line(&mut reply)
        .map_err(|e| format!("no reply from the VM: {e}"))?;
    let reply = reply.trim_end_matches(['\n', '\r']);
    if reply == "ok" {
        Ok(String::new())
    } else if let Some(r) = reply.strip_prefix("ok ") {
        Ok(r.to_string())
    } else {
        Err(reply.strip_prefix("error: ").unwrap_or(reply).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_need_the_token() {
        let path = std::env::temp_dir().join(format!("innkeep-ctl-{}", std::process::id()));
        let (tx, rx) = mpsc::channel();
        start(
            &path,
            Controls {
                button: None,
                done: tx,
                agent: None,
                display: None,
            },
        )
        .unwrap();
        assert_eq!(unescape(&escape("a\\b\nc")), "a\\b\nc");
        assert!(send(&path, "agent").unwrap_err().contains("no guest agent"));
        send(&path, "ping").unwrap();
        assert!(send(&path, "powerbutton")
            .unwrap_err()
            .contains("no ACPI power button"));
        send(&path, "poweroff").unwrap();
        assert!(matches!(rx.recv().unwrap(), Ok(RunOutcome::Shutdown(_))));
        // A wrong token is refused.
        let text = std::fs::read_to_string(&path).unwrap();
        let port = text.split_whitespace().next().unwrap();
        std::fs::write(&path, format!("{port} 00\n")).unwrap();
        assert!(send(&path, "ping").unwrap_err().contains("bad token"));
        std::fs::remove_file(path).unwrap();
    }
}
