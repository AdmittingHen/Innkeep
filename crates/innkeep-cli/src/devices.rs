// SPDX-License-Identifier: GPL-2.0-or-later
//! Builds a VM's virtio devices on either transport:
//! - PCI (default): devices on a PCI bus with MSI-X, like other hypervisors;
//! - MMIO: devices at fixed addresses, announced on the kernel command line.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use clap::ValueEnum;
use innkeep_core::devices::I8042;
use innkeep_core::input::InputSink;
use innkeep_core::pci::{self, PciBus, VirtioPci};
use innkeep_core::storage::{self, Ahci, Drive};
use innkeep_core::virtio::{self, NetBackend, VirtioBlock, VirtioInput, VirtioMmio, VirtioNet};
use innkeep_core::{GuestMemory, IrqLine, MmioBus, PioBus, Shared};

/// Guest-physical base of the first virtio-mmio device.
const VIRTIO_MMIO_BASE: u64 = 0xF000_0000;
/// ISA interrupt lines free for virtio-mmio devices on a PC.
const VIRTIO_MMIO_IRQS: [u32; 9] = [5, 6, 7, 9, 10, 11, 12, 14, 15];

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Transport {
    /// Virtio devices on a PCI bus (with MSI-X interrupts).
    Pci,
    /// Virtio devices at fixed MMIO addresses, listed on the kernel command line.
    Mmio,
}

/// Where the display's video memory starts until the guest moves it
/// (16 MiB aligned, inside the PCI window, clear of the per-slot windows).
const DISPLAY_VRAM_ADDR: u64 = 0xE000_0000;

/// Something to start once the VM is about to run (e.g. a receive thread).
pub type Starter = Box<dyn FnOnce() + Send>;

/// Hands one received frame to the guest's network device.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
type Deliver = Box<dyn FnMut(&[u8]) + Send>;

/// Runs an update on a virtio input device and delivers the resulting
/// events. Returns false (doing nothing) while the guest has no driver
/// running for the device.
pub type InputFeed = Arc<dyn Fn(&dyn Fn(&mut VirtioInput)) -> bool + Send + Sync>;

struct TabletInput(InputFeed);

impl InputSink for TabletInput {
    fn pointer(&self, x: u32, y: u32, width: u32, height: u32, buttons: u8) {
        (self.0)(&|t: &mut VirtioInput| t.pointer(x, y, width, height, buttons));
    }
    fn wheel(&self, steps: i32) {
        (self.0)(&|t: &mut VirtioInput| t.wheel(steps));
    }
}

/// Sends keys to the virtio keyboard while a guest driver runs it (UEFI
/// firmware, Linux with `virtio_input`), and to the PS/2 keyboard otherwise
/// (Windows, early boot). Only one of them gets each key, so the guest
/// never sees it twice; a key's release goes where its press went.
pub struct KeyboardRouter {
    virtio: InputFeed,
    ps2: Arc<Mutex<I8042>>,
    pressed_on_virtio: Mutex<HashMap<u16, bool>>,
}

impl KeyboardRouter {
    pub fn new(virtio: InputFeed, ps2: Arc<Mutex<I8042>>) -> Self {
        Self {
            virtio,
            ps2,
            pressed_on_virtio: Mutex::new(HashMap::new()),
        }
    }
}

impl InputSink for KeyboardRouter {
    fn key(&self, key: u16, down: bool) {
        let mut pressed = self.pressed_on_virtio.lock().expect("router lock");
        let use_virtio = if down {
            let delivered = (self.virtio)(&|k: &mut VirtioInput| k.key(key, true));
            pressed.insert(key, delivered);
            delivered
        } else {
            match pressed.remove(&key) {
                Some(true) => (self.virtio)(&|k: &mut VirtioInput| k.key(key, false)),
                Some(false) => false,
                None => (self.virtio)(&|k: &mut VirtioInput| k.key(key, false)),
            }
        };
        if !use_virtio {
            self.ps2.lock().expect("i8042 lock").key(key, down);
        }
    }
}

/// Sends bytes to a guest's console port.
pub type PortSender = Arc<dyn Fn(&[u8]) -> bool + Send + Sync>;

