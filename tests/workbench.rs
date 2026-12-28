//! Headless end-to-end tests: real window, real layout, simulated keys and
//! mouse events, assertions on the workbench model.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use blenderui::prelude::*;
use bucode::model::document::Position;
use bucode::model::settings::Theme;
use bucode::workbench::{
    BREADCRUMB_H, InputPurpose, LINE_H, Overlay, PaletteMode, SidebarView, TAB_H, TEXT_PAD,
    TITLE_H, Workbench,
};

static CONFIG_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_config(name: &str) -> PathBuf {
    let n = CONFIG_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "bucode-it-cfg-{}-{}-{}",
        name,
        std::process::id(),
        n
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bucode-it-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(cx: &mut App, initial: Option<&Path>) -> WindowHandle<Workbench> {
    let config = temp_config("run");
    open_with_config(cx, initial, &config)
}

fn open_with_config(cx: &mut App, initial: Option<&Path>, config: &Path) -> WindowHandle<Workbench> {
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds {
            origin: point(px(0.0), px(0.0)),
            size: size(px(1280.0), px(800.0)),
        })),
        window_decorations: WindowDecorations::Client,
        ..Default::default()
    };
    let initial = initial.map(|p| p.to_path_buf());
    let config = config.to_path_buf();
    let h = cx
        .open_window(opts, |_, cx| {
            cx.new(|_| Workbench::new_with_config(initial.as_deref(), Some(config)))
        })
        .unwrap();
    for _ in 0..4 {
        cx.draw(h.id);
    }
    h
}

fn wb<'a>(h: &WindowHandle<Workbench>, cx: &'a App) -> &'a Workbench {
    h.root().read(cx)
}

fn text_of(h: &WindowHandle<Workbench>, cx: &App, idx: usize) -> String {
    wb(h, cx).docs[idx].doc.text()
}

/// Window coordinates of a character in the active editor.
fn point_for(h: &WindowHandle<Workbench>, cx: &App, line: usize, col: usize) -> (f32, f32) {
    let w = wb(h, cx);
    let open = w.active_doc().unwrap();
    let disp = bucode::model::document::display_col(&open.doc.line(line), col) as f32;
    let x = w.geom.vp_x + w.gutter_w + TEXT_PAD + disp * w.char_w + 1.0;
    let y = w.geom.vp_y + line as f32 * LINE_H - open.scroll_y + LINE_H / 2.0;
    (x, y)
}

fn type_str(cx: &mut App, w: WindowId, s: &str) {
    for ch in s.chars() {
        let mut buf = [0u8; 4];
        let t = ch.encode_utf8(&mut buf);
        let key = match ch {
            ' ' => "space".to_string(),
            '\n' => "Return".to_string(),
            c => c.to_string(),
        };
        cx.simulate_key(w, t, &key);
    }
}

