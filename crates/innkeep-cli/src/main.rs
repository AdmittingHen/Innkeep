// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep`: run and inspect virtual machines from the command line.

mod agent;
mod arm64;
mod audio;
mod console;
mod control;
mod devices;
mod diskcmd;
mod snapshot;
#[cfg(unix)]
mod tpm;
#[cfg(target_os = "linux")]
mod usbhost;
mod vm;
mod vnc;
#[cfg(feature = "window")]
mod window;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{mpsc, Arc};

use clap::{Args, Parser, Subcommand, ValueEnum};
use devices::{DeviceSetup, Transport};
use innkeep_core::devices::{
    AcpiPm, AcpiTimer, Cmos, ExitDevice, I8042Keyboard, Serial16550, ACPI_TIMER_PORT,
    ACPI_TIMER_PORT_LEN, CMOS_PORT, CMOS_PORT_LEN, COM1_IRQ, COM1_PORT, EXIT_PORT, I8042,
    I8042_DATA_PORT, I8042_PORT_LEN, KEYBOARD_IRQ,
};
use innkeep_core::input::Input;
use innkeep_core::pci::PciBus;
use innkeep_core::storage::{AtaDisk, CdRom, Drive};
use innkeep_core::{
    virtio, Accelerator, CpuEntry, GuestMemory, PioBus, RealModeEntry, RunOutcome, Shared, Vcpu,
    VmConfig, Vmm,
};
use innkeep_emu::EmuAccelerator;
use innkeep_kvm::KvmAccelerator;
use innkeep_whp::WhpAccelerator;

/// The built-in test guest (see guests/hello.asm).
const DEMO_GUEST: &[u8] = include_bytes!("../../../guests/hello.bin");

/// Kernel command line used when `--cmdline` is not given: serial console,
/// and reboot (which stops the VM) on panic instead of hanging. Without ACPI
/// (`--no-acpi`), Innkeep adds `acpi=off reboot=k`.
const DEFAULT_CMDLINE: &str = "console=ttyS0 panic=-1";

#[derive(Parser)]
#[command(name = "innkeep", version, about = "Innkeep virtual machine monitor")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // parsed once at startup
enum Command {
    /// List CPU backends and whether they work on this machine.
    Backends,
    /// Boot a raw 16-bit real-mode image, with its serial port on stdout.
    Run(RunArgs),
    /// Boot a Linux kernel (bzImage) directly, with its console on stdout.
    Boot(BootArgs),
    /// Make a new VM: a folder with its settings, disk, UEFI variables and
    /// TPM state, ready to `innkeep start`.
    Create(CreateArgs),
    /// Start a VM made with `innkeep create`.
    Start(StartArgs),
    /// Shut a running VM down by pressing its power button (the guest
    /// shuts down cleanly), or power it off at once with --force.
    Stop(StopArgs),
    /// Talk to a running VM's guest agent: `status`, `clipboard-get`,
    /// `clipboard-set TEXT` or `resize WIDTH HEIGHT`.
    Agent(AgentArgs),
    /// List VMs.
    List {
        /// Print JSON (for scripts and the manager app).
        #[arg(long)]
        json: bool,
    },
    /// Change a VM's settings (most need the VM shut down).
    Modify(ModifyArgs),
    /// Delete a VM and all its files.
    Delete(DeleteArgs),
    /// Make, inspect and convert disk images (qcow2 and raw).
    #[command(subcommand)]
    Disk(diskcmd::DiskCommand),
    /// Take, list, revert to and delete a VM's snapshots (VM shut down).
    Snapshot {
        /// The VM's name.
        vm: String,
        #[command(subcommand)]
        command: snapshot::SnapshotCommand,
    },
}

#[derive(Args)]
struct AgentArgs {
    /// The VM (or use --control for a VM started with `innkeep boot`).
    #[arg(required_unless_present = "control")]
    name: Option<String>,
    /// The control file of a VM started with `innkeep boot --control FILE`.
    #[arg(long, value_name = "FILE")]
    control: Option<PathBuf>,
    /// status, clipboard-get, clipboard-set TEXT, or resize WIDTH HEIGHT.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    action: Vec<String>,
}

#[derive(Args)]
struct ModifyArgs {
    name: String,
    #[arg(long)]
    memory_mib: Option<u64>,
    #[arg(long)]
    cpus: Option<u32>,
    /// Put an ISO in the CD/DVD drive.
    #[arg(long, value_name = "ISO", conflicts_with = "eject")]
    cdrom: Option<PathBuf>,
    /// Empty the CD/DVD drive.
    #[arg(long)]
    eject: bool,
    /// `user`, `user,hostfwd=tcp:HOSTPORT-:GUESTPORT`, `tap:NAME` or `none`.
    #[arg(long)]
    net: Option<String>,
    /// `window`, `vnc:ADDR` or `none`.
    #[arg(long)]
    display: Option<String>,
    /// TPM 2.0: `on` or `off`.
    #[arg(long, value_name = "on|off")]
    tpm: Option<String>,
    /// Share a host folder: `TAG=FOLDER` or `TAG=FOLDER,ro` (repeatable;
    /// replaces a share with the same tag).
    #[arg(long, value_name = "TAG=FOLDER[,ro]")]
    share: Vec<String>,
    /// Stop sharing the folder with this tag (repeatable).
    #[arg(long, value_name = "TAG")]
    unshare: Vec<String>,
    /// Sound: `host`, `none`, or `file:PATH` (a WAV file).
    #[arg(long, value_name = "host|none|file:PATH")]
    audio: Option<String>,
    /// The guest agent channel: `on` or `off`.
    #[arg(long, value_name = "on|off")]
    agent: Option<String>,
    /// ARM64 VMs: the agent's channel, `virtio` (virtio-console) or `usb`
    /// (a USB serial port, which Windows on Arm drives itself).
    #[arg(long, value_name = "virtio|usb")]
    agent_device: Option<String>,
    /// The USB controller and tablet: `on` or `off`.
    #[arg(long, value_name = "on|off")]
    usb: Option<String>,
    /// Plug a disk image in as a USB stick (repeatable).
    #[arg(long, value_name = "FILE")]
    usb_disk: Vec<String>,
    /// Unplug a USB stick (repeatable).
    #[arg(long, value_name = "FILE")]
    remove_usb_disk: Vec<String>,
    /// The graphics adapter: `bochs`, `virtio-gpu`, or `virtio-gpu-gl`
    /// (with 3D acceleration; Linux hosts with virglrenderer); ARM64 VMs
    /// take `ramfb` (what Windows draws on) instead of `bochs`.
    #[arg(long, value_name = "bochs|ramfb|virtio-gpu|virtio-gpu-gl")]
    graphics: Option<String>,
    /// ARM64 VMs: the screen size the firmware (and Windows' basic display
    /// driver) uses, e.g. 1920x1080; `default` for the firmware's own.
    #[arg(long, value_name = "WxH")]
    resolution: Option<String>,
    /// Clipboard sharing: both, host-to-guest, guest-to-host or off.
    #[arg(long, value_name = "MODE")]
    clipboard: Option<String>,
}

#[derive(Args)]
struct StopArgs {
    name: String,
    /// Power off at once, like pulling the plug (unsaved guest data is lost).
    #[arg(long)]
    force: bool,
    /// Seconds to wait for the guest to shut down (0: don't wait).
    #[arg(long, default_value_t = 120)]
    wait: u64,
}

