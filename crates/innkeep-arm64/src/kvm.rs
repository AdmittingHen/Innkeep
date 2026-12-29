// SPDX-License-Identifier: GPL-2.0-or-later
//! ARM64 guests on KVM, for Linux hosts on ARM64: the guest's code runs on
//! the host CPU, with the host kernel's GIC (vGICv3 with its ITS, or vGICv2),
//! generic timer, PSCI and PMU. Innkeep keeps the board's other devices
//! (UART, flash, fw_cfg, PCIe, virtio, USB, TPM, ...) and sees only the
//! guest's MMIO accesses to them.
//!
//! The KVM interface is reached with plain ioctls (no bindings crate), so
//! this compiles on every Linux host; only ARM64 hosts can run it.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::cpu::Stop;
use crate::gic::{Forward, Gic};
use crate::{Bus, Exit};

const KVMIO: u64 = 0xAE;

const fn io(nr: u64) -> u64 {
    (KVMIO << 8) | nr
}
const fn iow(nr: u64, size: u64) -> u64 {
    (1 << 30) | (size << 16) | (KVMIO << 8) | nr
}
const fn ior(nr: u64, size: u64) -> u64 {
    (2 << 30) | (size << 16) | (KVMIO << 8) | nr
}
const fn iowr(nr: u64, size: u64) -> u64 {
    (3 << 30) | (size << 16) | (KVMIO << 8) | nr
}

const KVM_GET_API_VERSION: u64 = io(0x00);
const KVM_CREATE_VM: u64 = io(0x01);
const KVM_CHECK_EXTENSION: u64 = io(0x03);
const KVM_GET_VCPU_MMAP_SIZE: u64 = io(0x04);
const KVM_CREATE_VCPU: u64 = io(0x41);
const KVM_SET_USER_MEMORY_REGION: u64 = iow(0x46, 32);
const KVM_IRQ_LINE: u64 = iow(0x61, 8);
const KVM_RUN: u64 = io(0x80);
const KVM_SIGNAL_MSI: u64 = iow(0xa5, 32);
const KVM_GET_ONE_REG: u64 = iow(0xab, 16);
const KVM_SET_ONE_REG: u64 = iow(0xac, 16);
const KVM_ARM_VCPU_INIT: u64 = iow(0xae, 32);
const KVM_ARM_PREFERRED_TARGET: u64 = ior(0xaf, 32);
const KVM_CREATE_DEVICE: u64 = iowr(0xe0, 12);
const KVM_SET_DEVICE_ATTR: u64 = iow(0xe1, 24);

const KVM_CAP_ARM_PSCI_0_2: u64 = 102;
const KVM_CAP_ARM_PMU_V3: u64 = 126;
const KVM_CAP_READONLY_MEM: u64 = 81;
const KVM_CAP_SIGNAL_MSI: u64 = 77;
const KVM_CAP_MSI_DEVID: u64 = 131;
const KVM_CAP_ARM_VM_IPA_SIZE: u64 = 165;

const KVM_MEM_READONLY: u32 = 1 << 1;

const KVM_ARM_VCPU_POWER_OFF: u32 = 0;
const KVM_ARM_VCPU_PSCI_0_2: u32 = 2;
const KVM_ARM_VCPU_PMU_V3: u32 = 3;

const KVM_DEV_TYPE_ARM_VGIC_V2: u32 = 5;
const KVM_DEV_TYPE_ARM_VGIC_V3: u32 = 7;
const KVM_DEV_TYPE_ARM_VGIC_ITS: u32 = 8;
const KVM_DEV_ARM_VGIC_GRP_ADDR: u32 = 0;
const KVM_DEV_ARM_VGIC_GRP_NR_IRQS: u32 = 3;
const KVM_DEV_ARM_VGIC_GRP_CTRL: u32 = 4;
const KVM_DEV_ARM_VGIC_CTRL_INIT: u64 = 0;
const KVM_VGIC_V2_ADDR_TYPE_DIST: u64 = 0;
const KVM_VGIC_V2_ADDR_TYPE_CPU: u64 = 1;
const KVM_VGIC_V3_ADDR_TYPE_DIST: u64 = 2;
const KVM_VGIC_V3_ADDR_TYPE_REDIST: u64 = 3;
const KVM_VGIC_ITS_ADDR_TYPE: u64 = 4;
const KVM_ARM_VCPU_PMU_V3_CTRL: u32 = 0;
const KVM_ARM_VCPU_PMU_V3_IRQ: u64 = 0;
const KVM_ARM_VCPU_PMU_V3_INIT: u64 = 1;

