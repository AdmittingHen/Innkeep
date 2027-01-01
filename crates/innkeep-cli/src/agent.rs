// SPDX-License-Identifier: GPL-2.0-or-later
//! The host end of the guest agent channel: shares the clipboard with the
//! host's (as allowed by the VM's clipboard setting) and asks the guest to
//! resize its screen.

use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use innkeep_agent::{Decoder, Message, VERSION};
use innkeep_core::virtio::PortEvent;

use crate::devices::PortSender;

const CLIPBOARD_POLL: Duration = Duration::from_millis(500);
const MAX_CLIPBOARD: usize = 8 << 20;

/// Which way the clipboard may flow.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClipboardMode {
    Off,
    HostToGuest,
    GuestToHost,
    Both,
}

impl ClipboardMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "off" => Ok(Self::Off),
            "host-to-guest" => Ok(Self::HostToGuest),
            "guest-to-host" => Ok(Self::GuestToHost),
            "both" => Ok(Self::Both),
            _ => Err(format!(
                "clipboard `{s}`: use both, host-to-guest, guest-to-host or off"
            )),
        }
    }

    fn to_guest(self) -> bool {
        matches!(self, Self::HostToGuest | Self::Both)
    }

    fn to_host(self) -> bool {
        matches!(self, Self::GuestToHost | Self::Both)
    }
}

#[derive(Default)]
struct State {
    /// The agent's hello: (agent, os, features).
    hello: Option<(String, String, Vec<String>)>,
    /// The guest clipboard as last reported, with a counter of reports.
    guest_clip: (u64, String),
    /// Answers to resize requests, counted.
    resize: (u64, Option<(bool, String)>),
}

#[derive(Clone)]
pub struct Agent {
    send: PortSender,
    state: Arc<(Mutex<State>, Condvar)>,
    mode: ClipboardMode,
    /// Commands to the thread that owns the host clipboard.
    host_clip: Option<Sender<String>>,
}

impl Agent {
    pub fn start(send: PortSender, events: Receiver<PortEvent>, mode: ClipboardMode) -> Self {
        let state = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let mut agent = Self {
            send,
            state,
            mode,
            host_clip: None,
        };
        if mode != ClipboardMode::Off {
            agent.host_clip = host_clipboard(agent.clone());
        }
        let a = agent.clone();
        std::thread::Builder::new()
            .name("agent".into())
            .spawn(move || a.receive(events))
            .expect("agent thread");
        agent
    }

    fn send_msg(&self, m: &Message) -> bool {
        (self.send)(&m.encode())
    }

    pub fn connected(&self) -> bool {
        self.state.0.lock().expect("agent lock").hello.is_some()
    }

    fn has_feature(&self, f: &str) -> bool {
        self.state
            .0
            .lock()
            .expect("agent lock")
            .hello
            .as_ref()
            .is_some_and(|(_, _, feats)| feats.iter().any(|x| x == f))
    }

    fn receive(&self, events: Receiver<PortEvent>) {
        let mut decoder = Decoder::default();
        for ev in events {
            match ev {
                PortEvent::Open(open) => {
                    eprintln!(
                        "[innkeep] guest agent port {}",
                        if open {
                            "opened by the guest"
                        } else {
                            "closed by the guest"
                        }
                    );
                    decoder = Decoder::default();
                    if !open {
                        self.state.0.lock().expect("agent lock").hello = None;
                    }
                }
                PortEvent::Data(d) => {
                    if !self.connected() {
                        eprintln!("[innkeep] guest agent port: {} bytes", d.len());
                    }
                    decoder.push(&d);
                    while let Some(m) = decoder.next_message() {
                        match m {
                            Ok(m) => self.handle(m),
                            Err(e) => eprintln!("[innkeep] guest agent sent a bad message: {e}"),
                        }
                    }
                }
            }
        }
    }

    fn handle(&self, m: Message) {
        let (lock, cv) = &*self.state;
        match m {
            Message::Hello {
                agent,
                os,
                features,
                ..
            } => {
                eprintln!(
                    "[innkeep] guest agent connected: {agent} on {os} ({})",
                    features.join(", ")
                );
                lock.lock().expect("agent lock").hello = Some((agent, os, features));
                self.send_msg(&Message::HostHello { version: VERSION });
            }
            Message::Clipboard { text } => {
                if text.len() > MAX_CLIPBOARD {
                    return;
                }
                {
                    let mut s = lock.lock().expect("agent lock");
                    s.guest_clip = (s.guest_clip.0 + 1, text.clone());
                }
                cv.notify_all();
                if self.mode.to_host() {
                    if let Some(h) = &self.host_clip {
                        let _ = h.send(text);
                    }
                }
            }
            Message::ResizeResult { ok, message } => {
                {
                    let mut s = lock.lock().expect("agent lock");
                    s.resize = (s.resize.0 + 1, Some((ok, message)));
                }
                cv.notify_all();
            }
            _ => {}
        }
    }

