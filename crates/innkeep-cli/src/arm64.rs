// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep boot --arch arm64`: an ARM64 guest on the software CPU, with a
//! serial console, virtio disks, networking, a screen (virtio-gpu, in a
//! window, over VNC or as screenshots) and a keyboard and tablet.

use std::io::Read;
use std::process::ExitCode;
use std::sync::Arc;

use innkeep_arm64::flash::VarStore;
use innkeep_arm64::pcie::VirtioHandle;
use innkeep_arm64::{Boot, Config, Exit, Machine, UART_BASE};
use innkeep_core::display::{Display, VirtioGpu};
use innkeep_core::input::{Input, InputSink};
use innkeep_core::virtio::{self, VirtioInput, VirtioNet};

use crate::{read_file, BootArgs, DEFAULT_CMDLINE, GPU_BUFFER_BYTES};

type InputDev = VirtioHandle<VirtioInput>;

/// Puts the screen resolution into the firmware's variables: the file if
/// it exists (else the template it will start from).
fn set_resolution(vars: &mut VarStore, w: u32, h: u32) -> Result<(), String> {
    use innkeep_arm64::varstore;
    match &vars.path {
        Some(p) if p.exists() => {
            let mut fv = std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()))?;
            if varstore::resolution(&fv) != Some((w, h)) {
                varstore::set_resolution(&mut fv, w, h)
                    .map_err(|e| format!("{}: {e}", p.display()))?;
                std::fs::write(p, &fv).map_err(|e| format!("{}: {e}", p.display()))?;
            }
            Ok(())
        }
        _ => match &mut vars.template {
            Some(t) => varstore::set_resolution(t, w, h),
            None => Err("--resolution needs the firmware's variables (--efi-vars-template)".into()),
        },
    }
}

