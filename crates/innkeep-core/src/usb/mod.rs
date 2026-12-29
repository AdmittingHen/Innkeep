// SPDX-License-Identifier: GPL-2.0-or-later
//! USB: an xHCI host controller ([`xhci`]) and the devices plugged into it
//! (a tablet that gives every OS, Windows included, an exact pointer; mass
//! storage from a disk image; a CDC-NCM network adapter; and, on Linux
//! hosts, real USB devices).

pub mod hid;
pub mod keyboard;
pub mod net;
pub mod serial;
pub mod storage;
pub mod xhci;

/// Device speed, as xHCI port and slot contexts encode it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Full = 1,
    Low = 2,
    High = 3,
    Super = 4,
}

/// A control request's setup packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Setup {
    pub fn from_bytes(b: [u8; 8]) -> Self {
        Self {
            request_type: b[0],
            request: b[1],
            value: u16::from_le_bytes([b[2], b[3]]),
            index: u16::from_le_bytes([b[4], b[5]]),
            length: u16::from_le_bytes([b[6], b[7]]),
        }
    }

    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }

    /// 0 standard, 1 class, 2 vendor.
    pub fn kind(&self) -> u8 {
        (self.request_type >> 5) & 3
    }

    /// 0 device, 1 interface, 2 endpoint.
    pub fn recipient(&self) -> u8 {
        self.request_type & 0x1F
    }
}

/// How a data transfer went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transfer {
    /// This many bytes moved.
    Done(usize),
    /// Nothing to send yet (IN), or can't take it yet (OUT): try later.
    Nak,
    /// The endpoint stalled.
    Stall,
}

/// Asks the controller to retry a device's waiting transfers.
pub type Kick = std::sync::Arc<dyn Fn() + Send + Sync>;

/// A device plugged into a port.
pub trait UsbDevice: Send {
    fn speed(&self) -> Speed;
    /// A control request on endpoint 0 (SET_ADDRESS is the controller's).
    /// OUT data is in `data`; IN data goes there (at most `setup.length`).
    /// `Err` stalls.
    #[allow(clippy::result_unit_err)]
    fn control(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Result<(), ()>;
    /// An IN transfer on endpoint `ep` (1-15) into `buf`.
    fn data_in(&mut self, ep: u8, buf: &mut [u8]) -> Transfer;
    /// An OUT transfer on endpoint `ep`.
    fn data_out(&mut self, ep: u8, data: &[u8]) -> Transfer;
    /// The port was reset.
    fn reset(&mut self) {}
    /// The controller's way to be told that a transfer the device answered
    /// with [`Transfer::Nak`] may go through now.
    fn set_kick(&mut self, _kick: Kick) {}
    /// A short description for messages.
    fn name(&self) -> String;
}

// Standard requests and descriptor types.
pub const GET_STATUS: u8 = 0;
pub const CLEAR_FEATURE: u8 = 1;
pub const SET_FEATURE: u8 = 3;
pub const GET_DESCRIPTOR: u8 = 6;
pub const GET_CONFIGURATION: u8 = 8;
pub const SET_CONFIGURATION: u8 = 9;
pub const GET_INTERFACE: u8 = 10;
pub const SET_INTERFACE: u8 = 11;
pub const DESC_DEVICE: u8 = 1;
pub const DESC_CONFIG: u8 = 2;
pub const DESC_STRING: u8 = 3;

/// A device's descriptors and its configuration state, with the standard
/// requests every simple device answers the same way.
pub struct Descriptors {
    pub device: Vec<u8>,
    /// The whole configuration (configuration, interfaces, class
    /// descriptors, endpoints).
    pub config: Vec<u8>,
    /// Strings 1, 2, 3... (index 0 is the language list).
    pub strings: Vec<String>,
    pub configuration: u8,
}

impl Descriptors {
    /// Device descriptor for a USB 2.0 device with one configuration.
    pub fn device_descriptor(vendor: u16, product: u16, class: u8, max_packet0: u8) -> Vec<u8> {
        let mut d = vec![18, DESC_DEVICE, 0x00, 0x02, class, 0, 0, max_packet0];
        d.extend_from_slice(&vendor.to_le_bytes());
        d.extend_from_slice(&product.to_le_bytes());
        d.extend_from_slice(&[0x00, 0x01]); // bcdDevice 1.00
        d.extend_from_slice(&[1, 2, 3, 1]); // manufacturer, product, serial strings; 1 configuration
        d
    }

    /// Builds a configuration from its parts (after the 9-byte header).
    pub fn config_descriptor(
        parts: &[Vec<u8>],
        interfaces: u8,
        attributes: u8,
        max_power_2ma: u8,
    ) -> Vec<u8> {
        let body: Vec<u8> = parts.concat();
        let total = (9 + body.len()) as u16;
        let mut d = vec![9, DESC_CONFIG];
        d.extend_from_slice(&total.to_le_bytes());
        d.extend_from_slice(&[interfaces, 1, 0, attributes, max_power_2ma]);
        d.extend(body);
        d
    }

    pub fn interface(number: u8, endpoints: u8, class: u8, subclass: u8, protocol: u8) -> Vec<u8> {
        vec![9, 4, number, 0, endpoints, class, subclass, protocol, 0]
    }

    pub fn endpoint(address: u8, attributes: u8, max_packet: u16, interval: u8) -> Vec<u8> {
        let mut d = vec![7, 5, address, attributes];
        d.extend_from_slice(&max_packet.to_le_bytes());
        d.push(interval);
        d
    }

    fn string(&self, index: u8) -> Option<Vec<u8>> {
        if index == 0 {
            return Some(vec![4, DESC_STRING, 0x09, 0x04]); // US English
        }
        let s = self.strings.get(usize::from(index) - 1)?;
        let mut d = vec![0, DESC_STRING];
        for u in s.encode_utf16() {
            d.extend_from_slice(&u.to_le_bytes());
        }
        d[0] = d.len() as u8;
        Some(d)
    }

    /// Answers a standard request; `None` if it isn't one of these.
    pub fn standard(&mut self, setup: &Setup, data: &mut Vec<u8>) -> Option<Result<(), ()>> {
        if setup.kind() != 0 {
            return None;
        }
        let reply = |data: &mut Vec<u8>, bytes: &[u8]| {
            data.clear();
            data.extend_from_slice(&bytes[..bytes.len().min(usize::from(setup.length))]);
            Ok(())
        };
        Some(match setup.request {
            GET_DESCRIPTOR if setup.recipient() == 0 => {
                let (kind, index) = ((setup.value >> 8) as u8, setup.value as u8);
                match kind {
                    DESC_DEVICE => reply(data, &self.device.clone()),
                    DESC_CONFIG => reply(data, &self.config.clone()),
                    DESC_STRING => match self.string(index) {
                        Some(s) => reply(data, &s),
                        None => Err(()),
                    },
                    _ => Err(()), // e.g. device qualifier: we're not dual-speed
                }
            }
            GET_STATUS => reply(data, &[0, 0]),
            GET_CONFIGURATION => reply(data, &[self.configuration]),
            SET_CONFIGURATION => {
                self.configuration = setup.value as u8;
                Ok(())
            }
            GET_INTERFACE => reply(data, &[0]),
            SET_INTERFACE | CLEAR_FEATURE | SET_FEATURE => Ok(()),
            _ => return None,
        })
    }
}