    /// One line describing the agent, for `innkeep` and the manager.
    pub fn status(&self) -> String {
        match &self.state.0.lock().expect("agent lock").hello {
            Some((agent, os, f)) => format!("connected {agent}; os={os}; features={}", f.join(",")),
            None => "not connected".into(),
        }
    }

    /// Puts `text` on the guest's clipboard.
    pub fn set_guest_clipboard(&self, text: &str) -> Result<(), String> {
        if !self.connected() {
            return Err("the guest agent isn't connected".into());
        }
        if !self.mode.to_guest() {
            return Err("the clipboard setting doesn't allow host-to-guest".into());
        }
        self.send_msg(&Message::Clipboard { text: text.into() });
        Ok(())
    }

    /// Asks the guest for its clipboard and waits for the answer.
    pub fn guest_clipboard(&self) -> Result<String, String> {
        if !self.connected() {
            return Err("the guest agent isn't connected".into());
        }
        if !self.mode.to_host() {
            return Err("the clipboard setting doesn't allow guest-to-host".into());
        }
        let (lock, cv) = &*self.state;
        let before = lock.lock().expect("agent lock").guest_clip.0;
        self.send_msg(&Message::ClipboardRequest);
        let s = lock.lock().expect("agent lock");
        let (s, _) = cv
            .wait_timeout_while(s, Duration::from_secs(3), |s| s.guest_clip.0 == before)
            .expect("agent lock");
        if s.guest_clip.0 == before {
            return Err("the guest agent didn't answer".into());
        }
        Ok(s.guest_clip.1.clone())
    }

    /// Asks the guest to change its screen size; with `wait`, waits for
    /// the answer.
    pub fn resize(&self, width: u32, height: u32, wait: bool) -> Result<(), String> {
        if !self.has_feature("resize") {
            return Err("the guest agent can't resize this guest's screen".into());
        }
        let (lock, cv) = &*self.state;
        let before = lock.lock().expect("agent lock").resize.0;
        self.send_msg(&Message::Resize { width, height });
        if !wait {
            return Ok(());
        }
        let s = lock.lock().expect("agent lock");
        let (s, _) = cv
            .wait_timeout_while(s, Duration::from_secs(5), |s| s.resize.0 == before)
            .expect("agent lock");
        match &s.resize.1 {
            Some((true, _)) if s.resize.0 != before => Ok(()),
            Some((false, msg)) if s.resize.0 != before => Err(msg.clone()),
            _ => Err("the guest agent didn't answer".into()),
        }
    }
}

/// A thread owning the host clipboard (it isn't Send everywhere): sets it
/// to text from the guest and sends host changes to the guest. Returns
/// `None` when the host has no clipboard (no desktop session).
fn host_clipboard(agent: Agent) -> Option<Sender<String>> {
    let (tx, rx) = mpsc::channel::<String>();
    let (ready_tx, ready_rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            let mut clip = match arboard::Clipboard::new() {
                Ok(c) => {
                    let _ = ready_tx.send(true);
                    c
                }
                Err(_) => {
                    let _ = ready_tx.send(false);
                    return;
                }
            };
            let mut last = clip.get_text().unwrap_or_default();
            let mut was_connected = false;
            loop {
                match rx.recv_timeout(CLIPBOARD_POLL) {
                    Ok(text) => {
                        if clip.set_text(text.clone()).is_ok() {
                            last = text;
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let connected = agent.connected();
                if !agent.mode.to_guest() || !connected {
                    was_connected = connected;
                    continue;
                }
                let Ok(text) = clip.get_text() else { continue };
                // Send on a change, and once when the agent connects.
                if (text != last || !was_connected) && text.len() <= MAX_CLIPBOARD {
                    agent.send_msg(&Message::Clipboard { text: text.clone() });
                    last = text;
                }
                was_connected = connected;
            }
        })
        .ok()?;
    ready_rx.recv().ok()?.then_some(tx)
}
