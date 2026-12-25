//! Headless end-to-end tests: real window, real layout, simulated keys and
//! mouse events, assertions on the workbench model.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use blenderui::prelude::*;
use bucode::model::document::Position;
use bucode::model::settings::Theme;
use bucode::workbench::{
    BREADCRUMB_H, LINE_H, Overlay, PaletteMode, SidebarView, TAB_H, TEXT_PAD, TITLE_H, Workbench,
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
            wb.search_searched && !wb.search_running && wb.search_results.len() == 3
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