const KVM_ARM_IRQ_TYPE_SPI: u32 = 1;
const KVM_MSI_VALID_DEVID: u32 = 1;

const KVM_EXIT_MMIO: u32 = 6;
const KVM_EXIT_INTR: u32 = 10;
const KVM_EXIT_SYSTEM_EVENT: u32 = 24;
const KVM_EXIT_ARM_NISV: u32 = 28;
const KVM_SYSTEM_EVENT_SHUTDOWN: u32 = 1;
const KVM_SYSTEM_EVENT_RESET: u32 = 2;
const KVM_SYSTEM_EVENT_CRASH: u32 = 3;

/// Core register IDs: KVM_REG_ARM64 | KVM_REG_SIZE_U64 | KVM_REG_ARM_CORE
/// | (offset in `struct kvm_regs` / 4).
const fn core_reg(offset_u64: u64) -> u64 {
    0x6000_0000_0000_0000 | 0x0030_0000_0000_0000 | 0x0010_0000 | (offset_u64 * 2)
}
const REG_X0: u64 = core_reg(0);
const REG_PC: u64 = core_reg(32);
const REG_PSTATE: u64 = core_reg(33);

/// The PMU's overflow interrupt: PPI 7 (interrupt ID 23), as on QEMU.
const PMU_IRQ: u32 = 23;

#[repr(C)]
#[derive(Default)]
struct VcpuInit {
    target: u32,
    features: [u32; 7],
}

#[repr(C)]
struct MemoryRegion {
    slot: u32,
    flags: u32,
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
}

#[repr(C)]
struct OneReg {
    id: u64,
    addr: u64,
}

#[repr(C)]
struct CreateDevice {
    kind: u32,
    fd: u32,
    flags: u32,
}

#[repr(C)]
struct DeviceAttr {
    flags: u32,
    group: u32,
    attr: u64,
    addr: u64,
}

#[repr(C)]
#[derive(Default)]
struct Msi {
    address_lo: u32,
    address_hi: u32,
    data: u32,
    flags: u32,
    devid: u32,
    pad: [u8; 12],
}

#[repr(C)]
struct IrqLevel {
    irq: u32,
    level: u32,
}

fn errno() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// An ioctl with a pointer (or a plain integer) argument.
///
/// # Safety
/// `arg` must be what `request` expects: a pointer to a struct of the size
/// encoded in `request`, or an integer for `_IO` requests.
unsafe fn ioctl(fd: &impl AsRawFd, request: u64, arg: u64) -> std::io::Result<i32> {
    // SAFETY: as the caller promises.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), request as _, arg) };
    if r < 0 {
        Err(errno())
    } else {
        Ok(r)
    }
}

fn ptr<T>(v: &T) -> u64 {
    v as *const T as u64
}

fn owned(fd: i32) -> OwnedFd {
    // SAFETY: a new file descriptor that nothing else owns.
    unsafe { OwnedFd::from_raw_fd(fd) }
}

