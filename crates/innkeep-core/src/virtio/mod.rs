// SPDX-License-Identifier: GPL-2.0-or-later
//! Virtio devices: the standard paravirtual disk, network and other
//! devices that Linux (and, with drivers, Windows) supports out of the box.
//!
//! Devices plug into a transport. Today that is virtio-mmio, which Linux
//! finds through `virtio_mmio.device=` on its command line; virtio-pci
//! arrives with the PCI bus.

pub mod block;
pub mod console;
pub mod fs;
pub mod input;
pub mod mmio;
pub mod net;
pub mod queue;
#[cfg(target_os = "linux")]
pub mod tap;

pub use block::VirtioBlock;
pub use console::{PortEvent, VirtioConsole};
pub use fs::VirtioFs;
pub use input::{VirtioInput, VirtioTablet};
pub use mmio::{cmdline_entry, VirtioMmio, MMIO_REGION_SIZE};
pub use net::{mac_from_seed, NetBackend, VirtioNet};
pub use queue::{Descriptor, DescriptorChain, Queue};

use crate::memory::GuestMemory;

/// Device types (virtio 1.x, section 5).
pub const TYPE_NET: u32 = 1;
pub const TYPE_BLOCK: u32 = 2;

/// Feature bits shared by all devices.
pub const F_VERSION_1: u64 = 1 << 32;

/// What a device implements; the transport does the rest.
pub trait VirtioDevice: Send {
    fn device_type(&self) -> u32;
    /// Feature bits offered to the driver (must include [`F_VERSION_1`]).
    fn features(&self) -> u64;
    /// Largest size of each queue; the length is the number of queues.
    fn queue_max_sizes(&self) -> Vec<u16>;
    /// Reads the device-specific configuration space.
    fn read_config(&self, offset: u64, data: &mut [u8]);
    fn write_config(&mut self, _offset: u64, _data: &[u8]) {}
    /// The driver notified queue `index`. Returns whether any buffers were
    /// returned through the used ring (so the guest should be interrupted).
    fn process_queue(&mut self, index: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool;
    /// The driver reset the device.
    fn reset(&mut self) {}
    /// Queues (a bit mask) that got used buffers since the last call other
    /// than the one being processed (e.g. a reply on another queue), so the
    /// transport interrupts them too.
    fn take_other_used(&mut self) -> u64 {
        0
    }
}

/// Copies `src` (a config structure) into `data` from `offset`, padding
/// reads past the end with zeros.
pub(crate) fn read_config_bytes(src: &[u8], offset: u64, data: &mut [u8]) {
    data.fill(0);
    let off = offset as usize;
    if off < src.len() {
        let n = data.len().min(src.len() - off);
        data[..n].copy_from_slice(&src[off..off + n]);
    }
}
