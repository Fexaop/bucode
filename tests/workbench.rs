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
fn extension_quick_pick_and_input_box_prompts_work() {
    let dir = temp_dir("ext-prompts");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello").unwrap();
    let cfg = temp_config("ext-prompts");
    let ext_dir = cfg.join("extensions").join("prompt-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "prompt-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:sample.prompt"],
            "contributes": {
                "commands": [
                    { "command": "sample.prompt", "title": "Prompt Flow", "category": "Sample" }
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
  context.subscriptions.push(vscode.commands.registerCommand('sample.prompt', async () => {
    const pick = await vscode.window.showQuickPick([
      { label: 'Alpha', description: 'first' },
      { label: 'Beta', description: 'second' },
    ], { title: 'Choose option', placeHolder: 'Pick an option' });
    if (!pick) {
      vscode.window.showInformationMessage('prompt-cancelled');
      return;
    }
    const name = await vscode.window.showInputBox({
      title: 'Name',
      prompt: 'Enter your name',
      value: 'draft',
    });
    console.log('FLOW:' + JSON.stringify([pick.label, name]));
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
                    .any(|c| c.command == "sample.prompt")
        });
        assert!(ready, "extension host not ready; status: {:?}", wb(&h, cx).status_message);

        // Run the command and inspect the quick pick overlay.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "prompt");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let showing_pick = pump_until(cx, w, &h, timeout, |wb| {
            matches!(wb.overlay, Overlay::ExtQuickPick(_))
        });
        assert!(showing_pick, "quick pick did not open; status: {:?}", wb(&h, cx).status_message);
        if let Overlay::ExtQuickPick(state) = &wb(&h, cx).overlay {
            assert_eq!(state.title.as_deref(), Some("Choose option"));
            assert_eq!(state.placeholder.as_deref(), Some("Pick an option"));
            assert_eq!(state.items.len(), 2);
            assert_eq!(state.items[0].label, "Alpha");
            assert_eq!(state.items[1].description.as_deref(), Some("second"));
        }
        type_str(cx, w, "Beta");
        cx.draw(w);
        if let Overlay::ExtQuickPick(state) = &wb(&h, cx).overlay {
            assert_eq!(state.filtered, vec![1]);
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let showing_input = pump_until(cx, w, &h, timeout, |wb| {
            matches!(wb.overlay, Overlay::ExtInputBox(_))
        });
        assert!(showing_input, "input box did not open; status: {:?}", wb(&h, cx).status_message);
        if let Overlay::ExtInputBox(state) = &wb(&h, cx).overlay {
            assert_eq!(state.title.as_deref(), Some("Name"));
            assert_eq!(state.prompt.as_deref(), Some("Enter your name"));
            assert_eq!(state.value, "draft");
        }
        type_str(cx, w, "-x");
        cx.draw(w);
        if let Overlay::ExtInputBox(state) = &wb(&h, cx).overlay {
            assert_eq!(state.value, "draft-x");
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let worked = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains(r#"FLOW:["Beta","draft-x"]"#))
                && matches!(wb.overlay, Overlay::None)
        });
        assert!(
            worked,
            "prompt flow did not finish; output={:?} status={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );

        // Escape cancels the prompt and resolves showQuickPick to undefined.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "prompt");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let showing_pick = pump_until(cx, w, &h, timeout, |wb| {
            matches!(wb.overlay, Overlay::ExtQuickPick(_))
        });
        assert!(showing_pick, "second quick pick did not open");
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        let cancelled = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("prompt-cancelled"))
                && matches!(wb.overlay, Overlay::None)
        });
        assert!(
            cancelled,
            "prompt cancellation not observed; output={:?}",
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_language_providers_work_without_lsp() {
    let dir = temp_dir("ext-lang");
    let file = dir.join("sample.py");
    std::fs::write(&file, "def greet():\n    return greet()\nx = 1\n").unwrap();
    std::fs::write(dir.join("defs.py"), "line one\nline two\n    target = 42\n").unwrap();
    let cfg = temp_config("ext-lang");
    let ext_dir = cfg.join("extensions").join("lang-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "lang-ext",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": ["onLanguage:python"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
const path = require('path');

exports.activate = function (context) {
  const selector = { language: 'python', scheme: 'file' };
  const folders = vscode.workspace.workspaceFolders;
  const root = folders && folders.length > 0 ? folders[0].uri.fsPath : '';
  const sampleUri = vscode.Uri.file(path.join(root, 'sample.py'));

  context.subscriptions.push(vscode.languages.registerCompletionItemProvider(selector, {
    provideCompletionItems() {
      const item = new vscode.CompletionItem('print', vscode.CompletionItemKind.Function);
      item.detail = 'builtin';
      item.documentation = new vscode.MarkdownString('Prints output');
      return [item, { label: 'extValue', insertText: 'extValue', detail: 'ext' }];
    },
  }));
  context.subscriptions.push(vscode.languages.registerHoverProvider(selector, {
    provideHover(document, position) {
      return new vscode.Hover(
        new vscode.MarkdownString('**ext hover** at ' + position.line + ':' + position.character)
      );
    },
  }));
  context.subscriptions.push(vscode.languages.registerDefinitionProvider(selector, {
    provideDefinition() {
      return new vscode.Location(
        vscode.Uri.file(path.join(root, 'defs.py')),
        new vscode.Range(2, 4, 2, 10)
      );
    },
  }));
  context.subscriptions.push(vscode.languages.registerDocumentSymbolProvider(selector, {
    provideDocumentSymbols() {
      return [new vscode.DocumentSymbol(
        'greet', 'function', vscode.SymbolKind.Function,
        new vscode.Range(0, 0, 1, 17), new vscode.Range(0, 4, 0, 9)
      )];
    },
  }));
  context.subscriptions.push(vscode.languages.registerWorkspaceSymbolProvider({
    provideWorkspaceSymbols(query) {
      return [{
        name: (query || '') + 'greet',
        kind: vscode.SymbolKind.Function,
        containerName: 'sample.py',
        location: { uri: sampleUri, range: new vscode.Range(0, 4, 0, 9) },
      }];
    },
  }));
  context.subscriptions.push(vscode.languages.registerReferenceProvider(selector, {
    provideReferences() {
      return [
        new vscode.Location(sampleUri, new vscode.Range(0, 4, 0, 9)),
        new vscode.Location(sampleUri, new vscode.Range(1, 11, 1, 16)),
      ];
    },
  }));
  context.subscriptions.push(vscode.languages.registerRenameProvider(selector, {
    prepareRename() {
      return {
        range: new vscode.Range(0, 4, 0, 9),
        placeholder: 'greet',
      };
    },
    provideRenameEdits(document, position, newName) {
      const edit = new vscode.WorkspaceEdit();
      edit.replace(sampleUri, new vscode.Range(0, 4, 0, 9), newName);
      edit.replace(sampleUri, new vscode.Range(1, 11, 1, 16), newName);
      return edit;
    },
  }));
  context.subscriptions.push(vscode.languages.registerCodeActionsProvider(selector, {
    provideCodeActions(document) {
      const fix = new vscode.CodeAction('Ext quickfix', vscode.CodeActionKind.QuickFix);
      fix.isPreferred = true;
      const edit = new vscode.WorkspaceEdit();
      edit.replace(document.uri, new vscode.Range(2, 4, 2, 5), '2');
      fix.edit = edit;
      const cmd = new vscode.CodeAction('Ext command', vscode.CodeActionKind.Refactor);
      cmd.command = new vscode.Command('Run ext command', 'lang.fix', { prefix: 'CMDRUN:' });
      return [fix, cmd];
    },
  }));
  context.subscriptions.push(vscode.languages.registerDocumentFormattingEditProvider(selector, {
    provideDocumentFormattingEdits(document) {
      const line = document.lineAt(0);
      return [new vscode.TextEdit(
        new vscode.Range(0, 0, 0, line.text.length),
        line.text + '  # formatted'
      )];
    },
  }));
  context.subscriptions.push(vscode.commands.registerCommand('lang.fix', async (arg) => {
    const editor = vscode.window.activeTextEditor;
    if (editor) {
      await editor.edit((edit) => {
        edit.insert(new vscode.Position(0, 0), arg && arg.prefix ? arg.prefix : 'FIX');
      });
    }
  }));
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert_eq!(
            wb(&h, cx).docs[0].doc.language,
            bucode::model::syntax::Language::Python
        );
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

        // Completion fallback: Ctrl+Space asks the extension provider.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 3), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, " ", "space", true, false);
        cx.draw(w);
        let got_completion = pump_until(cx, w, &h, timeout, |wb| wb.completion.is_some());
        assert!(
            got_completion,
            "completion did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let c = wb.completion.as_ref().unwrap();
            let labels: Vec<&str> = c.items.iter().map(|i| i.label.as_str()).collect();
            assert_eq!(labels, vec!["print", "extValue"], "items: {labels:?}");
            assert_eq!(c.items[0].detail, "builtin");
            assert_eq!(c.items[0].documentation, "Prints output");
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "completion-popup").is_some());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).completion.is_none());

        // Hover fallback: Ctrl+K Ctrl+I.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 5), false);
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
            "hover did not arrive; status: {:?}",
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

        // Go to symbol (Ctrl+Shift+O) via extension document symbols.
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
        {
            let wb = wb(&h, cx);
            if let Overlay::Palette(s) = &wb.overlay {
                assert_eq!(s.items[0].label, "greet function");
                assert_eq!(s.items[0].detail, "function");
            }
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 4));

        // Workspace symbols (Ctrl+T) via extension provider.
        cx.simulate_key_with(w, "", "t", true, false);
        cx.draw(w);
        let got_ws_symbols = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s) if s.mode == PaletteMode::WorkspaceSymbols
                    && s.items.iter().any(|i| i.label == "greet")
            )
        });
        assert!(
            got_ws_symbols,
            "workspace symbol palette did not populate; status: {:?}",
            wb(&h, cx).status_message
        );
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 4));

        // References (Shift+F12) via extension provider.
        cx.simulate_key_with(w, "", "F12", false, true);
        cx.draw(w);
        let refs_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s) if s.mode == PaletteMode::References && s.items.len() == 2
            )
        });
        assert!(
            refs_open,
            "references palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            if let Overlay::Palette(s) = &wb.overlay {
                assert_eq!(s.items[0].label, "sample.py:1:5");
                assert_eq!(s.items[1].label, "sample.py:2:12");
            }
        }
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 11));
        }

        // Rename (F2) via extension prepareRename + provideRenameEdits.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 5), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F2");
        cx.draw(w);
        let rename_open = pump_until(cx, w, &h, timeout, |wb| wb.rename.is_some());
        assert!(
            rename_open,
            "rename widget did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let r = wb.rename.as_ref().unwrap();
            assert_eq!(r.value, "greet");
            assert!(r.select_all);
            assert_eq!(r.start_col, 4);
            assert_eq!(r.end_col, 9);
        }
        type_str(cx, w, "hello");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let renamed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "def hello():\n    return hello()\nx = 1\n"
        });
        assert!(
            renamed,
            "rename did not apply; text={:?} status={:?}",
            wb(&h, cx).docs[0].doc.text(),
            wb(&h, cx).status_message
        );
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .is_some_and(|s| s.contains("Renamed 2 occurrences to hello")),
            "status: {:?}",
            wb(&h, cx).status_message
        );

        // Definition (F12) jumps into another file via the extension.
        cx.simulate_key(w, "", "F12");
        cx.draw(w);
        let jumped = pump_until(cx, w, &h, timeout, |wb| {
            wb.active_doc()
                .and_then(|o| o.doc.path.as_ref())
                .is_some_and(|p| p.ends_with("defs.py"))
                && wb.active_doc().is_some_and(|o| o.doc.cursor() == Position::new(2, 4))
        });
        assert!(
            jumped,
            "definition did not jump; status: {:?} path={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).active_doc().and_then(|o| o.doc.path.clone())
        );

        // Switch back to sample.py for code actions and formatting.
        h.update(cx, |wb, _, _| {
            let idx = wb
                .docs
                .iter()
                .position(|o| o.doc.path.as_ref().is_some_and(|p| p.ends_with("sample.py")))
                .unwrap();
            wb.activate_doc(idx);
            wb.docs[idx].doc.set_cursor(Position::new(2, 4), false);
        })
        .unwrap();
        cx.draw(w);
        // Code actions (Ctrl+.): edit action applies WorkspaceEdit.
        cx.simulate_key_with(w, ".", "period", true, false);
        cx.draw(w);
        let actions_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() == 2
            )
        });
        assert!(
            actions_open,
            "code action palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            if let Overlay::Palette(s) = &wb.overlay {
                assert_eq!(s.items[0].label, "Ext quickfix");
                assert!(s.items[0].detail.contains("preferred"));
                assert_eq!(s.items[1].label, "Ext command");
            }
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let fixed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs.iter().any(|o| {
                o.doc
                    .path
                    .as_ref()
                    .is_some_and(|p| p.ends_with("sample.py"))
                    && o.doc.text().contains("x = 2")
            })
        });
        assert!(
            fixed,
            "quickfix edit did not apply; text={:?} status={:?}",
            wb(&h, cx).active_doc().map(|o| o.doc.text()),
            wb(&h, cx).status_message
        );
        // Command action executes the extension command with its arguments.
        cx.draw(w);
        cx.simulate_key_with(w, ".", "period", true, false);
        cx.draw(w);
        assert!(pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() == 2
            )
        }));
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let commanded = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs.iter().any(|o| {
                o.doc
                    .path
                    .as_ref()
                    .is_some_and(|p| p.ends_with("sample.py"))
                    && o.doc.text().starts_with("CMDRUN:")
            })
        });
        assert!(
            commanded,
            "extension command did not run with args; text={:?} status={:?} output={:?}",
            wb(&h, cx).active_doc().map(|o| o.doc.text()),
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );

        // Formatting through the command palette uses the extension provider.
        cx.draw(w);
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "format document");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let formatted = pump_until(cx, w, &h, timeout, |wb| {
            wb.active_doc().is_some_and(|o| o.doc.text().contains("# formatted"))
        });
        assert!(
            formatted,
            "formatting did not apply; text={:?} status={:?}",
            wb(&h, cx).active_doc().map(|o| o.doc.text()),
            wb(&h, cx).status_message
        );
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
fn debugger_dap_session_breakpoints_stepping_evaluate_and_console() {
    use bucode::model::debug::DebugStatus;
    use bucode::workbench::FocusArea;

    let dir = temp_dir("debug");
    let file = dir.join("sample.py");
    std::fs::write(&file, "x = 1\ny = 2\nmsg = \"hello\"\nprint(x)\nprint(msg)\n").unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        r#"{
            // mock adapter configuration
            "version": "0.2.0",
            "configurations": [
                {
                    "name": "Mock Debug",
                    "type": "mock",
                    "request": "launch",
                    "program": "${file}",
                    "cwd": "${workspaceFolder}"
                }
            ]
        }"#,
    )
    .unwrap();
    let cfg = temp_config("debug");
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
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        {
            let w = wb(&h, cx);
            assert_eq!(w.launch_configs.len(), 1, "launch.json loaded");
            assert_eq!(w.launch_configs[0].name, "Mock Debug");
            assert_eq!(w.launch_configs[0].kind, "mock");
        }

        // Click line 1 and toggle a breakpoint with F9.
        let (x, y) = point_for(&h, cx, 1, 2);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        cx.simulate_key(w, "", "F9");
        cx.draw(w);
        {
            let w = wb(&h, cx);
            assert!(w.debug.breakpoint_at(&file, 1), "F9 sets a breakpoint on the cursor line");
            assert_eq!(w.debug.breakpoints.len(), 1);
        }

        // Ctrl+Shift+D opens the Run and Debug sidebar with launch config UI.
        cx.simulate_key_with(w, "", "d", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::RunDebug);
        assert!(cx.element_bounds(w, "debug-config-0").is_some());
        assert!(cx.element_bounds(w, "debug-open-launch-btn").is_some());
        assert!(cx.element_bounds(w, "debug-start-button").is_some());
        cx.draw(w);
        assert!(cx.element_bounds(w, "debug-bp-0").is_some());

        // F5 launches the mock adapter and stops on the breakpoint.
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let stopped = pump_until(cx, w, &h, timeout, |w| {
            w.debug.is_stopped() && !w.debug.frames.is_empty() && !w.debug.variables.is_empty()
        });
        assert!(
            stopped,
            "debugger did not stop with frames/variables; status: {:?} console: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).debug.console
        );
        {
            let w = wb(&h, cx);
            assert_eq!(w.debug.status, DebugStatus::Stopped);
            let canonical = file.canonicalize().unwrap();
            assert_eq!(
                w.debug.current_line.as_ref().map(|(p, l)| (p.clone(), *l)),
                Some((canonical, 1))
            );
            assert_eq!(w.debug.frames.len(), 2);
            assert_eq!(w.debug.frames[0].line, 1);
            assert_eq!(w.debug.frames[1].line, 0);
            assert_eq!(w.debug.selected_frame, 0);
            assert_eq!(w.debug.scopes[0].name, "Locals");
            assert!(
                w.debug
                    .variables
                    .iter()
                    .any(|v| v.name == "x" && v.value == "42"),
                "variables: {:?}",
                w.debug.variables
            );
            assert!(
                w.debug
                    .variables
                    .iter()
                    .any(|v| v.name == "msg" && v.value == "\"hello\""),
                "variables: {:?}",
                w.debug.variables
            );
            assert!(w.debug.console.iter().any(|l| l.contains("mock debuggee started")));
            assert!(w.debug.console.iter().any(|l| l.contains("Paused on breakpoint")));
            assert!(w.debug.config_name.as_deref() == Some("Mock Debug"));
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "debug-toolbar").is_some());
        assert!(cx.element_bounds(w, "breakpoint-dot-1").is_some());
        assert!(cx.element_bounds(w, "status-debug").is_some());
        assert!(cx.element_bounds(w, "debug-frame-0").is_some());
        assert!(cx.element_bounds(w, "debug-frame-1").is_some());
        assert!(cx.element_bounds(w, "debug-var-0-0").is_some());

        // Clicking a call-stack frame re-fetches its scopes and variables.
        let frame1 = cx.element_bounds(w, "debug-frame-1").expect("second frame");
        cx.simulate_click(w, frame1.origin.x + 30.0, frame1.origin.y + 8.0);
        cx.draw(w);
        let switched = pump_until(cx, w, &h, timeout, |w| {
            w.debug.selected_frame == 1
                && w.debug
                    .variables
                    .iter()
                    .any(|v| v.name == "arg" && v.value == "arg")
        });
        assert!(switched, "switching frames did not reload variables");
        {
            let w = wb(&h, cx);
            assert_eq!(w.debug.scopes[0].name, "Caller Locals");
            assert_eq!(w.debug.current_line.as_ref().map(|(_, l)| *l), Some(0));
        }
        cx.draw(w);
        // Switch back to frame 0.
        let frame0 = cx.element_bounds(w, "debug-frame-0").expect("first frame");
        cx.simulate_click(w, frame0.origin.x + 30.0, frame0.origin.y + 8.0);
        cx.draw(w);
        let back = pump_until(cx, w, &h, timeout, |w| {
            w.debug.selected_frame == 0
                && w.debug.variables.iter().any(|v| v.name == "x")
        });
        assert!(back, "switching back to frame 0 failed");

        // Gutter click toggles a breakpoint off and back on (live setBreakpoints).
        cx.draw(w);
        let dot = cx.element_bounds(w, "breakpoint-dot-1").expect("gutter breakpoint dot");
        cx.simulate_click(w, dot.origin.x + 2.0, dot.origin.y + 2.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.breakpoint_at(&file, 1), "gutter click removes breakpoint");
        assert!(cx.element_bounds(w, "breakpoint-dot-1").is_none());
        cx.simulate_click(w, dot.origin.x + 2.0, dot.origin.y + 2.0);
        cx.draw(w);
        assert!(wb(&h, cx).debug.breakpoint_at(&file, 1), "gutter click re-adds breakpoint");

        // Debug Console evaluate: click the panel tab, type `x`, Enter.
        let tab = cx.element_bounds(w, "panel-tab-debug-console").expect("debug console tab");
        cx.simulate_click(w, tab.origin.x + 20.0, tab.origin.y + 12.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).focus, FocusArea::DebugConsole);
        let prompt = cx.element_bounds(w, "debug-console-input").expect("debug console prompt");
        cx.simulate_click(w, prompt.origin.x + 20.0, prompt.origin.y + 8.0);
        cx.draw(w);
        type_str(cx, w, "x");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "x");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let evaluated = pump_until(cx, w, &h, timeout, |w| {
            w.debug.console.iter().any(|l| l == "42")
        });
        assert!(
            evaluated,
            "evaluate did not return 42; console: {:?}",
            wb(&h, cx).debug.console
        );
        assert!(wb(&h, cx).debug.console_input.is_empty());
        cx.draw(w);
        assert!(cx.element_bounds(w, "debug-console-input").is_some());

        // F10 steps over to the next line.
        cx.simulate_key(w, "", "F10");
        cx.draw(w);
        let stepped = pump_until(cx, w, &h, timeout, |w| {
            w.debug.is_stopped()
                && w.debug.current_line.as_ref().is_some_and(|(_, l)| *l == 2)
                && w.debug.frames.first().is_some_and(|f| f.line == 2)
                && !w.debug.variables.is_empty()
        });
        assert!(
            stepped,
            "step over did not advance to line 2; status: {:?} console: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).debug.console
        );

        // F5 continues; debuggee prints output and terminates, session resets.
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let terminated = pump_until(cx, w, &h, timeout, |w| {
            !w.debug.is_active()
                && w.debug
                    .console
                    .iter()
                    .any(|l| l.contains("hello from debuggee"))
        });
        assert!(
            terminated,
            "continue/terminate did not complete; status: {:?} console: {:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).debug.console
        );
        {
            let w = wb(&h, cx);
            assert_eq!(w.debug.status, DebugStatus::Inactive);
            assert!(w.debug.frames.is_empty());
            assert!(w.debug.current_line.is_none());
            assert!(w.debug.console.iter().any(|l| l.contains("hello from debuggee")));
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "status-debug").is_none());
        assert!(cx.element_bounds(w, "debug-toolbar").is_none());
        assert!(cx.element_bounds(w, "debug-console-input").is_some());
        assert!(cx.element_bounds(w, "breakpoint-dot-1").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_watch_expressions_and_breakpoint_options() {
    use bucode::workbench::{FocusArea, Overlay};

    let dir = temp_dir("debug-watch");
    let file = dir.join("sample.py");
    std::fs::write(&file, "x = 1\ny = 2\nmsg = \"hello\"\nprint(x)\nprint(msg)\n").unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        r#"{
            "version": "0.2.0",
            "configurations": [
                {
                    "name": "Mock Debug",
                    "type": "mock",
                    "request": "launch",
                    "program": "${file}",
                    "cwd": "${workspaceFolder}"
                }
            ]
        }"#,
    )
    .unwrap();
    let cfg = temp_config("debug-watch");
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
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        // Set a breakpoint on line 1 and open Run and Debug.
        let (x, y) = point_for(&h, cx, 1, 2);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        cx.simulate_key(w, "", "F9");
        cx.draw(w);
        cx.simulate_key_with(w, "", "d", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::RunDebug);
        let dot = cx
            .element_bounds(w, "breakpoint-dot-1")
            .expect("gutter breakpoint dot");

        // Right-click breakpoint -> edit condition.
        cx.simulate_button(
            w,
            dot.origin.x + 2.0,
            dot.origin.y + 2.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "breakpoint-menu").is_some(),
            "breakpoint context menu missing"
        );
        let cond = cx
            .element_bounds(w, "breakpoint-menu-condition")
            .expect("condition menu item");
        cx.simulate_click(w, cond.origin.x + 20.0, cond.origin.y + 8.0);
        cx.draw(w);
        assert!(
            matches!(wb(&h, cx).overlay, Overlay::DebugInput(_)),
            "condition prompt did not open"
        );
        type_str(cx, w, "x > 1");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);

        // Edit hit count.
        cx.simulate_button(
            w,
            dot.origin.x + 2.0,
            dot.origin.y + 2.0,
            MouseButton::Right,
        );
        cx.draw(w);
        let hit = cx
            .element_bounds(w, "breakpoint-menu-hit-condition")
            .expect("hit condition menu item");
        cx.simulate_click(w, hit.origin.x + 20.0, hit.origin.y + 8.0);
        cx.draw(w);
        type_str(cx, w, "3");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);

        // Edit log message.
        cx.simulate_button(
            w,
            dot.origin.x + 2.0,
            dot.origin.y + 2.0,
            MouseButton::Right,
        );
        cx.draw(w);
        let log = cx
            .element_bounds(w, "breakpoint-menu-log-message")
            .expect("log message menu item");
        cx.simulate_click(w, log.origin.x + 20.0, log.origin.y + 8.0);
        cx.draw(w);
        type_str(cx, w, "x={x}");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let bp = wb.debug.breakpoint(&file, 1).expect("breakpoint");
            assert_eq!(bp.condition.as_deref(), Some("x > 1"));
            assert_eq!(bp.hit_condition.as_deref(), Some("3"));
            assert_eq!(bp.log_message.as_deref(), Some("x={x}"));
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "debug-bp-0").is_some());

        // Add watch expressions through the WATCH section.
        for expr in ["x", "msg", "unknown_var"] {
            let add = cx
                .element_bounds(w, "debug-watch-add")
                .expect("watch add button");
            cx.simulate_click(w, add.origin.x + 4.0, add.origin.y + 4.0);
            cx.draw(w);
            assert!(matches!(wb(&h, cx).overlay, Overlay::DebugInput(_)));
            type_str(cx, w, expr);
            cx.simulate_key(w, "", "Return");
            cx.draw(w);
        }
        assert_eq!(wb(&h, cx).debug.watches.len(), 3);

        // Start debugging; watches evaluate on stop.
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let stopped = pump_until(cx, w, &h, timeout, |w| {
            w.debug.is_stopped()
                && !w.debug.variables.is_empty()
                && w.debug
                    .watches
                    .iter()
                    .all(|watch| watch.value.is_some() || watch.error.is_some())
        });
        assert!(
            stopped,
            "debugger did not stop with watch results; console: {:?}",
            wb(&h, cx).debug.console
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.watches[0].value.as_deref(), Some("42"));
            assert_eq!(wb.debug.watches[1].value.as_deref(), Some("\"hello\""));
            assert!(
                wb.debug.watches[2]
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("NameError")),
                "watch error: {:?}",
                wb.debug.watches[2]
            );
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "debug-watch-0").is_some());
        assert!(cx.element_bounds(w, "debug-watch-2").is_some());

        // The adapter received the conditional/hit-count/logpoint fields.
        let prompt = cx
            .element_bounds(w, "debug-console-input")
            .expect("debug console prompt");
        cx.simulate_click(w, prompt.origin.x + 20.0, prompt.origin.y + 8.0);
        cx.draw(w);
        type_str(cx, w, "__breakpoints__");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let received = pump_until(cx, w, &h, timeout, |w| {
            w.debug.console.iter().any(|line| {
                line.contains("\"condition\": \"x > 1\"")
                    && line.contains("\"hitCondition\": \"3\"")
                    && line.contains("\"logMessage\": \"x={x}\"")
            })
        });
        assert!(
            received,
            "adapter did not receive breakpoint options; console: {:?}",
            wb(&h, cx).debug.console
        );

        // Adding a watch while stopped evaluates it immediately.
        let add = cx
            .element_bounds(w, "debug-watch-add")
            .expect("watch add button");
        cx.simulate_click(w, add.origin.x + 4.0, add.origin.y + 4.0);
        cx.draw(w);
        type_str(cx, w, "x + 0");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let evaluated = pump_until(cx, w, &h, timeout, |w| {
            w.debug.watches.len() == 4
                && w.debug.watches[3].value.as_deref() == Some("eval:x + 0")
        });
        assert!(
            evaluated,
            "watch added while stopped was not evaluated: {:?}",
            wb(&h, cx).debug.watches
        );

        // Remove a watch row.
        cx.draw(w);
        let remove = cx
            .element_bounds(w, "debug-watch-remove-0")
            .expect("watch remove button");
        cx.simulate_click(w, remove.origin.x + 4.0, remove.origin.y + 4.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.watches.len(), 3);
        assert!(cx.element_bounds(w, "debug-watch-3").is_none());

        // Editing a breakpoint condition while initialized syncs live.
        let dot = cx
            .element_bounds(w, "breakpoint-dot-1")
            .expect("gutter breakpoint dot");
        cx.simulate_button(
            w,
            dot.origin.x + 2.0,
            dot.origin.y + 2.0,
            MouseButton::Right,
        );
        cx.draw(w);
        let cond = cx
            .element_bounds(w, "breakpoint-menu-condition")
            .expect("condition menu item");
        cx.simulate_click(w, cond.origin.x + 20.0, cond.origin.y + 8.0);
        cx.draw(w);
        for _ in 0..5 {
            cx.simulate_key(w, "", "BackSpace");
            cx.draw(w);
        }
        type_str(cx, w, "x > 2");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.debug
                    .breakpoint(&file, 1)
                    .and_then(|b| b.condition.as_deref()),
                Some("x > 2")
            );
        }
        let prompt = cx
            .element_bounds(w, "debug-console-input")
            .expect("debug console prompt");
        cx.simulate_click(w, prompt.origin.x + 20.0, prompt.origin.y + 8.0);
        cx.draw(w);
        type_str(cx, w, "__breakpoints__");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let updated = pump_until(cx, w, &h, timeout, |w| {
            w.debug
                .console
                .iter()
                .rev()
                .any(|line| line.contains("\"condition\": \"x > 2\""))
        });
        assert!(
            updated,
            "live breakpoint update not received; console: {:?}",
            wb(&h, cx).debug.console
        );

        // Continue to terminate; watches survive with cleared results.
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let terminated = pump_until(cx, w, &h, timeout, |w| !w.debug.is_active());
        assert!(terminated, "debug session did not terminate");
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.watches.len(), 3);
            assert!(
                wb.debug
                    .watches
                    .iter()
                    .all(|watch| watch.value.is_none() && watch.error.is_none())
            );
        }
        let _ = FocusArea::Editor;
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