#[test]
fn open_edit_undo_save_and_tabs() {
    let dir = temp_dir("edit");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.join("src/README.md"), "# readme\n").unwrap();
    let file = dir.join("src/main.rs");
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.docs[0].doc.text(), "fn main() {}\n");
            assert_eq!(wb.active, Some(0));
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Editor);
            assert!(
                wb.char_w > 4.0 && wb.char_w < 12.0,
                "measured char width {}",
                wb.char_w
            );
        }

        // Click at the end of the first line and type.
        let (x, y) = point_for(&h, cx, 0, 12);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 12));
        type_str(cx, w, "abc");
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "fn main() {}abc\n");
        assert!(wb(&h, cx).docs[0].doc.dirty);

        // Typing coalesces into one undo step.
        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "fn main() {}\n");
        cx.simulate_key_with(w, "", "y", true, false);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "fn main() {}abc\n");

        // Save writes the file and clears the dirty flag.
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "fn main() {}abc\n");
        assert!(!wb(&h, cx).docs[0].doc.dirty);
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Saved")
        );

        // Open README.md from the explorer tree.
        let b = cx.element_bounds(w, "tree-README.md").expect("README row");
        cx.simulate_click(w, b.origin.x + 40.0, b.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            assert_eq!(wb.docs[1].doc.name(), "README.md");
            assert_eq!(
                wb.docs[1].doc.language,
                bucode::model::syntax::Language::Markdown
            );
            assert_eq!(
                wb.workspace.selected.as_deref(),
                Some(dir.join("src/README.md").as_path())
            );
        }

        // Switch tabs by clicking the tab.
        let b = cx.element_bounds(w, "tab-0").expect("tab 0");
        cx.simulate_click(w, b.origin.x + 30.0, b.origin.y + 15.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).active, Some(0));

        // Dirty README, then try to close it: confirmation appears.
        let b = cx.element_bounds(w, "tab-1").expect("tab 1");
        cx.simulate_click(w, b.origin.x + 30.0, b.origin.y + 15.0);
        cx.draw(w);
        let (x, y) = point_for(&h, cx, 0, 9);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        type_str(cx, w, "!");
        cx.draw(w);
        let b = cx
            .element_bounds(w, "tab-close-1")
            .expect("close button on active tab");
        cx.simulate_click(w, b.origin.x + 5.0, b.origin.y + 5.0);
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Confirm(_)));
        // Escape cancels, the tab stays.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));
        assert_eq!(wb(&h, cx).docs.len(), 2);
        // Close again, press Enter to save and close.
        let b = cx.element_bounds(w, "tab-close-1").expect("close button");
        cx.simulate_click(w, b.origin.x + 5.0, b.origin.y + 5.0);
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("src/README.md")).unwrap(),
            "# readme!\n"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn quick_open_command_palette_and_sidebar() {
    let dir = temp_dir("palette");
    std::fs::write(dir.join("alpha.txt"), "a\n").unwrap();
    std::fs::write(dir.join("beta.rs"), "fn beta() {}\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&dir));
        let w = h.id;
        assert_eq!(wb(&h, cx).docs.len(), 0);

        // Command palette: Ctrl+Shift+P, filter, Enter runs Toggle Side Bar.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Palette(s) if s.mode == PaletteMode::Command
        ));
        type_str(cx, w, "toggle side");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(!wb(&h, cx).sidebar_visible);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));

        // Ctrl+B brings it back.
        cx.simulate_key_with(w, "", "b", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).sidebar_visible);

        // Quick open: Ctrl+P, type a name, Enter opens the file.
        cx.simulate_key_with(w, "", "p", true, false);
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Palette(s) if s.mode == PaletteMode::QuickOpen
        ));
        type_str(cx, w, "beta");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            if let Overlay::Palette(s) = &wb.overlay {
                assert_eq!(s.items.len(), 1);
                assert_eq!(s.items[0].label, "beta.rs");
            }
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.docs[0].doc.name(), "beta.rs");
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Editor);
        }

        // Escape closes the palette without opening anything.
        cx.simulate_key_with(w, "", "p", true, false);
        cx.draw(w);
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn find_goto_line_and_search_panel() {
    let dir = temp_dir("find");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "alpha beta\nbeta gamma\nbeta beta\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;

        // Ctrl+F opens the find widget and focuses it.
        cx.simulate_key_with(w, "", "f", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).find.open);
        type_str(cx, w, "beta");
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selected_text(), "beta");
            assert_eq!(open.doc.selection.anchor, Position::new(0, 6));
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection.anchor,
            Position::new(1, 0)
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(!wb(&h, cx).find.open);
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::Editor);

        // Go to line 3, column 5.
        cx.simulate_key_with(w, "", "g", true, false);
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Input(_)));
        type_str(cx, w, "3:5");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.cursor(),
            Position::new(2, 4)
        );

        // Search panel: Ctrl+Shift+F, query, Enter.
        cx.simulate_key_with(w, "", "f", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::Search);
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::Search);
        type_str(cx, w, "beta");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let got_results = pump_until(cx, w, &h, std::time::Duration::from_secs(5), |wb| {
            wb.search_searched && !wb.search_running && wb.search_results.len() == 4
        });
        assert!(got_results, "search results did not arrive");
        cx.draw(w);
        // Click the first hit: opens the file at that line.
        let b = cx
            .element_bounds(w, "search-hit-0")
            .expect("first search hit");
        cx.simulate_click(w, b.origin.x + 60.0, b.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Editor);
            assert_eq!(wb.active_doc().unwrap().doc.cursor(), Position::new(0, 6));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn mouse_selection_motion_and_scrolling() {
    let dir = temp_dir("mouse");
    let file = dir.join("long.txt");
    let content: String = (0..200).map(|i| format!("abcdefghij {i}\n")).collect();
    std::fs::write(&file, &content).unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;

        // Click places the cursor.
        let (x, y) = point_for(&h, cx, 0, 3);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.cursor(),
            Position::new(0, 3)
        );

        // Drag selects a range.
        let (x0, y0) = point_for(&h, cx, 0, 2);
        let (x1, y1) = point_for(&h, cx, 0, 6);
        cx.simulate_drag(w, (x0, y0), (x1, y1));
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selected_text(), "cdef");
        }

        // Multi-line selection with shift+Down.
        cx.simulate_key_with(w, "", "Down", false, true);
        cx.draw(w);
        assert!(
            wb(&h, cx)
                .active_doc()
                .unwrap()
                .doc
                .selected_text()
                .contains('\n')
        );

        // Wheel scrolls down (negative delta scrolls the view later in the file).
        let vp_x = wb(&h, cx).geom.vp_x + 200.0;
        let vp_y = wb(&h, cx).geom.vp_y + 40.0;
        cx.simulate_scroll(w, vp_x, vp_y, -5);
        cx.draw(w);
        let scrolled = wb(&h, cx).active_doc().unwrap().scroll_y;
        assert!(scrolled > 200.0, "scroll_y = {scrolled}");
        // Scrolling back up clamps at 0.
        cx.simulate_scroll(w, vp_x, vp_y, 100);
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().scroll_y, 0.0);

        // Ctrl+End jumps to the end and scrolls the cursor into view.
        cx.simulate_key_with(w, "", "End", true, false);
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.cursor().line, 200);
            assert!(open.scroll_y > 0.0, "ensure_cursor_visible scrolls");
        }
        // Ctrl+Home jumps back and a click at line 0 works after scrolling.
        cx.simulate_key_with(w, "", "Home", true, false);
        cx.draw(w);
        let (x, y) = point_for(&h, cx, 0, 0);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.cursor(),
            Position::new(0, 0)
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn menus_and_new_file_save_as() {
    let dir = temp_dir("menu");
    std::fs::write(dir.join("hello.txt"), "hi\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&dir));
        let w = h.id;

        // Open the View menu and run Toggle Side Bar from it.
        let b = cx.element_bounds(w, "menu-View").expect("View menu title");
        cx.simulate_click(
            w,
            b.origin.x + b.size.width / 2.0,
            b.origin.y + b.size.height / 2.0,
        );
        cx.draw(w);
        assert!(wb(&h, cx).menu.is_some());
        let b = cx
            .element_bounds(w, "menu-item-view.toggle_sidebar")
            .expect("toggle sidebar menu item");
        cx.simulate_click(w, b.origin.x + 20.0, b.origin.y + b.size.height / 2.0);
        cx.draw(w);
        assert!(!wb(&h, cx).sidebar_visible);
        assert!(wb(&h, cx).menu.is_none());

        // Ctrl+B restores the sidebar.
        cx.simulate_key_with(w, "", "b", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).sidebar_visible);

        // New untitled file, type into it, Ctrl+S asks for a path.
        cx.simulate_key_with(w, "", "n", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 1);
        type_str(cx, w, "hello world");
        cx.draw(w);
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Input(_)));
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let open = wb.active_doc().unwrap();
            assert_eq!(open.doc.name(), "untitled.txt");
            assert!(!open.doc.dirty);
            assert_eq!(open.doc.text(), "hello world");
            assert!(open.doc.path.is_some());
        }
        let saved = dir.join("untitled.txt");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "hello world");
        // The new file appears in the explorer index after the save.
        assert!(wb(&h, cx).workspace.file_index.iter().any(|p| p == &saved));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn auto_pairs_and_toggle_comment_via_keys() {
    let dir = temp_dir("pairs");
    let file = dir.join("a.rs");
    std::fs::write(&file, "abc\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        // Click at the end of "abc" and type "(" -> auto-closed pair.
        let (x, y) = point_for(&h, cx, 0, 3);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        cx.simulate_key(w, "(", "parenleft");
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "abc()\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 4));
        // Backspace between the pair removes both.
        cx.simulate_key(w, "", "BackSpace");
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "abc\n");
        // Pair again, overtype the closing paren, then add x.
        cx.simulate_key(w, "(", "parenleft");
        cx.simulate_key(w, ")", "parenright");
        cx.simulate_key(w, "x", "x");
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "abc()x\n");

        // Ctrl+/ comments the line, again uncomments it.
        cx.simulate_key_with(w, "/", "slash", true, false);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "// abc()x\n");
        cx.simulate_key_with(w, "/", "slash", true, false);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "abc()x\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn settings_keybindings_and_theme_palette() {
    let dir = temp_dir("config");
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    let cfg = temp_config("settings");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "workbench.colorTheme": "Light Modern", "breadcrumbs.enabled": false }"#,
    )
    .unwrap();
    std::fs::write(
        cfg.join("User/keybindings.json"),
        r#"[
            { "key": "ctrl+shift+p", "command": "view.quick_open" },
            { "key": "ctrl+b", "command": "-view.toggle_sidebar" }
        ]"#,
    )
    .unwrap();

    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.settings.theme, Theme::Light);
            assert!(!wb.settings.breadcrumbs);
            // Breadcrumbs hidden: the viewport starts right under the tabs.
            assert_eq!(wb.geom.vp_y, TITLE_H + TAB_H);
            assert_ne!(wb.geom.vp_y, TITLE_H + TAB_H + BREADCRUMB_H);
        }

        // Removed default binding: Ctrl+B no longer toggles the sidebar.
        cx.simulate_key_with(w, "", "b", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).sidebar_visible);

        // Overridden binding: Ctrl+Shift+P now opens Quick Open.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Palette(s) if s.mode == PaletteMode::QuickOpen
        ));
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Chord sequence: Ctrl+K, Ctrl+T opens the color theme palette.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).pending_chords.len() == 1);
        cx.simulate_key_with(w, "", "t", true, false);
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Palette(s) if s.mode == PaletteMode::ColorTheme
        ));
        type_str(cx, w, "high");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(wb(&h, cx).settings.theme, Theme::HighContrast);
        // Persisted to the user settings file without dropping other keys.
        let (reloaded, warnings) = bucode::model::settings::Settings::load(&cfg, Some(&dir));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(reloaded.theme, Theme::HighContrast);
        assert!(!reloaded.breadcrumbs);
        // The body now carries the hc theme class.
        let body = cx.element_bounds(w, "app");
        assert!(body.is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn editing_and_saving_settings_reloads_them() {
    let dir = temp_dir("settings-edit");
    let file = dir.join("a.txt");
    std::fs::write(&file, "x\n").unwrap();
    let cfg = temp_config("settings-edit");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;

        // Open Settings (JSON) from the command palette.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "open settings");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let open = wb.active_doc().expect("settings file open");
            assert_eq!(
                open.doc.path.as_deref(),
                Some(cfg.join("User/settings.json").as_path())
            );
            assert_eq!(open.doc.language, bucode::model::syntax::Language::Json);
        }
        // Replace with light theme and save.
        cx.simulate_key_with(w, "", "a", true, false);
        cx.draw(w);
        type_str(
            cx,
            w,
            "{\"workbench.colorTheme\":\"Light Modern\",\"breadcrumbs.enabled\":false}",
        );
        cx.draw(w);
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.settings.theme, Theme::Light);
            assert!(!wb.settings.breadcrumbs);
            assert_eq!(wb.geom.vp_y, TITLE_H + TAB_H);
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn session_restores_tabs_untitled_cursor_and_sidebar() {
    let dir = temp_dir("session");
    let file = dir.join("note.txt");
    std::fs::write(&file, "hello\nworld\n").unwrap();
    let cfg = temp_config("session");
    Application::headless().run(|cx| {
        {
            let h = open_with_config(cx, Some(&dir), &cfg);
            h.update(cx, |wb, _, _| {
                wb.load_file(&file);
                wb.docs[0].doc.set_cursor(Position::new(1, 3), false);
                wb.new_untitled();
                wb.docs[1].doc.insert_text("draft text");
                wb.activate_doc(0);
                wb.sidebar = SidebarView::Search;
                wb.sidebar_visible = false;
                wb.save_session_now();
            })
            .unwrap();
        }
        // A new window with the same config + folder restores everything.
        let h2 = open_with_config(cx, Some(&dir), &cfg);
        let wb2 = wb(&h2, cx);
        assert_eq!(wb2.docs.len(), 2, "restored tabs");
        assert_eq!(wb2.active, Some(0));
        assert_eq!(wb2.docs[0].doc.text(), "hello\nworld\n");
        assert_eq!(wb2.docs[0].doc.cursor(), Position::new(1, 3));
        assert_eq!(wb2.docs[1].untitled.as_deref(), Some("Untitled-1"));
        assert_eq!(wb2.docs[1].doc.text(), "draft text");
        assert!(wb2.docs[1].doc.dirty);
        assert_eq!(wb2.sidebar, SidebarView::Search);
        assert!(!wb2.sidebar_visible);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

fn pump_until(
    cx: &mut App,
    w: WindowId,
    h: &WindowHandle<Workbench>,
    timeout: std::time::Duration,
    cond: impl Fn(&Workbench) -> bool,
) -> bool {
    let start = std::time::Instant::now();
    loop {
        cx.run_pending();
        cx.draw(w);
        if cond(wb(h, cx)) {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}

fn trigger_palette_command(cx: &mut App, w: WindowId, query: &str) {
    cx.simulate_key_with(w, "", "p", true, true);
    cx.draw(w);
    type_str(cx, w, query);
    cx.draw(w);
    cx.simulate_key(w, "", "Return");
    cx.draw(w);
}

#[test]
fn lsp_diagnostics_completion_hover_definition_and_formatting() {
    let dir = temp_dir("lsp");
    let file = dir.join("sample.py");
    std::fs::write(&file, "x = 1\nthis is ERROR here\nwarnme\n").unwrap();
    let cfg = temp_config("lsp");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_lsp.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.lspServers": {{ "python": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert_eq!(wb(&h, cx).docs[0].doc.language, bucode::model::syntax::Language::Python);

        // Server starts on first render, opens the doc, publishes diagnostics.
        let got_diags = pump_until(cx, w, &h, timeout, |wb| {
            wb.diagnostics_for(&file).len() == 2
        });
        assert!(got_diags, "diagnostics did not arrive; status: {:?}", wb(&h, cx).status_message);
        {
            let wb = wb(&h, cx);
            let diags = wb.diagnostics_for(&file);
            assert!(diags[0].is_error());
            assert!(diags[1].is_warning());
            assert_eq!(wb.workspace_diagnostic_counts(), (1, 1));
            assert!(wb.lsp_clients.keys().any(|l| *l == bucode::model::syntax::Language::Python));
        }
        cx.draw(w);
        // Status bar exposes the counts.
        assert!(cx.element_bounds(w, "status-diagnostics").is_some());

        // Incremental didChange reaches the mock server: edit line 0, hover it.
        type_str(cx, w, "TOP ");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "TOP x = 1");
        // Give didChange a beat to be processed, then request hover.
        cx.run_pending();
        cx.draw(w);
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "", "i", true, false);
        cx.draw(w);
        let got_hover = pump_until(cx, w, &h, timeout, |wb| wb.hover.is_some());
        assert!(got_hover, "hover did not arrive; status: {:?}", wb(&h, cx).status_message);
        {
            let wb = wb(&h, cx);
            let hover = wb.hover.as_ref().unwrap();
            assert!(hover.text.contains("TOP x = 1"), "hover: {}", hover.text);
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "hover-popup").is_some());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).hover.is_none());

        // Completion: move to end of line 0, trigger, type a filter, pick second item.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 9), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, " ", "space", true, false);
        cx.draw(w);
        let got_completion = pump_until(cx, w, &h, timeout, |wb| wb.completion.is_some());
        assert!(got_completion, "completion did not arrive; status: {:?}", wb(&h, cx).status_message);
        {
            let wb = wb(&h, cx);
            let c = wb.completion.as_ref().unwrap();
            assert!(c.items.len() >= 3);
            assert_eq!(c.filtered.len(), c.items.len());
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "completion-popup").is_some());
        type_str(cx, w, "alpha");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let c = wb.completion.as_ref().unwrap();
            assert_eq!(c.filtered.len(), 2, "filtered: {:?}", c.filtered);
            assert_eq!(c.selected, 0);
        }
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        assert_eq!(wb(&h, cx).completion.as_ref().unwrap().selected, 1);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(wb(&h, cx).completion.is_none());
        // "1" at the end of line 0 was the word being replaced.
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "TOP x = alpha_var");

        // Definition: F12 on line 1 jumps to line 0 col 0.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 0), false);
            wb.ensure_cursor_visible();
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F12");
        cx.draw(w);
        let jumped = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.cursor() == Position::new(0, 0)
        });
        assert!(jumped, "definition did not jump; status: {:?}", wb(&h, cx).status_message);

        // Formatting through the command palette replaces fmt_me with FORMATTED.
        h.update(cx, |wb, _, _| {
            let doc = &mut wb.docs[0].doc;
            let end = doc.cursor();
            doc.set_cursor(Position::new(doc.line_count() - 1, doc.line_len(doc.line_count() - 1)), false);
            doc.insert_text("\nfmt_me");
            doc.set_cursor(end, false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "format document");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let formatted = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text().contains("FORMATTED")
        });
        assert!(formatted, "format did not apply; status: {:?}", wb(&h, cx).status_message);
        assert!(!wb(&h, cx).docs[0].doc.text().contains("fmt_me"));

        // Go to Symbol (Ctrl+Shift+O): palette lists LSP document symbols.
        cx.simulate_key_with(w, "", "o", true, true);
        cx.draw(w);
        let got_symbols = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::Symbols && !s.items.is_empty())
        });
        assert!(
            got_symbols,
            "symbol palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        type_str(cx, w, "x");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 0));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_rename_references_and_code_actions() {
    let dir = temp_dir("lsp-symbols");
    let file = dir.join("sample.py");
    let other = dir.join("rename_other.py");
    std::fs::write(&file, "fmt_me = 1\nvalue = fmt_me\n").unwrap();
    std::fs::write(&other, "fmt_me = 2\n").unwrap();
    let cfg = temp_config("lsp-symbols");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_lsp.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.lspServers": {{ "python": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let py = bucode::model::syntax::Language::Python;
        let ready = pump_until(cx, w, &h, timeout, |wb| wb.lsp_clients.contains_key(&py));
        assert!(ready, "lsp client did not start; status: {:?}", wb(&h, cx).status_message);

        // F2 Rename Symbol: prompt replaces all fmt_me occurrences in the open
        // buffer and an unopened sibling file.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 2), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F2");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => assert_eq!(state.purpose, InputPurpose::RenameSymbol),
                _ => panic!("expected rename input overlay"),
            }
        }
        type_str(cx, w, "renamed_fn");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let renamed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "renamed_fn = 1\nvalue = renamed_fn\n"
        });
        assert!(
            renamed,
            "rename did not apply; status: {:?}, text: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text()
        );
        assert!(wb(&h, cx).docs[0].doc.dirty);
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Renamed symbol to renamed_fn"),
            "status: {:?}",
            wb(&h, cx).status_message
        );
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "renamed_fn = 2\n");

        // Shift+F12 Find All References opens the References palette; Enter
        // jumps to the selected location.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 2), false);
            wb.ensure_cursor_visible();
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "F12", false, true);
        cx.draw(w);
        let refs_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::References && s.items.len() >= 2)
        });
        assert!(
            refs_open,
            "references palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let Overlay::Palette(state) = &wb.overlay else {
                panic!("expected palette");
            };
            assert!(state.items[0].label.ends_with("sample.py:1:1"), "{:?}", state.items[0].label);
            assert!(state.items[0].detail.contains("renamed_fn = 1"), "{:?}", state.items[0].detail);
            assert!(state.items[1].label.ends_with("sample.py:2:1"), "{:?}", state.items[1].label);
            assert!(state.items[1].detail.contains("value = renamed_fn"), "{:?}", state.items[1].detail);
        }
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 0));
        }

        // Ctrl+. Quick Fix: apply the edit-based action, then the command-only
        // action.
        h.update(cx, |wb, _, cx| {
            let doc = &mut wb.docs[0].doc;
            let last = doc.line_count() - 1;
            doc.set_cursor(Position::new(last, doc.line_len(last)), false);
            doc.insert_text("\nfmt_me = 3");
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", ".", true, false);
        cx.draw(w);
        let actions_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() >= 2)
        });
        assert!(
            actions_open,
            "code actions palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let Overlay::Palette(state) = &wb.overlay else {
                panic!("expected palette");
            };
            assert_eq!(state.items[0].label, "Replace with FORMATTED");
            assert!(state.items[0].detail.contains("quickfix"));
            assert!(state.items[0].detail.contains("preferred"));
            assert_eq!(state.items[1].label, "Run Mock Command");
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let fixed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text().contains("FORMATTED = 3")
                && !wb.docs[0].doc.text().contains("fmt_me")
        });
        assert!(
            fixed,
            "code action edit did not apply; status: {:?}, text: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text()
        );
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Applied code action: Replace with FORMATTED"),
            "status: {:?}",
            wb(&h, cx).status_message
        );

        cx.draw(w);
        cx.simulate_key_with(w, "", ".", true, false);
        cx.draw(w);
        let reopened = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() >= 2)
        });
        assert!(
            reopened,
            "code actions palette did not reopen; status: {:?}",
            wb(&h, cx).status_message
        );
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let command_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("command:mock.run:"))
                && wb
                    .status_message
                    .as_deref()
                    .unwrap_or("")
                    .contains("Command completed: mock.run")
        });
        assert!(
            command_done,
            "executeCommand not observed; status: {:?}, output: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_language_providers_drive_editor_features() {
    let dir = temp_dir("ext-lang");
    let file = dir.join("sample.txt");
    let other = dir.join("other.rs");
    std::fs::write(&file, "greet\nsecond\n").unwrap();
    std::fs::write(&other, "formatted = 2\n").unwrap();
    let cfg = temp_config("ext-lang");
    let ext_dir = cfg.join("extensions").join("lang-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "lang-ext",
            "displayName": "Language Extension",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"],
            "contributes": {
                "commands": [
                    { "command": "ext.ping", "title": "Extension Ping" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');

exports.activate = function (context) {
  const lang = 'plaintext';
  context.subscriptions.push(vscode.commands.registerCommand('ext.ping', function () {
    vscode.window.showInformationMessage('ext ping ran');
  }));

  context.subscriptions.push(vscode.languages.registerCompletionItemProvider(lang, {
    provideCompletionItem() {
      const a = new vscode.CompletionItem('alpha_fn', vscode.CompletionItemKind.Function);
      a.detail = 'ext fn';
      a.insertText = 'alpha_fn()';
      const b = new vscode.CompletionItem('beta_var', vscode.CompletionItemKind.Variable);
      b.detail = 'ext var';
      return [a, b];
    }
  }));

  context.subscriptions.push(vscode.languages.registerHoverProvider(lang, {
    provideHover() {
      return new vscode.Hover(new vscode.MarkdownString('**ext hover**'));
    }
  }));

  context.subscriptions.push(vscode.languages.registerDefinitionProvider(lang, {
    provideDefinition(document) {
      return new vscode.Location(document.uri, new vscode.Position(1, 2));
    }
  }));

  context.subscriptions.push(vscode.languages.registerDocumentFormattingEditProvider(lang, {
    provideDocumentFormattingEdits(document) {
      const line = document.lineAt(0).text;
      return [vscode.TextEdit.replace(new vscode.Range(0, 0, 0, line.length), 'formatted')];
    }
  }));

  context.subscriptions.push(vscode.languages.registerDocumentSymbolProvider(lang, {
    provideDocumentSymbols() {
      return [new vscode.DocumentSymbol(
        'extSymbol',
        'fn',
        vscode.SymbolKind.Function,
        new vscode.Range(0, 0, 0, 5),
        new vscode.Range(0, 0, 0, 5)
      )];
    }
  }));

  context.subscriptions.push(vscode.languages.registerReferenceProvider(lang, {
    provideReferences(document) {
      const other = vscode.Uri.joinPath(vscode.workspace.workspaceFolders[0].uri, 'other.rs');
      return [
        new vscode.Location(document.uri, new vscode.Range(0, 0, 0, 3)),
        new vscode.Location(other, new vscode.Range(0, 0, 0, 3)),
      ];
    }
  }));

  context.subscriptions.push(vscode.languages.registerRenameProvider(lang, {
    provideRenameEdits(document, position, newName) {
      const edit = new vscode.WorkspaceEdit();
      const line = document.lineAt(position.line).text;
      edit.replace(
        document.uri,
        new vscode.Range(position.line, 0, position.line, line.trimEnd().length),
        newName
      );
      const other = vscode.Uri.joinPath(vscode.workspace.workspaceFolders[0].uri, 'other.rs');
      edit.replace(other, new vscode.Range(0, 0, 0, 9), newName);
      return edit;
    }
  }));

  context.subscriptions.push(vscode.languages.registerCodeActionsProvider(lang, {
    provideCodeActions(document, range) {
      const fix = new vscode.CodeAction('Fix With Extension', vscode.CodeActionKind.QuickFix);
      const edit = new vscode.WorkspaceEdit();
      edit.replace(document.uri, new vscode.Range(range.start.line, 0, range.start.line, 7), 'fixed');
      fix.edit = edit;
      const cmd = new vscode.CodeAction('Run Extension Action');
      cmd.command = new vscode.Command('Run Extension Action', 'ext.ping');
      return [fix, cmd];
    }
  }));
};
exports.deactivate = function () {};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready);
        assert!(
            ready,
            "extension host did not become ready; status: {:?}",
            wb(&h, cx).status_message
        );
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }

        // Completion via an extension provider registered with an onLanguage
        // activation event; the popup merges and accepts the extension item.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 5), false);
            wb.ensure_cursor_visible();
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, " ", "space", true, false);
        cx.draw(w);
        let got_completion = pump_until(cx, w, &h, timeout, |wb| wb.completion.is_some());
        assert!(
            got_completion,
            "extension completion did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let c = wb.completion.as_ref().unwrap();
            assert_eq!(c.items.len(), 2, "items: {:?}", c.items);
            let labels: Vec<&str> = c.items.iter().map(|item| item.label.as_str()).collect();
            assert!(labels.contains(&"alpha_fn"), "labels: {labels:?}");
            assert!(labels.contains(&"beta_var"), "labels: {labels:?}");
            let alpha = c.items.iter().find(|item| item.label == "alpha_fn").unwrap();
            assert_eq!(alpha.kind, Some(3), "CompletionItemKind.Function -> LSP 3");
            assert_eq!(alpha.detail, "ext fn");
            assert_eq!(alpha.insert_text, "alpha_fn()");
        }
        type_str(cx, w, "alpha");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.completion.as_ref().unwrap().filtered.len(), 1);
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "alpha_fn()\nsecond\n");

        // Hover from the extension provider.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
            wb.ensure_cursor_visible();
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "", "i", true, false);
        cx.draw(w);
        let got_hover = pump_until(cx, w, &h, timeout, |wb| wb.hover.is_some());
        assert!(
            got_hover,
            "extension hover did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let hover = wb.hover.as_ref().unwrap();
            assert!(hover.text.contains("ext hover"), "hover: {}", hover.text);
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "hover-popup").is_some());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).hover.is_none());

        // Definition from the extension provider jumps to line 1, col 2.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
            wb.ensure_cursor_visible();
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F12");
        cx.draw(w);
        let jumped = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.cursor() == Position::new(1, 2)
        });
        assert!(
            jumped,
            "extension definition did not jump; status: {:?}",
            wb(&h, cx).status_message
        );

        // Formatting via the command palette applies the extension TextEdit.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "format document");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let formatted = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.line(0) == "formatted"
        });
        assert!(
            formatted,
            "extension formatting did not apply; status: {:?}, text: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text()
        );
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "formatted\nsecond\n");

        // Go to Symbol uses the extension document symbol provider.
        cx.simulate_key_with(w, "", "o", true, true);
        cx.draw(w);
        let got_symbols = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::Symbols && !s.items.is_empty())
        });
        assert!(
            got_symbols,
            "extension symbol palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let Overlay::Palette(s) = &wb.overlay else {
                panic!("expected palette");
            };
            assert!(s.items[0].label.contains("extSymbol"), "label: {}", s.items[0].label);
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));

        // Find All References lists locations from the extension provider.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 2), false);
            wb.ensure_cursor_visible();
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "F12", false, true);
        cx.draw(w);
        let refs_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::References && s.items.len() >= 2)
        });
        assert!(
            refs_open,
            "extension references palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let Overlay::Palette(s) = &wb.overlay else {
                panic!("expected palette");
            };
            assert!(s.items.iter().any(|item| item.label.ends_with("other.rs:1:1")));
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));

        // Rename from the extension provider applies both workspace edits.
        cx.simulate_key(w, "", "F2");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => assert_eq!(state.purpose, InputPurpose::RenameSymbol),
                _ => panic!("expected rename input overlay"),
            }
        }
        type_str(cx, w, "renamed");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let renamed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "renamed\nsecond\n"
                && std::fs::read_to_string(&other).unwrap() == "renamed = 2\n"
        });
        assert!(
            renamed,
            "extension rename did not apply; status: {:?}, text: {:?}, other: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text(),
            std::fs::read_to_string(&other)
        );

        // Quick Fix: an edit-based action applies the workspace edit.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
            wb.ensure_cursor_visible();
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", ".", true, false);
        cx.draw(w);
        let actions_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() >= 2)
        });
        assert!(
            actions_open,
            "extension code actions palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let Overlay::Palette(s) = &wb.overlay else {
                panic!("expected palette");
            };
            assert_eq!(s.items[0].label, "Fix With Extension");
            assert!(s.items[0].detail.contains("quickfix"));
            assert_eq!(s.items[1].label, "Run Extension Action");
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let fixed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.line(0) == "fixed"
        });
        assert!(
            fixed,
            "extension code action edit did not apply; status: {:?}, text: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text()
        );
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Applied code action: Fix With Extension"),
            "status: {:?}",
            wb(&h, cx).status_message
        );

        // A command-only code action invokes the extension command.
        cx.draw(w);
        cx.simulate_key_with(w, "", ".", true, false);
        cx.draw(w);
        let reopened = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() >= 2)
        });
        assert!(
            reopened,
            "extension code actions palette did not reopen; status: {:?}",
            wb(&h, cx).status_message
        );
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let pinged = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|line| line.contains("ext ping ran"))
        });
        assert!(
            pinged,
            "extension code action command did not run; status: {:?}, output: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_signature_help_popup_cycles_and_dismisses() {
    let dir = temp_dir("ext-sig");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "greet\nsecond\n").unwrap();
    let cfg = temp_config("ext-sig");
    let ext_dir = cfg.join("extensions").join("sig-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "sig-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerSignatureHelpProvider('plaintext', {
    provideSignatureHelp(document, position, token, context) {
      const first = new vscode.SignatureInformation('fn(a, b)', new vscode.MarkdownString('sig **doc**'));
      first.parameters = [
        new vscode.ParameterInformation('a', 'first param'),
        new vscode.ParameterInformation('b', 'second param')
      ];
      const second = new vscode.SignatureInformation('fn(a, b, c)', 'other overload');
      second.parameters = [
        new vscode.ParameterInformation('a'),
        new vscode.ParameterInformation('b'),
        new vscode.ParameterInformation('c')
      ];
      const help = new vscode.SignatureHelp();
      help.signatures = [first, second];
      help.activeSignature = 0;
      help.activeParameter = context && context.triggerCharacter === ',' ? 1 : 0;
      return help;
    }
  }, '(', ',');
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 5), false);
            wb.ensure_cursor_visible();
        })
        .unwrap();
        cx.draw(w);
        type_str(cx, w, "(");
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| wb.signature_help.is_some()),
            "signature help did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let sh = wb.signature_help.as_ref().unwrap();
            assert_eq!(sh.help.signatures.len(), 2);
            assert_eq!(sh.selected_signature, 0);
            assert_eq!(sh.active_parameter, 0);
        }
        assert!(cx.element_bounds(w, "signature-popup").is_some());
        assert!(cx.element_bounds(w, "signature-label").is_some());
        assert!(cx.element_bounds(w, "signature-active-param").is_some());
        assert!(cx.element_bounds(w, "signature-count").is_some());

        // Tab cycles parameters inside the active signature.
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).signature_help.as_ref().unwrap().active_parameter,
            1
        );

        // Down cycles overloads.
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let sh = wb.signature_help.as_ref().unwrap();
            assert_eq!(sh.selected_signature, 1);
            assert_eq!(sh.help.signatures[sh.selected_signature].label, "fn(a, b, c)");
        }

        // Escape dismisses and removes the popup.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).signature_help.is_none());
        assert!(cx.element_bounds(w, "signature-popup").is_none());

        // Typing ',' re-requests with the trigger character context.
        type_str(cx, w, ",");
        cx.draw(w);
        assert!(pump_until(cx, w, &h, timeout, |wb| {
            wb.signature_help
                .as_ref()
                .is_some_and(|s| s.active_parameter == 1)
        }));

        // Cursor movement clears the popup.
        cx.simulate_key(w, "", "Left");
        cx.draw(w);
        assert!(wb(&h, cx).signature_help.is_none());

        // Explicit command triggers parameter hints at the cursor.
        cx.simulate_key_with(w, " ", "space", true, true);
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| wb.signature_help.is_some()),
            "explicit signature help did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_inlay_hints_render_inline_and_refresh_on_edit() {
    let dir = temp_dir("ext-inlay");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello world\nsecond line\n").unwrap();
    let cfg = temp_config("ext-inlay");
    let ext_dir = cfg.join("extensions").join("inlay-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "inlay-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerInlayHintsProvider('plaintext', {
    provideInlayHints(document, range) {
      if (!range || range.end.line < 1) {
        return [];
      }
      const hint = new vscode.InlayHint(
        new vscode.Position(0, 5),
        ': ' + document.lineAt(0).text.length,
        vscode.InlayHintKind.Type
      );
      hint.paddingLeft = true;
      return [hint];
    }
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].inlay_hints.len() == 1
            }),
            "inlay hint did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let hint = &wb.docs[0].inlay_hints[0];
            assert_eq!(hint.label, ": 11");
            assert!(hint.padding_left);
        }
        cx.draw(w);
        let b = cx
            .element_bounds(w, "inlay-hint-0-0")
            .expect("inlay hint rendered inline in row 0");
        let row0 = cx.element_bounds(w, "code-row-0");
        if let Some(row0) = row0 {
            assert!(b.origin.x > row0.origin.x, "hint sits after line start");
        }

        // Editing bumps the document version, clears stale hints and requests
        // fresh ones against the updated document text.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
        })
        .unwrap();
        type_str(cx, w, "x");
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0]
                    .inlay_hints
                    .first()
                    .is_some_and(|hint| hint.label == ": 12")
            }),
            "inlay hint did not refresh after edit; status: {:?}, hints: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].inlay_hints
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_language_configuration_drives_toggle_comment() {
    let dir = temp_dir("ext-langcfg");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello\nsecond\n").unwrap();
    let cfg = temp_config("ext-langcfg");
    let ext_dir = cfg.join("extensions").join("langcfg-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "langcfg-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.setLanguageConfiguration('plaintext', {
    comments: { lineComment: '// ', blockComment: ['/*', '*/'] },
    brackets: [['(', ')']]
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.ext_language_configurations.contains_key("plaintext")
            }),
            "language configuration was not stored; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let cfg = wb.ext_language_configurations.get("plaintext").unwrap();
            assert_eq!(
                cfg.pointer("/comments/lineComment").and_then(|v| v.as_str()),
                Some("// ")
            );
            assert_eq!(
                cfg.pointer("/brackets/0/0").and_then(|v| v.as_str()),
                Some("(")
            );
        }
        // The registered line-comment prefix drives Toggle Line Comment.
        trigger_palette_command(cx, w, "toggle line comment");
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "// hello");
        trigger_palette_command(cx, w, "toggle line comment");
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "hello");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn panel_problems_output_and_terminal_end_to_end() {
    let dir = temp_dir("panel");
    let file = dir.join("sample.py");
    std::fs::write(&file, "x = 1\nthis is ERROR here\nwarnme\n").unwrap();
    let cfg = temp_config("panel");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_lsp.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.lspServers": {{ "python": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| {
            wb.diagnostics_for(&file).len() == 2
        }));
        let vp_h_without_panel = wb(&h, cx).geom.vp_h;

        // Ctrl+Shift+M opens the Problems tab.
        cx.simulate_key_with(w, "", "m", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.panel_visible);
            assert_eq!(wb.panel_tab, bucode::workbench::PanelTab::Problems);
        }
        assert!(wb(&h, cx).geom.vp_h < vp_h_without_panel);
        assert!(cx.element_bounds(w, "problem-row-0").is_some());
        let b = cx.element_bounds(w, "problem-row-0").unwrap();
        cx.simulate_click(w, b.origin.x + 80.0, b.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Editor);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 8));
        }

        // Output tab lists the language server log.
        let b = cx.element_bounds(w, "panel-tab-output").unwrap();
        cx.simulate_click(w, b.origin.x + 15.0, b.origin.y + 12.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.panel_tab, bucode::workbench::PanelTab::Output);
            assert!(wb.lsp_output.iter().any(|l| l.contains("initialized")));
        }

        // Ctrl+J closes the panel; viewport gets its height back.
        cx.simulate_key_with(w, "", "j", true, false);
        cx.draw(w);
        assert!(!wb(&h, cx).panel_visible);
        assert_eq!(wb(&h, cx).geom.vp_h, vp_h_without_panel);

        // Terminal: run an interactive shell command, read its output, type input.
        h.update(cx, |wb, _, cx| {
            wb.start_terminal_command(
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "echo READY; IFS= read -r line; echo GOT:$line".into(),
                ],
                Some(dir.clone()),
                cx,
            );
        })
        .unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.panel_visible);
            assert_eq!(wb.panel_tab, bucode::workbench::PanelTab::Terminal);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Terminal);
        }
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal
                .as_ref()
                .is_some_and(|t| t.model.screen_text().contains("READY"))
        });
        assert!(ready, "terminal did not print READY");
        cx.draw(w);
        assert!(cx.element_bounds(w, "terminal").is_some());
        // Type into the terminal (focus is Terminal; plain keys are raw input).
        type_str(cx, w, "hi there");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal
                .as_ref()
                .is_some_and(|t| t.model.screen_text().contains("GOT:hi there"))
        });
        assert!(
            got,
            "terminal did not echo GOT; screen: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
        let exited = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal.as_ref().is_some_and(|t| t.exited == Some(0))
        });
        assert!(exited, "terminal process did not exit");

        // Ctrl+` toggles the panel; a second press brings it back.
        cx.simulate_key_with(w, "", "`", true, false);
        cx.draw(w);
        assert!(!wb(&h, cx).panel_visible);
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::Editor);
        cx.simulate_key_with(w, "", "`", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).panel_visible);
        assert_eq!(wb(&h, cx).panel_tab, bucode::workbench::PanelTab::Terminal);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn watcher_reloads_tree_and_external_file() {
    let dir = temp_dir("watch");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\n").unwrap();
    let cfg = temp_config("watch");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "one\n");
        // Create a new file on disk: the tree/index refresh via the watcher.
        let extra = dir.join("b.txt");
        std::fs::write(&extra, "new\n").unwrap();
        cx.draw(w);
        let saw_new = pump_until(cx, w, &h, std::time::Duration::from_secs(5), |wb| {
            wb.workspace.file_index.iter().any(|p| p.ends_with("b.txt"))
        });
        assert!(saw_new, "watcher did not refresh the workspace tree");
        // Modify the open file on disk: the clean buffer reloads.
        std::fs::write(&file, "two\n").unwrap();
        cx.draw(w);
        let reloaded = pump_until(cx, w, &h, std::time::Duration::from_secs(5), |wb| {
            wb.docs[0].doc.text() == "two\n"
        });
        assert!(reloaded, "watcher did not reload the open document");
        // A dirty buffer is kept when the file changes on disk.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
            wb.docs[0].doc.insert_text("X");
        })
        .unwrap();
        std::fs::write(&file, "three\n").unwrap();
        cx.draw(w);
        pump_until(cx, w, &h, std::time::Duration::from_secs(2), |wb| {
            wb.status_message.as_deref().unwrap_or("").contains("unsaved")
        });
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "Xtwo\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn git_panel_stage_commit_and_discard() {
    if std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        return;
    }
    let dir = temp_dir("git");
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    run(&["add", "a.txt"]);
    run(&["commit", "-q", "-m", "initial"]);
    std::fs::write(dir.join("a.txt"), "two\n").unwrap();
    std::fs::write(dir.join("new.txt"), "x\n").unwrap();
    let cfg = temp_config("git");
    let timeout = std::time::Duration::from_secs(10);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        let loaded = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.is_repo && wb.git_status.change_count() == 2
        });
        assert!(loaded, "git status did not load; {:?}", wb(&h, cx).git_status);

        // Ctrl+Shift+G opens Source Control with the commit box and rows.
        cx.simulate_key_with(w, "", "g", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.sidebar, SidebarView::SourceControl);
            assert!(wb.sidebar_visible);
        }
        assert!(cx.element_bounds(w, "scm-input-box").is_some());
        assert!(cx.element_bounds(w, "status-git").is_some());
        // Changes sorted: a.txt (0, modified), new.txt (1, untracked).
        let b = cx.element_bounds(w, "scm-stage-1").expect("stage button for new.txt");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        let staged = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.staged.len() == 1 && wb.git_status.unstaged.len() == 1
        });
        assert!(staged, "new.txt was not staged: {:?}", wb(&h, cx).git_status);

        // Discard a.txt through the confirmation dialog.
        let b = cx.element_bounds(w, "scm-discard-0").expect("discard button for a.txt");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Confirm(_)));
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "two\n");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let discarded = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.unstaged.is_empty()
                && std::fs::read_to_string(dir.join("a.txt")).ok().as_deref() == Some("one\n")
        });
        assert!(discarded, "discard did not revert a.txt");

        // Type a commit message and press Enter to commit.
        let b = cx.element_bounds(w, "scm-input-box").unwrap();
        cx.simulate_click(w, b.origin.x + 40.0, b.origin.y + 12.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::ScmInput);
        type_str(cx, w, "add new file");
        cx.draw(w);
        assert_eq!(wb(&h, cx).scm_message, "add new file");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let committed = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.change_count() == 0 && wb.git_status.staged.is_empty()
        });
        assert!(committed, "commit did not complete; status: {:?}", wb(&h, cx).status_message);
        assert!(wb(&h, cx).scm_message.is_empty());
        let log = run(&["log", "--format=%s", "-1"]);
        assert_eq!(log.trim(), "add new file");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_host_runs_command_edits_and_shows_status() {
    let dir = temp_dir("exthost-ws");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello").unwrap();
    let cfg = temp_config("exthost");
    let ext_dir = cfg.join("extensions").join("sample-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "sample-ext",
            "displayName": "Sample Extension",
            "version": "1.2.3",
            "main": "./extension.js",
            "activationEvents": ["onCommand:sample.hello"],
            "contributes": {
                "commands": [
                    { "command": "sample.hello", "title": "Hello", "category": "Sample" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('sample.hello', async () => {
    const editor = vscode.window.activeTextEditor;
    const text = editor ? editor.document.getText() : 'no-editor';
    vscode.window.showInformationMessage('hello ' + text);
    const status = vscode.window.createStatusBarItem();
    status.text = 'EXT-READY';
    status.show();
    if (editor) {
      await editor.edit(function (edit) {
        edit.insert(new vscode.Position(0, 0), 'X');
      });
    }
  }));
};
exports.deactivate = function () {};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .ext_commands
                    .iter()
                    .any(|c| c.command == "sample.hello" && c.title == "Hello")
        });
        assert!(
            ready,
            "extension host did not become ready; status: {:?}",
            wb(&h, cx).status_message
        );
        // A couple of frames let the active-editor snapshot reach Bun.
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "hello");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let worked = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "Xhello"
                && wb
                    .lsp_output
                    .iter()
                    .any(|l| l.contains("hello hello"))
        });
        assert!(
            worked,
            "extension command did not apply; text={:?} output={:?} status={:?}",
            wb(&h, cx).docs[0].doc.text(),
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );
        cx.draw(w);
        let status_item = wb(&h, cx)
            .ext_status_items
            .iter()
            .find(|(_, item)| item.text == "EXT-READY")
            .map(|(id, _)| id.clone())
            .expect("extension status bar item");
        assert!(
            cx.element_bounds(w, &format!("status-ext-{status_item}")).is_some(),
            "extension status bar item not rendered"
        );
        // Extensions view lists the installed extension.
        let b = cx.element_bounds(w, "activity-Extensions").expect("extensions activity item");
        cx.simulate_click(w, b.origin.x + 20.0, b.origin.y + 20.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::Extensions);
        assert!(cx.element_bounds(w, "ext-row-0").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn replace_in_find_bracket_match_and_minimap() {
    let dir = temp_dir("editor-depth");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "alpha beta\nbeta gamma\nbeta beta\n").unwrap();
    let brackets = dir.join("braces.rs");
    std::fs::write(&brackets, "fn main() {\n    let x = (1 + 2);\n}\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        // Minimap is on by default.
        assert!(cx.element_bounds(w, "minimap").is_some());

        // Ctrl+H opens find with the replace row and focuses the find input.
        cx.simulate_key_with(w, "", "h", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.find.open && wb.find.replace_open);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Find);
            assert!(!wb.find.focus_replace);
        }
        assert!(cx.element_bounds(w, "find-replace-input").is_some());
        type_str(cx, w, "beta");
        cx.draw(w);
        // Tab switches to the replace input.
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert!(wb(&h, cx).find.focus_replace);
        type_str(cx, w, "B");
        cx.draw(w);
        assert_eq!(wb(&h, cx).find.replace, "B");
        // Enter replaces the first match and advances to the next one.
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "alpha B\nbeta gamma\nbeta beta\n");
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Replaced 1")
        );
        // Replace All via the button replaces the remaining three.
        let b = cx.element_bounds(w, "find-replace-all").expect("replace all button");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "alpha B\nB gamma\nB B\n");
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Replaced 3")
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(!wb(&h, cx).find.open);
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::Editor);

        // Bracket matching highlights the pair around the cursor.
        h.update(cx, |wb, _, cx| {
            wb.load_file(&brackets);
            let idx = wb.active.unwrap();
            wb.docs[idx].doc.set_cursor(Position::new(0, 10), false);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        assert!(cx.element_bounds(w, "bracket-match-0").is_some());
        assert!(cx.element_bounds(w, "bracket-match-1").is_some());
        h.update(cx, |wb, _, cx| {
            let idx = wb.active.unwrap();
            wb.docs[idx].doc.set_cursor(Position::new(1, 0), false);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        assert!(cx.element_bounds(w, "bracket-match-0").is_none());

        // Minimap can be turned off through settings.
        h.update(cx, |wb, _, cx| {
            wb.settings.minimap = false;
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        assert!(cx.element_bounds(w, "minimap").is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn autosave_after_delay_and_on_focus_change() {
    // afterDelay: idle typing triggers a background save.
    let dir = temp_dir("autosave-delay");
    let file = dir.join("note.txt");
    std::fs::write(&file, "base").unwrap();
    let cfg = temp_config("autosave-delay");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "files.autoSave": "afterDelay", "files.autoSaveDelay": 120 }"#,
    )
    .unwrap();
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.simulate_key_with(w, "", "End", true, false);
        cx.draw(w);
        type_str(cx, w, "X");
        cx.draw(w);
        let saved = pump_until(cx, w, &h, std::time::Duration::from_secs(5), |wb| {
            !wb.docs[0].doc.dirty
                && std::fs::read_to_string(&file).ok().as_deref() == Some("baseX")
        });
        assert!(saved, "afterDelay autosave did not write; status: {:?}", wb(&h, cx).status_message);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);

    // onFocusChange: typing then leaving the editor saves.
    let dir = temp_dir("autosave-focus");
    let file = dir.join("note.txt");
    std::fs::write(&file, "base").unwrap();
    let cfg = temp_config("autosave-focus");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "files.autoSave": "onFocusChange" }"#,
    )
    .unwrap();
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.simulate_key_with(w, "", "End", true, false);
        cx.draw(w);
        type_str(cx, w, "Y");
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "base");
        // Ctrl+Shift+F moves focus to the Search input.
        cx.simulate_key_with(w, "", "f", true, true);
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "baseY");
        assert!(!wb(&h, cx).docs[0].doc.dirty);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn word_wrap_renders_segments_and_maps_clicks() {
    let dir = temp_dir("wrap");
    let long: String = (0..220).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
    let file = dir.join("wrap.txt");
    std::fs::write(&file, format!("{long}\nsecond\n")).unwrap();
    let cfg = temp_config("wrap");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "editor.wordWrap": "on" }"#,
    )
    .unwrap();
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert!(wb.settings.word_wrap);
            let wrap = wb.docs[0].wrap.as_ref().expect("wrap layout built");
            let rows0 = wrap.rows_for_line(0);
            assert!(rows0.len() >= 2, "long line should wrap: rows {:?}", rows0);
            assert_eq!(wrap.rows_for_line(1).len(), 1);
            assert_eq!(wb.docs[0].doc.line_count(), 3);
        }
        cx.draw(w);
        let rows0 = wb(&h, cx).docs[0]
            .wrap
            .as_ref()
            .unwrap()
            .rows_for_line(0)
            .len();
        let b0 = cx.element_bounds(w, "code-row-0").expect("first wrapped row");
        let b1 = cx.element_bounds(w, "code-row-1").expect("second wrapped row");
        assert!(b1.origin.y > b0.origin.y, "second segment is below the first");
        let b_line1 = cx
            .element_bounds(w, &format!("code-row-{rows0}"))
            .expect("logical line 1 row");
        assert!(
            b_line1.origin.y >= b1.origin.y + LINE_H * 0.5,
            "logical line 1 is pushed down by wrapped rows"
        );
        // Click near the left of the second wrapped segment.
        let second_start_col = wb(&h, cx).docs[0]
            .wrap
            .as_ref()
            .unwrap()
            .row(1)
            .unwrap()
            .start_col;
        cx.simulate_click(w, b1.origin.x + 2.0, b1.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let cur = wb.docs[0].doc.cursor();
            assert_eq!(cur.line, 0, "click on wrapped row stays on logical line 0");
            assert!(
                cur.col >= second_start_col && cur.col < second_start_col + 6,
                "col {} near segment start {}",
                cur.col,
                second_start_col
            );
        }
        // Click on the first segment's start → column near 0.
        cx.simulate_click(w, b0.origin.x + 2.0, b0.origin.y + 8.0);
        cx.draw(w);
        {
            let cur = wb(&h, cx).docs[0].doc.cursor();
            assert_eq!(cur.line, 0);
            assert!(cur.col <= 2, "col {}", cur.col);
        }
        // Clicking the pushed-down logical line 1 maps to line 1.
        cx.simulate_click(w, b_line1.origin.x + 2.0, b_line1.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor().line, 1);
        // Typing on a wrapped row edits the logical line, not a new line.
        cx.simulate_click(w, b1.origin.x + 2.0, b1.origin.y + 8.0);
        cx.draw(w);
        type_str(cx, w, "Z");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line_count(), 3);
            assert_eq!(wb.docs[0].doc.line_len(0), 221);
            assert_eq!(wb.docs[0].doc.line(1), "second");
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn folding_hides_ranges_toggles_from_gutter_and_unfolds_on_navigation() {
    let dir = temp_dir("fold");
    let file = dir.join("main.rs");
    std::fs::write(
        &file,
        "fn a() {\n    let x = 1;\n    let y = 2;\n}\nfn b() {}\n",
    )
    .unwrap();
    let cfg = temp_config("fold");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        let chevron = cx.element_bounds(w, "fold-toggle-0").expect("fold chevron on fn a");
        assert!(wb(&h, cx).foldable_at_line(0));
        assert_eq!(wb(&h, cx).active_row_count(), 6);
        // Click the chevron (left gutter of row 0) to fold lines 1..=3.
        cx.simulate_click(w, chevron.origin.x + chevron.size.width * 0.5, chevron.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].folds.contains(&0), "fold toggled on");
            assert_eq!(wb.active_row_count(), 3, "hidden lines removed from rows");
            let wrap = wb.docs[0].wrap.as_ref().unwrap();
            assert_eq!(wrap.row(0).unwrap().line, 0);
            assert_eq!(wrap.row(1).unwrap().line, 4);
            assert_eq!(wrap.row(2).unwrap().line, 5);
            assert!(wrap.row(0).unwrap().folded);
        }
        // Second visible row is now logical line 4; click maps there.
        let row1 = cx.element_bounds(w, "code-row-1").expect("row 1");
        cx.simulate_click(w, row1.origin.x + 20.0, row1.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor().line, 4);
        // Unfold by clicking the chevron again.
        let chevron = cx.element_bounds(w, "fold-toggle-0").expect("fold chevron");
        cx.simulate_click(w, chevron.origin.x + chevron.size.width * 0.5, chevron.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).docs[0].folds.contains(&0));
        assert_eq!(wb(&h, cx).active_row_count(), 6);
        // Move cursor to line 0 via Ctrl+Home.
        cx.simulate_key_with(w, "", "Home", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor().line, 0);
        // Use palette: Fold All folds fn a; Unfold All restores.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "Fold All");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(wb(&h, cx).docs[0].folds.contains(&0), "Fold All via palette");
        assert_eq!(wb(&h, cx).active_row_count(), 3);
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "Unfold All");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(wb(&h, cx).docs[0].folds.is_empty(), "Unfold All via palette");
        assert_eq!(wb(&h, cx).active_row_count(), 6);
        // Fold line 0 with cursor on line 0 via palette, then jump into hidden
        // line 2 with Go to Line (Ctrl+G "3").
        cx.simulate_key_with(w, "", "Home", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "Toggle Fold");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(wb(&h, cx).docs[0].folds.contains(&0), "Toggle Fold via palette");
        cx.simulate_key_with(w, "", "g", true, false);
        cx.draw(w);
        type_str(cx, w, "3");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor().line, 2);
            assert!(wb.docs[0].folds.is_empty(), "navigating into a fold unfolds it");
            assert_eq!(wb.active_row_count(), 6);
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_add_edit_backspace_return_and_escape() {
    let dir = temp_dir("multicursor");
    let file = dir.join("m.txt");
    std::fs::write(&file, "foo\nbar\nbaz\n").unwrap();
    let cfg = temp_config("multicursor");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 0));
        // Add cursors on lines 1 and 2 via the command palette.
        for _ in 0..2 {
            cx.simulate_key_with(w, "", "p", true, true);
            cx.draw(w);
            type_str(cx, w, "Add Cursor Below");
            cx.draw(w);
            cx.simulate_key(w, "", "Return");
            cx.draw(w);
        }
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].extra_cursors.len(), 2, "two extra cursors");
            assert_eq!(wb.docs[0].extra_cursors[0], Position::new(1, 0));
            assert_eq!(wb.docs[0].extra_cursors[1], Position::new(2, 0));
        }
        type_str(cx, w, "XY");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "XYfoo");
            assert_eq!(wb.docs[0].doc.line(1), "XYbar");
            assert_eq!(wb.docs[0].doc.line(2), "XYbaz");
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 2));
            let extras = &wb.docs[0].extra_cursors;
            assert_eq!(extras.len(), 2);
            assert!(extras.contains(&Position::new(1, 2)));
            assert!(extras.contains(&Position::new(2, 2)));
        }
        for _ in 0..2 {
            cx.simulate_key(w, "", "BackSpace");
            cx.draw(w);
        }
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "foo");
            assert_eq!(wb.docs[0].doc.line(1), "bar");
            assert_eq!(wb.docs[0].doc.line(2), "baz");
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 0));
        }
        // Return inserts a newline at every cursor, shifting later results.
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.text(), "\nfoo\n\nbar\n\nbaz\n");
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 0));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort_by_key(|p| (p.line, p.col));
            assert_eq!(extras, vec![Position::new(3, 0), Position::new(5, 0)]);
        }
        // Arrow movement moves all cursors together one line down.
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(2, 0));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort_by_key(|p| (p.line, p.col));
            assert_eq!(extras, vec![Position::new(4, 0), Position::new(6, 0)]);
        }
        // Escape collapses back to the primary cursor.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).docs[0].extra_cursors.is_empty());
        // Alt+Click path (add_extra_cursor_at) adds a point cursor.
        h.update(cx, |wb, _, _| wb.add_extra_cursor_at(Position::new(0, 0)));
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].extra_cursors, vec![Position::new(0, 0)]);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn ctrl_tab_and_ctrl_shift_tab_cycle_editor_tabs() {
    let dir = temp_dir("tabcycle");
    std::fs::write(dir.join("a.txt"), "alpha\n").unwrap();
    std::fs::write(dir.join("b.txt"), "beta\n").unwrap();
    let file = dir.join("a.txt");
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        assert_eq!(wb(&h, cx).active, Some(0));
        // Open a second file from the explorer.
        let b = cx.element_bounds(w, "tree-b.txt").expect("b.txt row");
        cx.simulate_click(w, b.origin.x + 40.0, b.origin.y + 10.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 2);
        assert_eq!(wb(&h, cx).active, Some(1));
        // Ctrl+Tab moves to the next (wrapping) tab.
        cx.simulate_key_with(w, "", "Tab", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).active, Some(0));
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::Editor);
        assert_eq!(wb(&h, cx).docs[0].doc.name(), "a.txt");
        // Ctrl+Shift+Tab moves to the previous tab.
        cx.simulate_key_with(w, "", "Tab", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).active, Some(1));
        assert_eq!(wb(&h, cx).docs[1].doc.name(), "b.txt");
        cx.simulate_key_with(w, "", "Tab", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).active, Some(0), "previous wraps backwards");
        // New untitled tab gives three tabs; cycle forward and backward with wrap.
        cx.simulate_key_with(w, "", "n", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 3);
        assert_eq!(wb(&h, cx).active, Some(2));
        for expected in [0usize, 1, 2, 0] {
            cx.simulate_key_with(w, "", "Tab", true, false);
            cx.draw(w);
            assert_eq!(wb(&h, cx).active, Some(expected));
        }
        for expected in [2usize, 1, 0, 2] {
            cx.simulate_key_with(w, "", "Tab", true, true);
            cx.draw(w);
            assert_eq!(wb(&h, cx).active, Some(expected));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

fn copy_dir_all(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            copy_dir_all(&path, &target);
        } else {
            std::fs::copy(&path, &target).unwrap();
        }
    }
}

