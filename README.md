# Innkeep

A free, open-source desktop virtualization app in the spirit of VirtualBox and VMware Workstation, written in Rust. It is meant to run Windows, Linux and macOS guests on Linux, Windows and macOS hosts, using each OS's built-in hypervisor and a software engine for guests built for a different CPU.

> **Status: milestone 0 (foundations).** Innkeep can boot a small real-mode test guest. It cannot run an operating system yet. See the roadmap below.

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

Only the emulator backend runs on Windows and macOS so far; KVM is Linux-only.

## Build from source

You need Rust 1.80 or newer.

```sh
cargo run -- backends          # which CPU backends work on this machine
cargo run -- run --demo        # boot the built-in test guest
cargo run -- run --demo --backend kvm --regs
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

`innkeep run <image.bin>` boots any raw 16-bit image, loaded and started at `0000:1000` by default (`--load-addr` changes this). The guest's COM1 serial port goes to stdout. Writing a byte to port `0x504` powers the VM off, and that byte becomes the process exit code.

### Using KVM on Linux

The `kvm` backend needs `/dev/kvm`:

- Turn on Intel VT-x or AMD-V in the firmware settings.
- Add yourself to the `kvm` group: `sudo usermod -aG kvm $USER`, then log out and back in.
- Inside a Proxmox VM, set the CPU type to `host` so nested virtualization is passed through.

If KVM is missing, `--backend auto` (the default) falls back to the emulator.

## Layout

| Crate | What it is |
| --- | --- |
| `innkeep-core` | Guest memory, the CPU backend traits (`Accelerator`, `Vm`, `Vcpu`), the I/O-port bus, device models (16550 UART, exit device) and the run loop. No backend-specific code. |
| `innkeep-emu` | Software backend. Interprets 16-bit x86 real mode today; it is the start of the cross-architecture engine. |
| `innkeep-kvm` | KVM backend for Linux x86-64 hosts. Compiles to an "unavailable" stub elsewhere. |
| `innkeep-cli` | The `innkeep` command. |
| `guests/` | Test guests in NASM assembly, with prebuilt binaries. |

Every backend returns the same `VcpuExit` events (port I/O, HLT, shutdown). The devices and run loop never know whether KVM, a future WHP or Hypervisor.framework backend, or the emulator is running the guest.

## Roadmap

1. **Foundations (now):** core interfaces, KVM and emulator backends, serial console, CLI.
2. **Boot Linux:** 64-bit boot protocol, guest page tables, interrupt controller and timer, virtio-blk and virtio-net, booting a Linux kernel with initramfs on KVM.
3. **More hosts:** Windows Hypervisor Platform and macOS Hypervisor.framework backends (and Apple's Virtualization.framework for macOS guests, Mac hosts only).
4. **Firmware:** UEFI (OVMF) and TPM 2.0, so Windows 11 and standard Linux ISOs install.
5. **Emulator:** protected and long mode, ARM64, then a JIT, for running x86 guests on ARM hosts and the reverse.
6. **Desktop features:** management daemon, GUI, snapshots, guest additions (clipboard, shared folders), USB passthrough, 3D graphics.

The full plan, with architecture, risks and team sizing, is in the project plan doc.

## License

GPL-2.0-or-later. See [LICENSE](LICENSE). The "or later" lets the project move to GPLv3 if it decides to.