fn open_kvm() -> Result<OwnedFd, String> {
    // SAFETY: a plain open of a path we own the string for.
    let fd = unsafe { libc::open(c"/dev/kvm".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = errno();
        return Err(if e.kind() == std::io::ErrorKind::NotFound {
            "/dev/kvm not found (KVM is off in this kernel, or this is a VM \
             without nested virtualization)"
                .into()
        } else {
            format!("cannot open /dev/kvm: {e} (is your user in the `kvm` group?)")
        });
    }
    let kvm = owned(fd);
    // SAFETY: _IO request without an argument.
    let api = unsafe { ioctl(&kvm, KVM_GET_API_VERSION, 0) }.map_err(|e| e.to_string())?;
    if api != 12 {
        return Err(format!("unexpected KVM API version {api}"));
    }
    Ok(kvm)
}

/// Whether ARM64 guests can run on KVM here, and if not, why.
pub fn probe() -> Result<(), String> {
    if !cfg!(target_arch = "aarch64") {
        return Err("KVM runs ARM64 guests only on ARM64 hosts".into());
    }
    let kvm = open_kvm()?;
    // SAFETY: _IO request with an integer argument.
    let psci = unsafe { ioctl(&kvm, KVM_CHECK_EXTENSION, KVM_CAP_ARM_PSCI_0_2) }.unwrap_or(0);
    if psci <= 0 {
        return Err("this kernel's KVM has no PSCI 0.2".into());
    }
    Ok(())
}

fn check(kvm: &OwnedFd, cap: u64) -> i32 {
    // SAFETY: _IO request with an integer argument.
    unsafe { ioctl(kvm, KVM_CHECK_EXTENSION, cap) }.unwrap_or(0)
}

fn set_attr(fd: &OwnedFd, group: u32, attr: u64, value: Option<&u64>) -> Result<(), String> {
    let a = DeviceAttr {
        flags: 0,
        group,
        attr,
        addr: value.map_or(0, ptr),
    };
    // SAFETY: a kvm_device_attr pointing at a u64 that outlives the call.
    unsafe { ioctl(fd, KVM_SET_DEVICE_ATTR, ptr(&a)) }
        .map(|_| ())
        .map_err(|e| format!("group {group} attribute {attr}: {e}"))
}

/// The VM's file descriptor, shared with the devices that raise interrupts.
struct VmFd(OwnedFd);

/// Device interrupts into KVM's GIC.
struct KvmIrqs {
    vm: Arc<VmFd>,
    its: bool,
}

impl Forward for KvmIrqs {
    fn spi(&self, spi: u32, level: bool) {
        let l = IrqLevel {
            irq: (KVM_ARM_IRQ_TYPE_SPI << 24) | (32 + spi),
            level: u32::from(level),
        };
        // SAFETY: a kvm_irq_level on the stack.
        if let Err(e) = unsafe { ioctl(&self.vm.0, KVM_IRQ_LINE, ptr(&l)) } {
            debug(format_args!("SPI {spi}: {e}"));
        }
    }

    fn its_msi(&self, device: u32, event: u32) {
        if !self.its {
            return;
        }
        let address = crate::ITS_BASE + crate::gic::its::TRANSLATER;
        let m = Msi {
            address_lo: address as u32,
            address_hi: (address >> 32) as u32,
            data: event,
            flags: KVM_MSI_VALID_DEVID,
            devid: device,
            ..Default::default()
        };
        // SAFETY: a kvm_msi on the stack.
        if let Err(e) = unsafe { ioctl(&self.vm.0, KVM_SIGNAL_MSI, ptr(&m)) } {
            debug(format_args!("MSI {device:#x}/{event}: {e}"));
        }
    }
}

fn debug(args: std::fmt::Arguments<'_>) {
    if std::env::var_os("INNKEEP_DEBUG_ARM").is_some() {
        eprintln!("[innkeep] kvm: {args}");
    }
}

/// What the machine gives the KVM runner.
pub(crate) struct Setup<'a> {
    pub bus: &'a Arc<Bus>,
    pub gic: &'a Arc<Gic>,
    pub cpus: usize,
    pub gic_version: u8,
    /// The firmware, mapped read-only at the bottom of the address space.
    pub firmware: Option<&'a [u8]>,
    pub host: &'a Arc<crate::HostRequest>,
    pub entry: u64,
    pub x0: u64,
}

/// A vCPU's `kvm_run` area.
struct RunArea {
    ptr: *mut u8,
    size: usize,
}

// SAFETY: the mapping is used by its own vCPU thread, and other threads
// only set `immediate_exit` (one byte) to stop it.
unsafe impl Send for RunArea {}
unsafe impl Sync for RunArea {}

impl Drop for RunArea {
    fn drop(&mut self) {
        // SAFETY: our own mapping.
        unsafe { libc::munmap(self.ptr.cast(), self.size) };
    }
}

