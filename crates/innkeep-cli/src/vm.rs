// SPDX-License-Identifier: GPL-2.0-or-later
//! Saved VMs: each VM is a folder with its settings (`vm.toml`) and its
//! files (disk, UEFI variables, TPM state), so it can be started by name.
//! `innkeep start` turns the settings into the same options `innkeep boot`
//! takes.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const CONFIG_FILE: &str = "vm.toml";

/// The settings saved in `vm.toml`. Relative paths are relative to the
/// VM's folder.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct VmConfig {
    /// What's installed (informational; chose the defaults).
    #[serde(default)]
    pub os: String,
    /// The guest's CPU: `x86_64`, or `arm64` (emulated, on any host).
    #[serde(default = "default_arch")]
    pub arch: String,
    /// ARM64: the interrupt controller, GICv2 or GICv3 (Windows needs 3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gic: Option<u8>,
    pub memory_mib: u64,
    pub cpus: u32,
    /// UEFI firmware file; empty means the installed Innkeep firmware.
    #[serde(default)]
    pub firmware: String,
    #[serde(default, rename = "disk")]
    pub disks: Vec<Disk>,
    /// An ISO in the CD/DVD drive (empty: none).
    #[serde(default)]
    pub cdrom: String,
    /// `user`, `user,hostfwd=...`, `tap:NAME`, or `none`.
    #[serde(default = "default_network")]
    pub network: String,
    /// The network card: `virtio`, or `usb` (a CDC-NCM adapter, which
    /// Windows on Arm drives without extra drivers; ARM64 VMs only).
    #[serde(default = "default_net_device", skip_serializing_if = "is_virtio")]
    pub net_device: String,
    #[serde(default)]
    pub tpm: bool,
    /// Start with Microsoft's Secure Boot keys enrolled.
    #[serde(default)]
    pub secure_boot: bool,
    /// `window`, `vnc:ADDR`, or `none`.
    #[serde(default = "default_display")]
    pub display: String,
    /// The graphics adapter: `bochs` or `virtio-gpu`.
    #[serde(default = "default_graphics")]
    pub graphics: String,
    /// ARM64 VMs: the screen size the firmware starts in (`WIDTHxHEIGHT`),
    /// which Windows' basic display driver keeps; empty for the default.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resolution: String,
    /// Sound: `host`, `none`, or `file:PATH`.
    #[serde(default = "default_audio")]
    pub audio: String,
    /// The guest agent channel (shared clipboard, screen resizing).
    #[serde(default = "default_true")]
    pub agent: bool,
    /// ARM64 VMs: the agent's channel, `virtio` or `usb` (a USB serial
    /// port, for Windows on Arm without virtio-win).
    #[serde(default = "default_net_device", skip_serializing_if = "is_virtio")]
    pub agent_device: String,
    /// Clipboard sharing with the agent: both, host-to-guest,
    /// guest-to-host or off.
    #[serde(default = "default_clipboard")]
    pub clipboard: String,
    /// Keep the real-time clock in the host's local time rather than UTC:
    /// what Windows expects of a PC's clock.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rtc_local: bool,
    /// Host folders shared with the guest.
    #[serde(default, rename = "share", skip_serializing_if = "Vec::is_empty")]
    pub shares: Vec<Share>,
    /// A USB 3 controller with a USB tablet (an exact pointer in any OS).
    #[serde(default = "default_true")]
    pub usb: bool,
    /// Disk images plugged in as USB sticks.
    #[serde(default, rename = "usb_disk", skip_serializing_if = "Vec::is_empty")]
    pub usb_disks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Share {
    /// The name the guest mounts (`mount -t virtiofs TAG DIR`).
    pub tag: String,
    pub path: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    pub path: String,
    /// `sata` (works everywhere, incl. the Windows installer) or `virtio`
    /// (faster under Linux); on ARM64, `nvme` (Windows) or `virtio`.
    #[serde(default = "default_bus")]
    pub bus: String,
}

fn default_arch() -> String {
    "x86_64".into()
}

fn default_net_device() -> String {
    "virtio".into()
}

