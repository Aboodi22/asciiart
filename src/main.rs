use std::fmt::Write as _;
use std::io::{stdout, BufWriter, Write};
use std::time::Duration;

use crossterm::{
    cursor::{Hide, Show},
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute, queue,
    style::Print,
    terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen},
};
use nokhwa::{
    pixel_format::RgbFormat,
    utils::{CameraIndex, RequestedFormat, RequestedFormatType},
    Camera,
};

// Dark -> bright.
const RAMP: &[u8] =
    b" .'`^\",:;Il!i><~+_-?][}{1)(|\\/tfjrxnuvczXYUJCLQ0OZmwqpdbkhao*#MW&8%B@$";

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Mono,  // classic white-on-black ASCII
    Color, // ASCII characters tinted with the real (boosted) colors
}

#[derive(Clone, Copy)]
struct Opts {
    mode: Mode,
    mirror: bool,
    invert: bool,
    sat: f32,    // color saturation boost
    bright: f32, // minimum brightness of colored characters (0..1)
}

#[inline]
fn luma(p: [f32; 3]) -> f32 {
    0.299 * p[0] + 0.587 * p[1] + 0.114 * p[2]
}

fn rgb_to_hsv(p: [f32; 3]) -> (f32, f32, f32) {
    let (r, g, b) = (p[0] / 255.0, p[1] / 255.0, p[2] / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d == 0.0 {
        0.0
    } else if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    (h, if max == 0.0 { 0.0 } else { d / max }, max)
}

fn hsv_to_rgb(h: f32, s: f32, v: f32) -> [f32; 3] {
    let c = v * s;
    let x = c * (1.0 - ((h % 2.0) - 1.0).abs());
    let m = v - c;
    let (r, g, b) = match h as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    [(r + m) * 255.0, (g + m) * 255.0, (b + m) * 255.0]
}

/// Box-average a crop region of the RGB frame down to a tw x th grid.
#[allow(clippy::too_many_arguments)]
fn downsample(
    rgb: &[u8], fw: usize,
    ox: usize, oy: usize, rw: usize, rh: usize,
    tw: usize, th: usize, mirror: bool,
) -> Vec<[f32; 3]> {
    let mut out = Vec::with_capacity(tw * th);
    for ty in 0..th {
        let y0 = oy + ty * rh / th;
        let y1 = (oy + ((ty + 1) * rh) / th).max(y0 + 1);
        for tx in 0..tw {
            let sx = if mirror { tw - 1 - tx } else { tx };
            let x0 = ox + sx * rw / tw;
            let x1 = (ox + ((sx + 1) * rw) / tw).max(x0 + 1);
            let (mut r, mut g, mut b, mut n) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for y in y0..y1 {
                let row = y * fw;
                for x in x0..x1 {
                    let i = (row + x) * 3;
                    r += rgb[i] as f32;
                    g += rgb[i + 1] as f32;
                    b += rgb[i + 2] as f32;
                    n += 1.0;
                }
            }
            out.push([r / n, g / n, b / n]);
        }
    }
    out
}

/// Render one frame filling the WHOLE terminal (the camera image is center-cropped to match).
fn render(rgb: &[u8], fw: usize, fh: usize, cols: usize, rows: usize, o: Opts) -> String {
    // A cell is ~1 wide x 2 tall (in "pixels"), so the terminal's pixel aspect is cols : rows*2.
    let target = cols as f32 / (rows as f32 * 2.0);
    let src = fw as f32 / fh as f32;
    let (rw, rh) = if src > target {
        (((fh as f32 * target) as usize).clamp(1, fw), fh)
    } else {
        (fw, ((fw as f32 / target) as usize).clamp(1, fh))
    };
    let (ox, oy) = ((fw - rw) / 2, (fh - rh) / 2);

    let mut px = downsample(rgb, fw, ox, oy, rw, rh, cols, rows, o.mirror);
    let n = px.len() as f32;

    // Gray-world white balance: removes the yellow cast from indoor lighting.
    let avg = px.iter().fold([0.0f32; 3], |a, p| [a[0] + p[0], a[1] + p[1], a[2] + p[2]]);
    let avg = [avg[0] / n, avg[1] / n, avg[2] / n];
    let gray = (avg[0] + avg[1] + avg[2]) / 3.0;
    let gain: Vec<f32> = avg.iter().map(|a| (gray / a.max(1.0)).clamp(0.6, 1.7)).collect();
    for p in px.iter_mut() {
        for c in 0..3 {
            p[c] = (p[c] * gain[c]).min(255.0);
        }
    }

    // Auto-contrast: stretch the 2nd..98th luma percentiles to the full range.
    let mut ls: Vec<f32> = px.iter().map(|p| luma(*p)).collect();
    ls.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let lo = ls[ls.len() * 2 / 100];
    let hi = ls[(ls.len() * 98 / 100).min(ls.len() - 1)];
    let span = (hi - lo).max(24.0);
    for p in px.iter_mut() {
        for c in p.iter_mut() {
            let mut v = ((*c - lo) / span).clamp(0.0, 1.0).powf(0.85) * 255.0;
            if o.invert {
                v = 255.0 - v;
            }
            *c = v;
        }
    }

    let q = |c: f32| (c.clamp(0.0, 255.0) as u8) & 0xFC; // light quantization -> fewer escape codes
    let mut s = String::with_capacity(cols * rows * 22);

    for cy in 0..rows {
        let _ = write!(s, "\x1b[{};1H", cy + 1);
        let mut last: Option<(u8, u8, u8)> = None;
        for cx in 0..cols {
            let p = px[cy * cols + cx];
            // The character always comes from the real brightness.
            let l = luma(p) / 255.0;
            let i = ((l * (RAMP.len() - 1) as f32).round() as usize).min(RAMP.len() - 1);

            if o.mode == Mode::Color {
                // Vivid + bright: boost saturation, and lift dark colors so every character is visible.
                let (h, sat, v) = rgb_to_hsv(p);
                let v2 = o.bright + (1.0 - o.bright) * v;
                let c = hsv_to_rgb(h, (sat * o.sat).min(1.0), v2);
                let key = (q(c[0]), q(c[1]), q(c[2]));
                if last != Some(key) {
                    let _ = write!(s, "\x1b[38;2;{};{};{}m", key.0, key.1, key.2);
                    last = Some(key);
                }
            }
            s.push(RAMP[i] as char);
        }
        s.push_str("\x1b[0m");
    }
    s
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let requested =
        RequestedFormat::new::<RgbFormat>(RequestedFormatType::AbsoluteHighestFrameRate);
    let mut cam = Camera::new(CameraIndex::Index(0), requested)?;
    cam.open_stream()?;

    let mut out = BufWriter::with_capacity(1 << 20, stdout());
    terminal::enable_raw_mode()?;
    execute!(out, EnterAlternateScreen, Hide, Clear(ClearType::All))?;

    let mut o = Opts { mode: Mode::Color, mirror: true, invert: false, sat: 1.5, bright: 0.45 };
    let mut last_size = (0u16, 0u16);

    let result: Result<(), Box<dyn std::error::Error>> = (|| loop {
        while event::poll(Duration::from_millis(0))? {
            if let Event::Key(k) = event::read()? {
                // Windows sends Press AND Release events: only react to Press.
                if k.kind != KeyEventKind::Press {
                    continue;
                }
                if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
                    return Ok(());
                }
                match k.code {
                    KeyCode::Char('q') | KeyCode::Esc => return Ok(()),
                    KeyCode::Char('c') | KeyCode::Char(' ') => {
                        o.mode = if o.mode == Mode::Mono { Mode::Color } else { Mode::Mono }
                    }
                    KeyCode::Char('1') => o.mode = Mode::Mono,
                    KeyCode::Char('2') => o.mode = Mode::Color,
                    KeyCode::Char('m') => o.mirror = !o.mirror,
                    KeyCode::Char('i') => o.invert = !o.invert,
                    KeyCode::Char('+') | KeyCode::Char('=') => o.sat = (o.sat + 0.1).min(3.0),
                    KeyCode::Char('-') => o.sat = (o.sat - 0.1).max(0.0),
                    KeyCode::Char(']') => o.bright = (o.bright + 0.05).min(1.0),
                    KeyCode::Char('[') => o.bright = (o.bright - 0.05).max(0.0),
                    _ => {}
                }
            }
        }

        let frame = cam.frame()?;
        let img = frame.decode_image::<RgbFormat>()?;
        let (fw, fh) = (img.width() as usize, img.height() as usize);

        let size = terminal::size()?;
        if size != last_size {
            queue!(out, Clear(ClearType::All))?;
            last_size = size;
        }
        let (cols, rows) = (size.0 as usize, (size.1 as usize).saturating_sub(1));
        if cols == 0 || rows == 0 {
            continue;
        }

        queue!(out, Print(render(img.as_raw(), fw, fh, cols, rows, o)))?;
        queue!(
            out,
            Print(format!(
                "\x1b[{};1H\x1b[0m\x1b[2K q quit | c mode:{} | m mirror | i invert | +/- color {:.1} | [/] bright {:.2}",
                rows + 1,
                if o.mode == Mode::Mono { "ascii" } else { "ascii+color" },
                o.sat,
                o.bright
            ))
        )?;
        out.flush()?;
    })();

    let _ = cam.stop_stream();
    execute!(out, Show, LeaveAlternateScreen)?;
    terminal::disable_raw_mode()?;
    result
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let in_child = args.iter().any(|a| a == "--child" || a == "--here");

    // Pop up a NEW (maximized) terminal window and run the camera there.
    #[cfg(windows)]
    if !in_child {
        use std::os::windows::process::CommandExt;
        if let Ok(exe) = std::env::current_exe() {
            let spawned = std::process::Command::new("cmd")
                .raw_arg(format!("/C start /max \"ASCII Cam\" \"{}\" --child", exe.display()))
                .spawn();
            if spawned.is_ok() {
                return;
            }
        }
        // if the spawn failed we just fall through and run in this terminal
    }
    let _ = in_child;

    if let Err(e) = run() {
        eprintln!("\nError: {e}\n\nPress Enter to close...");
        let mut s = String::new();
        let _ = std::io::stdin().read_line(&mut s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_frame() -> (Vec<u8>, usize, usize) {
        let (w, h) = (640usize, 480usize);
        let mut v = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 3;
                // warm/yellowish tint on purpose, to test the white balance
                v[i] = (180 + x * 70 / w) as u8;
                v[i + 1] = (150 + y * 80 / h) as u8;
                v[i + 2] = if (200..400).contains(&x) && (150..330).contains(&y) { 200 } else { 60 };
            }
        }
        (v, w, h)
    }

    // Remove ANSI escape sequences (ESC [ ... letter) and count what is left.
    fn visible_chars(s: &str) -> usize {
        let mut n = 0;
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if c == '\x1b' {
                for d in it.by_ref() {
                    if d.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                n += 1;
            }
        }
        n
    }

    #[test]
    fn fills_whole_terminal_in_both_modes() {
        let (v, w, h) = fake_frame();
        for mode in [Mode::Mono, Mode::Color] {
            for (cols, rows) in [(120, 40), (200, 50), (60, 60)] {
                let o = Opts { mode, mirror: true, invert: false, sat: 1.5, bright: 0.45 };
                let s = render(&v, w, h, cols, rows, o);
                assert_eq!(visible_chars(&s), cols * rows);
            }
        }
    }
}