//! Headless scroll-latency benchmark for large files.
//!
//! Opens a generated source file in a real (headless) BUI window, warms the
//! first frames, then simulates wheel scrolling and measures every
//! scroll+layout+render cycle.
//!
//! Usage:
//!   scroll-bench --mb 5 --frames 60 [--json]
//!
//! Prints p50/p95/max frame latency in milliseconds and the slowest frames.

use std::time::Instant;

use blenderui::prelude::*;
use bucode::workbench::Workbench;

fn positive_arg(args: &[String], name: &str, default: usize) -> usize {
    let Some(index) = args.iter().position(|arg| arg == name) else {
        return default;
    };
    let Some(raw) = args.get(index + 1) else {
        eprintln!("scroll-bench: {name} requires a value");
        std::process::exit(2);
    };
    match raw.parse::<usize>() {
        Ok(value) if value > 0 => value,
        _ => {
            eprintln!("scroll-bench: {name} must be a positive integer, got {raw:?}");
            std::process::exit(2);
        }
    }
}

struct TempDirGuard {
    path: std::path::PathBuf,
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mb = positive_arg(&args, "--mb", 5);
    let frames = positive_arg(&args, "--frames", 60);
    let json = args.iter().any(|a| a == "--json");

    // Generate a source-like file (~55 bytes/line).
    let target_bytes = mb.checked_mul(1024 * 1024).unwrap_or_else(|| {
        eprintln!("scroll-bench: --mb is too large");
        std::process::exit(2);
    });
    let mut text = String::with_capacity(target_bytes.saturating_add(128));
    let mut i = 0usize;
    while text.len() < target_bytes {
        text.push_str(&format!(
            "fn generated_line_{i:07}(value: usize) -> usize {{ value.wrapping_add({i}) }}\n"
        ));
        i += 1;
    }
    let generated_bytes = text.len();
    let dir = std::env::temp_dir().join(format!("bucode-scroll-bench-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let _temp_guard = TempDirGuard { path: dir.clone() };
    let file = dir.join("big.rs");
    std::fs::write(&file, &text).unwrap();
    drop(text);
    let config = dir.join("cfg");

    let mut scroll_ms: Vec<f64> = Vec::new();
    let mut lines = 0usize;
    let mut bytes = 0usize;
    Application::headless().run(|cx| {
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.0), px(0.0)),
                size: size(px(1280.0), px(800.0)),
            })),
            window_decorations: WindowDecorations::Client,
            ..Default::default()
        };
        let initial = Some(file.clone());
        let cfg = Some(config.clone());
        let h = cx
            .open_window(opts, |_, cx| {
                cx.new(|_| Workbench::new_with_config(initial.as_deref(), cfg))
            })
            .unwrap();
        let w = h.id;
        // Warm-up: initial frames (open, font probe, startup LSP/watcher checks).
        for _ in 0..6 {
            cx.draw(w);
        }
        let geom = h
            .update(cx, |wb, _, _| (wb.geom.vp_x, wb.geom.vp_y, wb.geom.vp_w, wb.geom.vp_h))
            .unwrap();
        let x = geom.0 + geom.2 * 0.5;
        let y = geom.1 + geom.3 * 0.5;
        let line_count = h
            .update(cx, |wb, _, _| wb.docs[0].doc.line_count())
            .unwrap();
        lines = line_count;
        bytes = generated_bytes;
        // Scroll down and back up several times; each simulate + draw is one
        // user-visible frame.
        for f in 0..frames {
            let direction = if (f / 15) % 2 == 0 { -4 } else { 4 };
            let start = Instant::now();
            cx.simulate_scroll(w, x, y, direction);
            cx.draw(w);
            scroll_ms.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    });

    let mut sorted = scroll_ms.clone();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pick = |q: f64| -> f64 {
        if sorted.is_empty() {
            0.0
        } else {
            sorted[((sorted.len() - 1) as f64 * q).round() as usize]
        }
    };
    let avg: f64 = scroll_ms.iter().sum::<f64>() / scroll_ms.len().max(1) as f64;
    let slowest = sorted.last().copied().unwrap_or(0.0);
    if json {
        println!(
            "{{\"mb\":{},\"lines\":{},\"bytes\":{},\"frames\":{},\"avg_ms\":{:.2},\"p50_ms\":{:.2},\"p95_ms\":{:.2},\"max_ms\":{:.2}}}",
            mb,
            lines,
            bytes,
            scroll_ms.len(),
            avg,
            pick(0.5),
            pick(0.95),
            slowest
        );
    } else {
        println!(
            "{} MiB, {} lines, {} frames: avg {:.1} ms, p50 {:.1} ms, p95 {:.1} ms, max {:.1} ms",
            mb,
            lines,
            scroll_ms.len(),
            avg,
            pick(0.5),
            pick(0.95),
            slowest
        );
    }
}
