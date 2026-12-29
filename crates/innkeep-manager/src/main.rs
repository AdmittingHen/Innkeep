// SPDX-License-Identifier: GPL-2.0-or-later
//! The Innkeep manager: a desktop app to create, start, stop, configure and
//! snapshot VMs.
//!
//! It drives the `innkeep` command (found next to this program, or on the
//! PATH) for everything, the way VirtualBox's GUI sits on VBoxManage: each
//! VM runs in its own `innkeep start` process, so a crashing VM can't take
//! the manager or other VMs with it.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use serde::Deserialize;

const LOG_LINES: usize = 2000;
const REFRESH: Duration = Duration::from_secs(2);

#[derive(Deserialize, Clone, Default, PartialEq)]
struct Disk {
    path: String,
    bus: String,
}

#[derive(Deserialize, Clone, Default)]
struct Vm {
    name: String,
    #[serde(default)]
    dir: String,
    #[serde(default)]
    running: bool,
    #[serde(default)]
    os: String,
    #[serde(default)]
    memory_mib: u64,
    #[serde(default)]
    cpus: u32,
    #[serde(default)]
    cdrom: String,
    #[serde(default, rename = "disk")]
    disks: Vec<Disk>,
    #[serde(default)]
    network: String,
    #[serde(default)]
    display: String,
    #[serde(default)]
    tpm: bool,
    #[serde(default)]
    secure_boot: bool,
    #[serde(default, rename = "share")]
    shares: Vec<Share>,
    #[serde(default)]
    audio: String,
    #[serde(default = "yes")]
    agent: bool,
    #[serde(default = "yes")]
    usb: bool,
    #[serde(default)]
    clipboard: String,
    #[serde(default)]
    graphics: String,
    #[serde(default)]
    arch: String,
    #[serde(default)]
    resolution: String,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Deserialize, Clone, Default, PartialEq)]
struct Share {
    tag: String,
    path: String,
    #[serde(default)]
    read_only: bool,
}

fn yes() -> bool {
    true
}

/// The "add a shared folder" fields.
#[derive(Default)]
struct NewShare {
    tag: String,
    path: String,
    read_only: bool,
}

#[derive(Deserialize, Clone)]
struct Snapshot {
    name: String,
    created_text: String,
    #[serde(default)]
    parent: String,
    #[serde(default)]
    description: String,
    current: bool,
}

/// Results coming back from background work.
enum Msg {
    Vms(Result<Vec<Vm>, String>),
    Snapshots(String, Result<Vec<Snapshot>, String>),
    /// A command finished: (what it was, its output or error, refresh the
    /// snapshots of this VM afterwards).
    Done(String, Result<String, String>, Option<String>),
    Log(String, String),
}

/// The editable copy of a VM's settings.
#[derive(Clone, PartialEq)]
struct Edit {
    memory_mib: u64,
    cpus: u32,
    cdrom: String,
    network: String,
    display: String,
    vnc: String,
    tpm: bool,
    audio: String,
    agent: bool,
    usb: bool,
    clipboard: String,
    graphics: String,
    /// ARM64 VMs: the screen size the firmware starts in ("" = default).
    resolution: String,
}

/// Screen sizes offered for ARM64 VMs (the firmware's ramfb sizes).
const RESOLUTIONS: &[&str] = &[
    "1024x768",
    "1280x720",
    "1280x800",
    "1280x1024",
    "1366x768",
    "1440x900",
    "1600x900",
    "1680x1050",
    "1920x1080",
    "1920x1200",
    "2560x1440",
    "2560x1600",
];

impl Edit {
    fn from(vm: &Vm) -> Self {
        let (display, vnc) = match vm.display.strip_prefix("vnc:") {
            Some(a) => ("vnc".to_string(), a.to_string()),
            None => (vm.display.clone(), "127.0.0.1:5900".to_string()),
        };
        Self {
            memory_mib: vm.memory_mib,
            cpus: vm.cpus,
            cdrom: vm.cdrom.clone(),
            network: vm.network.clone(),
            display,
            vnc,
            tpm: vm.tpm,
            audio: if vm.audio.is_empty() {
                "host".into()
            } else {
                vm.audio.clone()
            },
            agent: vm.agent,
            usb: vm.usb,
            graphics: if !vm.graphics.is_empty() {
                vm.graphics.clone()
            } else if vm.arch == "arm64" {
                "virtio-gpu".into()
            } else {
                "bochs".into()
            },
            resolution: vm.resolution.clone(),
            clipboard: if vm.clipboard.is_empty() {
                "both".into()
            } else {
                vm.clipboard.clone()
            },
        }
    }

