// SPDX-License-Identifier: GPL-2.0-or-later
//! The protocol between Innkeep and its guest agent, spoken over the
//! virtio-console port `org.innkeep.agent` (or a USB serial port): each message is a 4-byte
//! little-endian length followed by that many bytes of JSON.

use serde::{Deserialize, Serialize};

/// The virtio port's name.
pub const PORT_NAME: &str = "org.innkeep.agent";
/// The USB serial port's product string, where the channel is a CDC-ACM
/// port instead (ARM64 VMs with `--agent-device usb`).
pub const USB_PRODUCT: &str = "Innkeep agent";
pub const VERSION: u32 = 1;
/// Largest message accepted (a big clipboard).
pub const MAX_MESSAGE: usize = 16 << 20;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Message {
    /// Guest to host on connecting.
    Hello {
        version: u32,
        agent: String,
        os: String,
        /// What works in this guest: "clipboard", "resize".
        features: Vec<String>,
    },
    /// Host to guest on connecting (or after the guest's hello).
    HostHello { version: u32 },
    /// Clipboard text, either way.
    Clipboard { text: String },
    /// Host asks for the guest's clipboard (answered with `Clipboard`).
    ClipboardRequest,
    /// Host asks the guest to change its screen resolution.
    Resize { width: u32, height: u32 },
    /// Guest's answer to `Resize`.
    ResizeResult { ok: bool, message: String },
}

impl Message {
    pub fn encode(&self) -> Vec<u8> {
        let json = serde_json::to_vec(self).expect("messages serialize");
        let mut out = (json.len() as u32).to_le_bytes().to_vec();
        out.extend(json);
        out
    }
}

/// Splits a byte stream into messages.
#[derive(Default)]
pub struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, data: &[u8]) {
        self.buf.extend_from_slice(data);
    }

    /// The next complete message. Malformed or oversized messages are
    /// skipped (`Some(Err)`), so one bad message doesn't stop the stream.
    pub fn next_message(&mut self) -> Option<Result<Message, String>> {
        if self.buf.len() < 4 {
            return None;
        }
        let len = u32::from_le_bytes(self.buf[..4].try_into().expect("4")) as usize;
        if len > MAX_MESSAGE {
            self.buf.clear();
            return Some(Err(format!("message of {len} bytes is too large")));
        }
        if self.buf.len() < 4 + len {
            return None;
        }
        let body: Vec<u8> = self.buf.drain(..4 + len).skip(4).collect();
        Some(serde_json::from_slice(&body).map_err(|e| e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_in_pieces() {
        let msgs = vec![
            Message::Hello {
                version: VERSION,
                agent: "test".into(),
                os: "linux".into(),
                features: vec!["clipboard".into()],
            },
            Message::Clipboard {
                text: "héllo\nworld".into(),
            },
            Message::Resize {
                width: 1280,
                height: 720,
            },
            Message::ClipboardRequest,
        ];
        let bytes: Vec<u8> = msgs.iter().flat_map(|m| m.encode()).collect();
        let mut d = Decoder::default();
        let mut got = Vec::new();
        for chunk in bytes.chunks(7) {
            d.push(chunk);
            while let Some(m) = d.next_message() {
                got.push(m.unwrap());
            }
        }
        assert_eq!(got, msgs);
        assert!(
            String::from_utf8(Message::ClipboardRequest.encode()[4..].to_vec())
                .unwrap()
                .contains("clipboard_request")
        );
    }

    #[test]
    fn bad_messages_are_skipped() {
        let mut d = Decoder::default();
        d.push(&3u32.to_le_bytes());
        d.push(b"{x}");
        d.push(&Message::ClipboardRequest.encode());
        assert!(d.next_message().unwrap().is_err());
        assert_eq!(
            d.next_message().unwrap().unwrap(),
            Message::ClipboardRequest
        );
    }
}