/// Runs `f` on the input device and sends the events (on the event queue),
/// if the guest's driver is ready.
fn feed(dev: &InputDev, f: impl Fn(&mut VirtioInput)) {
    dev.with_queues(0, |i, q, m| {
        f(i);
        i.flush(q, m)
    });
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
            let mut vars = VarStore {
                path: args.efi_vars.clone(),
                template: args.efi_vars_template.as_ref().map(read_file).transpose()?,
            };
            if let Some(r) = &args.resolution {
                let (w, h) = crate::parse_resolution(r)?;
                set_resolution(&mut vars, w, h)?;
                eprintln!("[innkeep] firmware screen resolution: {w}x{h}");
            }
            Boot::Firmware {
                code: read_file(fw)?,
                vars,
            }
        }
        (None, None) => {
            return Err("ARM64 guests boot UEFI firmware (--firmware, e.g. AAVMF_CODE.fd or QEMU_EFI.fd) or a kernel Image (--kernel)".into())
        }
    };
    let kvm = match args.common.backend {
        crate::BackendChoice::Emu => false,
        crate::BackendChoice::Kvm => {
            innkeep_arm64::kvm_available()
                .map_err(|why| format!("kvm backend unavailable: {why}"))?;
            true
        }
        crate::BackendChoice::Whp => {
            return Err("ARM64 guests run on KVM (Linux on ARM64) or the emulator".into())
        }
        crate::BackendChoice::Auto => innkeep_arm64::kvm_available().is_ok(),
    };
    eprintln!(
        "[innkeep] arm64: {}",
        if kvm {
            "KVM (the guest runs on the host CPU)"
        } else {
            "software CPU"
        }
    );
    let config = Config {
        kvm,
        rtc_offset: if args.rtc_local {
            innkeep_core::clock::local_offset_secs()
        } else {
            0
        },
        memory: (args.memory_mib as u64) << 20,
        cpus: args.cpus as usize,
        // Firmware boots: virtio on PCI, where the firmware looks for disks,
        // network cards and displays (and operating systems expect them).
        // Kernels booted directly default to virtio-mmio.
        virtio_pci: match args.virtio {
            Some(t) => t == crate::Transport::Pci,
            None => matches!(boot, Boot::Firmware { .. }),
        },
        boot,
        reboot: !args.no_reboot,
        acpi: !args.no_acpi,
        gic_version: args.gic,
    };
    let mut machine = Machine::new(config, Box::new(std::io::stdout()))?;
    if let Some(dir) = &args.tpm {
        #[cfg(unix)]
        {
            let backend = crate::tpm::Swtpm::start(dir)?;
            eprintln!("[innkeep] TPM 2.0: swtpm, state in {}", dir.display());
            machine.add_tpm(Box::new(backend));
        }
        #[cfg(not(unix))]
        return Err(format!(
            "--tpm {}: isn't supported on this host yet (it needs swtpm over Unix sockets)",
            dir.display()
        ));
    }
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
    for (i, path) in args.nvme_disk.iter().enumerate() {
        let disk = innkeep_core::disk::open(path, args.read_only)
            .map_err(|e| format!("cannot open disk {}: {e}", path.display()))?;
        eprintln!(
            "[innkeep] NVMe disk: {} ({} MiB, {})",
            path.display(),
            disk.size() >> 20,
            disk.format().name()
        );
        let memory = Arc::clone(machine.memory());
        let serial = format!("INNKEEP-NVME{i}");
        machine.add_pci(|irq, bar, spi| {
            Box::new(innkeep_core::storage::Nvme::new(
                memory,
                irq,
                bar,
                Some(spi),
                disk,
                &serial,
            ))
        })?;
    }
    let mut usb_net = None;
    match args.net_device.as_str() {
        "virtio" | "usb" => {}
        other => {
            return Err(format!(
                "--net-device: unknown card {other} (virtio or usb)"
            ))
        }
    }
    if let Some(spec) = args.net.as_ref().filter(|_| args.net_device == "usb") {
        let mut parts = crate::open_net(spec)?;
        let (dev, rx) = innkeep_core::usb::net::UsbNet::new(parts.mac, parts.backend);
        usb_net = Some(dev);
        std::thread::Builder::new()
            .name("usb-net-rx".into())
            .spawn(move || {
                let mut buf = vec![0u8; 65_536];
                while let Ok(n) = (parts.recv)(&mut buf) {
                    rx.receive(&buf[..n]);
                }
            })
            .map_err(|e| e.to_string())?;
    } else if let Some(spec) = &args.net {
        let mut parts = crate::open_net(spec)?;
        let net = machine.add_virtio_shared(VirtioNet::new(parts.mac, parts.backend));
        std::thread::Builder::new()
            .name("net-rx".into())
            .spawn(move || {
                let mut buf = vec![0u8; 65_536];
                while let Ok(n) = (parts.recv)(&mut buf) {
                    // Queue 0 receives.
                    net.with_queues(0, |n_, q, m| n_.receive(q, m, &buf[..n]));
                }
            })
            .map_err(|e| e.to_string())?;
    }

    // Sound: Intel HD Audio on PCI (Linux's snd-hda-intel and Windows'
    // HD Audio class driver both drive it).
    if let Some(spec) = &args.audio {
        let (sink, description) = crate::audio::open(spec)?;
        let memory = Arc::clone(machine.memory());
        machine.add_pci(move |irq, bar, intx| {
            Box::new(innkeep_core::audio::Hda::new(
                memory,
                irq,
                bar,
                Some(intx),
                sink,
            ))
        })?;
        eprintln!("[innkeep] sound: Intel HD Audio, {description}");
    }
    // Shared folders (virtio-fs).
    for spec in &args.share {
        let (tag, folder, ro) = crate::parse_share(spec)?;
        let fs = virtio::VirtioFs::new(&tag, &folder, ro)
            .map_err(|e| format!("cannot share {}: {e}", folder.display()))?;
        eprintln!(
            "[innkeep] shared folder: {} as `{tag}`{} (Linux guest: mount -t virtiofs {tag} /mnt)",
            folder.display(),
            if ro { ", read-only" } else { "" }
        );
        machine.add_virtio(fs);
    }
    // The guest agent's channel: virtio-console, or a USB serial port.
    let mut agent_serial = None;
    let guest_agent = if args.agent {
        let mode = crate::agent::ClipboardMode::parse(&args.clipboard)?;
        let (tx, events) = std::sync::mpsc::channel();
        let send: crate::devices::PortSender = match args.agent_device.as_str() {
            "usb" => {
                let (dev, stx) =
                    innkeep_core::usb::serial::UsbSerial::new(innkeep_agent::USB_PRODUCT, tx);
                agent_serial = Some(dev);
                Arc::new(move |data: &[u8]| stx.send(data))
            }
            "virtio" => {
                let port = machine
                    .add_virtio_shared(virtio::VirtioConsole::new(innkeep_agent::PORT_NAME, tx));
                Arc::new(move |data: &[u8]| {
                    if !port.driver_ready() {
                        return false;
                    }
                    port.with_queues(0, |c, q, m| {
                        c.push(data);
                        c.flush(q, m)
                    });
                    true
                })
            }
            other => return Err(format!("--agent-device {other}: use virtio or usb")),
        };
        eprintln!(
            "[innkeep] guest agent channel: {} (clipboard: {})",
            if agent_serial.is_some() {
                "USB serial port".to_string()
            } else {
                innkeep_agent::PORT_NAME.to_string()
            },
            args.clipboard
        );
        Some(crate::agent::Agent::start(send, events, mode))
    } else {
        None
    };

    // A screen: virtio-gpu (3D with virtio-gpu-gl), plus a tablet and a
    // keyboard on virtio-input.
    let wants_display =
        args.display || args.window || args.vnc.is_some() || args.screenshot.is_some();
    // Keyboard and tablet on USB with firmware (which, like boot loaders,
    // only drives USB keyboards) or --usb; otherwise on virtio-input.
    let usb_input = wants_display
        && (args.usb
            || (args.firmware.is_some() && args.kernel.is_none())
            || args.display_device == "ramfb");
    let input = Input::new();
    let display = if wants_display && args.display_device == "ramfb" {
        // A plain framebuffer the firmware sets up in guest RAM: what
        // Windows' basic display driver draws on.
        if args.firmware.is_none() || args.kernel.is_some() {
            return Err("ramfb needs firmware (--firmware)".into());
        }
        let d = Display::with_vram(Arc::clone(machine.memory()));
        machine.add_ramfb(d.clone());
        Some(d)
    } else if wants_display {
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
            if gpu.device(|g| g.take_resize()) {
                gpu.config_changed();
            }
        }));
        if !usb_input {
            let tablet = machine.add_virtio_shared(VirtioInput::new());
            let keyboard = machine.add_virtio_shared(VirtioInput::keyboard());
            input.connect(Arc::new(Tablet(tablet)));
            input.connect(Arc::new(Keyboard(keyboard)));
        }
        Some(d)
    } else {
        None
    };

    // USB: a keyboard and tablet when booting firmware (which, like boot
    // loaders, only drives USB keyboards), plus any USB disks.
    if usb_input
        || args.usb
        || !args.usb_disk.is_empty()
        || args.usb_cdrom.is_some()
        || !args.usb_host.is_empty()
        || usb_net.is_some()
        || agent_serial.is_some()
    {
        let mut usb: Vec<Box<dyn innkeep_core::usb::UsbDevice>> = Vec::new();
        if let Some(net) = usb_net.take() {
            usb.push(Box::new(net));
        }
        if let Some(serial) = agent_serial.take() {
            usb.push(Box::new(serial));
        }
        if usb_input || args.usb {
            let (tablet, tablet_feed) = innkeep_core::usb::hid::Tablet::new();
            let (keyboard, keyboard_feed) = innkeep_core::usb::keyboard::Keyboard::new();
            usb.push(Box::new(keyboard));
            usb.push(Box::new(tablet));
            input.connect(Arc::new(keyboard_feed));
            input.connect(Arc::new(tablet_feed));
        }
        if let Some(iso) = &args.usb_cdrom {
            let cd = innkeep_core::usb::storage::MassStorage::open_cdrom(iso)
                .map_err(|e| format!("{}: {e}", iso.display()))?;
            usb.push(Box::new(cd));
        }
        for spec in &args.usb_disk {
            let (file, ro) = match spec.strip_suffix(",ro") {
                Some(f) => (f, true),
                None => (spec.as_str(), args.read_only),
            };
            let disk =
                innkeep_core::usb::storage::MassStorage::open(std::path::Path::new(file), ro)
                    .map_err(|e| format!("cannot open USB disk {file}: {e}"))?;
            usb.push(Box::new(disk));
        }
        #[cfg(not(target_os = "linux"))]
        if let Some(spec) = args.usb_host.first() {
            return Err(format!(
                "--usb-host {spec}: passing host USB devices through works on Linux hosts only so far"
            ));
        }
        #[cfg(target_os = "linux")]
        for spec in &args.usb_host {
            let dev = crate::usbhost::HostDevice::open(&crate::usbhost::find(spec)?)?;
            usb.push(Box::new(dev));
        }
        let memory = Arc::clone(machine.memory());
        let mut ports = Vec::new();
        let mut err = None;
        machine.add_pci(|irq, bar, spi| {
            let mut xhci = innkeep_core::usb::xhci::Xhci::new(memory, irq, bar, Some(spi));
            for dev in usb {
                let name = dev.name();
                match xhci.attach(dev) {
                    Some(port) => ports.push((port, name)),
                    None => err = Some(format!("no free USB port for the {name}")),
                }
            }
            Box::new(xhci)
        })?;
        if let Some(e) = err {
            return Err(e);
        }
        for (port, name) in ports {
            eprintln!("[innkeep] USB port {port}: {name}");
        }
    }
    if let Some(d) = &display {
        if let Some(addr) = &args.vnc {
            crate::vnc::start(addr, d.clone(), input.clone())?;
        }
        if let Some(path) = &args.screenshot {
            crate::start_screenshots(path.clone(), d.clone());
            // Keep the screen as it was when the guest reset (a crash
            // screen, say): NAME-reset1.ppm, NAME-reset2.ppm, ...
            let (path, d) = (path.clone(), d.clone());
            let count = std::sync::atomic::AtomicU32::new(0);
            machine.on_reset(Box::new(move || {
                let n = count.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                let stem = path.file_stem().unwrap_or_default().to_string_lossy();
                let shot = path.with_file_name(format!("{stem}-reset{n}.ppm"));
                crate::save_screenshot(&shot, &d);
                if shot.exists() {
                    eprintln!("[innkeep] screen at reset {n} saved to {}", shot.display());
                }
            }));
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
    if !kvm {
        eprintln!("[innkeep] ARM64 guest on the software CPU (emulated, slower than a hypervisor)");
    }

    // The control channel (innkeep stop, the manager): the power button,
    // power off, the screen size.
    if let Some(path) = &args.control {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let button = machine.power_button.clone();
        let host_request = machine.host_request();
        crate::control::start(
            path,
            crate::control::Controls {
                button: Some(Box::new(move || button.press())),
                done: done_tx,
                agent: guest_agent,
                display: display.clone(),
            },
        )?;
        let (shot_display, shot_path) = (display.clone(), args.screenshot.clone());
        std::thread::Builder::new()
            .name("control-exit".into())
            .spawn(move || {
                while let Ok(outcome) = done_rx.recv() {
                    match outcome {
                        Ok(innkeep_core::RunOutcome::Reset) => {
                            eprintln!("[innkeep] reset from the host");
                            host_request.request(Exit::Reset);
                        }
                        _ => {
                            eprintln!("[innkeep] powered off from the host");
                            if let (Some(d), Some(p)) = (&shot_display, &shot_path) {
                                crate::save_screenshot(p, d);
                            }
                            crate::control::cleanup();
                            std::process::exit(0);
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;
    }

    let screenshot = args.screenshot.clone();
    let finish_display = display.clone();
    let finish = move |result: Result<Exit, String>| -> ExitCode {
        if let (Some(d), Some(path)) = (&finish_display, &screenshot) {
            crate::save_screenshot(path, d);
        }
        // The control file and the saved VM's run marker.
        crate::control::cleanup();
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
                crate::control::cleanup();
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
