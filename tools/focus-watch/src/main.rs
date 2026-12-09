//! focus-watch: logs foreground changes and new top-level windows as JSON lines, plus once per
//! second the game-mode inputs. Console only; it creates no window.
#![deny(clippy::disallowed_methods)]

mod fullscreen;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, LineWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::Parser;
use serde::Serialize;
use serde_json::{Value, json};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, GetCurrentThreadId, OpenProcess, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Shell::SHQueryUserNotificationState;
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, EVENT_OBJECT_CREATE, EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED,
    EVENT_SYSTEM_FOREGROUND, GA_ROOT, GWL_STYLE, GetAncestor, GetClassNameW, GetDesktopWindow,
    GetForegroundWindow, GetMessageW, GetShellWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible, KillTimer, MSG, OBJID_WINDOW,
    PostThreadMessageW, SetTimer, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_QUIT,
    WM_TIMER, WS_THICKFRAME,
};
use windows::core::{BOOL, PWSTR};

use fullscreen::{Inputs, Rect, decide, exact_cover, quns_name};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Log foreground changes, new top-level windows and game-mode inputs as JSON lines"
)]
struct Args {
    /// Write JSON lines to this file (default: stdout). The summary goes to stderr either way.
    #[arg(long)]
    out: Option<PathBuf>,
    /// Stop after this many seconds (default: run until Ctrl+C).
    #[arg(long)]
    seconds: Option<u64>,
    /// Don't write the once-per-second `state` lines.
    #[arg(long)]
    no_state: bool,
    /// An exe file name on the games list, e.g. --game eldenring.exe. Repeatable.
    #[arg(long = "game")]
    games: Vec<String>,
}

#[derive(Default, Serialize)]
struct Counts {
    foreground: u64,
    create: u64,
    show: u64,
    uncloaked: u64,
}

struct Watch {
    out: Box<dyn Write>,
    per_process: BTreeMap<String, Counts>,
    lines: u64,
}

thread_local! {
    // WinEvent callbacks (out of context) run on this thread inside GetMessageW.
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);
/// Set once the summary line is written and flushed (see `on_ctrl`).
static SUMMARY_WRITTEN: AtomicBool = AtomicBool::new(false);

fn emit(value: &Value) {
    WATCH.with(|w| {
        if let Some(w) = w.borrow_mut().as_mut() {
            // A failed write (disk full, closed pipe) must not panic inside a Win32 callback.
            let _ = writeln!(w.out, "{value}");
            w.lines += 1;
        }
    });
}

