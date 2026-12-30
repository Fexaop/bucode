//! Process entry: CLI flags, fonts, native window and headless screenshots.

use std::io::BufWriter;
use std::path::PathBuf;

use blenderui::prelude::*;

use crate::model::uri::{UriTarget, parse_uri};
use crate::services::single_instance::{
    HandoffDiff, HandoffGoto, HandoffMerge, HandoffOutcome, HandoffRequest, SingleInstanceListener,
    bind_listener, resolve_cli_path, socket_path, try_handoff,
};
use crate::workbench::Workbench;

pub const APP_NAME: &str = "bucode";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

const SCREENSHOT_STATES: &[&str] = &[
    "editor",
    "palette",
    "quickopen",
    "find",
    "select",
    "search",
    "light",
    "welcome",
    "settings",
    "extensions",
    "scm",
    "terminal",
    "split",
    "debug",
    "extviews",
    "marketplace",
    "chat",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GotoTarget {
    pub path: PathBuf,
    /// 1-based line number.
    pub line: usize,
    /// 1-based column number.
    pub column: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffArgs {
    pub left: PathBuf,
    pub right: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeArgs {
    pub path1: PathBuf,
    pub path2: PathBuf,
    pub base: PathBuf,
    pub result: PathBuf,
}

#[derive(Debug, Default)]
pub struct Cli {
    pub path: Option<PathBuf>,
    /// Every positional path in command-line order.
    pub paths: Vec<PathBuf>,
    pub goto: bool,
    pub goto_target: Option<GotoTarget>,
    /// `vscode://` and `command:` positional arguments in command-line order.
    pub uris: Vec<UriTarget>,
    pub diff: Option<DiffArgs>,
    pub merge: Option<MergeArgs>,
    pub wait: bool,
    pub new_window: bool,
    pub reuse_window: bool,
    pub user_data_dir: Option<PathBuf>,
    pub extensions_dir: Option<PathBuf>,
    pub disable_extensions: bool,
    pub disabled_extensions: Vec<String>,
    pub profile: Option<String>,
    pub status: bool,
    pub screenshot: Option<PathBuf>,
    pub state: String,
    pub help: bool,
    pub version: bool,
}

fn set_state(cli: &mut Cli, value: String) -> Result<(), String> {
    if !SCREENSHOT_STATES.contains(&value.as_str()) {
        return Err(format!(
            "unknown state '{value}' (expected one of: {})",
            SCREENSHOT_STATES.join(", ")
        ));
    }
    cli.state = value;
    Ok(())
}

fn parse_goto_spec(spec: &str) -> Option<(PathBuf, usize, Option<usize>)> {
    let (rest, last) = spec.rsplit_once(':')?;
    let last: usize = last.parse().ok()?;
    if last == 0 {
        return None;
    }
    if let Some((path, line_text)) = rest.rsplit_once(':') {
        if let Ok(line) = line_text.parse::<usize>() {
            if line > 0 && !path.is_empty() {
                return Some((PathBuf::from(path), line, Some(last)));
            }
        }
    }
    if rest.is_empty() {
        return None;
    }
    Some((PathBuf::from(rest), last, None))
}

fn push_path(cli: &mut Cli, raw: String) -> Result<(), String> {
    let path = if cli.goto && cli.goto_target.is_none() {
        let Some((path, line, column)) = parse_goto_spec(&raw) else {
            return Err(format!(
                "--goto requires a PATH:LINE[:COLUMN] argument, got '{raw}'"
            ));
        };
        cli.goto_target = Some(GotoTarget {
            path: path.clone(),
            line,
            column,
        });
        path
    } else {
        PathBuf::from(raw)
    };
    if cli.path.is_none() {
        cli.path = Some(path.clone());
    }
    cli.paths.push(path);
    Ok(())
}

fn is_uri_argument(raw: &str) -> bool {
    raw.get(..7).is_some_and(|s| s.eq_ignore_ascii_case("vscode:"))
        || raw
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("command:"))
}

fn push_positional(cli: &mut Cli, raw: String) -> Result<(), String> {
    if is_uri_argument(&raw) {
        let target = parse_uri(&raw).map_err(|err| format!("invalid URI '{raw}': {err}"))?;
        cli.uris.push(target);
        return Ok(());
    }
    push_path(cli, raw)
}

fn take_value<I>(args: &mut I, flag: &str, what: &str) -> Result<String, String>
where
    I: Iterator<Item = String>,
{
    let value = args
        .next()
        .ok_or_else(|| format!("{flag} requires a {what} argument"))?;
    if value.is_empty() || value.starts_with('-') {
        return Err(format!("{flag} requires a {what} argument"));
    }
    Ok(value)
}

fn resolve_dir(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    }
}

pub fn parse_cli_from<I, S>(args: I) -> Result<Cli, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut cli = Cli {
        state: "editor".to_string(),
        ..Cli::default()
    };
    let mut args = args.into_iter().map(Into::into);
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        if positional_only {
            push_positional(&mut cli, arg)?;
            continue;
        }
        if arg == "--" {
            positional_only = true;
            continue;
        }
        match arg.as_str() {
            "--help" | "-h" => cli.help = true,
            "--version" | "-V" | "-v" => cli.version = true,
            "--wait" | "-w" => cli.wait = true,
            "--new-window" | "-n" => cli.new_window = true,
            "--reuse-window" | "-r" => cli.reuse_window = true,
            "--goto" | "-g" => cli.goto = true,
            "--disable-extensions" => cli.disable_extensions = true,
            "--status" | "-s" => cli.status = true,
            "--disable-extension" => {
                let value = take_value(&mut args, "--disable-extension", "EXTENSION")?;
                cli.disabled_extensions.push(value);
            }
            "--user-data-dir" => {
                let value = take_value(&mut args, "--user-data-dir", "DIR")?;
                cli.user_data_dir = Some(resolve_dir(PathBuf::from(value)));
            }
            "--extensions-dir" => {
                let value = take_value(&mut args, "--extensions-dir", "DIR")?;
                cli.extensions_dir = Some(resolve_dir(PathBuf::from(value)));
            }
            "--profile" | "--profiles" => {
                let value = take_value(&mut args, "--profile", "NAME")?;
                cli.profile = Some(value);
            }
            "--diff" | "-d" => {
                let left = take_value(&mut args, "--diff", "FILE")?;
                let right = take_value(&mut args, "--diff", "FILE")?;
                cli.diff = Some(DiffArgs {
                    left: PathBuf::from(left),
                    right: PathBuf::from(right),
                });
            }
            "--merge" | "-m" => {
                let path1 = take_value(&mut args, "--merge", "PATH")?;
                let path2 = take_value(&mut args, "--merge", "PATH")?;
                let base = take_value(&mut args, "--merge", "BASE")?;
                let result = take_value(&mut args, "--merge", "RESULT")?;
                cli.merge = Some(MergeArgs {
                    path1: PathBuf::from(path1),
                    path2: PathBuf::from(path2),
                    base: PathBuf::from(base),
                    result: PathBuf::from(result),
                });
            }
            "--screenshot" => {
                let value = take_value(&mut args, "--screenshot", "FILE")?;
                cli.screenshot = Some(PathBuf::from(value));
            }
            "--state" => {
                let value = take_value(&mut args, "--state", "STATE")?;
                set_state(&mut cli, value)?;
            }
            other if other.starts_with("--screenshot=") => {
                let value = &other["--screenshot=".len()..];
                if value.is_empty() {
                    return Err("--screenshot requires a FILE argument".to_string());
                }
                cli.screenshot = Some(PathBuf::from(value));
            }
            other if other.starts_with("--state=") => {
                let value = &other["--state=".len()..];
                set_state(&mut cli, value.to_string())?;
            }
            other if other.starts_with("--user-data-dir=") => {
                let value = &other["--user-data-dir=".len()..];
                if value.is_empty() {
                    return Err("--user-data-dir requires a DIR argument".to_string());
                }
                cli.user_data_dir = Some(resolve_dir(PathBuf::from(value)));
            }
            other if other.starts_with("--extensions-dir=") => {
                let value = &other["--extensions-dir=".len()..];
                if value.is_empty() {
                    return Err("--extensions-dir requires a DIR argument".to_string());
                }
                cli.extensions_dir = Some(resolve_dir(PathBuf::from(value)));
            }
            other if other.starts_with("--profile=") => {
                let value = &other["--profile=".len()..];
                if value.is_empty() {
                    return Err("--profile requires a NAME argument".to_string());
                }
                cli.profile = Some(value.to_string());
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other}"));
            }
            other => push_positional(&mut cli, other.to_string())?,
        }
    }
    Ok(cli)
}