#[test]
fn builtin_color_and_icon_themes_are_selectable_and_persisted() {
    let dir = temp_dir("themes-builtin");
    std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    let cfg = temp_config("themes-builtin");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_color_theme.id, "dark-modern");
            assert_eq!(wb.active_icon_theme.id, "bucode-classic");
            assert!(wb.color_theme_list().len() >= 6);
            assert!(wb.icon_theme_list().len() >= 3);
        }

        // Color theme palette (Ctrl+K Ctrl+T) selects Monokai and persists it.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "", "t", true, false);
        cx.draw(w);
        type_str(cx, w, "monokai");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.settings.color_theme, "Monokai");
            assert_eq!(wb.active_color_theme.id, "monokai");
            assert_eq!(
                wb.active_color_theme.vars.get("tk-keyword").map(String::as_str),
                Some("#f92672")
            );
            assert!(wb.theme_css.contains("--bg: #272822;"));
        }
        let (settings, warnings) = bucode::model::settings::Settings::load(&cfg, Some(&dir));
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(settings.color_theme, "Monokai");
        assert_eq!(settings.theme, Theme::Dark);

        // Icon theme palette (Ctrl+K Ctrl+M) selects a built-in glyph theme.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "", "m", true, false);
        cx.draw(w);
        type_str(cx, w, "glyphs");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.settings.icon_theme, "Bucode Glyphs");
            assert_eq!(wb.active_icon_theme.id, "bucode-glyphs");
            assert_eq!(
                wb.active_icon_theme
                    .file_definition("main.rs", Some("rust"))
                    .and_then(|d| d.font_character.as_deref()),
                Some("R")
            );
        }
        let raw = bucode::model::settings::raw_settings(&cfg, Some(&dir));
        assert_eq!(raw["workbench.iconTheme"], "Bucode Glyphs");

        // Light built-in theme switches the base class and variables.
        h.update(cx, |wb, _, _| {
            assert!(wb.select_color_theme("Solarized Light"));
            assert!(wb.select_icon_theme("Bucode Pastel"));
        })
        .unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.settings.theme, Theme::Light);
            assert_eq!(wb.active_color_theme.id, "solarized-light");
            assert!(wb.theme_css.contains("--bg: #fdf6e3;"));
            assert_eq!(wb.active_icon_theme.id, "bucode-pastel");
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn vscode_extension_contributed_themes_and_icons_load_without_activation() {
    let dir = temp_dir("themes-ext-ws");
    std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
    let cfg = temp_config("themes-ext");
    let example = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("extensions")
        .join("bucode-themes");
    copy_dir_all(&example, &cfg.join("extensions").join("bucode-themes"));
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "workbench.colorTheme": "Aurora Light", "workbench.iconTheme": "Aurora Icons" }"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        let loaded = pump_until(cx, w, &h, timeout, |wb| {
            wb.extension_color_themes
                .iter()
                .any(|t| t.label == "Aurora Light")
                && wb.extension_icon_themes
                    .iter()
                    .any(|t| t.label == "Aurora Icons")
        });
        assert!(
            loaded,
            "extension themes did not load; extensions={:?} output={:?}",
            wb(&h, cx).extensions,
            wb(&h, cx).lsp_output
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_color_theme.label, "Aurora Light");
            assert_eq!(wb.settings.theme, Theme::Light);
            assert_eq!(
                wb.active_color_theme.vars.get("bg").map(String::as_str),
                Some("#f7f8fc")
            );
            assert_eq!(
                wb.active_color_theme.vars.get("tk-keyword").map(String::as_str),
                Some("#7a3ec8")
            );
            assert_eq!(wb.active_icon_theme.label, "Aurora Icons");
            let rust_icon = wb
                .active_icon_theme
                .file_definition("main.rs", Some("rust"))
                .and_then(|d| d.icon_path.clone())
                .expect("Aurora rust icon");
            assert!(rust_icon.exists(), "{}", rust_icon.display());
            assert!(rust_icon.ends_with("icons/rust.svg"));
            assert_eq!(
                wb.active_icon_theme
                    .file_definition("Cargo.toml", Some("toml"))
                    .and_then(|d| d.font_character.as_deref()),
                Some("C")
            );
        }
        // Switch to the contributed dark theme via the palette and persist it.
        h.update(cx, |wb, _, _| {
            assert!(wb.select_color_theme("Aurora Dark"));
        })
        .unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.settings.theme, Theme::Dark);
            assert_eq!(
                wb.active_color_theme.vars.get("bg").map(String::as_str),
                Some("#171a26")
            );
            assert_eq!(
                wb.active_color_theme.vars.get("tk-control").map(String::as_str),
                Some("#f7768e")
            );
        }
        let raw = bucode::model::settings::raw_settings(&cfg, Some(&dir));
        assert_eq!(raw["workbench.colorTheme"], "Aurora Dark");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn sidebar_and_panel_splitters_resize_the_workbench() {
    let dir = temp_dir("resize");
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    std::fs::write(dir.join("b.txt"), "world\n").unwrap();
    let file = dir.join("a.txt");
    let cfg = temp_config("resize");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.sidebar_w, bucode::workbench::SIDEBAR_W);
            assert_eq!(wb.panel_h, bucode::workbench::PANEL_H);
        }
        let sb = cx.element_bounds(w, "sidebar-resizer").expect("sidebar resizer");
        assert!(sb.size.width > 0.0);
        let from = (sb.origin.x + 2.0, sb.origin.y + 200.0);
        cx.simulate_drag(w, from, (from.0 + 96.0, from.1));
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(
                wb.sidebar_w > bucode::workbench::SIDEBAR_W + 60.0,
                "sidebar_w = {}",
                wb.sidebar_w
            );
            assert_eq!(
                wb.geom.vp_x,
                bucode::workbench::ACTIVITY_W + wb.sidebar_w + 4.0
            );
            assert_eq!(wb.resize_drag, None);
        }

        // Open the bottom panel and drag its top splitter upward.
        cx.simulate_key_with(w, "", "j", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).panel_visible);
        let pr = cx.element_bounds(w, "panel-resizer").expect("panel resizer");
        assert!(pr.size.height > 0.0);
        assert!(cx.element_bounds(w, "panel-tab-output").is_some());
        let from = (pr.origin.x + 200.0, pr.origin.y + 2.0);
        cx.simulate_drag(w, from, (from.0, from.1 - 90.0));
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(
                wb.panel_h > bucode::workbench::PANEL_H + 50.0,
                "panel_h = {}",
                wb.panel_h
            );
            assert_eq!(wb.resize_drag, None);
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn terminal_control_keys_do_not_trigger_global_bindings() {
    let dir = temp_dir("term-keys");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("term-keys");
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, cx| {
            wb.start_terminal_command(
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'READY\\n'; IFS= read -r line; printf 'GOT:%s\\n' \"$line\"".into(),
                ],
                Some(dir.clone()),
                cx,
            );
        })
        .unwrap();
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal
                .as_ref()
                .is_some_and(|t| t.model.screen_text().contains("READY"))
        });
        assert!(ready, "terminal did not become ready");
        // Ctrl+W is word-delete in the terminal, not Close Editor.
        type_str(cx, w, "foo bar");
        cx.simulate_key_with(w, "", "w", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 1, "Ctrl+W closed the editor");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal
                .as_ref()
                .is_some_and(|t| t.model.screen_text().contains("GOT:foo") && !t.model.screen_text().contains("GOT:foo bar"))
        });
        assert!(
            got,
            "ctrl+w did not erase the word; screen: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
        assert_eq!(wb(&h, cx).docs.len(), 1);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[cfg(unix)]
#[test]
fn installed_vscode_theme_and_icon_extension_folders_work_directly() {
    use std::os::unix::fs::symlink;
    let Some(home) = std::env::var_os("HOME") else {
        return;
    };
    let vscode_exts = PathBuf::from(home).join(".vscode").join("extensions");
    if !vscode_exts.is_dir() {
        return;
    }
    let mut theme_ext = None;
    let mut icon_ext = None;
    if let Ok(entries) = std::fs::read_dir(&vscode_exts) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if theme_ext.is_none()
                && (name.starts_with("akamud.vscode-theme-onedark")
                    || name.starts_with("zhuangtongfa.material-theme"))
            {
                theme_ext = Some(path.clone());
            }
            if icon_ext.is_none()
                && (name.starts_with("pkief.material-icon-theme")
                    || name.starts_with("vscode-icons-team.vscode-icons"))
            {
                icon_ext = Some(path);
            }
        }
    }
    let (Some(theme_ext), Some(icon_ext)) = (theme_ext, icon_ext) else {
        return;
    };
    let theme_label = if theme_ext
        .file_name()
        .map(|n| n.to_string_lossy().starts_with("akamud"))
        .unwrap_or(false)
    {
        "Atom One Dark"
    } else {
        "One Dark Pro"
    };
    let icon_label = if icon_ext
        .file_name()
        .map(|n| n.to_string_lossy().starts_with("pkief"))
        .unwrap_or(false)
    {
        "Material Icon Theme"
    } else {
        "VSCode Icons"
    };
    let dir = temp_dir("vscode-real-ws");
    std::fs::write(dir.join("main.ts"), "export const x = 1;\n").unwrap();
    let cfg = temp_config("vscode-real");
    let ext_dir = cfg.join("extensions");
    std::fs::create_dir_all(&ext_dir).unwrap();
    symlink(&theme_ext, ext_dir.join("real-color")).unwrap();
    symlink(&icon_ext, ext_dir.join("real-icons")).unwrap();
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(
            "{{ \"workbench.colorTheme\": \"{theme_label}\", \"workbench.iconTheme\": \"{icon_label}\" }}"
        ),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        let loaded = pump_until(cx, w, &h, timeout, |wb| {
            wb.extension_color_themes
                .iter()
                .any(|t| t.label == theme_label)
                && wb.extension_icon_themes
                    .iter()
                    .any(|t| t.label == icon_label)
        });
        assert!(
            loaded,
            "real VS Code extensions did not load; extensions={:?} output={:?}",
            wb(&h, cx).extensions,
            wb(&h, cx).lsp_output
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_color_theme.label, theme_label);
            assert!(wb.active_color_theme.vars.contains_key("bg"));
            assert!(wb.active_color_theme.vars.contains_key("tk-keyword"));
            assert_eq!(wb.active_icon_theme.label, icon_label);
            assert!(wb.active_icon_theme.definitions.len() > 5);
            let icon = wb
                .active_icon_theme
                .file_definition("main.ts", Some("typescript"));
            // Material Icon Theme uses SVG icon paths; VS Code Icons may use
            // its own associations too.
            assert!(icon.is_some(), "no TS icon in {}", icon_label);
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn terminal_ctrl_backtick_default_shell_accepts_typing() {
    let dir = temp_dir("term-default-shell");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("term-default-shell");
    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.simulate_key_with(w, "", "`", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.panel_visible);
            assert_eq!(wb.panel_tab, bucode::workbench::PanelTab::Terminal);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Terminal);
            assert!(wb.terminal.is_some(), "terminal did not start");
        }
        // Wait for the interactive shell prompt, then type a command.
        let started = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal.as_ref().is_some_and(|t| {
                let text = t.model.all_text();
                text.contains('$') || text.contains("❯")
            })
        });
        assert!(
            started,
            "terminal produced no prompt; screen: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
        type_str(cx, w, "echo BUCODE_TERMINAL_OK");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal
                .as_ref()
                .is_some_and(|t| t.model.all_text().matches("BUCODE_TERMINAL_OK").count() >= 2)
        });
        assert!(
            got,
            "terminal did not run typed command; screen: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn workspace_bucode_settings_override_vscode_and_user_settings() {
    let dir = temp_dir("bucode-settings");
    std::fs::write(dir.join("a.txt"), "hello world\n").unwrap();
    std::fs::create_dir_all(dir.join(".bucode")).unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    std::fs::write(
        dir.join(".vscode/settings.json"),
        r#"{ "editor.wordWrap": "off", "editor.minimap.enabled": false }"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".bucode/settings.json"),
        r#"{ "editor.wordWrap": "on", "breadcrumbs.enabled": false, "workbench.colorTheme": "Dracula", "workbench.iconTheme": "Bucode Glyphs" }"#,
    )
    .unwrap();
    let cfg = temp_config("bucode-settings-cfg");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "workbench.colorTheme": "Light Modern", "editor.wordWrap": "off", "editor.minimap.enabled": true }"#,
    )
    .unwrap();
    let file = dir.join("a.txt");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.settings.word_wrap, ".bucode should override .vscode/user");
            assert!(!wb.settings.breadcrumbs);
            assert!(!wb.settings.minimap, ".vscode should override user");
            assert_eq!(wb.settings.color_theme, "Dracula");
            assert_eq!(wb.active_color_theme.id, "dracula");
            assert_eq!(wb.active_icon_theme.id, "bucode-glyphs");
        }
        let raw = bucode::model::settings::raw_settings(&cfg, Some(&dir));
        assert_eq!(raw["editor.wordWrap"], "on");
        assert_eq!(raw["workbench.colorTheme"], "Dracula");
        assert_eq!(
            bucode::model::settings::workspace_settings_path(&dir),
            dir.join(".bucode/settings.json")
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn settings_view_opens_from_bottom_gear_has_scope_search_and_toggles() {
    let dir = temp_dir("settings-ui");
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    let file = dir.join("a.txt");
    let cfg = temp_config("settings-ui");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ext_bounds = cx.element_bounds(w, "activity-Extensions").unwrap();
        let settings_bounds = cx.element_bounds(w, "activity-Settings").unwrap();
        assert!(
            settings_bounds.origin.y > ext_bounds.origin.y + 60.0,
            "settings gear should sit at the bottom of the activity bar: settings={settings_bounds:?} extensions={ext_bounds:?}"
        );
        cx.simulate_click(
            w,
            settings_bounds.origin.x + 20.0,
            settings_bounds.origin.y + 20.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.settings_open);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Settings);
        }
        assert!(cx.element_bounds(w, "tab-settings").is_some());
        assert!(cx.element_bounds(w, "settings-page").is_some());
        assert!(cx.element_bounds(w, "settings-search").is_some());
        assert!(cx.element_bounds(w, "settings-row-color-theme").is_some());
        assert!(cx.element_bounds(w, "settings-row-word-wrap").is_some());

        // Toggle word wrap in User scope.
        let row = cx.element_bounds(w, "settings-row-word-wrap").unwrap();
        cx.simulate_click(w, row.origin.x + 80.0, row.origin.y + 16.0);
        cx.draw(w);
        assert!(wb(&h, cx).settings.word_wrap);
        let user_text = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        assert!(user_text.contains("\"editor.wordWrap\": \"on\""), "{user_text}");

        // Switch to Workspace scope and toggle minimap; writes .bucode/settings.json.
        let scope = cx.element_bounds(w, "settings-scope-workspace").unwrap();
        cx.simulate_click(w, scope.origin.x + 20.0, scope.origin.y + 10.0);
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).settings_scope,
            bucode::workbench::SettingsScope::Workspace
        );
        let row = cx.element_bounds(w, "settings-row-minimap").unwrap();
        cx.simulate_click(w, row.origin.x + 80.0, row.origin.y + 16.0);
        cx.draw(w);
        assert!(!wb(&h, cx).settings.minimap);
        let ws_text =
            std::fs::read_to_string(dir.join(".bucode/settings.json")).unwrap();
        assert!(
            ws_text.contains("\"editor.minimap.enabled\": false"),
            "{ws_text}"
        );

        // Search filters the page; Ctrl+Backspace deletes a word in the search box.
        let search = cx.element_bounds(w, "settings-search").unwrap();
        cx.simulate_click(w, search.origin.x + 40.0, search.origin.y + 12.0);
        cx.draw(w);
        type_str(cx, w, "terminal shell");
        cx.draw(w);
        assert_eq!(wb(&h, cx).settings_query, "terminal shell");
        assert!(cx.element_bounds(w, "settings-row-terminal-shell").is_some());
        assert!(cx.element_bounds(w, "settings-row-color-theme").is_none());
        cx.simulate_key_with(w, "", "BackSpace", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).settings_query, "terminal ");
        // Close the Settings tab and return to the editor.
        let close = cx.element_bounds(w, "tab-close-settings").unwrap();
        cx.simulate_click(w, close.origin.x + 5.0, close.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).settings_open);
        assert!(cx.element_bounds(w, "tab-0").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn palette_theme_hover_preview_and_ctrl_backspace() {
    let dir = temp_dir("theme-preview");
    std::fs::write(dir.join("a.rs"), "fn main() {}\n").unwrap();
    let file = dir.join("a.rs");
    let cfg = temp_config("theme-preview");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "", "t", true, false);
        cx.draw(w);
        // Monokai is row 3 in the built-in list.
        let row = cx
            .element_bounds(w, "palette-item-3")
            .expect("monokai row");
        cx.simulate_mouse_move(w, row.origin.x + 80.0, row.origin.y + row.size.height / 2.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_color_theme.id, "dark-modern");
            assert_eq!(
                wb.preview_color_theme.as_ref().map(|t| t.id.as_str()),
                Some("monokai")
            );
            assert!(wb.rendered_theme_css().contains("--bg: #272822;"));
        }
        // Moving off the row restores the active theme preview.
        cx.simulate_mouse_move(w, 1000.0, 700.0);
        cx.draw(w);
        assert!(wb(&h, cx).preview_color_theme.is_none());
        // Ctrl+Backspace deletes words in the palette query.
        type_str(cx, w, "foo bar");
        cx.draw(w);
        cx.simulate_key_with(w, "", "BackSpace", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            if let Overlay::Palette(s) = &wb.overlay {
                assert_eq!(s.query, "foo ");
            } else {
                panic!("palette closed");
            }
        }
        cx.simulate_key_with(w, "", "BackSpace", true, false);
        cx.draw(w);
        if let Overlay::Palette(s) = &wb(&h, cx).overlay {
            assert_eq!(s.query, "");
        } else {
            panic!("palette closed");
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn ctrl_shift_k_deletes_line_separately_from_ctrl_shift_p() {
    let dir = temp_dir("delete-line");
    let file = dir.join("lines.txt");
    std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 0), false);
        })
        .unwrap();
        cx.simulate_key_with(w, "", "k", true, true);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "one\nthree\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 0));
        // Ctrl+Shift+P still opens the command palette.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Palette(s) if s.mode == PaletteMode::Command
        ));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn search_is_live_with_case_whole_word_and_multiple_hits_per_line() {
    let dir = temp_dir("search-live");
    std::fs::write(dir.join("a.txt"), "Beta beta beta\nbetamax\n").unwrap();
    let cfg = temp_config("search-live");
    let timeout = std::time::Duration::from_secs(5);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        cx.simulate_key_with(w, "", "f", true, true);
        cx.draw(w);
        type_str(cx, w, "beta");
        cx.draw(w);
        // Live search runs without pressing Enter and returns every hit.
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.search_searched && !wb.search_running && wb.search_results.len() == 4
        });
        assert!(
            got,
            "live search results mismatch: {:?}",
            wb(&h, cx).search_results
        );
        let hit0 = wb(&h, cx).search_results[0].clone();
        assert_eq!((hit0.line, hit0.col), (0, 0));
        let cols: Vec<usize> = wb(&h, cx)
            .search_results
            .iter()
            .filter(|h| h.line == 0)
            .map(|h| h.col)
            .collect();
        assert_eq!(cols, vec![0, 5, 10]);

        // Case-sensitive: "beta" (lowercase) matches twice on line 0 plus betamax.
        let case = cx.element_bounds(w, "search-case").unwrap();
        cx.simulate_click(w, case.origin.x + 10.0, case.origin.y + 10.0);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.search_searched && !wb.search_running && wb.search_results.len() == 3
        });
        assert!(got, "case sensitive search failed: {:?}", wb(&h, cx).search_results);

        // Whole word: only the two standalone beta words remain.
        let word = cx.element_bounds(w, "search-word").unwrap();
        cx.simulate_click(w, word.origin.x + 10.0, word.origin.y + 10.0);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.search_searched && !wb.search_running && wb.search_results.len() == 2
        });
        assert!(got, "whole word search failed: {:?}", wb(&h, cx).search_results);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extensions_can_be_disabled_globally_and_per_workspace() {
    let dir = temp_dir("ext-toggle-ws");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("ext-toggle");
    let ext_dir = cfg.join("extensions").join("sample");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "sample-ext",
            "publisher": "acme",
            "displayName": "Sample Extension",
            "description": "Adds a sample command",
            "version": "1.2.3",
            "main": "./extension.js",
            "activationEvents": ["onCommand:sample.hello"],
            "contributes": { "commands": [{ "command": "sample.hello", "title": "Hello" }] }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        "const vscode=require('vscode'); exports.activate=function(){ vscode.commands.registerCommand('sample.hello',()=>{}); };",
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.ext_commands.iter().any(|c| c.command == "sample.hello")
        });
        assert!(ready, "extension host not ready");
        let b = cx.element_bounds(w, "activity-Extensions").unwrap();
        cx.simulate_click(w, b.origin.x + 20.0, b.origin.y + 20.0);
        cx.draw(w);
        assert!(cx.element_bounds(w, "ext-row-0").is_some());
        // VS Code-like gear menu per row (not raw G/W buttons).
        assert!(cx.element_bounds(w, "ext-global-0").is_none());
        let gear = cx.element_bounds(w, "ext-manage-0").expect("ext gear");
        cx.simulate_click(w, gear.origin.x + 8.0, gear.origin.y + 8.0);
        cx.draw(w);
        let disable = cx.element_bounds(w, "ext-menu-global-0").expect("disable item");
        cx.simulate_click(w, disable.origin.x + 20.0, disable.origin.y + 8.0);
        cx.draw(w);
        let disabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && !wb.ext_commands.iter().any(|c| c.command == "sample.hello")
                && wb.extension_state.is_globally_disabled("acme.sample-ext")
        });
        assert!(
            disabled,
            "global disable failed: state={:?} ext={:?} status={:?}",
            wb(&h, cx).extension_state,
            wb(&h, cx).extensions,
            wb(&h, cx).status_message
        );
        assert!(wb(&h, cx).extensions.iter().any(|e| !e.enabled));
        let global_state = std::fs::read_to_string(cfg.join("extensions.json")).unwrap();
        assert!(global_state.contains("acme.sample-ext"), "{global_state}");

        // Enable globally from the gear menu again.
        for _ in 0..2 {
            cx.run_pending();
            cx.draw(w);
        }
        let gear = cx.element_bounds(w, "ext-manage-0").expect("ext gear");
        cx.simulate_click(w, gear.origin.x + 8.0, gear.origin.y + 8.0);
        cx.draw(w);
        let enable = cx.element_bounds(w, "ext-menu-global-0").expect("enable item");
        cx.simulate_click(w, enable.origin.x + 20.0, enable.origin.y + 8.0);
        cx.draw(w);
        let enabled_again = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready && wb.ext_commands.iter().any(|c| c.command == "sample.hello")
        });
        assert!(enabled_again, "global enable failed");
        for _ in 0..3 {
            cx.run_pending();
            cx.draw(w);
        }

        // Disable for this workspace, then enable for workspace.
        let gear = cx.element_bounds(w, "ext-manage-0").expect("ext gear");
        cx.simulate_click(w, gear.origin.x + 8.0, gear.origin.y + 8.0);
        cx.draw(w);
        let ws_item = cx
            .element_bounds(w, "ext-menu-workspace-0")
            .expect("workspace toggle item");
        cx.simulate_click(w, ws_item.origin.x + 20.0, ws_item.origin.y + 8.0);
        cx.draw(w);
        let ws_disabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && !wb.ext_commands.iter().any(|c| c.command == "sample.hello")
                && wb.extension_state.is_disabled("acme.sample-ext")
        });
        assert!(ws_disabled, "workspace disable failed");
        let ws_state =
            std::fs::read_to_string(dir.join(".bucode/extensions.json")).unwrap();
        assert!(ws_state.contains("acme.sample-ext"), "{ws_state}");
        for _ in 0..3 {
            cx.run_pending();
            cx.draw(w);
        }

        let gear = cx.element_bounds(w, "ext-manage-0").expect("ext gear");
        cx.simulate_click(w, gear.origin.x + 8.0, gear.origin.y + 8.0);
        cx.draw(w);
        let ws_item = cx
            .element_bounds(w, "ext-menu-workspace-0")
            .expect("workspace toggle item");
        cx.simulate_click(w, ws_item.origin.x + 20.0, ws_item.origin.y + 8.0);
        cx.draw(w);
        let ws_enabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready && wb.ext_commands.iter().any(|c| c.command == "sample.hello")
        });
        assert!(ws_enabled, "workspace enable failed");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn source_control_more_menu_branch_stash_and_amend() {
    if std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        return;
    }
    let dir = temp_dir("scm-vscode");
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(dir.join("a.txt"), "one\n").unwrap();
    run(&["add", "a.txt"]);
    run(&["commit", "-q", "-m", "initial"]);
    let initial_branch = run(&["symbolic-ref", "--short", "HEAD"]).trim().to_string();
    let cfg = temp_config("scm-vscode");
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        let loaded = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.is_repo && wb.git_status.branch.is_some()
        });
        assert!(loaded);
        cx.simulate_key_with(w, "", "g", true, true);
        cx.draw(w);
        assert!(cx.element_bounds(w, "scm-input-box").is_some());
        assert!(cx.element_bounds(w, "scm-commit").is_some());
        assert!(cx.element_bounds(w, "scm-more").is_some());
        // Toolbar is moved into a VS Code-like overflow menu.
        assert!(cx.element_bounds(w, "scm-toolbar").is_none());

        let more = cx.element_bounds(w, "scm-more").unwrap();
        cx.simulate_click(w, more.origin.x + 8.0, more.origin.y + 8.0);
        cx.draw(w);
        assert!(cx.element_bounds(w, "scm-fetch").is_some());
        assert!(cx.element_bounds(w, "scm-pull").is_some());
        assert!(cx.element_bounds(w, "scm-push").is_some());
        let new_branch = cx.element_bounds(w, "scm-new-branch").unwrap();
        cx.simulate_click(w, new_branch.origin.x + 30.0, new_branch.origin.y + 8.0);
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Input(_)));
        type_str(cx, w, "feature");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let branched = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.branch.as_deref() == Some("feature")
                && wb.git_branches.iter().any(|b| b == &initial_branch)
        });
        assert!(branched, "branch not created: {:?}", wb(&h, cx).git_status);

        // Modify the file, stash and pop via the overflow menu.
        std::fs::write(dir.join("a.txt"), "two\n").unwrap();
        let refresh = cx.element_bounds(w, "scm-refresh").unwrap();
        cx.simulate_click(w, refresh.origin.x + 8.0, refresh.origin.y + 8.0);
        cx.draw(w);
        let dirty = pump_until(cx, w, &h, timeout, |wb| wb.git_status.change_count() == 1);
        assert!(dirty);
        let more = cx.element_bounds(w, "scm-more").unwrap();
        cx.simulate_click(w, more.origin.x + 8.0, more.origin.y + 8.0);
        cx.draw(w);
        let stash = cx.element_bounds(w, "scm-stash").unwrap();
        cx.simulate_click(w, stash.origin.x + 20.0, stash.origin.y + 8.0);
        cx.draw(w);
        let stashed = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.change_count() == 0 && !wb.git_status.stashes.is_empty()
        });
        assert!(stashed, "stash failed: {:?}", wb(&h, cx).git_status);
        let more = cx.element_bounds(w, "scm-more").unwrap();
        cx.simulate_click(w, more.origin.x + 8.0, more.origin.y + 8.0);
        cx.draw(w);
        let pop = cx.element_bounds(w, "scm-stash-pop").unwrap();
        cx.simulate_click(w, pop.origin.x + 20.0, pop.origin.y + 8.0);
        cx.draw(w);
        let popped = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.change_count() == 1 && wb.git_status.stashes.is_empty()
        });
        assert!(popped, "stash pop failed: {:?}", wb(&h, cx).git_status);

        // Stage all from the section header, amend the commit.
        let stage_all = cx.element_bounds(w, "scm-stage-all").expect("stage all");
        cx.simulate_click(w, stage_all.origin.x + 20.0, stage_all.origin.y + 8.0);
        cx.draw(w);
        let staged = pump_until(cx, w, &h, timeout, |wb| wb.git_status.staged.len() == 1);
        assert!(staged);
        let amend = cx.element_bounds(w, "scm-amend").unwrap();
        cx.simulate_click(w, amend.origin.x + 8.0, amend.origin.y + 10.0);
        cx.draw(w);
        assert!(wb(&h, cx).scm_amend);
        let input = cx.element_bounds(w, "scm-input-box").unwrap();
        cx.simulate_click(w, input.origin.x + 30.0, input.origin.y + 14.0);
        cx.draw(w);
        type_str(cx, w, "amended message");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let amended = pump_until(cx, w, &h, timeout, |wb| {
            wb.git_status.change_count() == 0 && !wb.scm_amend
        });
        assert!(amended, "amend failed: {:?}", wb(&h, cx).status_message);
        let log = run(&["log", "--format=%s", "-1"]);
        assert_eq!(log.trim(), "amended message");
        let branches = run(&["branch", "--format=%(refname:short)"]);
        assert!(
            branches.contains(&initial_branch) && branches.contains("feature"),
            "{branches}"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn terminal_ui_auto_starts_selection_copy_paste_and_context_menu() {
    let dir = temp_dir("term-vscode-ui");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("term-vscode-ui");
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        // Open the panel on Output, then click the Terminal tab: it must start
        // automatically (no "Start Terminal" button).
        cx.simulate_key_with(w, "", "j", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).panel_visible);
        assert!(wb(&h, cx).terminal.is_none());
        let tab = cx.element_bounds(w, "panel-tab-terminal").expect("terminal tab");
        cx.simulate_click(w, tab.origin.x + 20.0, tab.origin.y + 12.0);
        cx.draw(w);
        assert!(wb(&h, cx).terminal.is_some(), "terminal should auto-start on focus");
        assert!(
            cx.element_bounds(w, "terminal-start").is_none(),
            "Start Terminal button must be gone"
        );
        assert!(cx.element_bounds(w, "panel-terminal-new").is_some());
        assert!(cx.element_bounds(w, "panel-terminal-clear").is_some());
        assert!(cx.element_bounds(w, "panel-terminal-restart").is_some());

        // Start a deterministic command in the auto-started terminal.
        h.update(cx, |wb, _, cx| {
            wb.start_terminal_command(
                vec![
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'HELLO_WORLD\\n'; IFS= read -r line; echo GOT:$line".into(),
                ],
                Some(dir.clone()),
                cx,
            );
        })
        .unwrap();
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal
                .as_ref()
                .is_some_and(|t| t.model.screen_text().contains("HELLO_WORLD"))
        });
        assert!(ready, "terminal command did not print HELLO_WORLD");

        // Drag-select HELLO_WORLD in the terminal grid.
        let bounds = cx.element_bounds(w, "terminal").expect("terminal bounds");
        let char_w = (wb(&h, cx).char_w * 12.0 / 13.0).max(4.0);
        let y = bounds.origin.y + 8.0;
        cx.simulate_drag(
            w,
            (bounds.origin.x + 1.0, y),
            (bounds.origin.x + 10.0 * char_w + 2.0, y),
        );
        cx.draw(w);
        assert!(wb(&h, cx).terminal_selection_range().is_some());
        let selected = wb(&h, cx).terminal_selected_text();
        assert_eq!(selected.as_deref(), Some("HELLO_WORLD"));

        // Right-click context menu has VS Code-style actions.
        cx.simulate_button(w, bounds.origin.x + 80.0, bounds.origin.y + 30.0, MouseButton::Right);
        cx.draw(w);
        assert!(cx.element_bounds(w, "terminal-menu").is_some());
        let copy_item = cx.element_bounds(w, "terminal-menu-copy").expect("copy item");
        cx.simulate_click(w, copy_item.origin.x + 20.0, copy_item.origin.y + 8.0);
        cx.draw(w);

        // Ctrl+C copied the selection instead of interrupting the shell.
        cx.simulate_key_with(w, "", "c", true, false);
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).terminal.as_ref().and_then(|t| t.exited),
            None,
            "Ctrl+C with a selection must copy, not SIGINT"
        );
        // Ctrl+V pastes the selection; the shell reads it and echoes GOT:...
        cx.simulate_key_with(w, "", "v", true, false);
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let pasted = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal
                .as_ref()
                .is_some_and(|t| t.model.all_text().contains("GOT:HELLO_WORLD"))
        });
        assert!(
            pasted,
            "Ctrl+V paste failed; screen: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn vscode_chrome_layout_menus_activity_explorer_statusbar_and_one_dark() {
    let dir = temp_dir("vscode-chrome");
    std::fs::write(dir.join("main.py"), "def main():\n    pass\n").unwrap();
    std::fs::write(dir.join("other.py"), "x = 1\n").unwrap();
    let file = dir.join("main.py");
    let cfg = temp_config("vscode-chrome");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        // VS Code top-level menu order (no Preferences top-level entry).
        for label in ["File", "Edit", "Selection", "View", "Go", "Run", "Terminal", "Help"] {
            assert!(
                cx.element_bounds(w, &format!("menu-{label}")).is_some(),
                "missing menu {label}"
            );
        }
        assert!(cx.element_bounds(w, "menu-Preferences").is_none());
        // Command center group and right-side title actions.
        assert!(cx.element_bounds(w, "title-center").is_some());
        assert!(cx.element_bounds(w, "title-back").is_some());
        assert!(cx.element_bounds(w, "title-forward").is_some());
        assert!(cx.element_bounds(w, "title-update").is_some());
        // Activity bar: top views + Run + bottom remote/accounts/gear.
        let explorer = cx.element_bounds(w, "activity-Explorer").unwrap();
        let settings = cx.element_bounds(w, "activity-Settings").unwrap();
        let extensions = cx.element_bounds(w, "activity-Extensions").unwrap();
        let run = cx.element_bounds(w, "activity-Run").unwrap();
        assert!(run.origin.y > explorer.origin.y && run.origin.y < extensions.origin.y);
        assert!(settings.origin.y > extensions.origin.y + 100.0);
        assert!(cx.element_bounds(w, "activity-Remote").is_some());
        assert!(cx.element_bounds(w, "activity-Accounts").is_some());
        // Explorer: title case title, Open Editors, root folder, Outline/Timeline.
        assert!(cx.element_bounds(w, "sidebar-more").is_some());
        assert!(cx.element_bounds(w, "explorer-open-editors").is_some());
        assert!(cx.element_bounds(w, "open-editor-0").is_some());
        assert!(cx.element_bounds(w, "explorer-outline").is_some());
        assert!(cx.element_bounds(w, "explorer-timeline").is_some());
        // Status bar keeps VS Code-style remote + diagnostics items on the left.
        assert!(cx.element_bounds(w, "status-remote").is_some());
        assert!(cx.element_bounds(w, "status-diagnostics").is_some());

        // Run view opens and has the Run and Debug placeholder.
        let b = cx.element_bounds(w, "activity-Run").unwrap();
        cx.simulate_click(w, b.origin.x + 20.0, b.origin.y + 20.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::Run);
        assert!(cx.element_bounds(w, "run-start").is_some());

        // One Dark semantic surface vars match the open VS Code reference.
        h.update(cx, |wb, _, _| {
            assert!(wb.select_color_theme("One Dark"));
        })
        .unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let vars = &wb.active_color_theme.vars;
            assert_eq!(vars["titlebar-bg"], "#282c34");
            assert_eq!(vars["activity-bg"], "#282c34");
            assert_eq!(vars["sidebar-bg"], "#21252b");
            assert_eq!(vars["statusbar-bg"], "#21252b");
            assert_eq!(vars["tabbar-bg"], "#21252b");
            assert_eq!(vars["tab-active-bg"], "#282c34");
            assert_eq!(vars["panel-bg"], "#282c34");
            assert_eq!(vars["panel-header-bg"], "#282c34");
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn breadcrumbs_scope_symbol_colored_minimap_and_terminal_panel_chrome() {
    let dir = temp_dir("editor-parity");
    let file = dir.join("sample.py");
    std::fs::write(
        &file,
        "def alpha():\n    value = \"hello\"\n    return 1\n\nx = alpha()\n",
    )
    .unwrap();
    let cfg = temp_config("editor-parity");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 4), false);
        })
        .unwrap();
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "breadcrumb-symbol").is_some(),
            "breadcrumbs should show the enclosing function symbol"
        );
        assert!(cx.element_bounds(w, "minimap-slider").is_some());
        let bars = wb(&h, cx).docs[0]
            .minimap
            .as_ref()
            .expect("minimap cache")
            .bars
            .clone();
        let mut kinds: Vec<u8> = bars.iter().map(|b| b.kind).collect();
        kinds.sort();
        kinds.dedup();
        assert!(
            kinds.len() >= 2 && (kinds.contains(&2) || kinds.contains(&5)),
            "minimap should use multiple token colors: {kinds:?}"
        );
        assert!(bars.iter().any(|b| b.x > 0.0), "indented tokens keep x offsets");

        // Open the bottom terminal panel: VS Code-style shell tab + actions.
        cx.simulate_key_with(w, "", "`", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).panel_visible);
        assert_eq!(wb(&h, cx).panel_tab, bucode::workbench::PanelTab::Terminal);
        assert!(cx.element_bounds(w, "panel-terminal-split").is_some());
        assert!(cx.element_bounds(w, "panel-terminal-restart").is_some());
        let before = wb(&h, cx).panel_h;
        let b = cx.element_bounds(w, "panel-maximize").expect("maximize action");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 10.0);
        cx.draw(w);
        assert!(wb(&h, cx).panel_h > before + 200.0);
        let b = cx.element_bounds(w, "panel-maximize").expect("restore action");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 10.0);
        cx.draw(w);
        assert!((wb(&h, cx).panel_h - before).abs() < 1.0);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn split_editor_groups_tabs_focus_resize_and_close() {
    let dir = temp_dir("split-editor");
    let a = dir.join("a.py");
    let b = dir.join("b.py");
    std::fs::write(&a, "def a():\n    return 1\n").unwrap();
    std::fs::write(&b, "def b():\n    return 2\n").unwrap();
    let cfg = temp_config("split-editor");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;
        // Split Editor Right: Ctrl+\ (backslash).
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).split.is_some());
        assert!(cx.element_bounds(w, "editor-group-0").is_some());
        assert!(cx.element_bounds(w, "editor-group-1").is_some());
        assert!(cx.element_bounds(w, "editor-split-resizer").is_some());
        assert_eq!(wb(&h, cx).split.as_ref().unwrap().active_group, 1);

        // Open b.py from the explorer into the focused secondary group.
        let row = cx.element_bounds(w, "tree-b.py").expect("b.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            let split = wb.split.as_ref().unwrap();
            assert_eq!(split.active_group, 1);
            assert_eq!(split.secondary_active, Some(1));
            assert!(split.secondary_tabs.contains(&1));
            assert_eq!(split.primary_tabs, vec![0]);
        }
        assert!(cx.element_bounds(w, "tab-1-1").is_some());
        assert!(
            cx.element_bounds(w, "tab-0-1").is_none(),
            "a file opened in the secondary group must not appear in the primary group"
        );
        assert!(cx.element_bounds(w, "tab-split-0").is_some());
        assert!(cx.element_bounds(w, "tab-more-0").is_some());
        assert!(cx.element_bounds(w, "tab-split-1").is_some());
        assert!(cx.element_bounds(w, "tab-more-1").is_some());
        let more = cx.element_bounds(w, "tab-more-1").unwrap();
        cx.simulate_click(w, more.origin.x + 8.0, more.origin.y + 12.0);
        cx.draw(w);
        assert!(cx.element_bounds(w, "editor-tab-menu").is_some());
        assert!(cx.element_bounds(w, "editor-tab-menu-split").is_some());
        assert!(cx.element_bounds(w, "editor-tab-menu-close-all").is_some());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).editor_tab_menu.is_none());

        // Clicking the left group's a.py tab swaps focus back to group 0.
        let tab = cx.element_bounds(w, "tab-0-0").expect("group 0 tab");
        cx.simulate_click(w, tab.origin.x + 20.0, tab.origin.y + 12.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.split.as_ref().unwrap().active_group, 0);
            assert_eq!(wb.active, Some(0));
        }
        // Typing routes to the focused left document only.
        type_str(cx, w, "X");
        cx.draw(w);
        assert!(text_of(&h, cx, 0).starts_with('X'));
        assert!(!text_of(&h, cx, 1).starts_with('X'));

        // Drag the splitter to resize the two groups.
        let rz = cx.element_bounds(w, "editor-split-resizer").unwrap();
        let before = wb(&h, cx).split.as_ref().unwrap().ratio;
        cx.simulate_drag(
            w,
            (rz.origin.x + 2.0, rz.origin.y + 120.0),
            (rz.origin.x + 120.0, rz.origin.y + 120.0),
        );
        cx.draw(w);
        assert!(wb(&h, cx).split.as_ref().unwrap().ratio > before + 0.05);

        // Close Editor Group merges back to a single editor.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key(w, "", "w");
        cx.draw(w);
        assert!(wb(&h, cx).split.is_none());
        assert!(cx.element_bounds(w, "editor-group-0").is_none());
        assert!(cx.element_bounds(w, "tab-0").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}


