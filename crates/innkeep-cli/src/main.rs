// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep`: run and inspect virtual machines from the command line.

mod console;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{mpsc, Arc};

use clap::{Args, Parser, Subcommand, ValueEnum};
use innkeep_core::devices::{
    Cmos, ExitDevice, Serial16550, CMOS_PORT, CMOS_PORT_LEN, COM1_IRQ, COM1_PORT, EXIT_PORT, I8042,
    I8042_DATA_PORT, I8042_PORT_LEN,
};
use innkeep_core::{
    virtio, Accelerator, CpuEntry, GuestMemory, MmioBus, PioBus, RealModeEntry, RunOutcome, Shared,
    Vcpu, VmConfig, Vmm,
};
use innkeep_emu::EmuAccelerator;
use innkeep_kvm::KvmAccelerator;

/// The built-in test guest (see guests/hello.asm).
const DEMO_GUEST: &[u8] = include_bytes!("../../../guests/hello.bin");

/// Kernel command line used when `--cmdline` is not given: serial console,
/// no PCI or ACPI yet (Innkeep doesn't emulate them yet), reboot through the
/// keyboard controller, and stop on panic instead of hanging.
const DEFAULT_CMDLINE: &str = "console=ttyS0 reboot=k panic=-1 pci=off acpi=off";

#[derive(Parser)]
#[command(name = "innkeep", version, about = "Innkeep virtual machine monitor")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List CPU backends and whether they work on this machine.
    Backends,
    /// Boot a raw 16-bit real-mode image, with its serial port on stdout.
    Run(RunArgs),
    /// Boot a Linux kernel (bzImage) directly, with its console on stdout.
    Boot(BootArgs),
}

#[derive(Args)]
struct CommonArgs {
    /// Which CPU backend to use.
    #[arg(long, value_enum, default_value_t = BackendChoice::Auto)]
    backend: BackendChoice,

    /// Stop after this many VM exits (guards against runaway guests).
    #[arg(long)]
    max_exits: Option<u64>,

    /// Print the CPU registers when the guest stops.
    #[arg(long)]
    regs: bool,
}

#[derive(Args)]
struct RunArgs {
    /// Raw binary to load. Omit and pass --demo for the built-in test guest.
    image: Option<PathBuf>,

    /// Run the built-in test guest.
    #[arg(long, conflicts_with = "image")]
    demo: bool,

    /// Guest RAM in MiB.
    #[arg(long, default_value_t = 1)]
    memory_mib: usize,

    /// Guest address to load the image at and start executing (0000:ADDR).
    #[arg(long, default_value = "0x1000", value_parser = parse_u16)]
    load_addr: u16,

    #[command(flatten)]
    common: CommonArgs,
}

#[derive(Args)]
struct BootArgs {
    /// Linux kernel image (bzImage), e.g. /boot/vmlinuz-*.
    #[arg(long)]
    kernel: PathBuf,

    /// Initramfs (cpio archive, optionally compressed).
    #[arg(long)]
    initrd: Option<PathBuf>,

    /// Kernel command line.
    #[arg(long, default_value = DEFAULT_CMDLINE)]
    cmdline: String,

    /// Guest RAM in MiB.
    #[arg(long, default_value_t = 512)]
    memory_mib: usize,

    /// Number of virtual CPUs.
    #[arg(long, default_value_t = 1)]
    cpus: u32,

    /// Raw disk image to attach as a virtio disk (/dev/vda, /dev/vdb, ...).
    /// Repeat for more disks.
    #[arg(long)]
    disk: Vec<PathBuf>,

    /// Attach the disks read-only.
    #[arg(long)]
    read_only: bool,

    /// Network device: `tap:NAME` connects to a host TAP interface
    /// (Linux; create it with `sudo ip tuntap add NAME mode tap user $USER`).
    #[arg(long)]
    net: Option<String>,

    #[command(flatten)]
    common: CommonArgs,
}

#[derive(Clone, Copy, ValueEnum)]
enum BackendChoice {
    /// KVM if it is available, otherwise the emulator.
    Auto,
    /// Hardware virtualization through Linux KVM.
    Kvm,
    /// Software emulation (any host, slower).
    Emu,
}

fn parse_u16(s: &str) -> Result<u16, String> {
    let parsed = match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) => u16::from_str_radix(hex, 16),
        None => s.parse(),
    };
    parsed.map_err(|e| format!("`{s}` is not a 16-bit address: {e}"))
}

fn all_backends() -> Vec<Box<dyn Accelerator>> {
    vec![Box::new(KvmAccelerator), Box::new(EmuAccelerator)]
}

