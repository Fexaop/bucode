//! Process entry: CLI flags, fonts, native window and headless screenshots.

use std::io::BufWriter;
use std::path::PathBuf;

use blenderui::prelude::*;

use crate::workbench::Workbench;

pub const APP_NAME: &str = "bucode";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Default)]
pub struct Cli {
    pub path: Option<PathBuf>,
    pub screenshot: Option<PathBuf>,
    pub state: String,
    pub help: bool,
    pub version: bool,
}

pub fn parse_cli() -> Cli {
    let mut cli = Cli {
        state: "editor".to_string(),
        ..Cli::default()
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--help" | "-h" => cli.help = true,
            "--version" | "-V" => cli.version = true,
            "--screenshot" => {
                cli.screenshot = args.next().map(PathBuf::from);
            }
            "--state" => {
                if let Some(s) = args.next() {
                    cli.state = s;
                }
            }
            other if other.starts_with('-') => {
                eprintln!("bucode: unknown option {other}");
            }
            other => {
                if cli.path.is_none() {
                    cli.path = Some(PathBuf::from(other));
                }
            }
        }
    }
    cli
}

pub fn print_help() {
    println!(
        "{APP_NAME} {VERSION} — a native code editor built on BUI

USAGE:
    bucode [PATH]                 open a file or folder (default: current folder)
    bucode --screenshot FILE [--state STATE] [PATH]
                                  render headlessly to a PNG
                                  states: editor, palette, quickopen, find, select, search, light, welcome
    bucode --version
    bucode --help

SHORTCUTS:
    Ctrl+P          Go to File
    Ctrl+Shift+P    Command Palette
    Ctrl+B          Toggle Side Bar
    Ctrl+Shift+E    Explorer
    Ctrl+Shift+F    Search
    Ctrl+Shift+D    Run and Debug
    F5              Start / Continue Debugging
    Shift+F5        Stop Debugging
    F9              Toggle Breakpoint
    Ctrl+Shift+Y    Debug Console
    Ctrl+S          Save
    Ctrl+F          Find
    Ctrl+G          Go to Line
    Ctrl+W          Close Editor
"
    );
}

/// Registers the bundled monospace font. Must run before the first window.
pub fn load_fonts() {
    let _ = blenderui::add_font(
        "JetBrains Mono",
        false,
        false,
        include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"),
    );
    let _ = blenderui::add_font(
        "JetBrains Mono",
        true,
        false,
        include_bytes!("../assets/fonts/JetBrainsMono-Bold.ttf"),
    );
}

fn initial_path(cli: &Cli) -> Option<PathBuf> {
    if let Some(p) = &cli.path {
        return Some(p.clone());
    }
    if cli.state == "welcome" {
        return None;
    }
    std::env::current_dir().ok()
}

fn window_options(width: f32, height: f32) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(60.0), px(40.0)),
            size: size(px(width), px(height)),
        })),
        window_min_size: Some(size(px(640.0), px(400.0))),
        window_decorations: WindowDecorations::Client,
        ..Default::default()
    }
}

pub fn run() {
    let cli = parse_cli();
    if cli.help {
        print_help();
        return;
    }
    if cli.version {
        println!("{APP_NAME} {VERSION}");
        return;
    }
    load_fonts();
    if let Some(out) = cli.screenshot.clone() {
        screenshot_mode(&cli, &out);
        return;
    }
    let initial = initial_path(&cli);
    Application::new().run(move |cx| {
        let opts = window_options(1360.0, 860.0);
        let initial = initial.clone();
        let _ = cx.open_window(opts, |_, cx| cx.new(|_| Workbench::new(initial.as_deref())));
    });
}

fn write_png(
    path: &std::path::Path,
    width: usize,
    height: usize,
    pixels: &[u32],
) -> std::io::Result<()> {
    let rgba: Vec<u8> = pixels
        .iter()
        .flat_map(|p| [(*p >> 16) as u8, (*p >> 8) as u8, *p as u8, 255u8])
        .collect();
    let file = BufWriter::new(std::fs::File::create(path)?);
    let mut enc = png::Encoder::new(file, width as u32, height as u32);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut writer = enc
        .write_header()
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    writer
        .write_image_data(&rgba)
        .map_err(|e| std::io::Error::other(e.to_string()))?;
    Ok(())
}

fn screenshot_mode(cli: &Cli, out: &std::path::Path) {
    let initial = initial_path(cli);
    let state = cli.state.clone();
    let config = std::env::temp_dir().join(format!("bucode-screenshot-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&config);
    if state == "light" {
        let user = config.join("User");
        let _ = std::fs::create_dir_all(&user);
        let _ = std::fs::write(
            user.join("settings.json"),
            "{\n    \"workbench.colorTheme\": \"Light Modern\"\n}\n",
        );
    }
    Application::headless().run(move |cx| {
        let opts = window_options(1440.0, 900.0);
        let handle = cx
            .open_window(opts, |_, cx| {
                cx.new(|_| Workbench::new_with_config(initial.as_deref(), Some(config)))
            })
            .unwrap();
        let w = handle.id;
        // A few frames let the hidden text probe settle the measured advance.
        for _ in 0..4 {
            cx.draw(w);
        }
        match state.as_str() {
            "palette" => {
                cx.simulate_key_with(w, "", "p", true, true);
                for _ in 0..2 {
                    cx.draw(w);
                }
            }
            "quickopen" => {
                cx.simulate_key_with(w, "", "p", true, false);
                for c in ["d", "o", "c"] {
                    cx.simulate_key(w, c, c);
                }
                for _ in 0..2 {
                    cx.draw(w);
                }
            }
            "find" => {
                cx.simulate_key_with(w, "", "f", true, false);
                for c in ["f", "n"] {
                    cx.simulate_key(w, c, c);
                }
                for _ in 0..2 {
                    cx.draw(w);
                }
            }
            "select" => {
                cx.simulate_key_with(w, "", "a", true, false);
                for _ in 0..2 {
                    cx.draw(w);
                }
            }
            "search" => {
                cx.simulate_key_with(w, "", "f", true, true);
                for c in ["w", "o", "r", "k"] {
                    cx.simulate_key(w, c, c);
                }
                cx.simulate_key(w, "", "Return");
                for _ in 0..2 {
                    cx.draw(w);
                }
            }
            "settings" => {
                let _ = handle.update(cx, |wb, window, cx| {
                    wb.execute_command("preferences.open_settings_ui", window, cx);
                });
                for _ in 0..2 {
                    cx.draw(w);
                }
            }
            "extensions" => {
                cx.simulate_key_with(w, "", "x", true, true);
                for _ in 0..6 {
                    cx.run_pending();
                    cx.draw(w);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            "scm" => {
                cx.simulate_key_with(w, "", "g", true, true);
                for _ in 0..6 {
                    cx.run_pending();
                    cx.draw(w);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
            }
            "terminal" => {
                cx.simulate_key_with(w, "", "`", true, false);
                for _ in 0..30 {
                    cx.run_pending();
                    cx.draw(w);
                    std::thread::sleep(std::time::Duration::from_millis(35));
                }
            }
            _ => {}
        }
        let (width, height, pixels) = cx.draw(w);
        if let Err(e) = write_png(out, width, height, &pixels) {
            eprintln!("bucode: cannot write {}: {e}", out.display());
        } else {
            println!("wrote {} ({}x{})", out.display(), width, height);
        }
    });
}
