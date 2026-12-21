// SPDX-License-Identifier: GPL-2.0-or-later
//! The interactive serial console: keystrokes go to the guest's COM1.
//!
//! When stdin is a terminal it is switched to raw mode so every key
//! (including Ctrl-C) reaches the guest. Press Ctrl-A then X to quit;
//! Ctrl-A twice sends a literal Ctrl-A. The terminal is restored on exit.

use std::io::Read;
use std::sync::{Arc, Mutex};

use innkeep_core::devices::Serial16550;

const CTRL_A: u8 = 0x01;

/// What the console thread reports back.
pub enum ConsoleEvent {
    /// The user pressed Ctrl-A X.
    Quit,
}

#[cfg(unix)]
mod term {
    use std::sync::Mutex;

    static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

    pub fn is_tty() -> bool {
        // SAFETY: isatty only inspects the file descriptor.
        unsafe { libc::isatty(libc::STDIN_FILENO) == 1 }
    }

    /// Puts stdin in raw mode, keeping output processing so host messages
    /// still start on a new line.
    pub fn enter_raw() {
        // SAFETY: termios is plain data; tcgetattr fills it in.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut t) } != 0 {
            return;
        }
        *SAVED.lock().expect("termios lock") = Some(t);
        let mut raw = t;
        // SAFETY: cfmakeraw edits the struct in place.
        unsafe { libc::cfmakeraw(&mut raw) };
        raw.c_oflag |= libc::OPOST;
        // SAFETY: applying a termios we got from tcgetattr and edited.
        unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &raw) };
    }

    pub fn restore() {
        if let Some(t) = SAVED.lock().expect("termios lock").take() {
            // SAFETY: restoring the settings saved by enter_raw.
            unsafe { libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &t) };
        }
    }
}

#[cfg(not(unix))]
mod term {
    pub fn is_tty() -> bool {
        false
    }
    pub fn enter_raw() {}
    pub fn restore() {}
}

pub use term::restore as restore_terminal;

/// Starts forwarding stdin to `serial`. Calls `on_event` from the console
/// thread when the user asks to quit.
pub fn start(serial: Arc<Mutex<Serial16550>>, on_event: impl Fn(ConsoleEvent) + Send + 'static) {
    let interactive = term::is_tty();
    if interactive {
        term::enter_raw();
        eprintln!("[innkeep] console attached; press Ctrl-A then X to quit");
    }
    std::thread::Builder::new()
        .name("console".into())
        .spawn(move || {
            let mut stdin = std::io::stdin().lock();
            let mut buf = [0u8; 256];
            let mut escape = false;
            loop {
                let n = match stdin.read(&mut buf) {
                    Ok(0) | Err(_) => return, // EOF: guest keeps running
                    Ok(n) => n,
                };
                let mut out = Vec::with_capacity(n);
                for &b in &buf[..n] {
                    if interactive && escape {
                        escape = false;
                        match b {
                            b'x' | b'X' => {
                                on_event(ConsoleEvent::Quit);
                                return;
                            }
                            CTRL_A => out.push(CTRL_A),
                            _ => {}
                        }
                    } else if interactive && b == CTRL_A {
                        escape = true;
                    } else {
                        out.push(b);
                    }
                }
                if !out.is_empty() {
                    serial
                        .lock()
                        .expect("serial lock poisoned")
                        .push_input(&out);
                }
            }
        })
        .expect("spawn console thread");
}
