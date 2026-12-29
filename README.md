# Innkeep

A free, open-source desktop virtualization app in the spirit of VirtualBox and VMware Workstation, written in Rust. It is meant to run Windows, Linux and macOS guests on Linux, Windows and macOS hosts, using each OS's built-in hypervisor and a software engine for guests built for a different CPU.

> **Status: milestone 3.** On Linux hosts with KVM, Innkeep boots UEFI firmware and runs ordinary Linux disk images (CI boots the Ubuntu 24.04 cloud image to its login prompt): multiple CPUs, ACPI, a PCI bus with virtio disks and networking (MSI-X), TAP networking and an interactive serial console. There's no graphics, CD/ISO drive, Windows support or GUI yet. See the roadmap below.

## Install

The installers build Innkeep from source. They set up anything that's missing first: Git, a C linker, and Rust.

**Linux and macOS**

```sh
curl -fsSL https://raw.githubusercontent.com/AdmittingHen/Innkeep/main/install.sh | sh
```

**Windows** (PowerShell)

```powershell
irm https://raw.githubusercontent.com/AdmittingHen/Innkeep/main/install.ps1 | iex
```

Then run `innkeep run --demo`. To update, run the same command again. To remove it, run `./install.sh --uninstall` or `.\install.ps1 -Uninstall`.

From a clone of this repo, `./install.sh` or `.\install.ps1` builds that checkout instead of downloading.

VMs run with hardware virtualization on Linux (KVM) and Windows (the Windows Hypervisor Platform). On macOS only the slow emulator works so far.

## Build from source

You need Rust 1.80 or newer.

```sh
cargo run --bin innkeep -- backends          # which CPU backends work on this machine
cargo run --bin innkeep -- run --demo        # boot the built-in test guest
cargo run --bin innkeep -- run --demo --backend kvm --regs
cargo test                     # unit and end-to-end tests
```

Expected output of the demo:

```
[innkeep] backend: kvm, RAM: 1 MiB
Hello from an Innkeep guest!
sum(1..100) = 5050
self-test passed
[innkeep] guest powered off with exit code 0
```

### Boot Linux

On a Linux host with KVM:

```sh
innkeep boot --kernel /boot/vmlinuz-$(uname -r) --initrd my-initramfs.cpio
```

The kernel's console prints to your terminal. On most distros `/boot/vmlinuz-*` is readable only by root, so copy it somewhere first (`sudo cp /boot/vmlinuz-$(uname -r) /tmp/vmlinuz && sudo chmod 644 /tmp/vmlinuz`). Without `--initrd`, the kernel boots and then stops because there's nothing to run. `tools/test-initramfs` has a tiny test program and a script that packs it into an initramfs; CI uses it on every push. Defaults: 512 MiB of RAM, command line `console=ttyS0 reboot=k panic=-1 pci=off acpi=off` (`--memory-mib` and `--cmdline` change them).

### Boot a disk image through UEFI

Innkeep can boot UEFI firmware instead of a kernel, then the firmware boots the disk like a PC would. It uses OVMF built for VMMs (`CLOUDHV.fd`, published by the Cloud Hypervisor project):

```sh
curl -fLo CLOUDHV.fd https://github.com/cloud-hypervisor/edk2/releases/latest/download/CLOUDHV.fd

# Ubuntu's cloud image, converted to a raw disk and given room to grow
curl -fLO https://cloud-images.ubuntu.com/noble/current/noble-server-cloudimg-amd64.img
qemu-img convert -O raw noble-server-cloudimg-amd64.img ubuntu.raw
truncate -s 20G ubuntu.raw

innkeep boot --firmware CLOUDHV.fd --disk ubuntu.raw --cpus 2 --memory-mib 2048
```

Cloud images have no password set, so to log in, give them a cloud-init "seed" disk as a second `--disk`. Make one with `cloud-localds seed.img user-data` (package `cloud-image-utils`), where `user-data` contains:

```yaml
#cloud-config
password: changeme
chpasswd: { expire: false }
ssh_pwauth: true
```

`--firmware` needs ACPI and PCI devices (the defaults).

### Disks, networking, CPUs and the console

```sh
innkeep boot --kernel /tmp/vmlinuz --initrd my-initramfs.cpio \
  --cpus 4 --memory-mib 2048 \
  --disk root.img --disk data.img \
  --net user,hostfwd=tcp:2222-:22
```

