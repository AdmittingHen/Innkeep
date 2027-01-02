// SPDX-License-Identifier: GPL-2.0-or-later
//! An ARM64 machine emulated in software, so ARM64 guests run on any host
//! (an x86 PC included). It follows QEMU's `virt` board, so the same UEFI
//! firmware (edk2's ArmVirtQemu, "AAVMF") runs on it: RAM, two CFI flash
//! chips (firmware code and variables), a GICv2 or GICv3 interrupt controller, the
//! generic timer, a PL011 serial port, a PL031 clock, PSCI firmware calls
//! and virtio-mmio devices, described to the guest by a device tree. It
//! boots UEFI firmware or Linux `Image` kernels directly.
//!
//! Memory map (as on QEMU's `virt`):
//!
//! | address        | what                                        |
//! |----------------|---------------------------------------------|
//! | 0              | flash 0: UEFI firmware code (64 MiB)        |
//! | 0x0400_0000    | flash 1: UEFI variables (64 MiB)            |
//! | 0x0800_0000    | GIC distributor                             |
//! | 0x0801_0000    | GICv2 CPU interface                         |
//! | 0x0802_0000    | GICv2m MSI frame (SPIs 48-111)              |
//! | 0x0808_0000    | GICv3 ITS                                   |
//! | 0x080a_0000    | GICv3 redistributors (128 KiB per CPU)      |
//! | 0x0900_0000    | PL011 UART (SPI 1)                          |
//! | 0x0901_0000    | PL031 real-time clock (SPI 2)               |
//! | 0x0902_0000    | fw_cfg (QEMU firmware configuration)        |
//! | 0x0a00_0000... | virtio-mmio devices, 0x200 apart (SPI 16...) |
//! | 0x0c00_0000    | TPM 2.0 (CRB interface), with --tpm         |
//! | 0x1000_0000    | PCIe memory window (BARs)                   |
//! | 0x3f00_0000    | PCIe configuration space (ECAM); INTx SPI 3-6 |
//! | 0x4000_0000    | RAM; the kernel 2 MiB in                    |

// The JIT's bookkeeping (fast TLB, block exits) goes unused on hosts with
// no JIT.
#![cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]

pub mod acpi;
pub mod cpu;
pub mod fdt;
pub mod flash;
pub mod fw_cfg;
pub mod ged;
pub mod gic;
#[cfg(target_arch = "x86_64")]
mod jit;
#[cfg(target_os = "linux")]
mod kvm;

/// Why translated code was thrown away: stores to its pages, IC IVAU,
/// IC IALLU (INNKEEP_DEBUG_ARM's statistics).
pub(crate) static CODE_INVAL: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];
pub mod mmu;
pub mod pcie;
pub mod pl011;
pub mod pl031;
pub mod pmu;
mod simd;
pub mod smbios;
pub mod varstore;

use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use innkeep_core::bus::{DeviceAction, MmioBus, Shared};
use innkeep_core::memory::GuestMemory;
use innkeep_core::virtio::{VirtioDevice, VirtioMmio};

use cpu::{Cpu, Stop};
use gic::{Gic, GicLines};

pub const FLASH_SIZE: u64 = 0x0400_0000;
pub const FLASH_CODE_BASE: u64 = 0;
pub const FLASH_VARS_BASE: u64 = 0x0400_0000;
pub const GICD_BASE: u64 = 0x0800_0000;
pub const GICC_BASE: u64 = 0x0801_0000;
pub const V2M_BASE: u64 = 0x0802_0000;
pub const ITS_BASE: u64 = 0x0808_0000;
pub const GICR_BASE: u64 = 0x080A_0000;
pub const UART_BASE: u64 = 0x0900_0000;
pub const UART_SPI: u32 = 1;
pub const RTC_BASE: u64 = 0x0901_0000;
pub const RTC_SPI: u32 = 2;
pub const FW_CFG_BASE: u64 = 0x0902_0000;
/// The power button's event register (an ACPI GED), as on QEMU's virt.
pub const GED_BASE: u64 = 0x0908_0000;
pub const GED_SPI: u32 = 9;
/// Where QEMU's platform bus puts a TPM.
pub const TPM_BASE: u64 = 0x0c00_0000;
pub const VIRTIO_BASE: u64 = 0x0a00_0000;
pub const VIRTIO_STRIDE: u64 = 0x200;
pub const VIRTIO_SLOTS: usize = 32;
pub const VIRTIO_FIRST_SPI: u32 = 16;
pub const RAM_BASE: u64 = 0x4000_0000;
pub const MAX_RAM: u64 = 16 << 30;
const KERNEL_ADDR: u64 = RAM_BASE + 0x20_0000;

/// Guest-physical memory as the CPUs see it: RAM, else devices.
pub struct Bus {
    /// Host address of guest RAM (guest address `ram_base`).
    ram: *mut u8,
    ram_base: u64,
    ram_size: u64,
    memory: Arc<GuestMemory>,
    mmio: Mutex<MmioBus>,
    /// Bumped by TLB invalidations; every CPU flushes when it changes.
    tlb_gen: AtomicU64,
    /// More than one CPU: barriers need real fences.
    pub smp: bool,
    /// Serialises 128-bit store-exclusives.
    pair_lock: Mutex<()>,
    /// Per RAM page: a generation bumped when code on it may have changed,
    /// and whether the JIT translated code from it.
    page_gen: Box<[std::sync::atomic::AtomicU32]>,
    has_code: Box<[std::sync::atomic::AtomicBool]>,
    /// Bumped to throw all translated code away (IC IALLU).
    code_gen: std::sync::atomic::AtomicU32,
    /// Bumped when a page becomes code: CPUs drop their fast TLBs, whose
    /// write entries would let stores skip the code check.
    ftlb_epoch: AtomicU64,
}

// SAFETY: `ram` points into `memory`, which the Bus keeps alive; guest
// memory is shared between CPUs as on real hardware.
unsafe impl Send for Bus {}
unsafe impl Sync for Bus {}

impl Bus {
    pub(crate) fn new(memory: Arc<GuestMemory>, mmio: MmioBus, smp: bool) -> Self {
        let pages = memory_pages(&memory);
        Self {
            ram: memory.host_address() as *mut u8,
            ram_base: memory.base(),
            ram_size: memory.size() as u64,
            memory,
            mmio: Mutex::new(mmio),
            tlb_gen: AtomicU64::new(0),
            smp,
            pair_lock: Mutex::new(()),
            page_gen: (0..pages)
                .map(|_| std::sync::atomic::AtomicU32::new(0))
                .collect(),
            has_code: (0..pages)
                .map(|_| std::sync::atomic::AtomicBool::new(false))
                .collect(),
            code_gen: std::sync::atomic::AtomicU32::new(0),
            ftlb_epoch: AtomicU64::new(0),
        }
    }

    pub fn ram_size(&self) -> u64 {
        self.ram_size
    }

    /// Host address that guest address 0 would have if RAM started there:
    /// add a guest RAM address to get its host address.
    pub fn ram_host(&self) -> u64 {
        (self.ram as u64).wrapping_sub(self.ram_base)
    }

