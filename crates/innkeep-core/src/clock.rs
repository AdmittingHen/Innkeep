// SPDX-License-Identifier: GPL-2.0-or-later
//! The host's clock as virtual real-time clocks show it.

/// How far the host's local time is ahead of UTC, in seconds (negative
/// west of Greenwich). Windows reads a PC's real-time clock as local time,
/// so its VMs' clocks are set this far from UTC, as VirtualBox does.
pub fn local_offset_secs() -> i64 {
    #[cfg(unix)]
    {
        use std::time::{SystemTime, UNIX_EPOCH};
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as libc::time_t);
        // SAFETY: localtime_r fills our tm and keeps no reference.
        unsafe {
            let mut tm: libc::tm = std::mem::zeroed();
            if libc::localtime_r(&now, &mut tm).is_null() {
                return 0;
            }
            tm.tm_gmtoff as i64
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::{GetLocalTime, GetSystemTime};
        use windows_sys::Win32::System::Time::SystemTimeToFileTime;
        // SAFETY: plain out-parameters.
        unsafe {
            let (mut utc, mut local): (SYSTEMTIME, SYSTEMTIME) = std::mem::zeroed();
            GetSystemTime(&mut utc);
            GetLocalTime(&mut local);
            let (mut a, mut b) = std::mem::zeroed();
            if SystemTimeToFileTime(&utc, &mut a) == 0 || SystemTimeToFileTime(&local, &mut b) == 0
            {
                return 0;
            }
            let t = |f: windows_sys::Win32::Foundation::FILETIME| {
                (u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime)) as i64
            };
            // 100 ns units, rounded to the minute (the two calls are a
            // moment apart).
            let secs = (t(b) - t(a)) / 10_000_000;
            (secs + if secs >= 0 { 30 } else { -30 }) / 60 * 60
        }
    }
    #[cfg(not(any(unix, windows)))]
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn offset_is_within_a_day() {
        let o = super::local_offset_secs();
        assert!(o.abs() <= 14 * 3600, "{o}");
    }
}