- `--disk FILE` attaches a disk image (raw or qcow2) as `/dev/vda`, `/dev/vdb` and so on (add `--read-only` to protect them). Make a blank one with `innkeep disk create data.qcow2 --size 10G`.
- To boot a root filesystem from a disk without an initramfs, point the kernel at it: `--cmdline "console=ttyS0 reboot=k panic=-1 pci=off acpi=off root=/dev/vda rw"`. Use `/dev/vda1` if the image has a partition table. The kernel needs ext4 and virtio built in, as distro kernels do.
- `--net user` gives the VM networking with nothing to set up, on any host OS: a private network with a NAT gateway inside Innkeep, like QEMU's user networking. The guest gets `10.0.2.15` by DHCP; `10.0.2.2` is the gateway and also reaches the host itself (its `127.0.0.1`); `10.0.2.3` answers DNS. TCP and UDP work; ping beyond the gateway doesn't. Add `,hostfwd=tcp:HOSTPORT-:GUESTPORT` (repeatable, e.g. `hostfwd=tcp:2222-:22` for SSH) to reach a service in the guest; the host side listens on 127.0.0.1 unless you give an address (`hostfwd=tcp:0.0.0.0:8080-:80`).
- `--net tap:NAME` connects the VM's `eth0` to a host TAP interface instead (Linux), for a bridged network or full control. Create one once, then bridge it or give it an address:
  ```sh
  sudo ip tuntap add innkeep0 mode tap user $USER
  sudo ip addr add 10.0.2.1/24 dev innkeep0 && sudo ip link set innkeep0 up
  ```
  Inside the guest, give `eth0` an address on the same subnet (e.g. `10.0.2.15/24`).
- `--cpus N` (1-64) gives the VM N virtual CPUs.
- The VM gets ACPI tables like a real PC, so `poweroff` and `reboot` inside the guest work. `--no-acpi` falls back to the older MP table.
- Virtio devices sit on a PCI bus by default, like on other hypervisors (`lspci` in the guest shows them). `--virtio mmio` uses the simpler memory-mapped transport instead.
- The console is interactive: what you type goes to the guest's serial console. Press **Ctrl-A** then **X** to stop the VM.

### The manager app

`innkeep-manager` is the desktop app (installed by the installers alongside `innkeep`): a list of your VMs with buttons to create, start, shut down, power off and delete them, a settings page (memory, CPUs, CD/DVD, network, display, sound, guest agent and clipboard, TPM, shared folders), snapshots, and each VM's console output. It works on the same VMs as the commands below, and runs each VM in its own `innkeep start` process.

### Saved VMs: create, start, stop, list, delete

The easy way to make a VM you'll keep. Build the firmware once into Innkeep's data folder:

```sh
tools/firmware/build-ovmf.sh ~/.local/share/innkeep/firmware    # Linux; see below for other hosts
innkeep create alpine --os linux --iso alpine-virt-x86_64.iso --disk-size 16G
innkeep start alpine          # opens a window; --headless or --vnc 127.0.0.1:5900 instead
innkeep stop alpine           # presses the power button; --force powers off at once
innkeep list
innkeep start alpine --no-cdrom   # after installing
innkeep delete alpine --yes
```