impl RunArea {
    fn exit_reason(&self) -> u32 {
        // SAFETY: inside the mapping; written by the kernel before KVM_RUN returns.
        unsafe { std::ptr::read_volatile(self.ptr.add(8) as *const u32) }
    }

    fn set_immediate_exit(&self, v: bool) {
        // SAFETY: inside the mapping.
        unsafe { std::ptr::write_volatile(self.ptr.add(1), u8::from(v)) };
    }
}

struct Vcpu {
    fd: OwnedFd,
    run: Arc<RunArea>,
}

/// How the vCPU threads end, and how to stop the others.
struct Stopper {
    exit: Mutex<Option<Result<Exit, String>>>,
    done: AtomicBool,
    runs: Vec<Arc<RunArea>>,
    threads: Mutex<Vec<libc::pthread_t>>,
}

impl Stopper {
    fn finish(&self, r: Result<Exit, String>) {
        {
            let mut e = self.exit.lock().expect("kvm exit");
            if e.is_none() {
                *e = Some(r);
            }
        }
        self.done.store(true, Ordering::Release);
        for run in &self.runs {
            run.set_immediate_exit(true);
        }
        for &t in self.threads.lock().expect("kvm threads").iter() {
            // SAFETY: threads of ours that are still joinable (the runner
            // joins them only after this).
            unsafe { libc::pthread_kill(t, KICK_SIGNAL()) };
        }
    }
}

#[allow(non_snake_case)]
fn KICK_SIGNAL() -> i32 {
    libc::SIGRTMIN() + 1
}

extern "C" fn on_kick(_: i32) {}

fn install_kick_handler() {
    // SAFETY: a handler that does nothing; no SA_RESTART so KVM_RUN returns
    // EINTR.
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_kick as extern "C" fn(i32) as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(KICK_SIGNAL(), &sa, std::ptr::null_mut());
    }
}

