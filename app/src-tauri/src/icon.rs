//! Tray icons drawn in code (a 32x32 microphone per service state) and the tray tooltip.

use engine::service::AppState;

/// Width and height of every tray icon.
pub const SIZE: u32 = 32;

/// Straight-alpha color, components 0..=1.
#[derive(Clone, Copy)]
struct Color {
    r: f32,
    g: f32,
    b: f32,
    a: f32,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color {
        r: r as f32 / 255.0,
        g: g as f32 / 255.0,
        b: b as f32 / 255.0,
        a: 1.0,
    }
}

/// Dark rim around every shape so the icon reads on light and dark taskbars.
const OUTLINE: Color = Color {
    r: 0.08,
    g: 0.08,
    b: 0.08,
    a: 0.85,
};
const OUTLINE_WIDTH: f32 = 1.3;
const WHITE: Color = rgb(0xf2, 0xf2, 0xf2);
const DIM: Color = rgb(0x9a, 0xa0, 0xa6);
const GREEN: Color = rgb(0x2e, 0xb8, 0x4b);
const AMBER: Color = rgb(0xf5, 0xa6, 0x23);
const GREY: Color = rgb(0x8a, 0x8a, 0x8a);
const YELLOW: Color = rgb(0xf2, 0xc2, 0x00);
const RED: Color = rgb(0xe5, 0x39, 0x35);
const BLUE: Color = rgb(0x5c, 0x9d, 0xff);

/// Samples per pixel along each axis (anti-aliasing).
const SS: u32 = 4;

/// A signed-distance function (pixel coordinates) and its fill colour.
type Shape = (fn(f32, f32) -> f32, Color);

/// The icon for `state` as RGBA bytes (straight alpha), `SIZE` x `SIZE`, rows top to bottom.
pub fn rgba(state: &AppState) -> Vec<u8> {
    let (mic, dot, slash, opacity) = match state {
        AppState::Loading => (DIM, None, false, 0.6),
        AppState::Listening => (WHITE, None, false, 1.0),
        AppState::Capturing => (GREEN, None, false, 1.0),
        AppState::Transcribing => (AMBER, None, false, 1.0),
        AppState::Muted => (GREY, None, true, 1.0),
        // Muted-like: grey, with a blue dot ("asleep") instead of the slash.
        AppState::Asleep => (GREY, Some(BLUE), false, 1.0),
        AppState::NeedsSetup(_) => (WHITE, Some(YELLOW), false, 1.0),
        AppState::Error(_) => (WHITE, Some(RED), false, 1.0),
    };
    let mut shapes: Vec<Shape> = vec![(mic_distance, mic)];
    if slash {
        shapes.push((slash_distance, WHITE));
    }
    if let Some(color) = dot {
        shapes.push((dot_distance, color));
    }

    let mut out = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            // Premultiplied sum over the samples.
            let mut sum = [0.0f32; 4];
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = x as f32 + (sx as f32 + 0.5) / SS as f32;
                    let py = y as f32 + (sy as f32 + 0.5) / SS as f32;
                    let mut c = [0.0f32; 4];
                    for (distance, fill) in &shapes {
                        let d = distance(px, py);
                        if d <= OUTLINE_WIDTH {
                            over(&mut c, OUTLINE);
                        }
                        if d <= 0.0 {
                            over(&mut c, *fill);
                        }
                    }
                    for (s, v) in sum.iter_mut().zip(c) {
                        *s += v;
                    }
                }
            }
            let n = (SS * SS) as f32;
            let a = sum[3] / n * opacity;
            let straight = |v: f32| {
                if sum[3] > 0.0 { v / sum[3] } else { 0.0 }
            };
            out.extend([
                to_byte(straight(sum[0])),
                to_byte(straight(sum[1])),
                to_byte(straight(sum[2])),
                to_byte(a),
            ]);
        }
    }
    out
}