fn pick_backend(choice: BackendChoice) -> Result<Box<dyn Accelerator>, String> {
    match choice {
        BackendChoice::Emu => Ok(Box::new(EmuAccelerator)),
        BackendChoice::Kvm => {
            KvmAccelerator
                .probe()
                .map_err(|why| format!("kvm backend unavailable: {why}"))?;
            Ok(Box::new(KvmAccelerator))
        }
        BackendChoice::Auto => Ok(all_backends()
            .into_iter()
            .find(|b| b.probe().is_ok())
            .expect("the emulator is always available")),
    }
}

fn read_file(path: &PathBuf) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))
}

fn cmd_backends() -> ExitCode {
    for b in all_backends() {
        match b.probe() {
            Ok(()) => println!("{:<5} available", b.name()),
            Err(why) => println!("{:<5} unavailable: {why}", b.name()),
        }
    }
    ExitCode::SUCCESS
}

/// Runs a VM to completion and turns the outcome into a process exit code.
fn run_vm(vmm: &mut Vmm, vcpu: &mut dyn Vcpu, common: &CommonArgs) -> Result<ExitCode, String> {
    vmm.max_exits = common.max_exits;
    let outcome = vmm.run(vcpu);

    if common.regs {
        if let Ok(r) = vcpu.registers() {
            eprintln!(
                "[innkeep] AX={:04x} BX={:04x} CX={:04x} DX={:04x} SI={:04x} DI={:04x} \
                 BP={:04x} SP={:04x} CS:IP={:04x}:{:04x} FLAGS={:04x}",
                r.ax, r.bx, r.cx, r.dx, r.si, r.di, r.bp, r.sp, r.cs, r.ip, r.flags
            );
        }
    }

    report_outcome(outcome.map_err(|e| format!("VM stopped with an error: {e}")))
        .map(|code| ExitCode::from(code as u8))
}

/// Prints how the VM ended and returns the process exit code.
fn report_outcome(outcome: Result<RunOutcome, String>) -> Result<i32, String> {
    match outcome? {
        RunOutcome::PoweredOff(code) => {
            eprintln!("[innkeep] guest powered off with exit code {code}");
            Ok(code.min(255) as i32)
        }
        RunOutcome::Halted => {
            eprintln!("[innkeep] guest halted");
            Ok(0)
        }
        RunOutcome::Reset => {
            eprintln!("[innkeep] guest requested a reset; stopping");
            Ok(0)
        }
        RunOutcome::Shutdown(reason) => {
            eprintln!("[innkeep] stopped: {reason}");
            Ok(0)
        }
        RunOutcome::ExitLimit => Err("stopped: exit limit reached".into()),
    }
}

fn cmd_run(args: RunArgs) -> Result<ExitCode, String> {
    let image = match (&args.image, args.demo) {
        (Some(path), _) => read_file(path)?,
        (None, true) => DEMO_GUEST.to_vec(),
        (None, false) => return Err("give an image to run, or --demo".into()),
    };

    let backend = pick_backend(args.common.backend)?;
    let memory = Arc::new(
        GuestMemory::new(args.memory_mib.max(1) * 1024 * 1024).map_err(|e| e.to_string())?,
    );
    memory
        .write(u64::from(args.load_addr), &image)
        .map_err(|e| {
            format!(
                "image ({} bytes) does not fit at {:#x}: {e}",
                image.len(),
                args.load_addr
            )
        })?;

    let mut vm = backend
        .create_vm(Arc::clone(&memory), &VmConfig::default())
        .map_err(|e| e.to_string())?;
    let entry = CpuEntry::RealMode(RealModeEntry::flat(args.load_addr));
    let mut vcpu = vm.create_vcpu(0, &entry).map_err(|e| e.to_string())?;

    let mut bus = PioBus::new();
    bus.insert(
        COM1_PORT,
        8,
        Box::new(Serial16550::new(Box::new(std::io::stdout()))),
    );
    bus.insert(EXIT_PORT, 1, Box::new(ExitDevice));

    eprintln!(
        "[innkeep] backend: {}, RAM: {} MiB",
        backend.name(),
        memory.size() >> 20
    );
    run_vm(&mut Vmm::new(bus), vcpu.as_mut(), &args.common)
}

