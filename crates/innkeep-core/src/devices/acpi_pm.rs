// SPDX-License-Identifier: GPL-2.0-or-later
//! Power management for hardware-reduced ACPI: the FADT's sleep control,
//! sleep status and reset registers. Entering S5 (soft off) powers the VM
//! off; writing the reset value resets it.

use crate::bus::{DeviceAction, PioDevice};

const SLEEP_CONTROL: u16 = 0;
const SLEEP_STATUS: u16 = 1;
/// The reset value is written to the same register as sleep control (it
/// never has SLP_EN set), as on Cloud Hypervisor's shutdown device.
const RESET: u16 = 0;

const SLP_EN: u8 = 0x20;
const SLP_TYP_SHIFT: u8 = 2;
const SLP_TYP_MASK: u8 = 0x07;

pub struct AcpiPm {
    s5_type: u8,
    reset_value: u8,
}

impl AcpiPm {
    /// `s5_type` must match the DSDT's `_S5` package; `reset_value` the
    /// FADT's RESET_VALUE.
    pub fn new(s5_type: u8, reset_value: u8) -> Self {
        Self {
            s5_type,
            reset_value,
        }
    }
}

impl PioDevice for AcpiPm {
    fn read(&mut self, offset: u16, _size: u8) -> u32 {
        match offset {
            SLEEP_STATUS => 0,
            _ => 0,
        }
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) -> DeviceAction {
        let v = value as u8;
        match offset {
            SLEEP_CONTROL if v & SLP_EN != 0 => {
                if (v >> SLP_TYP_SHIFT) & SLP_TYP_MASK == self.s5_type {
                    DeviceAction::PowerOff(0)
                } else {
                    // Other sleep states (S1-S4) aren't supported yet.
                    DeviceAction::Continue
                }
            }
            RESET if v == self.reset_value => DeviceAction::Reset,
            _ => DeviceAction::Continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn s5_powers_off_and_reset_resets() {
        let mut pm = AcpiPm::new(5, 1);
        assert_eq!(pm.write(SLEEP_CONTROL, 1, 5 << 2), DeviceAction::Continue);
        assert_eq!(
            pm.write(SLEEP_CONTROL, 1, (5 << 2) | 0x20),
            DeviceAction::PowerOff(0)
        );
        assert_eq!(
            pm.write(SLEEP_CONTROL, 1, (3 << 2) | 0x20),
            DeviceAction::Continue
        );
        assert_eq!(pm.write(RESET, 1, 1), DeviceAction::Reset);
        assert_eq!(pm.write(RESET, 1, 2), DeviceAction::Continue);
        assert_eq!(pm.read(SLEEP_STATUS, 1), 0);
    }
}
