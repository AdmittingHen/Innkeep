// SPDX-License-Identifier: GPL-2.0-or-later
//! `openbox`: run and inspect virtual machines from the command line.

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use clap::{Parser, Subcommand, ValueEnum};
use openbox_core::devices::{ExitDevice, Serial16550, COM1_PORT, EXIT_PORT};
use openbox_core::{Accelerator, GuestMemory, PioBus, RealModeEntry, RunOutcome, Vmm};
use openbox_emu::EmuAccelerator;
use openbox_kvm::KvmAccelerator;

/// The built-in test guest (see guests/hello.asm).
const DEMO_GUEST: &[u8] = include_bytes!("../../../guests/hello.bin");

#[derive(Parser)]
#[command(name = "openbox", version, about = "OpenBox virtual machine monitor")]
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
}

#[derive(Parser)]
struct RunArgs {
    /// Raw binary to load. Omit and pass --demo for the built-in test guest.
    image: Option<PathBuf>,

    /// Run the built-in test guest.
    #[arg(long, conflicts_with = "image")]
    demo: bool,

    /// Which CPU backend to use.
    #[arg(long, value_enum, default_value_t = BackendChoice::Auto)]
    backend: BackendChoice,

    /// Guest RAM in MiB.
    #[arg(long, default_value_t = 1)]
    memory_mib: usize,

    /// Guest address to load the image at and start executing (0000:ADDR).
    #[arg(long, default_value = "0x1000", value_parser = parse_u16)]
    load_addr: u16,

    /// Stop after this many VM exits (guards against runaway guests).
    #[arg(long)]
    max_exits: Option<u64>,

    /// Print the CPU registers when the guest stops.
    #[arg(long)]
    regs: bool,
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

fn cmd_backends() -> ExitCode {
    for b in all_backends() {
        match b.probe() {
            Ok(()) => println!("{:<5} available", b.name()),
            Err(why) => println!("{:<5} unavailable: {why}", b.name()),
        }
    }
    ExitCode::SUCCESS
}

fn cmd_run(args: RunArgs) -> Result<ExitCode, String> {
    let image = match (&args.image, args.demo) {
        (Some(path), _) => {
            std::fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?
        }
        (None, true) => DEMO_GUEST.to_vec(),
        (None, false) => return Err("give an image to run, or --demo".into()),
    };

    let backend = pick_backend(args.backend)?;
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
        .create_vm(Arc::clone(&memory))
        .map_err(|e| e.to_string())?;
    let mut vcpu = vm
        .create_vcpu(0, &RealModeEntry::flat(args.load_addr))
        .map_err(|e| e.to_string())?;

    let mut bus = PioBus::new();
    bus.insert(
        COM1_PORT,
        8,
        Box::new(Serial16550::new(Box::new(std::io::stdout()))),
    );
    bus.insert(EXIT_PORT, 1, Box::new(ExitDevice));
    let mut vmm = Vmm::new(bus);
    vmm.max_exits = args.max_exits;

    eprintln!(
        "[openbox] backend: {}, RAM: {} MiB",
        backend.name(),
        memory.size() >> 20
    );
    let outcome = vmm.run(vcpu.as_mut());

    if args.regs {
        if let Ok(r) = vcpu.registers() {
            eprintln!(
                "[openbox] AX={:04x} BX={:04x} CX={:04x} DX={:04x} SI={:04x} DI={:04x} \
                 BP={:04x} SP={:04x} CS:IP={:04x}:{:04x} FLAGS={:04x}",
                r.ax, r.bx, r.cx, r.dx, r.si, r.di, r.bp, r.sp, r.cs, r.ip, r.flags
            );
        }
    }

    match outcome.map_err(|e| format!("VM stopped with an error: {e}"))? {
        RunOutcome::PoweredOff(code) => {
            eprintln!("[openbox] guest powered off with exit code {code}");
            Ok(ExitCode::from(code.min(255) as u8))
        }
        RunOutcome::Halted => {
            eprintln!("[openbox] guest halted");
            Ok(ExitCode::SUCCESS)
        }
        RunOutcome::Shutdown(reason) => Err(format!("guest shut down: {reason}")),
        RunOutcome::ExitLimit => Err("stopped: exit limit reached".into()),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.command {
        Command::Backends => cmd_backends(),
        Command::Run(args) => cmd_run(args).unwrap_or_else(|e| {
            eprintln!("openbox: {e}");
            ExitCode::from(125)
        }),
    }
}