fn is_virtio(s: &str) -> bool {
    s == "virtio"
}

fn default_network() -> String {
    "user".into()
}

fn default_display() -> String {
    "window".into()
}

fn default_graphics() -> String {
    "bochs".into()
}

fn default_true() -> bool {
    true
}

fn default_clipboard() -> String {
    "both".into()
}

fn default_audio() -> String {
    "host".into()
}

fn default_bus() -> String {
    "sata".into()
}

/// Where Innkeep keeps its data: VMs and the firmware.
pub fn data_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("INNKEEP_HOME") {
        return PathBuf::from(d);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    if cfg!(target_os = "windows") {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or(home)
            .join("Innkeep")
    } else if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Innkeep")
    } else {
        std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("innkeep")
    }
}

pub fn vms_dir() -> PathBuf {
    data_dir().join("vms")
}

/// The folder of the VM called `name`, or `name` itself if it's a path
/// to a VM folder.
pub fn vm_dir(name: &str) -> PathBuf {
    let p = Path::new(name);
    if p.join(CONFIG_FILE).is_file() {
        p.to_path_buf()
    } else {
        vms_dir().join(name)
    }
}

/// The firmware to use: `INNKEEP_FIRMWARE` (a file or folder), then
/// Innkeep's data folder.
pub fn find_firmware() -> Result<PathBuf, String> {
    let mut tried = Vec::new();
    let mut candidates = Vec::new();
    if let Some(f) = std::env::var_os("INNKEEP_FIRMWARE") {
        let f = PathBuf::from(f);
        if f.is_dir() {
            candidates.push(f.join("CLOUDHV.fd"));
        } else {
            candidates.push(f);
        }
    }
    candidates.push(data_dir().join("firmware").join("CLOUDHV.fd"));
    for c in candidates {
        if c.is_file() {
            return Ok(c);
        }
        tried.push(c.display().to_string());
    }
    Err(format!(
        "no UEFI firmware found (looked for {}); build it with tools/firmware/build-ovmf.sh {}",
        tried.join(", "),
        data_dir().join("firmware").display()
    ))
}

