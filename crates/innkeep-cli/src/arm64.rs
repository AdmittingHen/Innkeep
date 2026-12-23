// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep boot --arch arm64`: an ARM64 guest on the software CPU.

use std::io::Read;
use std::process::ExitCode;

use innkeep_arm64::{Config, Exit, Machine, UART_BASE};

use crate::{read_file, BootArgs, DEFAULT_CMDLINE};

pub fn boot(args: &BootArgs) -> Result<ExitCode, String> {
    let kernel = match &args.kernel {
        Some(k) => read_file(k)?,
        None => return Err("ARM64 guests boot a kernel Image: give --kernel".into()),
    };
    if args.cpus != 1 {
        return Err("ARM64 guests have one CPU so far".into());
    }
    let initrd = args.initrd.as_ref().map(read_file).transpose()?;
    let cmdline = if args.cmdline == DEFAULT_CMDLINE {
        format!("console=ttyAMA0 earlycon=pl011,{UART_BASE:#x} panic=-1")
    } else {
        args.cmdline.clone()
    };
    let config = Config {
        memory: (args.memory_mib as u64) << 20,
        kernel,
        initrd,
        cmdline,
    };
    let mut machine = Machine::new(config, Box::new(std::io::stdout()))?;
    for path in &args.disk {
        let disk = innkeep_core::virtio::VirtioBlock::open(path, args.read_only)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        machine.add_virtio(disk);
    }
    // Serial input from our stdin.
    let uart = machine.uart.clone();
    std::thread::Builder::new()
        .name("console".into())
        .spawn(move || {
            let mut buf = [0u8; 256];
            let mut stdin = std::io::stdin();
            while let Ok(n) = stdin.read(&mut buf) {
                if n == 0 {
                    break;
                }
                uart.input(&buf[..n]);
            }
        })
        .map_err(|e| e.to_string())?;
    eprintln!("[innkeep] ARM64 guest on the software CPU (emulated, slower than a hypervisor)");
    match machine.run()? {
        Exit::PowerOff(code) => {
            eprintln!("[innkeep] guest powered off with exit code {code}");
            Ok(ExitCode::from(code.min(255) as u8))
        }
        Exit::Reset => {
            eprintln!("[innkeep] guest reset");
            Ok(ExitCode::SUCCESS)
        }
    }
}