    /// Whether `size` bytes at `pa` are RAM; gives the offset into RAM.
    #[inline]
    pub fn ram_offset(&self, pa: u64, size: u64) -> Option<u64> {
        let off = pa.wrapping_sub(self.ram_base);
        off.checked_add(size)
            .is_some_and(|e| e <= self.ram_size)
            .then_some(off)
    }

    #[inline]
    fn page(&self, pa: u64) -> usize {
        (pa.wrapping_sub(self.ram_base) >> 12) as usize
    }

    pub fn is_code(&self, pa: u64) -> bool {
        self.has_code
            .get(self.page(pa))
            .is_some_and(|f| f.load(Ordering::Relaxed))
    }

    /// Makes every CPU drop (and check) its fast TLB at its next block.
    pub fn bump_ftlb_epoch(&self) {
        self.ftlb_epoch.fetch_add(1, Ordering::AcqRel);
    }

    pub fn ftlb_epoch(&self) -> u64 {
        self.ftlb_epoch.load(Ordering::Relaxed)
    }

    /// The JIT translated code from this page.
    pub fn mark_code(&self, pa: u64) {
        if let Some(f) = self.has_code.get(self.page(pa)) {
            if !f.swap(true, Ordering::AcqRel) {
                self.ftlb_epoch.fetch_add(1, Ordering::AcqRel);
            }
        }
    }

    pub fn page_generation(&self, pa: u64) -> u32 {
        self.page_gen
            .get(self.page(pa))
            .map_or(0, |g| g.load(Ordering::Acquire))
    }

    pub fn code_generation(&self) -> u32 {
        self.code_gen.load(Ordering::Acquire)
    }

    pub fn invalidate_page(&self, pa: u64) {
        if let Some(g) = self.page_gen.get(self.page(pa)) {
            g.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// IC IALLU. Every write to RAM is already tracked (the CPUs' stores
    /// and devices' DMA, through [`dma_written`](Self::dma_written)), so
    /// translated code is dropped page by page as it changes and this has
    /// nothing left to do. Windows issues tens of thousands of them, and
    /// throwing everything away each time was most of its JIT time.
    /// INNKEEP_JIT_IALLU=1 brings the old behaviour back, for debugging.
    pub fn invalidate_code(&self) {
        if self.strict_ic() {
            self.code_gen.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// INNKEEP_JIT_IALLU=1: IC IALLU and IC IVAU throw translated code away
    /// as on hardware without the write tracking (for debugging).
    pub fn strict_ic(&self) -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("INNKEEP_JIT_IALLU").is_ok_and(|v| v == "1"))
    }

    /// A device wrote `len` bytes at `pa` (DMA): code translated from
    /// those pages is stale.
    pub fn dma_written(&self, pa: u64, len: usize) {
        if len == 0 {
            return;
        }
        let first = pa & !0xFFF;
        let last = (pa + len as u64 - 1) & !0xFFF;
        let mut page = first;
        while page <= last {
            self.code_written(page);
            page += 0x1000;
        }
    }

    /// A store to RAM: translated code there is stale.
    #[inline]
    fn code_written(&self, pa: u64) {
        if let Some(f) = self.has_code.get(self.page(pa)) {
            if f.load(Ordering::Relaxed) {
                f.store(false, Ordering::Relaxed);
                crate::CODE_INVAL[0].fetch_add(1, Ordering::Relaxed);
                self.invalidate_page(pa);
            }
        }
    }

    pub fn memory(&self) -> &Arc<GuestMemory> {
        &self.memory
    }

    #[inline]
    pub fn read(&self, pa: u64, size: usize) -> u64 {
        if let Some(off) = self.ram_offset(pa, size as u64) {
            // SAFETY: in bounds of guest RAM.
            unsafe {
                let p = self.ram.add(off as usize);
                match size {
                    1 => u64::from(*p),
                    2 => u64::from(std::ptr::read_unaligned(p as *const u16)),
                    4 => u64::from(std::ptr::read_unaligned(p as *const u32)),
                    _ => std::ptr::read_unaligned(p as *const u64),
                }
            }
        } else {
            let mut b = [0u8; 8];
            self.mmio.lock().expect("bus lock").read(pa, &mut b[..size]);
            u64::from_le_bytes(b)
        }
    }

    #[inline]
    pub fn write(&self, pa: u64, size: usize, v: u64) -> Option<Stop> {
        if let Some(off) = self.ram_offset(pa, size as u64) {
            self.code_written(pa);
            // SAFETY: in bounds of guest RAM.
            unsafe {
                let p = self.ram.add(off as usize);
                match size {
                    1 => *p = v as u8,
                    2 => std::ptr::write_unaligned(p as *mut u16, v as u16),
                    4 => std::ptr::write_unaligned(p as *mut u32, v as u32),
                    _ => std::ptr::write_unaligned(p as *mut u64, v),
                }
            }
            None
        } else {
            let b = v.to_le_bytes();
            match self.mmio.lock().expect("bus lock").write(pa, &b[..size]) {
                DeviceAction::Continue => None,
                DeviceAction::PowerOff(c) => Some(Stop::PowerOff(c)),
                DeviceAction::Reset => Some(Stop::Reset),
            }
        }
    }

    #[inline]
    pub fn fetch(&self, pa: u64) -> u32 {
        self.read(pa, 4) as u32
    }

    pub fn tlb_flush(&self) {
        self.tlb_gen.fetch_add(1, Ordering::SeqCst);
    }

    #[inline]
    pub fn tlb_generation(&self) -> u64 {
        self.tlb_gen.load(Ordering::Relaxed)
    }

    /// Store-exclusive: writes `new` if memory still holds `old`.
    pub fn compare_exchange(&self, pa: u64, size: usize, old: u128, new: u128) -> bool {
        use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU8};
        let Some(off) = self.ram_offset(pa, size as u64) else {
            // Devices: no reservation to lose.
            let _ = self.write(pa, size.min(8), new as u64);
            return true;
        };
        self.code_written(pa);
        // SAFETY: in bounds of guest RAM and naturally aligned (checked by
        // the caller), as the atomic types need.
        unsafe {
            let p = self.ram.add(off as usize);
            let sc = Ordering::SeqCst;
            match size {
                1 => AtomicU8::from_ptr(p)
                    .compare_exchange(old as u8, new as u8, sc, sc)
                    .is_ok(),
                2 => AtomicU16::from_ptr(p as *mut u16)
                    .compare_exchange(old as u16, new as u16, sc, sc)
                    .is_ok(),
                4 => AtomicU32::from_ptr(p as *mut u32)
                    .compare_exchange(old as u32, new as u32, sc, sc)
                    .is_ok(),
                8 => AtomicU64::from_ptr(p as *mut u64)
                    .compare_exchange(old as u64, new as u64, sc, sc)
                    .is_ok(),
                _ => cas128(p, old, new, &self.pair_lock),
            }
        }
    }
}

fn memory_pages(m: &GuestMemory) -> usize {
    m.size().div_ceil(4096)
}

/// Asks a running machine to reset or power off from outside (the host's
/// controls), as a reset button or pulling the plug would.
#[derive(Default)]
pub struct HostRequest {
    pending: Mutex<Option<Exit>>,
}

impl HostRequest {
    pub fn request(&self, e: Exit) {
        *self.pending.lock().expect("host request") = Some(e);
    }