#[derive(Args)]
struct CreateArgs {
    /// Name of the VM (letters, digits, `-`, `_`, `.`).
    name: String,
    /// What you'll install: `windows` (SATA disk, TPM, Secure Boot,
    /// 4 GiB, 4 CPUs), `linux` (virtio disk, Secure Boot, 2 GiB, 2 CPUs)
    /// or `other`; or, on an emulated ARM64 PC, `windows-arm` (Windows 11
    /// on Arm: NVMe disk, USB CD and network, TPM, Secure Boot, 4 GiB,
    /// 4 CPUs) or `linux-arm` (virtio disk, 2 GiB, 2 CPUs).
    #[arg(long, default_value = "linux")]
    os: String,
    /// Installer ISO to put in the CD/DVD drive.
    #[arg(long, value_name = "ISO")]
    iso: Option<PathBuf>,
    /// Disk size, e.g. 64G. The file grows as it's used. With --import,
    /// the imported disk is enlarged to this size if it's smaller.
    #[arg(long)]
    disk_size: Option<String>,
    /// Start from a copy of this disk image (raw or qcow2, e.g. a cloud
    /// image) instead of an empty disk.
    #[arg(long, value_name = "IMAGE", conflicts_with = "iso")]
    import: Option<PathBuf>,
    /// Memory in MiB (default depends on --os).
    #[arg(long)]
    memory_mib: Option<u64>,
    /// Virtual CPUs (default depends on --os).
    #[arg(long)]
    cpus: Option<u32>,
    /// Network: `user`, `user,hostfwd=tcp:HOSTPORT-:GUESTPORT`, `tap:NAME`
    /// or `none`.
    #[arg(long)]
    net: Option<String>,
    /// Start with Secure Boot off (no keys enrolled).
    #[arg(long)]
    no_secure_boot: bool,
}

#[derive(Args)]
struct StartArgs {
    /// The VM's name (or the path of its folder).
    name: String,
    /// Put this ISO in the CD/DVD drive for this run.
    #[arg(long, value_name = "ISO")]
    cdrom: Option<String>,
    /// Empty the CD/DVD drive for this run.
    #[arg(long)]
    no_cdrom: bool,
    /// No window: serial console only.
    #[arg(long)]
    headless: bool,
    /// Show the screen over VNC at this address instead of a window.
    #[arg(long, value_name = "ADDR")]
    vnc: Option<String>,
    /// Extra `innkeep boot` options, after `--`.
    #[arg(last = true)]
    extra: Vec<String>,
}

#[derive(Args)]
struct DeleteArgs {
    name: String,
    /// Really delete (the disk and everything in the VM's folder).
    #[arg(long)]
    yes: bool,
}

/// Parses `innkeep boot` options from a list (for `innkeep start`).
#[derive(Parser)]
#[command(name = "innkeep boot")]
struct BootOnly {
    #[command(flatten)]
    args: BootArgs,
}

fn cmd_create(a: CreateArgs) -> Result<ExitCode, String> {
    vm::check_name(&a.name)?;
    let dir = vm::vms_dir().join(&a.name);
    if dir.exists() {
        return Err(format!(
            "a VM called `{}` already exists ({})",
            a.name,
            dir.display()
        ));
    }
    let mut cfg = vm::VmConfig::preset(&a.os)?;
    if let Some(m) = a.memory_mib {
        cfg.memory_mib = m;
    }
    if let Some(c) = a.cpus {
        cfg.cpus = c;
    }
    if let Some(n) = a.net {
        cfg.network = n;
    }
    if a.no_secure_boot {
        cfg.secure_boot = false;
    }
    if let Some(iso) = &a.iso {
        let iso = iso
            .canonicalize()
            .map_err(|e| format!("{}: {e}", iso.display()))?;
        cfg.cdrom = iso.display().to_string();
    }
    let wanted = a.disk_size.as_deref().map(vm::parse_size).transpose()?;
    let mut size = wanted.unwrap_or(32 << 30);
    std::fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let made = (|| {
        let disk_path = dir.join(&cfg.disks[0].path);
        match &a.import {
            None => vm::create_disk(&disk_path, size)?,
            Some(image) => {
                let src = innkeep_core::disk::open(image, true)
                    .map_err(|e| format!("{}: {e}", image.display()))?;
                eprintln!("Copying {}...", image.display());
                innkeep_core::disk::convert(
                    src.as_ref(),
                    &disk_path,
                    innkeep_core::disk::Format::Qcow2,
                    &mut |_, _| {},
                )
                .map_err(|e| format!("copying {}: {e}", image.display()))?;
                size = src.size();
                if let Some(w) = wanted.filter(|&w| w > size) {
                    innkeep_core::disk::grow(&disk_path, w).map_err(|e| e.to_string())?;
                    size = w;
                }
            }
        }
        cfg.save(&dir)
    })();
    if let Err(e) = made {
        let _ = std::fs::remove_dir_all(&dir);
        return Err(e);
    }
    println!("Created VM `{}` in {}", a.name, dir.display());
    println!(
        "  {}{} MiB, {} CPUs, {} {} disk{}{}{}",
        if cfg.arch == "arm64" {
            "ARM64 (emulated), "
        } else {
            ""
        },
        cfg.memory_mib,
        cfg.cpus,
        if size >= 1 << 30 {
            format!("{} GiB", size >> 30)
        } else {
            format!("{} MiB", size >> 20)
        },
        cfg.disks[0].bus,
        if cfg.tpm { ", TPM 2.0" } else { "" },
        if cfg.secure_boot { ", Secure Boot" } else { "" },
        if cfg.cdrom.is_empty() {
            String::new()
        } else {
            format!(", CD: {}", cfg.cdrom)
        }
    );
    println!("Start it with: innkeep start {}", a.name);
    Ok(ExitCode::SUCCESS)
}

fn cmd_start(a: StartArgs) -> Result<ExitCode, String> {
    let dir = vm::vm_dir(&a.name);
    if !dir.join(vm::CONFIG_FILE).is_file() {
        return Err(format!("no VM called `{}` (see `innkeep list`)", a.name));
    }
    let cfg = vm::VmConfig::load(&dir)?;
    let overrides = vm::StartOverrides {
        cdrom: a.cdrom,
        no_cdrom: a.no_cdrom,
        headless: a.headless,
        vnc: a.vnc,
    };
    let mut argv = vec!["innkeep boot".to_string()];
    argv.extend(cfg.boot_args(&dir, &overrides)?);
    argv.extend(a.extra);
    let boot = BootOnly::try_parse_from(&argv).map_err(|e| e.to_string())?;
    let _running = vm::RunMark::new(&dir)?;
    cmd_boot(boot.args)
}

