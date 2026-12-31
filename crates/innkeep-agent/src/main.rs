// SPDX-License-Identifier: GPL-2.0-or-later
//! `innkeep-agent`: runs inside a guest and connects it to Innkeep over the
//! virtio port `org.innkeep.agent`: the clipboard is shared both ways, and
//! the screen follows the size of the VM's window.
//!
//! Run it in the guest user's desktop session (the clipboard and screen
//! belong to it). `innkeep-agent install` (as root, on Linux) starts it
//! with every desktop session and lets users open the port.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io;
use std::time::{Duration, Instant};

use innkeep_agent::{Decoder, Message, PORT_NAME, VERSION};

const CLIPBOARD_POLL: Duration = Duration::from_millis(500);
const RECONNECT: Duration = Duration::from_secs(2);
const MAX_CLIPBOARD: usize = 8 << 20;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version") => {
            println!("innkeep-agent {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("install") => {
            if let Err(e) = install() {
                eprintln!("innkeep-agent: {e}");
                std::process::exit(1);
            }
            return;
        }
        Some("-h") | Some("--help") => {
            println!(
                "innkeep-agent: shares the clipboard with the host and resizes the screen to the VM window\n\n\
                 Usage: innkeep-agent [--port PATH]   run (in the desktop session)\n       \
                 innkeep-agent install         start with every desktop session (Linux, as root)"
            );
            return;
        }
        _ => {}
    }
    let port_override = args
        .iter()
        .position(|a| a == "--port")
        .and_then(|i| args.get(i + 1).cloned());
    let mut said_waiting = false;
    loop {
        match port::open(port_override.as_deref()) {
            Ok(p) => {
                said_waiting = false;
                eprintln!("innkeep-agent: connected");
                if let Err(e) = serve(p) {
                    eprintln!("innkeep-agent: connection lost: {e}");
                }
            }
            Err(e) => {
                if !said_waiting {
                    eprintln!("innkeep-agent: waiting for the Innkeep port: {e}");
                    said_waiting = true;
                }
            }
        }
        std::thread::sleep(RECONNECT);
    }
}

/// The clipboard: the desktop's, or (with no desktop) one kept here.
enum Clip {
    System(arboard::Clipboard),
    Memory(String),
}

impl Clip {
    fn open() -> Self {
        match arboard::Clipboard::new() {
            Ok(c) => Clip::System(c),
            Err(_) => Clip::Memory(String::new()),
        }
    }

    fn get(&mut self) -> Option<String> {
        match self {
            Clip::System(c) => c.get_text().ok(),
            Clip::Memory(s) => Some(s.clone()),
        }
    }

    fn set(&mut self, text: &str) {
        match self {
            Clip::System(c) => {
                let _ = c.set_text(text.to_string());
            }
            Clip::Memory(s) => *s = text.to_string(),
        }
    }
}

const HELLO_RETRY: Duration = Duration::from_secs(5);

fn serve(mut port: port::Port) -> io::Result<()> {
    let mut clip = Clip::open();
    let mut features = vec!["clipboard".to_string()];
    if resize::supported() {
        features.push("resize".into());
    }
    let hello = Message::Hello {
        version: VERSION,
        agent: format!("innkeep-agent {}", env!("CARGO_PKG_VERSION")),
        os: std::env::consts::OS.into(),
        features,
    }
    .encode();
    port.write_all(&hello)?;
    eprintln!("innkeep-agent: hello sent");
    // Until the host answers, say hello again now and then: the host may
    // not have been listening yet (a USB serial port is "open" to the
    // guest before Innkeep sees it).
    let mut host_said_hello = false;
    let mut next_hello = Instant::now() + HELLO_RETRY;
    let mut decoder = Decoder::default();
    let mut buf = vec![0u8; 64 << 10];
    // What the clipboard held when we last synced it either way.
    let mut last_clip = clip.get().unwrap_or_default();
    let mut next_poll = Instant::now() + CLIPBOARD_POLL;
    loop {
        let n = port.read_timeout(&mut buf, Duration::from_millis(200))?;
        decoder.push(&buf[..n]);
        while let Some(m) = decoder.next_message() {
            let m = match m {
                Ok(m) => m,
                Err(e) => {
                    eprintln!("innkeep-agent: bad message: {e}");
                    continue;
                }
            };
            match m {
                Message::HostHello { .. } => {
                    if !host_said_hello {
                        eprintln!("innkeep-agent: the host answered");
                    }
                    host_said_hello = true;
                }
                Message::Clipboard { text } => {
                    clip.set(&text);
                    last_clip = text;
                }
                Message::ClipboardRequest => {
                    let text = clip.get().unwrap_or_default();
                    port.write_all(&Message::Clipboard { text }.encode())?;
                }
                Message::Resize { width, height } => {
                    let (ok, message) = match resize::set(width, height) {
                        Ok(()) => (true, format!("{width}x{height}")),
                        Err(e) => (false, e),
                    };
                    port.write_all(&Message::ResizeResult { ok, message }.encode())?;
                }
                _ => {}
            }
        }
        if !host_said_hello && Instant::now() >= next_hello {
            next_hello = Instant::now() + HELLO_RETRY;
            port.write_all(&hello)?;
        }
        if Instant::now() >= next_poll {
            next_poll = Instant::now() + CLIPBOARD_POLL;
            if let Some(text) = clip.get() {
                if text != last_clip && text.len() <= MAX_CLIPBOARD {
                    port.write_all(&Message::Clipboard { text: text.clone() }.encode())?;
                    last_clip = text;
                }
            }
        }
    }
}

