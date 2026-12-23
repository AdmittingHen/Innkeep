// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep boot --arch arm64`: an ARM64 guest on the software CPU, with a
//! serial console, virtio disks, networking, a screen (virtio-gpu, in a
//! window, over VNC or as screenshots) and a keyboard and tablet.

use std::io::Read;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use innkeep_arm64::flash::VarStore;
use innkeep_arm64::{Boot, Config, Exit, Machine, UART_BASE};
use innkeep_core::display::{Display, VirtioGpu};
use innkeep_core::input::{Input, InputSink};
use innkeep_core::virtio::{self, VirtioInput, VirtioMmio, VirtioNet};

use crate::{read_file, BootArgs, DEFAULT_CMDLINE, GPU_BUFFER_BYTES};

type InputDev = Arc<Mutex<VirtioMmio<VirtioInput>>>;

/// Runs `f` on the input device and sends the events, if the guest's
/// driver is ready.
fn feed(dev: &InputDev, f: impl Fn(&mut VirtioInput)) {
    let mut d = dev.lock().expect("input lock");
    if d.driver_ready() {
        d.with_queues(|i, q, m| {
            f(i);
            i.flush(q, m)
        });
    }
}

struct Tablet(InputDev);

impl InputSink for Tablet {
    fn pointer(&self, x: u32, y: u32, width: u32, height: u32, buttons: u8) {
        feed(&self.0, |t| t.pointer(x, y, width, height, buttons));
    }
    fn wheel(&self, steps: i32) {
        feed(&self.0, |t| t.wheel(steps));
    }
}

struct Keyboard(InputDev);

impl InputSink for Keyboard {
    fn key(&self, key: u16, down: bool) {
        feed(&self.0, |k| k.key(key, down));
    }
}