fn cmd_agent(mut a: AgentArgs) -> Result<ExitCode, String> {
    // With --control there's no VM name: the first word is the action.
    if a.control.is_some() {
        if let Some(n) = a.name.take() {
            a.action.insert(0, n);
        }
    }
    if a.action.is_empty() {
        return Err(
            "actions: status, clipboard-get, clipboard-set TEXT, resize WIDTH HEIGHT".into(),
        );
    }
    let control = match (&a.control, &a.name) {
        (Some(c), _) => c.clone(),
        (None, Some(name)) => {
            vm::check_name(name)?;
            let dir = vm::vm_dir(name);
            if vm::running_pid(&dir).is_none() {
                return Err(format!("VM `{name}` isn't running"));
            }
            dir.join(vm::CONTROL_FILE)
        }
        (None, None) => unreachable!("clap requires one"),
    };
    let cmd = match a
        .action
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["status"] => "agent".to_string(),
        ["clipboard-get"] => "clipboard-get".into(),
        ["clipboard-set", text @ ..] => {
            format!("clipboard-set {}", control::escape(&text.join(" ")))
        }
        // The screen size: virtio-gpu if the VM has it, else the agent.
        ["resize", w, h] => format!("display-size {w} {h}"),
        _ => {
            return Err(
                "actions: status, clipboard-get, clipboard-set TEXT, resize WIDTH HEIGHT".into(),
            )
        }
    };
    let reply = control::send(&control, &cmd)?;
    if a.action[0] == "clipboard-get" {
        println!("{}", control::unescape(&reply));
    } else if !reply.is_empty() {
        println!("{reply}");
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_stop(a: StopArgs) -> Result<ExitCode, String> {
    vm::check_name(&a.name)?;
    let dir = vm::vm_dir(&a.name);
    if !dir.join(vm::CONFIG_FILE).is_file() {
        return Err(format!("no VM called `{}` (see `innkeep list`)", a.name));
    }
    if vm::running_pid(&dir).is_none() {
        return Err(format!("VM `{}` isn't running", a.name));
    }
    let control = dir.join(vm::CONTROL_FILE);
    control::send(&control, if a.force { "poweroff" } else { "powerbutton" })?;
    if a.wait == 0 {
        println!("Asked VM `{}` to shut down.", a.name);
        return Ok(ExitCode::SUCCESS);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(a.wait);
    while std::time::Instant::now() < deadline {
        if vm::running_pid(&dir).is_none() {
            println!("VM `{}` is off.", a.name);
            return Ok(ExitCode::SUCCESS);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err(format!(
        "VM `{}` is still running after {} s (the guest may be ignoring the power button); `innkeep stop {} --force` powers it off",
        a.name, a.wait, a.name
    ))
}

fn on_off(s: &str) -> Result<bool, String> {
    match s {
        "on" | "yes" | "true" => Ok(true),
        "off" | "no" | "false" => Ok(false),
        _ => Err(format!("`{s}`: use on or off")),
    }
}

fn cmd_modify(a: ModifyArgs) -> Result<ExitCode, String> {
    vm::check_name(&a.name)?;
    let dir = vm::vm_dir(&a.name);
    if !dir.join(vm::CONFIG_FILE).is_file() {
        return Err(format!("no VM called `{}` (see `innkeep list`)", a.name));
    }
    if vm::running_pid(&dir).is_some() {
        return Err(format!(
            "VM `{}` is running; shut it down to change its settings",
            a.name
        ));
    }
    let mut cfg = vm::VmConfig::load(&dir)?;
    if let Some(m) = a.memory_mib {
        if !(16..=MAX_MEMORY_MIB as u64).contains(&m) {
            return Err(format!("memory must be 16-{MAX_MEMORY_MIB} MiB"));
        }
        cfg.memory_mib = m;
    }
    if let Some(c) = a.cpus {
        if !(1..=64).contains(&c) {
            return Err("CPUs must be 1-64".into());
        }
        cfg.cpus = c;
    }
    if let Some(iso) = &a.cdrom {
        let iso = iso
            .canonicalize()
            .map_err(|e| format!("{}: {e}", iso.display()))?;
        cfg.cdrom = iso.display().to_string();
    }
    if a.eject {
        cfg.cdrom.clear();
    }
    if let Some(n) = a.net {
        if !(n == "none" || n == "user" || n.starts_with("user,") || n.starts_with("tap:")) {
            return Err(format!(
                "network `{n}`: use user, user,hostfwd=..., tap:NAME or none"
            ));
        }
        if let Some(opts) = n.strip_prefix("user,") {
            innkeep_core::usernet::UserNetConfig::parse(opts)
                .map_err(|e| format!("network `{n}`: {e}"))?;
        }
        cfg.network = n;
    }
    if let Some(d) = a.display {
        if !(d == "window" || d == "none" || d.starts_with("vnc:")) {
            return Err(format!("display `{d}`: use window, vnc:ADDR or none"));
        }
        cfg.display = d;
    }
    if let Some(t) = &a.tpm {
        cfg.tpm = on_off(t)?;
    }
    if let Some(v) = &a.agent {
        cfg.agent = on_off(v)?;
    }
    if let Some(d) = a.agent_device {
        if !matches!(d.as_str(), "virtio" | "usb") {
            return Err(format!("agent device `{d}`: use virtio or usb"));
        }
        if d == "usb" && cfg.arch != "arm64" {
            return Err("--agent-device usb is for ARM64 VMs".into());
        }
        cfg.agent_device = d;
    }
    if let Some(g) = a.graphics {
        let ok = if cfg.arch == "arm64" {
            matches!(g.as_str(), "ramfb" | "virtio-gpu" | "virtio-gpu-gl")
        } else {
            matches!(g.as_str(), "bochs" | "virtio-gpu" | "virtio-gpu-gl")
        };
        if !ok {
            return Err(if cfg.arch == "arm64" {
                format!("graphics `{g}`: use ramfb (Windows), virtio-gpu or virtio-gpu-gl")
            } else {
                format!("graphics `{g}`: use bochs, virtio-gpu or virtio-gpu-gl")
            });
        }
        cfg.graphics = g;
    }
    if let Some(r) = a.resolution {
        if cfg.arch != "arm64" {
            return Err("--resolution is for ARM64 VMs (x86 guests set their own)".into());
        }
        cfg.resolution = if r == "default" {
            String::new()
        } else {
            let (w, h) = parse_resolution(&r)?;
            format!("{w}x{h}")
        };
    }
    if let Some(c) = a.clipboard {
        agent::ClipboardMode::parse(&c)?;
        cfg.clipboard = c;
    }
    if let Some(v) = &a.usb {
        cfg.usb = on_off(v)?;
    }
    for d in &a.remove_usb_disk {
        let before = cfg.usb_disks.len();
        cfg.usb_disks
            .retain(|x| x != d && !Path::new(x).ends_with(d));
        if cfg.usb_disks.len() == before {
            return Err(format!("no USB disk `{d}`"));
        }
    }
    for d in &a.usb_disk {
        let p = PathBuf::from(d)
            .canonicalize()
            .map_err(|e| format!("{d}: {e}"))?
            .display()
            .to_string();
        if !cfg.usb_disks.contains(&p) {
            cfg.usb_disks.push(p);
        }
    }
    if let Some(au) = a.audio {
        if !(au == "host" || au == "none" || au.starts_with("file:")) {
            return Err(format!("audio `{au}`: use host, none or file:PATH"));
        }
        cfg.audio = au;
    }
    for tag in &a.unshare {
        let before = cfg.shares.len();
        cfg.shares.retain(|s| &s.tag != tag);
        if cfg.shares.len() == before {
            return Err(format!("no shared folder tagged `{tag}`"));
        }
    }
    for spec in &a.share {
        let (tag, folder, read_only) = parse_share(spec)?;
        let folder = folder
            .canonicalize()
            .map_err(|e| format!("{}: {e}", folder.display()))?;
        if !folder.is_dir() {
            return Err(format!("{} isn't a folder", folder.display()));
        }
        cfg.shares.retain(|s| s.tag != tag);
        cfg.shares.push(vm::Share {
            tag,
            path: folder.display().to_string(),
            read_only,
        });
    }
    cfg.save(&dir)?;
    println!("Updated VM `{}`.", a.name);
    Ok(ExitCode::SUCCESS)
}

fn cmd_list(json: bool) -> Result<ExitCode, String> {
    if json {
        let dir = vm::vms_dir();
        let mut vms = Vec::new();
        let mut names: Vec<_> = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().join(vm::CONFIG_FILE).is_file())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        for n in names {
            let d = dir.join(&n);
            let mut v = match vm::VmConfig::load(&d) {
                Ok(c) => serde_json::to_value(c).map_err(|e| e.to_string())?,
                Err(e) => serde_json::json!({ "error": e }),
            };
            v["name"] = n.into();
            v["dir"] = d.display().to_string().into();
            v["running"] = vm::running_pid(&d).is_some().into();
            vms.push(v);
        }
        println!("{}", serde_json::Value::Array(vms));
        return Ok(ExitCode::SUCCESS);
    }
    let dir = vm::vms_dir();
    let mut names: Vec<_> = std::fs::read_dir(&dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().join(vm::CONFIG_FILE).is_file())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    if names.is_empty() {
        println!(
            "No VMs yet (in {}). Make one with `innkeep create NAME`.",
            dir.display()
        );
    }
    for n in names {
        match vm::VmConfig::load(&dir.join(&n)) {
            Ok(c) => println!(
                "{n:20} {:8} {:11} {:>6} MiB {:>3} CPUs{}",
                if vm::running_pid(&dir.join(&n)).is_some() {
                    "running"
                } else {
                    "off"
                },
                c.os,
                c.memory_mib,
                c.cpus,
                if c.cdrom.is_empty() {
                    ""
                } else {
                    "  (ISO inserted)"
                }
            ),
            Err(e) => println!("{n:20} (unreadable settings: {e})"),
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_delete(a: DeleteArgs) -> Result<ExitCode, String> {
    vm::check_name(&a.name)?;
    let dir = vm::vms_dir().join(&a.name);
    if !dir.join(vm::CONFIG_FILE).is_file() {
        return Err(format!("no VM called `{}`", a.name));
    }
    if !a.yes {
        return Err(format!(
            "this deletes {} and everything in it, including the disk; run again with --yes to confirm",
            dir.display()
        ));
    }
    std::fs::remove_dir_all(&dir).map_err(|e| format!("cannot delete {}: {e}", dir.display()))?;
    println!("Deleted VM `{}`", a.name);
    Ok(ExitCode::SUCCESS)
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
    #[arg(
        long,
        required_unless_present = "firmware",
        conflicts_with = "firmware"
    )]
    kernel: Option<PathBuf>,

    /// UEFI firmware to boot instead of a kernel: OVMF built for VMMs
    /// (`CLOUDHV.fd`, a PVH ELF image), or for `--arch arm64` edk2's
    /// ArmVirtQemu (`AAVMF_CODE.fd`, `QEMU_EFI.fd`). The firmware then boots from the
    /// disks like a PC would.
    #[arg(long)]
    firmware: Option<PathBuf>,

    /// Initramfs (cpio archive, optionally compressed).
    #[arg(long)]
    initrd: Option<PathBuf>,

    /// The guest's CPU architecture: `x86_64` (on a hypervisor) or `arm64`
    /// (on Innkeep's software CPU, on any host; boots a Linux `Image`).
    #[arg(long, default_value = "x86_64", value_name = "x86_64|arm64")]
    arch: String,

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

    /// Raw disk image to attach as a SATA disk, which every OS (including
    /// the Windows installer) supports without extra drivers. Repeat for
    /// more disks (up to 6 SATA drives in all, with --cdrom).
    #[arg(long, value_name = "FILE")]
    sata_disk: Vec<PathBuf>,

    /// Disk image (raw or qcow2) to attach as an NVMe disk, which
    /// firmware and every OS drive with built-in drivers, Windows on ARM
    /// included. Repeat for more disks (one controller each).
    #[arg(long, value_name = "FILE")]
    nvme_disk: Vec<PathBuf>,

    /// ISO image to insert in a SATA CD/DVD drive (e.g. an OS installer).
    /// Boots with --firmware.
    #[arg(long, value_name = "ISO")]
    cdrom: Option<PathBuf>,

    /// Give the VM a TPM 2.0, keeping its state (keys, sealed data) in this
    /// directory. Needs swtpm installed. Required by Windows 11.
    #[arg(long, value_name = "DIR")]
    tpm: Option<PathBuf>,

    /// Keep the firmware's UEFI variables (boot entries, settings, Secure
    /// Boot keys) in this JSON file, created if missing (for ARM64 guests,
    /// a flash image like AAVMF_VARS.fd). Without it they
    /// last until the VM stops (reboots keep them). Works with the
    /// firmware from tools/firmware/build-ovmf.sh.
    #[arg(long, value_name = "FILE")]
    efi_vars: Option<PathBuf>,

    /// When the --efi-vars file doesn't exist yet, start it as a copy of
    /// this template (e.g. VARS-secureboot.json from
    /// tools/firmware/build-ovmf.sh, for Secure Boot with Microsoft's keys).
    #[arg(long, value_name = "FILE")]
    efi_vars_template: Option<PathBuf>,

    /// ARM64 firmware boots: the screen resolution the firmware starts in,
    /// which Windows keeps with its basic display driver (e.g. 1920x1080).
    /// Saved in the --efi-vars file.
    #[arg(long, value_name = "WxH")]
    resolution: Option<String>,

    /// Write the firmware's debug log (I/O port 0x402) to this file.
    #[arg(long, value_name = "FILE")]
    firmware_log: Option<PathBuf>,

    /// Stop when the guest reboots, instead of restarting it.
    #[arg(long)]
    no_reboot: bool,

    /// Write the address of the VM's control channel to this file, for
    /// `innkeep stop` and the manager (power button, power off, reset).
    #[arg(long, value_name = "FILE")]
    control: Option<PathBuf>,

    /// Share a host folder with the guest: `TAG=FOLDER`, or
    /// `TAG=FOLDER,ro` for read-only (repeatable). In a Linux guest:
    /// `mount -t virtiofs TAG /mnt`.
    #[arg(long, value_name = "TAG=FOLDER[,ro]")]
    share: Vec<String>,

    /// Add a sound card (Intel HD Audio) and play its sound: `host` (the
    /// computer's speakers), `file:FILE.wav`, or `none` (muted).
    #[arg(long, value_name = "host|none|file:PATH")]
    audio: Option<String>,

    /// Add the guest agent channel (a virtio-console port named
    /// org.innkeep.agent) for innkeep-agent in the guest: shared clipboard
    /// and screen resizing.
    #[arg(long)]
    agent: bool,

    /// Where the agent's channel is: `virtio` (virtio-console), or `usb`
    /// (a CDC-ACM USB serial port, which Windows drives without virtio-win;
    /// ARM64 guests).
    #[arg(long, default_value = "virtio", value_name = "virtio|usb")]
    agent_device: String,

    /// Add a USB 3 controller (xHCI) with a USB tablet, so the pointer
    /// follows the window exactly in any guest, Windows included.
    #[arg(long)]
    usb: bool,

    /// Plug a disk image in as a USB stick (repeatable; implies --usb).
    /// Add `,ro` for read-only.
    #[arg(long, value_name = "FILE[,ro]")]
    usb_disk: Vec<String>,

    /// ARM64 guests: the interrupt controller, GICv2 (`2`) or GICv3 (`3`,
    /// what most ARM64 hardware has, Windows on Arm's usual one).
    #[arg(long, default_value_t = 2, value_name = "2|3")]
    gic: u8,

    /// Put an ISO in a USB CD/DVD drive (implies --usb). Firmware and
    /// every OS can boot and install from it, Windows on ARM included.
    #[arg(long, value_name = "ISO")]
    usb_cdrom: Option<PathBuf>,

    /// Pass a USB device on this computer through to the guest
    /// (repeatable; implies --usb; Linux hosts): `VENDOR:PRODUCT` as lsusb
    /// shows it, or its bus-port name such as `1-2`. The host stops using
    /// it while the VM runs.
    #[arg(long, value_name = "VID:PID|BUS-PORT")]
    usb_host: Vec<String>,

    /// Which way the clipboard may flow with the guest agent: both,
    /// host-to-guest, guest-to-host or off.
    #[arg(long, default_value = "both", value_name = "MODE")]
    clipboard: String,

    /// Keep the real-time clock in this computer's local time rather than
    /// UTC, as Windows expects of a PC (the Windows presets turn it on).
    #[arg(long)]
    rtc_local: bool,

    /// Where the interrupt controller runs: `kernel` (all of it in KVM) or
    /// `split` (local APICs in KVM, the I/O APIC in Innkeep, as on the
    /// Windows Hypervisor Platform; no PIC or PIT).
    #[arg(long, default_value = "kernel", value_name = "kernel|split")]
    irqchip: String,

    /// Attach the disks read-only.
    #[arg(long)]
    read_only: bool,

    /// Don't provide ACPI tables (CPUs and interrupts are then described
    /// only by the older MP table).
    #[arg(long)]
    no_acpi: bool,

    /// Give the VM a graphics adapter (a Bochs display with 16 MiB of video
    /// memory). See it with --vnc or --screenshot.
    #[arg(long)]
    display: bool,

    /// The graphics adapter: `bochs` (works with every guest and the
    /// firmware's own driver), `virtio-gpu` (the guest's screen follows
    /// the window's size; Linux has the driver, Windows needs virtio-win)
    /// `virtio-gpu-gl` (virtio-gpu with 3D through virglrenderer, for
    /// Linux guests' OpenGL; Linux hosts), or, for ARM64 guests booting
    /// firmware, `ramfb` (a plain framebuffer, which Windows on ARM can
    /// draw on).
    #[arg(
        long,
        default_value = "bochs",
        value_name = "bochs|virtio-gpu|virtio-gpu-gl|ramfb"
    )]
    display_device: String,
    /// The network card for --net: `virtio` (virtio-net), or `usb` (a
    /// CDC-NCM USB adapter, which Windows, Linux and macOS guests drive
    /// without extra drivers; ARM64 guests only for now).
    #[arg(long, default_value = "virtio", value_name = "virtio|usb")]
    net_device: String,

    /// Serve the display over VNC on this address, e.g. 127.0.0.1:5900.
    /// Implies --display.
    #[arg(long, value_name = "ADDR")]
    vnc: Option<String>,

    /// Show the display in a native window, with keyboard and mouse going to
    /// the guest. Closing the window stops the VM. Implies --display.
    #[arg(long)]
    window: bool,

    /// Save the display to this file (PPM image) every two seconds and when
    /// the VM stops. Implies --display.
    #[arg(long, value_name = "FILE")]
    screenshot: Option<PathBuf>,

    /// How virtio devices connect: `pci` or `mmio`. Default: `pci`, except
    /// for ARM64 guests booting a kernel directly (`mmio`).
    #[arg(long, value_enum)]
    virtio: Option<Transport>,

    /// Network device. `user`: NAT inside Innkeep, no setup needed (the
    /// guest gets 10.0.2.15 by DHCP); add `,hostfwd=tcp:HOSTPORT-:GUESTPORT`
    /// to forward a host port into the guest. `tap:NAME`: a host TAP
    /// interface (Linux; `sudo ip tuntap add NAME mode tap user $USER`).
    #[arg(long)]
    net: Option<String>,

    #[command(flatten)]
    common: CommonArgs,
}

#[derive(Clone, Copy, ValueEnum)]
enum BackendChoice {
    /// KVM or the Windows Hypervisor Platform if available, otherwise the
    /// emulator.
    Auto,
    /// Hardware virtualization through Linux KVM.
    Kvm,
    /// Hardware virtualization through the Windows Hypervisor Platform.
    Whp,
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
    vec![
        Box::new(KvmAccelerator),
        Box::new(WhpAccelerator),
        Box::new(EmuAccelerator),
    ]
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
        BackendChoice::Whp => {
            WhpAccelerator
                .probe()
                .map_err(|why| format!("whp backend unavailable: {why}"))?;
            Ok(Box::new(WhpAccelerator))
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
    match innkeep_arm64::kvm_available() {
        Ok(()) => println!("ARM64 guests: kvm available"),
        Err(why) => println!("ARM64 guests: software CPU (kvm unavailable: {why})"),
    }
    ExitCode::SUCCESS
}

/// Parses a screen size, `WIDTH`x`HEIGHT`.
fn parse_resolution(s: &str) -> Result<(u32, u32), String> {
    let bad = || format!("resolution `{s}`: use WIDTHxHEIGHT, e.g. 1920x1080");
    let (w, h) = s.split_once(['x', 'X']).ok_or_else(bad)?;
    let (w, h): (u32, u32) = (
        w.trim().parse().map_err(|_| bad())?,
        h.trim().parse().map_err(|_| bad())?,
    );
    if !(320..=8192).contains(&w) || !(200..=8192).contains(&h) {
        return Err(bad());
    }
    Ok((w, h))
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
            eprintln!("[innkeep] guest rebooted; stopping (--no-reboot)");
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

/// Largest guest RAM (RAM past 3 GiB goes above 4 GiB).
const MAX_MEMORY_MIB: usize = 1 << 20;

fn cmd_boot(args: BootArgs) -> Result<ExitCode, String> {
    match args.arch.as_str() {
        "x86_64" | "x86-64" | "amd64" => {}
        "arm64" | "aarch64" => return arm64::boot(&args),
        other => return Err(format!("--arch {other}: use x86_64 or arm64")),
    }
    let kernel = args.kernel.as_ref().map(read_file).transpose()?;
    let firmware = args.firmware.as_ref().map(read_file).transpose()?;
    let initrd = args.initrd.as_ref().map(read_file).transpose()?;
    if firmware.is_some()
        && (args.no_acpi || args.virtio.unwrap_or(Transport::Pci) != Transport::Pci)
    {
        return Err(
            "--firmware needs ACPI and PCI devices (drop --no-acpi and --virtio mmio)".into(),
        );
    }
    if args.memory_mib > MAX_MEMORY_MIB {
        return Err(format!(
            "at most {MAX_MEMORY_MIB} MiB of guest RAM is supported"
        ));
    }
    if args.cpus == 0 || args.cpus > innkeep_boot::MAX_CPUS {
        return Err(format!("--cpus must be 1 to {}", innkeep_boot::MAX_CPUS));
    }

    let backend = pick_backend(args.common.backend)?;
    if backend.name() == "emu" {
        let why = if cfg!(windows) {
            WhpAccelerator.probe().err().unwrap_or_default()
        } else {
            KvmAccelerator.probe().err().unwrap_or_default()
        };
        return Err(format!(
            "booting an OS needs hardware virtualization (KVM on Linux, the Windows Hypervisor \
             Platform on Windows); the emulator runs only 16-bit test guests for now. {why}"
        ));
    }
    let memory = Arc::new(
        GuestMemory::new_ram(args.memory_mib.max(64) * 1024 * 1024).map_err(|e| e.to_string())?,
    );

    let split = match args.irqchip.as_str() {
        // WHP only emulates the local APICs.
        _ if backend.name() == "whp" => true,
        "kernel" => false,
        "split" => true,
        other => return Err(format!("--irqchip {other}: use kernel or split")),
    };
    let config = VmConfig {
        interrupt_controller: true,
        split_irqchip: split,
    };
    let mut vm = backend
        .create_vm(Arc::clone(&memory), &config)
        .map_err(|e| e.to_string())?;
    // With a split irqchip, Innkeep's own I/O APIC takes the device lines.
    let ioapic = if split {
        let out = vm
            .ioapic_output()
            .ok_or("the backend can't split the interrupt controller")?;
        Some((
            innkeep_core::irqchip::SharedIoapic::new(Arc::clone(&out)),
            out,
        ))
    } else {
        None
    };
    let irq_line: Arc<dyn innkeep_core::IrqLine> = match &ioapic {
        Some((io, out)) => Arc::new(innkeep_core::irqchip::IoapicIrqLine {
            ioapic: io.clone(),
            out: Arc::clone(out),
        }),
        None => vm
            .irq_line()
            .ok_or("the kvm backend did not provide an interrupt controller")?,
    };

    // Virtio devices, on PCI or MMIO.
    let mut devices = DeviceSetup::new(
        args.virtio.unwrap_or(Transport::Pci),
        Arc::clone(&memory),
        Arc::clone(&irq_line),
    );
    for path in &args.disk {
        let disk = virtio::VirtioBlock::open(path, args.read_only)
            .map_err(|e| format!("cannot open disk {}: {e}", path.display()))?;
        eprintln!(
            "[innkeep] disk: {} ({} MiB{})",
            path.display(),
            (disk.sectors() * 512) >> 20,
            if args.read_only { ", read-only" } else { "" }
        );
        devices.add_disk(disk)?;
    }
    let clipboard_mode = agent::ClipboardMode::parse(&args.clipboard)?;
    let mut usb_tablet: Option<Arc<innkeep_core::usb::hid::TabletFeed>> = None;
    if args.agent_device != "virtio" {
        return Err(
            "--agent-device usb is for ARM64 guests (x86 guests use virtio-console)".into(),
        );
    }
    let guest_agent = if args.agent {
        let (send, events) = devices.add_console_port(innkeep_agent::PORT_NAME)?;
        eprintln!(
            "[innkeep] guest agent channel: {} (clipboard: {})",
            innkeep_agent::PORT_NAME,
            args.clipboard
        );
        Some(agent::Agent::start(send, events, clipboard_mode))
    } else {
        None
    };
    if let Some(spec) = &args.audio {
        let (sink, description) = audio::open(spec)?;
        devices.add_sound(sink)?;
        eprintln!("[innkeep] sound: Intel HD Audio, {description}");
    }
    if args.usb
        || !args.usb_disk.is_empty()
        || !args.usb_host.is_empty()
        || args.usb_cdrom.is_some()
    {
        let mut usb: Vec<Box<dyn innkeep_core::usb::UsbDevice>> = Vec::new();
        let (tablet, feed) = innkeep_core::usb::hid::Tablet::new();
        usb.push(Box::new(tablet));
        usb_tablet = Some(Arc::new(feed));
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
            let disk = innkeep_core::usb::storage::MassStorage::open(Path::new(file), ro)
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
            let dev = usbhost::HostDevice::open(&usbhost::find(spec)?)?;
            usb.push(Box::new(dev));
        }
        for (port, name) in devices.add_usb(usb)? {
            eprintln!("[innkeep] USB port {port}: {name}");
        }
    }
    for spec in &args.share {
        let (tag, folder, ro) = parse_share(spec)?;
        let fs = virtio::VirtioFs::new(&tag, &folder, ro)
            .map_err(|e| format!("cannot share {}: {e}", folder.display()))?;
        eprintln!(
            "[innkeep] shared folder: {} as `{tag}`{} (Linux guest: mount -t virtiofs {tag} /mnt)",
            folder.display(),
            if ro { ", read-only" } else { "" }
        );
        devices.add_virtio(fs)?;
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
        devices.add_nvme(disk, &format!("INNKEEP-NVME{i}"))?;
    }
    if !args.sata_disk.is_empty() || args.cdrom.is_some() {
        let mut drives = Vec::new();
        for (i, path) in args.sata_disk.iter().enumerate() {
            let disk = AtaDisk::open(path, args.read_only, &format!("INNKEEP-SATA{i}"))
                .map_err(|e| format!("cannot open disk {}: {e}", path.display()))?;
            eprintln!(
                "[innkeep] SATA disk: {} ({} MiB{})",
                path.display(),
                (disk.sectors() * 512) >> 20,
                if args.read_only { ", read-only" } else { "" }
            );
            drives.push(Drive::Disk(disk));
        }
        if let Some(path) = &args.cdrom {
            let cd = CdRom::open(path)
                .map_err(|e| format!("cannot open ISO {}: {e}", path.display()))?;
            eprintln!("[innkeep] CD/DVD: {}", path.display());
            drives.push(Drive::Cdrom(cd));
        }
        devices.add_ahci(drives)?;
    }
    if let Some(spec) = &args.net {
        if args.net_device != "virtio" {
            return Err("--net-device usb is for ARM64 guests (for now)".into());
        }
        attach_net(spec, &mut devices)?;
    }
    // UEFI variables live in the variable service (firmware boots only).
    let uefi_vars = if args.firmware.is_some() {
        Some(attach_uefi_vars(&args, &mut devices)?)
    } else {
        if args.efi_vars.is_some() || args.efi_vars_template.is_some() {
            return Err("--efi-vars only applies with --firmware".into());
        }
        None
    };
    if let Some(dir) = &args.tpm {
        if args.no_acpi {
            return Err("--tpm needs ACPI (drop --no-acpi)".into());
        }
        attach_tpm(dir, &mut devices)?;
    }
    let display = if args.display || args.window || args.vnc.is_some() || args.screenshot.is_some()
    {
        let display = match args.display_device.as_str() {
            "bochs" => {
                let d = innkeep_core::display::Display::new(DISPLAY_VRAM_BYTES)
                    .map_err(|e| e.to_string())?;
                devices.add_display(d.clone(), vm.memory_mapper())?;
                d
            }
            kind @ ("virtio-gpu" | "virtio-gpu-gl") => {
                // A host-side buffer (up to 4K); the guest's pictures live
                // in its own memory.
                let d = innkeep_core::display::Display::new(GPU_BUFFER_BYTES)
                    .map_err(|e| e.to_string())?;
                devices.add_gpu(d.clone(), kind == "virtio-gpu-gl")?;
                d
            }
            other => {
                return Err(format!(
                    "--display-device {other}: use bochs, virtio-gpu or virtio-gpu-gl"
                ))
            }
        };
        Some(display)
    } else {
        None
    };
    // Host keyboard and pointer: the PS/2 keyboard (connected below) and,
    // with a screen, a tablet for absolute pointer positions.
    let input = Input::new();
    if let Some(feed) = usb_tablet.take() {
        input.connect(feed);
    }
    let mut virtio_keyboard = None;
    if display.is_some() {
        input.connect(devices.add_tablet()?);
        virtio_keyboard = Some(devices.add_virtio_keyboard()?);
    }
    let mut cmdline = args.cmdline.clone();
    cmdline.push_str(&devices.cmdline);
    if !devices.uses_pci() && !cmdline.contains("pci=") {
        cmdline.push_str(" pci=off");
    }
    if args.no_acpi && !cmdline.contains("acpi=") {
        cmdline.push_str(" acpi=off reboot=k");
    }

    innkeep_boot::write_mp_table(&memory, args.cpus, devices.uses_pci())
        .map_err(|e| e.to_string())?;
    let mut rsdp = None;
    if !args.no_acpi {
        let pci = devices.uses_pci();
        let acpi = innkeep_boot::AcpiConfig {
            cpus: args.cpus,
            pci_window: pci.then_some((
                innkeep_core::pci::PCI_MMIO_BASE as u32,
                (innkeep_core::pci::PCI_MMIO_BASE + innkeep_core::pci::PCI_MMIO_SIZE - 1) as u32,
            )),
            pci_irqs: if pci {
                (1..=innkeep_core::pci::PCI_INTX_SLOTS)
                    .filter_map(|s| PciBus::intx_irq(s).map(|irq| (s as u32, irq)))
                    .collect()
            } else {
                Vec::new()
            },
            pci_ecam: pci.then_some(innkeep_core::pci::PCI_ECAM_BASE),
            power_button_gsi: Some(POWER_BUTTON_GSI),
            tpm_crb: args.tpm.is_some().then_some((
                innkeep_core::devices::TPM_CRB_BASE,
                innkeep_core::devices::TPM_CRB_SIZE,
                innkeep_core::devices::TPM_CRB_CONTROL,
            )),
        };
        rsdp = Some(innkeep_boot::write_acpi_tables(&memory, &acpi).map_err(|e| e.to_string())?);
    }

    // What the boot CPU starts in, and a line describing it.
    let (boot_entry, description) = match (&kernel, &firmware) {
        (Some(kernel), _) => {
            let loaded = innkeep_boot::load_linux(&memory, kernel, initrd.as_deref(), &cmdline)
                .map_err(|e| e.to_string())?;
            if let Some(rsdp) = rsdp {
                innkeep_boot::linux::set_rsdp(&memory, rsdp).map_err(|e| e.to_string())?;
            }
            let mut d = format!(
                "kernel: {}",
                loaded.version.as_deref().unwrap_or("unknown version")
            );
            if let Some((addr, size)) = loaded.initrd {
                d.push_str(&format!(
                    "\n[innkeep] initramfs: {} KiB at {addr:#x}",
                    size >> 10
                ));
            }
            (CpuEntry::Long64(loaded.entry), d)
        }
        (None, Some(fw)) => {
            let mut map = vec![
                (0, 0xA_0000, innkeep_boot::pvh::E820_RAM),
                (
                    0x10_0000,
                    memory.low_end() - 0x10_0000,
                    innkeep_boot::pvh::E820_RAM,
                ),
                (
                    innkeep_core::pci::PCI_ECAM_BASE,
                    innkeep_core::pci::PCI_ECAM_SIZE,
                    innkeep_boot::pvh::E820_RESERVED,
                ),
            ];
            for r in memory.regions().iter().skip(1) {
                map.push((r.guest_addr, r.size as u64, innkeep_boot::pvh::E820_RAM));
            }
            let loaded = innkeep_boot::load_pvh(&memory, fw, &map, rsdp.unwrap_or(0))
                .map_err(|e| e.to_string())?;
            let name = args
                .firmware
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            (
                CpuEntry::Protected32(loaded.entry),
                format!("firmware: {name}"),
            )
        }
        (None, None) => unreachable!("clap requires --kernel or --firmware"),
    };

    let mut vcpus = Vec::new();
    for id in 0..args.cpus {
        let entry = if id == 0 {
            boot_entry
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
    let (keyboard_dev, keyboard) =
        Shared::new(I8042::new().with_irq(Arc::clone(&irq_line), KEYBOARD_IRQ));
    pio.insert(I8042_DATA_PORT, I8042_PORT_LEN, Box::new(keyboard_dev));
    match virtio_keyboard {
        Some(feed) => input.connect(Arc::new(devices::KeyboardRouter::new(feed, keyboard))),
        None => input.connect(Arc::new(I8042Keyboard(keyboard))),
    }
    let rtc_offset = if args.rtc_local {
        innkeep_core::clock::local_offset_secs()
    } else {
        0
    };
    pio.insert(
        CMOS_PORT,
        CMOS_PORT_LEN,
        Box::new(Cmos::with_offset(rtc_offset)),
    );
    if let Some(path) = &args.firmware_log {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        pio.insert(
            innkeep_core::devices::DEBUGCON_PORT,
            1,
            Box::new(innkeep_core::devices::DebugCon::new(Box::new(
                std::io::BufWriter::new(file),
            ))),
        );
    }
    pio.insert(EXIT_PORT, 1, Box::new(ExitDevice));
    pio.insert(
        ACPI_TIMER_PORT,
        ACPI_TIMER_PORT_LEN,
        Box::new(AcpiTimer::new()),
    );
    let mut power_button = None;
    if !args.no_acpi {
        let pm = AcpiPm::new(
            innkeep_boot::acpi::S5_SLEEP_TYPE,
            innkeep_boot::acpi::RESET_VALUE,
        );
        power_button = Some(pm.power_button(Arc::clone(&irq_line), POWER_BUTTON_GSI));
        pio.insert(
            innkeep_boot::acpi::ACPI_PM_PORT,
            innkeep_boot::acpi::ACPI_PM_PORT_LEN,
            Box::new(pm),
        );
    }
    devices.attach(&mut pio);

    eprintln!(
        "[innkeep] backend: {}, CPUs: {}, RAM: {} MiB, {description}",
        backend.name(),
        args.cpus,
        memory.size() >> 20,
    );

    if let Some(display) = &display {
        if let Some(addr) = &args.vnc {
            vnc::start(addr, display.clone(), input.clone())?;
        }
        if let Some(path) = &args.screenshot {
            start_screenshots(path.clone(), display.clone());
        }
    }

    let net_starters = std::mem::take(&mut devices.starters);
    if let Some((io, _)) = &ioapic {
        devices.mmio.insert(
            innkeep_core::irqchip::IOAPIC_ADDR,
            innkeep_core::irqchip::IOAPIC_SIZE,
            Box::new(io.clone()),
        );
        pio.insert(0x20, 2, Box::new(innkeep_core::irqchip::NoPic));
        pio.insert(0xA0, 2, Box::new(innkeep_core::irqchip::NoPic));
    }
    let mut vmm = Vmm::with_buses(pio, devices.mmio);
    vmm.ioapic = ioapic.map(|(io, _)| io);
    vmm.max_exits = args.common.max_exits;

    // The first vCPU (or the console) to finish decides the outcome.
    let (done_tx, done_rx) = mpsc::channel::<Result<RunOutcome, String>>();
    for start in net_starters {
        start();
    }
    if let Some(path) = &args.control {
        control::start(
            path,
            control::Controls {
                button: power_button
                    .map(|b| -> Box<dyn Fn() + Send + Sync> { Box::new(move || b.press()) }),
                done: done_tx.clone(),
                agent: guest_agent.clone(),
                display: display.clone(),
            },
        )?;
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
    let window_quit = done_tx.clone();
    drop(done_tx);

    let screenshot = args.screenshot.clone();
    let finish_display = display.clone();
    let reboot = !args.no_reboot;
    let vars_need_handoff = uefi_vars.filter(|_| args.efi_vars.is_none());
    let finish = move || -> ! {
        let outcome = done_rx
            .recv()
            .unwrap_or_else(|_| Err("all vCPUs stopped".into()));
        console::restore_terminal();
        if let (Some(display), Some(path)) = (&finish_display, &screenshot) {
            save_screenshot(path, display);
        }
        if reboot && matches!(outcome, Ok(RunOutcome::Reset)) {
            eprintln!("[innkeep] guest rebooted; restarting the VM");
            if let Some(vars) = &vars_need_handoff {
                hand_off_vars(vars);
            }
            control::cleanup();
            restart_self();
        }
        let code = report_outcome(outcome.map_err(|e| format!("VM stopped with an error: {e}")));
        control::cleanup();
        // Other vCPU threads may still be inside the hypervisor; end the process.
        std::process::exit(match code {
            Ok(c) => c,
            Err(e) => {
                eprintln!("innkeep: {e}");
                125
            }
        });
    };

    if args.window {
        // The window owns the main thread (macOS requires it); the VM's end
        // is handled on another thread.
        std::thread::Builder::new()
            .name("vm-wait".into())
            .spawn(finish)
            .map_err(|e| e.to_string())?;
        let display = display.expect("--window turns the display on");
        let on_fail = window_quit.clone();
        // The window's size goes to virtio-gpu if there is one, else to
        // the guest agent (once it's connected).
        let gpu_display = display.clone();
        let agent = guest_agent.clone();
        let on_resize: Option<Box<dyn Fn(u32, u32)>> = if display.can_resize() || agent.is_some() {
            Some(Box::new(move |w: u32, h: u32| {
                if gpu_display.can_resize() {
                    gpu_display.request_size(w, h);
                } else if let Some(a) = agent.as_ref().filter(|a| a.connected()) {
                    let _ = a.resize(w, h, false);
                }
            }))
        } else {
            None
        };
        if let Err(e) = run_window(
            display,
            input,
            move || {
                let _ = window_quit.send(Ok(RunOutcome::Shutdown("window closed".into())));
            },
            on_resize,
        ) {
            let _ = on_fail.send(Err(e));
        }
        // The window failed to open or was closed: wait for the VM thread to
        // finish the process.
        loop {
            std::thread::park();
        }
    }
    drop(window_quit);
    finish()
}

#[cfg(feature = "window")]
fn run_window(
    display: innkeep_core::display::Display,
    input: Input,
    on_close: impl FnMut() + 'static,
    on_resize: Option<Box<dyn Fn(u32, u32)>>,
) -> Result<(), String> {
    // Window libraries panic when a system library is missing (e.g.
    // libxkbcommon-x11 on Linux); report that instead of aborting the VM
    // thread-by-thread.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        window::run(display, input, on_close, on_resize)
    }))
    .unwrap_or_else(|panic| {
        let msg = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .unwrap_or("unknown error");
        Err(format!("cannot open a window: {msg}"))
    })
}

#[cfg(not(feature = "window"))]
fn run_window(
    _display: innkeep_core::display::Display,
    _input: Input,
    _on_close: impl FnMut() + 'static,
    _on_resize: Option<Box<dyn Fn(u32, u32)>>,
) -> Result<(), String> {
    Err("this innkeep was built without window support (use --vnc)".into())
}

/// Environment variable carrying the variables across a reboot when they
/// aren't kept in a file.
const VARS_HANDOFF: &str = "INNKEEP_EFI_VARS_HANDOFF";

type SharedVars = Arc<std::sync::Mutex<innkeep_core::uefivars::UefiVars>>;

fn attach_uefi_vars(args: &BootArgs, devices: &mut DeviceSetup) -> Result<SharedVars, String> {
    use innkeep_core::uefivars::{UefiVars, VariableStore, UEFI_VARS_BASE, UEFI_VARS_SIZE};
    let load = |path: &std::path::Path| {
        VariableStore::load_json(path)
            .map_err(|e| format!("cannot read UEFI variables {}: {e}", path.display()))
    };
    let handoff = std::env::var_os(VARS_HANDOFF).map(PathBuf::from);
    std::env::remove_var(VARS_HANDOFF);
    let store = if let Some(path) = &args.efi_vars {
        if !path.exists() {
            if let Some(template) = &args.efi_vars_template {
                std::fs::copy(template, path).map_err(|e| {
                    format!(
                        "cannot copy {} to {}: {e}",
                        template.display(),
                        path.display()
                    )
                })?;
                eprintln!(
                    "[innkeep] UEFI variables: new {} from {}",
                    path.display(),
                    template.display()
                );
            }
        }
        load(path)?
    } else if let Some(path) = &handoff {
        // Restarted after a reboot: the variables from before it.
        let store = load(path)?;
        let _ = std::fs::remove_file(path);
        store
    } else if let Some(template) = &args.efi_vars_template {
        load(template)?
    } else {
        VariableStore::new()
    };
    let service = UefiVars::new(Arc::clone(&devices.memory), store, args.efi_vars.clone());
    let (dev, handle) = Shared::new(service);
    devices
        .mmio
        .insert(UEFI_VARS_BASE, UEFI_VARS_SIZE, Box::new(dev));
    Ok(handle)
}

/// Before a restart without a variables file: write them out for the next
/// process.
fn hand_off_vars(vars: &SharedVars) {
    let Ok(v) = vars.lock() else { return };
    let path = std::env::temp_dir().join(format!("innkeep-vars-{}.json", std::process::id()));
    if v.store().save_json(&path).is_ok() {
        std::env::set_var(VARS_HANDOFF, &path);
    }
}

#[cfg(unix)]
fn attach_tpm(dir: &std::path::Path, devices: &mut DeviceSetup) -> Result<(), String> {
    let backend = tpm::Swtpm::start(dir)?;
    eprintln!("[innkeep] TPM 2.0: swtpm, state in {}", dir.display());
    devices.mmio.insert(
        innkeep_core::devices::TPM_CRB_BASE,
        innkeep_core::devices::TPM_CRB_SIZE,
        Box::new(innkeep_core::devices::TpmCrb::new(Box::new(backend))),
    );
    Ok(())
}

#[cfg(not(unix))]
fn attach_tpm(_dir: &std::path::Path, _devices: &mut DeviceSetup) -> Result<(), String> {
    Err("--tpm isn't supported on this host yet (it needs swtpm over Unix sockets)".into())
}

/// Starts this program again with the same arguments, as a fresh VM: the
/// simplest complete machine reset. Disks, UEFI variables and TPM state are
/// in files and carry over.
fn restart_self() -> ! {
    #[cfg(unix)]
    tpm::stop_all();
    let exe = std::env::current_exe().unwrap_or_else(|_| "innkeep".into());
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Only returns on failure. Open sockets and devices close on exec.
        let err = std::process::Command::new(&exe).args(&args).exec();
        eprintln!("innkeep: cannot restart: {err}");
        std::process::exit(125);
    }
    #[cfg(not(unix))]
    {
        let code = std::process::Command::new(&exe)
            .args(&args)
            .status()
            .map(|s| s.code().unwrap_or(125))
            .unwrap_or_else(|e| {
                eprintln!("innkeep: cannot restart: {e}");
                125
            });
        std::process::exit(code);
    }
}

/// Parses `TAG=FOLDER[,ro]`.
fn parse_share(spec: &str) -> Result<(String, PathBuf, bool), String> {
    let (tag, rest) = spec
        .split_once('=')
        .ok_or_else(|| format!("share `{spec}`: use TAG=FOLDER or TAG=FOLDER,ro"))?;
    let (folder, ro) = match rest.strip_suffix(",ro") {
        Some(f) => (f, true),
        None => (rest, false),
    };
    if tag.is_empty() || tag.len() > virtio::fs::MAX_TAG || tag.contains(char::is_whitespace) {
        return Err(format!(
            "share tag `{tag}`: 1-{} characters, no spaces",
            virtio::fs::MAX_TAG
        ));
    }
    Ok((tag.to_string(), PathBuf::from(folder), ro))
}

/// The GSI of the ACPI Generic Event Device (the power button). IRQ 9 is
/// the PC's traditional ACPI interrupt and is otherwise unused here.
const POWER_BUTTON_GSI: u32 = 9;

/// Video memory for the display adapter.
const DISPLAY_VRAM_BYTES: usize = 16 << 20;
/// The virtio-gpu display's host buffer: 3840 x 2160 x 4 bytes.
const GPU_BUFFER_BYTES: usize = 3840 * 2160 * 4;

/// Writes the display to `path` (via a temporary file, so readers never see
/// half an image). Does nothing while the display is off.
fn save_screenshot(path: &std::path::Path, display: &innkeep_core::display::Display) {
    let Some(frame) = display.snapshot() else {
        return;
    };
    let tmp = path.with_extension("tmp");
    let written = std::fs::File::create(&tmp).and_then(|f| {
        let mut w = std::io::BufWriter::new(f);
        innkeep_core::display::ppm::write_ppm(&frame, &mut w)?;
        std::io::Write::flush(&mut w)
    });
    if written.is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn start_screenshots(path: PathBuf, display: innkeep_core::display::Display) {
    std::thread::Builder::new()
        .name("screenshot".into())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(2));
            save_screenshot(&path, &display);
        })
        .expect("spawn screenshot thread");
}