pub fn parse_cli() -> Cli {
    match parse_cli_from(std::env::args().skip(1)) {
        Ok(cli) => cli,
        Err(message) => {
            eprintln!("{APP_NAME}: {message}");
            eprintln!("Try '{APP_NAME} --help' for more information.");
            std::process::exit(2);
        }
    }
}

fn handoff_request_from_cli(cli: &Cli, cwd: &std::path::Path) -> HandoffRequest {
    let absolutize = |path: &std::path::Path| resolve_cli_path(cwd, path);
    let uris = cli
        .uris
        .iter()
        .map(|target| match target {
            UriTarget::File { path, line, column } => UriTarget::File {
                path: absolutize(path),
                line: *line,
                column: *column,
            },
            other => other.clone(),
        })
        .collect();
    HandoffRequest {
        paths: cli_startup_paths(cli)
            .iter()
            .map(|path| absolutize(path))
            .collect(),
        goto: cli.goto_target.as_ref().map(|goto| HandoffGoto {
            path: absolutize(&goto.path),
            line: goto.line,
            column: goto.column,
        }),
        uris,
        diff: cli.diff.as_ref().map(|diff| HandoffDiff {
            left: absolutize(&diff.left),
            right: absolutize(&diff.right),
        }),
        merge: cli.merge.as_ref().map(|merge| HandoffMerge {
            path1: absolutize(&merge.path1),
            path2: absolutize(&merge.path2),
            base: absolutize(&merge.base),
            result: absolutize(&merge.result),
        }),
        wait: cli.wait,
    }
}