/// Runs the guest on KVM until it powers off or resets.
pub(crate) fn run(s: Setup<'_>) -> Result<Exit, String> {
    let kvm = open_kvm()?;
    if check(&kvm, KVM_CAP_ARM_PSCI_0_2) <= 0 {
        return Err("this kernel's KVM has no PSCI 0.2".into());
    }
    // The IPA space: the default (40 bits) holds 16 GiB of RAM at 1 GiB.
    let ipa = check(&kvm, KVM_CAP_ARM_VM_IPA_SIZE);
    debug(format_args!("host IPA size {ipa} bits"));
    // SAFETY: _IO request; machine type 0 is the default IPA size.
    let vm =
        owned(unsafe { ioctl(&kvm, KVM_CREATE_VM, 0) }.map_err(|e| format!("KVM_CREATE_VM: {e}"))?);
    let vm = Arc::new(VmFd(vm));

    // Memory: RAM, and the firmware read-only (its writes come to us as
    // MMIO, to the flash device).
    let mem = s.bus.memory();
    let region = MemoryRegion {
        slot: 0,
        flags: 0,
        guest_phys_addr: mem.base(),
        memory_size: mem.size() as u64,
        userspace_addr: mem.host_address(),
    };
    // SAFETY: the guest RAM mapping lives as long as the machine, longer
    // than the VM.
    unsafe { ioctl(&vm.0, KVM_SET_USER_MEMORY_REGION, ptr(&region)) }
        .map_err(|e| format!("mapping guest RAM: {e}"))?;
    let _firmware_map = match s.firmware {
        Some(code) => {
            if check(&kvm, KVM_CAP_READONLY_MEM) <= 0 {
                return Err("this kernel's KVM can't map firmware read-only".into());
            }
            let map = Mapping::copy_of(code, crate::FLASH_SIZE as usize)?;
            let region = MemoryRegion {
                slot: 1,
                flags: KVM_MEM_READONLY,
                guest_phys_addr: crate::FLASH_CODE_BASE,
                memory_size: crate::FLASH_SIZE,
                userspace_addr: map.ptr as u64,
            };
            // SAFETY: `map` outlives the VM (dropped at the end of `run`).
            unsafe { ioctl(&vm.0, KVM_SET_USER_MEMORY_REGION, ptr(&region)) }
                .map_err(|e| format!("mapping the firmware: {e}"))?;
            Some(map)
        }
        None => None,
    };

    // vCPUs.
    let mut init = VcpuInit::default();
    // SAFETY: a kvm_vcpu_init the kernel fills in.
    unsafe { ioctl(&vm.0, KVM_ARM_PREFERRED_TARGET, &mut init as *mut _ as u64) }
        .map_err(|e| format!("KVM_ARM_PREFERRED_TARGET: {e}"))?;
    let pmu = check(&kvm, KVM_CAP_ARM_PMU_V3) > 0;
    // SAFETY: _IO request without an argument.
    let run_size = unsafe { ioctl(&kvm, KVM_GET_VCPU_MMAP_SIZE, 0) }
        .map_err(|e| format!("KVM_GET_VCPU_MMAP_SIZE: {e}"))? as usize;
    let mut vcpus = Vec::new();
    for id in 0..s.cpus {
        // SAFETY: _IO request with the vCPU index.
        let fd = owned(
            unsafe { ioctl(&vm.0, KVM_CREATE_VCPU, id as u64) }
                .map_err(|e| format!("KVM_CREATE_VCPU {id}: {e}"))?,
        );
        let mut vi = VcpuInit {
            target: init.target,
            features: [0; 7],
        };
        vi.features[0] |= 1 << KVM_ARM_VCPU_PSCI_0_2;
        if id > 0 {
            vi.features[0] |= 1 << KVM_ARM_VCPU_POWER_OFF;
        }
        if pmu {
            vi.features[0] |= 1 << KVM_ARM_VCPU_PMU_V3;
        }
        // SAFETY: a kvm_vcpu_init on the stack.
        unsafe { ioctl(&fd, KVM_ARM_VCPU_INIT, ptr(&vi)) }
            .map_err(|e| format!("KVM_ARM_VCPU_INIT {id}: {e}"))?;
        // SAFETY: mapping the vCPU's kvm_run area.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                run_size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(format!("mapping kvm_run: {}", errno()));
        }
        vcpus.push(Vcpu {
            fd,
            run: Arc::new(RunArea {
                ptr: p.cast(),
                size: run_size,
            }),
        });
    }

    // The GIC, after the vCPUs.
    let its = setup_gic(&vm, s.gic_version, s.cpus)?;
    if pmu {
        for (id, v) in vcpus.iter().enumerate() {
            let irq = u64::from(PMU_IRQ);
            let a = DeviceAttr {
                flags: 0,
                group: KVM_ARM_VCPU_PMU_V3_CTRL,
                attr: KVM_ARM_VCPU_PMU_V3_IRQ,
                addr: ptr(&irq),
            };
            // SAFETY: a kvm_device_attr pointing at a live u64.
            unsafe { ioctl(&v.fd, KVM_SET_DEVICE_ATTR, ptr(&a)) }
                .map_err(|e| format!("PMU interrupt for vCPU {id}: {e}"))?;
            let a = DeviceAttr {
                flags: 0,
                group: KVM_ARM_VCPU_PMU_V3_CTRL,
                attr: KVM_ARM_VCPU_PMU_V3_INIT,
                addr: 0,
            };
            // SAFETY: a kvm_device_attr with no payload.
            unsafe { ioctl(&v.fd, KVM_SET_DEVICE_ATTR, ptr(&a)) }
                .map_err(|e| format!("PMU for vCPU {id}: {e}"))?;
        }
    }

    // CPU 0 starts at the entry point; the others wait for PSCI CPU_ON.
    set_reg(&vcpus[0].fd, REG_PC, s.entry)?;
    set_reg(&vcpus[0].fd, REG_X0, s.x0)?;
    // EL1h with interrupts masked (KVM's reset state, set again to be sure).
    set_reg(&vcpus[0].fd, REG_PSTATE, 0x3C5)?;

    s.gic.set_forward(Some(Arc::new(KvmIrqs {
        vm: Arc::clone(&vm),
        its,
    })));
    install_kick_handler();
    let stopper = Arc::new(Stopper {
        exit: Mutex::new(None),
        done: AtomicBool::new(false),
        runs: vcpus.iter().map(|v| Arc::clone(&v.run)).collect(),
        threads: Mutex::new(Vec::new()),
    });
    let exits = Arc::new(AtomicU64::new(0));
    let start = std::time::Instant::now();
    let mut handles = Vec::new();
    for (id, v) in vcpus.into_iter().enumerate() {
        let (bus, st, exits) = (Arc::clone(s.bus), Arc::clone(&stopper), Arc::clone(&exits));
        let h = std::thread::Builder::new()
            .name(format!("kvm-cpu{id}"))
            .spawn(move || {
                if let Some(r) = vcpu_loop(id, &v, &bus, &st, &exits) {
                    st.finish(r);
                }
            })
            .map_err(|e| e.to_string())?;
        {
            use std::os::unix::thread::JoinHandleExt;
            stopper
                .threads
                .lock()
                .expect("kvm threads")
                .push(h.as_pthread_t());
        }
        handles.push(h);
    }
    // Resets and power-offs from the host.
    let watcher = {
        let (stopper, host) = (Arc::clone(&stopper), Arc::clone(s.host));
        std::thread::Builder::new()
            .name("kvm-host-requests".into())
            .spawn(move || {
                while !stopper.done.load(Ordering::Acquire) {
                    if let Some(e) = host.take() {
                        stopper.finish(Ok(e));
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            })
            .map_err(|e| e.to_string())?
    };
    for h in handles {
        let _ = h.join();
    }
    let _ = watcher.join();
    s.gic.set_forward(None);
    debug(format_args!(
        "{} MMIO exits in {:.1} s",
        exits.load(Ordering::Relaxed),
        start.elapsed().as_secs_f64()
    ));
    let r = stopper.exit.lock().expect("kvm exit").take();
    r.unwrap_or(Ok(Exit::PowerOff(0)))
}

fn set_reg(fd: &OwnedFd, id: u64, v: u64) -> Result<(), String> {
    let r = OneReg { id, addr: ptr(&v) };
    // SAFETY: a kvm_one_reg pointing at a live u64.
    unsafe { ioctl(fd, KVM_SET_ONE_REG, ptr(&r)) }
        .map(|_| ())
        .map_err(|e| format!("setting register {id:#x}: {e}"))
}

fn get_reg(fd: &OwnedFd, id: u64) -> Option<u64> {
    let mut v = 0u64;
    let r = OneReg {
        id,
        addr: &mut v as *mut u64 as u64,
    };
    // SAFETY: a kvm_one_reg pointing at a live u64.
    unsafe { ioctl(fd, KVM_GET_ONE_REG, ptr(&r)) }.ok()?;
    Some(v)
}

/// Creates KVM's GIC at the board's addresses. Returns whether there is an
/// ITS (GICv3) for MSIs.
fn setup_gic(vm: &VmFd, version: u8, cpus: usize) -> Result<bool, String> {
    let create = |kind: u32| -> Result<OwnedFd, String> {
        let mut d = CreateDevice {
            kind,
            fd: 0,
            flags: 0,
        };
        // SAFETY: a kvm_create_device the kernel fills in.
        unsafe { ioctl(&vm.0, KVM_CREATE_DEVICE, &mut d as *mut _ as u64) }
            .map_err(|e| e.to_string())?;
        Ok(owned(d.fd as i32))
    };
    let nr_irqs = 32 + crate::gic::SPIS as u64;
    if version == 3 {
        let gic = create(KVM_DEV_TYPE_ARM_VGIC_V3)
            .map_err(|e| format!("this host's KVM has no GICv3 ({e}); try --gic 2"))?;
        set_attr(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_DIST,
            Some(&crate::GICD_BASE),
        )?;
        set_attr(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V3_ADDR_TYPE_REDIST,
            Some(&crate::GICR_BASE),
        )?;
        let _ = cpus; // KVM lays out one 128 KiB redistributor per vCPU, as we do.
        set_attr(&gic, KVM_DEV_ARM_VGIC_GRP_NR_IRQS, 0, Some(&nr_irqs))?;
        let mut its = false;
        // An ITS for MSIs (KVM reports MSI device IDs only once one
        // exists, so just try).
        if check(&vm.0, KVM_CAP_SIGNAL_MSI) > 0 {
            match create(KVM_DEV_TYPE_ARM_VGIC_ITS) {
                Ok(d) => {
                    set_attr(
                        &d,
                        KVM_DEV_ARM_VGIC_GRP_ADDR,
                        KVM_VGIC_ITS_ADDR_TYPE,
                        Some(&crate::ITS_BASE),
                    )?;
                    set_attr(
                        &d,
                        KVM_DEV_ARM_VGIC_GRP_CTRL,
                        KVM_DEV_ARM_VGIC_CTRL_INIT,
                        None,
                    )?;
                    // The ITS lives as long as the VM; its fd may close.
                    its = check(&vm.0, KVM_CAP_MSI_DEVID) > 0;
                    if !its {
                        eprintln!("[innkeep] KVM's ITS takes no device IDs: PCI devices fall back to INTx");
                    }
                }
                Err(e) => {
                    eprintln!("[innkeep] KVM has no ITS ({e}): PCI devices fall back to INTx")
                }
            }
        } else {
            eprintln!("[innkeep] KVM can't signal MSIs: PCI devices fall back to INTx");
        }
        // The GIC itself is initialised last, as QEMU does (with its ITS
        // already there, the distributor offers LPIs).
        set_attr(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_CTRL,
            KVM_DEV_ARM_VGIC_CTRL_INIT,
            None,
        )?;
        // The VM keeps the GIC alive after its fd closes.
        drop(gic);
        Ok(its)
    } else {
        let gic = create(KVM_DEV_TYPE_ARM_VGIC_V2)
            .map_err(|e| format!("this host's KVM can't emulate a GICv2 ({e}); use --gic 3"))?;
        set_attr(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V2_ADDR_TYPE_DIST,
            Some(&crate::GICD_BASE),
        )?;
        set_attr(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_ADDR,
            KVM_VGIC_V2_ADDR_TYPE_CPU,
            Some(&crate::GICC_BASE),
        )?;
        set_attr(&gic, KVM_DEV_ARM_VGIC_GRP_NR_IRQS, 0, Some(&nr_irqs))?;
        set_attr(
            &gic,
            KVM_DEV_ARM_VGIC_GRP_CTRL,
            KVM_DEV_ARM_VGIC_CTRL_INIT,
            None,
        )?;
        drop(gic);
        Ok(false)
    }
}

/// Runs one vCPU. Returns how the machine ends, if this vCPU ended it.
fn vcpu_loop(
    id: usize,
    v: &Vcpu,
    bus: &Bus,
    stopper: &Stopper,
    exits: &AtomicU64,
) -> Option<Result<Exit, String>> {
    let run = &v.run;
    loop {
        if stopper.done.load(Ordering::Acquire) {
            return None;
        }
        // SAFETY: _IO request without an argument on our vCPU.
        match unsafe { ioctl(&v.fd, KVM_RUN, 0) } {
            Ok(_) => {}
            Err(e) if matches!(e.raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN)) => {
                run.set_immediate_exit(stopper.done.load(Ordering::Acquire));
                continue;
            }
            Err(e) => return Some(Err(format!("KVM_RUN on vCPU {id}: {e}"))),
        }
        match run.exit_reason() {
            KVM_EXIT_MMIO => {
                exits.fetch_add(1, Ordering::Relaxed);
                // SAFETY: the mmio member of kvm_run's exit union: phys_addr
                // at 32, data[8] at 40, len at 48, is_write at 52.
                let (addr, len, write) = unsafe {
                    (
                        std::ptr::read_volatile(run.ptr.add(32) as *const u64),
                        std::ptr::read_volatile(run.ptr.add(48) as *const u32) as usize,
                        std::ptr::read_volatile(run.ptr.add(52)) != 0,
                    )
                };
                let len = len.clamp(1, 8);
                // SAFETY: data[8] inside the mapping.
                let data = unsafe { std::slice::from_raw_parts_mut(run.ptr.add(40), 8) };
                if write {
                    let mut b = [0u8; 8];
                    b[..len].copy_from_slice(&data[..len]);
                    match bus.write(addr, len, u64::from_le_bytes(b)) {
                        None | Some(Stop::Wfi) | Some(Stop::FirmwareCall) => {}
                        Some(Stop::PowerOff(c)) => return Some(Ok(Exit::PowerOff(c))),
                        Some(Stop::Reset) => return Some(Ok(Exit::Reset)),
                    }
                } else {
                    let value = bus.read(addr, len);
                    data[..len].copy_from_slice(&value.to_le_bytes()[..len]);
                }
            }
            KVM_EXIT_SYSTEM_EVENT => {
                // SAFETY: system_event.type at 32.
                let kind = unsafe { std::ptr::read_volatile(run.ptr.add(32) as *const u32) };
                return Some(match kind {
                    KVM_SYSTEM_EVENT_SHUTDOWN => Ok(Exit::PowerOff(0)),
                    KVM_SYSTEM_EVENT_RESET => Ok(Exit::Reset),
                    KVM_SYSTEM_EVENT_CRASH => Err("the guest reported a crash (PSCI)".into()),
                    k => {
                        debug(format_args!("vCPU {id}: system event {k}"));
                        continue;
                    }
                });
            }
            KVM_EXIT_INTR => {}
            KVM_EXIT_ARM_NISV => {
                // SAFETY: arm_nisv: esr_iss at 32, fault_ipa at 40.
                let ipa = unsafe { std::ptr::read_volatile(run.ptr.add(40) as *const u64) };
                return Some(Err(format!(
                    "vCPU {id} accessed MMIO at {ipa:#x} with an instruction KVM can't decode (pc {:#x})",
                    get_reg(&v.fd, REG_PC).unwrap_or(0)
                )));
            }
            r => {
                return Some(Err(format!(
                    "vCPU {id} stopped with KVM exit {r} at pc {:#x}",
                    get_reg(&v.fd, REG_PC).unwrap_or(0)
                )))
            }
        }
    }
}