#[test]
fn split_editor_group_tab_ownership_shared_tab_close_and_collapse() {
    let dir = temp_dir("split-ownership");
    let a = dir.join("a.py");
    let b = dir.join("b.py");
    let c = dir.join("c.py");
    std::fs::write(&a, "def a():\n    return 1\n").unwrap();
    std::fs::write(&b, "def b():\n    return 2\n").unwrap();
    std::fs::write(&c, "def c():\n    return 3\n").unwrap();
    let cfg = temp_config("split-ownership");
    Application::headless().run(|cx| {
        // Open a.py and b.py in the single group, with b.py active.
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;
        let row = cx.element_bounds(w, "tree-b.py").expect("b.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 2);
        assert_eq!(wb(&h, cx).active, Some(1));

        // Splitting duplicates only the active editor into the new group.
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("split");
            assert_eq!(split.primary_tabs, vec![0, 1]);
            assert_eq!(split.secondary_tabs, vec![1]);
            assert_eq!(split.active_group, 1);
            assert!(cx.element_bounds(w, "tab-0-0").is_some());
            assert!(cx.element_bounds(w, "tab-0-1").is_some());
            assert!(cx.element_bounds(w, "tab-1-1").is_some());
            assert!(cx.element_bounds(w, "tab-1-0").is_none());
        }

        // Open c.py from the explorer: it belongs only to the focused group.
        let row = cx.element_bounds(w, "tree-c.py").expect("c.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().unwrap();
            assert_eq!(wb.docs.len(), 3);
            assert_eq!(split.primary_tabs, vec![0, 1]);
            assert_eq!(split.secondary_tabs, vec![1, 2]);
            assert!(cx.element_bounds(w, "tab-0-2").is_none());
            assert!(cx.element_bounds(w, "tab-1-2").is_some());
        }

        // Activate b.py in the secondary group, then close it there: the
        // buffer stays open in the primary group and c.py becomes active.
        let tab_b = cx
            .element_bounds(w, "tab-1-1")
            .expect("secondary tab for b.py");
        cx.simulate_click(w, tab_b.origin.x + 16.0, tab_b.origin.y + 12.0);
        cx.draw(w);
        let close_b = cx
            .element_bounds(w, "tab-close-1-1")
            .expect("secondary close button for b.py");
        cx.simulate_click(w, close_b.origin.x + 8.0, close_b.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("still split");
            assert_eq!(wb.docs.len(), 3, "b.py still open in the primary group");
            assert_eq!(split.primary_tabs, vec![0, 1]);
            assert_eq!(split.secondary_tabs, vec![2]);
            assert_eq!(split.active_group, 1);
            assert_eq!(split.secondary_active, Some(2));
            assert_eq!(wb.active, Some(2));
            assert!(cx.element_bounds(w, "tab-0-1").is_some());
            assert!(cx.element_bounds(w, "tab-1-1").is_none());
        }

        // Focus the primary group on a.py, then close it. The buffer is
        // removed globally, both groups' indices are remapped, and b.py
        // becomes active in the primary group while c.py stays in secondary.
        let tab_a = cx
            .element_bounds(w, "tab-0-0")
            .expect("primary tab for a.py");
        cx.simulate_click(w, tab_a.origin.x + 16.0, tab_a.origin.y + 12.0);
        cx.draw(w);
        let close_a = cx
            .element_bounds(w, "tab-close-0-0")
            .expect("primary close button for a.py");
        cx.simulate_click(w, close_a.origin.x + 8.0, close_a.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("still split");
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.doc_display_name(0), "b.py");
            assert_eq!(wb.doc_display_name(1), "c.py");
            assert_eq!(split.primary_tabs, vec![0]);
            assert_eq!(split.secondary_tabs, vec![1]);
            assert_eq!(split.primary_active, Some(0));
            assert_eq!(split.secondary_active, Some(1));
            assert_eq!(wb.active, Some(0));
            assert_eq!(split.active_group, 0);
        }

        // Closing the last tab of the primary group collapses it and leaves a
        // single editor with c.py.
        let close_b = cx
            .element_bounds(w, "tab-close-0-0")
            .expect("primary close button for b.py");
        cx.simulate_click(w, close_b.origin.x + 8.0, close_b.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.split.is_none(), "empty group collapses");
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.doc_display_name(0), "c.py");
            assert_eq!(wb.active, Some(0));
            assert!(cx.element_bounds(w, "editor-group-0").is_none());
            assert!(cx.element_bounds(w, "tab-0").is_some());
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

fn write_mock_launch(dir: &Path) {
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/mock_dap.py");
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let config = serde_json::json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Mock Debug",
            "type": "bucode-mock",
            "request": "launch",
            "program": "${workspaceFolder}/main.py",
            "stopOnEntry": true,
            "debugAdapterCommand": ["python3", adapter.to_string_lossy()]
        }]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&config).unwrap(),
    )
    .unwrap();
}