fn lsp_config(name: &str) -> PathBuf {
    let cfg = temp_config(name);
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
    cfg
}

#[test]
fn lsp_rename_references_code_actions_and_workspace_symbols() {
    let dir = temp_dir("lsp-parity");
    let file = dir.join("sample.py");
    std::fs::write(
        &file,
        "def helper():\n    return 1\n\ndef main():\n    x = helper()\n    return ERROR\n",
    )
    .unwrap();
    let cfg = lsp_config("lsp-parity");
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.diagnostics_for(&file).len() == 1
            }),
            "diagnostics did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );

        // Workspace symbols (Ctrl+T): query per keystroke, then jump.
        cx.simulate_key_with(w, "", "t", true, false);
        cx.draw(w);
        let opened = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s)
                    if s.mode == PaletteMode::WorkspaceSymbols && s.items.len() == 2
            )
        });
        assert!(
            opened,
            "workspace symbol palette did not populate; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            if let Overlay::Palette(s) = &wb.overlay {
                assert_eq!(s.items[0].label, "helper");
                assert_eq!(s.items[1].label, "main");
                assert!(s.items[0].detail.contains("sample.py"));
            }
        }
        type_str(cx, w, "hel");
        cx.draw(w);
        let filtered = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s)
                    if s.mode == PaletteMode::WorkspaceSymbols
                        && s.items.len() == 1
                        && s.items[0].label == "helper"
            )
        });
        assert!(filtered, "workspace symbol query did not filter");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 4));
        }

        // Rename (F2): inline widget, type new name, Enter applies WorkspaceEdit.
        cx.simulate_key(w, "", "F2");
        cx.draw(w);
        let rename_open = pump_until(cx, w, &h, timeout, |wb| wb.rename.is_some());
        assert!(
            rename_open,
            "rename widget did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let r = wb.rename.as_ref().unwrap();
            assert_eq!(r.value, "helper");
            assert!(r.select_all);
            assert_eq!(r.line, 0);
            assert_eq!(r.start_col, 4);
            assert_eq!(r.end_col, 10);
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "rename-box").is_some());
        type_str(cx, w, "renamed");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let r = wb.rename.as_ref().unwrap();
            assert_eq!(r.value, "renamed");
            assert!(!r.select_all);
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let renamed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text().contains("renamed")
                && !wb.docs[0].doc.text().contains("helper")
        });
        assert!(
            renamed,
            "rename did not apply; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.docs[0].doc.text(),
                "def renamed():\n    return 1\n\ndef main():\n    x = renamed()\n    return ERROR\n"
            );
            assert!(
                wb.status_message
                    .as_deref()
                    .is_some_and(|s| s.contains("Renamed 2 occurrences to renamed")),
                "status: {:?}",
                wb.status_message
            );
            assert!(wb.rename.is_none());
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "rename-box").is_none());

        // Esc cancels the rename widget.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F2");
        cx.draw(w);
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.rename.is_some()));
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.rename.is_none());
            assert_eq!(wb.status_message.as_deref(), Some("Rename cancelled"));
        }

        // Invalid rename surfaces the server error and leaves the doc intact.
        cx.simulate_key(w, "", "F2");
        cx.draw(w);
        assert!(pump_until(cx, w, &h, timeout, |wb| wb.rename.is_some()));
        type_str(cx, w, "INVALID");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let failed = pump_until(cx, w, &h, timeout, |wb| {
            wb.status_message
                .as_deref()
                .is_some_and(|s| s.contains("Rename failed"))
        });
        assert!(
            failed,
            "rename error not surfaced; status: {:?}",
            wb(&h, cx).status_message
        );
        assert!(wb(&h, cx).status_message.as_deref().unwrap().contains("invalid rename"));
        assert!(wb(&h, cx).docs[0].doc.text().contains("renamed"));

        // References (Shift+F12): palette lists both occurrences, jump to second.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "F12", false, true);
        cx.draw(w);
        let refs_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s) if s.mode == PaletteMode::References && s.items.len() == 2
            )
        });
        assert!(
            refs_open,
            "references palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            if let Overlay::Palette(s) = &wb.overlay {
                assert_eq!(s.items[0].label, "sample.py:1:5");
                assert_eq!(s.items[1].label, "sample.py:5:9");
                assert!(s.items[0].detail.contains("def renamed"));
                assert!(s.items[1].detail.contains("x = renamed"));
            }
        }
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(4, 8));
        }

        // Code actions (Ctrl+.): quickfix edit, then workspace/executeCommand.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(5, 12), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, ".", "period", true, false);
        cx.draw(w);
        let actions_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() == 2
            )
        });
        assert!(
            actions_open,
            "code action palette did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            if let Overlay::Palette(s) = &wb.overlay {
                assert_eq!(s.items[0].label, "Mock: Replace ERROR with FIXED");
                assert!(s.items[0].detail.contains("preferred"));
                assert_eq!(s.items[1].label, "Mock: Run workspace command");
            }
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let fixed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text().contains("FIXED")
                && !wb.docs[0].doc.text().contains("ERROR")
        });
        assert!(
            fixed,
            "quickfix did not apply; status: {:?}",
            wb(&h, cx).status_message
        );
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .is_some_and(|s| s.contains("Applied: Mock: Replace ERROR with FIXED")),
            "status: {:?}",
            wb(&h, cx).status_message
        );
        cx.draw(w);

        // Now only the command action remains; it runs workspace/executeCommand.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(5, 12), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, ".", "period", true, false);
        cx.draw(w);
        let command_only = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() == 1
            )
        });
        assert!(command_only, "expected only the command code action");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let executed = pump_until(cx, w, &h, timeout, |wb| {
            wb.status_message
                .as_deref()
                .is_some_and(|s| s.contains("Applied: Mock: Run workspace command"))
        });
        assert!(
            executed,
            "executeCommand action did not complete; status: {:?}",
            wb(&h, cx).status_message
        );
        assert!(wb(&h, cx).docs[0].doc.text().contains("FIXED"));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn editor_parity_bracket_wrap_lines_and_problems() {
    let dir = temp_dir("editor-parity");
    let file = dir.join("sample.py");
    let long = "a".repeat(200);
    std::fs::write(
        &file,
        format!(
            "def outer():\n    x = (1 + 2)\n    y = ERROR\n    z = warnme\n    long_line = \"{long}\"\n    alpha = 1\n    beta = 2\n    return x\n"
        ),
    )
    .unwrap();
    let cfg = lsp_config("editor-parity");
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.diagnostics_for(&file).len() == 2
            }),
            "diagnostics did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );

        // Go to Bracket (Ctrl+Shift+\): jump between '(' and ')' and back.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 8), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "\\", "backslash", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 14));
        cx.simulate_key_with(w, "\\", "backslash", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 8));
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "\\", "backslash", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).status_message.as_deref(), Some("No matching bracket"));

        // Toggle Word Wrap via the command palette, then off via execute_command.
        assert!(!wb(&h, cx).settings.word_wrap);
        cx.draw(w);
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "Toggle Word Wrap");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.settings.word_wrap);
            assert_eq!(wb.status_message.as_deref(), Some("Word Wrap: On"));
            let open = &wb.docs[0];
            let wrap = open.wrap.as_ref().expect("wrap layout built");
            assert!(
                wrap.row_count() > open.doc.line_count(),
                "long line should wrap: {} rows for {} lines",
                wrap.row_count(),
                open.doc.line_count()
            );
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("view.toggle_word_wrap", window, cx);
        })
        .unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.settings.word_wrap);
            assert_eq!(wb.status_message.as_deref(), Some("Word Wrap: Off"));
            let open = &wb.docs[0];
            let wrap = open.wrap.as_ref().expect("fold-only layout");
            assert_eq!(wrap.row_count(), open.doc.line_count());
        }

        // Copy Line Down via palette: duplicate line 5, cursor moves to copy.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(5, 4), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "Copy Line Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let doc = &wb.docs[0].doc;
            assert_eq!(doc.line(5), "    alpha = 1");
            assert_eq!(doc.line(6), "    alpha = 1");
            assert_eq!(doc.line(7), "    beta = 2");
            assert_eq!(doc.line(8), "    return x");
            assert_eq!(doc.cursor(), Position::new(6, 4));
        }

        // Move Line Down via palette: swap the duplicated alpha with beta.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "Move Line Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let doc = &wb.docs[0].doc;
            assert_eq!(doc.line(5), "    alpha = 1");
            assert_eq!(doc.line(6), "    beta = 2");
            assert_eq!(doc.line(7), "    alpha = 1");
            assert_eq!(doc.cursor(), Position::new(7, 4));
        }

        // Move Line Up via execute_command swaps it back.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.move_line_up", window, cx);
        })
        .unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let doc = &wb.docs[0].doc;
            assert_eq!(doc.line(6), "    alpha = 1");
            assert_eq!(doc.line(7), "    beta = 2");
            assert_eq!(doc.cursor(), Position::new(6, 4));
        }

        // Selection moves with the block: select lines 5-6, move down then up.
        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(5, 0), Position::new(7, 0));
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "Move Line Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let doc = &wb.docs[0].doc;
            assert_eq!(doc.line(5), "    beta = 2");
            assert_eq!(doc.line(6), "    alpha = 1");
            assert_eq!(doc.line(7), "    alpha = 1");
            assert_eq!(
                doc.selected_range(),
                Some((Position::new(6, 0), Position::new(8, 0)))
            );
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.move_line_up", window, cx);
        })
        .unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let doc = &wb.docs[0].doc;
            assert_eq!(doc.line(5), "    alpha = 1");
            assert_eq!(doc.line(6), "    alpha = 1");
            assert_eq!(doc.line(7), "    beta = 2");
            assert_eq!(
                doc.selected_range(),
                Some((Position::new(5, 0), Position::new(7, 0)))
            );
        }

        // Next/Previous Problem (F8 / Shift+F8) across workspace diagnostics.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F8");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(2, 8));
            assert_eq!(
                wb.status_message.as_deref(),
                Some("Problem 1/2: mock error token")
            );
        }
        cx.simulate_key(w, "", "F8");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(3, 8));
            assert_eq!(
                wb.status_message.as_deref(),
                Some("Problem 2/2: mock warning token")
            );
        }
        cx.simulate_key(w, "", "F8");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(2, 8));
            assert_eq!(
                wb.status_message.as_deref(),
                Some("Problem 1/2: mock error token")
            );
        }
        cx.simulate_key_with(w, "", "F8", false, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(3, 8));
            assert_eq!(
                wb.status_message.as_deref(),
                Some("Problem 2/2: mock warning token")
            );
        }
        cx.simulate_key_with(w, "", "F8", false, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(2, 8));
            assert_eq!(
                wb.status_message.as_deref(),
                Some("Problem 1/2: mock error token")
            );
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}