pub struct DeviceSetup {
    transport: Transport,
    pub memory: Arc<GuestMemory>,
    irq: Arc<dyn IrqLine>,
    pub mmio: MmioBus,
    pci: Arc<Mutex<PciBus>>,
    mmio_used: usize,
    /// Arguments to append to the kernel command line.
    pub cmdline: String,
    pub starters: Vec<Starter>,
}

impl DeviceSetup {
    pub fn new(transport: Transport, memory: Arc<GuestMemory>, irq: Arc<dyn IrqLine>) -> Self {
        Self {
            transport,
            memory,
            irq,
            mmio: MmioBus::new(),
            pci: Arc::new(Mutex::new(PciBus::new())),
            mmio_used: 0,
            cmdline: String::new(),
            starters: Vec::new(),
        }
    }

    pub fn uses_pci(&self) -> bool {
        self.transport == Transport::Pci
    }

    fn next_mmio_slot(&mut self) -> Result<(u64, u32), String> {
        let i = self.mmio_used;
        let irq = *VIRTIO_MMIO_IRQS
            .get(i)
            .ok_or("too many virtio-mmio devices (at most 9)")?;
        self.mmio_used += 1;
        let base = VIRTIO_MMIO_BASE + i as u64 * virtio::MMIO_REGION_SIZE;
        self.cmdline.push(' ');
        self.cmdline.push_str(&virtio::cmdline_entry(base, irq));
        Ok((base, irq))
    }

    fn next_pci_slot(&self) -> Result<usize, String> {
        let slot = self
            .pci
            .lock()
            .expect("pci lock")
            .next_slot()
            .ok_or("no free PCI slots")?;
        Ok(slot)
    }

    pub fn add_disk(&mut self, disk: VirtioBlock) -> Result<(), String> {
        self.add_virtio(disk)
    }

    /// Adds a virtio device that needs no host-side feeding.
    pub fn add_virtio(&mut self, disk: impl virtio::VirtioDevice + 'static) -> Result<(), String> {
        match self.transport {
            Transport::Mmio => {
                let (base, irq) = self.next_mmio_slot()?;
                let dev = VirtioMmio::new(disk, Arc::clone(&self.memory))
                    .with_irq(Arc::clone(&self.irq), irq);
                self.mmio
                    .insert(base, virtio::MMIO_REGION_SIZE, Box::new(dev));
            }
            Transport::Pci => {
                let slot = self.next_pci_slot()?;
                let dev = VirtioPci::new(
                    disk,
                    Arc::clone(&self.memory),
                    Arc::clone(&self.irq),
                    PciBus::slot_window(slot),
                    PciBus::intx_irq(slot),
                );
                self.pci
                    .lock()
                    .expect("pci lock")
                    .insert(slot, Box::new(dev));
            }
        }
        Ok(())
    }

    // Networking backends exist only on Linux hosts so far.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    /// Adds a network device. `recv` blocks until a frame arrives from the
    /// host side and returns its length.
    pub fn add_net(
        &mut self,
        mac: [u8; 6],
        backend: Box<dyn NetBackend>,
        mut recv: impl FnMut(&mut [u8]) -> std::io::Result<usize> + Send + 'static,
    ) -> Result<(), String> {
        let net = VirtioNet::new(mac, backend);
        let deliver: Deliver = match self.transport {
            Transport::Mmio => {
                let (base, irq) = self.next_mmio_slot()?;
                let (dev, shared) = Shared::new(
                    VirtioMmio::new(net, Arc::clone(&self.memory))
                        .with_irq(Arc::clone(&self.irq), irq),
                );
                self.mmio
                    .insert(base, virtio::MMIO_REGION_SIZE, Box::new(dev));
                Box::new(move |frame: &[u8]| {
                    let mut t = shared.lock().expect("net lock poisoned");
                    if t.driver_ready() {
                        t.with_queues(|n, q, m| n.receive(q, m, frame));
                    }
                })
            }
            Transport::Pci => {
                let slot = self.next_pci_slot()?;
                let dev = VirtioPci::new(
                    net,
                    Arc::clone(&self.memory),
                    Arc::clone(&self.irq),
                    PciBus::slot_window(slot),
                    PciBus::intx_irq(slot),
                );
                self.pci
                    .lock()
                    .expect("pci lock")
                    .insert(slot, Box::new(dev));
                let bus = Arc::clone(&self.pci);
                Box::new(move |frame: &[u8]| {
                    let mut bus = bus.lock().expect("pci lock poisoned");
                    if let Some(dev) = bus.device_mut::<VirtioPci<VirtioNet>>(slot) {
                        if dev.driver_ready() {
                            dev.with_queues(0, |n, q, m| n.receive(q, m, frame));
                        }
                    }
                })
            }
        };
        let mut deliver = deliver;
        self.starters.push(Box::new(move || {
            std::thread::Builder::new()
                .name("net-rx".into())
                .spawn(move || {
                    let mut buf = vec![0u8; 65_536];
                    while let Ok(n) = recv(&mut buf) {
                        deliver(&buf[..n]);
                    }
                })
                .expect("spawn network thread");
        }));
        Ok(())
    }