/// An anonymous, page-aligned copy of the firmware, padded to the flash
/// size with 0xFF (erased flash).
struct Mapping {
    ptr: *mut u8,
    size: usize,
}

impl Mapping {
    fn copy_of(data: &[u8], size: usize) -> Result<Self, String> {
        if data.len() > size {
            return Err("the firmware is larger than the flash".into());
        }
        // SAFETY: a fresh anonymous mapping.
        let p = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                size,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if p == libc::MAP_FAILED {
            return Err(format!("mapping the firmware: {}", errno()));
        }
        let ptr = p.cast::<u8>();
        // SAFETY: inside the new mapping.
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), ptr, data.len());
            std::ptr::write_bytes(ptr.add(data.len()), 0xFF, size - data.len());
        }
        Ok(Self { ptr, size })
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: our own mapping.
        unsafe { libc::munmap(self.ptr.cast(), self.size) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_match_the_kernel_headers() {
        assert_eq!(KVM_CREATE_VM, 0xAE01);
        assert_eq!(KVM_RUN, 0xAE80);
        assert_eq!(KVM_SET_USER_MEMORY_REGION, 0x4020_AE46);
        assert_eq!(KVM_IRQ_LINE, 0x4008_AE61);
        assert_eq!(KVM_SIGNAL_MSI, 0x4020_AEA5);
        assert_eq!(KVM_SET_ONE_REG, 0x4010_AEAC);
        assert_eq!(KVM_GET_ONE_REG, 0x4010_AEAB);
        assert_eq!(KVM_ARM_VCPU_INIT, 0x4020_AEAE);
        assert_eq!(KVM_ARM_PREFERRED_TARGET, 0x8020_AEAF);
        assert_eq!(KVM_CREATE_DEVICE, 0xC00C_AEE0);
        assert_eq!(KVM_SET_DEVICE_ATTR, 0x4018_AEE1);
        assert_eq!(REG_PC, 0x6030_0000_0010_0040);
        assert_eq!(REG_PSTATE, 0x6030_0000_0010_0042);
        assert_eq!(std::mem::size_of::<Msi>(), 32);
        assert_eq!(std::mem::size_of::<MemoryRegion>(), 32);
        assert_eq!(std::mem::size_of::<DeviceAttr>(), 24);
    }
}
