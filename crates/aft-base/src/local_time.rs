//! The time a clock on the person's wall shows.

/// Now in the computer's own time zone, as `2026-12-31T22:30:00`.
pub fn now() -> String {
    let [year, month, day, hour, minute, second] = fields();
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}")
}

#[cfg(unix)]
fn fields() -> [i32; 6] {
    // SAFETY: both calls only write to the locals they get. A zone that can't
    // be read makes the system use UTC.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut parts: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut parts);
        [
            parts.tm_year + 1900,
            parts.tm_mon + 1,
            parts.tm_mday,
            parts.tm_hour,
            parts.tm_min,
            // A leap second has no spelling in most file formats.
            parts.tm_sec.min(59),
        ]
    }
}

#[cfg(windows)]
fn fields() -> [i32; 6] {
    let mut now = windows_sys::Win32::Foundation::SYSTEMTIME::default();
    // SAFETY: the call only fills in the struct it gets.
    unsafe { windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut now) };
    [
        now.wYear,
        now.wMonth,
        now.wDay,
        now.wHour,
        now.wMinute,
        now.wSecond,
    ]
    .map(i32::from)
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_local_time_has_the_shape_that_files_use() {
        let now = super::now();
        assert_eq!(now.len(), 19, "{now}");
        assert!(now.as_str() > "2026-12-31T00:00:00", "{now}");
        for (at, mark) in [(4, '-'), (7, '-'), (10, 'T'), (13, ':'), (16, ':')] {
            assert_eq!(now.as_bytes()[at], mark as u8, "{now}");
        }
    }
}
