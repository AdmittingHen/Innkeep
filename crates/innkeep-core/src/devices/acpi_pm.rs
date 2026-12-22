// SPDX-License-Identifier: GPL-2.0-or-later
//! Power management for hardware-reduced ACPI: the FADT's sleep control,
//! sleep status and reset registers. Entering S5 (soft off) powers the VM
//! off; writing the reset value resets it.
//!
//! It also holds the event register of the ACPI Generic Event Device
//! (GED), through which the host presses the VM's power button: the GED
//! interrupt fires, and the DSDT's `_EVT` method reads this register and
//! notifies the power button device, so the guest OS shuts down cleanly.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use crate::backend::IrqLine;
use crate::bus::{DeviceAction, PioDevice};

/// Offset of the GED event register (read to fetch and clear events).
pub const GED_EVENT_OFFSET: u16 = 4;
/// GED event bit: the power button was pressed.
pub const GED_POWER_BUTTON: u8 = 1;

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
    events: Arc<AtomicU8>,
}

/// Presses the VM's power button from another thread.
#[derive(Clone)]
pub struct PowerButton {
    events: Arc<AtomicU8>,
    irq: Arc<dyn IrqLine>,
    gsi: u32,
}

impl PowerButton {
    pub fn press(&self) {
        self.events.fetch_or(GED_POWER_BUTTON, Ordering::SeqCst);
        // The GED interrupt is edge-triggered.
        self.irq.set_level(self.gsi, true);
        self.irq.set_level(self.gsi, false);
    }
}

impl AcpiPm {
    /// `s5_type` must match the DSDT's `_S5` package; `reset_value` the
    /// FADT's RESET_VALUE.
    pub fn new(s5_type: u8, reset_value: u8) -> Self {
        Self {
            s5_type,
            reset_value,
            events: Arc::new(AtomicU8::new(0)),
        }
    }

    /// A handle that presses the power button by raising `gsi` (the GED
    /// interrupt in the DSDT).
    pub fn power_button(&self, irq: Arc<dyn IrqLine>, gsi: u32) -> PowerButton {
        PowerButton {
            events: Arc::clone(&self.events),
            irq,
            gsi,
        }
    }
}

impl PioDevice for AcpiPm {
    fn read(&mut self, offset: u16, _size: u8) -> u32 {
        match offset {
            SLEEP_STATUS => 0,
            GED_EVENT_OFFSET => u32::from(self.events.swap(0, Ordering::SeqCst)),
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

    #[test]
    fn power_button_raises_the_ged_interrupt_and_sets_the_event() {
        use std::sync::Mutex;
        #[derive(Default)]
        struct Lines(Mutex<Vec<(u32, bool)>>);
        impl IrqLine for Lines {
            fn set_level(&self, irq: u32, high: bool) {
                self.0.lock().unwrap().push((irq, high));
            }
        }
        let lines = Arc::new(Lines::default());
        let mut pm = AcpiPm::new(5, 1);
        let button = pm.power_button(lines.clone(), 9);
        assert_eq!(pm.read(GED_EVENT_OFFSET, 1), 0);
        button.press();
        assert_eq!(*lines.0.lock().unwrap(), vec![(9, true), (9, false)]);
        assert_eq!(pm.read(GED_EVENT_OFFSET, 1), u32::from(GED_POWER_BUTTON));
        assert_eq!(pm.read(GED_EVENT_OFFSET, 1), 0);
    }
}