/// Paints `src` over the premultiplied color `dst`.
fn over(dst: &mut [f32; 4], src: Color) {
    let k = 1.0 - src.a;
    dst[0] = src.r * src.a + dst[0] * k;
    dst[1] = src.g * src.a + dst[1] * k;
    dst[2] = src.b * src.a + dst[2] * k;
    dst[3] = src.a + dst[3] * k;
}

fn to_byte(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Distance from (px, py) to the segment a–b.
fn segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let (pax, pay) = (px - ax, py - ay);
    let (bax, bay) = (bx - ax, by - ay);
    let h = ((pax * bax + pay * bay) / (bax * bax + bay * bay)).clamp(0.0, 1.0);
    (pax - bax * h).hypot(pay - bay * h)
}

/// Signed distance to the microphone: capsule, U-shaped holder, stem and base (negative inside).
fn mic_distance(x: f32, y: f32) -> f32 {
    let body = segment(x, y, 16.0, 9.5, 16.0, 13.5) - 5.0;
    let holder = if y >= 14.0 {
        ((x - 16.0).hypot(y - 14.0) - 8.5).abs() - 1.25
    } else {
        (x - 7.5).hypot(y - 14.0).min((x - 24.5).hypot(y - 14.0)) - 1.25
    };
    let stem = segment(x, y, 16.0, 22.5, 16.0, 27.0) - 1.25;
    let base = segment(x, y, 11.0, 27.5, 21.0, 27.5) - 1.25;
    body.min(holder).min(stem).min(base)
}

/// The "muted" slash, top left to bottom right.
fn slash_distance(x: f32, y: f32) -> f32 {
    segment(x, y, 5.0, 4.0, 27.0, 28.0) - 1.5
}

/// The status dot in the bottom right corner.
fn dot_distance(x: f32, y: f32) -> f32 {
    (x - 25.0).hypot(y - 25.0) - 5.5
}

/// The app's name as shown: tray tooltip, settings window, Task Manager (`productName` in
/// tauri.conf.json). The exe, data folders and ids use `rogerroger`.
pub const APP_NAME: &str = "Roger Roger";

