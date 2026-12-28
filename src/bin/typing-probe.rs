use std::fmt::Display;
use std::path::PathBuf;
use std::time::Instant;

use blenderui::prelude::*;
use bucode::workbench::Workbench;

const DEFAULT_KB: usize = 70;
const MAX_KB: usize = 64 * 1024;
const USAGE: &str = "usage: typing-probe [KiB]";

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

fn parse_kb_arg(raw: Option<&str>) -> Result<usize, String> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_KB);
    };
    let kb: usize = raw
        .parse()
        .map_err(|_| format!("invalid KiB value: {raw}"))?;
    if kb == 0 || kb > MAX_KB {
        return Err(format!("KiB value must be between 1 and {MAX_KB}: {raw}"));
    }
    Ok(kb)
}

fn parse_kb<I, S>(args: I) -> Result<usize, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut args = args.into_iter().map(Into::into);
    let first = args.next();
    if args.next().is_some() {
        return Err("unexpected extra argument".to_string());
    }
    parse_kb_arg(first.as_deref())
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fail(message: impl Display) -> ! {
    eprintln!("typing-probe: {message}");
    eprintln!("{USAGE}");
    std::process::exit(2);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if matches!(args.first().map(String::as_str), Some("--help" | "-h")) {
        println!("{USAGE}");
        return;
    }
    let kb = parse_kb(args).unwrap_or_else(|message| fail(message));
    let target_bytes = kb.saturating_mul(1024);
    let text = generate_fixture(target_bytes);
    let dir = std::env::temp_dir().join(format!("bucode-typing-probe-{}", std::process::id()));
    std::fs::create_dir_all(&dir)
        .unwrap_or_else(|e| fail(format!("cannot create {}: {e}", dir.display())));
    let _guard = TempDirGuard(dir.clone());
    let file = dir.join("big.rs");
    std::fs::write(&file, &text)
        .unwrap_or_else(|e| fail(format!("cannot write {}: {e}", file.display())));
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

    #[test]
    fn cli_defaults_and_validates_sizes() {
        assert_eq!(parse_kb(Vec::<String>::new()).unwrap(), DEFAULT_KB);
        assert!(parse_kb(["--".to_string()]).is_err());
        assert_eq!(parse_kb(["12".to_string()]).unwrap(), 12);
        assert!(parse_kb(["0".to_string()]).is_err());
        assert!(parse_kb([(MAX_KB + 1).to_string()]).is_err());
        assert!(parse_kb(["abc".to_string()]).is_err());
        assert!(parse_kb(["1".to_string(), "2".to_string()]).is_err());
    }
}