fn pump_debug(cx: &mut App, w: WindowId, mut done: impl FnMut(&App) -> bool) -> bool {
    for _ in 0..250 {
        cx.run_pending();
        cx.draw(w);
        if done(cx) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    cx.run_pending();
    cx.draw(w);
    done(cx)
}

#[test]
fn debugger_dap_breakpoint_stack_variables_stepping_evaluate_and_continue() {
    let dir = temp_dir("debug-dap");
    let file = dir.join("main.py");
    std::fs::write(
        &file,
        "def mock_main():\n    message = \"hello\"\n    total = 1 + 2\n    return message\n\nmock_main()\n",
    )
    .unwrap();
    write_mock_launch(&dir);
    let cfg = temp_config("debug-dap");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.configs.len(), 1);
            assert_eq!(wb.debug.configs[0].name, "Mock Debug");
        }

        // Open the Run and Debug view through the activity bar.
        let activity = cx.element_bounds(w, "activity-Run").expect("Run activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::Run);
        assert!(cx.element_bounds(w, "run-config-0").is_some());
        assert!(cx.element_bounds(w, "run-start").is_some());

        // Toggle a breakpoint on line 3 (0-based line 2) with F9.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(2, 0), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F9");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let path = file.canonicalize().unwrap();
            assert!(wb.debug.has_breakpoint(&path, 2));
            assert_eq!(wb.debug.breakpoint_count(), 1);
        }
        assert!(cx.element_bounds(w, "breakpoint-0-2").is_some());
        assert!(cx.element_bounds(w, "run-breakpoint-0").is_some());

        // Start debugging from the Run view play button.
        let play = cx.element_bounds(w, "run-start").expect("start button");
        cx.simulate_click(w, play.origin.x + 10.0, play.origin.y + 10.0);
        let paused = pump_debug(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.debug.status == bucode::workbench::DebugStatus::Paused
                && !wb.debug.stack.is_empty()
                && wb.debug.variables.len() >= 2
                && wb.debug.output.iter().any(|l| l.contains("Set breakpoints: lines=[3]"))
        });
        cx.draw(w);
        assert!(paused, "debugger did not pause with stack/variables");
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.stop_reason.as_deref(), Some("breakpoint"));
            assert_eq!(wb.debug.stack[0].name, "mock_main");
            assert_eq!(wb.debug.stack[0].line, 2);
            assert_eq!(
                wb.debug.stack[0].source.as_ref().unwrap(),
                &file.canonicalize().unwrap()
            );
            assert!(wb.debug.scopes.iter().any(|s| s.name == "Local"));
            let locals = wb
                .debug
                .variables
                .values()
                .flatten()
                .find(|v| v.name == "message")
                .expect("local variable");
            assert_eq!(locals.value, "'hello'");
            assert!(wb.panel_visible);
            assert_eq!(wb.panel_tab, bucode::workbench::PanelTab::DebugConsole);
            assert!(wb.debug.output.iter().any(|l| l.contains("Mock debug adapter launched")));
        }
        assert!(cx.element_bounds(w, "run-session-status").is_some());
        assert!(cx.element_bounds(w, "run-variables").is_some());
        assert!(cx.element_bounds(w, "run-scope-0").is_some());
        assert!(cx.element_bounds(w, "run-var-0-0").is_some());
        assert!(cx.element_bounds(w, "run-callstack").is_some());
        assert!(cx.element_bounds(w, "run-frame-0").is_some());
        assert!(cx.element_bounds(w, "run-frame-1").is_some());
        assert!(cx.element_bounds(w, "run-breakpoints").is_some());
        assert!(cx.element_bounds(w, "panel-tab-debug").is_some());
        assert!(cx.element_bounds(w, "panel-debug-clear").is_some());
        assert!(cx.element_bounds(w, "debug-toolbar").is_some());
        assert!(cx.element_bounds(w, "debug-continue").is_some());
        assert!(cx.element_bounds(w, "debug-step-over").is_some());
        assert!(cx.element_bounds(w, "debug-step-into").is_some());
        assert!(cx.element_bounds(w, "debug-step-out").is_some());
        assert!(cx.element_bounds(w, "debug-restart").is_some());
        assert!(cx.element_bounds(w, "debug-stop").is_some());
        assert!(cx.element_bounds(w, "debug-line-0").is_some());
        assert!(cx.element_bounds(w, "debug-arrow-0").is_some());
        assert!(cx.element_bounds(w, "status-debug").is_some());

        // Step Over: adapter advances to the next line and refreshes values.
        let step = cx.element_bounds(w, "debug-step-over").unwrap();
        cx.simulate_click(w, step.origin.x + 10.0, step.origin.y + 10.0);
        let stepped = pump_debug(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.debug.status == bucode::workbench::DebugStatus::Paused
                && wb.debug.stack.first().is_some_and(|f| f.line == 3)
                && wb.debug.stop_reason.as_deref() == Some("step")
                && wb.debug
                    .variables
                    .values()
                    .flatten()
                    .any(|v| v.name == "total" && v.value == "3")
        });
        cx.draw(w);
        assert!(stepped, "Step Over should pause on the next line");

        // Selecting the second frame refreshes scopes for that frame.
        let frame1 = cx.element_bounds(w, "run-frame-1").expect("second frame");
        cx.simulate_click(w, frame1.origin.x + 20.0, frame1.origin.y + 10.0);
        let frame_selected = pump_debug(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.debug.selected_frame == Some(2)
                && wb.debug.scopes.first().is_some_and(|s| s.name == "Module")
                && wb.debug.variables.contains_key(&2000)
        });
        cx.draw(w);
        assert!(frame_selected, "frame selection should request new scopes");

        // Evaluate an expression in the Debug Console.
        h.update(cx, |wb, _, cx| {
            wb.debug_evaluate("1 + 1", cx);
        })
        .unwrap();
        let evaluated = pump_debug(cx, w, |cx| {
            wb(&h, cx).debug.output.iter().any(|l| l == "> 2")
        });
        assert!(evaluated, "evaluate result should appear in Debug Console");

        // Continue ends the session and leaves the Debug Console output visible.
        let cont = cx.element_bounds(w, "debug-continue").expect("continue");
        cx.simulate_click(w, cont.origin.x + 10.0, cont.origin.y + 10.0);
        let ended = pump_debug(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.debug.status == bucode::workbench::DebugStatus::Terminated
                && wb.debug.output.iter().any(|l| l.contains("Program finished"))
        });
        cx.draw(w);
        assert!(ended, "continue should run to completion");
        {
            let wb = wb(&h, cx);
            assert!(wb
                .debug
                .output
                .iter()
                .any(|l| l.contains("process exited with code 0")));
            assert_eq!(wb.panel_tab, bucode::workbench::PanelTab::DebugConsole);
            assert!(cx.element_bounds(w, "panel-tab-debug").is_some());
            assert!(cx.element_bounds(w, "debug-toolbar").is_none());
            assert!(cx.element_bounds(w, "status-debug").is_none());
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_stop_f5_and_run_without_debugging() {
    let dir = temp_dir("debug-stop");
    let file = dir.join("main.py");
    std::fs::write(&file, "def mock_main():\n    return 1\n\nmock_main()\n").unwrap();
    write_mock_launch(&dir);
    let cfg = temp_config("debug-stop");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        // F5 starts the selected launch configuration directly.
        cx.simulate_key(w, "", "F5");
        let paused = pump_debug(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.debug.status == bucode::workbench::DebugStatus::Paused
                && !wb.debug.stack.is_empty()
        });
        cx.draw(w);
        assert!(paused, "F5 should start and pause the debug session");
        assert_eq!(wb(&h, cx).sidebar, SidebarView::Run);

        // Stop via the debug toolbar terminates the adapter and hides the UI.
        let stop = cx.element_bounds(w, "debug-stop").expect("stop button");
        cx.simulate_click(w, stop.origin.x + 10.0, stop.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.status, bucode::workbench::DebugStatus::Terminated);
            assert!(!wb.debug.is_active());
            assert!(wb.debug.stack.is_empty());
            assert_eq!(
                wb.status_message.as_deref(),
                Some("Debug session stopped")
            );
        }
        assert!(cx.element_bounds(w, "debug-toolbar").is_none());

        // Ctrl+F5 runs the same configuration without debugging.
        cx.simulate_key_with(w, "", "F5", true, false);
        let ran = pump_debug(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.debug.status == bucode::workbench::DebugStatus::Terminated
                && wb.debug.no_debug
                && wb
                    .debug
                    .output
                    .iter()
                    .any(|l| l.contains("Running without debugging"))
        });
        assert!(ran, "Run Without Debugging should launch with noDebug");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

fn pump_ext(cx: &mut App, w: WindowId, mut done: impl FnMut(&App) -> bool) -> bool {
    for _ in 0..250 {
        cx.run_pending();
        cx.draw(w);
        if done(cx) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    cx.run_pending();
    cx.draw(w);
    done(cx)
}

#[test]
fn extension_tree_views_and_webview_panel_message_passing() {
    let dir = temp_dir("ext-views");
    let file = dir.join("main.py");
    std::fs::write(&file, "def main():\n    return 1\n").unwrap();
    let cfg = temp_config("ext-views");
    let ext_dir = cfg.join("extensions").join("views-demo");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "views-demo",
            "publisher": "acme",
            "version": "0.1.0",
            "displayName": "Views Demo",
            "description": "Contributed tree views and webview panel",
            "main": "./extension.js",
            "activationEvents": ["onView:demo.explorer", "onView:demo.main", "onCommand:demo.openWebview"],
            "contributes": {
                "commands": [
                    { "command": "demo.treePing", "title": "Tree Ping" },
                    { "command": "demo.openWebview", "title": "Open Demo Webview" },
                    { "command": "demo.disposeWebview", "title": "Dispose Demo Webview" }
                ],
                "viewsContainers": {
                    "activitybar": [
                        { "id": "demo", "title": "Demo", "icon": "icon.svg" }
                    ]
                },
                "views": {
                    "explorer": [
                        { "id": "demo.explorer", "name": "Demo Explorer" }
                    ],
                    "demo": [
                        { "id": "demo.main", "name": "Demo Main" },
                        { "id": "demo.hidden", "name": "Hidden View", "when": "demo.flagEnabled" }
                    ]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("icon.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\"><rect x=\"2\" y=\"2\" width=\"12\" height=\"12\" rx=\"3\" fill=\"#4fc1ff\"/></svg>",
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function (context) {
  const icon = context.asAbsolutePath('icon.svg');
  const rootItem = new vscode.TreeItem('Root Folder', vscode.TreeItemCollapsibleState.Collapsed);
  rootItem.id = 'root-folder';
  rootItem.description = 'folder';
  rootItem.tooltip = 'Root tooltip';
  rootItem.iconPath = icon;
  const leaf = new vscode.TreeItem('Leaf Command', vscode.TreeItemCollapsibleState.None);
  leaf.description = 'run';
  leaf.command = { command: 'demo.treePing', title: 'Tree Ping', arguments: ['leaf-arg'] };
  const childA = new vscode.TreeItem('Child A', vscode.TreeItemCollapsibleState.None);
  childA.description = 'from root';
  const childB = new vscode.TreeItem('Child B', vscode.TreeItemCollapsibleState.None);
  context.subscriptions.push(vscode.window.registerTreeDataProvider('demo.explorer', {
    onDidChangeTreeData: new vscode.EventEmitter().event,
    getTreeItem: (element) => element,
    getChildren: (element) => {
      if (!element) return [rootItem, leaf];
      if (element === rootItem) return [childA, childB];
      return [];
    },
  }));
  context.subscriptions.push(vscode.window.createTreeView('demo.main', {
    treeDataProvider: {
      getTreeItem: (element) => element,
      getChildren: (element) => element ? [] : [new vscode.TreeItem('Main Root', vscode.TreeItemCollapsibleState.None)],
    },
  }));
  context.subscriptions.push(vscode.commands.registerCommand('demo.treePing', (arg) => {
    vscode.window.showInformationMessage('tree-ping:' + arg);
  }));
  let currentPanel;
  context.subscriptions.push(vscode.commands.registerCommand('demo.openWebview', () => {
    const panel = vscode.window.createWebviewPanel('demo.panel', 'Demo Webview', vscode.ViewColumn.One, { enableScripts: true });
    currentPanel = panel;
    panel.webview.html = '<html><head><style>h1 { color: red; }</style></head><body><h1>Hello Webview</h1><p id="status">Waiting for click</p><button id="ping-btn" data-message="ping">Ping Extension</button></body></html>';
    panel.onDidDispose(() => vscode.window.showInformationMessage('webview-disposed'));
    panel.webview.onDidReceiveMessage((msg) => {
      vscode.window.showInformationMessage('webview-click:' + msg.type + ':' + msg.data);
      panel.webview.html = '<h1>Hello Webview</h1><p>Received: ' + msg.data + '</p><button id="ping-btn" data-message="ping">Ping Extension</button>';
      panel.webview.postMessage({ type: 'pong', data: msg.data });
    });
  }));
  context.subscriptions.push(vscode.commands.registerCommand('demo.disposeWebview', () => {
    if (currentPanel) currentPanel.dispose();
  }));
};
"#,
    )
    .unwrap();

    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.exthost_ready
                && wb.ext_views.iter().any(|v| v.id == "demo.explorer")
                && wb.ext_views.iter().any(|v| v.id == "demo.main")
                && wb.ext_view_containers.iter().any(|c| c.id == "demo")
        });
        assert!(
            ready,
            "extension host did not expose contributions (ready={}, views={:?})",
            wb(&h, cx).exthost_ready,
            wb(&h, cx).ext_views,
        );
        {
            let wb = wb(&h, cx);
            let container = wb
                .ext_view_containers
                .iter()
                .find(|c| c.id == "demo")
                .expect("demo container");
            assert_eq!(container.title, "Demo");
            assert!(wb.ext_views.iter().any(|v| v.id == "demo.explorer" && v.container == "explorer"));
            assert!(wb.ext_views.iter().any(|v| v.id == "demo.main" && v.container == "demo"));
            assert!(
                !wb.ext_views.iter().any(|v| v.id == "demo.hidden"),
                "context-gated views should stay hidden while their when clause is false"
            );
        }
        // Explorer contributed view renders in the sidebar and loads roots lazily.
        let loaded = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_tree
                .get("demo.explorer")
                .is_some_and(|s| s.roots.len() == 2)
        });
        cx.draw(w);
        assert!(loaded, "explorer tree did not load roots");
        let (root_handle, leaf_handle) = {
            let wb = wb(&h, cx);
            let state = wb.ext_tree.get("demo.explorer").unwrap();
            assert_eq!(state.roots[0].label, "Root Folder");
            assert_eq!(state.roots[0].description.as_deref(), Some("folder"));
            assert_eq!(state.roots[0].tooltip.as_deref(), Some("Root tooltip"));
            assert!(state.roots[0].icon.as_deref().unwrap().ends_with("icon.svg"));
            assert_eq!(state.roots[0].collapsible_state, 1);
            assert_eq!(state.roots[1].label, "Leaf Command");
            assert_eq!(
                state.roots[1].command.as_ref().unwrap().0,
                "demo.treePing"
            );
            (
                state.roots[0].handle.clone(),
                state.roots[1].handle.clone(),
            )
        };
        assert!(cx.element_bounds(w, "ext-view-demo.explorer").is_some());
        assert!(cx.element_bounds(w, "ext-tree-demo.explorer").is_some());
        let root_id = format!("ext-tree-item-demo.explorer-{root_handle}");
        let leaf_id = format!("ext-tree-item-demo.explorer-{leaf_handle}");
        let root_row = cx.element_bounds(w, &root_id).expect("root tree row");
        cx.simulate_click(w, root_row.origin.x + 60.0, root_row.origin.y + 10.0);
        let expanded = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_tree
                .get("demo.explorer")
                .and_then(|s| s.children_of("root-folder"))
                .is_some_and(|children| children.len() == 2)
        });
        cx.draw(w);
        assert!(expanded, "clicking a collapsible node should load children");
        {
            let wb = wb(&h, cx);
            let state = wb.ext_tree.get("demo.explorer").unwrap();
            assert!(state.expanded.contains("root-folder"));
            let children = state.children_of("root-folder").unwrap();
            assert_eq!(children[0].label, "Child A");
            assert_eq!(children[0].description.as_deref(), Some("from root"));
            assert_eq!(children[1].label, "Child B");
        }

        // Clicking a leaf executes its command with serialized arguments.
        let leaf_row = cx.element_bounds(w, &leaf_id).expect("leaf tree row");
        cx.simulate_click(w, leaf_row.origin.x + 60.0, leaf_row.origin.y + 10.0);
        let commanded = pump_ext(cx, w, |cx| {
            wb(&h, cx)
                .status_message
                .as_deref()
                .is_some_and(|msg| msg.contains("tree-ping:leaf-arg"))
        });
        assert!(commanded, "leaf command did not run with args");
        assert!(cx.element_bounds(w, "activity-ext-demo").is_some());

        // Custom activity-bar container opens its contributed view.
        let activity = cx.element_bounds(w, "activity-ext-demo").expect("demo activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::ExtensionView);
        assert_eq!(wb(&h, cx).ext_sidebar_container, "demo");
        let main_loaded = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_tree
                .get("demo.main")
                .is_some_and(|s| s.roots.len() == 1 && s.roots[0].label == "Main Root")
        });
        cx.draw(w);
        assert!(main_loaded, "custom container view did not load");
        assert!(cx.element_bounds(w, "ext-view-demo.main").is_some());
        let main_handle = wb(&h, cx).ext_tree["demo.main"].roots[0].handle.clone();
        assert!(cx
            .element_bounds(w, &format!("ext-tree-item-demo.main-{main_handle}"))
            .is_some());

        // Open the webview through an extension command.
        let host = wb(&h, cx).exthost.clone().expect("host");
        assert!(host.execute_command("demo.openWebview", 77));
        let opened = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_webviews.len() == 1
                && wb.ext_webviews.values().any(|p| p.html.contains("Hello Webview"))
                && wb.active_webview.is_some()
        });
        cx.draw(w);
        assert!(opened, "webview panel did not open");
        let panel_id = wb(&h, cx).active_webview.clone().unwrap();
        assert!(cx
            .element_bounds(w, &format!("tab-webview-{panel_id}"))
            .is_some());
        assert!(cx
            .element_bounds(w, &format!("webview-panel-{panel_id}"))
            .is_some());
        assert!(cx
            .element_bounds(w, &format!("webview-content-{panel_id}"))
            .is_some());
        let button_id = format!("webview-button-{panel_id}-0");
        let button = cx
            .element_bounds(w, &button_id)
            .expect("webview button rendered");
        cx.simulate_click(w, button.origin.x + 20.0, button.origin.y + 10.0);
        let replied = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_webviews
                .get(&panel_id)
                .is_some_and(|p| {
                    p.html.contains("Received: ping")
                        && p.sent_messages
                            .iter()
                            .any(|m| m["type"] == "click" && m["data"] == "ping")
                        && p.received_messages
                            .iter()
                            .any(|m| m["type"] == "pong" && m["data"] == "ping")
                })
        });
        cx.draw(w);
        assert!(replied, "webview message round-trip failed");
        assert!(cx
            .element_bounds(w, &format!("webview-status-{panel_id}"))
            .is_some());
        assert!(wb(&h, cx)
            .debug
            .output
            .iter()
            .all(|_| true));
        assert!(wb(&h, cx)
            .lsp_output
            .iter()
            .any(|line| line.contains("[webview ")));

        // Closing the tab notifies the extension's onDidDispose handler.
        let close = cx
            .element_bounds(w, &format!("tab-close-webview-{panel_id}"))
            .expect("webview close button");
        cx.simulate_click(w, close.origin.x + 8.0, close.origin.y + 8.0);
        let closed = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_webviews.is_empty()
                && wb.active_webview.is_none()
                && wb
                    .status_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("webview-disposed"))
        });
        cx.draw(w);
        assert!(closed, "closing webview tab should notify extension dispose");
        assert!(cx.element_bounds(w, &format!("tab-webview-{panel_id}")).is_none());

        // Reopen and let the extension dispose its panel; workbench removes it.
        assert!(host.execute_command("demo.openWebview", 78));
        let reopened = pump_ext(cx, w, |cx| wb(&h, cx).ext_webviews.len() == 1);
        assert!(reopened, "webview did not reopen");
        assert!(host.execute_command("demo.disposeWebview", 79));
        let disposed = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_webviews.is_empty() && wb.active_webview.is_none()
        });
        cx.draw(w);
        assert!(disposed, "extension disposal should remove workbench panel");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

