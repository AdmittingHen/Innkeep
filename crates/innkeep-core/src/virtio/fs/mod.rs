// SPDX-License-Identifier: GPL-2.0-or-later
//! virtio-fs: a host folder shared with the guest (virtio 1.2, section
//! 5.11). The guest speaks FUSE over the device's queues; [`fuse`] answers
//! from the host folder. Linux mounts it with `mount -t virtiofs TAG DIR`;
//! Windows needs the virtio-win virtiofs driver and WinFsp.

pub mod fuse;

use std::path::Path;

use super::{read_config_bytes, Queue, VirtioDevice, F_VERSION_1};
use crate::memory::GuestMemory;

pub const TYPE_FS: u32 = 26;
const QUEUE_SIZE: u16 = 1024;
/// Longest tag (the config field's size).
pub const MAX_TAG: usize = 36;

pub struct VirtioFs {
    config: Vec<u8>,
    server: fuse::Server,
}

impl VirtioFs {
    /// Shares `root` with the guest under `tag`.
    pub fn new(tag: &str, root: &Path, read_only: bool) -> std::io::Result<Self> {
        if tag.is_empty() || tag.len() > MAX_TAG {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("share tag must be 1-{MAX_TAG} bytes"),
            ));
        }
        let mut config = vec![0u8; MAX_TAG + 4];
        config[..tag.len()].copy_from_slice(tag.as_bytes());
        config[MAX_TAG..].copy_from_slice(&1u32.to_le_bytes()); // one request queue
        Ok(Self {
            config,
            server: fuse::Server::new(root, read_only)?,
        })
    }
}

impl VirtioDevice for VirtioFs {
    fn device_type(&self) -> u32 {
        TYPE_FS
    }

    fn features(&self) -> u64 {
        F_VERSION_1
    }

    fn queue_max_sizes(&self) -> Vec<u16> {
        // The high-priority queue (FORGET, INTERRUPT) and one request queue.
        vec![QUEUE_SIZE, QUEUE_SIZE]
    }

    fn read_config(&self, offset: u64, data: &mut [u8]) {
        read_config_bytes(&self.config, offset, data);
    }

    fn process_queue(&mut self, index: usize, queues: &mut [Queue], mem: &GuestMemory) -> bool {
        let Some(queue) = queues.get_mut(index) else {
            return false;
        };
        let mut used = false;
        while let Some(chain) = queue.pop(mem) {
            let reply = chain
                .read_all(mem, fuse::MAX_REQUEST)
                .map(|req| self.server.handle(&req))
                .unwrap_or_default();
            let written = chain.write_all(mem, &reply);
            queue.add_used(mem, chain.head, written as u32);
            used = true;
        }
        used
    }

    fn reset(&mut self) {
        self.server.reset();
    }
}