    /// Adds a SATA (AHCI) controller holding `drives`.
    /// Adds a virtio-console port called `name`. Returns a function that
    /// sends bytes to the guest (false while the driver isn't ready) and
    /// the receiver of what the guest does with the port.
    pub fn add_console_port(
        &mut self,
        name: &str,
    ) -> Result<(PortSender, std::sync::mpsc::Receiver<virtio::PortEvent>), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let dev = virtio::VirtioConsole::new(name, tx);
        let send: PortSender = match self.transport {
            Transport::Mmio => {
                let (base, irq) = self.next_mmio_slot()?;
                let (dev, shared) = Shared::new(
                    VirtioMmio::new(dev, Arc::clone(&self.memory))
                        .with_irq(Arc::clone(&self.irq), irq),
                );
                self.mmio
                    .insert(base, virtio::MMIO_REGION_SIZE, Box::new(dev));
                Arc::new(move |data: &[u8]| {
                    let mut d = shared.lock().expect("console lock poisoned");
                    if !d.driver_ready() {
                        return false;
                    }
                    d.with_queues(|c, q, m| {
                        c.push(data);
                        c.flush(q, m)
                    });
                    true
                })
            }
            Transport::Pci => {
                let slot = self.next_pci_slot()?;
                let dev = VirtioPci::new(
                    dev,
                    Arc::clone(&self.memory),
                    Arc::clone(&self.irq),
                    PciBus::slot_window(slot),
                    PciBus::intx_irq(slot),
                );
                self.pci
                    .lock()
                    .expect("pci lock")
                    .insert(slot, Box::new(dev));
                let bus = Arc::clone(&self.pci);
                Arc::new(move |data: &[u8]| {
                    let mut bus = bus.lock().expect("pci lock poisoned");
                    let Some(d) = bus.device_mut::<VirtioPci<virtio::VirtioConsole>>(slot) else {
                        return false;
                    };
                    if !d.driver_ready() {
                        return false;
                    }
                    d.with_queues(0, |c, q, m| {
                        c.push(data);
                        c.flush(q, m)
                    });
                    true
                })
            }
        };
        Ok((send, rx))
    }

    /// Adds an HD Audio controller playing into `sink`.
    pub fn add_sound(
        &mut self,
        sink: Box<dyn innkeep_core::audio::AudioSink>,
    ) -> Result<(), String> {
        if !self.uses_pci() {
            return Err("sound needs PCI devices (drop --virtio mmio)".into());
        }
        let slot = self.next_pci_slot()?;
        let hda = innkeep_core::audio::Hda::new(
            Arc::clone(&self.memory),
            Arc::clone(&self.irq),
            PciBus::slot_window(slot),
            PciBus::intx_irq(slot),
            sink,
        );
        self.pci
            .lock()
            .expect("pci lock")
            .insert(slot, Box::new(hda));
        Ok(())
    }

    /// Adds a USB 3 controller with these devices plugged in; returns
    /// (port, device name) for each.
    pub fn add_usb(
        &mut self,
        usb: Vec<Box<dyn innkeep_core::usb::UsbDevice>>,
    ) -> Result<Vec<(usize, String)>, String> {
        if !self.uses_pci() {
            return Err("USB needs PCI devices (drop --virtio mmio)".into());
        }
        let slot = self.next_pci_slot()?;
        let mut xhci = innkeep_core::usb::xhci::Xhci::new(
            Arc::clone(&self.memory),
            Arc::clone(&self.irq),
            PciBus::slot_window(slot),
            PciBus::intx_irq(slot),
        );
        let mut ports = Vec::new();
        for dev in usb {
            let name = dev.name();
            let port = xhci
                .attach(dev)
                .ok_or_else(|| format!("no free USB port for the {name}"))?;
            ports.push((port, name));
        }
        self.pci
            .lock()
            .expect("pci lock")
            .insert(slot, Box::new(xhci));
        Ok(ports)
    }

    pub fn add_ahci(&mut self, drives: Vec<Drive>) -> Result<(), String> {
        if !self.uses_pci() {
            return Err("SATA drives need PCI devices (drop --virtio mmio)".into());
        }
        if drives.len() > storage::ahci::MAX_PORTS {
            return Err(format!(
                "at most {} SATA drives (disks and CD/DVD drives together)",
                storage::ahci::MAX_PORTS
            ));
        }
        let slot = self.next_pci_slot()?;
        let intx = PciBus::intx_irq(slot).ok_or("no interrupt line for the SATA controller")?;
        let mut ahci = Ahci::new(
            Arc::clone(&self.memory),
            Arc::clone(&self.irq),
            PciBus::slot_window(slot),
            intx,
        );
        for d in drives {
            ahci.attach(d);
        }
        self.pci
            .lock()
            .expect("pci lock")
            .insert(slot, Box::new(ahci));
        Ok(())
    }

    /// Adds an NVMe controller with `disk` as its namespace.
    pub fn add_nvme(
        &mut self,
        disk: Box<dyn innkeep_core::disk::DiskImage>,
        serial: &str,
    ) -> Result<(), String> {
        if !self.uses_pci() {
            return Err("NVMe disks need PCI devices (drop --virtio mmio)".into());
        }
        let slot = self.next_pci_slot()?;
        let intx = PciBus::intx_irq(slot);
        let nvme = storage::Nvme::new(
            Arc::clone(&self.memory),
            Arc::clone(&self.irq),
            PciBus::slot_window(slot),
            intx,
            disk,
            serial,
        );
        self.pci
            .lock()
            .expect("pci lock")
            .insert(slot, Box::new(nvme));
        Ok(())
    }

    /// Adds a virtio tablet (absolute pointer) and returns the handle that
    /// feeds it host pointer events.
    pub fn add_tablet(&mut self) -> Result<Arc<dyn InputSink>, String> {
        let feed = self.add_input_device(VirtioInput::new())?;
        Ok(Arc::new(TabletInput(feed)))
    }

    /// Adds a virtio keyboard and returns the handle that feeds it keys.
    pub fn add_virtio_keyboard(&mut self) -> Result<InputFeed, String> {
        self.add_input_device(VirtioInput::keyboard())
    }

    fn add_input_device(&mut self, tablet: VirtioInput) -> Result<InputFeed, String> {
        let feed: InputFeed = match self.transport {
            Transport::Mmio => {
                let (base, irq) = self.next_mmio_slot()?;
                let (dev, shared) = Shared::new(
                    VirtioMmio::new(tablet, Arc::clone(&self.memory))
                        .with_irq(Arc::clone(&self.irq), irq),
                );
                self.mmio
                    .insert(base, virtio::MMIO_REGION_SIZE, Box::new(dev));
                Arc::new(move |f: &dyn Fn(&mut VirtioInput)| {
                    let mut t = shared.lock().expect("input lock poisoned");
                    if !t.driver_ready() {
                        return false;
                    }
                    t.with_queues(|d, q, m| {
                        f(d);
                        d.flush(q, m)
                    });
                    true
                })
            }
            Transport::Pci => {
                let slot = self.next_pci_slot()?;
                let dev = VirtioPci::new(
                    tablet,
                    Arc::clone(&self.memory),
                    Arc::clone(&self.irq),
                    PciBus::slot_window(slot),
                    PciBus::intx_irq(slot),
                );
                self.pci
                    .lock()
                    .expect("pci lock")
                    .insert(slot, Box::new(dev));
                let bus = Arc::clone(&self.pci);
                Arc::new(move |f: &dyn Fn(&mut VirtioInput)| {
                    let mut bus = bus.lock().expect("pci lock poisoned");
                    let Some(dev) = bus.device_mut::<VirtioPci<VirtioInput>>(slot) else {
                        return false;
                    };
                    if !dev.driver_ready() {
                        return false;
                    }
                    dev.with_queues(0, |d, q, m| {
                        f(d);
                        d.flush(q, m)
                    });
                    true
                })
            }
        };
        Ok(feed)
    }

    /// Adds a Bochs display adapter showing `display`.
    /// Adds a virtio-gpu display drawing into `display`, whose resize
    /// requests (from the window) reach the guest as display changes.
    /// Adds virtio-gpu; with `gl`, 3D through virglrenderer.
    pub fn add_gpu(
        &mut self,
        display: innkeep_core::display::Display,
        gl: bool,
    ) -> Result<(), String> {
        use innkeep_core::display::VirtioGpu;
        let gpu = if gl {
            #[cfg(target_os = "linux")]
            {
                let virgl = innkeep_core::display::virgl::Virgl::start()?;
                let gpu = VirtioGpu::with_virgl(display.clone(), virgl);
                eprintln!("[innkeep] virtio-gpu: 3D through virglrenderer");
                gpu
            }
            #[cfg(not(target_os = "linux"))]
            return Err("3D (virtio-gpu-gl) works on Linux hosts only so far".into());
        } else {
            VirtioGpu::new(display.clone())
        };
        match self.transport {
            Transport::Mmio => {
                let (base, irq) = self.next_mmio_slot()?;
                let (dev, shared) = Shared::new(
                    VirtioMmio::new(gpu, Arc::clone(&self.memory))
                        .with_irq(Arc::clone(&self.irq), irq),
                );
                self.mmio
                    .insert(base, virtio::MMIO_REGION_SIZE, Box::new(dev));
                display.set_resize_hook(Arc::new(move || {
                    let mut d = shared.lock().expect("gpu lock poisoned");
                    if d.device.take_resize() {
                        d.config_changed();
                    }
                }));
            }
            Transport::Pci => {
                let slot = self.next_pci_slot()?;
                let dev = VirtioPci::new(
                    gpu,
                    Arc::clone(&self.memory),
                    Arc::clone(&self.irq),
                    PciBus::slot_window(slot),
                    PciBus::intx_irq(slot),
                );
                self.pci
                    .lock()
                    .expect("pci lock")
                    .insert(slot, Box::new(dev));
                let bus = Arc::clone(&self.pci);
                display.set_resize_hook(Arc::new(move || {
                    let mut bus = bus.lock().expect("pci lock poisoned");
                    if let Some(d) = bus.device_mut::<VirtioPci<VirtioGpu>>(slot) {
                        if d.device.take_resize() {
                            d.config_changed();
                        }
                    }
                }));
            }
        }
        Ok(())
    }

    pub fn add_display(
        &mut self,
        display: innkeep_core::display::Display,
        mapper: Option<Arc<dyn innkeep_core::MemoryMapper>>,
    ) -> Result<(), String> {
        if !self.uses_pci() {
            return Err("the display needs PCI devices (drop --virtio mmio)".into());
        }
        let slot = self.next_pci_slot()?;
        let dev = innkeep_core::display::BochsDisplay::new(
            display,
            mapper,
            DISPLAY_VRAM_ADDR,
            PciBus::slot_window(slot),
        );
        self.pci
            .lock()
            .expect("pci lock")
            .insert(slot, Box::new(dev));
        Ok(())
    }

    /// Puts the PCI bus (if used) on the port and memory buses.
    pub fn attach(&mut self, pio: &mut PioBus) {
        if self.uses_pci() {
            pio.insert(
                pci::PCI_CONFIG_PORT,
                pci::PCI_CONFIG_PORT_LEN,
                Box::new(Shared(Arc::clone(&self.pci))),
            );
            self.mmio.insert(
                pci::PCI_MMIO_BASE,
                pci::PCI_MMIO_SIZE,
                Box::new(Shared(Arc::clone(&self.pci))),
            );
            self.mmio.insert(
                pci::PCI_ECAM_BASE,
                pci::PCI_ECAM_SIZE,
                Box::new(pci::PciEcam(Arc::clone(&self.pci))),
            );
        }
    }
}