    fn display_setting(&self) -> String {
        if self.display == "vnc" {
            format!("vnc:{}", self.vnc.trim())
        } else {
            self.display.clone()
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Source {
    Iso,
    Import,
    Empty,
}

struct NewVm {
    name: String,
    os: String,
    source: Source,
    path: String,
    disk_size: String,
    memory_mib: u64,
    cpus: u32,
}

impl NewVm {
    fn new() -> Self {
        let mut n = Self {
            name: String::new(),
            os: "linux".into(),
            source: Source::Iso,
            path: String::new(),
            disk_size: "32G".into(),
            memory_mib: 0,
            cpus: 0,
        };
        n.apply_os_defaults();
        n
    }

    /// Matches `innkeep create`'s presets.
    fn apply_os_defaults(&mut self) {
        let (m, c, d) = match self.os.as_str() {
            "windows" | "windows-arm" => (4096, 4, "64G"),
            _ => (2048, 2, "32G"),
        };
        self.memory_mib = m;
        self.cpus = c;
        self.disk_size = d.into();
    }
}

/// An action waiting for the user to confirm it.
struct Confirm {
    title: String,
    text: String,
    button: String,
    args: Vec<String>,
    what: String,
    snapshots_of: Option<String>,
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Settings,
    Snapshots,
    Console,
}

struct App {
    cli: PathBuf,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    ctx: egui::Context,
    vms: Vec<Vm>,
    loaded: bool,
    listing: bool,
    last_refresh: Option<Instant>,
    selected: Option<String>,
    edit: Option<(String, Edit)>,
    snapshots: HashMap<String, Result<Vec<Snapshot>, String>>,
    snap_name: String,
    snap_desc: String,
    new_share: NewShare,
    tab: Tab,
    status: String,
    error: Option<String>,
    busy: usize,
    new_vm: Option<NewVm>,
    confirm: Option<Confirm>,
    logs: HashMap<String, VecDeque<String>>,
    children: HashMap<String, Child>,
    screenshot: Option<Screenshot>,
}

/// `--screenshot FILE`: save the window after it settles, then quit (for
/// CI and documentation).
struct Screenshot {
    path: PathBuf,
    frames: u32,
    requested: bool,
}

/// The `innkeep` program: next to this one, or on the PATH.
fn find_cli() -> PathBuf {
    let name = format!("innkeep{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join(&name)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(name))
}

/// Removes terminal escape sequences and NULs from VM console output.
fn clean(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                if chars.peek() == Some(&'[') {
                    chars.next();
                    for d in chars.by_ref() {
                        if d.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
            }
            '\0' | '\r' => {}
            c => out.push(c),
        }
    }
    out
}

fn run(cli: &PathBuf, args: &[String]) -> Result<String, String> {
    let mut cmd = Command::new(cli);
    cmd.args(args).stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let out = cmd
        .output()
        .map_err(|e| format!("cannot run {}: {e}", cli.display()))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        Err(err.strip_prefix("innkeep: ").unwrap_or(err).to_string())
    }
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, args: Args) -> Self {
        let (tx, rx) = mpsc::channel();
        let mut app = Self {
            cli: find_cli(),
            tx,
            rx,
            ctx: cc.egui_ctx.clone(),
            vms: Vec::new(),
            loaded: false,
            listing: false,
            last_refresh: None,
            selected: args.select,
            edit: None,
            snapshots: HashMap::new(),
            snap_name: String::new(),
            snap_desc: String::new(),
            new_share: NewShare::default(),
            tab: args.tab,
            status: String::new(),
            error: None,
            busy: 0,
            new_vm: args.new_vm.then(NewVm::new),
            confirm: None,
            logs: HashMap::new(),
            children: HashMap::new(),
            screenshot: args.screenshot.map(|path| Screenshot {
                path,
                frames: 0,
                requested: false,
            }),
        };
        if let Some(s) = app.selected.clone() {
            app.load_snapshots(&s);
        }
        app
    }

    /// Runs `innkeep ARGS` in the background.
    fn command(&mut self, what: &str, args: Vec<String>, snapshots_of: Option<String>) {
        self.busy += 1;
        self.status = format!("{what}...");
        self.error = None;
        let (cli, tx, ctx, what) = (
            self.cli.clone(),
            self.tx.clone(),
            self.ctx.clone(),
            what.to_string(),
        );
        std::thread::spawn(move || {
            let r = run(&cli, &args);
            let _ = tx.send(Msg::Done(what, r, snapshots_of));
            ctx.request_repaint();
        });
    }

    fn refresh(&mut self) {
        if self.listing {
            return;
        }
        self.listing = true;
        self.last_refresh = Some(Instant::now());
        let (cli, tx, ctx) = (self.cli.clone(), self.tx.clone(), self.ctx.clone());
        std::thread::spawn(move || {
            let r = run(&cli, &["list".into(), "--json".into()]).and_then(|out| {
                serde_json::from_str::<Vec<Vm>>(&out)
                    .map_err(|e| format!("unexpected output from innkeep list: {e}"))
            });
            let _ = tx.send(Msg::Vms(r));
            ctx.request_repaint();
        });
    }

    fn load_snapshots(&mut self, vm: &str) {
        let (cli, tx, ctx, vm) = (
            self.cli.clone(),
            self.tx.clone(),
            self.ctx.clone(),
            vm.to_string(),
        );
        std::thread::spawn(move || {
            let args = vec![
                "snapshot".into(),
                vm.clone(),
                "list".into(),
                "--json".into(),
            ];
            let r = run(&cli, &args).and_then(|out| {
                serde_json::from_str::<Vec<Snapshot>>(&out).map_err(|e| e.to_string())
            });
            let _ = tx.send(Msg::Snapshots(vm, r));
            ctx.request_repaint();
        });
    }

    fn log(&mut self, vm: &str, line: String) {
        let log = self.logs.entry(vm.to_string()).or_default();
        log.push_back(line);
        while log.len() > LOG_LINES {
            log.pop_front();
        }
    }

    fn start_vm(&mut self, name: &str) {
        let mut cmd = Command::new(&self.cli);
        cmd.args(["start", name])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        match cmd.spawn() {
            Ok(mut child) => {
                self.logs.insert(name.to_string(), VecDeque::new());
                for pipe in [
                    child
                        .stdout
                        .take()
                        .map(|p| Box::new(p) as Box<dyn Read + Send>),
                    child
                        .stderr
                        .take()
                        .map(|p| Box::new(p) as Box<dyn Read + Send>),
                ]
                .into_iter()
                .flatten()
                {
                    let (tx, ctx, vm) = (self.tx.clone(), self.ctx.clone(), name.to_string());
                    std::thread::spawn(move || {
                        let mut r = BufReader::new(pipe);
                        let mut buf = Vec::new();
                        while r
                            .read_until(b'\n', &mut buf)
                            .map(|n| n > 0)
                            .unwrap_or(false)
                        {
                            let line = clean(&String::from_utf8_lossy(&buf));
                            buf.clear();
                            if !line.trim().is_empty() {
                                let _ = tx.send(Msg::Log(vm.clone(), line.trim_end().to_string()));
                                ctx.request_repaint();
                            }
                        }
                    });
                }
                self.children.insert(name.to_string(), child);
                self.status = format!("Started {name}");
                self.error = None;
                self.tab = Tab::Console;
                self.refresh();
            }
            Err(e) => self.error = Some(format!("cannot start {name}: {e}")),
        }
    }

    fn poll(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                Msg::Vms(r) => {
                    self.listing = false;
                    self.loaded = true;
                    match r {
                        Ok(v) => {
                            self.vms = v;
                            if self.selected.is_none() {
                                self.selected = self.vms.first().map(|v| v.name.clone());
                                if let Some(s) = self.selected.clone() {
                                    self.load_snapshots(&s);
                                }
                            }
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                Msg::Snapshots(vm, r) => {
                    self.snapshots.insert(vm, r);
                }
                Msg::Done(what, r, snaps) => {
                    self.busy = self.busy.saturating_sub(1);
                    match r {
                        Ok(_) => self.status = format!("{what}: done"),
                        Err(e) => {
                            self.status.clear();
                            self.error = Some(format!("{what}: {e}"));
                        }
                    }
                    if let Some(vm) = snaps {
                        self.load_snapshots(&vm);
                    }
                    self.edit = None;
                    self.refresh();
                }
                Msg::Log(vm, line) => self.log(&vm, line),
            }
        }
        // Reap VM processes the manager started.
        let mut ended = Vec::new();
        for (name, child) in &mut self.children {
            if let Ok(Some(status)) = child.try_wait() {
                ended.push((name.clone(), status));
            }
        }
        for (name, status) in ended {
            self.children.remove(&name);
            self.log(&name, format!("[manager] VM process ended ({status})"));
            self.refresh();
        }
        if self.last_refresh.is_none_or_elapsed() {
            self.refresh();
        }
    }

    fn selected_vm(&self) -> Option<&Vm> {
        let s = self.selected.as_ref()?;
        self.vms.iter().find(|v| &v.name == s)
    }
}

/// A green (running) or grey (off) dot.
fn status_dot(ui: &mut egui::Ui, running: bool) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
    let color = if running {
        Color32::from_rgb(0x4C, 0xC0, 0x5A)
    } else {
        Color32::from_gray(0x70)
    };
    ui.painter().circle_filled(rect.center(), 5.0, color);
}

trait Elapsed {
    fn is_none_or_elapsed(&self) -> bool;
}

impl Elapsed for Option<Instant> {
    fn is_none_or_elapsed(&self) -> bool {
        self.map_or(true, |t| t.elapsed() >= REFRESH)
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll();
        ctx.request_repaint_after(REFRESH);

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| self.toolbar(ui));
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| self.status_bar(ui));
        egui::SidePanel::left("vms")
            .resizable(true)
            .default_width(220.0)
            .show(ctx, |ui| self.vm_list(ui));
        egui::CentralPanel::default().show(ctx, |ui| self.details(ui));
        self.new_vm_window(ctx);
        self.confirm_window(ctx);
        self.screenshot(ctx);
    }
}