#[cfg(unix)]
mod port {
    use std::fs::{File, OpenOptions};
    use std::io::{self, Read, Write};
    use std::os::unix::io::AsRawFd;
    use std::time::Duration;

    pub struct Port(File);

    /// Finds the port: `/dev/virtio-ports/NAME` (made by udev), or by its
    /// name in sysfs, or Innkeep's USB serial port (`/dev/ttyACM*`).
    pub fn open(path: Option<&str>) -> io::Result<Port> {
        let path = match path {
            Some(p) => p.into(),
            None => find()?,
        };
        let f = OpenOptions::new().read(true).write(true).open(&path)?;
        if path.to_string_lossy().contains("tty") {
            raw(&f)?;
        }
        Ok(Port(f))
    }

    /// A serial port passes bytes through untouched.
    fn raw(f: &File) -> io::Result<()> {
        // SAFETY: termios is plain data; fd is valid.
        unsafe {
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(f.as_raw_fd(), &mut t) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut t);
            if libc::tcsetattr(f.as_raw_fd(), libc::TCSANOW, &t) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn find() -> io::Result<std::path::PathBuf> {
        let link = std::path::Path::new("/dev/virtio-ports").join(super::PORT_NAME);
        if link.exists() {
            return Ok(link);
        }
        for e in std::fs::read_dir("/sys/class/virtio-ports")
            .into_iter()
            .flatten()
        {
            let e = e?;
            let name = std::fs::read_to_string(e.path().join("name")).unwrap_or_default();
            if name.trim() == super::PORT_NAME {
                return Ok(std::path::Path::new("/dev").join(e.file_name()));
            }
        }
        // Innkeep's USB serial port: its USB product string says so.
        for e in std::fs::read_dir("/sys/class/tty")
            .into_iter()
            .flatten()
            .flatten()
        {
            let name = e.file_name().to_string_lossy().into_owned();
            if !name.starts_with("ttyACM") {
                continue;
            }
            let product =
                std::fs::read_to_string(e.path().join("device/../product")).unwrap_or_default();
            if product.trim() == innkeep_agent::USB_PRODUCT {
                return Ok(std::path::Path::new("/dev").join(name));
            }
        }
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no virtio port named org.innkeep.agent or Innkeep USB serial port (is the VM's agent channel on?)",
        ))
    }

    impl Port {
        pub fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            let mut fds = libc::pollfd {
                fd: self.0.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd.
            let r = unsafe { libc::poll(&mut fds, 1, timeout.as_millis() as i32) };
            if r < 0 {
                let e = io::Error::last_os_error();
                return if e.kind() == io::ErrorKind::Interrupted {
                    Ok(0)
                } else {
                    Err(e)
                };
            }
            if r == 0 {
                return Ok(0);
            }
            if fds.revents & libc::POLLHUP != 0 && fds.revents & libc::POLLIN == 0 {
                // The host end isn't connected yet; wait instead of spinning.
                std::thread::sleep(timeout);
                return Ok(0);
            }
            self.0.read(buf)
        }

        pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.0.write_all(data)
        }
    }
}

