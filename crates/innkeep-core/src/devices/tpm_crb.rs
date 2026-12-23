// SPDX-License-Identifier: GPL-2.0-or-later
//! A TPM 2.0 using the Command Response Buffer (CRB) interface of the TCG PC
//! Client Platform TPM Profile, at the standard address 0xFED40000. The
//! TPM itself is a [`TpmBackend`] (normally swtpm, the software TPM QEMU
//! uses); this device moves commands and responses between the guest and it.
//!
//! Only locality 0 is implemented; commands run synchronously when the
//! guest starts them. Firmware (edk2's Tpm2DeviceLibDTpm), Linux
//! (`tpm_crb`) and Windows find it through the ACPI TPM2 table.

use crate::bus::{DeviceAction, MmioDevice};

pub const TPM_CRB_BASE: u64 = 0xFED4_0000;
/// Five localities of 4 KiB each.
pub const TPM_CRB_SIZE: u64 = 0x5000;
/// The control area (what the ACPI TPM2 table points at).
pub const TPM_CRB_CONTROL: u64 = TPM_CRB_BASE + CTRL_REQ;

const LOC_STATE: u64 = 0x00;
const LOC_CTRL: u64 = 0x08;
const LOC_STS: u64 = 0x0C;
const INTF_ID: u64 = 0x30;
const CTRL_EXT: u64 = 0x38;
const CTRL_REQ: u64 = 0x40;
const CTRL_STS: u64 = 0x44;
const CTRL_CANCEL: u64 = 0x48;
const CTRL_START: u64 = 0x4C;
const INT_ENABLE: u64 = 0x50;
const INT_STS: u64 = 0x54;
const CTRL_CMD_SIZE: u64 = 0x58;
const CTRL_CMD_LADDR: u64 = 0x5C;
const CTRL_CMD_HADDR: u64 = 0x60;
const CTRL_RSP_SIZE: u64 = 0x64;
const CTRL_RSP_ADDR: u64 = 0x68;
const DATA_BUFFER: u64 = 0x80;
const BUFFER_SIZE: usize = 0x1000 - DATA_BUFFER as usize;

// LOC_STATE bits.
const LOC_ESTABLISHED: u32 = 1 << 0;
const LOC_ASSIGNED: u32 = 1 << 1;
const LOC_REG_VALID: u32 = 1 << 7;
// CTRL_REQ / CTRL_STS bits.
const REQ_CMD_READY: u32 = 1 << 0;
const REQ_GO_IDLE: u32 = 1 << 1;
const STS_IDLE: u32 = 1 << 1;

/// InterfaceType CRB, version CRB, 64-byte transfers, CRB supported and
/// selected, vendor 0x1014 (as QEMU reports).
const INTERFACE_ID: u64 = 0x1 | 0x1 << 4 | 0x3 << 11 | 1 << 14 | 0x1 << 17 | 0x1014 << 48;

/// The TPM that executes commands.
pub trait TpmBackend: Send {
    /// Runs one command (a complete TPM 2.0 command) and returns the
    /// complete response.
    fn execute(&mut self, command: &[u8]) -> Vec<u8>;

    /// The machine was reset: the TPM restarts too (it then expects
    /// TPM2_Startup again). The default does nothing.
    fn reset(&mut self) {}
}

/// TPM_RC_FAILURE in a minimal response, for when the backend is gone.
pub fn failure_response() -> Vec<u8> {
    let mut r = vec![0x80, 0x01]; // TPM_ST_NO_SESSIONS
    r.extend(10u32.to_be_bytes());
    r.extend(0x101u32.to_be_bytes()); // TPM_RC_FAILURE
    r
}

pub struct TpmCrb {
    backend: Box<dyn TpmBackend>,
    /// Where the device is mapped (the buffer addresses it reports).
    base: u64,
    loc_assigned: bool,
    idle: bool,
    int_enable: u32,
    buffer: Vec<u8>,
}

impl TpmCrb {
    pub fn new(backend: Box<dyn TpmBackend>) -> Self {
        Self::with_base(backend, TPM_CRB_BASE)
    }

    /// A TPM mapped at `base` instead of the PC address (ARM boards).
    pub fn with_base(backend: Box<dyn TpmBackend>, base: u64) -> Self {
        Self {
            backend,
            base,
            loc_assigned: false,
            idle: true,
            int_enable: 0,
            buffer: vec![0; BUFFER_SIZE],
        }
    }

    /// Machine reset: the interface goes back to idle and the TPM restarts.
    pub fn reset(&mut self) {
        self.loc_assigned = false;
        self.idle = true;
        self.int_enable = 0;
        self.backend.reset();
    }

    fn reg(&self, off: u64) -> u32 {
        match off {
            LOC_STATE => {
                LOC_ESTABLISHED | LOC_REG_VALID | if self.loc_assigned { LOC_ASSIGNED } else { 0 }
            }
            LOC_STS => u32::from(self.loc_assigned),
            INTF_ID => INTERFACE_ID as u32,
            o if o == INTF_ID + 4 => (INTERFACE_ID >> 32) as u32,
            CTRL_STS => {
                if self.idle {
                    STS_IDLE
                } else {
                    0
                }
            }
            INT_ENABLE => self.int_enable,
            CTRL_CMD_SIZE | CTRL_RSP_SIZE => BUFFER_SIZE as u32,
            CTRL_CMD_LADDR | CTRL_RSP_ADDR => (self.base + DATA_BUFFER) as u32,
            // CTRL_REQ and CTRL_START bits clear as soon as the work is done,
            // which is before the guest can look.
            CTRL_EXT | CTRL_REQ | CTRL_CANCEL | CTRL_START | INT_STS | CTRL_CMD_HADDR => 0,
            _ => 0,
        }
    }