impl App {
    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Innkeep");
            ui.separator();
            if ui.button("➕ New VM").clicked() {
                self.new_vm = Some(NewVm::new());
            }
            let vm = self.selected_vm().cloned();
            let (sel, running) = (vm.is_some(), vm.as_ref().is_some_and(|v| v.running));
            if ui
                .add_enabled(sel && !running, egui::Button::new("▶ Start"))
                .clicked()
            {
                if let Some(v) = &vm {
                    self.start_vm(&v.name);
                }
            }
            if ui
                .add_enabled(running, egui::Button::new("Shut down"))
                .on_hover_text("Press the VM's power button: the guest shuts down cleanly")
                .clicked()
            {
                if let Some(v) = &vm {
                    let args = vec!["stop".into(), v.name.clone(), "--wait".into(), "0".into()];
                    self.command(&format!("Shut down {}", v.name), args, None);
                }
            }
            if ui
                .add_enabled(running, egui::Button::new("Power off"))
                .on_hover_text("Stop the VM at once, like pulling the plug")
                .clicked()
            {
                if let Some(v) = &vm {
                    self.confirm = Some(Confirm {
                        title: "Power off".into(),
                        text: format!(
                            "Power off {} at once? Anything the guest hasn't saved is lost.",
                            v.name
                        ),
                        button: "Power off".into(),
                        args: vec!["stop".into(), v.name.clone(), "--force".into()],
                        what: format!("Power off {}", v.name),
                        snapshots_of: None,
                    });
                }
            }
            if ui
                .add_enabled(sel && !running, egui::Button::new("🗑 Delete"))
                .clicked()
            {
                if let Some(v) = &vm {
                    self.confirm = Some(Confirm {
                        title: "Delete VM".into(),
                        text: format!(
                            "Delete {} and all its files, including its disk and snapshots?\n{}",
                            v.name, v.dir
                        ),
                        button: "Delete".into(),
                        args: vec!["delete".into(), v.name.clone(), "--yes".into()],
                        what: format!("Delete {}", v.name),
                        snapshots_of: None,
                    });
                }
            }
        });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if self.busy > 0 {
                ui.spinner();
            }
            if let Some(e) = &self.error {
                ui.label(RichText::new(e).color(Color32::from_rgb(0xE0, 0x50, 0x50)));
            } else {
                ui.label(&self.status);
            }
        });
    }

    fn vm_list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        if self.vms.is_empty() {
            ui.label(if self.loaded {
                "No VMs yet. Click New VM to make one."
            } else {
                "Loading..."
            });
            return;
        }
        let mut clicked = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            for v in &self.vms {
                let selected = self.selected.as_deref() == Some(&v.name);
                let r = ui
                    .horizontal(|ui| {
                        status_dot(ui, v.running);
                        ui.vertical(|ui| {
                            let r = ui.selectable_label(selected, RichText::new(&v.name).strong());
                            let sub = if v.error.is_some() {
                                "settings unreadable".to_string()
                            } else {
                                format!(
                                    "{} · {} · {} MiB",
                                    if v.running { "running" } else { "off" },
                                    v.os,
                                    v.memory_mib
                                )
                            };
                            ui.label(RichText::new(sub).small().weak());
                            r
                        })
                        .inner
                    })
                    .inner;
                if r.clicked() {
                    clicked = Some(v.name.clone());
                }
                ui.add_space(4.0);
            }
        });
        if let Some(n) = clicked {
            if self.selected.as_ref() != Some(&n) {
                self.edit = None;
                self.load_snapshots(&n);
            }
            self.selected = Some(n);
        }
    }

    fn details(&mut self, ui: &mut egui::Ui) {
        let Some(vm) = self.selected_vm().cloned() else {
            ui.centered_and_justified(|ui| {
                ui.label("Select a VM, or click New VM.");
            });
            return;
        };
        ui.horizontal(|ui| {
            status_dot(ui, vm.running);
            ui.heading(&vm.name);
            let (text, color) = if vm.running {
                ("running", Color32::from_rgb(0x4C, 0xC0, 0x5A))
            } else {
                ("off", Color32::GRAY)
            };
            ui.label(RichText::new(text).color(color));
        });
        if let Some(e) = &vm.error {
            ui.label(RichText::new(e).color(Color32::from_rgb(0xE0, 0x50, 0x50)));
            return;
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.tab, Tab::Settings, "Settings");
            ui.selectable_value(&mut self.tab, Tab::Snapshots, "Snapshots");
            ui.selectable_value(&mut self.tab, Tab::Console, "Console");
        });
        ui.separator();
        match self.tab {
            Tab::Settings => self.settings(ui, &vm),
            Tab::Snapshots => self.snapshots_tab(ui, &vm),
            Tab::Console => self.console(ui, &vm),
        }
    }

    fn settings(&mut self, ui: &mut egui::Ui, vm: &Vm) {
        if self.edit.as_ref().map(|(n, _)| n) != Some(&vm.name) {
            self.edit = Some((vm.name.clone(), Edit::from(vm)));
        }
        let original = Edit::from(vm);
        let Some((_, edit)) = self.edit.as_mut() else {
            return;
        };
        if vm.running {
            ui.label(RichText::new("Shut the VM down to change its settings.").weak());
        }
        ui.add_enabled_ui(!vm.running, |ui| {
            egui::Grid::new("settings")
                .num_columns(2)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Memory");
                    ui.add(
                        egui::DragValue::new(&mut edit.memory_mib)
                            .range(64..=1_048_576)
                            .speed(64)
                            .suffix(" MiB"),
                    );
                    ui.end_row();
                    ui.label("CPUs");
                    ui.add(egui::DragValue::new(&mut edit.cpus).range(1..=64));
                    ui.end_row();
                    ui.label("CD/DVD");
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut edit.cdrom)
                                .hint_text("path to an ISO (empty: no disc)")
                                .desired_width(320.0),
                        );
                        if ui.button("Eject").clicked() {
                            edit.cdrom.clear();
                        }
                    });
                    ui.end_row();
                    ui.label("Network");
                    ui.add(
                        egui::TextEdit::singleline(&mut edit.network)
                            .hint_text("user, user,hostfwd=tcp:2222-:22, tap:NAME or none")
                            .desired_width(320.0),
                    );
                    ui.end_row();
                    ui.label("Display");
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_id_salt("display")
                            .selected_text(match edit.display.as_str() {
                                "window" => "Window",
                                "vnc" => "VNC",
                                _ => "None (headless)",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut edit.display, "window".into(), "Window");
                                ui.selectable_value(&mut edit.display, "vnc".into(), "VNC");
                                ui.selectable_value(
                                    &mut edit.display,
                                    "none".into(),
                                    "None (headless)",
                                );
                            });
                        if edit.display == "vnc" {
                            ui.add(egui::TextEdit::singleline(&mut edit.vnc).desired_width(140.0));
                        }
                    });
                    ui.end_row();
                    ui.label("Graphics");
                    let arm = vm.arch == "arm64";
                    let choices: &[(&str, &str)] = if arm {
                        &[
                            ("ramfb", "ramfb (Windows on Arm)"),
                            ("virtio-gpu", "virtio-gpu (Linux; follows the window size)"),
                            (
                                "virtio-gpu-gl",
                                "virtio-gpu with 3D (Linux guests, Linux hosts)",
                            ),
                        ]
                    } else {
                        &[
                            ("bochs", "Bochs (works with any OS)"),
                            ("virtio-gpu", "virtio-gpu (Linux; Windows with virtio-win)"),
                            (
                                "virtio-gpu-gl",
                                "virtio-gpu with 3D (Linux guests, Linux hosts)",
                            ),
                        ]
                    };
                    egui::ComboBox::from_id_salt("graphics")
                        .selected_text(
                            choices
                                .iter()
                                .find(|(v, _)| *v == edit.graphics)
                                .map_or(edit.graphics.as_str(), |(_, l)| l),
                        )
                        .show_ui(ui, |ui| {
                            for (v, l) in choices {
                                ui.selectable_value(&mut edit.graphics, v.to_string(), *l);
                            }
                        });
                    ui.end_row();
                    if arm {
                        ui.label("Screen size");
                        egui::ComboBox::from_id_salt("resolution")
                            .selected_text(if edit.resolution.is_empty() {
                                "The firmware's default"
                            } else {
                                edit.resolution.as_str()
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut edit.resolution,
                                    String::new(),
                                    "The firmware's default",
                                );
                                for r in RESOLUTIONS {
                                    ui.selectable_value(&mut edit.resolution, r.to_string(), *r);
                                }
                            });
                        ui.end_row();
                    }
                    ui.label("Sound");
                    egui::ComboBox::from_id_salt("audio")
                        .selected_text(match edit.audio.as_str() {
                            "host" => "This computer's speakers".to_string(),
                            "none" => "Off".to_string(),
                            other => other.to_string(),
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut edit.audio,
                                "host".into(),
                                "This computer's speakers",
                            );
                            ui.selectable_value(&mut edit.audio, "none".into(), "Off");
                        });
                    ui.end_row();
                    ui.label("USB");
                    ui.checkbox(
                        &mut edit.usb,
                        "USB 3 controller with a tablet (exact pointer)",
                    );
                    ui.end_row();
                    ui.label("Guest agent");
                    ui.checkbox(
                        &mut edit.agent,
                        "Shared clipboard and screen resizing (run innkeep-agent in the guest)",
                    );
                    ui.end_row();
                    ui.label("Clipboard");
                    ui.add_enabled_ui(edit.agent, |ui| {
                        egui::ComboBox::from_id_salt("clipboard")
                            .selected_text(match edit.clipboard.as_str() {
                                "both" => "Both ways",
                                "host-to-guest" => "Host to guest",
                                "guest-to-host" => "Guest to host",
                                _ => "Off",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut edit.clipboard,
                                    "both".into(),
                                    "Both ways",
                                );
                                ui.selectable_value(
                                    &mut edit.clipboard,
                                    "host-to-guest".into(),
                                    "Host to guest",
                                );
                                ui.selectable_value(
                                    &mut edit.clipboard,
                                    "guest-to-host".into(),
                                    "Guest to host",
                                );
                                ui.selectable_value(&mut edit.clipboard, "off".into(), "Off");
                            });
                    });
                    ui.end_row();
                    ui.label("TPM 2.0");
                    ui.checkbox(&mut edit.tpm, "Enabled (needs swtpm)");
                    ui.end_row();
                    ui.label("Secure Boot");
                    ui.label(if vm.secure_boot {
                        "On (keys enrolled at creation)"
                    } else {
                        "Off"
                    });
                    ui.end_row();
                    ui.label("Disks");
                    ui.vertical(|ui| {
                        for d in &vm.disks {
                            ui.label(format!("{} ({})", d.path, d.bus.to_uppercase()));
                        }
                    });
                    ui.end_row();
                    ui.label("Folder");
                    ui.label(RichText::new(&vm.dir).monospace().small());
                    ui.end_row();
                });
        });
        let edit = edit.clone();
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let changed = edit != original;
            if ui
                .add_enabled(changed && !vm.running, egui::Button::new("Apply"))
                .clicked()
            {
                let mut args = vec!["modify".to_string(), vm.name.clone()];
                if edit.memory_mib != original.memory_mib {
                    args.extend(["--memory-mib".into(), edit.memory_mib.to_string()]);
                }
                if edit.cpus != original.cpus {
                    args.extend(["--cpus".into(), edit.cpus.to_string()]);
                }
                if edit.cdrom != original.cdrom {
                    if edit.cdrom.trim().is_empty() {
                        args.push("--eject".into());
                    } else {
                        args.extend(["--cdrom".into(), edit.cdrom.trim().to_string()]);
                    }
                }
                if edit.network != original.network {
                    args.extend(["--net".into(), edit.network.trim().to_string()]);
                }
                if edit.display_setting() != original.display_setting() {
                    args.extend(["--display".into(), edit.display_setting()]);
                }
                if edit.graphics != original.graphics {
                    args.extend(["--graphics".into(), edit.graphics.clone()]);
                }
                if edit.resolution != original.resolution {
                    let r = if edit.resolution.is_empty() {
                        "default".to_string()
                    } else {
                        edit.resolution.clone()
                    };
                    args.extend(["--resolution".into(), r]);
                }
                if edit.usb != original.usb {
                    args.extend(["--usb".into(), if edit.usb { "on" } else { "off" }.into()]);
                }
                if edit.agent != original.agent {
                    args.extend([
                        "--agent".into(),
                        if edit.agent { "on" } else { "off" }.into(),
                    ]);
                }
                if edit.clipboard != original.clipboard {
                    args.extend(["--clipboard".into(), edit.clipboard.clone()]);
                }
                if edit.audio != original.audio {
                    args.extend(["--audio".into(), edit.audio.clone()]);
                }
                if edit.tpm != original.tpm {
                    args.extend(["--tpm".into(), if edit.tpm { "on" } else { "off" }.into()]);
                }
                self.command(&format!("Change settings of {}", vm.name), args, None);
            }
            if ui
                .add_enabled(changed, egui::Button::new("Undo changes"))
                .clicked()
            {
                self.edit = None;
            }
        });
        ui.add_space(12.0);
        ui.separator();
        self.shares(ui, vm);
    }

    fn shares(&mut self, ui: &mut egui::Ui, vm: &Vm) {
        ui.label(RichText::new("Shared folders").strong());
        ui.label(
            RichText::new("In a Linux guest: sudo mount -t virtiofs TAG /mnt. Windows guests need the virtio-win virtiofs driver and WinFsp.")
                .small()
                .weak(),
        );
        ui.add_enabled_ui(!vm.running, |ui| {
            let mut remove = None;
            for sh in &vm.shares {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&sh.tag).monospace());
                    ui.label("=");
                    ui.label(&sh.path);
                    if sh.read_only {
                        ui.label(RichText::new("read-only").weak());
                    }
                    if ui.small_button("Remove").clicked() {
                        remove = Some(sh.tag.clone());
                    }
                });
            }
            if let Some(tag) = remove {
                let args = vec![
                    "modify".into(),
                    vm.name.clone(),
                    "--unshare".into(),
                    tag.clone(),
                ];
                self.command(&format!("Stop sharing {tag}"), args, None);
            }
            ui.horizontal(|ui| {
                let n = &mut self.new_share;
                ui.add(
                    egui::TextEdit::singleline(&mut n.tag)
                        .hint_text("tag")
                        .desired_width(90.0),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut n.path)
                        .hint_text("host folder (full path)")
                        .desired_width(260.0),
                );
                ui.checkbox(&mut n.read_only, "read-only");
                let ready = !n.tag.trim().is_empty() && !n.path.trim().is_empty();
                if ui.add_enabled(ready, egui::Button::new("Add")).clicked() {
                    let spec = format!(
                        "{}={}{}",
                        n.tag.trim(),
                        n.path.trim(),
                        if n.read_only { ",ro" } else { "" }
                    );
                    let what = format!("Share {}", n.tag.trim());
                    self.new_share = NewShare::default();
                    let args = vec!["modify".into(), vm.name.clone(), "--share".into(), spec];
                    self.command(&what, args, None);
                }
            });
        });
    }

    fn snapshots_tab(&mut self, ui: &mut egui::Ui, vm: &Vm) {
        if vm.running {
            ui.label(RichText::new("Shut the VM down to take or restore snapshots.").weak());
        }
        ui.add_enabled_ui(!vm.running, |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.snap_name)
                        .hint_text("name")
                        .desired_width(140.0),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.snap_desc)
                        .hint_text("description (optional)")
                        .desired_width(260.0),
                );
                let name = self.snap_name.trim().to_string();
                if ui
                    .add_enabled(!name.is_empty(), egui::Button::new("Take snapshot"))
                    .clicked()
                {
                    let mut args = vec!["snapshot".into(), vm.name.clone(), "take".into(), name.clone()];
                    if !self.snap_desc.trim().is_empty() {
                        args.extend(["--description".into(), self.snap_desc.trim().to_string()]);
                    }
                    self.command(&format!("Take snapshot {name}"), args, Some(vm.name.clone()));
                    self.snap_name.clear();
                    self.snap_desc.clear();
                }
            });
            ui.add_space(8.0);
            let list = self.snapshots.get(&vm.name).cloned();
            match list {
                None => {
                    ui.spinner();
                }
                Some(Err(e)) => {
                    ui.label(RichText::new(e).color(Color32::from_rgb(0xE0, 0x50, 0x50)));
                }
                Some(Ok(snaps)) if snaps.is_empty() => {
                    ui.label("No snapshots yet. A snapshot saves the VM's disks and settings so you can come back to them.");
                }
                Some(Ok(snaps)) => {
                    egui::Grid::new("snapshots")
                        .num_columns(5)
                        .striped(true)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(RichText::new("Name").strong());
                            ui.label(RichText::new("Taken").strong());
                            ui.label(RichText::new("After").strong());
                            ui.label(RichText::new("Description").strong());
                            ui.label("");
                            ui.end_row();
                            for s in &snaps {
                                let name = if s.current {
                                    RichText::new(format!("▶ {}", s.name)).strong()
                                } else {
                                    RichText::new(&s.name)
                                };
                                ui.label(name).on_hover_text(if s.current {
                                    "The VM is running from this snapshot"
                                } else {
                                    ""
                                });
                                ui.label(&s.created_text);
                                ui.label(&s.parent);
                                ui.label(&s.description);
                                ui.horizontal(|ui| {
                                    if ui.button("Restore").clicked() {
                                        self.confirm = Some(Confirm {
                                            title: "Restore snapshot".into(),
                                            text: format!(
                                                "Go back to snapshot {}? Changes made since the last snapshot are discarded.",
                                                s.name
                                            ),
                                            button: "Restore".into(),
                                            args: vec![
                                                "snapshot".into(),
                                                vm.name.clone(),
                                                "revert".into(),
                                                s.name.clone(),
                                                "--yes".into(),
                                            ],
                                            what: format!("Restore snapshot {}", s.name),
                                            snapshots_of: Some(vm.name.clone()),
                                        });
                                    }
                                    if ui.button("Delete").clicked() {
                                        self.confirm = Some(Confirm {
                                            title: "Delete snapshot".into(),
                                            text: format!(
                                                "Delete snapshot {}? Later snapshots and the current state keep working.",
                                                s.name
                                            ),
                                            button: "Delete".into(),
                                            args: vec![
                                                "snapshot".into(),
                                                vm.name.clone(),
                                                "delete".into(),
                                                s.name.clone(),
                                            ],
                                            what: format!("Delete snapshot {}", s.name),
                                            snapshots_of: Some(vm.name.clone()),
                                        });
                                    }
                                });
                                ui.end_row();
                            }
                        });
                }
            }
        });
    }

    fn console(&mut self, ui: &mut egui::Ui, vm: &Vm) {
        let empty = VecDeque::new();
        let log = self.logs.get(&vm.name).unwrap_or(&empty);
        if log.is_empty() {
            ui.label(if vm.running && !self.children.contains_key(&vm.name) {
                "This VM was started outside the manager; its console isn't shown here."
            } else {
                "The VM's serial console and messages appear here once it's started from the manager."
            });
            return;
        }
        egui::ScrollArea::both()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for line in log {
                    ui.label(RichText::new(line).monospace());
                }
            });
    }

    fn new_vm_window(&mut self, ctx: &egui::Context) {
        let Some(n) = self.new_vm.as_mut() else {
            return;
        };
        let mut open = true;
        let mut create = None;
        egui::Window::new("New VM")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                egui::Grid::new("new-vm")
                    .num_columns(2)
                    .spacing([16.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("Name");
                        ui.add(egui::TextEdit::singleline(&mut n.name).hint_text("e.g. ubuntu"));
                        ui.end_row();
                        ui.label("Operating system");
                        let before = n.os.clone();
                        egui::ComboBox::from_id_salt("os")
                            .selected_text(match n.os.as_str() {
                                "windows" => "Windows 10/11",
                                "linux" => "Linux",
                                "windows-arm" => "Windows 11 on Arm (emulated)",
                                "linux-arm" => "Linux on ARM64 (emulated)",
                                _ => "Other",
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut n.os, "linux".into(), "Linux");
                                ui.selectable_value(&mut n.os, "windows".into(), "Windows 10/11");
                                ui.selectable_value(&mut n.os, "other".into(), "Other");
                                ui.selectable_value(
                                    &mut n.os,
                                    "windows-arm".into(),
                                    "Windows 11 on Arm (emulated)",
                                );
                                ui.selectable_value(
                                    &mut n.os,
                                    "linux-arm".into(),
                                    "Linux on ARM64 (emulated)",
                                );
                            });
                        if n.os != before {
                            n.apply_os_defaults();
                        }
                        ui.end_row();
                        ui.label("Start from");
                        ui.vertical(|ui| {
                            ui.radio_value(&mut n.source, Source::Iso, "An installer ISO");
                            ui.radio_value(&mut n.source, Source::Import, "A disk image (raw or qcow2)");
                            ui.radio_value(&mut n.source, Source::Empty, "An empty disk");
                        });
                        ui.end_row();
                        if n.source != Source::Empty {
                            ui.label(if n.source == Source::Iso { "ISO file" } else { "Disk image" });
                            ui.add(
                                egui::TextEdit::singleline(&mut n.path)
                                    .hint_text("full path")
                                    .desired_width(320.0),
                            );
                            ui.end_row();
                        }
                        ui.label("Disk size");
                        ui.add(
                            egui::TextEdit::singleline(&mut n.disk_size)
                                .desired_width(80.0)
                                .hint_text("32G"),
                        );
                        ui.end_row();
                        ui.label("Memory");
                        ui.add(
                            egui::DragValue::new(&mut n.memory_mib)
                                .range(64..=1_048_576)
                                .speed(64)
                                .suffix(" MiB"),
                        );
                        ui.end_row();
                        ui.label("CPUs");
                        ui.add(egui::DragValue::new(&mut n.cpus).range(1..=64));
                        ui.end_row();
                    });
                ui.label(
                    RichText::new(match n.os.as_str() {
                        "windows" => "Windows gets a SATA disk, a TPM 2.0 and Secure Boot, as Windows 11 requires.",
                        "linux" => "Linux gets a virtio disk and Secure Boot.",
                        "windows-arm" => "An emulated ARM64 PC: NVMe disk, USB CD drive and network adapter, TPM 2.0 and Secure Boot. Every instruction is emulated, so it's slow: installing takes hours.",
                        "linux-arm" => "An emulated ARM64 PC with a virtio disk. Every instruction is emulated, so it's much slower than an x86 VM.",
                        _ => "Other systems get a SATA disk without Secure Boot.",
                    })
                    .small()
                    .weak(),
                );
                ui.add_space(8.0);
                let ready = !n.name.trim().is_empty()
                    && (n.source == Source::Empty || !n.path.trim().is_empty());
                if ui.add_enabled(ready, egui::Button::new("Create")).clicked() {
                    let mut args = vec![
                        "create".to_string(),
                        n.name.trim().to_string(),
                        "--os".into(),
                        n.os.clone(),
                        "--memory-mib".into(),
                        n.memory_mib.to_string(),
                        "--cpus".into(),
                        n.cpus.to_string(),
                    ];
                    if !n.disk_size.trim().is_empty() {
                        args.extend(["--disk-size".into(), n.disk_size.trim().to_string()]);
                    }
                    match n.source {
                        Source::Iso => args.extend(["--iso".into(), n.path.trim().to_string()]),
                        Source::Import => args.extend(["--import".into(), n.path.trim().to_string()]),
                        Source::Empty => {}
                    }
                    create = Some((n.name.trim().to_string(), args));
                }
            });
        if let Some((name, args)) = create {
            self.command(&format!("Create {name}"), args, None);
            self.selected = Some(name);
            self.tab = Tab::Settings;
            self.new_vm = None;
        } else if !open {
            self.new_vm = None;
        }
    }

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let Some(c) = &self.confirm else {
            return;
        };
        let mut decision = None;
        egui::Window::new(&c.title)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(&c.text);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(&c.button).clicked() {
                        decision = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        decision = Some(false);
                    }
                });
            });
        match decision {
            Some(true) => {
                let c = self.confirm.take().expect("checked above");
                self.command(&c.what, c.args, c.snapshots_of);
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }

    fn screenshot(&mut self, ctx: &egui::Context) {
        let Some(s) = self.screenshot.as_mut() else {
            return;
        };
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = image {
            let mut ppm = format!("P6\n{} {}\n255\n", image.size[0], image.size[1]).into_bytes();
            for p in &image.pixels {
                ppm.extend_from_slice(&[p.r(), p.g(), p.b()]);
            }
            if let Err(e) = std::fs::write(&s.path, ppm) {
                eprintln!("innkeep-manager: {}: {e}", s.path.display());
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        s.frames += 1;
        // Wait for the VM list (and snapshots) to load and the layout to settle.
        if !s.requested && self.loaded && s.frames > 20 {
            s.requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        }
        ctx.request_repaint();
    }
}

/// Command-line options (mostly for screenshots in CI and docs).
struct Args {
    screenshot: Option<PathBuf>,
    select: Option<String>,
    tab: Tab,
    new_vm: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        screenshot: None,
        select: None,
        tab: Tab::Settings,
        new_vm: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--screenshot" => a.screenshot = Some(it.next().ok_or("--screenshot FILE")?.into()),
            "--select" => a.select = Some(it.next().ok_or("--select VM")?),
            "--tab" => {
                a.tab = match it.next().as_deref() {
                    Some("settings") => Tab::Settings,
                    Some("snapshots") => Tab::Snapshots,
                    Some("console") => Tab::Console,
                    _ => return Err("--tab settings|snapshots|console".into()),
                }
            }
            "--new-vm" => a.new_vm = true,
            "--version" => {
                println!("innkeep-manager {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-h" | "--help" => {
                println!(
                    "innkeep-manager: create, start, stop and snapshot Innkeep VMs\n\n\
                     Options:\n  --select VM         select this VM\n  --tab TAB           settings, snapshots or console\n  \
                     --new-vm            open the New VM window\n  --screenshot FILE   save the window as a PPM image and quit"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(a)
}

fn main() -> std::process::ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("innkeep-manager: {e}");
            return std::process::ExitCode::from(2);
        }
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Innkeep")
            .with_inner_size([960.0, 600.0])
            .with_min_inner_size([640.0, 400.0]),
        ..Default::default()
    };
    // Window libraries panic when a system library is missing (e.g.
    // libxkbcommon-x11 on Linux): report that plainly.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // The main thread's panics are reported below; others as usual.
        if std::thread::current().name() != Some("main") {
            default_hook(info);
        }
    }));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        eframe::run_native(
            "Innkeep",
            options,
            Box::new(|cc| Ok(Box::new(App::new(cc, args)))),
        )
        .map_err(|e| e.to_string())
    }))
    .unwrap_or_else(|panic| {
        Err(panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_else(|| "unknown error".into()))
    });
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("innkeep-manager: cannot open the window: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn console_lines_lose_escape_codes() {
        assert_eq!(clean("\x1b[0;32mOK\x1b[0m done\r\0"), "OK done");
    }

    #[test]
    fn vm_json_parses() {
        let j = r#"[{"cdrom":"","cpus":2,"dir":"/x","disk":[{"bus":"sata","path":"disk.qcow2"}],"display":"vnc:127.0.0.1:5901","firmware":"","memory_mib":2048,"name":"t","network":"user","os":"other","running":false,"secure_boot":false,"tpm":false}]"#;
        let v: Vec<Vm> = serde_json::from_str(j).unwrap();
        assert_eq!(v[0].disks[0].bus, "sata");
        let e = Edit::from(&v[0]);
        assert_eq!(
            (e.display.as_str(), e.vnc.as_str()),
            ("vnc", "127.0.0.1:5901")
        );
        assert_eq!(e.display_setting(), "vnc:127.0.0.1:5901");
    }
}
