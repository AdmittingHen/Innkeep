// SPDX-License-Identifier: GPL-2.0-or-later
//! Boots the demo guest on the emulator through the full device stack.

use std::sync::Arc;

use innkeep_core::devices::{ExitDevice, Serial16550, SharedBuffer, COM1_PORT, EXIT_PORT};
use innkeep_core::{
    Accelerator, CpuEntry, GuestMemory, PioBus, RealModeEntry, RunOutcome, VmConfig, Vmm,
};
use innkeep_emu::EmuAccelerator;

const GUEST: &[u8] = include_bytes!("../../../guests/hello.bin");

#[test]
fn demo_guest_prints_and_passes_self_test() {
    let memory = Arc::new(GuestMemory::new(1 << 20).unwrap());
    memory.write(0x1000, GUEST).unwrap();
    let mut vm = EmuAccelerator
        .create_vm(Arc::clone(&memory), &VmConfig::default())
        .unwrap();
    let mut vcpu = vm
        .create_vcpu(0, &CpuEntry::RealMode(RealModeEntry::flat(0x1000)))
        .unwrap();

    let console = SharedBuffer::new();
    let mut bus = PioBus::new();
    bus.insert(
        COM1_PORT,
        8,
        Box::new(Serial16550::new(Box::new(console.clone()))),
    );
    bus.insert(EXIT_PORT, 1, Box::new(ExitDevice));
    let mut vmm = Vmm::new(bus);
    vmm.max_exits = Some(100_000);

    assert_eq!(vmm.run(vcpu.as_mut()).unwrap(), RunOutcome::PoweredOff(0));
    assert_eq!(
        console.to_string_lossy(),
        "Hello from an Innkeep guest!\r\nsum(1..100) = 5050\r\nself-test passed\r\n"
    );
}

#[test]
fn runaway_guest_is_stopped_by_exit_limit() {
    // jmp $  (an infinite loop with no I/O)
    let memory = Arc::new(GuestMemory::new(1 << 20).unwrap());
    memory.write(0x1000, &[0xEB, 0xFE]).unwrap();
    let mut vm = EmuAccelerator
        .create_vm(Arc::clone(&memory), &VmConfig::default())
        .unwrap();
    let mut vcpu = vm
        .create_vcpu(0, &CpuEntry::RealMode(RealModeEntry::flat(0x1000)))
        .unwrap();
    let mut vmm = Vmm::new(PioBus::new());
    vmm.max_exits = Some(3);
    assert_eq!(vmm.run(vcpu.as_mut()).unwrap(), RunOutcome::ExitLimit);
}
