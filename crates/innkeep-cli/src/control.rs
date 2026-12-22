// SPDX-License-Identifier: GPL-2.0-or-later
//! A running VM's control channel, used by `innkeep stop` and the manager:
//! a TCP listener on 127.0.0.1 whose port and a random token are written to
//! a file (readable only by its owner). Each connection sends one line,
//! `TOKEN COMMAND`, and gets one line back: `ok` or `error: ...`.
//!
//! Commands: `powerbutton` (press the ACPI power button: the guest shuts
//! down cleanly), `poweroff` (stop at once), `reset`, `ping`.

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

/// Starts the control listener and writes `path`.
pub fn start(
    path: &Path,
    button: Option<PowerButton>,
    done: mpsc::Sender<Result<RunOutcome, String>>,
) -> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("control channel: {e}"))?;
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let token = token()?;
    write_private(path, &format!("{port} {token}\n"))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    remove_at_exit(path.to_path_buf());
    std::thread::Builder::new()
        .name("control".into())
        .spawn(move || {
            for conn in listener.incoming().flatten() {
                let _ = handle(conn, &token, button.as_ref(), &done);
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn handle(
    conn: TcpStream,
    token: &str,
    button: Option<&PowerButton>,
    done: &mpsc::Sender<Result<RunOutcome, String>>,
) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(&conn).take_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let reply = if parts.next() != Some(token) {
        "error: bad token".to_string()
    } else {
        match (parts.next(), button) {
            (Some("ping"), _) => "ok".into(),
            (Some("powerbutton"), Some(b)) => {
                b.press();
                "ok".into()
            }
            (Some("powerbutton"), None) => "error: this VM has no ACPI power button".into(),
            (Some("poweroff"), _) => {
                let _ = done.send(Ok(RunOutcome::Shutdown("powered off from the host".into())));
                "ok".into()
            }
            (Some("reset"), _) => {
                let _ = done.send(Ok(RunOutcome::Reset));
                "ok".into()
            }
            (cmd, _) => format!("error: unknown command {}", cmd.unwrap_or("")),
        }
    };
    (&conn).write_all(format!("{reply}\n").as_bytes())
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

/// Sends `command` to the VM whose control file is `path`.
pub fn send(path: &Path, command: &str) -> Result<(), String> {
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
    conn.set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    conn.write_all(format!("{token} {command}\n").as_bytes())
        .map_err(|e| format!("cannot reach the VM: {e}"))?;
    let mut reply = String::new();
    BufReader::new(conn)
        .take_line(&mut reply)
        .map_err(|e| format!("no reply from the VM: {e}"))?;
    match reply.trim() {
        "ok" => Ok(()),
        r => Err(r.strip_prefix("error: ").unwrap_or(r).to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_need_the_token() {
        let path = std::env::temp_dir().join(format!("innkeep-ctl-{}", std::process::id()));
        let (tx, rx) = mpsc::channel();
        start(&path, None, tx).unwrap();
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