/// Attaches a network device. `spec` is `user[,options]` or `tap:NAME`.
fn format_mac(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// A network backend: the guest's MAC, where its frames go, and how to
/// wait for frames for it.
/// Reads one frame from a network backend into the buffer.
pub(crate) type NetRecv = Box<dyn FnMut(&mut [u8]) -> std::io::Result<usize> + Send>;

pub(crate) struct NetParts {
    pub mac: [u8; 6],
    pub backend: Box<dyn virtio::NetBackend>,
    pub recv: NetRecv,
}

fn attach_net(spec: &str, devices: &mut DeviceSetup) -> Result<(), String> {
    let p = open_net(spec)?;
    devices.add_net(p.mac, p.backend, p.recv)
}

/// Opens `user[,options]` or `tap:NAME`.
pub(crate) fn open_net(spec: &str) -> Result<NetParts, String> {
    if spec == "user" || spec.starts_with("user,") {
        return open_user_net(spec.strip_prefix("user").unwrap_or(""));
    }
    let name = spec
        .strip_prefix("tap:")
        .ok_or_else(|| format!("unknown network `{spec}`; use user or tap:NAME"))?;
    open_tap(name)
}

/// NAT networking inside Innkeep: no setup or root needed.
fn open_user_net(opts: &str) -> Result<NetParts, String> {
    use innkeep_core::usernet;
    let cfg = usernet::UserNetConfig::parse(opts.trim_start_matches(','))?;
    let (tx, mut rx) = usernet::start(cfg.clone()).map_err(|e| e.to_string())?;
    let mac = virtio::mac_from_seed(std::process::id());
    eprintln!(
        "[innkeep] network: user (NAT; guest {} gets {} by DHCP, gateway {}, DNS {})",
        format_mac(&mac),
        usernet::GUEST,
        usernet::GATEWAY,
        usernet::DNS
    );
    for f in &cfg.forwards {
        eprintln!(
            "[innkeep] network: forwarding {} to guest port {}",
            f.host, f.guest_port
        );
    }
    Ok(NetParts {
        mac,
        backend: Box::new(tx),
        recv: Box::new(move |buf| rx.recv(buf)),
    })
}

#[cfg(target_os = "linux")]
fn open_tap(name: &str) -> Result<NetParts, String> {
    let tap = virtio::tap::Tap::open(name).map_err(|e| e.to_string())?;
    let mut reader = tap.reader().map_err(|e| e.to_string())?;
    let mac = virtio::mac_from_seed(std::process::id());
    eprintln!(
        "[innkeep] network: TAP {} (guest MAC {})",
        tap.name(),
        format_mac(&mac)
    );
    Ok(NetParts {
        mac,
        backend: Box::new(tap),
        recv: Box::new(move |buf| reader.recv(buf)),
    })
}

#[cfg(not(target_os = "linux"))]
fn open_tap(_name: &str) -> Result<NetParts, String> {
    Err("TAP networking is only available on Linux hosts; use --net user".into())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Backends => return cmd_backends(),
        Command::Run(args) => cmd_run(args),
        Command::Boot(args) => cmd_boot(args),
        Command::Create(args) => cmd_create(args),
        Command::Start(args) => cmd_start(args),
        Command::Stop(args) => cmd_stop(args),
        Command::Agent(args) => cmd_agent(args),
        Command::List { json } => cmd_list(json),
        Command::Modify(args) => cmd_modify(args),
        Command::Delete(args) => cmd_delete(args),
        Command::Disk(cmd) => diskcmd::run(cmd),
        Command::Snapshot { vm, command } => snapshot::run(&vm, command),
    };
    result.unwrap_or_else(|e| {
        eprintln!("innkeep: {e}");
        ExitCode::from(125)
    })
}