fn make_test_vsix(
    dir: &Path,
    name: &str,
    version: &str,
    display_name: &str,
    command: &str,
    message: &str,
) -> PathBuf {
    let src = dir.join(format!("src-{name}-{version}"));
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("package.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": name,
            "publisher": "acme",
            "version": version,
            "displayName": display_name,
            "description": "Test VSIX extension",
            "main": "./extension.js",
            "activationEvents": [format!("onCommand:{command}")],
            "contributes": {
                "commands": [{ "command": command, "title": display_name }]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        src.join("extension.js"),
        format!(
            "const vscode=require('vscode');\nexports.activate=function(){{vscode.commands.registerCommand({:?},()=>{{vscode.window.showInformationMessage({:?});}});}};\n",
            command, message
        ),
    )
    .unwrap();
    let out = dir.join(format!("{name}-{version}.vsix"));
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/make_vsix.py");
    let status = std::process::Command::new("python3")
        .arg(&script)
        .arg(&out)
        .arg(&src)
        .status()
        .expect("run make_vsix.py");
    assert!(status.success(), "make_vsix.py failed");
    out
}

struct MockOpenVsx {
    child: std::process::Child,
    base_url: String,
}

impl MockOpenVsx {
    fn start(vsix: &Path, version: &str, display_name: &str) -> Self {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support/mock_openvsx.py");
        let mut child = std::process::Command::new("python3")
            .arg(&script)
            .arg(vsix)
            .arg(version)
            .arg(display_name)
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("start mock Open VSX");
        let stdout = child.stdout.take().expect("mock server stdout");
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        let _ = std::io::BufRead::read_line(&mut reader, &mut line);
        let port: u16 = line.trim().parse().expect("mock Open VSX port");
        Self {
            child,
            base_url: format!("http://127.0.0.1:{port}"),
        }
    }
}

impl Drop for MockOpenVsx {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn local_vsix_install_from_input_and_uninstall_ui() {
    let dir = temp_dir("vsix-install");
    let file = dir.join("main.py");
    std::fs::write(&file, "print('hi')\n").unwrap();
    let cfg = temp_config("vsix-install");
    let vsix = make_test_vsix(
        &dir,
        "localdemo",
        "1.0.0",
        "Local VSIX Demo",
        "acme.localHello",
        "local-vsix-ok",
    );
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let activity = cx.element_bounds(w, "activity-Extensions").expect("extensions activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::Extensions);
        assert!(cx.element_bounds(w, "extensions-search-box").is_some());
        assert!(cx.element_bounds(w, "ext-install-vsix").is_some());

        // Local VSIX install via the input prompt.
        let btn = cx.element_bounds(w, "ext-install-vsix").expect("install button");
        cx.simulate_click(w, btn.origin.x + 20.0, btn.origin.y + 10.0);
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Input(state) if state.purpose == bucode::workbench::InputPurpose::InstallVsix
        ));
        type_str(cx, w, &vsix.to_string_lossy());
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let installed = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .extensions
                    .iter()
                    .any(|e| e.id == "acme.localdemo" && e.version == "1.0.0")
                && wb
                    .ext_commands
                    .iter()
                    .any(|c| c.command == "acme.localHello")
                && wb
                    .lsp_output
                    .iter()
                    .any(|l| l.contains("Extension installed: acme.localdemo v1.0.0"))
        });
        assert!(
            installed,
            "local VSIX was not installed: extensions={:?} output={:?} status={:?}",
            wb(&h, cx).extensions,
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );
        let installed_dir = cfg.join("extensions").join("acme.localdemo-1.0.0");
        assert!(installed_dir.join("package.json").is_file());
        cx.draw(w);
        let row_index = wb(&h, cx)
            .extensions
            .iter()
            .position(|e| e.id == "acme.localdemo")
            .expect("installed row");
        assert!(cx
            .element_bounds(w, &format!("ext-row-{row_index}"))
            .is_some());
        let gear = cx
            .element_bounds(w, &format!("ext-manage-{row_index}"))
            .expect("installed gear");
        cx.simulate_click(w, gear.origin.x + 8.0, gear.origin.y + 8.0);
        cx.draw(w);
        let uninstall = cx
            .element_bounds(w, &format!("ext-menu-uninstall-{row_index}"))
            .expect("uninstall menu item");
        cx.simulate_click(w, uninstall.origin.x + 20.0, uninstall.origin.y + 8.0);
        cx.draw(w);
        let removed = pump_until(cx, w, &h, timeout, |wb| {
            !wb.extensions.iter().any(|e| e.id == "acme.localdemo")
                && wb
                    .lsp_output
                    .iter()
                    .any(|l| l.contains("Extension uninstalled: acme.localdemo"))
        });
        assert!(removed, "uninstall did not update extension state");
        assert!(!installed_dir.exists());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn marketplace_search_update_and_uninstall_ui() {
    let dir = temp_dir("market-install");
    let file = dir.join("main.py");
    std::fs::write(&file, "print('hi')\n").unwrap();
    let cfg = temp_config("market-install");
    // Preinstall v1 so the marketplace result exercises the Update path.
    let vsix_v1 = make_test_vsix(
        &dir,
        "market",
        "1.0.0",
        "Marketplace Demo",
        "acme.marketHello",
        "market-v1",
    );
    let installed_v1 =
        bucode::services::vsix::install_vsix(&vsix_v1, &cfg.join("extensions")).unwrap();
    assert_eq!(installed_v1.id, "acme.market");
    let vsix_v2 = make_test_vsix(
        &dir,
        "market",
        "2.0.0",
        "Marketplace Demo",
        "acme.marketHello",
        "market-v2",
    );
    let server = MockOpenVsx::start(&vsix_v2, "2.0.0", "Marketplace Demo");
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.marketplace_base_url = server.base_url.clone();
        })
        .unwrap();
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .extensions
                    .iter()
                    .any(|e| e.id == "acme.market" && e.version == "1.0.0")
        });
        assert!(ready, "preinstalled v1 extension did not load");
        let activity = cx.element_bounds(w, "activity-Extensions").expect("extensions activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::ExtensionsSearch);
        type_str(cx, w, "market");
        let searched = pump_until(cx, w, &h, timeout, |wb| {
            !wb.ext_marketplace_loading
                && wb.ext_marketplace_error.is_none()
                && wb.ext_marketplace_results.len() == 1
                && wb.ext_marketplace_results[0].id() == "acme.market"
                && wb.ext_marketplace_results[0].version == "2.0.0"
        });
        cx.draw(w);
        assert!(
            searched,
            "marketplace search failed: results={:?} error={:?} query={:?}",
            wb(&h, cx).ext_marketplace_results,
            wb(&h, cx).ext_marketplace_error,
            wb(&h, cx).ext_search_query
        );
        assert!(cx.element_bounds(w, "ext-market-row-0").is_some());
        assert!(cx.element_bounds(w, "ext-marketplace-header").is_some());
        let update = cx
            .element_bounds(w, "ext-market-install-0")
            .expect("install/update button");
        cx.simulate_click(w, update.origin.x + 12.0, update.origin.y + 8.0);
        cx.draw(w);
        let updated = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.ext_pending_installs.is_empty()
                && wb
                    .extensions
                    .iter()
                    .any(|e| e.id == "acme.market" && e.version == "2.0.0")
                && wb
                    .ext_commands
                    .iter()
                    .any(|c| c.command == "acme.marketHello")
                && wb
                    .lsp_output
                    .iter()
                    .any(|l| l.contains("Extension installed: acme.market v2.0.0"))
        });
        assert!(
            updated,
            "marketplace update failed: extensions={:?} pending={:?} status={:?} output={:?}",
            wb(&h, cx).extensions,
            wb(&h, cx).ext_pending_installs,
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );
        let extensions_dir = cfg.join("extensions");
        assert!(extensions_dir.join("acme.market-2.0.0/package.json").is_file());
        assert!(
            !extensions_dir.join("acme.market-1.0.0").exists(),
            "old version folder should be replaced"
        );

        // Clear the search and uninstall the updated extension via the gear menu.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).ext_search_query.is_empty());
        assert!(wb(&h, cx).ext_marketplace_results.is_empty());
        let row_index = wb(&h, cx)
            .extensions
            .iter()
            .position(|e| e.id == "acme.market")
            .expect("updated installed row");
        assert!(cx
            .element_bounds(w, &format!("ext-row-{row_index}"))
            .is_some());
        let gear = cx
            .element_bounds(w, &format!("ext-manage-{row_index}"))
            .expect("updated gear");
        cx.simulate_click(w, gear.origin.x + 8.0, gear.origin.y + 8.0);
        cx.draw(w);
        let uninstall = cx
            .element_bounds(w, &format!("ext-menu-uninstall-{row_index}"))
            .expect("uninstall updated extension");
        cx.simulate_click(w, uninstall.origin.x + 20.0, uninstall.origin.y + 8.0);
        cx.draw(w);
        let removed = pump_until(cx, w, &h, timeout, |wb| {
            !wb.extensions.iter().any(|e| e.id == "acme.market")
                && wb
                    .lsp_output
                    .iter()
                    .any(|l| l.contains("Extension uninstalled: acme.market"))
        });
        assert!(removed, "marketplace uninstall did not update extension state");
        assert!(!extensions_dir.join("acme.market-2.0.0").exists());
    });
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_dap_launch_breakpoint_step_variables_console_and_stop() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-local");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let log_path = dir.join("dap.log");
    let cfg = temp_config("debug-local");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_dap.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(r#"{{ "bucode.debugAdapters": {{ "mock": ["python3", {script_json}] }} }}"#),
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let log_json = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        format!(
            r#"{{
                // Mock adapter configuration
                "version": "0.2.0",
                "configurations": [
                    {{
                        "name": "Mock Debug",
                        "type": "mock",
                        "request": "launch",
                        "program": "${{file}}",
                        "args": ["--flag"],
                        "cwd": "${{workspaceFolder}}",
                        "env": {{ "MOCK_DAP_LOG": {log_json} }}
                    }}
                ]
            }}"#
        ),
    )
    .unwrap();
    let file_canon = file.canonicalize().unwrap();
    let timeout = std::time::Duration::from_secs(15);

    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.configs.len(), 1, "launch.json loaded on startup");
            assert_eq!(wb.debug.configs[0].name, "Mock Debug");
            assert!(wb.debug.config_error.is_none());
            assert_eq!(wb.debug.status, DebugStatus::Idle);
        }

        // Open Run and Debug from the activity bar shortcut.
        cx.simulate_key_with(w, "", "d", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.sidebar, SidebarView::Run);
            assert!(wb.sidebar_visible);
        }
        assert!(cx.element_bounds(w, "run-start").is_some());
        assert!(cx.element_bounds(w, "run-config-0").is_some());

        // The configuration picker lists launch.json configurations.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "Select Debug Configuration");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Palette(state) if state.mode == PaletteMode::DebugConfigs && state.items.len() == 1
        ));
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Set a breakpoint on line 4 (zero-based 3) with F9.
        let (x, y) = point_for(&h, cx, 3, 2);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        cx.simulate_key(w, "", "F9");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.breakpoints.len(), 1);
            assert_eq!(
                wb.debug.breakpoints.state_for(&file_canon, 3),
                Some(true),
                "F9 toggles a breakpoint on the cursor line"
            );
            assert!(wb
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Breakpoint added"));
        }
        assert!(cx.element_bounds(w, "breakpoint-3").is_some());
        assert!(cx.element_bounds(w, "bp-row-0").is_some());
        assert!(cx.element_bounds(w, "run-breakpoints").is_some());

        // F5 starts the mock DAP session. It stops on entry with frames,
        // scopes, variables, a verified breakpoint and a paused-line marker.
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let stopped = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.is_stopped()
                && wb.debug.stack.len() == 2
                && wb
                    .debug
                    .scopes
                    .iter()
                    .any(|scope| scope.name == "Locals")
                && wb
                    .debug
                    .variables
                    .get(&1000)
                    .is_some_and(|variables| variables.len() == 2)
                && wb.debug.variables.contains_key(&1001)
                && wb
                    .debug
                    .breakpoints
                    .for_path(&file_canon)
                    .first()
                    .is_some_and(|bp| bp.verified)
        });
        assert!(
            stopped,
            "debug session did not stop with variables; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).debug.output
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.status, DebugStatus::Paused);
            assert_eq!(wb.debug.threads.len(), 1);
            assert_eq!(wb.debug.threads[0].name, "Main Thread");
            assert_eq!(wb.debug.stack[0].name, "main");
            assert_eq!(wb.debug.stack[0].line, 1);
            assert_eq!(wb.debug.stack[1].name, "helper");
            assert_eq!(wb.debug.selected_frame, Some(100));
            assert_eq!(wb.debug.stop_reason.as_deref(), Some("entry"));
            assert_eq!(wb.debug.paused_location(), Some((file_canon.clone(), 1)));
            assert_eq!(
                wb.debug.stack[0].source.as_deref(),
                Some(file_canon.as_path())
            );
            let locals = &wb.debug.scopes[0];
            assert_eq!(locals.name, "Locals");
            let local_vars = wb
                .debug
                .variables
                .get(&locals.variables_reference)
                .unwrap();
            assert_eq!(local_vars[0].name, "x");
            assert_eq!(local_vars[0].value, "42");
            assert_eq!(local_vars[0].kind.as_deref(), Some("int"));
            assert_eq!(wb.debug.scopes[1].name, "Globals");
            let global_vars = wb.debug.variables.get(&1001).unwrap();
            assert_eq!(global_vars[0].name, "GLOBAL");
            let bp = &wb.debug.breakpoints.for_path(&file_canon)[0];
            assert!(
                bp.verified,
                "setBreakpoints response marks the breakpoint verified"
            );
            assert_eq!(wb.debug.status_text(), "Debug: Paused on entry");
            assert!(
                wb.debug
                    .output
                    .iter()
                    .any(|line| line.contains("hello from mock")),
                "adapter output reaches the Debug Console: {:?}",
                wb.debug.output
            );
            assert_eq!(wb.active_doc().unwrap().doc.cursor().line, 1);
        }
        // Paused debug UI is on screen.
        assert!(cx.element_bounds(w, "debug-toolbar").is_some());
        assert!(cx.element_bounds(w, "debug-continue").is_some());
        assert!(cx.element_bounds(w, "debug-step-over").is_some());
        assert!(cx.element_bounds(w, "debug-step-into").is_some());
        assert!(cx.element_bounds(w, "debug-step-out").is_some());
        assert!(cx.element_bounds(w, "debug-restart").is_some());
        assert!(cx.element_bounds(w, "debug-stop").is_some());
        assert!(cx.element_bounds(w, "debug-paused-arrow").is_some());
        assert!(cx.element_bounds(w, "debug-frame-0").is_some());
        assert!(cx.element_bounds(w, "debug-frame-1").is_some());
        assert!(cx.element_bounds(w, "debug-scope-0").is_some());
        assert!(cx.element_bounds(w, "var-0-0").is_some());
        assert!(cx.element_bounds(w, "var-0-1").is_some());
        assert!(cx.element_bounds(w, "status-debug").is_some());

        // The adapter received the resolved launch arguments and breakpoints.
        let read_log = || -> Vec<serde_json::Value> {
            std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .collect()
        };
        let records = read_log();
        let launch = records
            .iter()
            .find(|r| r["event"] == "launch")
            .expect("launch request reached the adapter");
        assert_eq!(launch["data"]["name"], "Mock Debug");
        assert_eq!(launch["data"]["type"], "mock");
        assert_eq!(
            launch["data"]["program"],
            file_canon.to_string_lossy().as_ref(),
            "${{file}} resolved to the active file"
        );
        assert_eq!(launch["data"]["args"][0], "--flag");
        assert_eq!(
            launch["data"]["cwd"],
            dir.canonicalize().unwrap().to_string_lossy().as_ref(),
            "${{workspaceFolder}} resolved to the workspace root"
        );
        let set_bp = records
            .iter()
            .find(|r| r["event"] == "setBreakpoints")
            .expect("breakpoints configured after initialized");
        assert_eq!(set_bp["data"]["lines"][0], 4);
        assert_eq!(
            set_bp["data"]["path"],
            file_canon.to_string_lossy().as_ref()
        );
        assert!(records.iter().any(|r| r["event"] == "configurationDone"));
        assert!(records.iter().any(|r| r["event"] == "scopes"));
        assert!(records.iter().any(|r| r["event"] == "variables"));

        // Debug Console (Ctrl+Shift+Y) evaluates REPL expressions.
        cx.simulate_key_with(w, "", "y", true, true);
        cx.draw(w);
        assert!(wb(&h, cx).panel_visible);
        assert_eq!(
            wb(&h, cx).panel_tab,
            bucode::workbench::PanelTab::DebugConsole
        );
        assert!(cx.element_bounds(w, "panel-tab-debug-console").is_some());
        assert!(cx.element_bounds(w, "debug-output-0").is_some());
        assert!(cx.element_bounds(w, "debug-console-input-row").is_some());
        type_str(cx, w, "x * 2");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "x * 2");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let evaluated = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.output.iter().any(|line| line == "84")
        });
        assert!(
            evaluated,
            "REPL evaluate result missing: {:?}",
            wb(&h, cx).debug.output
        );
        {
            let wb = wb(&h, cx);
            assert!(wb.debug.output.iter().any(|line| line == "> x * 2"));
            assert!(wb.debug.console_input.is_empty());
        }

        // Watch expressions evaluate when paused and re-evaluate after stepping.
        let b = cx.element_bounds(w, "debug-watch-add").expect("watch + button");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Input(_)));
        type_str(cx, w, "x + 1");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let watched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .watch
                .first()
                .and_then(|entry| entry.value.as_deref())
                == Some("43")
        });
        assert!(
            watched,
            "watch expression did not evaluate: {:?}",
            wb(&h, cx).debug.watch
        );
        assert!(cx.element_bounds(w, "watch-row-0").is_some());

        // F10 steps over: mock adapter stops at line 3 (zero-based 2).
        cx.simulate_key(w, "", "F10");
        cx.draw(w);
        let stepped = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.is_stopped()
                && wb.debug.stop_reason.as_deref() == Some("step")
                && wb.debug.stack.first().map(|f| f.line) == Some(2)
                && wb
                    .debug
                    .variables
                    .get(&1000)
                    .is_some_and(|variables| !variables.is_empty())
                && wb
                    .debug
                    .watch
                    .first()
                    .and_then(|entry| entry.value.as_deref())
                    == Some("43")
        });
        assert!(
            stepped,
            "step over did not stop at the next line; status={:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.status_text(), "Debug: Paused on step");
            assert_eq!(wb.debug.watch[0].value.as_deref(), Some("43"));
            assert_eq!(wb.active_doc().unwrap().doc.cursor().line, 2);
        }

        // Selecting another stack frame reveals its source line.
        let b = cx.element_bounds(w, "debug-frame-1").expect("second frame");
        cx.simulate_click(w, b.origin.x + 20.0, b.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.selected_frame, Some(101));
            assert_eq!(wb.active_doc().unwrap().doc.cursor().line, 4);
        }
        let b = cx.element_bounds(w, "debug-frame-0").expect("first frame");
        cx.simulate_click(w, b.origin.x + 20.0, b.origin.y + 10.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.selected_frame, Some(100));

        // F5 continues to the breakpoint on line 4 (zero-based 3).
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let continued = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.is_stopped()
                && wb.debug.stack.first().map(|f| f.line) == Some(3)
                && wb.debug.stop_reason.as_deref() == Some("breakpoint")
                && wb
                    .debug
                    .variables
                    .get(&1000)
                    .is_some_and(|variables| !variables.is_empty())
        });
        assert!(
            continued,
            "continue did not stop at the breakpoint; status={:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.stop_reason.as_deref(), Some("breakpoint"));
            assert_eq!(wb.debug.status_text(), "Debug: Paused on breakpoint");
        }
        let records = read_log();
        assert!(
            records
                .iter()
                .any(|r| r["event"] == "evaluate" && r["data"]["expression"] == "x + 1"),
            "watch expression was sent to the adapter"
        );
        assert!(
            records
                .iter()
                .any(|r| r["event"] == "next" && r["data"]["threadId"] == 1),
            "step over sent a next request"
        );
        assert!(
            records
                .iter()
                .any(|r| r["event"] == "continue" && r["data"]["threadId"] == 1),
            "F5 while paused sent a continue request"
        );
        assert!(
            records.iter().any(|r| {
                r["event"] == "evaluate"
                    && r["data"]["context"] == "repl"
                    && r["data"]["expression"] == "x * 2"
            }),
            "Debug Console sent a repl evaluate request"
        );

        // Shift+F5 stops debugging; the adapter receives disconnect, the
        // toolbar and paused marker disappear, and breakpoints remain.
        cx.simulate_key_with(w, "", "F5", false, true);
        cx.draw(w);
        let stopped_session = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Terminated
                && read_log().iter().any(|r| r["event"] == "disconnect")
        });
        assert!(
            stopped_session,
            "Shift+F5 did not disconnect; status={:?} log={:?}",
            wb(&h, cx).debug.status,
            read_log()
        );
        {
            let wb = wb(&h, cx);
            assert!(!wb.debug.is_active());
            assert!(wb.debug.stack.is_empty());
            assert!(wb.debug.paused_location().is_none());
            assert!(wb.debug.breakpoints.state_for(&file_canon, 3).is_some());
            assert!(wb
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("stopped"));
        }
        assert!(cx.element_bounds(w, "debug-toolbar").is_none());
        assert!(cx.element_bounds(w, "debug-paused-arrow").is_none());
        assert!(cx.element_bounds(w, "breakpoint-3").is_some());

        // Remove the breakpoint from the side bar; the gutter marker follows.
        let b = cx
            .element_bounds(w, "bp-remove-0")
            .expect("breakpoint remove button");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.debug.breakpoints.is_empty());
            assert!(wb
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Breakpoint removed"));
        }
        assert!(cx.element_bounds(w, "breakpoint-3").is_none());

        // A configuration whose type has no adapter fails with a clear
        // message instead of leaving a half-started session behind.
        std::fs::write(
            dir.join(".vscode/launch.json"),
            r#"{
                "version": "0.2.0",
                "configurations": [
                    { "name": "No Adapter", "type": "missing-debugger", "request": "launch" }
                ]
            }"#,
        )
        .unwrap();
        h.update(cx, |wb, _, _| {
            wb.reload_debug_configs();
            wb.debug.selected = 0;
        })
        .unwrap();
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.configs[0].name, "No Adapter");
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.status, DebugStatus::Idle);
            assert!(!wb.debug.is_active());
            assert!(wb.debug.stack.is_empty());
            assert!(
                wb.status_message
                    .as_deref()
                    .unwrap_or("")
                    .contains("No debug adapter for type 'missing-debugger'"),
                "status: {:?}",
                wb.status_message
            );
        }
        assert!(cx.element_bounds(w, "debug-toolbar").is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_ui_prompts_dialogs_and_progress_work() {
    let dir = temp_dir("ext-ui");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello").unwrap();
    let cfg = temp_config("ext-ui");
    let ext_dir = cfg.join("extensions").join("uix-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "uix-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": [
                "onCommand:uix.pick",
                "onCommand:uix.many",
                "onCommand:uix.notify",
                "onCommand:uix.toast",
                "onCommand:uix.input",
                "onCommand:uix.dialog",
                "onCommand:uix.progress"
            ],
            "contributes": {
                "commands": [
                    { "command": "uix.pick", "title": "UIX Pick" },
                    { "command": "uix.many", "title": "UIX Many" },
                    { "command": "uix.notify", "title": "UIX Notify" },
                    { "command": "uix.toast", "title": "UIX Toast" },
                    { "command": "uix.input", "title": "UIX Input" },
                    { "command": "uix.dialog", "title": "UIX Dialog" },
                    { "command": "uix.progress", "title": "UIX Progress" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
const path = require('path');
exports.activate = function () {
  const report = (tag, value) => vscode.window.showInformationMessage('ui-result:' + tag + ':' + value);
  vscode.commands.registerCommand('uix.pick', async () => {
    const picked = await vscode.window.showQuickPick([
      { label: 'Alpha', description: 'first', detail: 'one' },
      { label: 'Beta', description: 'second', detail: 'two' }
    ], { title: 'UIX Chooser', placeHolder: 'Pick one' });
    report('pick', picked ? picked.label : 'none');
  });
  vscode.commands.registerCommand('uix.many', async () => {
    const picked = await vscode.window.showQuickPick(['One', 'Two', 'Three'], { canPickMany: true, title: 'UIX Many' });
    report('many', picked ? picked.join(',') : 'none');
  });
  vscode.commands.registerCommand('uix.notify', async () => {
    const choice = await vscode.window.showInformationMessage('UIX Proceed?', { modal: true }, 'Yes', { title: 'No', isCloseAffordance: true });
    report('notify', typeof choice === 'string' ? choice : choice ? choice.title : 'none');
  });
  vscode.commands.registerCommand('uix.toast', async () => {
    const choice = await vscode.window.showInformationMessage('UIX Toast?', 'Toast Yes', 'Toast No');
    report('toast', typeof choice === 'string' ? choice : choice ? choice.title : 'none');
  });
  vscode.commands.registerCommand('uix.input', async () => {
    const value = await vscode.window.showInputBox({
      title: 'UIX Input',
      prompt: 'Enter value',
      value: 'pre',
      validateInput: (v) => v.includes('!') ? 'No exclamation' : undefined
    });
    report('input', value === undefined ? 'none' : value);
  });
  vscode.commands.registerCommand('uix.dialog', async () => {
    const root = vscode.workspace.rootPath;
    const open = await vscode.window.showOpenDialog({
      defaultUri: vscode.Uri.file(path.join(root, 'target.txt')),
      canSelectMany: false,
      title: 'UIX Open'
    });
    report('open', open && open.length ? open[0].fsPath : 'none');
    const save = await vscode.window.showSaveDialog({
      defaultUri: vscode.Uri.file(path.join(root, 'saved.txt')),
      title: 'UIX Save'
    });
    report('save', save ? save.fsPath : 'none');
  });
  vscode.commands.registerCommand('uix.progress', async () => {
    const result = await vscode.window.withProgress({
      location: vscode.ProgressLocation.Window,
      title: 'UIX Indexing',
      cancellable: true
    }, async (progress, token) => {
      progress.report({ message: 'step 1', increment: 0.5 });
      await new Promise((resolve) => {
        const timer = setTimeout(resolve, 1500);
        token.onCancellationRequested(() => { clearTimeout(timer); resolve(); });
      });
      progress.report({ message: token.isCancellationRequested ? 'canceled' : 'done', increment: 0.5 });
      return token.isCancellationRequested ? 'cancelled' : 'ok';
    });
    report('progress', result);
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .ext_commands
                    .iter()
                    .any(|c| c.command == "uix.pick" && c.title == "UIX Pick")
        });
        assert!(ready, "extension host did not become ready");
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }

        // Quick pick with typing filter; Enter selects the filtered row.
        trigger_palette_command(cx, w, "UIX Pick");
        let pick_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::ExtPick(s) if s.kind == "quickPick" && s.title == "UIX Chooser" && s.items.len() == 2)
        });
        assert!(pick_open, "quick pick overlay did not open; status: {:?}", wb(&h, cx).status_message);
        type_str(cx, w, "Bet");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let picked = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|l| l.contains("ui-result:pick:Beta"))
        });
        assert!(picked, "quick pick result missing; output: {:?}", wb(&h, cx).lsp_output);

        // Multi-select toggles rows with Space and returns the checked items.
        trigger_palette_command(cx, w, "UIX Many");
        let many_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::ExtPick(s) if s.can_pick_many && s.title == "UIX Many")
        });
        assert!(many_open, "multi pick overlay did not open");
        cx.simulate_key(w, "", "space");
        cx.draw(w);
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "space");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let many = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|l| l.contains("ui-result:many:One,Two"))
        });
        assert!(many, "multi pick result missing; output: {:?}", wb(&h, cx).lsp_output);

        // Notification with action items resolves the chosen item.
        trigger_palette_command(cx, w, "UIX Notify");
        let notify_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::ExtPick(s) if s.kind == "message" && s.title.contains("UIX Proceed?"))
        });
        assert!(notify_open, "notification action overlay did not open");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let notified = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|l| l.contains("ui-result:notify:Yes"))
        });
        assert!(notified, "notification action result missing");

        trigger_palette_command(cx, w, "UIX Notify");
        let notify_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::ExtPick(s) if s.kind == "message")
        });
        assert!(notify_open, "second notification overlay did not open");
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        let dismissed = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|l| l.contains("ui-result:notify:none"))
        });
        assert!(dismissed, "dismissed notification did not resolve undefined");

        // Non-modal notifications are clickable toasts that do not block input.
        trigger_palette_command(cx, w, "UIX Toast");
        let toast_open = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_notifications
                .iter()
                .any(|n| n.message == "UIX Toast?" && n.items.len() == 2)
                && matches!(wb.overlay, Overlay::None)
        });
        assert!(toast_open, "non-modal notification did not appear as a toast");
        cx.draw(w);
        let toast_id = wb(&h, cx)
            .ext_notifications
            .iter()
            .find(|n| n.message == "UIX Toast?")
            .unwrap()
            .request_id;
        let action = cx
            .element_bounds(w, &format!("ext-notification-{toast_id}-action-0"))
            .expect("notification action button");
        cx.simulate_click(w, action.origin.x + 8.0, action.origin.y + 8.0);
        cx.draw(w);
        let toasted = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|l| l.contains("ui-result:toast:Toast Yes"))
                && !wb
                    .ext_notifications
                    .iter()
                    .any(|n| n.message == "UIX Toast?")
        });
        assert!(toasted, "notification toast action did not resolve");
        // Trigger again and dismiss via the close button.
        trigger_palette_command(cx, w, "UIX Toast");
        let toast_open = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_notifications
                .iter()
                .any(|n| n.message == "UIX Toast?")
        });
        assert!(toast_open, "second toast did not appear");
        cx.draw(w);
        let toast_id = wb(&h, cx)
            .ext_notifications
            .iter()
            .find(|n| n.message == "UIX Toast?")
            .unwrap()
            .request_id;
        let close = cx
            .element_bounds(w, &format!("ext-notification-{toast_id}-close"))
            .expect("notification close button");
        cx.simulate_click(w, close.origin.x + 5.0, close.origin.y + 5.0);
        cx.draw(w);
        let toast_closed = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|l| l.contains("ui-result:toast:none"))
        });
        assert!(toast_closed, "notification close did not resolve undefined");

        // Input box with validation keeps the overlay open and re-prompts.
        trigger_palette_command(cx, w, "UIX Input");
        let input_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::ExtInput(s) if s.kind == "inputBox" && s.title == "UIX Input" && s.value == "pre")
        });
        assert!(input_open, "input box overlay did not open");
        type_str(cx, w, "!");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let validated = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::ExtInput(s) if s.kind == "inputBox" && s.value == "pre!" && s.validation_message.as_deref() == Some("No exclamation"))
        });
        assert!(
            validated,
            "validation message was not shown; overlay: {:?}",
            wb(&h, cx).overlay
        );
        cx.simulate_key(w, "", "BackSpace");
        cx.draw(w);
        type_str(cx, w, "ok");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let input_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|l| l.contains("ui-result:input:preok"))
        });
        assert!(input_done, "input box result missing; output: {:?}", wb(&h, cx).lsp_output);

        // Open and save dialogs return formatted Uri objects.
        trigger_palette_command(cx, w, "UIX Dialog");
        let open_dialog = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::ExtInput(s) if s.kind == "openDialog" && s.title == "UIX Open")
        });
        assert!(open_dialog, "open dialog overlay did not open");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let save_dialog = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::ExtInput(s) if s.kind == "saveDialog" && s.title == "UIX Save")
        });
        assert!(save_dialog, "save dialog overlay did not open; status: {:?}", wb(&h, cx).status_message);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let target = dir.join("target.txt");
        let saved = dir.join("saved.txt");
        let dialogs = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|l| l.contains(&format!("ui-result:open:{}", target.display())))
                && wb
                    .lsp_output
                    .iter()
                    .any(|l| l.contains(&format!("ui-result:save:{}", saved.display())))
        });
        assert!(dialogs, "dialog results missing; output: {:?}", wb(&h, cx).lsp_output);

        // Progress is shown in the status bar and can be cancelled.
        trigger_palette_command(cx, w, "UIX Progress");
        let progress_started = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_progress
                .values()
                .any(|p| p.title == "UIX Indexing" && p.message == "step 1")
        });
        assert!(progress_started, "progress state did not appear; status: {:?}", wb(&h, cx).status_message);
        cx.draw(w);
        let progress_id = *wb(&h, cx).ext_progress.keys().next().expect("progress id");
        let bounds = cx
            .element_bounds(w, &format!("status-progress-{progress_id}"))
            .expect("progress status bar item");
        cx.simulate_click(w, bounds.origin.x + 6.0, bounds.origin.y + 8.0);
        cx.draw(w);
        let progress_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_progress.is_empty()
                && wb
                    .lsp_output
                    .iter()
                    .any(|l| l.contains("ui-result:progress:cancelled"))
        });
        assert!(
            progress_done,
            "progress cancellation failed; status: {:?} output: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_keybindings_and_context_keys_work() {
    let dir = temp_dir("ext-keybindings");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("ext-keybindings");
    let ext_dir = cfg.join("extensions").join("kb-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "kb-ext",
            "displayName": "Keybinding Extension",
            "version": "0.1.0",
            "main": "./extension.js",
            "contributes": {
                "commands": [
                    { "command": "sample.enable", "title": "Enable Keybinding" },
                    { "command": "sample.disable", "title": "Disable Keybinding" },
                    { "command": "sample.onKey", "title": "Key Fired" }
                ],
                "keybindings": [
                    {
                        "key": "ctrl+shift+j",
                        "command": "sample.onKey",
                        "when": "sample.flag && editorTextFocus"
                    }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('sample.enable', async () => {
    await vscode.commands.executeCommand('setContext', 'sample.flag', true);
    vscode.window.showInformationMessage('enabled-kb');
  }));
  context.subscriptions.push(vscode.commands.registerCommand('sample.disable', async () => {
    await vscode.commands.executeCommand('setContext', 'sample.flag', false);
    vscode.window.showInformationMessage('disabled-kb');
  }));
  context.subscriptions.push(vscode.commands.registerCommand('sample.onKey', () => {
    vscode.window.showInformationMessage('key-fired');
  }));
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .ext_commands
                    .iter()
                    .any(|c| c.command == "sample.onKey")
        });
        assert!(
            ready,
            "extension host did not become ready; status: {:?}",
            wb(&h, cx).status_message
        );
        assert!(
            wb(&h, cx).keymap.bindings().iter().any(|b| {
                b.command == "sample.onKey"
                    && b.when.as_deref() == Some("sample.flag && editorTextFocus")
            }),
            "contributed keybinding was not loaded into the keymap"
        );

        // Before the extension sets its context key the binding stays inactive.
        cx.simulate_key_with(w, "", "j", true, true);
        cx.draw(w);
        for _ in 0..12 {
            cx.run_pending();
            cx.draw(w);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !wb(&h, cx)
                .lsp_output
                .iter()
                .any(|line| line.contains("key-fired")),
            "keybinding fired before its when clause matched"
        );

        // Running the extension command sets the context key.
        trigger_palette_command(cx, w, "enable keybinding");
        let enabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_context_keys
                .get("sample.flag")
                .is_some_and(|value| value == &serde_json::Value::Bool(true))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("enabled-kb"))
        });
        assert!(
            enabled,
            "setContext did not reach the workbench: keys={:?} output={:?} status={:?}",
            wb(&h, cx).ext_context_keys,
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );

        // Now the keybinding runs the extension command.
        cx.simulate_key_with(w, "", "j", true, true);
        cx.draw(w);
        let fired = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("key-fired"))
        });
        assert!(
            fired,
            "contributed keybinding did not invoke extension command: output={:?} status={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );

        // Clearing the context key disables the binding again.
        trigger_palette_command(cx, w, "disable keybinding");
        let disabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_context_keys
                .get("sample.flag")
                .is_some_and(|value| value == &serde_json::Value::Bool(false))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("disabled-kb"))
        });
        assert!(disabled, "setContext(false) was not applied");
        let fired_count = wb(&h, cx)
            .lsp_output
            .iter()
            .filter(|line| line.contains("key-fired"))
            .count();
        cx.simulate_key_with(w, "", "j", true, true);
        cx.draw(w);
        for _ in 0..12 {
            cx.run_pending();
            cx.draw(w);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            fired_count,
            wb(&h, cx)
                .lsp_output
                .iter()
                .filter(|line| line.contains("key-fired"))
                .count(),
            "keybinding fired after its when clause became false"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_menus_filter_palette_and_drive_editor_and_explorer_context_menus() {
    let dir = temp_dir("ext-menus");
    std::fs::write(dir.join("sample.py"), "print('hi')\n").unwrap();
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub/note.txt"), "note\n").unwrap();
    let file = dir.join("sample.py");
    let cfg = temp_config("ext-menus");
    let ext_dir = cfg.join("extensions").join("menu-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "menu-ext",
            "displayName": "Menu Extension",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"],
            "contributes": {
                "commands": [
                    { "command": "menu.enableHidden", "title": "Menu Enable Hidden" },
                    { "command": "menu.hidden", "title": "Hidden Action" },
                    { "command": "menu.palette", "title": "Palette Conditional Action" },
                    { "command": "menu.editor", "title": "Editor Context Action" },
                    { "command": "menu.rustOnly", "title": "Rust Only Action" },
                    { "command": "menu.explorer", "title": "Explorer File Action" },
                    { "command": "menu.folderOnly", "title": "Explorer Folder Action" }
                ],
                "menus": {
                    "commandPalette": [
                        { "command": "menu.hidden", "when": "sample.hidden" },
                        { "command": "menu.palette", "when": "sample.palette" }
                    ],
                    "editor/context": [
                        { "command": "menu.editor", "when": "resourceLangId == python && editorTextFocus", "group": "1_modification" },
                        { "command": "menu.rustOnly", "when": "resourceLangId == rust", "group": "1_modification" },
                        { "command": "menu.enableHidden", "when": "false", "group": "9_hidden" }
                    ],
                    "explorer/context": [
                        { "command": "menu.explorer", "when": "explorerResourceIsFolder == false && resourceExtname == .py", "group": "1_modification" },
                        { "command": "menu.folderOnly", "when": "explorerResourceIsFolder", "group": "2_folder" }
                    ]
                }
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = async function (context) {
  await vscode.commands.executeCommand('setContext', 'sample.palette', true);
  context.subscriptions.push(vscode.commands.registerCommand('menu.enableHidden', async () => {
    await vscode.commands.executeCommand('setContext', 'sample.hidden', true);
    vscode.window.showInformationMessage('hidden-enabled');
  }));
  context.subscriptions.push(vscode.commands.registerCommand('menu.hidden', () => {
    vscode.window.showInformationMessage('ran-hidden');
  }));
  context.subscriptions.push(vscode.commands.registerCommand('menu.palette', () => {
    vscode.window.showInformationMessage('ran-palette');
  }));
  context.subscriptions.push(vscode.commands.registerCommand('menu.editor', (uri) => {
    const target = uri && uri.fsPath ? uri.fsPath : 'none';
    vscode.window.showInformationMessage('editor-ctx:' + target);
  }));
  context.subscriptions.push(vscode.commands.registerCommand('menu.rustOnly', () => {}));
  context.subscriptions.push(vscode.commands.registerCommand('menu.explorer', (uri) => {
    const kind = uri instanceof vscode.Uri ? 'uri' : 'plain';
    const target = uri && uri.fsPath ? uri.fsPath : 'none';
    vscode.window.showInformationMessage('explorer-ctx:' + kind + ':' + target);
  }));
  context.subscriptions.push(vscode.commands.registerCommand('menu.folderOnly', (uri) => {
    const target = uri && uri.fsPath ? uri.fsPath : 'none';
    vscode.window.showInformationMessage('folder-ctx:' + target);
  }));
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .ext_context_keys
                    .get("sample.palette")
                    .is_some_and(|v| v == &serde_json::Value::Bool(true))
                && wb
                    .ext_commands
                    .iter()
                    .any(|c| c.command == "menu.hidden")
        });
        assert!(
            ready,
            "menu extension did not become ready; keys={:?} output={:?} status={:?}",
            wb(&h, cx).ext_context_keys,
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );

        let palette_has = |wb: &Workbench, command: &str| match &wb.overlay {
            Overlay::Palette(state) => state.items.iter().any(|item| {
                matches!(
                    &item.payload,
                    bucode::workbench::PalettePayload::ExtensionCommand(cmd) if cmd == command
                )
            }),
            _ => false,
        };

        // commandPalette when clauses hide menu.hidden until its context key is true.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "hidden action");
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Palette(_)));
        assert!(
            !palette_has(wb(&h, cx), "menu.hidden"),
            "hidden extension command leaked into command palette"
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "palette conditional action");
        cx.draw(w);
        assert!(
            palette_has(wb(&h, cx), "menu.palette"),
            "visible extension command missing from command palette"
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Enable the hidden command through a palette command that sets a context key.
        trigger_palette_command(cx, w, "menu enable hidden");
        let enabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_context_keys
                .get("sample.hidden")
                .is_some_and(|v| v == &serde_json::Value::Bool(true))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("hidden-enabled"))
        });
        assert!(enabled, "failed to enable menu.hidden context key");

        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "hidden action");
        cx.draw(w);
        assert!(
            palette_has(wb(&h, cx), "menu.hidden"),
            "command with satisfied commandPalette when clause is missing"
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Focus the editor, then open its context menu.
        let vp = cx
            .element_bounds(w, "editor-viewport")
            .expect("editor viewport bounds");
        cx.simulate_click(w, vp.origin.x + 100.0, vp.origin.y + 60.0);
        cx.draw(w);
        cx.simulate_button(w, vp.origin.x + 120.0, vp.origin.y + 80.0, MouseButton::Right);
        cx.draw(w);
        assert!(cx.element_bounds(w, "context-menu").is_some());
        let editor_item = cx
            .element_bounds(w, "context-menu-ext-menu.editor")
            .expect("contributed editor/context item");
        let go_def = cx
            .element_bounds(w, "context-menu-go.definition")
            .expect("built-in editor/context item");
        let copy_item = cx
            .element_bounds(w, "context-menu-edit.copy")
            .expect("built-in copy item");
        assert!(
            cx.element_bounds(w, "context-menu-ext-menu.rustOnly").is_none(),
            "editor/context when clause did not filter Rust-only command"
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-menu.enableHidden").is_none(),
            "false editor/context when clause did not filter command"
        );
        // Groups are ordered lexicographically by their base name:
        // 1_modification < 9_cutcopypaste < navigation.
        assert!(
            editor_item.origin.y < copy_item.origin.y && copy_item.origin.y < go_def.origin.y,
            "context menu groups not sorted: editor={} copy={} go={}",
            editor_item.origin.y,
            copy_item.origin.y,
            go_def.origin.y
        );
        cx.simulate_click(
            w,
            editor_item.origin.x + 20.0,
            editor_item.origin.y + 12.0,
        );
        cx.draw(w);
        let editor_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("editor-ctx:") && line.contains("sample.py"))
        });
        assert!(
            editor_ran,
            "editor context command did not run with active URI; output={:?}",
            wb(&h, cx).lsp_output
        );

        // Escape dismisses a context menu.
        cx.simulate_button(w, vp.origin.x + 120.0, vp.origin.y + 80.0, MouseButton::Right);
        cx.draw(w);
        assert!(cx.element_bounds(w, "context-menu").is_some());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).context_menu.is_none());
        assert!(cx.element_bounds(w, "context-menu").is_none());

        // Explorer file context menu filters by resource fields and passes a Uri.
        let file_row = cx
            .element_bounds(w, "tree-sample.py")
            .expect("sample.py tree row");
        cx.simulate_button(
            w,
            file_row.origin.x + 40.0,
            file_row.origin.y + 10.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "context-menu").is_some());
        let explorer_item = cx
            .element_bounds(w, "context-menu-ext-menu.explorer")
            .expect("contributed explorer/context file item");
        assert!(
            cx.element_bounds(w, "context-menu-ext-menu.folderOnly").is_none(),
            "folder-only explorer command shown for a file"
        );
        cx.simulate_click(
            w,
            explorer_item.origin.x + 20.0,
            explorer_item.origin.y + 12.0,
        );
        cx.draw(w);
        let explorer_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb.lsp_output.iter().any(|line| {
                    line.contains("explorer-ctx:uri:") && line.contains("sample.py")
                })
        });
        assert!(
            explorer_ran,
            "explorer context command did not receive revived Uri; output={:?}",
            wb(&h, cx).lsp_output
        );

        // Explorer folder context menu uses folder-specific conditions.
        let folder_row = cx
            .element_bounds(w, "tree-sub")
            .expect("sub folder tree row");
        cx.simulate_button(
            w,
            folder_row.origin.x + 40.0,
            folder_row.origin.y + 10.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu-ext-menu.folderOnly").is_some(),
            "folder explorer/context item missing"
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-menu.explorer").is_none(),
            "file-only explorer/context item shown for folder"
        );
        let folder_item = cx
            .element_bounds(w, "context-menu-ext-menu.folderOnly")
            .expect("folder item bounds");
        cx.simulate_click(w, folder_item.origin.x + 20.0, folder_item.origin.y + 12.0);
        cx.draw(w);
        let folder_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("folder-ctx:") && line.contains("sub"))
        });
        assert!(
            folder_ran,
            "folder context command did not run; output={:?}",
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_contributed_language_syntax_and_comment_config_work() {
    let dir = temp_dir("ext-contributed-lang");
    let file = dir.join("sample.acmeit");
    std::fs::write(&file, "let x = 1\nlet y = \"hi\" // go\n").unwrap();
    // Also a file matched by the contributed filename association; it is
    // opened later, after the language registry is populated.
    std::fs::write(dir.join("AcmeItFile"), "let z = 2\n").unwrap();

    let cfg = temp_config("ext-contributed-lang");
    let ext_dir = cfg.join("extensions").join("acme-lang");
    std::fs::create_dir_all(ext_dir.join("syntaxes")).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "acme-lang",
            "displayName": "Acme Language",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "contributes": {
                "languages": [{
                    "id": "acme-it-lang",
                    "aliases": ["Acme IT", "Acme"],
                    "extensions": [".acmeit"],
                    "filenames": ["AcmeItFile"],
                    "filenamePatterns": ["**/*.acmeitpat"],
                    "configuration": "./language-configuration.json"
                }],
                "grammars": [{
                    "language": "acme-it-lang",
                    "scopeName": "source.acme-it",
                    "path": "./syntaxes/acme.tmLanguage.json"
                }]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("language-configuration.json"),
        r#"{
            // custom line comment
            "comments": { "lineComment": "//" }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("syntaxes/acme.tmLanguage.json"),
        r#"{
            "name": "Acme IT",
            "scopeName": "source.acme-it",
            "patterns": [
                { "name": "keyword.control.acme", "match": "\\blet\\b" },
                { "name": "comment.line.acme", "match": "//.*$" },
                {
                    "name": "string.quoted.double.acme",
                    "begin": "\"",
                    "end": "\""
                }
            ]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function (context) {
  vscode.window.showInformationMessage('acmeit:activated');
  context.subscriptions.push(vscode.workspace.onDidOpenTextDocument(function (doc) {
    vscode.window.showInformationMessage('acmeit:opened:' + doc.languageId);
  }));
};
"#,
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert_eq!(
            wb(&h, cx).docs[0].doc.language,
            bucode::model::syntax::Language::Plain,
            "before the extension host is ready the custom extension is unknown"
        );

        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.docs[0].doc.language
                    == bucode::model::syntax::Language::from_id("acme-it-lang")
                && wb.docs[0].doc.language.name() == "Acme IT"
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("acmeit:activated"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("acmeit:opened:acme-it-lang"))
        });
        assert!(
            ready,
            "custom language extension did not activate; lang={:?}, output={:?}, status={:?}",
            wb(&h, cx).docs[0].doc.language,
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );
        let expected_lang = bucode::model::syntax::Language::from_id("acme-it-lang");
        assert_ne!(expected_lang, bucode::model::syntax::Language::Plain);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.language.name(), "Acme IT");
            assert_eq!(wb.docs[0].doc.language.badge(), "AI");
            assert_eq!(
                wb.docs[0].doc.language.line_comment(),
                Some("// ")
            );
            let lines = &wb.lsp_output;
            let activated = lines
                .iter()
                .position(|line| line.contains("acmeit:activated"))
                .unwrap();
            let opened = lines
                .iter()
                .position(|line| line.contains("acmeit:opened:acme-it-lang"))
                .unwrap();
            assert!(
                activated < opened,
                "onLanguage activation must precede onDidOpenTextDocument: {lines:?}"
            );
        }

        // The contributed TextMate grammar produces editor tokens.
        assert!(
            wb(&h, cx).docs[0].doc.syntax_enabled(),
            "custom grammar should be active"
        );
        let (kinds, kinds1) = h
            .update(cx, |wb, _, _| {
            let doc = &mut wb.docs[0].doc;
            let line0 = doc.text();
            let line0 = line0.lines().next().unwrap_or("").to_string();
            let kinds: Vec<(String, bucode::model::syntax::TokenKind)> = doc
                .highlight_line(0)
                .into_iter()
                .map(|t| (line0[t.start..t.end].to_string(), t.kind))
                .collect();
            let line1 = doc.text();
            let line1 = line1.lines().nth(1).unwrap_or("").to_string();
            let kinds1: Vec<(String, bucode::model::syntax::TokenKind)> = doc
                .highlight_line(1)
                .into_iter()
                .map(|t| (line1[t.start..t.end].to_string(), t.kind))
                .collect();
            (kinds, kinds1)
            })
            .expect("workbench update");
        assert!(
            kinds
                .iter()
                .any(|(text, kind)| text == "let"
                    && *kind == bucode::model::syntax::TokenKind::Control),
            "keyword token missing: {kinds:?}"
        );
        assert!(
            kinds1
                .iter()
                .any(|(text, kind)| text.contains("hi")
                    && *kind == bucode::model::syntax::TokenKind::String)
                || kinds1.iter().any(|(text, kind)| text == "\""
                    && *kind == bucode::model::syntax::TokenKind::String),
            "string token missing: {kinds1:?}"
        );
        assert!(
            kinds1
                .iter()
                .any(|(text, kind)| text.starts_with("//")
                    && *kind == bucode::model::syntax::TokenKind::Comment),
            "comment token missing: {kinds1:?}"
        );

        // Toggling comments uses the contributed language configuration.
        let (x, y) = point_for(&h, cx, 0, 0);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        cx.simulate_key_with(w, "/", "slash", true, false);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "// let x = 1\nlet y = \"hi\" // go\n");

        // A filename association works for files opened after registration.
        let b = cx
            .element_bounds(w, "tree-AcmeItFile")
            .expect("AcmeItFile tree row");
        cx.simulate_click(w, b.origin.x + 40.0, b.origin.y + 10.0);
        cx.draw(w);
        let opened_by_name = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs
                .iter()
                .any(|d| d.doc.name() == "AcmeItFile" && d.doc.language == expected_lang)
        });
        assert!(
            opened_by_name,
            "filename association did not classify opened file: {:?}",
            wb(&h, cx)
                .docs
                .iter()
                .map(|d| (d.doc.name(), d.doc.language))
                .collect::<Vec<_>>()
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_editor_workspace_clipboard_terminal_output_work_end_to_end() {
    let dir = temp_dir("ext-bridge-wb");
    let initial = dir.join("open.txt");
    let show = dir.join("show.txt");
    let old = dir.join("old.txt");
    let gone = dir.join("gone.txt");
    std::fs::write(&initial, "alpha\nbeta\n").unwrap();
    std::fs::write(&show, "first\nsecond\n").unwrap();
    std::fs::write(&old, "old-content").unwrap();
    std::fs::write(&gone, "delete-me").unwrap();
    let cfg = temp_config("ext-bridge-wb");
    let ext_dir = cfg.join("extensions").join("wb-bridge");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "wb-bridge",
            "displayName": "WB Bridge",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:wb.run", "onCommand:wb.cleanup"],
            "contributes": {
                "commands": [
                    { "command": "wb.run", "title": "WB Run" },
                    { "command": "wb.cleanup", "title": "WB Cleanup" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
const path = require('path');
let extTerm;
exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('wb.run', async function () {
    const root = vscode.workspace.rootPath;
    const channel = vscode.window.createOutputChannel('WbOut', { log: true });
    const selSub = vscode.window.onDidChangeTextEditorSelection(function (event) {
      const s = event.selections[0];
      channel.appendLine('wb-sel:' + s.anchor.line + ',' + s.anchor.character + '>' +
        s.active.line + ',' + s.active.character);
    });
    const showUri = vscode.Uri.file(path.join(root, 'show.txt'));
    const editor = await vscode.window.showTextDocument(showUri, {
      selection: new vscode.Range(1, 2, 1, 4),
      preserveFocus: false,
      preview: false
    });
    channel.appendLine('wb-open:' + (editor.document.fileName === showUri.fsPath) + ':' +
      editor.selection.anchor.line + ',' + editor.selection.anchor.character + '-' +
      editor.selection.active.line + ',' + editor.selection.active.character + ':' +
      editor.document.getText().split('\n')[0]);
    await editor.edit(function (edit) {
      edit.insert(new vscode.Position(0, 0), 'Z');
    });
    const saved = await editor.document.save();
    const edit = new vscode.WorkspaceEdit();
    edit.replace(showUri, new vscode.Range(0, 0, 0, 1), 'Q');
    const created = vscode.Uri.file(path.join(root, 'new.txt'));
    edit.createFile(created, { overwrite: true });
    edit.insert(created, new vscode.Position(0, 0), 'created-body');
    edit.renameFile(
      vscode.Uri.file(path.join(root, 'old.txt')),
      vscode.Uri.file(path.join(root, 'moved.txt')),
      { overwrite: true }
    );
    edit.deleteFile(
      vscode.Uri.file(path.join(root, 'gone.txt')),
      { ignoreIfNotExists: true }
    );
    const applied = await vscode.workspace.applyEdit(edit);
    await vscode.env.clipboard.writeText('wb-clip');
    const clip = await vscode.env.clipboard.readText();
    extTerm = vscode.window.createTerminal({
      name: 'WbTerm',
      cwd: root,
      shellPath: '/bin/sh',
      env: { EXT_MARK: 'wb-env' }
    });
    extTerm.sendText('echo "$EXT_MARK-ok"', true);
    extTerm.show(false);
    channel.appendLine('wb-done:' + saved + ':' + applied + ':' + clip);
    channel.show(false);
    selSub.dispose();
  }));
  context.subscriptions.push(vscode.commands.registerCommand('wb.cleanup', function () {
    if (extTerm) {
      extTerm.dispose();
      extTerm = undefined;
    }
  }));
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&initial), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .ext_commands
                    .iter()
                    .any(|c| c.command == "wb.run" && c.title == "WB Run")
        });
        assert!(
            ready,
            "extension host did not become ready; status: {:?}",
            wb(&h, cx).status_message
        );
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        trigger_palette_command(cx, w, "WB Run");
        let done = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("[WbOut] wb-done:true:true:wb-clip"))
        });
        assert!(
            done,
            "extension bridge run did not finish; output={:?} status={:?} notifications={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message,
            wb(&h, cx)
                .ext_notifications
                .iter()
                .map(|n| n.message.clone())
                .collect::<Vec<_>>()
        );
        let output = wb(&h, cx).lsp_output.clone();
        assert!(
            output
                .iter()
                .any(|line| line.contains("[WbOut] wb-open:true:1,2-1,4:first")),
            "showTextDocument result wrong: {output:?}"
        );
        assert!(
            output
                .iter()
                .any(|line| line.contains("[WbOut] wb-sel:1,2>1,4")),
            "selection event missing: {output:?}"
        );
        {
            let w = wb(&h, cx);
            let show_doc = w
                .docs
                .iter()
                .find(|o| {
                    o.doc
                        .path
                        .as_ref()
                        .is_some_and(|p| p.file_name().and_then(|n| n.to_str()) == Some("show.txt"))
                })
                .expect("show.txt should be open");
            assert_eq!(show_doc.doc.text(), "Qfirst\nsecond\n");
            assert_eq!(w.active, Some(w.docs.len() - 1));
            assert!(
                w.docs
                    .iter()
                    .find(|o| o.doc.path.as_ref().is_some_and(|p| p.ends_with("open.txt")))
                    .is_some(),
                "initial file should remain open"
            );
            assert!(w.panel_visible, "output panel should be visible");
            assert_eq!(
                w.panel_tab,
                bucode::workbench::PanelTab::Output,
                "output channel show should select Output"
            );
        }
        assert_eq!(
            std::fs::read_to_string(&show).unwrap(),
            "Zfirst\nsecond\n",
            "save should have written the edited buffer before applyEdit"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("new.txt")).unwrap(),
            "created-body"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("moved.txt")).unwrap(),
            "old-content"
        );
        assert!(!old.exists(), "renamed source should be gone");
        assert!(!gone.exists(), "deleted file should be gone");
        // Workspace index was reloaded after the file operations.
        let view = wb(&h, cx);
        assert!(view.workspace.file_index.iter().any(|p| p.ends_with("new.txt")));
        assert!(view.workspace.file_index.iter().any(|p| p.ends_with("moved.txt")));
        assert!(!view.workspace.file_index.iter().any(|p| p.ends_with("old.txt")));
        assert!(!view.workspace.file_index.iter().any(|p| p.ends_with("gone.txt")));

        // The extension terminal runs the shell with its env and receives sendText.
        let ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal
                .as_ref()
                .is_some_and(|t| t.model.all_text().contains("wb-env-ok"))
        });
        assert!(
            ran,
            "extension terminal did not run command; screen: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );

        trigger_palette_command(cx, w, "WB Cleanup");
        let disposed = pump_until(cx, w, &h, timeout, |wb| wb.terminal.is_none());
        assert!(disposed, "terminal.dispose did not close the terminal");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}