fn main() -> Result<()> {
    // Without this, GetWindowRect/GetMonitorInfo return DPI-virtualized coordinates on scaled
    // monitors (2560x1440 at 125% reads as 2048x1152), which breaks the exact-cover comparison.
    let dpi_aware =
        unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) }
            .is_ok();
    let args = Args::parse();
    let out: Box<dyn Write> = match &args.out {
        Some(path) => {
            if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(dir)
                    .with_context(|| format!("creating {}", dir.display()))?;
            }
            let file =
                File::create(path).with_context(|| format!("creating {}", path.display()))?;
            Box::new(LineWriter::new(file))
        }
        None => Box::new(LineWriter::new(io::stdout())),
    };
    WATCH.with(|w| {
        *w.borrow_mut() = Some(Watch {
            out,
            per_process: BTreeMap::new(),
            lines: 0,
        })
    });

    let started = Instant::now();
    let deadline = args.seconds.map(|s| started + Duration::from_secs(s));
    unsafe {
        MAIN_THREAD.store(GetCurrentThreadId(), Ordering::SeqCst);
        SetConsoleCtrlHandler(Some(on_ctrl), true).context("SetConsoleCtrlHandler")?;
    }

    emit(&json!({
        "t": utc_now(),
        "event": "start",
        "version": env!("CARGO_PKG_VERSION"),
        "pid": unsafe { GetCurrentProcessId() },
        "seconds": args.seconds,
        "state": !args.no_state,
        "games": args.games,
        "dpiAware": dpi_aware,
    }));

    let events = [
        EVENT_SYSTEM_FOREGROUND,
        EVENT_OBJECT_CREATE,
        EVENT_OBJECT_SHOW,
        EVENT_OBJECT_UNCLOAKED,
    ];
    let mut hooks: Vec<HWINEVENTHOOK> = Vec::new();
    for ev in events {
        let hook = unsafe {
            SetWinEventHook(
                ev,
                ev,
                None,
                Some(on_win_event),
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        anyhow::ensure!(!hook.is_invalid(), "SetWinEventHook(0x{ev:04x}) failed");
        hooks.push(hook);
    }

    let timer = unsafe { SetTimer(None, 0, 1000, None) };
    anyhow::ensure!(timer != 0, "SetTimer failed");
    if !args.no_state {
        emit(&state_line(&args.games));
    }

    let mut msg = MSG::default();
    loop {
        let r = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if r.0 == 0 || r.0 == -1 || msg.message == WM_QUIT {
            break;
        }
        if msg.message == WM_TIMER {
            if !args.no_state {
                emit(&state_line(&args.games));
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
        }
    }

    unsafe {
        let _ = KillTimer(None, timer);
        for hook in hooks {
            let _ = UnhookWinEvent(hook);
        }
    }

    let elapsed = started.elapsed().as_secs_f64();
    WATCH.with(|w| {
        let mut guard = w.borrow_mut();
        let Some(watch) = guard.as_mut() else { return };
        let summary = json!({
            "t": utc_now(),
            "event": "summary",
            "seconds": (elapsed * 10.0).round() / 10.0,
            "perProcess": watch.per_process,
        });
        let _ = writeln!(watch.out, "{summary}");
        let _ = watch.out.flush();
        SUMMARY_WRITTEN.store(true, Ordering::SeqCst);
        print_summary(&watch.per_process, elapsed, watch.lines);
    });
    Ok(())
}

fn print_summary(per_process: &BTreeMap<String, Counts>, elapsed: f64, lines: u64) {
    let total_fg: u64 = per_process.values().map(|c| c.foreground).sum();
    let total_create: u64 = per_process.values().map(|c| c.create).sum();
    let total_show: u64 = per_process.values().map(|c| c.show).sum();
    let total_uncloak: u64 = per_process.values().map(|c| c.uncloaked).sum();
    eprintln!("focus-watch: {elapsed:.1} s, {lines} lines");
    eprintln!(
        "foreground changes: {total_fg}; new top-level windows: shown {total_show}, uncloaked {total_uncloak} (created {total_create}, including hidden ones such as IME windows)"
    );
    if per_process.is_empty() {
        eprintln!("(no events)");
        return;
    }
    eprintln!(
        "{:<40} {:>10} {:>8} {:>8} {:>10}",
        "process", "foreground", "created*", "shown", "uncloaked"
    );
    for (exe, c) in per_process {
        eprintln!(
            "{:<40} {:>10} {:>8} {:>8} {:>10}",
            exe, c.foreground, c.create, c.show, c.uncloaked
        );
    }
    eprintln!("* created counts hidden windows too; only shown and uncloaked windows appear on screen.");
}

unsafe extern "system" fn on_ctrl(ctrl_type: u32) -> BOOL {
    // Ctrl+C, Ctrl+Break, console close: end the message loop so the summary is written.
    let tid = MAIN_THREAD.load(Ordering::SeqCst);
    unsafe {
        let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
    }
    // On console window close Windows ends the process as soon as this handler returns, so
    // wait (up to 4 of the 5 s it allows) until main has written the summary. Logoff and
    // shutdown events normally don't arrive: this process loads user32.dll.
    if ctrl_type != CTRL_C_EVENT && ctrl_type != CTRL_BREAK_EVENT {
        let until = Instant::now() + Duration::from_secs(4);
        while !SUMMARY_WRITTEN.load(Ordering::SeqCst) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    BOOL(1)
}

unsafe extern "system" fn on_win_event(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.is_invalid() || id_object != OBJID_WINDOW.0 || id_child != CHILDID_SELF as i32 {
        return;
    }
    // Top-level windows only.
    if unsafe { GetAncestor(hwnd, GA_ROOT) } != hwnd {
        return;
    }
    let name = match event {
        EVENT_SYSTEM_FOREGROUND => "foreground",
        EVENT_OBJECT_CREATE => "create",
        EVENT_OBJECT_SHOW => "show",
        EVENT_OBJECT_UNCLOAKED => "uncloaked",
        _ => return,
    };
    let info = window_info(hwnd);
    let key = info
        .exe
        .clone()
        .unwrap_or_else(|| format!("pid {}", info.pid));
    WATCH.with(|w| {
        if let Some(w) = w.borrow_mut().as_mut() {
            let c = w.per_process.entry(key).or_default();
            match event {
                EVENT_SYSTEM_FOREGROUND => c.foreground += 1,
                EVENT_OBJECT_CREATE => c.create += 1,
                EVENT_OBJECT_SHOW => c.show += 1,
                _ => c.uncloaked += 1,
            }
        }
    });
    emit(&json!({
        "t": utc_now(),
        "event": name,
        "hwnd": hwnd_hex(hwnd),
        "pid": info.pid,
        "exe": info.exe,
        "class": info.class,
        "title": info.title,
        "visible": unsafe { IsWindowVisible(hwnd) }.as_bool(),
    }));
}

struct WindowInfo {
    pid: u32,
    exe: Option<String>,
    class: String,
    title: String,
}

fn window_info(hwnd: HWND) -> WindowInfo {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let mut buf = [0u16; 512];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) }.max(0) as usize;
    let class = String::from_utf16_lossy(&buf[..n]);
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
    let title = String::from_utf16_lossy(&buf[..n]);
    WindowInfo {
        pid,
        exe: process_exe(pid),
        class,
        title,
    }
}

/// File name of a process's image, e.g. `explorer.exe`; `None` if it can't be opened.
fn process_exe(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let r =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        Some(path.rsplit(['\\', '/']).next().unwrap_or(&path).to_string())
    }
}

