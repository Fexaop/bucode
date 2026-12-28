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
                                  states: editor, palette, quickopen, find, select, search, light, welcome,
                                          settings, extensions, scm, terminal, split, debug, extviews,
                                          marketplace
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
    let _ = blenderui::add_font(
        "codicon",
        false,
        false,
        include_bytes!("../assets/fonts/codicon.ttf"),
    );
    let _ = blenderui::add_font(
        "seti",
        false,
        false,
        include_bytes!("../assets/fonts/seti.woff"),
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
    // bucode's stylesheet defines every class it uses; Tailwind's utility
    // scanner only adds startup/first-use cost.
    blenderui::set_tailwind(false);
    // Warm the embedded TextMate grammar set off the UI thread while the
    // window and workspace are being created.
    let _ = std::thread::Builder::new()
        .name("bucode-syntax-warm".into())
        .spawn(crate::model::syntax::prewarm);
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
        for _ in 0..3 {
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
            "split" => {
                cx.simulate_key_with(w, "\\", "\\", true, false);
                for _ in 0..3 {
                    cx.draw(w);
                }
            }
            "marketplace" => {
                for _ in 0..4 {
                    cx.draw(w);
                }
                if let Some(b) = cx.element_bounds(w, "activity-Extensions") {
                    cx.simulate_click(w, b.origin.x + 20.0, b.origin.y + 20.0);
                }
                cx.draw(w);
                for ch in "python".chars() {
                    let key = ch.to_string();
                    cx.simulate_key(w, &key, &key);
                    cx.draw(w);
                }
                for _ in 0..160 {
                    cx.run_pending();
                    cx.draw(w);
                    let done = {
                        let wb = handle.root().read(cx);
                        !wb.ext_marketplace_loading
                            && (!wb.ext_marketplace_results.is_empty()
                                || wb.ext_marketplace_error.is_some())
                    };
                    let _ = done;
                    if !handle.root().read(cx).ext_marketplace_loading
                        && (!handle.root().read(cx).ext_marketplace_results.is_empty()
                            || handle.root().read(cx).ext_marketplace_error.is_some())
                    {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
                for _ in 0..2 {
                    cx.run_pending();
                    cx.draw(w);
                }
            }
            "extviews" => {
                for _ in 0..150 {
                    cx.run_pending();
                    cx.draw(w);
                    let ready = {
                        let wb = handle.root().read(cx);
                        wb.exthost_ready
                            && wb.ext_views.iter().any(|v| v.id == "parity.explorer")
                            && wb
                                .ext_view_containers
                                .iter()
                                .any(|c| c.id == "parity")
                    };
                    if ready {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                let _ = handle.update(cx, |wb, _, cx| {
                    wb.sidebar = crate::workbench::SidebarView::ExtensionView;
                    wb.ext_sidebar_container = "parity".to_string();
                    wb.sidebar_visible = true;
                    wb.focus = crate::workbench::FocusArea::Explorer;
                    cx.notify();
                });
                for _ in 0..80 {
                    cx.run_pending();
                    cx.draw(w);
                    let loaded = {
                        let wb = handle.root().read(cx);
                        wb.ext_tree
                            .get("parity.explorer")
                            .is_some_and(|state| state.roots.len() >= 2)
                    };
                    if loaded {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                let root = {
                    let wb = handle.root().read(cx);
                    wb.ext_tree
                        .get("parity.explorer")
                        .and_then(|state| state.roots.first())
                        .map(|node| (node.key.clone(), node.handle.clone()))
                };
                if let Some((key, tree_handle)) = root {
                    let _ = handle.update(cx, |wb, _, cx| {
                        wb.toggle_ext_tree_node("parity.explorer", &key, &tree_handle, cx);
                    });
                    for _ in 0..80 {
                        cx.run_pending();
                        cx.draw(w);
                        let loaded = {
                            let wb = handle.root().read(cx);
                            wb.ext_tree
                                .get("parity.explorer")
                                .is_some_and(|state| state.children.len() >= 1)
                        };
                        if loaded {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                }
                let host = handle.root().read(cx).exthost.clone();
                if let Some(host) = host {
                    let _ = host.execute_command("parity.openWebview", 500);
                }
                for _ in 0..100 {
                    cx.run_pending();
                    cx.draw(w);
                    let opened = {
                        let wb = handle.root().read(cx);
                        wb.ext_webviews
                            .values()
                            .any(|panel| panel.html.contains("Parity Webview") && wb.active_webview.is_some())
                    };
                    if opened {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                let panel_id = handle.root().read(cx).active_webview.clone();
                if let Some(panel_id) = panel_id {
                    let _ = handle.update(cx, |wb, _, cx| {
                        wb.send_webview_message(
                            &panel_id,
                            serde_json::json!({
                                "type": "click",
                                "id": "ping-btn",
                                "data": "ping",
                                "text": "Send ping to extension"
                            }),
                            cx,
                        );
                    });
                    for _ in 0..100 {
                        cx.run_pending();
                        cx.draw(w);
                        let replied = {
                            let wb = handle.root().read(cx);
                            wb.ext_webviews.get(&panel_id).is_some_and(|panel| {
                                panel.html.contains("Received from webview")
                                    && !panel.received_messages.is_empty()
                            })
                        };
                        if replied {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(15));
                    }
                }
                cx.draw(w);
            }
            "debug" => {
                let _ = handle.update(cx, |wb, _window, cx| {
                    if wb.docs.is_empty() {
                        return;
                    }
                    wb.docs[0]
                        .doc
                        .set_cursor(crate::model::document::Position::new(12, 0), false);
                    wb.debug_toggle_breakpoint_at_cursor(cx);
                    wb.sidebar = crate::workbench::SidebarView::Run;
                    wb.sidebar_visible = true;
                    wb.focus = crate::workbench::FocusArea::Explorer;
                    wb.start_debugging(false, cx);
                    cx.notify();
                });
                for _ in 0..120 {
                    cx.run_pending();
                    cx.draw(w);
                    let ready = {
                        let wb = handle.root().read(cx);
                        wb.debug.status == crate::workbench::DebugStatus::Paused
                            && !wb.debug.stack.is_empty()
                            && wb.debug.variables.len() >= 2
                    };
                    if ready {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                let _ = handle.update(cx, |wb, _window, cx| {
                    wb.debug_evaluate("1 + 1", cx);
                    cx.notify();
                });
                for _ in 0..30 {
                    cx.run_pending();
                    cx.draw(w);
                    let ready = {
                        let wb = handle.root().read(cx);
                        wb.debug.output.iter().any(|line| line == "> 2")
                    };
                    if ready {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
                cx.draw(w);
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