pub fn boot(args: &BootArgs) -> Result<ExitCode, String> {
    let boot = match (&args.kernel, &args.firmware) {
        (Some(k), _) => {
            let cmdline = if args.cmdline == DEFAULT_CMDLINE {
                format!("console=ttyAMA0 earlycon=pl011,{UART_BASE:#x} panic=-1")
            } else {
                args.cmdline.clone()
            };
            Boot::Kernel {
                kernel: read_file(k)?,
                initrd: args.initrd.as_ref().map(read_file).transpose()?,
                cmdline,
            }
        }
        (None, Some(fw)) => {
            if args.initrd.is_some() {
                return Err("--initrd needs --kernel".into());
            }
            Boot::Firmware {
                code: read_file(fw)?,
                vars: VarStore {
                    path: args.efi_vars.clone(),
                    template: args.efi_vars_template.as_ref().map(read_file).transpose()?,
                },
            }
        }
        (None, None) => {
            return Err("ARM64 guests boot UEFI firmware (--firmware, e.g. AAVMF_CODE.fd or QEMU_EFI.fd) or a kernel Image (--kernel)".into())
        }
    };
    if args.tpm.is_some() {
        return Err("ARM64 guests don't have a TPM yet".into());
    }
    let config = Config {
        memory: (args.memory_mib as u64) << 20,
        cpus: args.cpus as usize,
        boot,
        reboot: !args.no_reboot,
    };
    let mut machine = Machine::new(config, Box::new(std::io::stdout()))?;
    // No SATA on this board: CDs and SATA disks become virtio disks, which
    // the firmware and Linux both drive.
    if let Some(iso) = &args.cdrom {
        let cd =
            virtio::VirtioBlock::open(iso, true).map_err(|e| format!("{}: {e}", iso.display()))?;
        machine.add_virtio(cd);
    }
    for path in args.disk.iter().chain(&args.sata_disk) {
        let disk = virtio::VirtioBlock::open(path, args.read_only)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        machine.add_virtio(disk);
    }
    if let Some(spec) = &args.net {
        let mut parts = crate::open_net(spec)?;
        let net = machine.add_virtio_shared(VirtioNet::new(parts.mac, parts.backend));
        std::thread::Builder::new()
            .name("net-rx".into())
            .spawn(move || {
                let mut buf = vec![0u8; 65_536];
                while let Ok(n) = (parts.recv)(&mut buf) {
                    let mut d = net.lock().expect("net lock");
                    if d.driver_ready() {
                        d.with_queues(|n_, q, m| n_.receive(q, m, &buf[..n]));
                    }
                }
            })
            .map_err(|e| e.to_string())?;
    }

    // A screen: virtio-gpu (3D with virtio-gpu-gl), plus a tablet and a
    // keyboard on virtio-input.
    let wants_display =
        args.display || args.window || args.vnc.is_some() || args.screenshot.is_some();
    let input = Input::new();
    let display = if wants_display {
        let d = Display::new(GPU_BUFFER_BYTES).map_err(|e| e.to_string())?;
        let gpu = if args.display_device == "virtio-gpu-gl" {
            #[cfg(target_os = "linux")]
            {
                let virgl = innkeep_core::display::virgl::Virgl::start()?;
                eprintln!("[innkeep] virtio-gpu: 3D through virglrenderer");
                VirtioGpu::with_virgl(d.clone(), virgl)
            }
            #[cfg(not(target_os = "linux"))]
            return Err("3D (virtio-gpu-gl) works on Linux hosts only so far".into());
        } else {
            VirtioGpu::new(d.clone())
        };
        let gpu = machine.add_virtio_shared(gpu);
        d.set_resize_hook(Arc::new(move || {
            let mut g = gpu.lock().expect("gpu lock");
            if g.device.take_resize() {
                g.config_changed();
            }
        }));
        let tablet = machine.add_virtio_shared(VirtioInput::new());
        let keyboard = machine.add_virtio_shared(VirtioInput::keyboard());
        input.connect(Arc::new(Tablet(tablet)));
        input.connect(Arc::new(Keyboard(keyboard)));
        Some(d)
    } else {
        None
    };
    if let Some(d) = &display {
        if let Some(addr) = &args.vnc {
            crate::vnc::start(addr, d.clone(), input.clone())?;
        }
        if let Some(path) = &args.screenshot {
            crate::start_screenshots(path.clone(), d.clone());
        }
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

    let screenshot = args.screenshot.clone();
    let finish_display = display.clone();
    let finish = move |result: Result<Exit, String>| -> ExitCode {
        if let (Some(d), Some(path)) = (&finish_display, &screenshot) {
            crate::save_screenshot(path, d);
        }
        match result {
            Ok(Exit::PowerOff(code)) => {
                eprintln!("[innkeep] guest powered off with exit code {code}");
                ExitCode::from(code.min(255) as u8)
            }
            Ok(Exit::Reset) => {
                eprintln!("[innkeep] guest reset");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("innkeep: {e}");
                ExitCode::from(125)
            }
        }
    };

    if args.window {
        // The window owns the main thread; the machine runs on another and
        // ends the process.
        let display = display.expect("--window turns the display on");
        std::thread::Builder::new()
            .name("arm64".into())
            .spawn(move || {
                let code = finish(machine.run());
                std::process::exit(if code == ExitCode::SUCCESS { 0 } else { 1 });
            })
            .map_err(|e| e.to_string())?;
        let gpu_display = display.clone();
        let on_resize: Option<Box<dyn Fn(u32, u32)>> = Some(Box::new(move |w: u32, h: u32| {
            gpu_display.request_size(w, h)
        }));
        if let Err(e) = crate::run_window(
            display,
            input,
            || {
                eprintln!("[innkeep] window closed");
                std::process::exit(0);
            },
            on_resize,
        ) {
            eprintln!("innkeep: {e}");
            std::process::exit(125);
        }
        loop {
            std::thread::park();
        }
    }
    Ok(finish(machine.run()))
}
