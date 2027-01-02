// SPDX-License-Identifier: GPL-2.0-or-later
//! The PC's CMOS real-time clock (MC146818), read-only: it reports the
//! host's current UTC time so the guest's clock starts out right. Alarms,
//! periodic interrupts and NVRAM contents come later.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::bus::{DeviceAction, PioDevice};

/// Index port; the data port is the next one.
pub const CMOS_PORT: u16 = 0x70;
pub const CMOS_PORT_LEN: u16 = 2;

const REG_SECONDS: u8 = 0x00;
const REG_MINUTES: u8 = 0x02;
const REG_HOURS: u8 = 0x04;
const REG_WEEKDAY: u8 = 0x06;
const REG_DAY: u8 = 0x07;
const REG_MONTH: u8 = 0x08;
const REG_YEAR: u8 = 0x09;
const REG_A: u8 = 0x0A;
const REG_B: u8 = 0x0B;
const REG_C: u8 = 0x0C;
const REG_D: u8 = 0x0D;
const REG_CENTURY: u8 = 0x32;

/// Register A: 32.768 kHz time base, update not in progress.
const REG_A_VALUE: u8 = 0x26;
/// Register B: 24-hour mode, BCD values.
const REG_B_VALUE: u8 = 0x02;
/// Register D: battery good.
const REG_D_VALUE: u8 = 0x80;

/// UTC calendar time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DateTime {
    pub year: u32,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
    /// 1 = Sunday ... 7 = Saturday, as the RTC counts.
    pub weekday: u32,
}

impl DateTime {
    /// Converts seconds since 1970-01-01 UTC to a calendar date.
    pub fn from_unix(secs: u64) -> Self {
        let days = (secs / 86_400) as i64;
        let rem = secs % 86_400;
        // Howard Hinnant's days-to-civil algorithm.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = (yoe + era * 400 + i64::from(month <= 2)) as u32;
        Self {
            year,
            month,
            day,
            hour: (rem / 3600) as u32,
            minute: (rem / 60 % 60) as u32,
            second: (rem % 60) as u32,
            // 1970-01-01 was a Thursday (5 in RTC numbering).
            weekday: ((days + 4).rem_euclid(7) + 1) as u32,
        }
    }
}

fn bcd(v: u32) -> u8 {
    (((v / 10) % 10) << 4 | (v % 10)) as u8
}

pub struct Cmos {
    index: u8,
    clock: Box<dyn Fn() -> u64 + Send>,
}

impl Default for Cmos {
    fn default() -> Self {
        Self::new()
    }
}

impl Cmos {
    /// A clock that follows the host's time.
    pub fn new() -> Self {
        Self::with_clock(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        })
    }

    /// A clock `offset` seconds ahead of the host's UTC time (see
    /// [`crate::clock::local_offset_secs`] for one in local time).
    pub fn with_offset(offset: i64) -> Self {
        Self::with_clock(move || {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64);
            (now + offset).max(0) as u64
        })
    }

    /// A clock reading Unix time from `clock` (for tests).
    pub fn with_clock(clock: impl Fn() -> u64 + Send + 'static) -> Self {
        Self {
            index: 0,
            clock: Box::new(clock),
        }
    }

    fn register(&self, reg: u8) -> u8 {
        let t = DateTime::from_unix((self.clock)());
        match reg {
            REG_SECONDS => bcd(t.second),
            REG_MINUTES => bcd(t.minute),
            REG_HOURS => bcd(t.hour),
            REG_WEEKDAY => bcd(t.weekday),
            REG_DAY => bcd(t.day),
            REG_MONTH => bcd(t.month),
            REG_YEAR => bcd(t.year % 100),
            REG_CENTURY => bcd(t.year / 100),
            REG_A => REG_A_VALUE,
            REG_B => REG_B_VALUE,
            REG_C => 0,
            REG_D => REG_D_VALUE,
            _ => 0,
        }
    }
}

impl PioDevice for Cmos {
    fn read(&mut self, offset: u16, _size: u8) -> u32 {
        match offset {
            0 => u32::from(self.index),
            _ => u32::from(self.register(self.index)),
        }
    }

    fn write(&mut self, offset: u16, _size: u8, value: u32) -> DeviceAction {
        if offset == 0 {
            // Bit 7 is the NMI mask, not part of the index.
            self.index = (value as u8) & 0x7F;
        }
        DeviceAction::Continue
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_unix_time() {
        assert_eq!(
            DateTime::from_unix(0),
            DateTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                weekday: 5
            }
        );
        // 2024-02-29 13:45:30 UTC, a Thursday.
        assert_eq!(
            DateTime::from_unix(1_709_214_330),
            DateTime {
                year: 2024,
                month: 2,
                day: 29,
                hour: 13,
                minute: 45,
                second: 30,
                weekday: 5
            }
        );
    }

    #[test]
    fn reports_time_in_bcd() {
        let mut rtc = Cmos::with_clock(|| 1_709_214_330);
        let mut read = |reg: u8| {
            rtc.write(0, 1, u32::from(reg) | 0x80); // with NMI-disable bit set
            rtc.read(1, 1) as u8
        };
        assert_eq!(read(REG_SECONDS), 0x30);
        assert_eq!(read(REG_MINUTES), 0x45);
        assert_eq!(read(REG_HOURS), 0x13);
        assert_eq!(read(REG_DAY), 0x29);
        assert_eq!(read(REG_MONTH), 0x02);
        assert_eq!(read(REG_YEAR), 0x24);
        assert_eq!(read(REG_CENTURY), 0x20);
        assert_eq!(read(REG_A) & 0x80, 0, "update-in-progress must be clear");
    }
}