/// Tray tooltip text, e.g. `Roger Roger: listening for "hey jarvis"`, with `note` (the microphone
/// fallback, why the push-to-talk key or the start-at-login entry isn't working) below it.
/// Windows shows at most 127 characters.
pub fn tooltip(state: &AppState, phrases: &[String], note: Option<&str>) -> String {
    let what = match state {
        AppState::Loading => "loading…".to_string(),
        AppState::Listening if phrases.is_empty() => "listening".to_string(),
        AppState::Listening => {
            let quoted: Vec<String> = phrases.iter().map(|p| format!("\"{p}\"")).collect();
            format!("listening for {}", quoted.join(" or "))
        }
        AppState::Capturing => "listening to you…".to_string(),
        AppState::Transcribing => "transcribing…".to_string(),
        AppState::Muted => "muted".to_string(),
        AppState::Asleep => "asleep (say \"wake up\")".to_string(),
        AppState::NeedsSetup(why) => format!("setup needed: {why}"),
        AppState::Error(why) => why.clone(),
    };
    let mut text = format!("{APP_NAME}: {what}");
    if let Some(note) = note {
        text.push('\n');
        text.push_str(note);
    }
    const MAX: usize = 127;
    if text.chars().count() <= MAX {
        return text;
    }
    let mut cut: String = text.chars().take(MAX - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_states() -> Vec<AppState> {
        vec![
            AppState::Loading,
            AppState::Listening,
            AppState::Capturing,
            AppState::Transcribing,
            AppState::Muted,
            AppState::Asleep,
            AppState::NeedsSetup("models missing".into()),
            AppState::Error("microphone blocked".into()),
        ]
    }

    fn pixel(img: &[u8], x: u32, y: u32) -> [u8; 4] {
        let i = ((y * SIZE + x) * 4) as usize;
        [img[i], img[i + 1], img[i + 2], img[i + 3]]
    }

    #[test]
    fn every_icon_is_32x32_with_clear_corners() {
        for s in all_states() {
            let img = rgba(&s);
            assert_eq!(img.len(), (SIZE * SIZE * 4) as usize, "{s:?}");
            assert_eq!(pixel(&img, 0, 0)[3], 0, "{s:?}");
            assert_eq!(pixel(&img, 31, 0)[3], 0, "{s:?}");
        }
    }

    #[test]
    fn mic_body_has_the_state_color() {
        let body = |s: &AppState| pixel(&rgba(s), 16, 8);
        assert_eq!(body(&AppState::Listening), [0xf2, 0xf2, 0xf2, 255]);
        assert_eq!(body(&AppState::Capturing), [0x2e, 0xb8, 0x4b, 255]);
        assert_eq!(body(&AppState::Transcribing), [0xf5, 0xa6, 0x23, 255]);
        let loading = body(&AppState::Loading);
        assert!(loading[3] < 200, "loading is dim: {loading:?}");
    }

    #[test]
    fn every_state_looks_different() {
        let icons: Vec<Vec<u8>> = all_states().iter().map(rgba).collect();
        for i in 0..icons.len() {
            for j in i + 1..icons.len() {
                assert_ne!(icons[i], icons[j], "states {i} and {j}");
            }
        }
    }

    #[test]
    fn dots_mark_setup_and_error() {
        let dot = |s: &AppState| pixel(&rgba(s), 25, 25);
        assert_eq!(dot(&AppState::NeedsSetup(String::new())), [0xf2, 0xc2, 0x00, 255]);
        assert_eq!(dot(&AppState::Error(String::new())), [0xe5, 0x39, 0x35, 255]);
        assert_eq!(dot(&AppState::Asleep), [0x5c, 0x9d, 0xff, 255]);
        // Asleep is grey like muted, without its slash.
        assert_eq!(pixel(&rgba(&AppState::Asleep), 16, 8), [0x8a, 0x8a, 0x8a, 255]);
        assert_eq!(pixel(&rgba(&AppState::Asleep), 7, 6)[3], 0);
    }

    #[test]
    fn muted_has_a_slash() {
        // On the slash, away from the mic body.
        let p = pixel(&rgba(&AppState::Muted), 7, 6);
        assert_eq!(p, [0xf2, 0xf2, 0xf2, 255]);
        assert_eq!(pixel(&rgba(&AppState::Listening), 7, 6)[3], 0);
    }

    #[test]
    fn tooltips() {
        let phrases = vec!["hey jarvis".to_string()];
        assert_eq!(
            tooltip(&AppState::Listening, &phrases, None),
            "Roger Roger: listening for \"hey jarvis\""
        );
        let two = vec!["hey jarvis".to_string(), "computer".to_string()];
        assert_eq!(
            tooltip(&AppState::Listening, &two, None),
            "Roger Roger: listening for \"hey jarvis\" or \"computer\""
        );
        assert_eq!(tooltip(&AppState::Muted, &phrases, None), "Roger Roger: muted");
        assert_eq!(tooltip(&AppState::Asleep, &phrases, None), "Roger Roger: asleep (say \"wake up\")");
        assert_eq!(
            tooltip(&AppState::NeedsSetup("no wake word".into()), &[], None),
            "Roger Roger: setup needed: no wake word"
        );
        // The microphone fallback fits under the longest usual first line, uncut.
        let fallback = "Studio USB Mic isn't connected: using Gaming Headset";
        let both = tooltip(&AppState::Listening, &two, Some(fallback));
        assert_eq!(both, format!("Roger Roger: listening for \"hey jarvis\" or \"computer\"\n{fallback}"));
        let note = "Push-to-talk key F13 couldn't be registered.";
        assert_eq!(
            tooltip(&AppState::Muted, &phrases, Some(note)),
            "Roger Roger: muted\nPush-to-talk key F13 couldn't be registered."
        );
        let long = tooltip(&AppState::Error("x".repeat(300)), &[], None);
        assert_eq!(long.chars().count(), 127);
        assert!(long.ends_with('…'));
    }
}