#[cfg(windows)]
mod port {
    use std::io;
    use std::time::Duration;

    use windows_sys::Win32::Devices::Communication::{
        EscapeCommFunction, GetCommState, SetCommState, SetCommTimeouts, COMMTIMEOUTS, DCB,
        SETDTR,
    };
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE,
        INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
    };
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};

    /// The vioserial port, with overlapped I/O so a pending read doesn't
    /// block writes.
    pub struct Port {
        handle: HANDLE,
        read_ov: Box<OVERLAPPED>,
        read_buf: Box<[u8; 65536]>,
        reading: bool,
        write_ov: Box<OVERLAPPED>,
    }

    // SAFETY: the handle and overlapped structures are only used by the
    // thread that owns the Port.
    unsafe impl Send for Port {}

    fn event() -> io::Result<HANDLE> {
        // SAFETY: plain manual-reset event, no name.
        let e = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if e.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(e)
        }
    }

    /// The vioserial port by its name, else a USB serial port (Innkeep's
    /// CDC-ACM channel, for Windows on Arm without virtio-win).
    pub fn open(path: Option<&str>) -> io::Result<Port> {
        if let Some(p) = path {
            return open_path(p);
        }
        match open_path(&format!(r"\\.\Global\{}", super::PORT_NAME)) {
            Ok(p) => Ok(p),
            Err(e) => match usb_serial_ports().into_iter().next() {
                Some(com) => open_path(&format!(r"\\.\{com}")),
                None => Err(e),
            },
        }
    }

    /// COM ports of the USB serial driver (usbser.sys), from the registry's
    /// list of serial devices.
    fn usb_serial_ports() -> Vec<String> {
        let mut out = Vec::new();
        let key: Vec<u16> = r"HARDWARE\DEVICEMAP\SERIALCOMM"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut h: HKEY = std::ptr::null_mut();
        // SAFETY: valid key path; h receives the handle.
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_READ, &mut h) } != 0 {
            return out;
        }
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut name_len = name.len() as u32;
            let mut data = [0u16; 64];
            let mut data_len = (data.len() * 2) as u32;
            let mut kind = 0u32;
            // SAFETY: buffers and their lengths match.
            let r = unsafe {
                RegEnumValueW(
                    h,
                    i,
                    name.as_mut_ptr(),
                    &mut name_len,
                    std::ptr::null(),
                    &mut kind,
                    data.as_mut_ptr().cast(),
                    &mut data_len,
                )
            };
            if r != 0 {
                break;
            }
            let name = String::from_utf16_lossy(&name[..name_len as usize]);
            let value = String::from_utf16_lossy(&data[..(data_len as usize / 2)]);
            let value = value.trim_end_matches('\0').to_string();
            if name.to_ascii_uppercase().contains("USBSER") && value.starts_with("COM") {
                out.push(value);
            }
        }
        // SAFETY: the key we opened.
        unsafe { RegCloseKey(h) };
        out
    }

    fn open_path(path: &str) -> io::Result<Port> {
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        // SAFETY: valid NUL-terminated path.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        if path.contains("COM") {
            // Reads return as soon as bytes arrive; DTR tells Innkeep the
            // port is open.
            let t = COMMTIMEOUTS {
                ReadIntervalTimeout: u32::MAX,
                ReadTotalTimeoutMultiplier: u32::MAX,
                ReadTotalTimeoutConstant: u32::MAX - 1,
                WriteTotalTimeoutMultiplier: 0,
                WriteTotalTimeoutConstant: 0,
            };
            // SAFETY: our open handle; dcb is a plain struct.
            unsafe {
                SetCommTimeouts(handle, &t);
                // 115200 8N1 and no flow control, whatever the port was
                // left with: with CTS or DSR flow control a write would
                // wait for lines nothing raises.
                let mut dcb: DCB = std::mem::zeroed();
                dcb.DCBlength = std::mem::size_of::<DCB>() as u32;
                if GetCommState(handle, &mut dcb) != 0 {
                    dcb.BaudRate = 115200;
                    dcb.ByteSize = 8;
                    dcb.Parity = 0;
                    dcb.StopBits = 0;
                    // fBinary=1, DTR control enable (1 << 4); no CTS/DSR
                    // flow, DSR sensitivity, XON/XOFF or RTS handshaking.
                    dcb._bitfield = 1 | (1 << 4) | (1 << 12);
                    SetCommState(handle, &dcb);
                }
                EscapeCommFunction(handle, SETDTR);
            }
        }
        // SAFETY: zeroed OVERLAPPED is valid.
        let mut read_ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        let mut write_ov: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        read_ov.hEvent = event()?;
        write_ov.hEvent = event()?;
        Ok(Port {
            handle,
            read_ov,
            read_buf: Box::new([0; 65536]),
            reading: false,
            write_ov,
        })
    }

    impl Port {
        pub fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
            if !self.reading {
                let mut n = 0u32;
                // SAFETY: buffer and OVERLAPPED live in self until the read
                // completes.
                let ok = unsafe {
                    ReadFile(
                        self.handle,
                        self.read_buf.as_mut_ptr(),
                        self.read_buf.len() as u32,
                        &mut n,
                        &mut *self.read_ov,
                    )
                };
                if ok == 0 {
                    // SAFETY: reads the thread's last error.
                    let e = unsafe { GetLastError() };
                    if e != ERROR_IO_PENDING {
                        return Err(io::Error::from_raw_os_error(e as i32));
                    }
                }
                self.reading = true;
            }
            // SAFETY: valid event handle.
            let w = unsafe { WaitForSingleObject(self.read_ov.hEvent, timeout.as_millis() as u32) };
            if w != WAIT_OBJECT_0 {
                return Ok(0);
            }
            let mut n = 0u32;
            // SAFETY: the read on this OVERLAPPED has completed.
            let ok = unsafe { GetOverlappedResult(self.handle, &*self.read_ov, &mut n, 0) };
            self.reading = false;
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let n = (n as usize).min(buf.len());
            buf[..n].copy_from_slice(&self.read_buf[..n]);
            Ok(n)
        }

        pub fn write_all(&mut self, mut data: &[u8]) -> io::Result<()> {
            while !data.is_empty() {
                let mut n = 0u32;
                let len = data.len().min(1 << 20) as u32;
                // SAFETY: data outlives the wait below.
                let ok = unsafe {
                    WriteFile(self.handle, data.as_ptr(), len, &mut n, &mut *self.write_ov)
                };
                if ok == 0 {
                    // SAFETY: reads the thread's last error.
                    let e = unsafe { GetLastError() };
                    if e != ERROR_IO_PENDING {
                        return Err(io::Error::from_raw_os_error(e as i32));
                    }
                    // SAFETY: valid event; then the completed write's result.
                    unsafe { WaitForSingleObject(self.write_ov.hEvent, INFINITE) };
                    if unsafe { GetOverlappedResult(self.handle, &*self.write_ov, &mut n, 1) } == 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                }
                data = &data[n as usize..];
            }
            Ok(())
        }
    }

    impl Drop for Port {
        fn drop(&mut self) {
            // SAFETY: handles we own. Closing the file cancels a pending read.
            unsafe {
                CloseHandle(self.handle);
                CloseHandle(self.read_ov.hEvent);
                CloseHandle(self.write_ov.hEvent);
            }
        }
    }
}

