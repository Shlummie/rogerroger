//! The game-mode decision as a pure function of its inputs.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn contains(&self, other: &Rect) -> bool {
        self.left <= other.left
            && self.top <= other.top
            && self.right >= other.right
            && self.bottom >= other.bottom
    }
}

/// `SHQueryUserNotificationState` values (QUERY_USER_NOTIFICATION_STATE).
pub fn quns_name(value: i32) -> &'static str {
    match value {
        1 => "notPresent",
        2 => "busy",
        3 => "runningD3dFullScreen",
        4 => "presentationMode",
        5 => "acceptsNotifications",
        6 => "quietTime",
        7 => "app",
        _ => "unknown",
    }
}

/// Everything the decision looks at, read once per second from the foreground window.
#[derive(Debug, Clone)]
pub struct Inputs<'a> {
    /// `SHQueryUserNotificationState`, `None` when the call failed.
    pub quns: Option<i32>,
    /// `GetWindowRect` of the foreground window.
    pub window_rect: Option<Rect>,
    /// `rcMonitor` of `MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)`.
    pub monitor_rect: Option<Rect>,
    /// `WS_THICKFRAME` present in the window style.
    pub thick_frame: bool,
    /// The foreground window is `GetShellWindow()`.
    pub is_shell: bool,
    /// The foreground window is `GetDesktopWindow()`.
    pub is_desktop: bool,
    /// The foreground window belongs to our own process.
    pub is_own: bool,
    /// File name of the foreground process, e.g. `game.exe`.
    pub exe: Option<&'a str>,
    /// The games list (exe file names, compared case-insensitively).
    pub games: &'a [String],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Reason {
    /// QUNS is busy (2), D3D fullscreen (3) or presentation mode (4).
    Quns,
    /// The window rect equals its monitor rect, without a thick frame, and isn't the shell,
    /// the desktop or our own window (Chromium's `fullscreen_win.cc` rule).
    CoversMonitor,
    /// The foreground exe is on the games list.
    GamesList,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Decision {
    pub fullscreen: bool,
    pub reasons: Vec<Reason>,
}

/// The window exactly covers its monitor.
pub fn exact_cover(window: Option<Rect>, monitor: Option<Rect>) -> bool {
    matches!((window, monitor), (Some(w), Some(m)) if w == m)
}

pub fn decide(i: &Inputs<'_>) -> Decision {
    let mut reasons = Vec::new();
    if matches!(i.quns, Some(2..=4)) {
        reasons.push(Reason::Quns);
    }
    if exact_cover(i.window_rect, i.monitor_rect)
        && !i.thick_frame
        && !i.is_shell
        && !i.is_desktop
        && !i.is_own
    {
        reasons.push(Reason::CoversMonitor);
    }
    if let Some(exe) = i.exe
        && i.games.iter().any(|g| g.eq_ignore_ascii_case(exe))
    {
        reasons.push(Reason::GamesList);
    }
    Decision {
        fullscreen: !reasons.is_empty(),
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MON: Rect = Rect {
        left: 0,
        top: 0,
        right: 2560,
        bottom: 1440,
    };

    fn desktop_app<'a>(games: &'a [String]) -> Inputs<'a> {
        Inputs {
            quns: Some(5),
            window_rect: Some(Rect {
                left: 100,
                top: 100,
                right: 1200,
                bottom: 900,
            }),
            monitor_rect: Some(MON),
            thick_frame: true,
            is_shell: false,
            is_desktop: false,
            is_own: false,
            exe: Some("code.exe"),
            games,
        }
    }

    #[test]
    fn normal_window_is_not_fullscreen() {
        let d = decide(&desktop_app(&[]));
        assert!(!d.fullscreen);
        assert!(d.reasons.is_empty());
    }

    #[test]
    fn quns_busy_d3d_and_presentation_count() {
        for q in [2, 3, 4] {
            let i = Inputs {
                quns: Some(q),
                ..desktop_app(&[])
            };
            assert_eq!(decide(&i).reasons, vec![Reason::Quns], "quns {q}");
        }
        for q in [1, 5, 6, 7] {
            let i = Inputs {
                quns: Some(q),
                ..desktop_app(&[])
            };
            assert!(!decide(&i).fullscreen, "quns {q}");
        }
        let failed = Inputs {
            quns: None,
            ..desktop_app(&[])
        };
        assert!(!decide(&failed).fullscreen);
    }

    #[test]
    fn borderless_window_covering_monitor_counts() {
        let i = Inputs {
            window_rect: Some(MON),
            thick_frame: false,
            ..desktop_app(&[])
        };
        assert_eq!(decide(&i).reasons, vec![Reason::CoversMonitor]);
    }

    #[test]
    fn second_monitor_cover_counts() {
        let mon2 = Rect {
            left: 2560,
            top: 0,
            right: 4480,
            bottom: 1080,
        };
        let i = Inputs {
            window_rect: Some(mon2),
            monitor_rect: Some(mon2),
            thick_frame: false,
            ..desktop_app(&[])
        };
        assert!(decide(&i).fullscreen);
    }

    #[test]
    fn cover_is_rejected_for_thick_frame_shell_desktop_and_own() {
        let base = Inputs {
            window_rect: Some(MON),
            thick_frame: false,
            ..desktop_app(&[])
        };
        let cases = [
            Inputs {
                thick_frame: true,
                ..base.clone()
            },
            Inputs {
                is_shell: true,
                ..base.clone()
            },
            Inputs {
                is_desktop: true,
                ..base.clone()
            },
            Inputs {
                is_own: true,
                ..base.clone()
            },
        ];
        for c in &cases {
            assert!(!decide(c).fullscreen, "{c:?}");
        }
    }

    #[test]
    fn maximized_window_overhanging_the_monitor_is_not_an_exact_cover() {
        // A maximized window's rect overhangs the monitor by its frame width.
        let i = Inputs {
            window_rect: Some(Rect {
                left: -8,
                top: -8,
                right: 2568,
                bottom: 1448,
            }),
            thick_frame: false,
            ..desktop_app(&[])
        };
        assert!(!decide(&i).fullscreen);
        assert!(i.window_rect.unwrap().contains(&MON));
    }

    #[test]
    fn games_list_matches_case_insensitively() {
        let games = vec!["Cyberpunk2077.exe".to_string()];
        let i = Inputs {
            exe: Some("cyberpunk2077.EXE"),
            ..desktop_app(&games)
        };
        assert_eq!(decide(&i).reasons, vec![Reason::GamesList]);
        let other = Inputs {
            exe: None,
            ..desktop_app(&games)
        };
        assert!(!decide(&other).fullscreen);
    }

    #[test]
    fn all_reasons_are_reported() {
        let games = vec!["game.exe".to_string()];
        let i = Inputs {
            quns: Some(3),
            window_rect: Some(MON),
            thick_frame: false,
            exe: Some("game.exe"),
            ..desktop_app(&games)
        };
        let d = decide(&i);
        assert!(d.fullscreen);
        assert_eq!(
            d.reasons,
            vec![Reason::Quns, Reason::CoversMonitor, Reason::GamesList]
        );
    }

    #[test]
    fn missing_rects_never_cover() {
        assert!(!exact_cover(None, Some(MON)));
        assert!(!exact_cover(Some(MON), None));
        assert!(exact_cover(Some(MON), Some(MON)));
    }

    #[test]
    fn quns_names() {
        assert_eq!(quns_name(3), "runningD3dFullScreen");
        assert_eq!(quns_name(99), "unknown");
    }
}
