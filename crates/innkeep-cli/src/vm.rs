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
    /// Sound: `host`, `none`, or `file:PATH`.
    #[serde(default = "default_audio")]
    pub audio: String,
    /// The guest agent channel (shared clipboard, screen resizing).
    #[serde(default = "default_true")]
    pub agent: bool,
    /// Clipboard sharing with the agent: both, host-to-guest,
    /// guest-to-host or off.
    #[serde(default = "default_clipboard")]
    pub clipboard: String,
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
    /// (faster under Linux).
    #[serde(default = "default_bus")]
    pub bus: String,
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

    /// Defaults for a new VM of this kind of OS.
    pub fn preset(os: &str) -> Result<Self, String> {
        let base = Self {
            os: os.to_string(),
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
            shares: Vec::new(),
            usb: true,
            usb_disks: Vec::new(),
            audio: default_audio(),
            agent: true,
            clipboard: default_clipboard(),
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
                disks: vec![Disk {
                    path: "disk.qcow2".into(),
                    bus: "sata".into(),
                }],
                ..base
            }),
            "linux" => Ok(base),
            "other" => Ok(Self {
                graphics: default_graphics(),
                secure_boot: false,
                disks: vec![Disk {
                    path: "disk.qcow2".into(),
                    bus: "sata".into(),
                }],
                ..base
            }),
            _ => Err(format!("unknown OS kind `{os}` (windows, linux or other)")),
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
    fn unknown_settings_are_errors() {
        let bad = "memory_mib = 1024\ncpus = 1\nmemroy = 5\n";
        assert!(toml::from_str::<VmConfig>(bad).is_err());
    }
}