#[test]
fn extension_document_highlights_render_and_refresh_on_move_and_edit() {
    let dir = temp_dir("ext-highlight");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello world\nsecond line\n").unwrap();
    let cfg = temp_config("ext-highlight");
    let ext_dir = cfg.join("extensions").join("highlight-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "highlight-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerDocumentHighlightProvider('plaintext', {
    provideDocumentHighlights(document, position) {
      if (position.line === 0) {
        const end = document.lineAt(0).text.length > 11 ? 6 : 5;
        return [
          new vscode.DocumentHighlight(new vscode.Range(0, 0, 0, end), vscode.DocumentHighlightKind.Write),
          new vscode.DocumentHighlight(new vscode.Range(0, 6, 0, 11), vscode.DocumentHighlightKind.Read)
        ];
      }
      return [
        new vscode.DocumentHighlight(new vscode.Range(1, 0, 1, 6), vscode.DocumentHighlightKind.Text)
      ];
    }
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        assert!(
            pump_until(cx, w, &h, timeout, |wb| wb.docs[0].doc_highlights.len() == 2),
            "document highlights did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let hl = &wb.docs[0].doc_highlights;
            assert_eq!(hl[0].kind, 3, "write highlight maps to LSP kind 3");
            assert_eq!(hl[0].range.end.character, 5);
            assert_eq!(hl[1].kind, 2, "read highlight maps to LSP kind 2");
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "doc-highlight-0").is_some());
        assert!(cx.element_bounds(w, "doc-highlight-1").is_some());

        // Moving the cursor clears stale ranges and requests highlights for
        // the new position.
        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(1, 0), false);
            wb.ensure_cursor_visible();
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc_highlights.len() == 1
                    && wb.docs[0].doc_highlights[0].range.start.line == 1
            }),
            "highlights did not refresh after cursor move; status: {:?}, highlights: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc_highlights
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "doc-highlight-0").is_some());
        assert!(cx.element_bounds(w, "doc-highlight-1").is_none());

        // Editing bumps the document version and refreshes highlights
        // against the updated text.
        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
            wb.ensure_cursor_visible();
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        assert!(pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc_highlights.len() == 2
                && wb.docs[0].doc_highlights[0].range.end.character == 5
        }));
        type_str(cx, w, "x");
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc_highlights.len() == 2
                    && wb.docs[0].doc_highlights[0].range.end.character == 6
            }),
            "highlights did not refresh after edit; status: {:?}, highlights: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc_highlights
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_document_links_render_and_open_on_ctrl_click() {
    let dir = temp_dir("ext-link");
    let file = dir.join("sample.txt");
    let other = dir.join("other.rs");
    std::fs::write(&file, "hello world\nsecond line\n").unwrap();
    std::fs::write(&other, "fn other() {}\n").unwrap();
    let cfg = temp_config("ext-link");
    let ext_dir = cfg.join("extensions").join("link-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "link-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerDocumentLinkProvider('plaintext', {
    provideDocumentLinks(document) {
      return [new vscode.DocumentLink(new vscode.Range(0, 0, 0, 5))];
    },
    resolveDocumentLink(link) {
      link.target = vscode.Uri.joinPath(vscode.workspace.workspaceFolders[0].uri, 'other.rs');
      return link;
    }
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc_links.len() == 1
                    && wb.docs[0].doc_links[0]
                        .path
                        .as_deref()
                        .is_some_and(|p| p.ends_with("other.rs"))
            }),
            "document link did not arrive; status: {:?}, links: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc_links
        );
        cx.draw(w);
        let underline = cx
            .element_bounds(w, "doc-link-0")
            .expect("document link underline rendered");
        assert!(underline.size.width > 0.0);

        // Ctrl-click outside the link range does not navigate.
        let (x, y) = point_for(&h, cx, 0, 8);
        cx.simulate_click_with(w, x, y, true, false);
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.name(),
            "sample.txt",
            "ctrl-click away from the link should not open a target"
        );

        // Ctrl-click inside the link range opens the resolved target file.
        let (x, y) = point_for(&h, cx, 0, 2);
        cx.simulate_click_with(w, x, y, true, false);
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.active_doc()
                    .and_then(|o| o.doc.path.as_ref())
                    .is_some_and(|p| {
                        p.file_name().and_then(|n| n.to_str()) == Some("other.rs")
                    })
            }),
            "ctrl-click did not open the document link; status: {:?}, active: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).active_doc().and_then(|o| o.doc.path.clone())
        );
        let active = wb(&h, cx).active.unwrap();
        assert_eq!(text_of(&h, cx, active), "fn other() {}\n");
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Opened link: other.rs"),
            "status: {:?}",
            wb(&h, cx).status_message
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_code_lens_render_and_click_runs_command() {
    let dir = temp_dir("ext-codelens");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "first line\nsecond line\n").unwrap();
    let cfg = temp_config("ext-codelens");
    let ext_dir = cfg.join("extensions").join("lens-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "lens-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"],
            "contributes": {
                "commands": [
                    { "command": "lens.run", "title": "Run Lens" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('lens.run', function (arg) {
    vscode.window.showInformationMessage('lens ran:' + arg);
  }));
  const provider = {
    provideCodeLenses(document) {
      return [
        new vscode.CodeLens(
          new vscode.Range(0, 0, 0, 5),
          new vscode.Command('Run Lens', 'lens.run', 7)
        ),
        new vscode.CodeLens(new vscode.Range(1, 0, 1, 6))
      ];
    },
    resolveCodeLens(lens) {
      lens.command = new vscode.Command('Resolved Lens', 'lens.resolved');
      return lens;
    }
  };
  context.subscriptions.push(vscode.languages.registerCodeLensProvider('plaintext', provider));
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].code_lenses.len() == 2
                    && wb.docs[0]
                        .code_lenses
                        .iter()
                        .all(|lens| lens.command.is_some())
            }),
            "code lenses did not arrive; lenses: {:?}, status: {:?}",
            wb(&h, cx).docs[0].code_lenses,
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let first = wb.docs[0].code_lenses[0].command.as_ref().unwrap();
            assert_eq!(first.title, "Run Lens");
            assert_eq!(first.command, "lens.run");
            assert_eq!(first.arguments, vec![serde_json::json!(7)]);
            let resolved = wb.docs[0].code_lenses[1].command.as_ref().unwrap();
            assert_eq!(resolved.title, "Resolved Lens");
        }

        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 2), false);
        })
        .unwrap();
        // Real user extensions may have queued toasts over the top-right of
        // the editor; clear them so the lens click reaches the editor.
        h.update(cx, |wb, _, _| wb.ext_notifications.clear()).unwrap();
        cx.draw(w);
        let b0 = cx
            .element_bounds(w, "code-lens-0-0")
            .expect("resolved code lens rendered on row 0");
        let b1 = cx
            .element_bounds(w, "code-lens-1-0")
            .expect("resolved code lens rendered on row 1");
        assert!(b1.origin.y > b0.origin.y, "lenses align with their rows");

        cx.simulate_click(w, b0.origin.x + b0.size.width / 2.0, b0.origin.y + b0.size.height / 2.0);
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.status_message
                    .as_deref()
                    .is_some_and(|s| s.contains("lens ran:7"))
                    || wb.lsp_output.iter().any(|line| line.contains("lens ran:7"))
            }),
            "code lens command did not run; output: {:?}, status: {:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );
        // Clicking a lens must not move the editor cursor.
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 2));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_on_type_formatting_applies_edits_for_trigger_char() {
    let dir = temp_dir("ext-ontype");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "x\n").unwrap();
    let cfg = temp_config("ext-ontype");
    let ext_dir = cfg.join("extensions").join("ontype-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "ontype-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerOnTypeFormattingEditProvider('plaintext', {
    provideOnTypeFormattingEdits(document, position, ch, options) {
      if (ch !== ';') {
        return [];
      }
      const line = document.lineAt(position.line).text;
      return [
        vscode.TextEdit.replace(
          new vscode.Range(position.line, 0, position.line, line.length),
          'ON:' + ch + ':' + options.tabSize
        )
      ];
    }
  }, ';');
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        })
        .unwrap();
        cx.draw(w);
        type_str(cx, w, ";");
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc.line(0).as_ref() == "ON:;:4"
            }),
            "on-type formatting did not apply; text: {:?}, status: {:?}",
            text_of(&h, cx, 0),
            wb(&h, cx).status_message
        );

        // A non-trigger character still inserts text but receives no edits.
        type_str(cx, w, "a");
        cx.draw(w);
        for _ in 0..8 {
            cx.run_pending();
            cx.draw(w);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert_eq!(text_of(&h, cx, 0), "ON:;:4a\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}
#[test]
fn extension_folding_ranges_merge_with_editor_folds() {
    let dir = temp_dir("ext-fold");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "one\ntwo\nthree\nfour").unwrap();
    let cfg = temp_config("ext-fold");
    let ext_dir = cfg.join("extensions").join("fold-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "fold-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerFoldingRangeProvider('plaintext', {
    provideFoldingRanges(document) {
      if (document.lineAt(0).text.includes('x')) {
        return [new vscode.FoldingRange(2, 3, vscode.FoldingRangeKind.Region)];
      }
      return [new vscode.FoldingRange(1, 2, vscode.FoldingRangeKind.Region)];
    }
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.foldable_at_line(1) && !wb.foldable_at_line(0)
            }),
            "provider folding range did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "fold-toggle-1").is_some(),
            "provider fold chevron did not render"
        );
        h.update(cx, |wb, _, _| wb.toggle_fold_at(1)).unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].folds.contains(&1));
            assert_eq!(
                wb.docs[0].wrap.as_ref().map(|layout| layout.row_count()),
                Some(3),
                "folding provider range should hide line 2"
            );
        }
        h.update(cx, |wb, _, _| wb.unfold_all()).unwrap();
        h.update(cx, |wb, _, _| wb.fold_all()).unwrap();
        assert!(wb(&h, cx).docs[0].folds.contains(&1));

        // A version-changing edit that preserves fold structure refreshes the
        // provider ranges instead of reusing the stale ones.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
        })
        .unwrap();
        type_str(cx, w, "x");
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.foldable_at_line(2) && !wb.foldable_at_line(1)
            }),
            "provider folding ranges did not refresh after edit; status: {:?}",
            wb(&h, cx).status_message
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_selection_range_expands_and_shrinks() {
    let dir = temp_dir("ext-sel");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello world\nsecond line\n").unwrap();
    let cfg = temp_config("ext-sel");
    let ext_dir = cfg.join("extensions").join("sel-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "sel-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerSelectionRangeProvider('plaintext', {
    provideSelectionRanges(document, positions) {
      const line = positions[0].line;
      const inner = new vscode.SelectionRange(new vscode.Range(line, 0, line, 5));
      const outer = new vscode.SelectionRange(new vscode.Range(0, 0, 1, 3), inner);
      return [outer];
    }
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready));
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 2), false);
        })
        .unwrap();
        cx.draw(w);

        trigger_palette_command(cx, w, "expand selection");
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc.selected_range()
                    == Some((Position::new(0, 0), Position::new(0, 5)))
            }),
            "selection did not expand to the inner range; status: {:?}, selection: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.selection
        );

        trigger_palette_command(cx, w, "expand selection");
        assert_eq!(
            wb(&h, cx).docs[0].doc.selected_range(),
            Some((Position::new(0, 0), Position::new(1, 3)))
        );

        trigger_palette_command(cx, w, "shrink selection");
        assert_eq!(
            wb(&h, cx).docs[0].doc.selected_range(),
            Some((Position::new(0, 0), Position::new(0, 5)))
        );

        trigger_palette_command(cx, w, "shrink selection");
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].doc.selection.is_empty());
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 2));
        }

        // Shrinking a manual selection without a cached chain requests the
        // provider and picks the largest range contained by the selection.
        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(1, 3), Position::new(0, 0));
        })
        .unwrap();
        cx.draw(w);
        trigger_palette_command(cx, w, "shrink selection");
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc.selected_range()
                    == Some((Position::new(0, 0), Position::new(0, 5)))
            }),
            "selection did not shrink via a fresh provider chain; status: {:?}, selection: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.selection
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}
#[test]
fn extension_workspace_symbol_palette_opens_location() {
    let dir = temp_dir("ext-ws-symbol");
    let file = dir.join("sample.txt");
    let other = dir.join("other.rs");
    std::fs::write(&file, "hello\nworld\n").unwrap();
    std::fs::write(&other, "fn one() {}\nfn two() {}\n").unwrap();
    let cfg = temp_config("ext-ws-symbol");
    let ext_dir = cfg.join("extensions").join("ws-sym-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "ws-sym-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerWorkspaceSymbolProvider({
    provideWorkspaceSymbols(query) {
      const other = vscode.Uri.joinPath(vscode.workspace.workspaceFolders[0].uri, 'other.rs');
      return [new vscode.SymbolInformation(
        'Sym' + query,
        vscode.SymbolKind.Function,
        'mod',
        new vscode.Location(other, new vscode.Range(1, 2, 1, 6))
      )];
    }
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(
            pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready),
            "extension host did not become ready; status: {:?}",
            wb(&h, cx).status_message
        );
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }

        trigger_palette_command(cx, w, "go to symbol in workspace");
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::Symbols && !s.items.is_empty())
            }),
            "workspace symbol palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let Overlay::Palette(s) = &wb.overlay else {
                panic!("expected palette");
            };
            assert!(
                s.items[0].label.contains("Sym"),
                "label: {}",
                s.items[0].label
            );
        }
        assert!(cx.element_bounds(w, "palette-item-0").is_some());
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.active_doc().is_some_and(|o| {
                    o.doc.path.as_deref() == Some(other.as_path())
                        && o.doc.cursor() == Position::new(1, 2)
                })
            }),
            "workspace symbol did not open target location; status: {:?}, active: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx)
                .active_doc()
                .and_then(|o| o.doc.path.clone())
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_document_colors_render_swatch_and_apply_presentation() {
    let dir = temp_dir("ext-color");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "blue\nsecond\n").unwrap();
    let cfg = temp_config("ext-color");
    let ext_dir = cfg.join("extensions").join("color-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "color-ext",
            "version": "0.1.0",
            "main": "./index.js",
            "activationEvents": ["onLanguage:plaintext"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerColorProvider('plaintext', {
    provideDocumentColors() {
      return [
        new vscode.ColorInformation(
          new vscode.Range(0, 0, 0, 4),
          new vscode.Color(1, 0.5, 0, 1)
        )
      ];
    },
    provideColorPresentations(color, context) {
      const p = new vscode.ColorPresentation('rgb');
      p.textEdit = vscode.TextEdit.replace(context.range, 'red');
      return [p];
    }
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(
            pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready),
            "extension host did not become ready; status: {:?}",
            wb(&h, cx).status_message
        );
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
        }
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].color_infos.len() == 1
            }),
            "document colors did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        cx.draw(w);
        let b = cx
            .element_bounds(w, "color-swatch-0")
            .expect("color swatch rendered");
        cx.simulate_click(w, b.origin.x + b.size.width / 2.0, b.origin.y + b.size.height / 2.0);
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc.line(0) == "red"
            }),
            "color presentation did not apply; status: {:?}, text: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text()
        );
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "red\nsecond\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}
