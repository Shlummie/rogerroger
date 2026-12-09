//! Small helpers: UTC time, Ctrl+C, file renames.

use std::io;
use std::path::Path;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::Win32::System::Console::{
    CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT, SetConsoleCtrlHandler,
};
use windows::core::BOOL;

struct Utc {
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    milli: u32,
}

fn utc_from(t: SystemTime) -> Utc {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, sod) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    Utc {
        year: yoe + era * 400 + i64::from(month <= 2),
        month,
        day,
        hour: sod / 3600,
        minute: sod % 3600 / 60,
        second: sod % 60,
        milli: d.subsec_millis(),
    }
}

/// `2026-11-06T23:21:16.524Z`
pub fn utc_iso() -> String {
    let u = utc_from(SystemTime::now());
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        u.year, u.month, u.day, u.hour, u.minute, u.second, u.milli
    )
}

/// `20261106-232116` (UTC), for file names.
pub fn utc_stamp() -> String {
    stamp_of(SystemTime::now())
}

fn stamp_of(t: SystemTime) -> String {
    let u = utc_from(t);
    format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        u.year, u.month, u.day, u.hour, u.minute, u.second
    )
}

/// `2026-11-06`: the UTC date of `t`.
pub fn utc_date(t: SystemTime) -> String {
    let u = utc_from(t);
    format!("{:04}-{:02}-{:02}", u.year, u.month, u.day)
}

static CTRL_C: AtomicBool = AtomicBool::new(false);
static HANDLER: LazyLock<bool> =
    LazyLock::new(|| unsafe { SetConsoleCtrlHandler(Some(on_ctrl), true) }.is_ok());

unsafe extern "system" fn on_ctrl(ctrl_type: u32) -> BOOL {
    CTRL_C.store(true, Ordering::SeqCst);
    if matches!(
        ctrl_type,
        CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
    ) {
        // Closing the console window: Windows ends the process as soon as this returns (or
        // after 5 s). Wait up to 4 s so the main thread sees the flag and cleans up;
        // the process exits earlier when main returns. Logoff and shutdown events reach only
        // console processes that don't load user32.dll or gdi32.dll, and get
        // the same wait.
        std::thread::sleep(std::time::Duration::from_secs(4));
    }
    BOOL(1)
}

/// Installs a console control handler that only sets a flag (for Ctrl+C, Ctrl+Break, closing
/// the console window, logoff and shutdown; for the last three it holds the process up to 4 s
/// for cleanup), and returns whether one of those arrived.
pub fn ctrl_c_pressed() -> bool {
    LazyLock::force(&HANDLER);
    CTRL_C.load(Ordering::SeqCst)
}

/// Renames `from` to `to`, retrying for up to about 2 s while another process (a sync client, an
/// antivirus scanner) briefly holds one of the files open.
pub fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    retry_while_locked(|| std::fs::rename(from, to), 20, Duration::from_millis(100))
}

/// Runs `op`, and again up to `retries` times with `pause` between tries while it fails with
/// access denied (OS error 5) or a sharing violation (32). Any other result is returned at once.
fn retry_while_locked<T>(
    mut op: impl FnMut() -> io::Result<T>,
    retries: u32,
    pause: Duration,
) -> io::Result<T> {
    let mut left = retries;
    loop {
        match op() {
            Err(e) if left > 0 && matches!(e.raw_os_error(), Some(5 | 32)) => {
                left -= 1;
                std::thread::sleep(pause);
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn stamps() {
        // 2026-11-06T23:21:16Z
        let t = UNIX_EPOCH + Duration::from_secs(1_794_007_276);
        assert_eq!(stamp_of(t), "20261106-232116");
        assert_eq!(stamp_of(UNIX_EPOCH), "19700101-000000");
        assert_eq!(utc_iso().len(), 24);
    }

    #[test]
    fn retries_only_lock_errors() {
        let calls = Cell::new(0);
        let result = retry_while_locked(
            || {
                calls.set(calls.get() + 1);
                if calls.get() <= 2 {
                    Err(io::Error::from_raw_os_error(32))
                } else {
                    Ok(7)
                }
            },
            20,
            Duration::ZERO,
        );
        assert_eq!(result.unwrap(), 7);
        assert_eq!(calls.get(), 3);

        calls.set(0);
        let result = retry_while_locked(
            || -> io::Result<()> {
                calls.set(calls.get() + 1);
                Err(io::Error::from_raw_os_error(2))
            },
            20,
            Duration::ZERO,
        );
        assert_eq!(result.unwrap_err().raw_os_error(), Some(2));
        assert_eq!(calls.get(), 1);

        calls.set(0);
        let result = retry_while_locked(
            || -> io::Result<()> {
                calls.set(calls.get() + 1);
                Err(io::Error::from_raw_os_error(5))
            },
            3,
            Duration::ZERO,
        );
        assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
        assert_eq!(calls.get(), 4);
    }
}
