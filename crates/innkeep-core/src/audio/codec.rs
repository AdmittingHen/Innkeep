// SPDX-License-Identifier: GPL-2.0-or-later
//! The HD Audio codec: a stereo DAC wired to a speaker pin, the simplest
//! layout the generic drivers (Linux's generic parser, Windows' HD Audio
//! class driver) turn into a working output with a volume control.
//!
//! Nodes: 0 root, 1 audio function group, 2 DAC, 3 output pin.

/// Codec vendor and device ID (Red Hat's virtio vendor ID, like QEMU's
/// codecs; no OS has a special driver for it, so the generic one binds).
pub const VENDOR_ID: u32 = 0x1AF4_0020;

const NID_ROOT: u8 = 0;
const NID_AFG: u8 = 1;
const NID_DAC: u8 = 2;
const NID_PIN: u8 = 3;

// Parameters (GET_PARAMETER, verb 0xF00).
const PAR_VENDOR_ID: u8 = 0x00;
const PAR_REVISION_ID: u8 = 0x02;
const PAR_NODE_COUNT: u8 = 0x04;
const PAR_FUNCTION_TYPE: u8 = 0x05;
const PAR_AUDIO_FG_CAP: u8 = 0x08;
const PAR_AUDIO_WIDGET_CAP: u8 = 0x09;
const PAR_PCM: u8 = 0x0A;
const PAR_STREAM: u8 = 0x0B;
const PAR_PIN_CAP: u8 = 0x0C;
const PAR_AMP_IN_CAP: u8 = 0x0D;
const PAR_CONNLIST_LEN: u8 = 0x0E;
const PAR_POWER_STATE: u8 = 0x0F;
const PAR_GPIO_CAP: u8 = 0x11;
const PAR_AMP_OUT_CAP: u8 = 0x12;

/// 16-bit samples at 44.1 and 48 kHz.
const PCM_CAPS: u32 = (1 << 17) | (1 << 5) | (1 << 6);
/// Output amp: mutable, 1 dB steps, 0-74 with 0 dB at 74.
const AMP_OUT_CAPS: u32 = (1 << 31) | (3 << 16) | (74 << 8) | 74;
const AMP_ZERO_DB: u8 = 74;

pub struct Codec {
    /// DAC: stream tag (upper 4 bits) and channel (lower 4).
    stream_channel: u8,
    format: u16,
    /// Output amp (left, right): gain step, muted.
    amp: [(u8, bool); 2],
    pin_control: u8,
    eapd: u8,
    power: [u8; 4],
}

impl Default for Codec {
    fn default() -> Self {
        Self {
            stream_channel: 0,
            format: 0x0011, // 48 kHz, 16-bit, stereo
            amp: [(AMP_ZERO_DB, false); 2],
            pin_control: 0x40, // output enabled
            eapd: 0x02,
            power: [0; 4],
        }
    }
}

impl Codec {
    /// The stream tag the DAC plays (0: none).
    pub fn stream_tag(&self) -> u8 {
        self.stream_channel >> 4
    }

    /// Linear gains for (left, right), from the amp settings.
    pub fn gains(&self) -> [f32; 2] {
        let g = |(step, muted): (u8, bool)| {
            if muted || self.pin_control & 0x40 == 0 {
                0.0
            } else {
                let db = f32::from(step) - f32::from(AMP_ZERO_DB);
                10f32.powf(db / 20.0)
            }
        };
        [g(self.amp[0]), g(self.amp[1])]
    }

