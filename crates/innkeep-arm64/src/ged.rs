// SPDX-License-Identifier: GPL-2.0-or-later
//! The power button: an ACPI Generic Event Device (ACPI0013), which is how
//! hardware-reduced ACPI machines (ARM servers, and QEMU's virt board)
//! raise events. Pressing the button sets a bit in a one-byte event
//! register and raises an interrupt; the DSDT's `_EVT` reads the register
//! (which clears it and lowers the interrupt) and notifies the PNP0C0C
//! power button, so Windows and Linux shut down cleanly.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;

use innkeep_core::bus::{DeviceAction, MmioDevice};

use crate::gic::Gic;

/// Event bit for the power button.
pub const POWER_BUTTON: u8 = 1;

/// The event register's MMIO frame.
pub struct Ged {
    events: Arc<AtomicU8>,
    gic: Arc<Gic>,
    spi: u32,
}

/// Presses the power button (from the host's control channel).
#[derive(Clone)]
pub struct PowerButton {
    events: Arc<AtomicU8>,
    gic: Arc<Gic>,
    spi: u32,
}

impl PowerButton {
    pub fn press(&self) {
        self.events.fetch_or(POWER_BUTTON, Ordering::SeqCst);
        // Level-triggered: held until the guest reads the register.
        self.gic.set_spi(self.spi as usize, true);
    }
}

impl Ged {
    pub fn new(gic: Arc<Gic>, spi: u32) -> (Self, PowerButton) {
        let events = Arc::new(AtomicU8::new(0));
        let button = PowerButton {
            events: Arc::clone(&events),
            gic: Arc::clone(&gic),
            spi,
        };
        (Self { events, gic, spi }, button)
    }
}

impl MmioDevice for Ged {
    fn read(&mut self, offset: u64, data: &mut [u8]) {
        data.fill(0);
        if offset == 0 {
            // Reading takes the events and lowers the interrupt.
            data[0] = self.events.swap(0, Ordering::SeqCst);
            self.gic.set_spi(self.spi as usize, false);
            if data[0] != 0 && std::env::var_os("INNKEEP_DEBUG_ARM").is_some() {
                eprintln!("[innkeep] arm64: the guest took the power button event");
            }
        }
    }

    fn write(&mut self, _offset: u64, _data: &[u8]) -> DeviceAction {
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn press_then_read_clears() {
        let gic = Gic::new(1);
        let (mut ged, button) = Ged::new(Arc::clone(&gic), 9);
        let mut b = [0u8; 1];
        ged.read(0, &mut b);
        assert_eq!(b[0], 0);
        button.press();
        ged.read(0, &mut b);
        assert_eq!(b[0], POWER_BUTTON);
        ged.read(0, &mut b);
        assert_eq!(b[0], 0);
    }
}