    fn take(&self) -> Option<Exit> {
        self.pending.lock().expect("host request").take()
    }
}

/// How the guest ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    PowerOff(u32),
    Reset,
}

pub struct Config {
    pub memory: u64,
    pub cpus: usize,
    pub boot: Boot,
    /// Put virtio devices on PCI (virtio-pci) rather than virtio-mmio.
    pub virtio_pci: bool,
    /// Restart when the guest resets, instead of stopping.
    pub reboot: bool,
    /// Give firmware ACPI tables (through fw_cfg), so operating systems
    /// use ACPI rather than the device tree.
    pub acpi: bool,
    /// The interrupt controller: 2 (GICv2, with a GICv2m MSI frame) or 3
    /// (GICv3; MSIs through the distributor's message-based SPIs).
    pub gic_version: u8,
    /// Run the guest's code on the host CPU through KVM (Linux on ARM64
    /// hosts) rather than the software CPU.
    pub kvm: bool,
    /// The real-time clock's distance from UTC, in seconds (the host's
    /// local-time offset for Windows guests; 0 keeps it in UTC).
    pub rtc_offset: i64,
}

/// Whether ARM64 guests can run on KVM on this host, and if not, why.
pub fn kvm_available() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    return kvm::probe();
    #[cfg(not(target_os = "linux"))]
    Err("KVM needs a Linux host".into())
}

/// What the machine starts.
pub enum Boot {
    /// A Linux kernel `Image`, entered directly with a device tree.
    Kernel {
        kernel: Vec<u8>,
        initrd: Option<Vec<u8>>,
        cmdline: String,
    },
    /// UEFI firmware in flash 0 (edk2 ArmVirtQemu); its variables in flash 1.
    Firmware {
        code: Vec<u8>,
        vars: flash::VarStore,
    },
}

struct VirtioSlot {
    base: u64,
    spi: u32,
}

pub struct Machine {
    memory: Arc<GuestMemory>,
    mmio: MmioBus,
    gic: Arc<Gic>,
    pub uart: pl011::Pl011,
    /// The ACPI power button (for a clean shutdown from the host).
    pub power_button: ged::PowerButton,
    virtio: Vec<VirtioSlot>,
    pci: Arc<Mutex<innkeep_core::pci::PciBus>>,
    fw_cfg: Arc<Mutex<fw_cfg::FwCfg>>,
    tpm: bool,
    /// A ramfb display, offered to the firmware through fw_cfg.
    ramfb: Option<innkeep_core::display::Display>,
    intx_counts: Arc<[std::sync::atomic::AtomicU32; 4]>,
    config: Config,
    /// Device resets, run when the guest resets the machine.
    resets: Vec<Box<dyn Fn() + Send>>,
    /// Resets and power-offs asked for by the host.
    host: Arc<HostRequest>,
    /// The firmware's code, for KVM to map read-only.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    firmware: Option<Vec<u8>>,
}

impl Machine {
    pub fn new(mut config: Config, console: Box<dyn Write + Send>) -> Result<Self, String> {
        if config.memory < 64 << 20 || config.memory > MAX_RAM {
            return Err(format!(
                "ARM64 guests take 64 MiB to {} MiB of memory",
                MAX_RAM >> 20
            ));
        }
        let memory = Arc::new(
            GuestMemory::new_at(RAM_BASE, config.memory as usize).map_err(|e| e.to_string())?,
        );
        if config.cpus == 0 || config.cpus > 8 {
            return Err("ARM64 guests take 1 to 8 CPUs".into());
        }
        if !matches!(config.gic_version, 2 | 3) {
            return Err("the GIC version is 2 or 3".into());
        }
        let gic = Gic::with_version(config.cpus, config.gic_version);
        let mut mmio = MmioBus::new();
        mmio.insert(
            GICD_BASE,
            0x10000,
            Box::new(gic::Distributor(Arc::clone(&gic))),
        );
        if config.gic_version == 3 {
            mmio.insert(
                GICR_BASE,
                gic::REDIST_STRIDE * config.cpus as u64,
                Box::new(gic::Redistributors(Arc::clone(&gic))),
            );
            gic.add_its(Arc::clone(&memory));
            mmio.insert(
                ITS_BASE,
                gic::ITS_SIZE,
                Box::new(gic::ItsDevice(Arc::clone(&gic))),
            );
        } else {
            mmio.insert(
                GICC_BASE,
                0x10000,
                Box::new(gic::CpuInterface(Arc::clone(&gic))),
            );
        }
        let uart = pl011::Pl011::new(Arc::new(GicLines(Arc::clone(&gic))), UART_SPI, console);
        mmio.insert(UART_BASE, 0x1000, Box::new(uart.clone()));
        mmio.insert(
            RTC_BASE,
            0x1000,
            Box::new(pl031::Pl031::with_offset(config.rtc_offset)),
        );
        let (ged_dev, power_button) = ged::Ged::new(Arc::clone(&gic), GED_SPI);
        mmio.insert(GED_BASE, 0x1000, Box::new(ged_dev));
        if config.gic_version == 2 {
            mmio.insert(V2M_BASE, 0x1000, Box::new(gic::V2m(Arc::clone(&gic))));
        }
        let mut fw_cfg_dev = fw_cfg::FwCfg::new();
        fw_cfg_dev.set_memory(Arc::clone(&memory));
        let (fw_cfg_dev, fw_cfg) = Shared::new(fw_cfg_dev);
        mmio.insert(FW_CFG_BASE, 0x18, Box::new(fw_cfg_dev));
        let pci = Arc::new(Mutex::new(innkeep_core::pci::PciBus::with_window(
            pcie::PCIE_MMIO_BASE,
        )));
        mmio.insert(
            pcie::PCIE_ECAM_BASE,
            pcie::PCIE_ECAM_SIZE,
            Box::new(innkeep_core::pci::PciEcam(Arc::clone(&pci))),
        );
        mmio.insert(
            pcie::PCIE_MMIO_BASE,
            pcie::PCIE_MMIO_SIZE,
            Box::new(innkeep_core::bus::Shared(Arc::clone(&pci))),
        );
        let mut resets: Vec<Box<dyn Fn() + Send>> = Vec::new();
        let mut firmware = None;
        if let Boot::Firmware { code, vars } = &mut config.boot {
            if config.kvm {
                firmware = Some(code.clone());
            }
            if code.len() as u64 > FLASH_SIZE {
                return Err("the firmware is larger than the 64 MiB flash".into());
            }
            let (code, code_handle) = Shared::new(flash::Flash::new(std::mem::take(code), None));
            let (vars, vars_handle) = Shared::new(flash::Flash::new_vars(vars)?);
            mmio.insert(FLASH_CODE_BASE, FLASH_SIZE, Box::new(code));
            mmio.insert(FLASH_VARS_BASE, FLASH_SIZE, Box::new(vars));
            for f in [code_handle, vars_handle] {
                resets.push(Box::new(move || f.lock().expect("flash lock").reset()));
            }
        }
        Ok(Self {
            memory,
            mmio,
            gic,
            uart,
            power_button,
            virtio: Vec::new(),
            pci,
            fw_cfg,
            tpm: false,
            ramfb: None,
            intx_counts: Arc::new(Default::default()),
            config,
            resets,
            host: Arc::new(HostRequest::default()),
            firmware,
        })
    }