    /// Runs one verb (the low 28 bits of a CORB entry: node and verb);
    /// returns the response.
    pub fn verb(&mut self, cmd: u32) -> u32 {
        let nid = ((cmd >> 20) & 0x7F) as u8;
        let verb12 = (cmd >> 8) & 0xFFF;
        let payload8 = (cmd & 0xFF) as u8;
        let verb4 = (cmd >> 16) & 0xF;
        let payload16 = (cmd & 0xFFFF) as u16;
        // Verbs with 16-bit payloads (4-bit verb IDs).
        match verb4 {
            0x2 if nid == NID_DAC => {
                self.format = payload16;
                return 0;
            }
            0xA if nid == NID_DAC => return u32::from(self.format),
            0x3 if nid == NID_DAC => {
                // SET_AMP_GAIN_MUTE: bit 15 output, 13 left, 12 right.
                if payload16 & (1 << 15) != 0 {
                    let gain = (payload16 & 0x7F) as u8;
                    let mute = payload16 & 0x80 != 0;
                    if payload16 & (1 << 13) != 0 {
                        self.amp[0] = (gain.min(AMP_ZERO_DB), mute);
                    }
                    if payload16 & (1 << 12) != 0 {
                        self.amp[1] = (gain.min(AMP_ZERO_DB), mute);
                    }
                }
                return 0;
            }
            0xB if nid == NID_DAC => {
                // GET_AMP_GAIN_MUTE: bit 15 output, bit 13 left.
                if payload16 & (1 << 15) == 0 {
                    return 0;
                }
                let (g, m) = self.amp[usize::from(payload16 & (1 << 13) == 0)];
                return u32::from(g) | if m { 0x80 } else { 0 };
            }
            0x2 | 0xA | 0x3 | 0xB => return 0,
            _ => {}
        }
        match verb12 {
            0xF00 => self.parameter(nid, payload8),
            0xF02 if nid == NID_PIN => u32::from(NID_DAC), // connection list
            0xF01 => 0,                                    // connection select
            0x705 => {
                if let Some(p) = self.power.get_mut(nid as usize) {
                    *p = payload8 & 0xF;
                }
                0
            }
            0xF05 => {
                // Actual state in bits 7:4, requested in 3:0.
                let p = u32::from(self.power.get(nid as usize).copied().unwrap_or(0));
                (p << 4) | p
            }
            0x706 if nid == NID_DAC => {
                self.stream_channel = payload8;
                0
            }
            0xF06 if nid == NID_DAC => u32::from(self.stream_channel),
            0x707 if nid == NID_PIN => {
                self.pin_control = payload8;
                0
            }
            0xF07 if nid == NID_PIN => u32::from(self.pin_control),
            0x70C if nid == NID_PIN => {
                self.eapd = payload8;
                0
            }
            0xF0C if nid == NID_PIN => u32::from(self.eapd),
            // Default configuration: a fixed internal speaker, association
            // 1, sequence 0.
            0xF1C if nid == NID_PIN => 0x9017_0110,
            0xF20 if nid == NID_AFG => VENDOR_ID, // subsystem ID
            0xF09 => 0,                           // pin sense: nothing to sense
            _ => 0,
        }
    }

    fn parameter(&self, nid: u8, p: u8) -> u32 {
        match (nid, p) {
            (NID_ROOT, PAR_VENDOR_ID) => VENDOR_ID,
            (NID_ROOT, PAR_REVISION_ID) => 0x0010_0100,
            (NID_ROOT, PAR_NODE_COUNT) => (u32::from(NID_AFG) << 16) | 1,
            (NID_AFG, PAR_FUNCTION_TYPE) => 0x01, // audio
            (NID_AFG, PAR_NODE_COUNT) => (u32::from(NID_DAC) << 16) | 2,
            (NID_AFG, PAR_AUDIO_FG_CAP) => 0x0000_0808,
            (NID_AFG, PAR_PCM) | (NID_DAC, PAR_PCM) => PCM_CAPS,
            (NID_AFG, PAR_STREAM) | (NID_DAC, PAR_STREAM) => 1, // PCM
            (NID_AFG, PAR_POWER_STATE) => 0x0000_000F,          // D0-D3
            (NID_AFG, PAR_GPIO_CAP) => 0,
            (NID_AFG, PAR_AMP_OUT_CAP) | (NID_DAC, PAR_AMP_OUT_CAP) => AMP_OUT_CAPS,
            (NID_AFG, PAR_AMP_IN_CAP) => 0,
            // Output converter: stereo, output amp, own amp and format
            // parameters, power control.
            (NID_DAC, PAR_AUDIO_WIDGET_CAP) => {
                (1 << 0) | (1 << 2) | (1 << 3) | (1 << 4) | (1 << 10)
            }
            // Pin complex: stereo, connection list.
            (NID_PIN, PAR_AUDIO_WIDGET_CAP) => (4 << 20) | (1 << 8) | 1,
            (NID_PIN, PAR_PIN_CAP) => 1 << 4, // output capable
            (NID_PIN, PAR_CONNLIST_LEN) => 1,
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(nid: u8, verb: u32, payload: u32) -> u32 {
        (u32::from(nid) << 20) | (verb << 8) | payload
    }

    #[test]
    fn describes_a_dac_and_pin() {
        let mut c = Codec::default();
        assert_eq!(c.verb(v(0, 0xF00, 0)), VENDOR_ID);
        assert_eq!(c.verb(v(1, 0xF00, 4)), (2 << 16) | 2);
        assert_eq!(c.verb(v(3, 0xF02, 0)), 2);
        assert_eq!(c.verb(v(3, 0xF00, 9)) >> 20, 4);
        // Stream 1, channel 0; 44.1 kHz stereo 16-bit.
        c.verb(v(2, 0x706, 0x10));
        assert_eq!(c.stream_tag(), 1);
        c.verb((2 << 20) | (0x2 << 16) | 0x4011);
        assert_eq!(c.verb((2 << 20) | (0xA << 16)), 0x4011);
        // Mute the left channel, -20 dB on the right.
        c.verb((2 << 20) | (0x3 << 16) | (1 << 15) | (1 << 13) | 0x80 | 74);
        c.verb((2 << 20) | (0x3 << 16) | (1 << 15) | (1 << 12) | 54);
        let [l, r] = c.gains();
        assert_eq!(l, 0.0);
        assert!((r - 0.1).abs() < 0.001);
        assert_eq!(
            c.verb((2 << 20) | (0xB << 16) | (1 << 15) | (1 << 13)),
            0x80 | 74
        );
    }
}