/// Guest-physical base of the first virtio-mmio device (above RAM, below
/// the IOAPIC and local APIC).
const VIRTIO_MMIO_BASE: u64 = 0xD000_0000;
/// ISA interrupt lines free for virtio devices on a PC.
const VIRTIO_IRQS: [u32; 9] = [5, 6, 7, 9, 10, 11, 12, 14, 15];
/// Guest RAM must end below the MMIO window for now.
const MAX_MEMORY_MIB: usize = 3072;

fn cmd_boot(args: BootArgs) -> Result<ExitCode, String> {
    let kernel = read_file(&args.kernel)?;
    let initrd = args.initrd.as_ref().map(read_file).transpose()?;
    if args.memory_mib > MAX_MEMORY_MIB {
        return Err(format!(
            "at most {MAX_MEMORY_MIB} MiB of guest RAM is supported for now"
        ));
    }
    if args.cpus == 0 || args.cpus > innkeep_boot::MAX_CPUS {
        return Err(format!("--cpus must be 1 to {}", innkeep_boot::MAX_CPUS));
    }
    let device_count = args.disk.len() + usize::from(args.net.is_some());
    if device_count > VIRTIO_IRQS.len() {
        return Err(format!(
            "at most {} disks and network devices in total",
            VIRTIO_IRQS.len()
        ));
    }

    let backend = pick_backend(args.common.backend)?;
    if backend.name() != "kvm" {
        let why = KvmAccelerator.probe().err().unwrap_or_default();
        return Err(format!(
            "booting Linux needs the kvm backend for now (the emulator runs only 16-bit \
             test guests). KVM: {why}"
        ));
    }
    let memory = Arc::new(
        GuestMemory::new(args.memory_mib.max(64) * 1024 * 1024).map_err(|e| e.to_string())?,
    );

    let config = VmConfig {
        interrupt_controller: true,
    };
    let mut vm = backend
        .create_vm(Arc::clone(&memory), &config)
        .map_err(|e| e.to_string())?;
    let irq_line = vm
        .irq_line()
        .ok_or("the kvm backend did not provide an interrupt controller")?;

    // Devices on the memory-mapped bus, each announced on the command line.
    let mut mmio = MmioBus::new();
    let mut cmdline = args.cmdline.clone();
    let mut slots = (0..VIRTIO_IRQS.len()).map(|i| {
        (
            VIRTIO_MMIO_BASE + i as u64 * virtio::MMIO_REGION_SIZE,
            VIRTIO_IRQS[i],
        )
    });
    for path in &args.disk {
        let (base, irq) = slots.next().expect("checked above");
        let disk = virtio::VirtioBlock::open(path, args.read_only)
            .map_err(|e| format!("cannot open disk {}: {e}", path.display()))?;
        eprintln!(
            "[innkeep] disk: {} ({} MiB{})",
            path.display(),
            (disk.sectors() * 512) >> 20,
            if args.read_only { ", read-only" } else { "" }
        );
        let dev =
            virtio::VirtioMmio::new(disk, Arc::clone(&memory)).with_irq(Arc::clone(&irq_line), irq);
        mmio.insert(base, virtio::MMIO_REGION_SIZE, Box::new(dev));
        cmdline.push(' ');
        cmdline.push_str(&virtio::cmdline_entry(base, irq));
    }
    let net_start = match &args.net {
        None => None,
        Some(spec) => {
            let (base, irq) = slots.next().expect("checked above");
            let start = attach_net(spec, &memory, &irq_line, &mut mmio, base, irq)?;
            cmdline.push(' ');
            cmdline.push_str(&virtio::cmdline_entry(base, irq));
            Some(start)
        }
    };

    let loaded = innkeep_boot::load_linux(&memory, &kernel, initrd.as_deref(), &cmdline)
        .map_err(|e| e.to_string())?;
    innkeep_boot::write_mp_table(&memory, args.cpus).map_err(|e| e.to_string())?;

    let mut vcpus = Vec::new();
    for id in 0..args.cpus {
        let entry = if id == 0 {
            CpuEntry::Long64(loaded.entry)
        } else {
            CpuEntry::WaitForStartup
        };
        vcpus.push(vm.create_vcpu(id, &entry).map_err(|e| e.to_string())?);
    }

    let (serial_dev, serial) = Shared::new(
        Serial16550::new(Box::new(std::io::stdout())).with_irq(Arc::clone(&irq_line), COM1_IRQ),
    );
    let mut pio = PioBus::new();
    pio.insert(COM1_PORT, 8, Box::new(serial_dev));
    pio.insert(I8042_DATA_PORT, I8042_PORT_LEN, Box::new(I8042::new()));
    pio.insert(CMOS_PORT, CMOS_PORT_LEN, Box::new(Cmos::new()));
    pio.insert(EXIT_PORT, 1, Box::new(ExitDevice));

    eprintln!(
        "[innkeep] backend: {}, CPUs: {}, RAM: {} MiB, kernel: {}",
        backend.name(),
        args.cpus,
        memory.size() >> 20,
        loaded.version.as_deref().unwrap_or("unknown version")
    );
    if let Some((addr, size)) = loaded.initrd {
        eprintln!("[innkeep] initramfs: {} KiB at {addr:#x}", size >> 10);
    }

    let mut vmm = Vmm::with_buses(pio, mmio);
    vmm.max_exits = args.common.max_exits;

    // The first vCPU (or the console) to finish decides the outcome.
    let (done_tx, done_rx) = mpsc::channel::<Result<RunOutcome, String>>();
    if let Some(start) = net_start {
        start();
    }
    let quit_tx = done_tx.clone();
    console::start(serial, move |event| match event {
        console::ConsoleEvent::Quit => {
            let _ = quit_tx.send(Ok(RunOutcome::Shutdown("quit from the console".into())));
        }
    });
    for (id, mut vcpu) in vcpus.into_iter().enumerate() {
        let vmm = vmm.clone();
        let tx = done_tx.clone();
        std::thread::Builder::new()
            .name(format!("vcpu{id}"))
            .spawn(move || {
                let result = vmm.run(vcpu.as_mut()).map_err(|e| e.to_string());
                let _ = tx.send(result);
            })
            .map_err(|e| format!("cannot start vCPU thread: {e}"))?;
    }
    drop(done_tx);

    let outcome = done_rx
        .recv()
        .unwrap_or_else(|_| Err("all vCPUs stopped".into()));
    console::restore_terminal();
    let code = report_outcome(outcome.map_err(|e| format!("VM stopped with an error: {e}")));
    // Other vCPU threads may still be inside the hypervisor; end the process.
    std::process::exit(match code {
        Ok(c) => c,
        Err(e) => {
            eprintln!("innkeep: {e}");
            125
        }
    });
}