    pub fn memory(&self) -> &Arc<GuestMemory> {
        &self.memory
    }

    /// Adds a virtio device (on PCI or virtio-mmio, as configured).
    pub fn add_virtio<D: VirtioDevice + 'static>(&mut self, device: D) {
        let _ = self.add_virtio_shared(device);
    }

    /// Adds a virtio device and returns a handle to it, for devices fed
    /// from outside (network frames, input events, display resizes).
    pub fn add_virtio_shared<D: VirtioDevice + 'static>(
        &mut self,
        device: D,
    ) -> pcie::VirtioHandle<D> {
        let handle = if self.config.virtio_pci {
            let mut bus = self.pci.lock().expect("pci lock");
            let slot = bus.next_slot().expect("a free PCI slot");
            let spi = pcie::intx_spi(slot);
            let irq = Arc::new(pcie::PciIrq::new(
                Arc::clone(&self.gic),
                Arc::clone(&self.intx_counts),
                slot,
            ));
            let dev = innkeep_core::pci::VirtioPci::new(
                device,
                Arc::clone(&self.memory),
                irq,
                pcie::slot_window(slot),
                Some(spi),
            );
            bus.insert(slot, Box::new(dev));
            pcie::VirtioHandle::Pci(Arc::clone(&self.pci), slot)
        } else {
            let n = self.virtio.len() as u64;
            assert!((n as usize) < VIRTIO_SLOTS, "too many virtio devices");
            let base = VIRTIO_BASE + n * VIRTIO_STRIDE;
            let spi = VIRTIO_FIRST_SPI + n as u32;
            let dev = VirtioMmio::new(device, Arc::clone(&self.memory))
                .with_irq(Arc::new(GicLines(Arc::clone(&self.gic))), spi);
            let (dev, shared) = Shared::new(dev);
            self.mmio.insert(base, VIRTIO_STRIDE, Box::new(dev));
            self.virtio.push(VirtioSlot { base, spi });
            pcie::VirtioHandle::Mmio(shared)
        };
        let h = handle.clone();
        self.resets.push(Box::new(move || h.reset()));
        handle
    }

    /// The machine's SMBIOS UUID: stable for a VM (derived from where its
    /// UEFI variables live), random-looking, version 4.
    fn uuid(&self) -> [u8; 16] {
        use std::hash::{Hash, Hasher};
        let key = match &self.config.boot {
            Boot::Firmware { vars, .. } => vars.path.clone(),
            _ => None,
        };
        let mut u = [0u8; 16];
        for (i, half) in u.chunks_mut(8).enumerate() {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            (i, &key).hash(&mut h);
            half.copy_from_slice(&h.finish().to_le_bytes());
        }
        u[7] = (u[7] & 0x0F) | 0x40; // version 4 (SMBIOS stores the first fields little-endian)
        u[8] = (u[8] & 0x3F) | 0x80; // RFC 4122 variant
        u
    }

    /// Adds a ramfb display: the firmware puts a framebuffer in guest RAM
    /// and tells us where through fw_cfg; operating systems keep drawing
    /// to it (Windows' basic display driver does). Firmware boots only.
    pub fn add_ramfb(&mut self, display: innkeep_core::display::Display) {
        self.ramfb = Some(display);
    }

    /// A handle for resetting or powering off the running machine.
    pub fn host_request(&self) -> Arc<HostRequest> {
        Arc::clone(&self.host)
    }

    /// Runs `f` when the guest resets the machine, before the devices
    /// reset (so the screen still shows what was there).
    pub fn on_reset(&mut self, f: Box<dyn Fn() + Send>) {
        self.resets.insert(0, f);
    }

    /// Adds a TPM 2.0 (CRB interface) backed by `backend`.
    pub fn add_tpm(&mut self, backend: Box<dyn innkeep_core::devices::TpmBackend>) {
        let (dev, handle) =
            Shared::new(innkeep_core::devices::TpmCrb::with_base(backend, TPM_BASE));
        self.mmio
            .insert(TPM_BASE, innkeep_core::devices::TPM_CRB_SIZE, Box::new(dev));
        self.resets
            .push(Box::new(move || handle.lock().expect("tpm lock").reset()));
        self.tpm = true;
    }

    /// Adds a PCI device; `make` gets its interrupt line, where its BARs
    /// start, and its INTx SPI. Returns the slot.
    pub fn add_pci(
        &mut self,
        make: impl FnOnce(
            Arc<dyn innkeep_core::backend::IrqLine>,
            u64,
            u32,
        ) -> Box<dyn innkeep_core::pci::PciDevice>,
    ) -> Result<usize, String> {
        let mut bus = self.pci.lock().expect("pci lock");
        let slot = bus.next_slot().ok_or("no free PCI slot")?;
        let irq = Arc::new(pcie::PciIrq::new(
            Arc::clone(&self.gic),
            Arc::clone(&self.intx_counts),
            slot,
        ));
        bus.insert(
            slot,
            make(irq, pcie::slot_window(slot), pcie::intx_spi(slot)),
        );
        Ok(slot)
    }

    fn device_tree(&self, cmdline: Option<&str>, initrd: Option<(u64, u64)>) -> Vec<u8> {
        const GIC: u32 = 1;
        const CLK: u32 = 2;
        let hi = |v: u64| (v >> 32) as u32;
        let lo = |v: u64| v as u32;
        let mut f = fdt::Fdt::new();
        f.begin("");
        f.prop_u32("#address-cells", 2);
        f.prop_u32("#size-cells", 2);
        f.prop_str("compatible", "linux,dummy-virt");
        f.prop_str("model", "Innkeep ARM64");
        f.prop_u32("interrupt-parent", GIC);

        f.begin("chosen");
        if let Some(cmdline) = cmdline {
            f.prop_str("bootargs", cmdline);
        }
        f.prop_str("stdout-path", &format!("/pl011@{UART_BASE:x}"));
        if let Some((start, end)) = initrd {
            f.prop_u64("linux,initrd-start", start);
            f.prop_u64("linux,initrd-end", end);
        }
        f.end();

        f.begin(&format!("memory@{RAM_BASE:x}"));
        f.prop_str("device_type", "memory");
        let m = self.config.memory;
        f.prop_cells("reg", &[hi(RAM_BASE), lo(RAM_BASE), hi(m), lo(m)]);
        f.end();

        if matches!(self.config.boot, Boot::Firmware { .. }) {
            f.begin("flash@0");
            f.prop_str("compatible", "cfi-flash");
            f.prop_cells(
                "reg",
                &[
                    0,
                    lo(FLASH_CODE_BASE),
                    0,
                    lo(FLASH_SIZE),
                    0,
                    lo(FLASH_VARS_BASE),
                    0,
                    lo(FLASH_SIZE),
                ],
            );
            f.prop_u32("bank-width", 4);
            f.end();
        }

        f.begin("cpus");
        f.prop_u32("#address-cells", 1);
        f.prop_u32("#size-cells", 0);
        for c in 0..self.config.cpus {
            f.begin(&format!("cpu@{c}"));
            f.prop_str("device_type", "cpu");
            f.prop_str("compatible", "arm,armv8");
            f.prop_u32("reg", c as u32);
            f.prop_str("enable-method", "psci");
            f.end();
        }
        f.end();

        f.begin("psci");
        f.prop_strs("compatible", &["arm,psci-1.0", "arm,psci-0.2", "arm,psci"]);
        f.prop_str("method", "hvc");
        f.prop_u32("cpu_suspend", 0xC400_0001);
        f.prop_u32("cpu_off", 0x8400_0002);
        f.prop_u32("cpu_on", 0xC400_0003);
        f.prop_u32("migrate", 0xC400_0005);
        f.end();

        const V2M: u32 = 3;
        const ITS: u32 = 4;
        let v3 = self.config.gic_version == 3;
        f.begin(&format!("intc@{GICD_BASE:x}"));
        f.prop_u32("#interrupt-cells", 3);
        f.prop_null("interrupt-controller");
        f.prop_u32("#address-cells", 2);
        f.prop_u32("#size-cells", 2);
        f.prop_null("ranges");
        if v3 {
            f.prop_str("compatible", "arm,gic-v3");
            let redist = (gic::REDIST_STRIDE * self.config.cpus as u64) as u32;
            f.prop_cells(
                "reg",
                &[0, lo(GICD_BASE), 0, 0x10000, 0, lo(GICR_BASE), 0, redist],
            );
            f.prop_u32("#redistributor-regions", 1);
            // MSIs: message-based SPIs, written to GICD_SETSPI_NSR.
            f.prop_null("msi-controller");
            f.prop_cells("mbi-ranges", &[32 + gic::V2M_FIRST_SPI, gic::V2M_SPIS]);
            f.prop_u32("phandle", GIC);
            // The ITS: PCI devices' MSIs, tagged with their requester IDs.
            f.begin(&format!("its@{ITS_BASE:x}"));
            f.prop_str("compatible", "arm,gic-v3-its");
            f.prop_null("msi-controller");
            f.prop_u32("#msi-cells", 1);
            f.prop_cells("reg", &[0, lo(ITS_BASE), 0, gic::ITS_SIZE as u32]);
            f.prop_u32("phandle", ITS);
            f.end();
        } else {
            f.prop_str("compatible", "arm,cortex-a15-gic");
            f.prop_cells(
                "reg",
                &[0, lo(GICD_BASE), 0, 0x10000, 0, lo(GICC_BASE), 0, 0x10000],
            );
            f.prop_u32("phandle", GIC);
            f.begin(&format!("v2m@{V2M_BASE:x}"));
            f.prop_str("compatible", "arm,gic-v2m-frame");
            f.prop_null("msi-controller");
            f.prop_cells("reg", &[0, lo(V2M_BASE), 0, 0x1000]);
            f.prop_u32("phandle", V2M);
            f.end();
        }
        f.end();

        {
            use pcie::*;
            f.begin(&format!("pcie@{PCIE_MMIO_BASE:x}"));
            f.prop_str("compatible", "pci-host-ecam-generic");
            f.prop_str("device_type", "pci");
            f.prop_u32("#address-cells", 3);
            f.prop_u32("#size-cells", 2);
            f.prop_u32("#interrupt-cells", 1);
            f.prop_u32("linux,pci-domain", 0);
            f.prop_cells("bus-range", &[0, 0]);
            f.prop_null("dma-coherent");
            f.prop_cells("reg", &[0, lo(PCIE_ECAM_BASE), 0, lo(PCIE_ECAM_SIZE)]);
            f.prop_cells(
                "ranges",
                &[
                    0x0100_0000,
                    0,
                    0,
                    0,
                    lo(PCIE_PIO_BASE),
                    0,
                    lo(PCIE_PIO_SIZE),
                    0x0200_0000,
                    0,
                    lo(PCIE_MMIO_BASE),
                    0,
                    lo(PCIE_MMIO_BASE),
                    0,
                    lo(PCIE_MMIO_SIZE),
                ],
            );
            if v3 {
                // Requester IDs map to ITS device IDs one to one.
                f.prop_cells("msi-map", &[0, ITS, 0, 0x10000]);
            } else {
                f.prop_u32("msi-parent", V2M);
            }
            let mut map = Vec::new();
            for slot in 0..4u32 {
                for pin in 1..=4u32 {
                    let spi = PCIE_FIRST_SPI + (slot + pin - 1) % 4;
                    map.extend_from_slice(&[slot << 11, 0, 0, pin, GIC, 0, 0, 0, spi, 4]);
                }
            }
            f.prop_cells("interrupt-map", &map);
            f.prop_cells("interrupt-map-mask", &[0x1800, 0, 0, 7]);
            f.end();
        }

        // PPIs on every CPU, level-high: secure, non-secure, virtual, hyp.
        let ppi_flags = (((1u32 << self.config.cpus) - 1) << 8) | 4;
        f.begin("timer");
        f.prop_strs("compatible", &["arm,armv8-timer", "arm,armv7-timer"]);
        f.prop_cells(
            "interrupts",
            &[
                1, 13, ppi_flags, 1, 14, ppi_flags, 1, 11, ppi_flags, 1, 10, ppi_flags,
            ],
        );
        f.prop_null("always-on");
        f.end();

        f.begin("apb-pclk");
        f.prop_str("compatible", "fixed-clock");
        f.prop_u32("#clock-cells", 0);
        f.prop_u32("clock-frequency", 24_000_000);
        f.prop_str("clock-output-names", "clk24mhz");
        f.prop_u32("phandle", CLK);
        f.end();

        f.begin(&format!("pl011@{UART_BASE:x}"));
        f.prop_strs("compatible", &["arm,pl011", "arm,primecell"]);
        f.prop_cells("reg", &[0, lo(UART_BASE), 0, 0x1000]);
        f.prop_cells("interrupts", &[0, UART_SPI, 4]);
        f.prop_cells("clocks", &[CLK, CLK]);
        f.prop_strs("clock-names", &["uartclk", "apb_pclk"]);
        f.end();

        if self.tpm {
            // The firmware looks for this compatible string, then reads the
            // interface ID and finds a CRB.
            f.begin(&format!("tpm@{TPM_BASE:x}"));
            f.prop_str("compatible", "tcg,tpm-tis-mmio");
            f.prop_cells(
                "reg",
                &[
                    0,
                    lo(TPM_BASE),
                    0,
                    innkeep_core::devices::TPM_CRB_SIZE as u32,
                ],
            );
            f.end();
        }

        f.begin(&format!("fw-cfg@{FW_CFG_BASE:x}"));
        f.prop_str("compatible", "qemu,fw-cfg-mmio");
        // 0x18 long: with the DMA register (ramfb needs fw_cfg writes).
        f.prop_cells("reg", &[0, lo(FW_CFG_BASE), 0, 0x18]);
        f.prop_null("dma-coherent");
        f.end();

        f.begin(&format!("pl031@{RTC_BASE:x}"));
        f.prop_strs("compatible", &["arm,pl031", "arm,primecell"]);
        f.prop_cells("reg", &[0, lo(RTC_BASE), 0, 0x1000]);
        f.prop_cells("interrupts", &[0, RTC_SPI, 4]);
        f.prop_cells("clocks", &[CLK]);
        f.prop_str("clock-names", "apb_pclk");
        f.end();

        for v in &self.virtio {
            f.begin(&format!("virtio_mmio@{:x}", v.base));
            f.prop_str("compatible", "virtio,mmio");
            f.prop_cells("reg", &[0, lo(v.base), 0, VIRTIO_STRIDE as u32]);
            f.prop_cells("interrupts", &[0, v.spi, 4]);
            f.prop_null("dma-coherent");
            f.end();
        }
        f.end();
        f.finish()
    }

    /// Loads what the machine boots; returns where CPU 0 starts and its x0.
    fn load(&mut self) -> Result<(u64, u64), String> {
        let (kernel, initrd, cmdline) = match &self.config.boot {
            Boot::Firmware { .. } => {
                if self.config.acpi {
                    let blobs = acpi::build(&acpi::AcpiConfig {
                        cpus: self.config.cpus,
                        virtio_mmio: self.virtio.iter().map(|v| (v.base, 32 + v.spi)).collect(),
                        tpm: self.tpm.then_some(TPM_BASE),
                        gic_version: self.config.gic_version,
                        ged: Some((GED_BASE, 32 + GED_SPI)),
                    });
                    let mut f = self.fw_cfg.lock().expect("fw_cfg lock");
                    f.clear_files();
                    f.add_file("etc/acpi/rsdp", blobs.rsdp);
                    f.add_file("etc/acpi/tables", blobs.tables);
                    f.add_file("etc/table-loader", blobs.loader);
                }
                {
                    let tables = smbios::tables(&smbios::SmbiosConfig {
                        cpus: self.config.cpus,
                        ram_base: RAM_BASE,
                        ram_size: self.memory.size() as u64,
                        uuid: self.uuid(),
                    });
                    let mut f = self.fw_cfg.lock().expect("fw_cfg lock");
                    f.add_file("etc/smbios/smbios-anchor", smbios::anchor(&tables));
                    f.add_file("etc/smbios/smbios-tables", tables);
                }
                if let Some(display) = &self.ramfb {
                    let mut f = self.fw_cfg.lock().expect("fw_cfg lock");
                    let display = display.clone();
                    let memory = Arc::clone(&self.memory);
                    display.set_mode(innkeep_core::display::Mode::default());
                    f.add_writable_file(
                        "etc/ramfb",
                        28,
                        Box::new(move |c| ramfb_config(&display, &memory, c)),
                    );
                }
                // The firmware looks for the device tree at the start of RAM.
                let dtb = self.device_tree(None, None);
                self.memory
                    .write(RAM_BASE, &dtb)
                    .map_err(|e| e.to_string())?;
                return Ok((FLASH_CODE_BASE, RAM_BASE));
            }
            Boot::Kernel {
                kernel,
                initrd,
                cmdline,
            } => (kernel, initrd.as_deref(), cmdline.clone()),
        };
        let kernel = decompress_if_gzip(kernel)?;
        if kernel.len() < 64 || &kernel[56..60] != b"ARM\x64" {
            return Err("not an ARM64 Linux kernel Image (no ARM\\x64 magic)".into());
        }
        let text_offset = u64::from_le_bytes(kernel[8..16].try_into().expect("8"));
        let image_size =
            u64::from_le_bytes(kernel[16..24].try_into().expect("8")).max(kernel.len() as u64);
        let load = KERNEL_ADDR + text_offset;
        let dtb_addr = RAM_BASE + self.config.memory - (2 << 20);
        let mut initrd_range = None;
        let mut limit = dtb_addr;
        if let Some(initrd) = initrd {
            let start = (dtb_addr - initrd.len() as u64) & !0xFFF;
            if start < load + image_size {
                return Err("not enough memory for the kernel and initrd".into());
            }
            self.memory
                .write(start, initrd)
                .map_err(|e| e.to_string())?;
            initrd_range = Some((start, start + initrd.len() as u64));
            limit = start;
        }
        if load + image_size > limit {
            return Err("not enough memory for the kernel".into());
        }
        self.memory
            .write(load, &kernel)
            .map_err(|e| e.to_string())?;
        let dtb = self.device_tree(Some(&cmdline), initrd_range);
        if dtb.len() > 2 << 20 {
            return Err("device tree too large".into());
        }
        self.memory
            .write(dtb_addr, &dtb)
            .map_err(|e| e.to_string())?;
        Ok((load, dtb_addr))
    }

    /// Boots the guest and runs it until it powers off (or resets, without
    /// `reboot`).
    pub fn run(mut self) -> Result<Exit, String> {
        let bus = Arc::new(Bus::new(
            Arc::clone(&self.memory),
            std::mem::take(&mut self.mmio),
            self.config.cpus > 1,
        ));
        // Devices' DMA into RAM drops translated code there, as stores do.
        {
            let weak = Arc::downgrade(&bus);
            bus.memory().set_write_hook(Some(Box::new(move |pa, len| {
                if let Some(bus) = weak.upgrade() {
                    bus.dma_written(pa, len);
                }
            })));
        }
        loop {
            let (entry, x0) = self.load()?;
            let exit = self.run_once(&bus, entry, x0)?;
            if exit != Exit::Reset || !self.config.reboot {
                return Ok(exit);
            }
            eprintln!("[innkeep] guest reset: restarting");
            for r in &self.resets {
                r();
            }
            self.gic.reset();
            bus.invalidate_code();
            bus.tlb_flush();
        }
    }

    fn run_once(&self, bus: &Arc<Bus>, entry: u64, x0: u64) -> Result<Exit, String> {
        #[cfg(target_os = "linux")]
        if self.config.kvm {
            return kvm::run(kvm::Setup {
                bus,
                gic: &self.gic,
                cpus: self.config.cpus,
                gic_version: self.config.gic_version,
                firmware: self.firmware.as_deref(),
                host: &self.host,
                entry,
                x0,
            });
        }
        #[cfg(not(target_os = "linux"))]
        if self.config.kvm {
            return Err("KVM needs a Linux host".into());
        }
        let ncpu = self.config.cpus;
        let power = Arc::new(Power {
            exit: Mutex::new(None),
            cpus: (0..ncpu).map(|_| CpuSlot::default()).collect(),
            start: Instant::now(),
            host: Arc::clone(&self.host),
        });
        *power.cpus[0].state.lock().expect("cpu state") = CpuState::On;
        let mut threads = Vec::new();
        for id in 1..ncpu {
            let (bus, gic, power) = (Arc::clone(bus), Arc::clone(&self.gic), Arc::clone(&power));
            threads.push(
                std::thread::Builder::new()
                    .name(format!("cpu{id}"))
                    .spawn(move || secondary(id, bus, gic, power))
                    .map_err(|e| e.to_string())?,
            );
        }
        let mut cpu = Cpu::new(0, Arc::clone(bus), self.gic.clone(), power.start);
        cpu.pc = entry;
        cpu.x[0] = x0;
        run_cpu(&mut cpu, &self.gic, &power);
        if std::env::var_os("INNKEEP_DEBUG_ARM").is_some() {
            let secs = power.start.elapsed().as_secs_f64();
            eprintln!(
                "[innkeep] arm64: CPU 0 ran {} million instructions in {secs:.1} s ({:.0} million/s)",
                cpu.steps / 1_000_000,
                cpu.steps as f64 / secs / 1e6
            );
            #[cfg(target_arch = "x86_64")]
            {
                eprintln!(
                    "[innkeep] arm64: {} blocks compiled",
                    jit::COMPILES.load(Ordering::Relaxed)
                );
                eprintln!(
                    "[innkeep] arm64: code invalidations (stores, IC IVAU, IC IALLU): {:?}",
                    CODE_INVAL
                        .iter()
                        .map(|m| m.load(Ordering::Relaxed))
                        .collect::<Vec<_>>()
                );
                eprintln!(
                    "[innkeep] arm64: compiles because (new, other va, other el, page changed, all invalidated), buffer flushes: {:?}",
                    jit::MISS
                        .iter()
                        .map(|m| m.load(Ordering::Relaxed))
                        .collect::<Vec<_>>()
                );
                let mut v: Vec<(u64, usize)> = jit::STATS
                    .iter()
                    .enumerate()
                    .map(|(i, c)| (c.load(Ordering::Relaxed), i))
                    .collect();
                v.sort_unstable_by(|a, b| b.cmp(a));
                for (c, i) in v.iter().take(12) {
                    eprintln!("[innkeep] arm64: interp {:#05x}: {c}", i);
                }
                // The system instructions among them, by encoding.
                let mut v: Vec<(u64, usize)> = jit::SYS_STATS
                    .iter()
                    .enumerate()
                    .filter(|(_, c)| c.load(Ordering::Relaxed) > 0)
                    .map(|(i, c)| (c.load(Ordering::Relaxed), i))
                    .collect();
                v.sort_unstable_by(|a, b| b.cmp(a));
                for (c, k) in v.iter().take(12) {
                    let f = |hi: usize, lo: usize| (k >> lo) & ((1 << (hi - lo + 1)) - 1);
                    eprintln!(
                        "[innkeep] arm64: interp {} op0={} op1={} C{} C{} op2={}: {c}",
                        if f(16, 16) == 1 {
                            "MRS/SYSL"
                        } else {
                            "MSR/SYS/hint"
                        },
                        f(15, 14),
                        f(13, 11),
                        f(10, 7),
                        f(6, 3),
                        f(2, 0)
                    );
                }
            }
        }
        let exit = power
            .exit
            .lock()
            .expect("exit")
            .unwrap_or(Exit::PowerOff(0));
        for t in threads {
            let _ = t.join();
        }
        Ok(exit)
    }
}

