//! Game mode: whether a fullscreen game or a presentation is in front, read when
//! voice asks for a Tern verb that may bring Tern to the front. The decision is a pure function
//! of what Windows reports ([`decide`]), the same rule `tools/focus-watch` logs; the reads only
//! query state (no hooks, nothing that moves focus). There is no games list or always/never
//! setting yet, so only the first two checks of 5.4 apply.

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow};
use windows::Win32::UI::Shell::SHQueryUserNotificationState;
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetDesktopWindow, GetForegroundWindow, GetShellWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, WS_THICKFRAME,
};

/// A window or monitor rectangle in screen pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// What the decision looks at, read from the foreground window.
#[derive(Clone, Copy, Debug, Default)]
pub struct Inputs {
    /// `SHQueryUserNotificationState`, `None` when the call failed.
    pub quns: Option<i32>,
    /// `GetWindowRect` of the foreground window.
    pub window: Option<Rect>,
    /// `rcMonitor` of the monitor nearest to it.
    pub monitor: Option<Rect>,
    /// `WS_THICKFRAME` is in its style (a resizable window, not a fullscreen one).
    pub thick_frame: bool,
    /// It is the shell's window or the desktop.
    pub shell_or_desktop: bool,
    /// It belongs to this process.
    pub own: bool,
}

/// Game mode is on when QUNS is busy (2), D3D fullscreen (3) or presentation mode (4), or the
/// foreground window exactly covers its monitor without a thick frame and isn't the shell,
/// the desktop or ours (Chromium's `fullscreen_win.cc` rule).
pub fn decide(i: &Inputs) -> bool {
    let covers = matches!((i.window, i.monitor), (Some(w), Some(m)) if w == m);
    matches!(i.quns, Some(2..=4)) || (covers && !i.thick_frame && !i.shell_or_desktop && !i.own)
}

/// Whether game mode is on now.
pub fn in_game() -> bool {
    decide(&read())
}

fn read() -> Inputs {
    // SAFETY: plain queries; every out-parameter is a local that outlives its call.
    unsafe {
        let quns = SHQueryUserNotificationState().ok().map(|q| q.0);
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return Inputs { quns, ..Inputs::default() };
        }
        let mut wr = RECT::default();
        let window = GetWindowRect(fg, &mut wr).ok().map(|()| rect(wr));
        let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let monitor = GetMonitorInfoW(MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST), &mut mi)
            .as_bool()
            .then(|| rect(mi.rcMonitor));
        let style = GetWindowLongW(fg, GWL_STYLE) as u32;
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        Inputs {
            quns,
            window,
            monitor,
            thick_frame: style & WS_THICKFRAME.0 != 0,
            shell_or_desktop: fg == GetShellWindow() || fg == GetDesktopWindow(),
            own: pid == std::process::id(),
        }
    }
}

fn rect(r: RECT) -> Rect {
    Rect { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON: Rect = Rect { left: 0, top: 0, right: 2560, bottom: 1440 };

    fn covering() -> Inputs {
        Inputs { quns: Some(5), window: Some(MON), monitor: Some(MON), ..Inputs::default() }
    }

    #[test]
    fn quns_busy_d3d_and_presentation_are_game_mode() {
        for q in [2, 3, 4] {
            assert!(decide(&Inputs { quns: Some(q), ..Inputs::default() }), "quns {q}");
        }
        for q in [1, 5, 6, 7] {
            assert!(!decide(&Inputs { quns: Some(q), ..Inputs::default() }), "quns {q}");
        }
        assert!(!decide(&Inputs::default()));
    }

    #[test]
    fn a_frameless_window_covering_its_monitor_is_game_mode() {
        assert!(decide(&covering()));
        // Resizable (maximized), the shell or desktop, or our own window: not a game.
        assert!(!decide(&Inputs { thick_frame: true, ..covering() }));
        assert!(!decide(&Inputs { shell_or_desktop: true, ..covering() }));
        assert!(!decide(&Inputs { own: true, ..covering() }));
        // Off by a pixel, or no monitor read: not covering.
        let smaller = Rect { bottom: 1439, ..MON };
        assert!(!decide(&Inputs { window: Some(smaller), ..covering() }));
        assert!(!decide(&Inputs { monitor: None, ..covering() }));
        // QUNS still counts with a normal window in front.
        assert!(decide(&Inputs { quns: Some(3), thick_frame: true, ..covering() }));
    }
}