/// ARM64 UEFI firmware and its variables template: `INNKEEP_FIRMWARE_ARM64`
/// (a folder, or the code file with its template beside it), Innkeep's
/// data folder, then where packages put AAVMF / edk2 (Debian and Ubuntu,
/// Fedora, Homebrew). With `secure_boot`, only builds with Microsoft's
/// keys enrolled.
pub fn find_firmware_arm64(secure_boot: bool) -> Result<(PathBuf, PathBuf), String> {
    let pairs: &[(&str, &str)] = if secure_boot {
        &[("AAVMF_CODE.ms.fd", "AAVMF_VARS.ms.fd")]
    } else {
        &[
            ("AAVMF_CODE.fd", "AAVMF_VARS.fd"),
            ("QEMU_EFI-pflash.raw", "vars-template-pflash.raw"),
            ("edk2-aarch64-code.fd", "edk2-arm-vars.fd"),
        ]
    };
    let mut dirs = Vec::new();
    if let Some(f) = std::env::var_os("INNKEEP_FIRMWARE_ARM64") {
        let f = PathBuf::from(f);
        if f.is_file() {
            if let Some(d) = f.parent() {
                // A code file named outright: use it, with the template
                // that goes with it.
                for (code, vars) in pairs {
                    if f.file_name().is_some_and(|n| n == *code) && d.join(vars).is_file() {
                        return Ok((f.clone(), d.join(vars)));
                    }
                }
                dirs.push(d.to_path_buf());
            }
        } else {
            dirs.push(f);
        }
    }
    dirs.push(data_dir().join("firmware").join("arm64"));
    for d in [
        "/usr/share/AAVMF",
        "/usr/share/edk2/aarch64",
        "/opt/homebrew/share/qemu",
        "/usr/local/share/qemu",
        "/usr/share/qemu",
    ] {
        dirs.push(PathBuf::from(d));
    }
    for d in &dirs {
        for (code, vars) in pairs {
            let (c, v) = (d.join(code), d.join(vars));
            if c.is_file() && v.is_file() {
                return Ok((c, v));
            }
        }
    }
    let what = if secure_boot {
        "ARM64 UEFI firmware with Microsoft's Secure Boot keys"
    } else {
        "ARM64 UEFI firmware"
    };
    Err(format!(
        "no {what} found (looked in {}); install AAVMF (Debian and Ubuntu: qemu-efi-aarch64) \
         or point INNKEEP_FIRMWARE_ARM64 at it",
        dirs.iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

/// Checks a VM name: letters, digits, `-`, `_` and `.`, not starting with `.`.
pub fn check_name(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && !name.starts_with('.')
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    if ok {
        Ok(())
    } else {
        Err(format!(
            "`{name}` isn't a usable VM name (use letters, digits, `-`, `_` and `.`)"
        ))
    }
}

/// Parses sizes like `64G`, `512M`, `2T` (bytes if no suffix).
pub fn parse_size(s: &str) -> Result<u64, String> {
    let s = s.trim();
    let (num, mult) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') => (&s[..s.len() - 1], 1 << 20),
        Some('G') => (&s[..s.len() - 1], 1 << 30),
        Some('T') => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    num.trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("`{s}` isn't a size (try 64G)"))
}

impl VmConfig {
    pub fn load(dir: &Path) -> Result<Self, String> {
        let path = dir.join(CONFIG_FILE);
        let text = std::fs::read_to_string(&path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))
    }

    pub fn save(&self, dir: &Path) -> Result<(), String> {
        let path = dir.join(CONFIG_FILE);
        let text = toml::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| format!("cannot write {}: {e}", path.display()))
    }

    /// The `innkeep boot` options for this VM in `dir`.
    pub fn boot_args(&self, dir: &Path, overrides: &StartOverrides) -> Result<Vec<String>, String> {
        match self.arch.as_str() {
            "x86_64" => {}
            "arm64" => return self.boot_args_arm64(dir, overrides),
            other => return Err(format!("unknown arch `{other}` (x86_64 or arm64)")),
        }
        if self.net_device != "virtio" {
            return Err(format!(
                "net_device `{}` is for ARM64 VMs (x86 VMs use virtio)",
                self.net_device
            ));
        }
        let file = |p: &str| -> String {
            let path = Path::new(p);
            if path.is_absolute() {
                p.to_string()
            } else {
                dir.join(path).display().to_string()
            }
        };
        let firmware = if self.firmware.is_empty() {
            find_firmware()?
        } else {
            PathBuf::from(file(&self.firmware))
        };
        let mut a = vec![
            "--firmware".to_string(),
            firmware.display().to_string(),
            "--memory-mib".into(),
            self.memory_mib.to_string(),
            "--cpus".into(),
            self.cpus.to_string(),
            "--efi-vars".into(),
            dir.join("efi-vars.json").display().to_string(),
            "--control".into(),
            dir.join(CONTROL_FILE).display().to_string(),
        ];
        if self.secure_boot {
            let template = firmware.with_file_name("VARS-secureboot.json");
            if !dir.join("efi-vars.json").exists() && !template.is_file() {
                return Err(format!(
                    "Secure Boot keys template {} is missing (tools/firmware/build-ovmf.sh makes it)",
                    template.display()
                ));
            }
            a.extend(["--efi-vars-template".into(), template.display().to_string()]);
        }
        for d in &self.disks {
            match d.bus.as_str() {
                "sata" => a.extend(["--sata-disk".into(), file(&d.path)]),
                "virtio" => a.extend(["--disk".into(), file(&d.path)]),
                other => return Err(format!("unknown disk bus `{other}` (sata or virtio)")),
            }
        }
        let cdrom = overrides
            .cdrom
            .clone()
            .unwrap_or_else(|| self.cdrom.clone());
        if !cdrom.is_empty() && !overrides.no_cdrom {
            a.extend(["--cdrom".into(), file(&cdrom)]);
        }
        if self.network != "none" {
            a.extend(["--net".into(), self.network.clone()]);
        }
        if self.tpm {
            a.extend(["--tpm".into(), dir.join("tpm").display().to_string()]);
        }
        if self.agent {
            a.extend([
                "--agent".into(),
                "--clipboard".into(),
                self.clipboard.clone(),
            ]);
        }
        if self.audio != "none" {
            let audio = match self.audio.strip_prefix("file:") {
                Some(p) => format!("file:{}", file(p)),
                None => self.audio.clone(),
            };
            a.extend(["--audio".into(), audio]);
        }
        if self.usb {
            a.push("--usb".into());
        }
        if self.rtc_local {
            a.push("--rtc-local".into());
        }
        for d in &self.usb_disks {
            a.extend(["--usb-disk".into(), file(d)]);
        }
        for sh in &self.shares {
            a.extend([
                "--share".into(),
                format!(
                    "{}={}{}",
                    sh.tag,
                    file(&sh.path),
                    if sh.read_only { ",ro" } else { "" }
                ),
            ]);
        }
        a.extend(self.display_args(overrides)?);
        Ok(a)
    }

    /// The display options (both architectures).
    fn display_args(&self, overrides: &StartOverrides) -> Result<Vec<String>, String> {
        let mut a = Vec::new();
        let display = if overrides.headless {
            "none".to_string()
        } else if let Some(v) = &overrides.vnc {
            format!("vnc:{v}")
        } else {
            self.display.clone()
        };
        if display != "none" {
            a.extend(["--display-device".into(), self.graphics.clone()]);
        }
        match display.as_str() {
            "window" => a.push("--window".into()),
            "none" => {}
            d => match d.strip_prefix("vnc:") {
                Some(addr) => a.extend(["--vnc".into(), addr.to_string()]),
                None => return Err(format!("unknown display `{d}` (window, vnc:ADDR or none)")),
            },
        }
        Ok(a)
    }

    /// `boot_args` for an ARM64 VM: the emulated virt board, AAVMF
    /// firmware with its variables in `efi-vars.fd`, the CD on USB.
    fn boot_args_arm64(
        &self,
        dir: &Path,
        overrides: &StartOverrides,
    ) -> Result<Vec<String>, String> {
        let file = |p: &str| -> String {
            let path = Path::new(p);
            if path.is_absolute() {
                p.to_string()
            } else {
                dir.join(path).display().to_string()
            }
        };
        let vars = dir.join("efi-vars.fd");
        let (firmware, template) = if self.firmware.is_empty() {
            let (c, v) = find_firmware_arm64(self.secure_boot)?;
            (c, Some(v))
        } else {
            // A firmware file of the VM's own: its template, if any,
            // sits beside it as *_VARS*.
            let code = PathBuf::from(file(&self.firmware));
            let name = code
                .file_name()
                .map(|n| n.to_string_lossy().replace("CODE", "VARS"))
                .unwrap_or_default();
            let v = code.with_file_name(name);
            (code.clone(), (v.is_file() && v != code).then_some(v))
        };
        let mut a = vec![
            "--arch".to_string(),
            "arm64".into(),
            "--gic".into(),
            self.gic.unwrap_or(3).to_string(),
            "--firmware".into(),
            firmware.display().to_string(),
            "--memory-mib".into(),
            self.memory_mib.to_string(),
            "--cpus".into(),
            self.cpus.to_string(),
            "--efi-vars".into(),
            vars.display().to_string(),
            "--control".into(),
            dir.join(CONTROL_FILE).display().to_string(),
        ];
        match template {
            Some(t) => a.extend(["--efi-vars-template".into(), t.display().to_string()]),
            None if !vars.exists() => {
                return Err(format!(
                    "no UEFI variables template beside {} (the matching *_VARS file)",
                    firmware.display()
                ))
            }
            None => {}
        }
        if !self.resolution.is_empty() {
            a.extend(["--resolution".into(), self.resolution.clone()]);
        }
        for d in &self.disks {
            match d.bus.as_str() {
                "nvme" => a.extend(["--nvme-disk".into(), file(&d.path)]),
                "virtio" => a.extend(["--disk".into(), file(&d.path)]),
                other => {
                    return Err(format!(
                        "disk bus `{other}` isn't on the ARM64 board (nvme or virtio)"
                    ))
                }
            }
        }
        let cdrom = overrides
            .cdrom
            .clone()
            .unwrap_or_else(|| self.cdrom.clone());
        if !cdrom.is_empty() && !overrides.no_cdrom {
            // A USB CD drive: the firmware, Windows and Linux all drive it.
            a.extend(["--usb-cdrom".into(), file(&cdrom)]);
        }
        if self.network != "none" {
            a.extend([
                "--net".into(),
                self.network.clone(),
                "--net-device".into(),
                self.net_device.clone(),
            ]);
        }
        if self.tpm {
            a.extend(["--tpm".into(), dir.join("tpm").display().to_string()]);
        }
        if self.agent {
            a.extend([
                "--agent".into(),
                "--clipboard".into(),
                self.clipboard.clone(),
            ]);
            if self.agent_device != "virtio" {
                a.extend(["--agent-device".into(), self.agent_device.clone()]);
            }
        }
        if self.audio != "none" {
            let audio = match self.audio.strip_prefix("file:") {
                Some(p) => format!("file:{}", file(p)),
                None => self.audio.clone(),
            };
            a.extend(["--audio".into(), audio]);
        }
        for sh in &self.shares {
            a.extend([
                "--share".into(),
                format!(
                    "{}={}{}",
                    sh.tag,
                    file(&sh.path),
                    if sh.read_only { ",ro" } else { "" }
                ),
            ]);
        }
        if self.usb {
            a.push("--usb".into());
        }
        if self.rtc_local {
            a.push("--rtc-local".into());
        }
        for d in &self.usb_disks {
            a.extend(["--usb-disk".into(), file(d)]);
        }
        a.extend(self.display_args(overrides)?);
        Ok(a)
    }

    /// Defaults for a new VM of this kind of OS.
    pub fn preset(os: &str) -> Result<Self, String> {
        let base = Self {
            os: os.to_string(),
            arch: default_arch(),
            gic: None,
            net_device: default_net_device(),
            memory_mib: 2048,
            cpus: 2,
            firmware: String::new(),
            disks: vec![Disk {
                path: "disk.qcow2".into(),
                bus: "virtio".into(),
            }],
            cdrom: String::new(),
            network: default_network(),
            tpm: false,
            secure_boot: true,
            display: default_display(),
            graphics: "virtio-gpu".into(),
            resolution: String::new(),
            agent_device: default_net_device(),
            shares: Vec::new(),
            usb: true,
            usb_disks: Vec::new(),
            audio: default_audio(),
            agent: true,
            clipboard: default_clipboard(),
            rtc_local: false,
        };
        match os {
            // Windows 11 needs TPM 2.0 and Secure Boot, and its installer
            // has no virtio drivers.
            "windows" => Ok(Self {
                // Windows has no virtio-gpu driver of its own.
                graphics: default_graphics(),
                memory_mib: 4096,
                cpus: 4,
                tpm: true,
                rtc_local: true,
                disks: vec![Disk {
                    path: "disk.qcow2".into(),
                    bus: "sata".into(),
                }],
                ..base
            }),
            "linux" => Ok(base),
            // Windows 11 on Arm on the emulated ARM64 board: an NVMe disk
            // (it has no virtio drivers), GICv3, the CD and the network
            // card on USB, and the plain framebuffer its basic display
            // driver draws on. Slow: the CPU is emulated.
            "windows-arm" => Ok(Self {
                arch: "arm64".into(),
                gic: Some(3),
                memory_mib: 4096,
                cpus: 4,
                tpm: true,
                disks: vec![Disk {
                    path: "disk.qcow2".into(),
                    bus: "nvme".into(),
                }],
                net_device: "usb".into(),
                graphics: "ramfb".into(),
                // The agent's channel on a USB serial port: Windows on Arm
                // has no virtio-console driver without virtio-win.
                agent_device: "usb".into(),
                rtc_local: true,
                ..base
            }),
            // An ARM64 Linux distro (virtio disk and graphics).
            "linux-arm" => Ok(Self {
                arch: "arm64".into(),
                gic: Some(3),
                secure_boot: false,
                ..base
            }),
            "other" => Ok(Self {
                graphics: default_graphics(),
                secure_boot: false,
                disks: vec![Disk {
                    path: "disk.qcow2".into(),
                    bus: "sata".into(),
                }],
                ..base
            }),
            _ => Err(format!(
                "unknown OS kind `{os}` (windows, linux, other, windows-arm or linux-arm)"
            )),
        }
    }
}