mod resize {
    /// Whether this session can change its screen size.
    pub fn supported() -> bool {
        imp::supported()
    }

    pub fn set(width: u32, height: u32) -> Result<(), String> {
        if !(320..=8192).contains(&width) || !(200..=8192).contains(&height) {
            return Err(format!("{width}x{height} is out of range"));
        }
        imp::set(width, height)
    }

    #[cfg(target_os = "linux")]
    mod imp {
        use std::process::Command;

        pub fn supported() -> bool {
            std::env::var_os("DISPLAY").is_some()
                && Command::new("xrandr").arg("--version").output().is_ok()
        }

        fn xrandr(args: &[&str]) -> Result<String, String> {
            let out = Command::new("xrandr")
                .args(args)
                .output()
                .map_err(|e| format!("xrandr: {e}"))?;
            if out.status.success() {
                Ok(String::from_utf8_lossy(&out.stdout).into_owned())
            } else {
                Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
            }
        }

        /// A 60 Hz modeline with reduced blanking (timings don't matter to
        /// a virtual screen, only the size).
        pub fn modeline(w: u32, h: u32) -> Vec<String> {
            let (ht, vt) = (w + 160, h + 35);
            let clock = f64::from(ht) * f64::from(vt) * 60.0 / 1e6;
            vec![
                format!("{clock:.2}"),
                w.to_string(),
                (w + 48).to_string(),
                (w + 80).to_string(),
                ht.to_string(),
                h.to_string(),
                (h + 3).to_string(),
                (h + 9).to_string(),
                vt.to_string(),
                "+hsync".into(),
                "-vsync".into(),
            ]
        }

