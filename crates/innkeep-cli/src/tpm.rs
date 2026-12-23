// SPDX-License-Identifier: GPL-2.0-or-later
//! The VM's TPM 2.0, provided by swtpm (the software TPM that QEMU and
//! libvirt use). Innkeep starts swtpm with its state in a directory of the
//! user's choosing, so keys and sealed data survive between runs, and
//! power-cycles it each time the VM starts.

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use innkeep_core::devices::tpm_crb::{failure_response, TpmBackend};

/// swtpm control-channel commands.
const CMD_INIT: u32 = 2;
/// Largest response accepted.
const MAX_RESPONSE: usize = 4096;

/// swtpm processes to stop before the VM restarts (they lock their state
/// directory, so the next run's swtpm can't start until they're gone).
static CHILDREN: Mutex<Vec<Child>> = Mutex::new(Vec::new());

/// Stops every swtpm this process started and waits for them to exit.
pub fn stop_all() {
    if let Ok(mut children) = CHILDREN.lock() {
        for c in children.iter_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
        children.clear();
    }
}

pub struct Swtpm {
    data: UnixStream,
    /// Held open: swtpm (started with --terminate) exits when it closes.
    ctrl: UnixStream,
}

fn wait_connect(path: &Path) -> std::io::Result<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(path) {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

impl Swtpm {
    /// Starts swtpm with its state in `dir` (created if missing).
    pub fn start(dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create TPM state directory {}: {e}", dir.display()))?;
        let dir = dir
            .canonicalize()
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        let data_path: PathBuf = dir.join("innkeep-tpm.sock");
        let ctrl_path: PathBuf = dir.join("innkeep-tpm.ctrl");
        let _ = std::fs::remove_file(&data_path);
        let _ = std::fs::remove_file(&ctrl_path);
        let child = Command::new("swtpm")
            .arg("socket")
            .arg("--tpm2")
            .arg("--tpmstate")
            .arg(format!("dir={}", dir.display()))
            .arg("--server")
            .arg(format!("type=unixio,path={}", data_path.display()))
            .arg("--ctrl")
            .arg(format!("type=unixio,path={}", ctrl_path.display()))
            .arg("--terminate")
            .stdin(Stdio::null())
            .spawn()
            .map_err(|e| {
                format!(
                    "cannot start swtpm ({e}); install it (e.g. `apt install swtpm`, `dnf install swtpm`, `brew install swtpm`)"
                )
            })?;
        let mut ctrl = wait_connect(&ctrl_path).map_err(|e| format!("swtpm didn't start: {e}"))?;
        // Power on: CMD_INIT with no flags; the reply is a result code.
        let mut msg = CMD_INIT.to_be_bytes().to_vec();
        msg.extend(0u32.to_be_bytes());
        ctrl.write_all(&msg).map_err(|e| e.to_string())?;
        let mut result = [0u8; 4];
        ctrl.read_exact(&mut result).map_err(|e| e.to_string())?;
        if result != [0; 4] {
            return Err(format!(
                "swtpm failed to initialize (error {})",
                u32::from_be_bytes(result)
            ));
        }
        let data = wait_connect(&data_path).map_err(|e| format!("swtpm data channel: {e}"))?;
        if let Ok(mut children) = CHILDREN.lock() {
            children.push(child);
        }
        Ok(Self { data, ctrl })
    }

    fn exchange(&mut self, command: &[u8]) -> std::io::Result<Vec<u8>> {
        self.data.write_all(command)?;
        let mut rsp = vec![0u8; 10];
        self.data.read_exact(&mut rsp)?;
        let len = u32::from_be_bytes([rsp[2], rsp[3], rsp[4], rsp[5]]) as usize;
        if !(10..=MAX_RESPONSE).contains(&len) {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        rsp.resize(len, 0);
        self.data.read_exact(&mut rsp[10..])?;
        Ok(rsp)
    }
}

impl TpmBackend for Swtpm {
    fn reset(&mut self) {
        // CMD_INIT again: swtpm powers the TPM off and on.
        let mut msg = CMD_INIT.to_be_bytes().to_vec();
        msg.extend(0u32.to_be_bytes());
        let mut result = [0u8; 4];
        let ok = self.ctrl.write_all(&msg).is_ok() && self.ctrl.read_exact(&mut result).is_ok();
        if !ok || result != [0; 4] {
            eprintln!("[innkeep] TPM: swtpm didn't restart");
        }
    }

    fn execute(&mut self, command: &[u8]) -> Vec<u8> {
        self.exchange(command).unwrap_or_else(|e| {
            eprintln!("[innkeep] TPM: swtpm stopped answering: {e}");
            failure_response()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs swtpm installed; run with --ignored.
    #[test]
    #[ignore]
    fn swtpm_answers_get_random() {
        let dir = std::env::temp_dir().join(format!("innkeep-tpm-{}", std::process::id()));
        let mut tpm = Swtpm::start(&dir).unwrap();
        // TPM2_Startup(CLEAR), then TPM2_GetRandom(8).
        let startup = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x44, 0, 0];
        assert_eq!(&tpm.execute(&startup)[6..10], &[0, 0, 0, 0]);
        let get_random = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x7B, 0, 8];
        let rsp = tpm.execute(&get_random);
        assert_eq!(&rsp[6..10], &[0, 0, 0, 0]);
        assert_eq!(rsp.len(), 10 + 2 + 8);
        drop(tpm);
        stop_all();
        let _ = std::fs::remove_dir_all(dir);
    }
}
