// SPDX-License-Identifier: GPL-2.0-or-later
//! Device models. Each one is plain Rust with no backend knowledge.

pub mod acpi_pm;
pub mod acpi_timer;
pub mod cfi_flash;
pub mod cmos;
pub mod debugcon;
pub mod exit;
pub mod i8042;
pub mod serial;
pub mod tpm_crb;

pub use acpi_pm::AcpiPm;
pub use acpi_timer::{AcpiTimer, ACPI_TIMER_PORT, ACPI_TIMER_PORT_LEN};
pub use cfi_flash::{CfiFlash, VARS_FLASH_BASE, VARS_FLASH_SIZE};
pub use cmos::{Cmos, CMOS_PORT, CMOS_PORT_LEN};
pub use debugcon::{DebugCon, DEBUGCON_PORT};
pub use exit::{ExitDevice, EXIT_PORT};
pub use i8042::{I8042Keyboard, I8042, I8042_DATA_PORT, I8042_PORT_LEN, KEYBOARD_IRQ};
pub use serial::{Serial16550, SharedBuffer, COM1_IRQ, COM1_PORT};
pub use tpm_crb::{TpmBackend, TpmCrb, TPM_CRB_BASE, TPM_CRB_CONTROL, TPM_CRB_SIZE};