/// Per-start changes to a VM's settings.
#[derive(Debug, Default)]
pub struct StartOverrides {
    pub cdrom: Option<String>,
    pub no_cdrom: bool,
    pub headless: bool,
    pub vnc: Option<String>,
}

/// Creates an empty (sparse) disk image.
/// Makes a VM's disk: a qcow2 image that grows as the guest writes.
pub fn create_disk(path: &Path, size: u64) -> Result<(), String> {
    crate::diskcmd::create_image(path, size, innkeep_core::disk::Format::Qcow2)
}

const PID_FILE: &str = "innkeep.pid";
/// A running VM's control channel (see `control.rs`).
pub const CONTROL_FILE: &str = "control";

/// Marks a VM as running until dropped.
pub struct RunMark(PathBuf);

impl RunMark {
    pub fn new(dir: &Path) -> Result<Self, String> {
        if let Some(pid) = running_pid(dir) {
            if pid != std::process::id() {
                return Err(format!(
                    "this VM is already running (process {pid}); if it isn't, delete {}",
                    dir.join(PID_FILE).display()
                ));
            }
        }
        let p = dir.join(PID_FILE);
        std::fs::write(&p, std::process::id().to_string())
            .map_err(|e| format!("{}: {e}", p.display()))?;
        // The VM process ends with process::exit, so Drop may not run.
        crate::control::remove_at_exit(p.clone());
        Ok(Self(p))
    }
}

