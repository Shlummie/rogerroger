//! Process priority and the start-at-login entry
//! (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `rogerroger`).

use std::path::Path;

use anyhow::{Context, Result};
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RegDeleteKeyValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, SetPriorityClass,
};
use windows::core::{PCWSTR, w};

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("rogerroger");

/// The game wins resources (hard rule 3): the whole process runs below normal priority.
pub fn lower_priority() {
    // SAFETY: the pseudo handle of this process; nothing to free.
    let _ = unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
}

/// The command Windows runs at login: `"<exe>" --background` (never opens a window).
pub fn run_command(exe: &Path) -> String {
    format!("\"{}\" --background", exe.display())
}

/// Writes or removes the `Run` value for this program.
pub fn set_start_at_login(on: bool) -> Result<()> {
    if on {
        let exe = std::env::current_exe().context("finding this program's path")?;
        let data: Vec<u16> = run_command(&exe)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `data` is a NUL-terminated UTF-16 string that outlives the call; the size is
        // in bytes and includes the terminator.
        let err = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                RUN_VALUE,
                REG_SZ.0,
                Some(data.as_ptr().cast()),
                (data.len() * size_of::<u16>()) as u32,
            )
        };
        err.ok().context("writing the start-at-login entry")
    } else {
        // SAFETY: constant NUL-terminated strings.
        let err = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE) };
        if err == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        err.ok().context("removing the start-at-login entry")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_command_quotes_the_path() {
        let exe = Path::new(r"C:\Users\me\AppData\Local\Roger Roger\rogerroger.exe");
        assert_eq!(
            run_command(exe),
            r#""C:\Users\me\AppData\Local\Roger Roger\rogerroger.exe" --background"#
        );
    }
}
