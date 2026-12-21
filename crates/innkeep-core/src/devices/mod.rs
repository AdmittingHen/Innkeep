// SPDX-License-Identifier: GPL-2.0-or-later
//! Device models. Each one is plain Rust with no backend knowledge.

pub mod exit;
pub mod serial;

pub use exit::{ExitDevice, EXIT_PORT};
pub use serial::{Serial16550, SharedBuffer, COM1_PORT};