        pub fn set(width: u32, height: u32) -> Result<(), String> {
            if std::env::var_os("DISPLAY").is_none() {
                return Err("not running in an X11 session (Wayland desktops resize themselves with virtio-gpu, not yet available)".into());
            }
            let w = width & !7; // many drivers want a multiple of 8
            let query = xrandr(&["--query"])?;
            let output = query
                .lines()
                .find(|l| l.contains(" connected"))
                .and_then(|l| l.split_whitespace().next())
                .ok_or("no connected screen")?
                .to_string();
            let name = format!("innkeep-{w}x{height}");
            if !query.contains(&name) {
                let mut args = vec!["--newmode".to_string(), name.clone()];
                args.extend(modeline(w, height));
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let _ = xrandr(&refs); // fails harmlessly if it exists
                xrandr(&["--addmode", &output, &name])?;
            }
            xrandr(&["--output", &output, "--mode", &name]).map(|_| ())
        }
    }

    #[cfg(windows)]
    mod imp {
        use windows_sys::Win32::Graphics::Gdi::{
            ChangeDisplaySettingsW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_PELSHEIGHT, DM_PELSWIDTH,
        };

        pub fn supported() -> bool {
            true
        }

        pub fn set(width: u32, height: u32) -> Result<(), String> {
            // SAFETY: zeroed DEVMODEW with its size set is valid input.
            let mut dm: DEVMODEW = unsafe { std::mem::zeroed() };
            dm.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            dm.dmPelsWidth = width;
            dm.dmPelsHeight = height;
            dm.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
            // SAFETY: valid DEVMODEW.
            let r = unsafe { ChangeDisplaySettingsW(&dm, 0) };
            if r == DISP_CHANGE_SUCCESSFUL {
                Ok(())
            } else {
                Err(format!(
                    "Windows refused {width}x{height} (error {r}); the display driver may not offer that size"
                ))
            }
        }
    }

    #[cfg(not(any(target_os = "linux", windows)))]
    mod imp {
        pub fn supported() -> bool {
            false
        }

        pub fn set(_: u32, _: u32) -> Result<(), String> {
            Err("not supported on this system".into())
        }
    }

    #[cfg(all(test, target_os = "linux"))]
    mod tests {
        #[test]
        fn modeline_has_the_size() {
            let m = super::imp::modeline(1280, 720);
            assert_eq!(m.len(), 11);
            assert_eq!(m[1], "1280");
            assert_eq!(m[5], "720");
            assert_eq!(m[0], "65.23"); // 1440 x 755 x 60 Hz
        }
    }
}

/// Linux: start the agent with every desktop session, and let users open
/// the port (it's root-only by default).
fn install() -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let target = std::path::Path::new("/usr/local/bin/innkeep-agent");
        if exe != target {
            std::fs::copy(&exe, target)
                .map_err(|e| format!("{}: {e} (run as root)", target.display()))?;
        }
        std::fs::write(
            "/etc/xdg/autostart/innkeep-agent.desktop",
            "[Desktop Entry]\nType=Application\nName=Innkeep guest agent\n\
             Comment=Shares the clipboard with the host and resizes the screen\n\
             Exec=/usr/local/bin/innkeep-agent\nNoDisplay=true\nX-GNOME-Autostart-Phase=Applications\n",
        )
        .map_err(|e| format!("/etc/xdg/autostart: {e} (run as root)"))?;
        std::fs::write(
            "/etc/udev/rules.d/60-innkeep-agent.rules",
            "SUBSYSTEM==\"virtio-ports\", ATTR{name}==\"org.innkeep.agent\", MODE=\"0666\"\n",
        )
        .map_err(|e| format!("/etc/udev/rules.d: {e}"))?;
        let _ = std::process::Command::new("udevadm")
            .args(["trigger", "--subsystem-match=virtio-ports"])
            .status();
        println!(
            "Installed. The agent starts with your next desktop login (or run innkeep-agent now)."
        );
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Err("on Windows, add innkeep-agent.exe to your Startup folder (shell:startup); it needs the virtio-win vioserial driver".into())
    }
}