/// Applies ramfb's settings (from the guest's write to "etc/ramfb"):
/// address, fourcc, flags, width, height, stride, all big-endian.
fn ramfb_config(display: &innkeep_core::display::Display, memory: &GuestMemory, c: &[u8]) {
    let be32 = |i: usize| u32::from_be_bytes(c[i..i + 4].try_into().expect("4"));
    let addr = u64::from_be_bytes(c[0..8].try_into().expect("8"));
    let (fourcc, width, height, stride) = (be32(8), be32(16), be32(20), be32(24));
    const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
    let ok = fourcc == XRGB8888
        && width > 0
        && height > 0
        && stride >= width * 4
        && memory.contains(addr, u64::from(stride) * u64::from(height));
    display.set_mode(if ok {
        innkeep_core::display::Mode {
            enabled: true,
            width,
            height,
            bits_per_pixel: 32,
            stride,
            offset: addr,
        }
    } else {
        innkeep_core::display::Mode::default()
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum CpuState {
    #[default]
    Off,
    /// CPU_ON was called: start here with this context ID in x0.
    Starting(u64, u64),
    On,
}

#[derive(Default)]
struct CpuSlot {
    state: Mutex<CpuState>,
    cond: std::sync::Condvar,
}

struct Power {
    exit: Mutex<Option<Exit>>,
    cpus: Vec<CpuSlot>,
    start: Instant,
    host: Arc<HostRequest>,
}

impl Power {
    fn finish(&self, exit: Exit) {
        let mut e = self.exit.lock().expect("exit");
        if e.is_none() {
            *e = Some(exit);
        }
        drop(e);
        for c in &self.cpus {
            c.cond.notify_all();
        }
    }

    fn done(&self) -> bool {
        self.exit.lock().expect("exit").is_some()
    }
}

/// A secondary CPU: waits for PSCI CPU_ON, runs, and waits again after
/// CPU_OFF.
fn secondary(id: usize, bus: Arc<Bus>, gic: Arc<Gic>, power: Arc<Power>) {
    gic::CURRENT_CPU.with(|c| c.set(id));
    let mut cpu = Cpu::new(id, bus, gic.clone(), power.start);
    loop {
        let (entry, ctx) = {
            let slot = &power.cpus[id];
            let mut st = slot.state.lock().expect("cpu state");
            loop {
                if power.done() {
                    return;
                }
                if let CpuState::Starting(e, c) = *st {
                    *st = CpuState::On;
                    break (e, c);
                }
                st = slot
                    .cond
                    .wait_timeout(st, Duration::from_millis(50))
                    .expect("cpu state")
                    .0;
            }
        };
        // A fresh CPU, MMU off, as PSCI promises.
        cpu = Cpu::new(id, Arc::clone(&cpu.bus), gic.clone(), power.start);
        cpu.pc = entry;
        cpu.x[0] = ctx;
        if !run_cpu(&mut cpu, &gic, &power) {
            return;
        }
    }
}

/// Runs a CPU until the machine stops (false) or the CPU turns itself off
/// (true).
fn run_cpu(cpu: &mut Cpu, gic: &Arc<Gic>, power: &Power) -> bool {
    let id = cpu.id;
    gic::CURRENT_CPU.with(|c| c.set(id));
    cpu.kick = Arc::clone(&gic.kicks[id]);
    let wake = Arc::clone(&gic.wakes[id]);
    // INNKEEP_DEBUG_ARM=pc: where each CPU is, once a second.
    let trace_pc = std::env::var("INNKEEP_DEBUG_ARM").is_ok_and(|v| v == "pc");
    let mut last_trace = Instant::now();
    let (mut last_pc, mut same, mut in_wfi) = (u64::MAX, 0u32, false);
    loop {
        if power.done() {
            return false;
        }
        if let Some(e) = power.host.take() {
            power.finish(e);
            return false;
        }
        if trace_pc && last_trace.elapsed() >= Duration::from_secs(1) {
            last_trace = Instant::now();
            eprintln!(
                "[innkeep] arm64: cpu{id} pc {:#x} el{} lr {:#x}{}",
                cpu.pc,
                cpu.el,
                cpu.x[30],
                if in_wfi { " (wfi)" } else { "" }
            );
            // The same place for a while: say why (once after 10 s, then
            // every minute).
            if cpu.pc == last_pc {
                same += 1;
                if same == 10 || (same > 10 && same % 60 == 0) {
                    eprintln!(
                        "[innkeep] arm64: cpu{id} stuck for {same} s\n{}\n{}",
                        cpu.describe(),
                        gic.describe(id)
                    );
                }
            } else {
                same = 0;
                last_pc = cpu.pc;
            }
        }
        in_wfi = false;
        match cpu.run(100_000) {
            None => {}
            Some(Stop::Wfi) => {
                in_wfi = true;
                let next = cpu.update_timers();
                if !cpu.irq_signalled() {
                    let timeout = Duration::from_nanos(next.unwrap_or(10_000_000).min(10_000_000));
                    let mut woke = wake.lock.lock().expect("wake lock");
                    if !*woke {
                        woke = wake.cond.wait_timeout(woke, timeout).expect("wake lock").0;
                    }
                    *woke = false;
                }
            }
            Some(Stop::FirmwareCall) => match psci(cpu, power) {
                Psci::Continue => {}
                Psci::Off => {
                    *power.cpus[id].state.lock().expect("cpu state") = CpuState::Off;
                    return true;
                }
                Psci::Exit(e) => {
                    power.finish(e);
                    return false;
                }
            },
            Some(Stop::PowerOff(code)) => {
                power.finish(Exit::PowerOff(code));
                return false;
            }
            Some(Stop::Reset) => {
                power.finish(Exit::Reset);
                return false;
            }
        }
    }
}

const PSCI_SUCCESS: u64 = 0;
const PSCI_NOT_SUPPORTED: u64 = -1i64 as u64;
const PSCI_INVALID: u64 = -2i64 as u64;
const PSCI_ALREADY_ON: u64 = -4i64 as u64;

enum Psci {
    Continue,
    Off,
    Exit(Exit),
}

/// The firmware's PSCI interface (power control).
fn psci(cpu: &mut Cpu, power: &Power) -> Psci {
    let f = cpu.x[0] as u32;
    let target = |mpidr: u64| -> Option<usize> {
        let id = (mpidr & 0xFF_FFFF) as usize;
        (id < power.cpus.len()).then_some(id)
    };
    let r = match f {
        0x8400_0000 => 0x0001_0000,                // PSCI 1.0
        0x8400_0001 | 0xC400_0001 => PSCI_SUCCESS, // CPU_SUSPEND: back at once
        0x8400_0002 => return Psci::Off,
        0x8400_0003 | 0xC400_0003 => match target(cpu.x[1]) {
            Some(id) => {
                let slot = &power.cpus[id];
                let mut st = slot.state.lock().expect("cpu state");
                if *st == CpuState::Off {
                    let entry = if f & 0x4000_0000 != 0 {
                        cpu.x[2]
                    } else {
                        cpu.x[2] as u32 as u64
                    };
                    *st = CpuState::Starting(entry, cpu.x[3]);
                    slot.cond.notify_all();
                    PSCI_SUCCESS
                } else {
                    PSCI_ALREADY_ON
                }
            }
            None => PSCI_INVALID,
        },
        0x8400_0004 | 0xC400_0004 => match target(cpu.x[1]) {
            Some(id) => match *power.cpus[id].state.lock().expect("cpu state") {
                CpuState::On => 0,
                CpuState::Off => 1,
                CpuState::Starting(..) => 2,
            },
            None => PSCI_INVALID,
        },
        0x8400_0006 => 2, // MIGRATE_INFO_TYPE: no trusted OS
        0x8400_0008 => return Psci::Exit(Exit::PowerOff(0)),
        0x8400_0009 => return Psci::Exit(Exit::Reset),
        0x8400_000A => match cpu.x[1] as u32 {
            0x8400_0000 | 0x8400_0001 | 0xC400_0001 | 0x8400_0002 | 0x8400_0003 | 0xC400_0003
            | 0x8400_0004 | 0xC400_0004 | 0x8400_0006 | 0x8400_0008 | 0x8400_0009 | 0x8400_000A => {
                PSCI_SUCCESS
            }
            _ => PSCI_NOT_SUPPORTED,
        },
        _ => PSCI_NOT_SUPPORTED,
    };
    cpu.x[0] = r;
    Psci::Continue
}

/// Kernels often come gzip-compressed (`vmlinuz`).
fn decompress_if_gzip(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 18 || data[0] != 0x1F || data[1] != 0x8B {
        return Ok(data.to_vec());
    }
    let flags = data[3];
    let mut pos = 10;
    if flags & 4 != 0 {
        let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2 + xlen;
    }
    for bit in [8u8, 16] {
        if flags & bit != 0 {
            while pos < data.len() && data[pos] != 0 {
                pos += 1;
            }
            pos += 1;
        }
    }
    if flags & 2 != 0 {
        pos += 2;
    }
    miniz_oxide::inflate::decompress_to_vec(&data[pos.min(data.len())..])
        .map_err(|e| format!("cannot decompress the kernel: {e:?}"))
}

/// A 16-byte compare-and-swap at `p` (16-byte aligned). On x86-64 hosts it
/// is `lock cmpxchg16b`, the same instruction the JIT's STXP uses, so the
/// two can't lose each other's updates; elsewhere (no JIT) a lock.
///
/// # Safety
/// `p` must point to 16 writable, 16-byte aligned bytes.
#[allow(unused_variables)]
unsafe fn cas128(p: *mut u8, old: u128, new: u128, lock: &Mutex<()>) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        let ok: u8;
        // RBX can't be named as an operand (LLVM keeps it), so the new
        // low half goes in another register and is swapped in around the
        // instruction.
        // SAFETY: as the caller promises.
        unsafe {
            std::arch::asm!(
                "xchg {lo}, rbx",
                "lock cmpxchg16b [{p}]",
                "sete {ok}",
                "xchg {lo}, rbx",
                p = in(reg) p,
                lo = inout(reg) new as u64 => _,
                ok = out(reg_byte) ok,
                in("rcx") (new >> 64) as u64,
                inout("rax") old as u64 => _,
                inout("rdx") (old >> 64) as u64 => _,
                options(nostack),
            );
        }
        ok != 0
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _g = lock.lock().expect("pair lock");
        let sc = Ordering::SeqCst;
        // SAFETY: as the caller promises.
        let (lo, hi) = unsafe {
            (
                AtomicU64::from_ptr(p as *mut u64),
                AtomicU64::from_ptr(p.add(8) as *mut u64),
            )
        };
        if lo.load(sc) != old as u64 || hi.load(sc) != (old >> 64) as u64 {
            return false;
        }
        lo.store(new as u64, sc);
        hi.store((new >> 64) as u64, sc);
        true
    }
}

#[cfg(test)]
mod cas128_tests {
    use super::*;

    #[test]
    fn swaps_only_on_match() {
        #[repr(align(16))]
        struct A([u8; 16]);
        let mut a = A([0; 16]);
        a.0[..8].copy_from_slice(&1u64.to_le_bytes());
        a.0[8..].copy_from_slice(&2u64.to_le_bytes());
        let lock = Mutex::new(());
        let p = a.0.as_mut_ptr();
        let old = 1u128 | (2u128 << 64);
        let new = 3u128 | (4u128 << 64);
        // SAFETY: an aligned local.
        unsafe {
            assert!(!cas128(p, old + 1, new, &lock));
            assert!(cas128(p, old, new, &lock));
            assert!(!cas128(p, old, new, &lock));
        }
        assert_eq!(u128::from_le_bytes(a.0), new);
    }
}
