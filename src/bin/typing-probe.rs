use std::time::Instant;
use blenderui::prelude::*;
use bucode::workbench::Workbench;

fn generate_fixture(target_bytes: usize) -> String {
    let mut text = String::with_capacity(target_bytes);
    let mut i = 0usize;
    while text.len() < target_bytes {
        let line = format!("fn generated_line_{i:07}(value: usize) -> usize {{ value.wrapping_add({i}) }}\n");
        let remaining = target_bytes - text.len();
        if line.len() > remaining {
            text.push_str(&" ".repeat(remaining));
            break;
        }
        text.push_str(&line);
        i += 1;
    }
    text
}

fn main() {
    let kb: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(70);
    let target_bytes = kb.saturating_mul(1024);
    let text = generate_fixture(target_bytes);
    let dir = std::env::temp_dir().join(format!("bucode-typing-probe-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let file = dir.join("big.rs");
    std::fs::write(&file, &text).unwrap();
    let cfg = dir.join("cfg");
    let mut times = Vec::new();
    Application::headless().run(|cx| {
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds { origin: point(px(0.0), px(0.0)), size: size(px(1360.0), px(860.0)) })),
            window_decorations: WindowDecorations::Client,
            ..Default::default()
        };
        let initial = Some(file.clone());
        let cfg = Some(cfg.clone());
        let h = cx.open_window(opts, |_, cx| cx.new(|_| Workbench::new_with_config(initial.as_deref(), cfg))).unwrap();
        let w = h.id;
        for _ in 0..6 { cx.draw(w); }
        let chars = ["a", "b", "c", "d", "e"];
        for i in 0..120 {
            let ch = chars[i % chars.len()];
            let t0 = Instant::now();
            cx.simulate_key(w, ch, ch);
            cx.draw(w);
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            if i >= 20 { times.push(ms); }
        }
    });
    times.sort_by(|a,b| a.partial_cmp(b).unwrap());
    let avg = times.iter().sum::<f64>() / times.len() as f64;
    let pick = |q: f64| times[((times.len()-1) as f64 * q).round() as usize];
    println!("{} KiB ({} bytes): avg {:.2} ms p50 {:.2} p95 {:.2} max {:.2}", kb, text.len(), avg, pick(0.5), pick(0.95), pick(1.0));
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_matches_requested_byte_size() {
        for bytes in [0usize, 1, 17, 1024, 70 * 1024] {
            let text = generate_fixture(bytes);
            assert_eq!(text.len(), bytes);
            assert!(text.is_ascii());
        }
        let text = generate_fixture(70 * 1024);
        assert!(text.starts_with("fn generated_line_0000000("));
    }
}