fn to_rect(r: RECT) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn state_line(games: &[String]) -> Value {
    let quns = unsafe { SHQueryUserNotificationState() }.ok().map(|q| q.0);
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_invalid() {
        let d = decide(&Inputs {
            quns,
            window_rect: None,
            monitor_rect: None,
            thick_frame: false,
            is_shell: false,
            is_desktop: false,
            is_own: false,
            exe: None,
            games,
        });
        return json!({
            "t": utc_now(), "event": "state", "quns": quns, "qunsName": quns.map(quns_name),
            "fg": null, "fullscreen": d.fullscreen, "reasons": d.reasons,
        });
    }
    let info = window_info(fg);
    let mut wr = RECT::default();
    let window_rect = unsafe { GetWindowRect(fg, &mut wr) }
        .ok()
        .map(|_| to_rect(wr));
    let monitor_rect = unsafe {
        let mon = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(mon, &mut mi)
            .as_bool()
            .then(|| to_rect(mi.rcMonitor))
    };
    let style = unsafe { GetWindowLongW(fg, GWL_STYLE) } as u32;
    let thick_frame = style & WS_THICKFRAME.0 != 0;
    let is_shell = unsafe { GetShellWindow() } == fg;
    let is_desktop = unsafe { GetDesktopWindow() } == fg;
    let is_own = info.pid == unsafe { GetCurrentProcessId() };
    let d = decide(&Inputs {
        quns,
        window_rect,
        monitor_rect,
        thick_frame,
        is_shell,
        is_desktop,
        is_own,
        exe: info.exe.as_deref(),
        games,
    });
    json!({
        "t": utc_now(),
        "event": "state",
        "quns": quns,
        "qunsName": quns.map(quns_name),
        "fg": {
            "hwnd": hwnd_hex(fg),
            "pid": info.pid,
            "exe": info.exe,
            "class": info.class,
            "title": info.title,
            "rect": window_rect,
            "monitorRect": monitor_rect,
            "exactCover": exact_cover(window_rect, monitor_rect),
            "containsMonitor": matches!((window_rect, monitor_rect), (Some(w), Some(m)) if w.contains(&m)),
            "thickFrame": thick_frame,
            "style": format!("0x{style:08x}"),
            "isShell": is_shell,
            "isDesktop": is_desktop,
        },
        "fullscreen": d.fullscreen,
        "reasons": d.reasons,
    })
}

fn hwnd_hex(hwnd: HWND) -> String {
    format!("0x{:x}", hwnd.0 as usize)
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
fn utc_now() -> String {
    let d = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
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
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        sod / 3600,
        sod % 3600 / 60,
        sod % 60,
        d.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn utc_format_shape() {
        let s = super::utc_now();
        assert_eq!(s.len(), 24, "{s}");
        assert!(s.ends_with('Z') && s.as_bytes()[10] == b'T', "{s}");
    }
}