/// Attaches a network device. `spec` is `tap:NAME`. Returns a function that
/// starts receiving once the VM is about to run.
#[cfg(target_os = "linux")]
fn attach_net(
    spec: &str,
    memory: &Arc<GuestMemory>,
    irq_line: &Arc<dyn innkeep_core::IrqLine>,
    mmio: &mut MmioBus,
    base: u64,
    irq: u32,
) -> Result<Box<dyn FnOnce()>, String> {
    let name = spec
        .strip_prefix("tap:")
        .ok_or_else(|| format!("unknown network `{spec}`; use tap:NAME"))?;
    let tap = virtio::tap::Tap::open(name).map_err(|e| e.to_string())?;
    let mut reader = tap.reader().map_err(|e| e.to_string())?;
    let mac = virtio::mac_from_seed(std::process::id());
    eprintln!(
        "[innkeep] network: TAP {} (guest MAC {})",
        tap.name(),
        mac.iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":")
    );
    let net = virtio::VirtioNet::new(mac, Box::new(tap));
    let (dev, shared) = Shared::new(
        virtio::VirtioMmio::new(net, Arc::clone(memory)).with_irq(Arc::clone(irq_line), irq),
    );
    mmio.insert(base, virtio::MMIO_REGION_SIZE, Box::new(dev));
    Ok(Box::new(move || {
        std::thread::Builder::new()
            .name("net-rx".into())
            .spawn(move || {
                let mut buf = vec![0u8; 65_536];
                while let Ok(n) = reader.recv(&mut buf) {
                    let mut t = shared.lock().expect("net lock poisoned");
                    if t.driver_ready() {
                        t.with_queues(|net, queues, mem| net.receive(queues, mem, &buf[..n]));
                    }
                }
            })
            .expect("spawn network thread");
    }))
}

#[cfg(not(target_os = "linux"))]
fn attach_net(
    _spec: &str,
    _memory: &Arc<GuestMemory>,
    _irq_line: &Arc<dyn innkeep_core::IrqLine>,
    _mmio: &mut MmioBus,
    _base: u64,
    _irq: u32,
) -> Result<Box<dyn FnOnce()>, String> {
    Err("networking is only available on Linux hosts so far".into())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Backends => return cmd_backends(),
        Command::Run(args) => cmd_run(args),
        Command::Boot(args) => cmd_boot(args),
    };
    result.unwrap_or_else(|e| {
        eprintln!("innkeep: {e}");
        ExitCode::from(125)
    })
}