- Each VM is a folder holding `vm.toml` (its settings, plain text you can edit), the disk, the UEFI variables and the TPM state. The data folder is `~/.local/share/innkeep` on Linux, `~/Library/Application Support/Innkeep` on macOS and `%APPDATA%\Innkeep` on Windows; set `INNKEEP_HOME` to use another. `INNKEEP_FIRMWARE` points at a firmware file or folder elsewhere.
- `--os windows` sets up what Windows 11 expects: 4 GiB, 4 CPUs, a SATA disk, a TPM and Secure Boot with Microsoft's keys. `--os linux` gives 2 GiB, 2 CPUs and a virtio disk with Secure Boot; `--os other` a SATA disk without Secure Boot. `--memory-mib`, `--cpus`, `--net` and `--no-secure-boot` change the defaults.
- Disks are qcow2 images: a 64G disk starts at a few hundred KiB and grows as the guest writes.
- `--os windows-arm` and `--os linux-arm` make VMs with an emulated ARM64 CPU instead (see [ARM64 guests](#arm64-guests-on-any-computer)).
- `innkeep create NAME --import IMAGE` starts from a copy of an existing disk (raw or qcow2), e.g. a cloud image; `--disk-size` then enlarges it. `innkeep modify NAME --memory-mib 4096 --cdrom other.iso` (and `--cpus`, `--eject`, `--net`, `--display`, `--tpm on|off`) changes settings while the VM is off.
- `innkeep stop` presses the VM's ACPI power button, so the guest shuts down cleanly (any modern OS does), and waits for it. Running VMs listen for these requests on 127.0.0.1, guarded by a random token kept in the VM's folder.
- Options after `--` go straight to `innkeep boot` (e.g. `innkeep start alpine -- --no-reboot`).
- VMs can have more than 3 GiB of memory (up to 1 TiB); as on a PC, memory past 3 GiB appears above 4 GiB.

### Guest agent: shared clipboard and screen resizing

Install the agent inside the VM, and the clipboard is shared both ways and the guest's screen follows the size of the VM's window:

```sh
# In a Linux guest (any distribution with Rust's build requirements):
curl -fsSL https://raw.githubusercontent.com/AdmittingHen/Innkeep/main/install.sh | sh -s -- --agent
```

```powershell
# In a Windows guest (x86: first install the vioserial driver from virtio-win; Windows on Arm needs nothing):
& ([scriptblock]::Create((irm https://raw.githubusercontent.com/AdmittingHen/Innkeep/main/install.ps1))) -Agent
```

The agent runs in your desktop session and talks to Innkeep over a virtio-console port (`org.innkeep.agent`), which saved VMs have unless you turn it off (`innkeep modify VM --agent off`). `innkeep modify VM --clipboard host-to-guest` (or `guest-to-host`, `off`, `both`) limits which way text flows. From the host, `innkeep agent VM status`, `clipboard-get`, `clipboard-set TEXT` and `resize WIDTH HEIGHT` work too.

Screen resizing works in X11 sessions (through `xrandr`) and on Windows (for sizes its display driver offers). With virtio-gpu graphics (the default for new Linux VMs) the screen follows the window in Wayland desktops too, with or without the agent. Images and files on the clipboard aren't shared yet, only text.

### Sound

Saved VMs get a sound card: an Intel HD Audio controller, which Windows, Linux and most other systems drive with their built-in drivers. Its sound plays on your computer: on Linux through `pw-play` (PipeWire), `paplay` (PulseAudio) or `aplay` (ALSA), whichever is installed, and on macOS and Windows through the system's audio output. `innkeep modify VM --audio none` mutes it, and `--audio file:out.wav` records to a file; `innkeep boot --audio host` adds the card for one boot. Recording (the microphone) isn't connected yet: the guest records silence.

### Shared folders

```sh
innkeep modify alpine --share docs=$HOME/Documents          # read-write
innkeep modify alpine --share isos=$HOME/Downloads,ro       # read-only
innkeep modify alpine --unshare docs
innkeep boot ... --share docs=$HOME/Documents                # the same for one boot
```

Inside a Linux guest (kernel 5.4 or newer): `sudo mount -t virtiofs docs /mnt`, or add `docs /mnt/docs virtiofs defaults 0 0` to `/etc/fstab`. Windows guests need the virtio-win virtiofs driver and WinFsp (not tested yet).

The share is virtio-fs: Innkeep answers the guest's file requests from the folder itself, so nothing else needs installing on the host. The guest can't reach outside the folder: it can make symlinks, but they're resolved inside the guest, and Innkeep never follows one on the host. Files the guest creates belong to the user running Innkeep. On Windows and macOS hosts, symlinks, owners and Unix permissions are limited to what the host file system offers, and on Windows a folder can't be renamed while the guest has a file in it open.

### USB

Saved VMs get a USB 3 controller (xHCI) with a USB tablet, which gives every guest, Windows included, a pointer that follows yours exactly. `innkeep modify VM --usb off` removes it; `innkeep boot --usb` adds it for one boot.

```sh
innkeep modify alpine --usb-disk stick.img           # a disk image as a USB stick
innkeep modify alpine --remove-usb-disk stick.img
innkeep boot ... --usb-disk stick.img,ro              # read-only, for one boot
innkeep boot ... --usb-host 046d:c52b                 # pass a device on this computer through
innkeep boot ... --usb-host 1-2                       # ... or name it by bus and port
```

The controller has eight ports: four USB 3 and four USB 2. Every current OS drives it with its built-in driver.

Passing a device through (`--usb-host`, Linux hosts for now) takes it from the host's drivers while the VM runs, and gives it back when it stops. Name it by `VENDOR:PRODUCT` as `lsusb` shows it, or by its bus-port name from `/sys/bus/usb/devices` when two are alike. You need write access to its `/dev/bus/usb/...` node, for example through a udev rule such as `SUBSYSTEM=="usb", ATTR{idVendor}=="046d", MODE="0666"`. Keyboards, mice, sticks, serial adapters and other bulk and interrupt devices work. Isochronous devices (webcams, USB audio) aren't supported yet.

### Snapshots

```sh
innkeep snapshot alpine take clean-install --description "before trying things"
innkeep snapshot alpine list
innkeep snapshot alpine revert clean-install   # add --yes to discard changes since
innkeep snapshot alpine delete clean-install
```

Snapshots work on a shut-down VM and keep its disks, UEFI variables and TPM state. They don't copy the disks: the disk file moves into `snapshots/NAME/` and the VM carries on in a new qcow2 file that only stores later changes, so taking one is instant. Going back throws those changes away. Deleting a snapshot first copies the data later snapshots and the current state still need into them. You can go back to any snapshot, and take new ones from there.

### Disk images

```sh
innkeep disk create data.qcow2 --size 64G         # grows as it's used; --format raw for a plain file
innkeep disk create top.qcow2 --backing base.img  # only stores changes to base.img
innkeep disk info top.qcow2                       # format, sizes and backing chain
innkeep disk resize data.qcow2 128G               # then grow the partition inside the guest
innkeep disk convert disk.qcow2 disk.raw   # .raw or .img: raw, else qcow2 (or --format)
```

Every disk option (`--disk`, `--sata-disk`, a VM's `[[disk]]`) takes raw or qcow2 images, found by their contents. qcow2 images from QEMU work too (versions 2 and 3, compressed clusters and backing files included), so a cloud image like Ubuntu's `noble-server-cloudimg-amd64.img` boots as is, or under a `--backing` overlay to keep the original clean. Not supported in qcow2 yet: encryption, and writing to images that hold QEMU internal snapshots (they open read-only). VirtualBox (VDI) and VMware (VMDK) images still need `qemu-img convert -O qcow2` first.

### Install an OS from an ISO

The same thing by hand, with `innkeep boot`:

```sh
truncate -s 32G disk.img
innkeep boot --firmware ~/innkeep-fw/CLOUDHV.fd --memory-mib 3072 --cpus 2 \
  --cdrom alpine-virt-x86_64.iso --sata-disk disk.img \
  --efi-vars vm-vars.json --efi-vars-template ~/innkeep-fw/VARS-secureboot.json \
  --tpm vm-tpm --window
```

- `--cdrom ISO` puts the image in a SATA CD/DVD drive. UEFI firmware boots installer ISOs from it (tested in CI with Alpine Linux's installer).
- `--sata-disk FILE` attaches a disk (raw or qcow2) on the same SATA controller. Every OS sees SATA disks without extra drivers, the Windows installer included, unlike `--disk` (virtio, which is faster under Linux). Up to six SATA drives in all.
- `--nvme-disk FILE` attaches a disk (raw or qcow2) as an NVMe drive (one controller per disk, with 16 queue pairs and MSI-X), which firmware, Linux and Windows also drive with their own drivers, on x86 and ARM64 guests alike.
- `--usb-cdrom ISO` puts an ISO in a USB CD/DVD drive instead (implies `--usb`).
- `--efi-vars FILE` keeps the firmware's settings, boot entries and Secure Boot keys in a JSON file (created on first use). Without it they last until the VM stops (reboots keep them).
- `--tpm DIR` adds a TPM 2.0 (Windows 11 requires one), with its state kept in `DIR`. It needs [swtpm](https://github.com/stefanberger/swtpm) installed (`apt install swtpm`, `dnf install swtpm`, `brew install swtpm`; not on Windows hosts yet). The firmware measures the boot into it, and Linux (`tpm_crb`) and Windows find it through ACPI.
- Secure Boot: start the variable file from `VARS-secureboot.json` (made by `tools/firmware/build-ovmf.sh`, with Microsoft's Secure Boot keys) using `--efi-vars-template`. Windows and signed Linux distributions then boot with Secure Boot on.
- The UEFI variables live in Innkeep, not in guest-writable flash: the firmware asks Innkeep's variable service for every read and write, and Innkeep checks access rules, the firmware's variable locks, and the signatures on Secure Boot key updates (PKCS#7, verified in Innkeep). A guest OS, even a compromised one, can't change PK, KEK, db or dbx without a valid signature. That's the protection real PCs get from SMM. (This is a port of QEMU's `uefi-vars` device, and the JSON files are compatible with QEMU's and with `virt-fw-vars`.)
- When the guest reboots, the VM restarts (as a fresh VM, with disks, variables and TPM state carried over). `--no-reboot` stops it instead.
- After installing, drop `--cdrom` and boot from the disk.
- Use the firmware built by `tools/firmware/build-ovmf.sh` (below) to see the installer on screen. The keyboard works in firmware menus and boot loaders.

### Graphics: the virtual screen

`--display` gives the VM a display adapter compatible with the Bochs/QEMU "standard VGA" (PCI `1234:1111`, 16 MiB of video memory, up to 2560x1600). Linux drives it with its `bochs` driver, and the console appears on the screen. `--window`, `--vnc` and `--screenshot` turn it on too.

- `--display-device virtio-gpu` uses a virtio-gpu adapter instead: the guest's screen follows the window's size (drag the window, and the desktop resizes, in X11 or Wayland sessions alike), and the mouse pointer is drawn by Innkeep. Linux has the driver built in, and the firmware shows its screens on it; Windows needs the virtio-win `viogpudo` driver (until it's installed, use Bochs). New Linux VMs get virtio-gpu, Windows and other VMs Bochs; change it with `innkeep modify VM --graphics bochs|virtio-gpu`. `innkeep agent VM resize WIDTH HEIGHT` sets the size from the command line.
- `--display-device virtio-gpu-gl` adds 3D acceleration: the guest's OpenGL (Mesa's virgl driver, in every desktop Linux) runs on your computer's GPU through virglrenderer, the same renderer QEMU and crosvm use. It needs a Linux host with virglrenderer installed (`apt install libvirglrenderer1`, `dnf install virglrenderer`) and working OpenGL. Innkeep loads virglrenderer when the VM starts, so building Innkeep doesn't need it. For saved VMs: `innkeep modify VM --graphics virtio-gpu-gl`. The picture is copied back from the GPU on each update, which is fine for desktops; very high frame rates will come later with a GPU-side path to the window. Windows guests don't have a virgl driver.
- `--window` opens the screen in a native window (Linux, Windows, macOS). Keyboard and mouse go to the guest, the picture scales to fit when you resize the window, and closing the window stops the VM. Keys go in as physical keys, so set the guest to the same keyboard layout as your computer. On Linux the window needs X11 or Wayland and `libxkbcommon-x11`, which desktops already have.
- `--vnc 127.0.0.1:5900` serves the screen over VNC. Connect with any VNC viewer (TigerVNC, RealVNC, Remmina, macOS Screen Sharing). There's no password yet, so keep it on `127.0.0.1` or a trusted network.
- Keyboard and mouse work over VNC. The keyboard is a PS/2 keyboard, which every OS supports. Viewers that send physical keys (TigerVNC, Remmina, virt-viewer) work with any keyboard layout; others are read as a US layout. The mouse is a virtio tablet, so the guest pointer follows yours exactly. Linux needs the `virtio_input` module, which distros ship. The firmware gets a virtio keyboard too (via the window or VNC). Each key goes to exactly one keyboard: the virtio one while a driver is using it (firmware, Linux), the PS/2 one otherwise (Windows), so keys never arrive twice.
- `--screenshot screen.ppm` saves the screen every 2 seconds and when the VM stops. `python3 tools/ppm2png.py screen.ppm screen.png` converts it to PNG.

For firmware screens (and a screen for any UEFI guest, even one without the `bochs` driver), build the firmware with a video driver:

```sh
sudo apt install build-essential uuid-dev nasm acpica-tools python3   # Debian/Ubuntu
pip install virt-firmware                     # for the Secure Boot variable template
tools/firmware/build-ovmf.sh ~/innkeep-fw     # about 2-10 minutes
innkeep boot --firmware ~/innkeep-fw/CLOUDHV.fd --disk ubuntu.raw --vnc 127.0.0.1:5900
```

This is edk2's Cloud Hypervisor firmware with the QEMU video and virtio keyboard drivers added, TPM 2.0 and Secure Boot support switched on, and its variables kept by Innkeep's variable service. `BUILD_TYPE=DEBUG tools/firmware/build-ovmf.sh` builds `CLOUDHV-DEBUG.fd`, which writes a detailed log to `--firmware-log FILE`. The firmware draws its screens at 800x600, and Linux keeps using that screen through its built-in `simpledrm` driver. The prebuilt Cloud Hypervisor firmware only uses the serial console. CI builds this firmware on every run (the `innkeep-uefi-firmware` artifact).

### ARM64 guests on any computer

Innkeep can run ARM64 (AArch64) Linux on an ordinary x86 PC, or anything else, by emulating the CPU in software. Boot an installer ISO or an installed disk through UEFI firmware, as on a real ARM server, or a kernel directly:

```sh
# UEFI: edk2's ArmVirtQemu firmware (Debian/Ubuntu package qemu-efi-aarch64,
# Fedora edk2-aarch64), here starting Alpine's installer
innkeep boot --arch arm64 --firmware /usr/share/AAVMF/AAVMF_CODE.fd \
  --efi-vars vm-vars.fd --efi-vars-template /usr/share/AAVMF/AAVMF_VARS.fd \
  --cdrom alpine-virt-aarch64.iso --disk disk.img --memory-mib 2048 --cpus 4 --net user

# A kernel directly
innkeep boot --arch arm64 --kernel Image --initrd initrd.img --memory-mib 1024 --cpus 4
innkeep boot --arch arm64 --kernel vmlinuz --disk rootfs.img --cmdline "console=ttyAMA0 root=/dev/vda rw"
```

The emulated machine follows QEMU's `virt` board, memory map included, so the same firmware runs unmodified: up to 16 GiB of RAM, 1 to 8 CPUs (one host thread each), two CFI flash chips (the firmware, and its variables, which `--efi-vars` keeps in a file), a GICv2 interrupt controller (or with `--gic 3` a GICv3 with an ITS, as on most ARM64 hardware: PCI devices' MSIs become LPIs, and the firmware's ACPI tables gain an IORT), the ARM generic timer, a PL011 serial console (`ttyAMA0`), a PL031 clock, QEMU's fw_cfg interface, PSCI for power control, a PCIe host bridge (generic ECAM, with MSIs through a GICv2m frame), virtio disks (`/dev/vda`...; `--cdrom` and `--sata-disk` become virtio disks too, since the board has no SATA), NVMe disks (`--nvme-disk`), virtio networking (`--net user` or `--net tap:NAME`, as for x86 guests, port forwarding included; `--net-device usb` puts it on a USB network adapter instead, a CDC-NCM one that Windows 11, Linux and macOS drive with the drivers they ship), and with `--window`, `--vnc` or `--screenshot` a virtio-gpu screen (`--display-device virtio-gpu-gl` for 3D on Linux hosts, or `ramfb`, a plain framebuffer the firmware sets up and Windows keeps drawing on), a keyboard and a tablet. USB 3 (xHCI) is there too: `--usb-disk` for USB sticks, `--usb-cdrom` for a USB CD/DVD drive, `--usb` for a USB keyboard and tablet. Guest reboots restart the machine (`--no-reboot` stops instead).

With firmware, virtio devices sit on PCI (virtio-pci), and the keyboard and tablet are USB devices, because that is what the firmware and boot loaders drive: the firmware's menus and GRUB show up on the screen and take keys from the window or VNC. Kernels booted directly get virtio-mmio devices and a virtio keyboard and tablet instead; `--virtio pci` or `--virtio mmio` picks either way, and `--usb` swaps in USB input.

With firmware, the machine is described by ACPI tables (FADT, DSDT, MADT, GTDT, MCFG, SPCR, DBG2; the DSDT has a power button, on a Generic Event Device as on ARM servers, so `innkeep stop` and the manager shut the guest down cleanly) and SMBIOS (system, processor and memory), as on real ARM servers, which Windows needs and Linux uses too; `--no-acpi` hands the device tree on instead. `--tpm DIR` adds a TPM 2.0 (swtpm, as for x86 guests), which the firmware measures the boot into, and Secure Boot works with the distributions' Secure Boot firmware builds (`AAVMF_CODE.ms.fd` with `AAVMF_VARS.ms.fd` as the variables template enrols Microsoft's keys, as Windows needs). The CPU is ARMv8.0 plus the ARMv8.1 atomics (LSE, which Windows 11 24H2 requires), CRC32 and LDAPR. The firmware and GRUB show on both the screen and the serial console; add `console=tty0` to a kernel's command line for its messages on the screen too. With `--kernel`, Innkeep describes the machine to the kernel with a device tree and boots Linux `Image` kernels directly, gzip-compressed (`vmlinuz`) ones too. CI boots Alpine Linux's ARM64 ISO through the firmware to a root shell, GRUB and Ubuntu 24.04's own kernel from a disk, and Ubuntu's kernel directly, on two CPUs.

On x86-64 hosts a JIT translates guest code into native code, a block at a time, with an inline TLB for memory accesses and direct jumps between blocks: about 400 million guest instructions a second per CPU, so Ubuntu's kernel reaches a shell in about 3 seconds. Integer code runs roughly ten times slower than natively. Scalar floating point, FP/NEON loads and stores, load/store-exclusive and the ARMv8.1 atomics are compiled too (atomics become locked x86 instructions, so they stay atomic between guest CPUs), and so is NEON: integer and floating-point vector arithmetic, widening and narrowing (saturating included), pairwise and across-lane reductions, compares, logic, shifts, lane moves, permutes, table lookups (TBL/TBX), and every LD1-LD4/ST1-ST4 form (using SSSE3, SSE4.1 and FMA3 where the host has them). Vectorised code runs ten to twenty times faster than through the interpreter. A few rarer NEON instructions (rounding saturating shifts, doubling multiplies, polynomial multiply, half precision) still go through the interpreter. Both the JIT and the interpreter keep FPSR's exception flags as hardware does, and the test programs check them against QEMU. Other hosts use the interpreter (50 to 70 million instructions a second); `INNKEEP_ARM_JIT=0` selects it anywhere, and `INNKEEP_DEBUG_ARM=1` prints the rate. ARM64 guests get sound (Intel HD Audio), shared folders (virtio-fs) and the guest agent's channel as x86 guests do (Linux drives all three; Windows on Arm drives the sound card itself, and the agent's channel too with `--agent-device usb`, a USB serial port it has a driver for, which the windows-arm preset uses; shared folders need virtio-win's ARM64 drivers) and `--usb-host` passes host USB devices through on Linux hosts, as for x86 guests. On Linux ARM64 hosts with KVM, ARM64 guests run on the host CPU instead (`innkeep backends` says whether they can): KVM provides the interrupt controller, timer and PSCI, and Innkeep the rest of the board.

Windows 11 on Arm needs what its own drivers cover, so give it those devices, and the GICv3 most ARM64 hardware has: the installer ISO on a USB CD/DVD drive, an NVMe disk, the ramfb screen with a USB keyboard and tablet, a TPM and Secure Boot firmware:

```sh
# As a saved VM: the windows-arm preset sets all of it up, finding the
# firmware (AAVMF, from qemu-efi-aarch64 on Debian and Ubuntu) by itself
innkeep create win11arm --os windows-arm --iso Win11_Arm64.iso --disk-size 64G
innkeep start win11arm

# Or by hand
innkeep disk create win11.qcow2 --size 64G
innkeep boot --arch arm64 --gic 3 --cpus 4 --memory-mib 4096 \
  --firmware /usr/share/AAVMF/AAVMF_CODE.ms.fd \
  --efi-vars win11-vars.fd --efi-vars-template /usr/share/AAVMF/AAVMF_VARS.ms.fd \
  --tpm win11-tpm --usb-cdrom Win11_Arm64.iso --nvme-disk win11.qcow2 --net user --net-device usb \
  --display-device ramfb --window
```

Press a key when the screen says "Press any key to boot from CD or DVD". To install without answering Setup's questions, put the answer file on a USB stick and plug it into the VM: `tools/windows/make-answer-disk.sh answers.img` (it wipes the VM's disk and makes a local account `innkeep`, password `innkeep`), then `innkeep modify win11arm --usb-disk answers.img`. `--os linux-arm` makes an ARM64 Linux VM the same way (a virtio disk, the CD on USB). This is new and in progress, and slow on the emulated CPU: the "Windows on ARM" workflow (run by hand from the Actions tab) installs Windows 11 unattended in CI, with the answer file in `tools/windows/` on a USB stick (`tools/windows/make-answer-disk.sh`), and reaches a working desktop, with networking over the USB adapter, about 2½ hours after power-on on GitHub's runners; it keeps screenshots, Innkeep's log and Windows' own logs on the `windows-arm-results` branch. `INNKEEP_DEBUG_ARM=1` reports instructions the guest uses that the emulator doesn't have yet. On ARM64 Linux computers with KVM, Windows runs on the host CPU instead (Hypervisor.framework on Macs is still to come).

The distributions' ARM64 firmware gives ramfb only 640x480 to 1024x768 and always starts at 800x600, which is what Windows' basic display driver then keeps. `tools/firmware/build-aavmf.sh ~/.local/share/innkeep/firmware/arm64` builds Innkeep's own (edk2 ArmVirtQemu with Secure Boot and TPM 2.0, from source), whose ramfb offers up to 2560x1600 and starts in the size you pick: `innkeep modify win11arm --resolution 1920x1080` (or `innkeep boot ... --resolution 1920x1080` with `--efi-vars`); the size is kept in the VM's UEFI variables, so the firmware's own setup screen (Device Manager > OVMF Platform Configuration) changes it too. Innkeep uses firmware from that folder ahead of the distribution's.

`tools/arm64/build-guest.sh` builds the small test kernel and init used in CI, `tools/arm64/fetch-ubuntu.sh` fetches Ubuntu's ARM64 kernel, busybox and GRUB, and `tools/arm64/make-uefi-disk.sh` makes a disk that boots a kernel through GRUB. `INNKEEP_DEBUG_ARM=pc` prints where each CPU is once a second.

### Raw test images

`innkeep run <image.bin>` boots any raw 16-bit image, loaded and started at `0000:1000` by default (`--load-addr` changes this). The guest's COM1 serial port goes to stdout. Writing a byte to port `0x504` powers the VM off, and that byte becomes the process exit code.

### Using KVM on Linux

The `kvm` backend needs `/dev/kvm`:

- Turn on Intel VT-x or AMD-V in the firmware settings.
- Add yourself to the `kvm` group: `sudo usermod -aG kvm $USER`, then log out and back in.
- Inside a Proxmox VM, set the CPU type to `host` so nested virtualization is passed through.

If KVM is missing, `--backend auto` (the default) falls back to the emulator.

### Using the Windows Hypervisor Platform on Windows

The `whp` backend runs VMs on Hyper-V's hypervisor through its user-mode API, like VirtualBox and QEMU do on Windows. Turn it on once, from an administrator PowerShell, then restart:

```powershell
Enable-WindowsOptionalFeature -Online -FeatureName HypervisorPlatform
```

(Virtualization must be enabled in the firmware settings.) `innkeep backends` shows whether it's working. Guests see a Hyper-V machine: Linux and Windows use its clock and timers ("enlightenments"). The hypervisor emulates the local APICs and Innkeep the I/O APIC; on Linux hosts, `innkeep boot --irqchip split` runs KVM the same way, which is how CI checks that interrupt path. Tested in CI on GitHub's Windows runners: Linux with several CPUs, virtio disks, shared folders and user networking, and Ubuntu through UEFI.

## Layout

| Crate | What it is |
| --- | --- |
| `innkeep-core` | Guest memory, the CPU backend traits (`Accelerator`, `Vm`, `Vcpu`), the I/O-port bus, device models (16550 UART, CMOS clock, i8042 keyboard controller, exit device), the PCI bus, the Bochs-compatible display adapter, keyboard and tablet input, an AHCI SATA controller with disks and CD/DVD drives, a TPM 2.0 (CRB) device, the UEFI variable service, virtio-pci and virtio-mmio transports with virtio-blk and virtio-net, and the Linux TAP backend and the run loop. No backend-specific code. |
| `innkeep-boot` | Linux loader (bzImage, initramfs, command line, 64-bit start state), PVH loader for UEFI firmware, ACPI tables (with a small AML encoder) and the MP table. |
| `innkeep-emu` | Software backend. Interprets 16-bit x86 real mode today; it is the start of the cross-architecture engine. |
| `innkeep-kvm` | KVM backend for Linux x86-64 hosts. Compiles to an "unavailable" stub elsewhere. |
| `innkeep-cli` | The `innkeep` command. |
| `guests/` | Test guests in NASM assembly, with prebuilt binaries. |

Every backend returns the same `VcpuExit` events (port I/O, HLT, shutdown). The devices and run loop never know whether KVM, a future WHP or Hypervisor.framework backend, or the emulator is running the guest.

## Roadmap

1. **Foundations (done):** core interfaces, KVM and emulator backends, serial console, CLI.
2. **Boot Linux (done):** Linux x86-64 boot protocol, 64-bit CPU setup, interrupt controller and timer, serial interrupts, clock, keyboard controller.
3. **Usable Linux VM (done):** interactive serial console, virtio disks and networking (TAP), up to 64 CPUs.
4. **More hosts:** Windows Hypervisor Platform (done). Still to do: macOS Hypervisor.framework (and Apple's Virtualization.framework for macOS guests, Mac hosts only).
5. **Firmware and devices (done for Linux):** PCI bus with virtio-pci and MSI-X, ACPI tables, UEFI boot with OVMF (PVH). Graphics (done): display adapter, VNC, screenshots. Firmware video, VNC input, a native window and SATA disks and CD/DVD drives (done). Firmware keyboard, saved firmware settings, reboots and TPM 2.0 (done). Secure Boot with host-side protection of the keys, and user-mode networking (done). Saved VMs with settings files and memory above 3 GiB (done). Growable qcow2 disk images and snapshots, a power button, the manager app, shared folders, sound and the guest agent with a shared clipboard (done). A USB 3 controller with a tablet, USB sticks and host USB passthrough, and 3D graphics through virglrenderer (done). Still to do: trying a Windows 11 install, USB passthrough on macOS and Windows hosts, isochronous USB.
6. **Emulator:** ARM64 guests on any host, with SMP, FP and NEON (done: boots distribution kernels). A JIT on x86-64 hosts (done). Networking, a screen, UEFI firmware, PCI and USB for ARM64 guests (done). ACPI tables and ARMv8.1 atomics (done). Scalar FP, atomics and NEON in the JIT (done). The devices Windows on ARM drives itself: NVMe, a USB CD/DVD drive, ramfb, SMBIOS and DBG2, and a GICv3 with an ITS (done; booting Windows itself in progress). Still to do: saved ARM64 VMs, then x86-64 guests on ARM64 hosts.
7. **Desktop features:** the manager app, snapshots, guest agent, shared folders, USB passthrough and 3D graphics (done). Still to do: a management daemon, and drag and drop.

The full plan, with architecture, risks and team sizing, is in the project plan doc.

## License

GPL-2.0-or-later. See [LICENSE](LICENSE). The "or later" lets the project move to GPLv3 if it decides to.