    fn write_reg(&mut self, off: u64, v: u32) {
        match off {
            LOC_CTRL => {
                if v & 0x1 != 0 {
                    self.loc_assigned = true;
                }
                if v & 0x2 != 0 {
                    self.loc_assigned = false;
                }
            }
            CTRL_REQ => {
                if v & REQ_CMD_READY != 0 {
                    self.idle = false;
                }
                if v & REQ_GO_IDLE != 0 {
                    self.idle = true;
                }
            }
            INT_ENABLE => self.int_enable = v,
            CTRL_START if v & 1 != 0 => self.start(),
            _ => {}
        }
    }

    fn start(&mut self) {
        // The command's own header says how long it is.
        let len = u32::from_be_bytes([
            self.buffer[2],
            self.buffer[3],
            self.buffer[4],
            self.buffer[5],
        ]) as usize;
        let response = if (10..=BUFFER_SIZE).contains(&len) {
            self.backend.execute(&self.buffer[..len])
        } else {
            failure_response()
        };
        let n = response.len().min(BUFFER_SIZE);
        self.buffer[..n].copy_from_slice(&response[..n]);
    }
}

impl MmioDevice for TpmCrb {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if offset >= 0x1000 {
            // Other localities: not implemented, read as all ones.
            data.fill(0xFF);
            return;
        }
        if offset >= DATA_BUFFER {
            let start = (offset - DATA_BUFFER) as usize;
            for (i, b) in data.iter_mut().enumerate() {
                *b = self.buffer.get(start + i).copied().unwrap_or(0);
            }
            return;
        }
        let v = self.reg(offset & !3).to_le_bytes();
        let s = (offset & 3) as usize;
        for (i, b) in data.iter_mut().enumerate() {
            // An 8-byte read of INTF_ID spans two registers.
            *b = if s + i < 4 {
                v[s + i]
            } else {
                self.reg((offset & !3) + 4).to_le_bytes()[(s + i - 4).min(3)]
            };
        }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> DeviceAction {
        if offset >= 0x1000 {
            return DeviceAction::Continue;
        }
        if offset >= DATA_BUFFER {
            let start = (offset - DATA_BUFFER) as usize;
            for (i, &b) in data.iter().enumerate() {
                if let Some(slot) = self.buffer.get_mut(start + i) {
                    *slot = b;
                }
            }
            return DeviceAction::Continue;
        }
        let mut v = [0u8; 4];
        let s = (offset & 3) as usize;
        for (i, &b) in data.iter().take(4 - s).enumerate() {
            v[s + i] = b;
        }
        self.write_reg(offset & !3, u32::from_le_bytes(v));
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers every command with its own command code as the response code.
    struct Echo;
    impl TpmBackend for Echo {
        fn execute(&mut self, command: &[u8]) -> Vec<u8> {
            let mut r = vec![0x80, 0x01];
            r.extend(10u32.to_be_bytes());
            r.extend_from_slice(&command[6..10]);
            r
        }
    }

    fn rd32(t: &mut TpmCrb, off: u64) -> u32 {
        let mut b = [0u8; 4];
        t.read(off, &mut b);
        u32::from_le_bytes(b)
    }

    fn wr32(t: &mut TpmCrb, off: u64, v: u32) {
        t.write(off, &v.to_le_bytes());
    }

    #[test]
    fn identifies_as_crb() {
        let mut t = TpmCrb::new(Box::new(Echo));
        let mut id = [0u8; 8];
        t.read(INTF_ID, &mut id);
        let id = u64::from_le_bytes(id);
        assert_eq!(id & 0xF, 1);
        assert_ne!(id & (1 << 14), 0);
        assert_eq!(rd32(&mut t, CTRL_CMD_LADDR), 0xFED4_0080);
        assert_eq!(rd32(&mut t, CTRL_CMD_SIZE), 0xF80);
        assert_eq!(rd32(&mut t, 0x1000), 0xFFFF_FFFF);
    }

    #[test]
    fn command_round_trip() {
        let mut t = TpmCrb::new(Box::new(Echo));
        wr32(&mut t, LOC_CTRL, 1);
        assert_eq!(rd32(&mut t, LOC_STS) & 1, 1);
        assert_ne!(rd32(&mut t, LOC_STATE) & LOC_ASSIGNED, 0);
        wr32(&mut t, CTRL_REQ, REQ_CMD_READY);
        assert_eq!(rd32(&mut t, CTRL_REQ), 0);
        assert_eq!(rd32(&mut t, CTRL_STS) & STS_IDLE, 0);
        // TPM2_GetRandom(8): tag, size 12, code 0x17B, bytes requested.
        let cmd = [0x80, 0x01, 0, 0, 0, 12, 0, 0, 0x01, 0x7B, 0, 8];
        t.write(DATA_BUFFER, &cmd);
        wr32(&mut t, CTRL_START, 1);
        assert_eq!(rd32(&mut t, CTRL_START), 0);
        let mut rsp = [0u8; 10];
        t.read(DATA_BUFFER, &mut rsp);
        assert_eq!(rsp, [0x80, 0x01, 0, 0, 0, 10, 0, 0, 0x01, 0x7B]);
        wr32(&mut t, CTRL_REQ, REQ_GO_IDLE);
        assert_eq!(rd32(&mut t, CTRL_STS) & STS_IDLE, STS_IDLE);
    }
}