enum InstanceClaim {
    /// The request was delivered to an existing primary (and awaited with
    /// `--wait` when requested).
    HandedOff,
    /// This process owns the window; the listener is present unless another
    /// instance already owns the socket (e.g. `--new-window`).
    Primary(Option<SingleInstanceListener>),
}

/// Return a bound primary listener, or hand off to an already-running
/// instance. A `--new-window` invocation never hands off; it only becomes the
/// primary listener when no other instance owns the socket.
fn claim_single_instance(
    cli: &Cli,
    socket: &std::path::Path,
) -> Result<InstanceClaim, String> {
    if cli.new_window {
        return bind_listener(socket)
            .map(|listener| InstanceClaim::Primary(listener))
            .map_err(|err| err.to_string());
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let request = handoff_request_from_cli(cli, &cwd);
    match try_handoff(socket, &request)? {
        HandoffOutcome::Delivered => return Ok(InstanceClaim::HandedOff),
        HandoffOutcome::NoServer => {}
    }
    match bind_listener(socket).map_err(|err| err.to_string())? {
        Some(listener) => Ok(InstanceClaim::Primary(Some(listener))),
        None => {
            // Another process bound between our connect attempt and bind.
            match try_handoff(socket, &request)? {
                HandoffOutcome::Delivered => Ok(InstanceClaim::HandedOff),
                HandoffOutcome::NoServer => bind_listener(socket)
                    .map(|listener| InstanceClaim::Primary(listener))
                    .map_err(|err| err.to_string()),
            }
        }
    }
}

pub fn print_help() {
    println!(
        "{APP_NAME} {VERSION} — a native code editor built on BUI

USAGE:
    bucode [PATH ...]             open files or a folder (default: current folder)
    bucode --goto FILE:LINE[:COL] open a file at a line and optional column
    bucode vscode://file/PATH[:LINE[:COL]]
                                  open a file through a vscode:// URL
    bucode command:COMMAND[?ARGS] run a command URI
    bucode --diff FILE1 FILE2     compare two files
    bucode --merge PATH1 PATH2 BASE RESULT
                                  three-way merge into RESULT
    bucode --wait | -w            wait for the opened files to be closed
    bucode --new-window | -n      force a new window (do not hand off)
    bucode --reuse-window | -r    reuse an existing window if one is running
    bucode --user-data-dir DIR    store user config and state in DIR
    bucode --extensions-dir DIR   load and install extensions from DIR
    bucode --disable-extensions   disable all installed extensions
    bucode --disable-extension ID disable one extension for this session
    bucode --profile NAME         use a named profile under the user data dir
    bucode --status               print startup diagnostics
    bucode --screenshot FILE [--state STATE] [PATH]
                                  render headlessly to a PNG
                                  states: editor, palette, quickopen, find, select, search, light, welcome,
                                          settings, extensions, scm, terminal, split, debug, extviews,
                                          marketplace, chat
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
    if let Some(path) = cli.uris.iter().find_map(|uri| match uri {
        UriTarget::File { path, .. } => Some(path.clone()),
        _ => None,
    }) {
        return Some(path);
    }
    if cli.state == "welcome" {
        return None;
    }
    std::env::current_dir().ok()
}

fn effective_config_dir(cli: &Cli) -> Option<PathBuf> {
    let base = cli
        .user_data_dir
        .clone()
        .or_else(|| std::env::var("BUCODE_CONFIG_DIR").ok().map(PathBuf::from));
    match (&base, &cli.profile) {
        (Some(base), Some(profile)) => Some(base.join("profiles").join(sanitize_profile(profile))),
        (Some(base), None) => Some(base.clone()),
        (None, Some(profile)) => Some(
            crate::model::settings::config_dir()
                .join("profiles")
                .join(sanitize_profile(profile)),
        ),
        (None, None) => None,
    }
}

fn sanitize_profile(profile: &str) -> String {
    let cleaned: String = profile
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

fn cli_startup_paths(cli: &Cli) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if cli.diff.is_none() && cli.merge.is_none() {
        paths.extend(cli.paths.iter().cloned());
    }
    if let Some(target) = &cli.goto_target {
        if paths.is_empty() && cli.diff.is_none() && cli.merge.is_none() {
            paths.push(target.path.clone());
        }
    }
    paths
}

fn print_status(cli: &Cli) {
    let config = effective_config_dir(cli).unwrap_or_else(crate::model::settings::config_dir);
    let extensions = cli
        .extensions_dir
        .clone()
        .unwrap_or_else(|| config.join("extensions"));
    println!("{APP_NAME} {VERSION}");
    println!("user-data-dir: {}", config.display());
    println!("extensions-dir: {}", extensions.display());
    println!(
        "extensions: {}",
        if cli.disable_extensions {
            "disabled"
        } else {
            "enabled"
        }
    );
    if let Some(profile) = &cli.profile {
        println!("profile: {profile}");
    }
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
    if cli.status {
        print_status(&cli);
        return;
    }
    let mut listener = None;
    let mut handed_off = false;
    if cli.screenshot.is_none() {
        let config_dir = effective_config_dir(&cli)
            .unwrap_or_else(crate::model::settings::config_dir);
        let socket = socket_path(&config_dir);
        match claim_single_instance(&cli, &socket) {
            Ok(InstanceClaim::Primary(bound)) => listener = bound,
            Ok(InstanceClaim::HandedOff) => handed_off = true,
            Err(err) => {
                eprintln!("{APP_NAME}: single-instance handoff unavailable: {err}");
            }
        }
    }
    if handed_off {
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
    let config = effective_config_dir(&cli);
    let startup = cli_startup_paths(&cli);
    let goto = cli.goto_target.clone();
    let uris = cli.uris.clone();
    let diff_cli = cli.diff.clone();
    let merge_cli = cli.merge.clone();
    let extensions_dir = cli.extensions_dir.clone();
    let disable_extensions = cli.disable_extensions;
    let disabled_extensions = cli.disabled_extensions.clone();
    Application::new().run(move |cx| {
        let opts = window_options(1360.0, 860.0);
        let initial = initial.clone();
        let config = config.clone();
        let startup = startup.clone();
        let goto = goto.clone();
        let uris = uris.clone();
        let diff_cli = diff_cli.clone();
        let merge_cli = merge_cli.clone();
        let extensions_dir = extensions_dir.clone();
        let disabled_extensions = disabled_extensions.clone();
        let handle = cx.open_window(opts, |_, cx| {
            cx.new(|cx| {
                let mut wb = Workbench::new_with_config(initial.as_deref(), config);
                wb.extensions_dir = extensions_dir;
                wb.disable_extensions = disable_extensions;
                wb.disabled_extensions_cli = disabled_extensions;
                wb.open_startup_paths(&startup);
                if let Some(target) = goto.as_ref() {
                    wb.open_file_at(&target.path, target.line, target.column);
                }
                for target in &uris {
                    wb.queue_uri_target(target.clone());
                }
                if let Some(diff) = diff_cli.as_ref() {
                    wb.open_diff_editor(&diff.left, &diff.right, cx);
                }
                if let Some(merge) = merge_cli.as_ref() {
                    wb.open_merge_editor(
                        &merge.path1,
                        &merge.path2,
                        &merge.base,
                        &merge.result,
                        cx,
                    );
                }
                wb
            })
        });
        if let (Ok(handle), Some(bound)) = (handle, listener) {
            let _ = handle.update(cx, |wb, _window, cx| {
                wb.attach_single_instance_listener(bound, cx);
            });
        }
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
    let config = effective_config_dir(cli).unwrap_or_else(|| {
        let config = std::env::temp_dir().join(format!("bucode-screenshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&config);
        config
    });
    if state == "light" {
        let user = config.join("User");
        let _ = std::fs::create_dir_all(&user);
        let _ = std::fs::write(
            user.join("settings.json"),
            "{\n    \"workbench.colorTheme\": \"Light Modern\"\n}\n",
        );
    }
    let startup = cli_startup_paths(cli);
    let goto = cli.goto_target.clone();
    let uris = cli.uris.clone();
    let diff_cli = cli.diff.clone();
    let merge_cli = cli.merge.clone();
    let extensions_dir = cli.extensions_dir.clone();
    let disable_extensions = cli.disable_extensions;
    let disabled_extensions = cli.disabled_extensions.clone();
    Application::headless().run(move |cx| {
        let opts = window_options(1440.0, 900.0);
        let startup = startup.clone();
        let goto = goto.clone();
        let uris = uris.clone();
        let diff_cli = diff_cli.clone();
        let merge_cli = merge_cli.clone();
        let config = config.clone();
        let extensions_dir = extensions_dir.clone();
        let disabled_extensions = disabled_extensions.clone();
        let handle = cx
            .open_window(opts, |_, cx| {
                cx.new(|cx| {
                    let mut wb = Workbench::new_with_config(initial.as_deref(), Some(config));
                    wb.extensions_dir = extensions_dir;
                    wb.disable_extensions = disable_extensions;
                    wb.disabled_extensions_cli = disabled_extensions;
                    wb.open_startup_paths(&startup);
                    if let Some(target) = goto.as_ref() {
                        wb.open_file_at(&target.path, target.line, target.column);
                    }
                    for target in &uris {
                        wb.queue_uri_target(target.clone());
                    }
                    if let Some(diff) = diff_cli.as_ref() {
                        wb.open_diff_editor(&diff.left, &diff.right, cx);
                    }
                    if let Some(merge) = merge_cli.as_ref() {
                        wb.open_merge_editor(
                            &merge.path1,
                            &merge.path2,
                            &merge.base,
                            &merge.result,
                            cx,
                        );
                    }
                    wb
                })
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
            "chat" => {
                let reference_uri = std::env::current_dir()
                    .ok()
                    .map(|root| format!("file://{}/src/workbench/chat.rs", root.display()))
                    .unwrap_or_else(|| "file:///src/workbench/chat.rs".to_string());
                let _ = handle.update(cx, |wb, _window, cx| {
                    use crate::workbench::{
                        ChatContextItem, ChatFollowup, ChatMessage, ChatMode, ChatPart, ChatRole,
                        ChatSession,
                    };

                    let copilot_commands = serde_json::json!([
                        { "name": "explain", "title": "Explain", "description": "Explain the selected code" },
                        { "name": "fix", "title": "Fix", "description": "Propose a fix for a problem" },
                        { "name": "tests", "title": "Tests", "description": "Generate unit tests" },
                        { "name": "doc", "title": "Document", "description": "Write documentation" }
                    ]);
                    let copilot = |id: &str, description: &str, commands: serde_json::Value| {
                        serde_json::json!({
                            "id": id,
                            "name": "copilot",
                            "fullName": "GitHub Copilot",
                            "description": description,
                            "extension": "github.copilot",
                            "commands": commands
                        })
                    };
                    let chat_ext: crate::services::exthost::ExtensionInfo =
                        serde_json::from_value(serde_json::json!({
                            "id": "github.copilot-chat",
                            "name": "copilot-chat",
                            "displayName": "GitHub Copilot Chat",
                            "publisher": "GitHub",
                            "version": "0.26.0",
                            "description": "AI chat in your editor",
                            "enabled": true,
                            "path": "/tmp/bucode-chat-demo/github.copilot-chat",
                            "chatParticipants": [
                                copilot("github.copilot.default", "Your AI pair programmer for explaining, fixing, testing, and documenting code in your workspace.", copilot_commands),
                                copilot("github.copilot.editingSession", "Refine the current editing session with inline instructions.", serde_json::json!([])),
                                copilot("github.copilot.editingSession.reader", "Read-only explanations of the active editing session.", serde_json::json!([])),
                                copilot("github.copilot.editsAgent", "Plan and apply multi-file edits across the workspace.", serde_json::json!([])),
                                copilot("github.copilot.terminal", "Explain terminal output and suggest the next command.", serde_json::json!([]))
                            ]
                        }))
                        .unwrap_or_default();
                    let git_ext: crate::services::exthost::ExtensionInfo =
                        serde_json::from_value(serde_json::json!({
                            "id": "acme.git-tools",
                            "name": "git-tools",
                            "displayName": "Acme Git Tools",
                            "publisher": "Acme",
                            "version": "1.4.2",
                            "description": "Review commits and craft messages",
                            "enabled": true,
                            "path": "/tmp/bucode-chat-demo/acme.git-tools",
                            "chatParticipants": [{
                                "id": "acme.git-tools.reviewer",
                                "name": "reviewer",
                                "fullName": "Git Reviewer",
                                "description": "Review staged changes and draft commit messages.",
                                "extension": "acme.git-tools",
                                "commands": [
                                    { "name": "review", "title": "Review", "description": "Review staged changes" },
                                    { "name": "commitMessage", "title": "Commit message", "description": "Draft a commit message" }
                                ]
                            }]
                        }))
                        .unwrap_or_default();
                    if let Ok(root) = std::env::current_dir() {
                        wb.load_file(&root.join("src/workbench/chat.rs"));
                    }
                    wb.extensions = vec![chat_ext, git_ext];
                    wb.chat_participant = Some("github.copilot.default".to_string());
                    wb.chat_participant_menu_open = false;
                    wb.chat_sidebar_visible = true;
                    wb.chat_sidebar_w = crate::workbench::CHAT_SIDEBAR_W;
                    wb.focus = crate::workbench::FocusArea::Chat;
                    wb.sidebar_visible = true;
                    wb.panel_visible = false;
                    wb.chat_active_request = None;
                    wb.chat_mode = ChatMode::Agent;
                    wb.chat_model = "Claude Sonnet 4".to_string();
                    wb.chat_context = vec![ChatContextItem {
                        label: "chat.rs".to_string(),
                        detail: "src/workbench/chat.rs".to_string(),
                    }];
                    wb.chat_input = "Turn the cache test into a table-driven test".to_string();

                    let user = ChatMessage {
                        role: ChatRole::User,
                        participant: None,
                        command: Some("explain".to_string()),
                        parts: vec![ChatPart::from_text(
                            "markdown",
                            "Explain the markdown cache in `chat.rs`.",
                        )],
                        pending: false,
                        request_id: None,
                        error: None,
                        followups: Vec::new(),
                    };

                    let markdown = "## How the markdown cache works\n\n\
Parsed **once per part** into an AST and cached in an `Arc`; frames never reparse.\n\n\
- Parser events and nesting depth are bounded.\n\
- Raw HTML renders literally; links stay clickable.\n\n\
| Part kind | Renderer |\n\
| --- | --- |\n\
| `markdown` | cached AST |\n\
| `reference` | workspace chip |\n\n\
```rust\n\
let doc = part.markdown_doc();\n\
```\n\n\
- [x] Cache invalidates when text grows\n\n\
See [pulldown-cmark](https://docs.rs/pulldown-cmark) for parser options.";
                    let progress = ChatPart::from_text("progress", "Analyzed 4 files, 2 symbols");
                    let markdown_part = ChatPart::from_text("markdown", markdown);
                    let mut reference = ChatPart::from_text("reference", "src/workbench/chat.rs");
                    reference.uri = Some(reference_uri);

                    let assistant = ChatMessage {
                        role: ChatRole::Assistant,
                        participant: Some("github.copilot.default".to_string()),
                        command: Some("explain".to_string()),
                        parts: vec![progress, markdown_part, reference],
                        pending: false,
                        request_id: Some(7),
                        error: None,
                        followups: vec![
                            ChatFollowup {
                                prompt: "Add a table-driven test for the cache".to_string(),
                                title: "Add a cache test".to_string(),
                                participant: None,
                                command: None,
                            },
                            ChatFollowup {
                                prompt: "Summarize the participant grouping logic".to_string(),
                                title: "Explain participant grouping".to_string(),
                                participant: None,
                                command: None,
                            },
                        ],
                    };
                    wb.chat_messages = vec![user, assistant];
                    let parked = |id: u64, title: &str, mode: ChatMode, model: &str| ChatSession {
                        id,
                        title: title.to_string(),
                        messages: vec![ChatMessage {
                            role: ChatRole::User,
                            participant: None,
                            command: None,
                            parts: vec![ChatPart::from_text("markdown", title)],
                            pending: false,
                            request_id: None,
                            error: None,
                            followups: Vec::new(),
                        }],
                        participant: Some("github.copilot.default".to_string()),
                        mode,
                        model: model.to_string(),
                        active_request: None,
                        input: String::new(),
                    };
                    wb.chat_sessions = vec![
                        parked(4, "Why does the explorer slow down on large repos?", ChatMode::Ask, "Auto"),
                        parked(3, "Add a regression test for inline completions", ChatMode::Agent, "Claude Sonnet 4"),
                        parked(2, "Refactor the git status cache", ChatMode::Edit, "GPT-4.1"),
                    ];
                    wb.chat_active_session_id = 5;
                    wb.chat_session_counter = 5;
                    cx.notify();
                });
                for _ in 0..2 {
                    cx.draw(w);
                }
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
            std::process::exit(1);
        }
        println!("wrote {} ({}x{})", out.display(), width, height);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, String> {
        parse_cli_from(args.iter().map(|arg| arg.to_string()))
    }

    #[test]
    fn cli_parses_paths_flags_and_separator() {
        let cli = parse(&["--screenshot", "out.png", "--state", "palette", "src"]).unwrap();
        assert_eq!(cli.screenshot, Some(PathBuf::from("out.png")));
        assert_eq!(cli.state, "palette");
        assert_eq!(cli.path, Some(PathBuf::from("src")));
        assert_eq!(cli.paths, vec![PathBuf::from("src")]);
        assert!(!cli.help && !cli.version);

        let cli = parse(&["--screenshot=out.png", "--state=find", "--", "-dash"]).unwrap();
        assert_eq!(cli.screenshot, Some(PathBuf::from("out.png")));
        assert_eq!(cli.state, "find");
        assert_eq!(cli.path, Some(PathBuf::from("-dash")));

        let cli = parse(&["--help", "--version"]).unwrap();
        assert!(cli.help && cli.version);
        assert_eq!(cli.state, "editor");

        let cli = parse(&["a.rs", "b.rs", "c.rs"]).unwrap();
        assert_eq!(cli.path, Some(PathBuf::from("a.rs")));
        assert_eq!(
            cli.paths,
            vec![
                PathBuf::from("a.rs"),
                PathBuf::from("b.rs"),
                PathBuf::from("c.rs")
            ]
        );
    }

    #[test]
    fn cli_parses_code_compatible_workflow_flags() {
        let cli = parse(&["--goto", "src/main.rs:12:4"]).unwrap();
        assert!(cli.goto);
        assert_eq!(
            cli.goto_target,
            Some(GotoTarget {
                path: PathBuf::from("src/main.rs"),
                line: 12,
                column: Some(4),
            })
        );
        assert_eq!(cli.path, Some(PathBuf::from("src/main.rs")));

        let cli = parse(&["-g", "a.rs:3"]).unwrap();
        assert_eq!(
            cli.goto_target,
            Some(GotoTarget {
                path: PathBuf::from("a.rs"),
                line: 3,
                column: None,
            })
        );

        let cli = parse(&["--diff", "old.rs", "new.rs", "-w", "-n"]).unwrap();
        assert_eq!(
            cli.diff,
            Some(DiffArgs {
                left: PathBuf::from("old.rs"),
                right: PathBuf::from("new.rs"),
            })
        );
        assert!(cli.wait && cli.new_window);

        let cli = parse(&[
            "--merge",
            "a.rs",
            "b.rs",
            "base.rs",
            "result.rs",
            "--reuse-window",
            "-r",
        ])
        .unwrap();
        assert_eq!(
            cli.merge,
            Some(MergeArgs {
                path1: PathBuf::from("a.rs"),
                path2: PathBuf::from("b.rs"),
                base: PathBuf::from("base.rs"),
                result: PathBuf::from("result.rs"),
            })
        );
        assert!(cli.reuse_window);

        let cli = parse(&[
            "--user-data-dir",
            "/tmp/bucode-data",
            "--extensions-dir=/tmp/bucode-ext",
            "--disable-extensions",
            "--disable-extension",
            "acme.one",
            "--profile",
            "work",
            "--status",
        ])
        .unwrap();
        assert_eq!(cli.user_data_dir, Some(PathBuf::from("/tmp/bucode-data")));
        assert_eq!(cli.extensions_dir, Some(PathBuf::from("/tmp/bucode-ext")));
        assert!(cli.disable_extensions);
        assert_eq!(cli.disabled_extensions, vec!["acme.one".to_string()]);
        assert_eq!(cli.profile.as_deref(), Some("work"));
        assert!(cli.status);
    }

    #[test]
    fn cli_parses_vscode_and_command_uris() {
        let cli = parse(&[
            "vscode://file/tmp/a.rs:3:2",
            "command:workbench.action.openSettings?%5B%22zoom%22%5D",
            "src",
        ])
        .unwrap();
        assert_eq!(
            cli.uris,
            vec![
                UriTarget::File {
                    path: PathBuf::from("/tmp/a.rs"),
                    line: Some(3),
                    column: Some(2),
                },
                UriTarget::Command {
                    id: "workbench.action.openSettings".to_string(),
                    args: vec![serde_json::json!("zoom")],
                },
            ]
        );
        assert_eq!(cli.path, Some(PathBuf::from("src")));
        assert_eq!(cli.paths, vec![PathBuf::from("src")]);

        let cli = parse(&["vscode://file/tmp/b.rs:7"]).unwrap();
        assert_eq!(
            cli.uris,
            vec![UriTarget::File {
                path: PathBuf::from("/tmp/b.rs"),
                line: Some(7),
                column: None,
            }]
        );
        assert_eq!(cli.path, None);
        assert_eq!(initial_path(&cli), Some(PathBuf::from("/tmp/b.rs")));

        let cli = parse(&["vscode://settings/editor.wordWrap"]).unwrap();
        assert_eq!(
            cli.uris,
            vec![UriTarget::Settings {
                query: "editor.wordWrap".to_string(),
            }]
        );

        let err = parse(&["vscode://file/tmp/a.rs:0"]).unwrap_err();
        assert!(err.contains("invalid URI"), "{err}");
        let err = parse(&["command:"]).unwrap_err();
        assert!(err.contains("invalid URI"), "{err}");
    }

    #[test]
    fn cli_resolves_user_data_dir_and_profile_paths() {
        let cli = parse(&["--user-data-dir", "/tmp/base", "--profile", "my work!"]).unwrap();
        let dir = effective_config_dir(&cli).unwrap();
        assert_eq!(dir, PathBuf::from("/tmp/base").join("profiles").join("my_work"));
        assert_eq!(sanitize_profile("  "), "default");
        assert_eq!(sanitize_profile("../bad"), "bad");
    }

    #[test]
    fn cli_rejects_missing_values_and_invalid_arguments() {
        assert!(parse(&["--screenshot"]).unwrap_err().contains("FILE"));
        assert!(parse(&["--screenshot", "--state", "palette"]).unwrap_err().contains("FILE"));
        assert!(parse(&["--screenshot="]).unwrap_err().contains("FILE"));
        assert!(parse(&["--state"]).unwrap_err().contains("STATE"));
        assert!(parse(&["--state", "bogus"]).unwrap_err().contains("unknown state"));
        assert!(parse(&["--nope"]).unwrap_err().contains("unknown option"));
        assert!(parse(&["--diff", "one"]).unwrap_err().contains("FILE"));
        assert!(parse(&["--merge", "a", "b"]).unwrap_err().contains("--merge"));
        assert!(parse(&["--goto", "no-line"]).unwrap_err().contains("PATH:LINE"));
        assert!(parse(&["--user-data-dir"]).unwrap_err().contains("DIR"));
        assert!(parse(&["--profile="]).unwrap_err().contains("NAME"));
    }

    #[test]
    fn handoff_request_resolves_relative_cli_paths() {
        let cli = parse(&[
            "--goto",
            "src/main.rs:12:3",
            "--diff",
            "old.rs",
            "new.rs",
            "--user-data-dir",
            "/tmp/bucode-profile",
        ])
        .unwrap();
        let request = handoff_request_from_cli(&cli, std::path::Path::new("/work/project"));
        assert_eq!(
            request.goto,
            Some(HandoffGoto {
                path: PathBuf::from("/work/project/src/main.rs"),
                line: 12,
                column: Some(3),
            })
        );
        assert_eq!(
            request.diff,
            Some(HandoffDiff {
                left: PathBuf::from("/work/project/old.rs"),
                right: PathBuf::from("/work/project/new.rs"),
            })
        );
        assert!(request.paths.is_empty());
        assert!(!request.wait);
        assert!(request.validate().is_ok());
    }
}