impl Drop for RunMark {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The process running the VM in `dir`, if any. On Linux a stale record
/// (the process is gone) counts as not running.
pub fn running_pid(dir: &Path) -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(dir.join(PID_FILE))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if cfg!(target_os = "linux") && !Path::new(&format!("/proc/{pid}")).exists() {
        return None;
    }
    Some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("64G"), Ok(64 << 30));
        assert_eq!(parse_size("512m"), Ok(512 << 20));
        assert_eq!(parse_size("4096"), Ok(4096));
        assert!(parse_size("lots").is_err());
        assert!(parse_size("0G").is_err());
    }

    #[test]
    fn names() {
        assert!(check_name("win11-test_2.0").is_ok());
        assert!(check_name("../etc").is_err());
        assert!(check_name(".hidden").is_err());
        assert!(check_name("a b").is_err());
    }

    #[test]
    fn config_round_trips_and_makes_boot_options() {
        let root = std::env::temp_dir();
        let fw = root.join("fw").join("CLOUDHV.fd");
        let iso = root.join("isos").join("win.iso");
        let mut cfg = VmConfig::preset("windows").unwrap();
        cfg.firmware = fw.display().to_string();
        cfg.secure_boot = false;
        cfg.cdrom = iso.display().to_string();
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert_eq!(toml::from_str::<VmConfig>(&text).unwrap(), cfg);
        let dir = root.join("vms").join("w");
        let a = cfg.boot_args(&dir, &StartOverrides::default()).unwrap();
        let s = a.join(" ");
        let has = |flag: &str, p: &Path| s.contains(&format!("{flag} {}", p.display()));
        assert!(has("--firmware", &fw));
        assert!(has("--sata-disk", &dir.join("disk.qcow2")));
        assert!(has("--cdrom", &iso));
        assert!(has("--tpm", &dir.join("tpm")));
        assert!(s.contains("--net user"));
        assert!(s.contains("--window"));
        let headless = StartOverrides {
            headless: true,
            no_cdrom: true,
            ..Default::default()
        };
        let s = cfg.boot_args(&dir, &headless).unwrap().join(" ");
        assert!(!s.contains("--window") && !s.contains("--cdrom"));
    }

    #[test]
    fn arm64_presets_make_arm64_boot_options() {
        let root = std::env::temp_dir().join("innkeep-arm64-preset-test");
        let fw = root.join("fw");
        std::fs::create_dir_all(&fw).unwrap();
        for f in [
            "AAVMF_CODE.ms.fd",
            "AAVMF_VARS.ms.fd",
            "AAVMF_CODE.fd",
            "AAVMF_VARS.fd",
        ] {
            std::fs::write(fw.join(f), b"x").unwrap();
        }
        let dir = root.join("vms").join("w");
        let iso = root.join("win.iso");
        let mut cfg = VmConfig::preset("windows-arm").unwrap();
        cfg.firmware = fw.join("AAVMF_CODE.ms.fd").display().to_string();
        cfg.cdrom = iso.display().to_string();
        // Saved and loaded again, it's the same.
        let text = toml::to_string_pretty(&cfg).unwrap();
        assert!(text.contains("arch = \"arm64\"") && text.contains("net_device = \"usb\""));
        assert_eq!(toml::from_str::<VmConfig>(&text).unwrap(), cfg);
        let s = cfg
            .boot_args(&dir, &StartOverrides::default())
            .unwrap()
            .join(" ");
        let has = |part: String| assert!(s.contains(&part), "{part} missing from {s}");
        has("--arch arm64 --gic 3".into());
        has(format!(
            "--firmware {}",
            fw.join("AAVMF_CODE.ms.fd").display()
        ));
        has(format!("--efi-vars {}", dir.join("efi-vars.fd").display()));
        has(format!(
            "--efi-vars-template {}",
            fw.join("AAVMF_VARS.ms.fd").display()
        ));
        has(format!("--nvme-disk {}", dir.join("disk.qcow2").display()));
        has(format!("--usb-cdrom {}", iso.display()));
        has("--net user --net-device usb".into());
        has(format!("--tpm {}", dir.join("tpm").display()));
        has("--display-device ramfb --window".into());
        has("--audio host".into());
        has("--agent --clipboard both --agent-device usb".into());
        has("--rtc-local".into());
        assert!(!s.contains("--sata") && !s.contains("--resolution"));
        cfg.resolution = "1920x1080".into();
        let s = cfg
            .boot_args(&dir, &StartOverrides::default())
            .unwrap()
            .join(" ");
        assert!(s.contains("--resolution 1920x1080"), "{s}");

        let mut linux = VmConfig::preset("linux-arm").unwrap();
        linux.firmware = fw.join("AAVMF_CODE.fd").display().to_string();
        let s = linux
            .boot_args(&dir, &StartOverrides::default())
            .unwrap()
            .join(" ");
        assert!(s.contains("--disk ") && s.contains("--net-device virtio"));
        assert!(s.contains(&format!(
            "--efi-vars-template {}",
            fw.join("AAVMF_VARS.fd").display()
        )));
        // SATA isn't on the ARM64 board.
        linux.disks[0].bus = "sata".into();
        assert!(linux.boot_args(&dir, &StartOverrides::default()).is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn old_configs_are_x86() {
        let old = "memory_mib = 1024\ncpus = 1\n";
        let cfg: VmConfig = toml::from_str(old).unwrap();
        assert_eq!(
            (cfg.arch.as_str(), cfg.net_device.as_str(), cfg.gic),
            ("x86_64", "virtio", None)
        );
        // And x86 configs don't grow ARM64 settings when saved.
        let text = toml::to_string_pretty(&VmConfig::preset("linux").unwrap()).unwrap();
        assert!(!text.contains("gic") && !text.contains("net_device"));
    }

    #[test]
    fn unknown_settings_are_errors() {
        let bad = "memory_mib = 1024\ncpus = 1\nmemroy = 5\n";
        assert!(toml::from_str::<VmConfig>(bad).is_err());
    }
}
