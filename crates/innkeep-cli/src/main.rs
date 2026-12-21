// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep`: run and inspect virtual machines from the command line.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Args, Parser, Subcommand, ValueEnum};
use innkeep_core::devices::{
    Cmos, ExitDevice, Serial16550, CMOS_PORT, CMOS_PORT_LEN, COM1_IRQ, COM1_PORT, EXIT_PORT, I8042,
    I8042_DATA_PORT, I8042_PORT_LEN,
};
use innkeep_core::{
    Accelerator, CpuEntry, GuestMemory, PioBus, RealModeEntry, RunOutcome, Vcpu, VmConfig, Vmm,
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

    match outcome.map_err(|e| format!("VM stopped with an error: {e}"))? {
        RunOutcome::PoweredOff(code) => {
            eprintln!("[innkeep] guest powered off with exit code {code}");
            Ok(ExitCode::from(code.min(255) as u8))
        }
        RunOutcome::Halted => {
            eprintln!("[innkeep] guest halted");
            Ok(ExitCode::SUCCESS)
        }
        RunOutcome::Reset => {
            eprintln!("[innkeep] guest requested a reset; stopping");
            Ok(ExitCode::SUCCESS)
        }
        RunOutcome::Shutdown(reason) => Err(format!("guest shut down: {reason}")),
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

fn cmd_boot(args: BootArgs) -> Result<ExitCode, String> {
    let kernel = read_file(&args.kernel)?;
    let initrd = args.initrd.as_ref().map(read_file).transpose()?;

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
    let loaded = innkeep_boot::load_linux(&memory, &kernel, initrd.as_deref(), &args.cmdline)
        .map_err(|e| e.to_string())?;

    let config = VmConfig {
        interrupt_controller: true,
    };
    let mut vm = backend
        .create_vm(Arc::clone(&memory), &config)
        .map_err(|e| e.to_string())?;
    let mut vcpu = vm
        .create_vcpu(0, &CpuEntry::Long64(loaded.entry))
        .map_err(|e| e.to_string())?;

    let mut serial = Serial16550::new(Box::new(std::io::stdout()));
    if let Some(line) = vm.irq_line() {
        serial = serial.with_irq(line, COM1_IRQ);
    }
    let mut bus = PioBus::new();
    bus.insert(COM1_PORT, 8, Box::new(serial));
    bus.insert(I8042_DATA_PORT, I8042_PORT_LEN, Box::new(I8042::new()));
    bus.insert(CMOS_PORT, CMOS_PORT_LEN, Box::new(Cmos::new()));
    bus.insert(EXIT_PORT, 1, Box::new(ExitDevice));

    eprintln!(
        "[innkeep] backend: {}, RAM: {} MiB, kernel: {}",
        backend.name(),
        memory.size() >> 20,
        loaded.version.as_deref().unwrap_or("unknown version")
    );
    if let Some((addr, size)) = loaded.initrd {
        eprintln!("[innkeep] initramfs: {} KiB at {addr:#x}", size >> 10);
    }
    run_vm(&mut Vmm::new(bus), vcpu.as_mut(), &args.common)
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
