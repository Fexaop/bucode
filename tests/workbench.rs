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
        type_str(cx, w, "toggle");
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
        {
            let wb = wb(&h, cx);
            assert!(wb.search_searched);
            assert_eq!(wb.search_results.len(), 3);
        }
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
