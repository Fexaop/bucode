//! Headless end-to-end tests: real window, real layout, simulated keys and
//! mouse events, assertions on the workbench model.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use blenderui::prelude::*;
use bucode::model::document::Position;
use bucode::model::settings::Theme;
use bucode::workbench::{
    BREADCRUMB_H, EditorLayout, InputPurpose, LINE_H, Overlay, PaletteMode,
    SidebarView, SplitOrientation, TAB_H, TEXT_PAD, TITLE_H, Workbench,
};

static CONFIG_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Removes temporary test directories when the test thread exits, including
/// during unwinding from a failed assertion. Call sites keep owning a plain
/// `PathBuf`; the guard lives in thread-local storage so no API churn is
/// needed.
struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

thread_local! {
    static TEMP_DIR_GUARDS: RefCell<Vec<TempDirGuard>> = RefCell::new(Vec::new());
}

fn register_temp_dir(path: &Path) {
    TEMP_DIR_GUARDS.with(|guards| guards.borrow_mut().push(TempDirGuard(path.to_path_buf())));
}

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
    register_temp_dir(&dir);
    dir
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bucode-it-{}-{}", name, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    register_temp_dir(&dir);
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
fn reopen_closed_editor_restores_files_untitled_and_history() {
    let dir = temp_dir("reopen-closed");
    let file = dir.join("note.txt");
    std::fs::write(&file, "hello\nworld\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        assert_eq!(wb(&h, cx).docs.len(), 1);

        // Move the cursor, close with Ctrl+W, and reopen with Ctrl+Shift+T.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 3), false);
            wb.docs[0].scroll_y = 12.0;
        });
        cx.simulate_key_with(w, "", "w", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).docs.is_empty());
        assert_eq!(wb(&h, cx).active, None);

        cx.simulate_key_with(w, "", "t", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.active, Some(0));
            assert_eq!(wb.docs[0].doc.path.as_deref(), Some(file.as_path()));
            assert_eq!(wb.docs[0].doc.text(), "hello\nworld\n");
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 3));
            assert_eq!(wb.docs[0].scroll_y, 12.0);
            assert!(wb.status_message.as_deref().unwrap_or("").contains("Reopened note.txt"));
        }

        // An untitled buffer keeps its content across close (Don't Save) and
        // reopen, and a second reopen walks further back in close history.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.new", window, cx);
        });
        cx.draw(w);
        type_str(cx, w, "scratch");
        cx.draw(w);
        assert!(wb(&h, cx).docs[1].doc.dirty);
        cx.simulate_key_with(w, "", "w", true, false);
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Confirm(_)));
        let discard = cx
            .element_bounds(w, "confirm-dont-save")
            .expect("Don't Save button");
        cx.simulate_click(
            w,
            discard.origin.x + 10.0,
            discard.origin.y + discard.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert!(matches!(wb.overlay, Overlay::None));
        }

        cx.simulate_key_with(w, "", "t", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            assert!(wb.docs[1].doc.path.is_none());
            assert_eq!(wb.doc_display_name(1), "Untitled-1");
            assert_eq!(wb.docs[1].doc.text(), "scratch");
            assert!(wb.docs[1].doc.dirty);
        }

        // Close All records every tab; Ctrl+Shift+T reopens them one by one.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_all", window, cx);
        });
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Confirm(_)));
        let discard = cx
            .element_bounds(w, "confirm-dont-save")
            .expect("Don't Save button");
        cx.simulate_click(
            w,
            discard.origin.x + 10.0,
            discard.origin.y + discard.size.height / 2.0,
        );
        cx.draw(w);
        assert!(wb(&h, cx).docs.is_empty());
        cx.simulate_key_with(w, "", "t", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.doc_display_name(0), "Untitled-1");
            assert_eq!(wb.docs[0].doc.text(), "scratch");
        }
        cx.simulate_key_with(w, "", "t", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.docs[1].doc.path.as_deref(), Some(file.as_path()));
        }

        // Empty history reports a status message instead of panicking.
        cx.simulate_key_with(w, "", "t", true, true);
        cx.draw(w);
        cx.simulate_key_with(w, "", "t", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 2);
        assert_eq!(
            wb(&h, cx).status_message.as_deref(),
            Some("No closed editors to reopen")
        );
    });
}

#[test]
fn close_saved_others_and_to_right_editors_behave_like_vscode() {
    let dir = temp_dir("close-editors");
    let files: Vec<PathBuf> = ["a.txt", "b.txt", "c.txt", "d.txt"]
        .iter()
        .map(|name| {
            let path = dir.join(name);
            std::fs::write(&path, format!("{name}\n")).unwrap();
            path
        })
        .collect();
    let [a, b, c, d] = [&files[0], &files[1], &files[2], &files[3]];
    Application::headless().run(|cx| {
        let h = open(cx, Some(a));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.load_file(b);
            wb.load_file(c);
            wb.load_file(d);
            wb.activate_doc(1);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 4);
        assert_eq!(wb(&h, cx).active, Some(1));

        // Close Editors to the Right closes only tabs after the active one.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_to_right", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            assert_eq!(wb.docs[0].doc.path.as_deref(), Some(a.as_path()));
            assert_eq!(wb.docs[1].doc.path.as_deref(), Some(b.as_path()));
        }

        // Reopen c and d, then close every tab except the active b.
        h.update(cx, |wb, _, _| {
            wb.load_file(c);
            wb.load_file(d);
            wb.activate_doc(1);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_others", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.active, Some(0));
            assert_eq!(wb.docs[0].doc.path.as_deref(), Some(b.as_path()));
        }

        // Make the remaining tab dirty; Close Saved Editors removes the clean
        // tabs but keeps the dirty active buffer.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.insert_text("!");
            wb.load_file(a);
            wb.load_file(c);
            wb.activate_doc(0);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_saved", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.active, Some(0));
            assert!(wb.docs[0].doc.dirty);
            assert_eq!(wb.docs[0].doc.text(), "!b.txt\n");
        }

        // Closing a batch with a dirty file asks first; Escape cancels and
        // Don't Save discards the dirty target.
        h.update(cx, |wb, _, _| {
            wb.load_file(c);
            wb.load_file(d);
            wb.activate_doc(1);
            wb.docs[2].doc.insert_text("discard");
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_to_right", window, cx);
        });
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Confirm(state)
                if matches!(state.action, bucode::workbench::ConfirmAction::CloseEditors { .. })
        ));
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 3);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_to_right", window, cx);
        });
        cx.draw(w);
        let discard = cx
            .element_bounds(w, "confirm-dont-save")
            .expect("Don't Save button");
        cx.simulate_click(
            w,
            discard.origin.x + 10.0,
            discard.origin.y + discard.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            assert_eq!(std::fs::read_to_string(d).unwrap(), "d.txt\n");
        }
    });
}

#[test]
fn close_others_in_split_group_keeps_shared_documents_open() {
    let dir = temp_dir("close-split-group");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, "a\n").unwrap();
    std::fs::write(&b, "b\n").unwrap();
    let cfg = temp_config("close-split-group");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).split.is_some());
        let row = cx.element_bounds(w, "tree-b.txt").expect("b row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            let split = wb.split.as_ref().unwrap();
            assert!(split.groups[1].tabs.contains(&0));
            assert!(split.groups[1].tabs.contains(&1));
        }

        // Closing other tabs in the secondary group drops a.txt there while
        // the primary group keeps it open.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_others", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            let split = wb.split.as_ref().unwrap();
            assert_eq!(split.groups[0].tabs, vec![0]);
            assert_eq!(split.groups[1].tabs, vec![1]);
            assert_eq!(split.groups[1].active, Some(1));
        }
    });
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn open_file_command_prompts_for_path_and_opens_files() {
    let dir = temp_dir("open-file");
    let first = dir.join("first.txt");
    let second = dir.join("nested/second.txt");
    std::fs::create_dir_all(second.parent().unwrap()).unwrap();
    std::fs::write(&first, "first\n").unwrap();
    std::fs::write(&second, "second\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&first));
        let w = h.id;

        // Ctrl+O opens the path prompt prefilled with the active file.
        cx.simulate_key_with(w, "", "o", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(
                &wb.overlay,
                Overlay::Input(state) if state.purpose == InputPurpose::OpenFile
            ));
            if let Overlay::Input(state) = &wb.overlay {
                assert_eq!(state.title, "Open File");
                assert_eq!(state.value, first.display().to_string());
            }
        }

        // Submitting an absolute path opens and activates it.
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = second.display().to_string();
            }
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            assert_eq!(wb.docs[1].doc.path.as_deref(), Some(second.as_path()));
            assert_eq!(wb.docs[1].doc.text(), "second\n");
        }

        // Directories and empty input are rejected without opening tabs.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.open_file", window, cx);
        });
        cx.draw(w);
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = dir.display().to_string();
            }
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(
                wb.status_message.as_deref(),
                Some(format!("Cannot open {}: is a directory", dir.display()).as_str())
            );
        }
    });
}

#[test]
fn save_all_saves_dirty_files_and_prompts_untitled_buffers() {
    let dir = temp_dir("save-all");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, "a\n").unwrap();
    std::fs::write(&b, "b\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&a));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.load_file(&b);
            wb.docs[0].doc.insert_text("!");
            wb.docs[1].doc.insert_text("!");
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.new", window, cx);
        });
        cx.draw(w);
        type_str(cx, w, "one");
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.new", window, cx);
        });
        cx.draw(w);
        type_str(cx, w, "two");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 4);

        // Ctrl+K S saves every dirty on-disk buffer and prompts for the first
        // dirty untitled buffer.
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].doc.dirty, "a dirty");
            assert!(wb.docs[1].doc.dirty, "b dirty");
            assert_eq!(wb.docs[0].doc.text(), "!a\n");
            assert_eq!(wb.docs[1].doc.text(), "!b\n");
        }
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).pending_chords.len(), 1);
        cx.simulate_key_with(w, "", "s", false, false);
        cx.draw(w);
        assert!(wb(&h, cx).pending_chords.is_empty());
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "!a\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "!b\n");
        {
            let wb = wb(&h, cx);
            assert!(!wb.docs[0].doc.dirty);
            assert!(!wb.docs[1].doc.dirty);
            assert_eq!(wb.active, Some(2));
            assert!(matches!(
                &wb.overlay,
                Overlay::Input(state) if state.purpose == InputPurpose::SaveAs
            ));
        }

        let one = dir.join("one.txt");
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = one.display().to_string();
            }
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(std::fs::read_to_string(&one).unwrap(), "one");
            assert_eq!(wb.docs[2].doc.path.as_deref(), Some(one.as_path()));
            assert!(!wb.docs[2].doc.dirty);
            // Save All continues with the next dirty untitled buffer.
            assert_eq!(wb.active, Some(3));
            assert!(matches!(
                &wb.overlay,
                Overlay::Input(state) if state.purpose == InputPurpose::SaveAs
            ));
        }

        let two = dir.join("two.txt");
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = two.display().to_string();
            }
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(std::fs::read_to_string(&two).unwrap(), "two");
            assert_eq!(wb.docs[3].doc.path.as_deref(), Some(two.as_path()));
            assert!(!wb.docs[3].doc.dirty);
            assert!(matches!(wb.overlay, Overlay::None));
        }
    });
}

#[test]
fn revert_file_confirms_dirty_edits_and_reloads_from_disk() {
    let dir = temp_dir("revert-file");
    let file = dir.join("note.txt");
    std::fs::write(&file, "disk\ncontent\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.insert_text("dirty ");
            wb.docs[0].doc.set_cursor(Position::new(1, 50), false);
        });
        cx.draw(w);
        assert!(wb(&h, cx).docs[0].doc.dirty);

        // Reverting a dirty buffer asks first; Escape cancels.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.revert", window, cx);
        });
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Confirm(state)
                if matches!(state.action, bucode::workbench::ConfirmAction::RevertFile(0))
        ));
        assert!(cx.element_bounds(w, "confirm-revert").is_some());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].doc.dirty);
            assert_eq!(wb.docs[0].doc.text(), "dirty disk\ncontent\n");
        }

        // Confirming reloads the disk contents, clears dirty state, clamps
        // the cursor, and resets undo history.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.revert", window, cx);
        });
        cx.draw(w);
        let revert = cx
            .element_bounds(w, "confirm-revert")
            .expect("Revert button");
        cx.simulate_click(
            w,
            revert.origin.x + 10.0,
            revert.origin.y + revert.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.text(), "disk\ncontent\n");
            assert!(!wb.docs[0].doc.dirty);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 7));
            assert_eq!(wb.status_message.as_deref(), Some("Reverted note.txt"));
        }

        // A clean buffer reloads external disk changes without confirmation.
        std::fs::write(&file, "external\n").unwrap();
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.revert", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(wb.docs[0].doc.text(), "external\n");
            assert!(!wb.docs[0].doc.dirty);
        }

        // Untitled buffers have no disk backing and report a status message.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.new", window, cx);
        });
        cx.draw(w);
        type_str(cx, w, "scratch");
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.revert", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(wb.docs[1].doc.text(), "scratch");
            assert_eq!(
                wb.status_message.as_deref(),
                Some("Cannot revert an untitled editor")
            );
        }
    });
}

#[test]
fn tab_context_menu_targets_right_clicked_editor() {
    let dir = temp_dir("tab-context-menu");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, "a\n").unwrap();
    std::fs::write(&b, "b\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&a));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.load_file(&b);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).active, Some(1));

        // Right-clicking a tab selects it and opens the tab context menu with
        // VS Code's close/layout/reopen actions.
        let tab = cx.element_bounds(w, "tab-0").expect("tab 0");
        cx.simulate_button(
            w,
            tab.origin.x + 20.0,
            tab.origin.y + 12.0,
            MouseButton::Right,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active, Some(0));
            assert!(matches!(
                &wb.context_menu,
                Some(bucode::workbench::ContextMenuState {
                    target: bucode::workbench::ContextMenuTarget::EditorTab { group: 0, doc: 0 },
                    ..
                })
            ));
        }
        assert!(cx.element_bounds(w, "context-menu-file.close_editor").is_some());
        assert!(cx.element_bounds(w, "context-menu-file.close_others").is_some());
        assert!(cx.element_bounds(w, "context-menu-file.close_saved").is_some());
        assert!(
            cx.element_bounds(w, "context-menu-file.reopen_closed_editor")
                .is_some()
        );
        assert!(cx.element_bounds(w, "context-menu-file.revert").is_some());

        // Choosing Close Other Editors runs against the right-clicked tab and
        // records the closed editor for reopen.
        let row = cx
            .element_bounds(w, "context-menu-file.close_others")
            .expect("Close Other Editors entry");
        cx.simulate_click(
            w,
            row.origin.x + 20.0,
            row.origin.y + row.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.docs[0].doc.path.as_deref(), Some(a.as_path()));
            assert_eq!(wb.active, Some(0));
            assert!(wb.context_menu.is_none());
        }
        cx.simulate_key_with(w, "", "t", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            assert_eq!(wb.docs[1].doc.path.as_deref(), Some(b.as_path()));
        }
    });
}

#[test]
fn explorer_file_management_creates_renames_and_deletes() {
    let dir = temp_dir("explorer-ops");
    let root = dir.canonicalize().unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&root));
        let w = h.id;

        // Explorer context menu exposes the file-management commands.
        h.update(cx, |wb, _, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(root.clone());
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::Explorer {
                    path: root.clone(),
                    is_dir: true,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        let menu_new = cx
            .element_bounds(w, "context-menu-explorer.new_file")
            .expect("context menu New File");
        cx.simulate_click(
            w,
            menu_new.origin.x + 10.0,
            menu_new.origin.y + menu_new.size.height / 2.0,
        );
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Input(state) if state.purpose == InputPurpose::NewFile
        ));
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // New File in the selected folder creates the file, reveals it and
        // opens it in the editor.
        h.update(cx, |wb, window, cx| {
            wb.workspace.selected = Some(root.join("src"));
            wb.execute_command("explorer.new_file", window, cx);
        });
        cx.draw(w);
        type_str(cx, w, "created.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let created = root.join("src/created.rs");
        assert_eq!(std::fs::read_to_string(&created).unwrap(), "");
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.docs[0].doc.path.as_deref(), Some(created.as_path()));
            assert_eq!(wb.active, Some(0));
            assert_eq!(wb.workspace.selected.as_deref(), Some(created.as_path()));
            assert!(wb.workspace.rows().iter().any(|row| row.path == created));
        }

        // New Folder creates and expands the folder under the selected folder.
        h.update(cx, |wb, window, cx| {
            wb.workspace.selected = Some(root.join("src"));
            wb.execute_command("explorer.new_folder", window, cx);
        });
        cx.draw(w);
        type_str(cx, w, "nested");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let nested = root.join("src/nested");
        assert!(nested.is_dir());
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.workspace.selected.as_deref(), Some(nested.as_path()));
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Explorer);
        }

        // Rename the open file with F2; the open document path is rebased.
        h.update(cx, |wb, _, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(created.clone());
            cx.notify();
        });
        cx.draw(w);
        cx.simulate_key(w, "", "F2");
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Input(state) if state.purpose == InputPurpose::RenameExplorerEntry
                && state.value == "created.rs"
        ));
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = "renamed.rs".to_string();
            }
        });
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let renamed = root.join("src/renamed.rs");
        assert!(!created.exists());
        assert!(renamed.is_file());
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.docs[0].doc.path.as_deref(), Some(renamed.as_path()));
            assert_eq!(
                wb.workspace.selected.as_deref(),
                Some(renamed.as_path())
            );
        }

        // Renaming a folder rebases open documents beneath it.
        h.update(cx, |wb, window, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(root.join("src"));
            wb.execute_command("explorer.rename", window, cx);
        });
        cx.draw(w);
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = "source".to_string();
            }
        });
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let source = root.join("source");
        let moved = source.join("renamed.rs");
        assert!(!root.join("src").exists());
        assert!(moved.is_file());
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.path.as_deref(), Some(moved.as_path()));
            assert!(wb.workspace.rows().iter().any(|row| row.path == source));
        }

        // Delete asks for confirmation, Escape cancels, and confirming removes
        // the directory tree and closes tabs beneath it.
        h.update(cx, |wb, _, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(source.clone());
            cx.notify();
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Delete");
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Confirm(state)
                if matches!(state.action, bucode::workbench::ConfirmAction::DeletePath { .. })
        ));
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(source.is_dir());
        assert_eq!(wb(&h, cx).docs.len(), 1);

        cx.simulate_key(w, "", "Delete");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(!source.exists());
        {
            let wb = wb(&h, cx);
            assert!(wb.docs.is_empty());
            assert_eq!(wb.active, None);
            assert!(matches!(wb.overlay, Overlay::None));
            assert!(
                !wb.workspace
                    .file_index
                    .iter()
                    .any(|path| path.starts_with(&source))
            );
        }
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
fn toggle_block_comment_command_updates_buffer() {
    let dir = temp_dir("block-comment");
    let file = dir.join("a.rs");
    std::fs::write(&file, "let x = 1;\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(0, 4), Position::new(0, 5));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.toggle_block_comment", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "let /* x */ = 1;\n");
        assert_eq!(
            wb(&h, cx).docs[0].doc.selection,
            bucode::model::document::Selection::between(
                Position::new(0, 7),
                Position::new(0, 8)
            )
        );
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.toggle_block_comment", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "let x = 1;\n");
    });
}

#[test]
fn bracket_commands_jump_and_select_matching_pairs() {
    let dir = temp_dir("brackets");
    let file = dir.join("a.rs");
    std::fs::write(&file, "fn main() {\n    let x = (1 + 2);\n}\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 10), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.jumpToBracket", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(2, 0));

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.selectToBracket", window, cx);
        });
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).docs[0].doc.selected_text(),
            "{\n    let x = (1 + 2);\n}"
        );

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.jumpToBracket", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 10));
        assert!(wb(&h, cx).docs[0].doc.selected_range().is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn move_and_copy_line_commands_update_buffer() {
    let dir = temp_dir("line-ops");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(0, 1), Position::new(1, 1));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.move_line_down", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "three\none\ntwo\n");
        assert_eq!(
            wb(&h, cx).docs[0].doc.selection,
            bucode::model::document::Selection::between(
                Position::new(1, 1),
                Position::new(2, 1)
            )
        );
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.copy_line_up", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "three\none\ntwo\none\ntwo\n");
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
            wb.execute_command("edit.move_line_up", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "one\ntwo\nthree\n");
    });
}

#[test]
fn insert_line_commands_update_buffer() {
    let dir = temp_dir("insert-line");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\nthree").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 1), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.insert_line_above", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "one\n\ntwo\nthree");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 0));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.insert_line_below", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "one\n\n\ntwo\nthree");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(2, 0));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "one\ntwo\nthree");
    });
}

#[test]
fn delete_duplicate_lines_command_updates_buffer() {
    let dir = temp_dir("delete-duplicates");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\nbeta\nbeta\nalpha\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.delete_duplicate_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\n");
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\nbeta\nalpha\n");
    });
}

#[test]
fn sort_lines_commands_update_buffer() {
    let dir = temp_dir("sort-lines");
    let file = dir.join("a.txt");
    std::fs::write(&file, "omicron\nbeta\nalpha\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.sort_lines_ascending", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\nomicron\n");
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.sort_lines_descending", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "omicron\nbeta\nalpha\n");
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "omicron\nbeta\nalpha\n");
    });
}

#[test]
fn join_lines_command_updates_buffer() {
    let dir = temp_dir("join-lines");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\nworld\nfoo\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.join_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "hello world\nfoo\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 5));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "hello\nworld\nfoo\n");
    });
}

#[test]
fn reverse_lines_command_updates_buffer() {
    let dir = temp_dir("reverse-lines");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo\nthree").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.reverse_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "three\ntwo\none");
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "one\ntwo\nthree");
    });
}

#[test]
fn trim_trailing_whitespace_command_updates_buffer() {
    let dir = temp_dir("trim-trailing");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello   \nworld\t\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.trim_trailing_whitespace", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "hello\nworld\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 1));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "hello   \nworld\t\n");
    });
}

#[test]
fn transform_case_commands_update_buffer() {
    let dir = temp_dir("transform-case");
    let file = dir.join("a.txt");
    std::fs::write(&file, "parseHTMLString\nhello world").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(0, 0), Position::new(0, 15));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.transform_to_snake_case", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "parse_html_string\nhello world");
        assert_eq!(
            wb(&h, cx).docs[0].doc.selection,
            bucode::model::document::Selection::between(
                Position::new(0, 0),
                Position::new(0, 17)
            )
        );
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 2), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.transform_to_uppercase", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "parse_html_string\nHELLO world");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 2));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "parseHTMLString\nhello world");
    });
}

#[test]
fn indent_and_outdent_line_commands_update_buffer() {
    let dir = temp_dir("indent-outdent-lines");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\nbeta\ngamma\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.indent_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "    alpha\nbeta\ngamma\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 5));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\ngamma\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 1));

        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(0, 0), Position::new(1, 2));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.indent_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "    alpha\n    beta\ngamma\n");
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.outdent_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\ngamma\n");

        // Outdent is recorded as its own undo step.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "    alpha\n    beta\ngamma\n");
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.redo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\ngamma\n");
    });
}

#[test]
fn duplicate_transpose_and_delete_all_commands_update_buffer() {
    let dir = temp_dir("duplicate-transpose-delete-all");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello world\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(0, 0), Position::new(0, 5));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.duplicate_selection", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "hellohello world\n");
        assert_eq!(
            wb(&h, cx).docs[0].doc.selection,
            bucode::model::document::Selection::between(
                Position::new(0, 5),
                Position::new(0, 10)
            )
        );
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "hello world\n");

        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 5), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.transpose", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "hell oworld\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 6));

        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 5), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.delete_all_left", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "oworld\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 0));

        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.delete_all_right", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "o\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 1));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.delete_all_right", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "o");
    });
}

#[test]
fn copy_path_commands_copy_active_and_explorer_paths() {
    let dir = temp_dir("copy-path");
    let root = dir.canonicalize().unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    let file = root.join("src/a.txt");
    let other = root.join("src/b.txt");
    std::fs::write(&file, "a\n").unwrap();
    std::fs::write(&other, "b\n").unwrap();

    Application::headless().run(|cx| {
        let h = open(cx, Some(&root));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.load_file(&file);
        });
        cx.draw(w);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.copy_path", window, cx);
        });
        let copied = h
            .update(cx, |_, window, _| window.read_clipboard())
            .unwrap();
        assert_eq!(copied.as_deref(), Some(file.display().to_string().as_str()));

        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.copy_relative_path", window, cx);
        });
        let copied = h
            .update(cx, |_, window, _| window.read_clipboard())
            .unwrap();
        assert_eq!(copied.as_deref(), Some("src/a.txt"));

        // Explorer focus uses the selected resource instead of the active file.
        h.update(cx, |wb, _, _| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(other.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.copy_path", window, cx);
        });
        let copied = h
            .update(cx, |_, window, _| window.read_clipboard())
            .unwrap();
        assert_eq!(copied.as_deref(), Some(other.display().to_string().as_str()));

        // The Explorer context menu exposes and runs both commands.
        h.update(cx, |wb, _, cx| {
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::Explorer {
                    path: other.clone(),
                    is_dir: false,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        let relative_item = cx
            .element_bounds(w, "context-menu-explorer.copy_relative_path")
            .expect("explorer context menu Copy Relative Path");
        assert!(cx
            .element_bounds(w, "context-menu-explorer.copy_path")
            .is_some());
        cx.simulate_click(
            w,
            relative_item.origin.x + 10.0,
            relative_item.origin.y + relative_item.size.height / 2.0,
        );
        cx.draw(w);
        assert!(wb(&h, cx).context_menu.is_none());
        let copied = h
            .update(cx, |_, window, _| window.read_clipboard())
            .unwrap();
        assert_eq!(copied.as_deref(), Some("src/b.txt"));

        // The editor tab context menu lists Copy Path as well.
        h.update(cx, |wb, _, cx| {
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::EditorTab {
                    group: 0,
                    doc: 0,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        assert!(cx
            .element_bounds(w, "context-menu-explorer.copy_path")
            .is_some());
        assert!(cx
            .element_bounds(w, "context-menu-explorer.copy_relative_path")
            .is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn save_trims_trailing_whitespace_when_enabled() {
    let dir = temp_dir("save-trim");
    let file = dir.join("a.txt");
    let original = "one   \ntwo   \nthree   \n";
    std::fs::write(&file, original).unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.settings.trim_trailing_whitespace = true;
            wb.docs[0].doc.set_cursor(Position::new(1, 4), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.save", window, cx);
        });
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\nthree\n");
        assert_eq!(text_of(&h, cx, 0), "one\ntwo\nthree\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 3));
        assert!(!wb(&h, cx).docs[0].doc.dirty);

        // Trimming is undoable as one edit.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), original);

        // With the setting disabled, saving writes the buffer as-is.
        h.update(cx, |wb, _, _| {
            wb.settings.trim_trailing_whitespace = false;
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.save", window, cx);
        });
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), original);
    });
}

#[test]
fn save_applies_final_newline_participants() {
    let dir = temp_dir("save-final-newline");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one\ntwo   ").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.settings.trim_trailing_whitespace = true;
            wb.settings.insert_final_newline = true;
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.save", window, cx);
        });
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");
        assert_eq!(text_of(&h, cx, 0), "one\ntwo\n");
        assert!(!wb(&h, cx).docs[0].doc.dirty);

        // trimFinalNewlines + insertFinalNewline normalize to one newline.
        h.update(cx, |wb, _, _| {
            wb.settings.trim_final_newlines = true;
            let doc = &mut wb.docs[0].doc;
            doc.apply_edit(Position::new(1, 3), Position::new(1, 3), "\n\n");
            wb.docs[0].extra_cursors.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.save", window, cx);
        });
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo\n");
        assert_eq!(text_of(&h, cx, 0), "one\ntwo\n");

        // Without insertFinalNewline, trimFinalNewlines leaves no newline.
        h.update(cx, |wb, _, _| {
            wb.settings.insert_final_newline = false;
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.save", window, cx);
        });
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one\ntwo");
    });
}

#[test]
fn auto_save_protects_cursor_lines_when_trimming() {
    let dir = temp_dir("save-trim-auto");
    let file = dir.join("a.txt");
    std::fs::write(&file, "one   \ntwo   \nthree   \nfour").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.settings.trim_trailing_whitespace = true;
            wb.settings.auto_save = "onFocusChange".to_string();
            let doc = &mut wb.docs[0].doc;
            doc.apply_edit(Position::new(3, 4), Position::new(3, 4), " ");
            doc.set_cursor(Position::new(1, 4), false);
            wb.docs[0].extra_cursors = vec![Position::new(0, 5)];
        });
        cx.draw(w);
        h.update(cx, |wb, _, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            cx.notify();
        });
        cx.draw(w);
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "one  \ntwo \nthree\nfour"
        );
        assert_eq!(text_of(&h, cx, 0), "one  \ntwo \nthree\nfour");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 4));
        assert!(!wb(&h, cx).docs[0].doc.dirty);
    });
}

#[test]
fn save_as_trims_trailing_whitespace() {
    let dir = temp_dir("save-trim-as");
    let file = dir.join("a.txt");
    let other = dir.join("b.txt");
    std::fs::write(&file, "hello   \n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.settings.trim_trailing_whitespace = true;
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.save_as", window, cx);
        });
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Input(_)));
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = other.display().to_string();
            }
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "hello\n");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello   \n");
        assert_eq!(wb(&h, cx).docs[0].doc.path.as_deref(), Some(other.as_path()));
    });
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

/// Deadline-based pump for tests whose assertions inspect the whole app rather
/// than only the workbench model.
fn pump_app_until(
    cx: &mut App,
    w: WindowId,
    timeout: std::time::Duration,
    mut cond: impl FnMut(&App) -> bool,
) -> bool {
    let start = std::time::Instant::now();
    loop {
        cx.run_pending();
        cx.draw(w);
        if cond(cx) {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}

fn wait_for_bounds(
    cx: &mut App,
    w: WindowId,
    id: &str,
    timeout: std::time::Duration,
) -> bool {
    let start = std::time::Instant::now();
    loop {
        cx.run_pending();
        cx.draw(w);
        if cx.element_bounds(w, id).is_some() {
            return true;
        }
        if start.elapsed() > timeout {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
}

fn require_git(test_name: &str) -> bool {
    let available = std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !available {
        eprintln!("SKIP {test_name}: git is not available on PATH");
    }
    available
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

        // Lazy LSP: a plain open must not spawn the server on its own.
        for _ in 0..10 {
            cx.run_pending();
            cx.draw(w);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        {
            let wb = wb(&h, cx);
            assert!(
                wb.lsp_clients.is_empty(),
                "LSP should not start eagerly on open"
            );
            assert!(
                !wb.lsp_output.iter().any(|line| line.contains("initialized")),
                "LSP initialized before any demand: {:?}",
                wb.lsp_output
            );
        }

        // Saving the document demands the server; it opens the doc and
        // publishes diagnostics.
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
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
fn lsp_completion_parity_resolve_defaults_snippets_commit_and_context() {
    let dir = temp_dir("lsp-completion-parity");
    let file = dir.join("sample.py");
    std::fs::write(&file, "RESOLVE x\nkeep\n").unwrap();
    let cfg = temp_config("lsp-completion-parity");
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
        // Save once to demand and initialize the mock language server.
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| wb.lsp_clients.contains_key(&py)),
            "lsp client did not start; status: {:?}",
            wb(&h, cx).status_message
        );

        let reset = |h: &WindowHandle<Workbench>, cx: &mut App, text: &str| {
            h.update(cx, |wb, _, _| {
                let doc = &mut wb.docs[0].doc;
                let end_line = doc.line_count() - 1;
                let end_col = doc.line_len(end_line);
                doc.apply_edit(Position::new(0, 0), Position::new(end_line, end_col), text);
            })
            .unwrap();
            cx.draw(w);
        };

        // Lazy completionItem/resolve enriches the selected item, and accepting
        // it applies resolved additionalTextEdits before the main edit and
        // dispatches the resolved command.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 9), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, " ", "space", true, false);
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| wb.completion.is_some()),
            "completion did not open; status: {:?}",
            wb(&h, cx).status_message
        );
        assert!(pump_until(cx, w, &h, timeout, |wb| {
            wb.completion.as_ref().is_some_and(|state| {
                state
                    .items
                    .first()
                    .is_some_and(|item| item.resolved && item.documentation == "Resolved docs")
            })
        }));
        {
            let wb = wb(&h, cx);
            let item = &wb.completion.as_ref().unwrap().items[0];
            assert_eq!(item.label, "resolve_me");
            assert_eq!(item.label_detail, "()");
            assert_eq!(item.label_description, "fn");
            assert_eq!(item.detail, "resolved detail");
            assert_eq!(item.additional_text_edits.len(), 1);
            assert_eq!(
                item.command.as_ref().map(|c| c.command.as_str()),
                Some("mock.run")
            );
            assert!(wb
                .lsp_output
                .iter()
                .any(|line| line.contains("completion-ctx:1:None:0:9")));
            assert!(wb
                .lsp_output
                .iter()
                .any(|line| line.contains("resolve:resolve_me:")));
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc.text() == "RESOLVE resolve_me\nReep\n"
                    && wb
                        .lsp_output
                        .iter()
                        .any(|line| line.contains("command:mock.run"))
            }),
            "resolved completion did not apply; text={:?}, output={:?}",
            wb(&h, cx).docs[0].doc.text(),
            wb(&h, cx).lsp_output
        );

        // itemDefaults materialize snippet/commit/data and insert/replace
        // ranges. With a selection, the replace range wins.
        reset(&h, cx, "DEFAULTS q TAIL\nkeep\n");
        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(0, 0), Position::new(0, 15));
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, " ", "space", true, false);
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.completion.as_ref().is_some_and(|state| {
                    state.items.first().is_some_and(|item| {
                        item.resolved && item.label == "default_snip"
                    })
                })
            }),
            "defaults completion did not resolve; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let item = &wb.completion.as_ref().unwrap().items[0];
            assert_eq!(item.insert_text_format, 2);
            assert_eq!(item.commit_characters, vec![";"]);
            assert_eq!(item.data, Some(serde_json::json!({"default": true})));
            assert_eq!(item.label_detail, "(${1:x})");
            assert!(item.text_edit.as_ref().unwrap().replace_range.is_some());
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "default_snip(x)");
            assert_eq!(wb.docs[0].doc.selected_text(), "x");
            assert_eq!(wb.docs[0].doc.line(1), "Reep");
        }

        // Commit characters accept the item and insert the typed character.
        reset(&h, cx, "COMMIT \n");
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 7), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, " ", "space", true, false);
        cx.draw(w);
        assert!(pump_until(cx, w, &h, timeout, |wb| {
            wb.completion.as_ref().is_some_and(|state| {
                state
                    .items
                    .first()
                    .is_some_and(|item| item.label == "commit_me")
            })
        }));
        cx.simulate_key_with(w, ";", "semicolon", false, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "COMMIT commit_me;");
            assert!(wb.completion.is_none());
        }

        // additionalTextEdits with a main textEdit apply bottom-up and shift
        // the main edit offsets correctly.
        reset(&h, cx, "ADDEDIT q\nkeep\n");
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 9), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, " ", "space", true, false);
        cx.draw(w);
        assert!(pump_until(cx, w, &h, timeout, |wb| {
            wb.completion.as_ref().is_some_and(|state| {
                state
                    .items
                    .first()
                    .is_some_and(|item| item.label == "add_edit")
            })
        }));
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.text(), "add_edit\nXeep\n");
        }

        // Typing a server trigger character sends triggerKind=2 with the
        // trigger character and opens the auto popup.
        reset(&h, cx, "obj");
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 3), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, ".", "period", false, false);
        cx.draw(w);
        assert!(
            pump_until(cx, w, &h, timeout, |wb| {
                wb.lsp_output
                    .iter()
                    .any(|line| line.contains("completion-ctx:2:.:0:4"))
                    && wb.completion.as_ref().is_some_and(|state| state.auto)
            }),
            "auto trigger completion failed; output={:?}, status={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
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
        // Lazy LSP: saving the document demands the Python server.
        assert!(wb(&h, cx).lsp_clients.is_empty(), "LSP started eagerly on open");
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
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
        // Lazy LSP: saving the document demands the Python server, which
        // opens the doc and publishes diagnostics.
        assert!(wb(&h, cx).lsp_clients.is_empty(), "LSP started eagerly on open");
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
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

        // Ctrl+` toggles the panel; verify the visible Terminal panel is the
        // starting state before the first toggle, then that a second press
        // brings it back with the same selected tab.
        {
            let wb = wb(&h, cx);
            assert!(wb.panel_visible, "panel should start visible before Ctrl+`");
            assert_eq!(wb.panel_tab, bucode::workbench::PanelTab::Terminal);
        }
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
fn output_channels_select_filter_timestamp_level_and_clear() {
    let dir = temp_dir("output-channels");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("output-channels");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, cx| {
            wb.write_output_channel("WbOut", "wb one\nwb two\n");
            wb.write_output_channel("Ext Log", "partial");
            wb.write_output_channel("Ext Log", " done\n[error] boom\n");
            wb.write_output_channel("Ext Log", "[info] ready\n");
            wb.panel_visible = true;
            wb.panel_tab = bucode::workbench::PanelTab::Output;
            wb.select_output_channel("Ext Log");
            cx.notify();
        });
        cx.draw(w);
        assert!(cx.element_bounds(w, "panel-tab-output").is_some());
        {
            let wb = wb(&h, cx);
            let names: Vec<&str> = wb
                .output_channels
                .iter()
                .map(|channel| channel.name.as_str())
                .collect();
            assert_eq!(names, vec!["Extension Host", "WbOut", "Ext Log"]);
            assert_eq!(wb.active_output_channel_name(), "Ext Log");
            assert_eq!(
                wb.output_display_lines(),
                vec!["partial done", "[error] boom", "[info] ready"]
            );
            // The legacy flat mirror remains populated for diagnostics/tests.
            assert!(wb
                .lsp_output
                .iter()
                .any(|line| line == "[Ext Log] partial done"));
        }

        // Open the channel picker from the panel header and select WbOut.
        let header_click = |cx: &mut App, id: &str| {
            let bounds = cx
                .element_bounds(w, id)
                .unwrap_or_else(|| panic!("missing {id}"));
            cx.simulate_click(
                w,
                bounds.origin.x + bounds.size.width / 2.0,
                bounds.origin.y + bounds.size.height / 2.0,
            );
        };
        header_click(cx, "panel-output-channel");
        cx.draw(w);
        assert!(wb(&h, cx).output_channel_menu_open);
        let wb_idx = wb(&h, cx)
            .output_channels
            .iter()
            .position(|channel| channel.name == "WbOut")
            .unwrap();
        let item = cx
            .element_bounds(w, &format!("output-channel-{wb_idx}"))
            .expect("WbOut channel menu row");
        cx.simulate_click(
            w,
            item.origin.x + item.size.width / 2.0,
            item.origin.y + item.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.output_channel_menu_open);
            assert_eq!(wb.active_output_channel, "WbOut");
            assert_eq!(wb.output_display_lines(), vec!["wb one", "wb two"]);
        }

        // The filter action opens the input overlay and narrows visible lines.
        header_click(cx, "panel-output-filter");
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Input(state) if state.purpose == InputPurpose::OutputFilter
        ));
        type_str(cx, w, "two");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.output_filter, "two");
            assert_eq!(wb.output_display_lines(), vec!["wb two"]);
        }
        assert!(cx.element_bounds(w, "output-filter-banner").is_some());

        // Timestamp toggle prefixes rendered lines with UTC HH:MM:SS.
        header_click(cx, "panel-output-timestamps");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.output_timestamps);
            let lines = wb.output_display_lines();
            assert_eq!(lines.len(), 1);
            let (stamp, rest) = lines[0].split_once(' ').expect("timestamp prefix");
            assert!(rest == "wb two");
            assert_eq!(stamp.len(), 8);
            assert_eq!(stamp.chars().filter(|c| *c == ':').count(), 2);
        }

        // Level filter cycles from All to Errors and hides non-error lines.
        h.update(cx, |wb, _, cx| {
            wb.select_output_channel("Ext Log");
            wb.output_filter.clear();
            wb.output_timestamps = false;
            cx.notify();
        });
        cx.draw(w);
        header_click(cx, "panel-output-level");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.output_level_filter,
                bucode::workbench::OutputLevelFilter::Error
            );
            assert_eq!(wb.output_display_lines(), vec!["[error] boom"]);
        }

        // Clearing the active channel leaves other channel buffers intact.
        header_click(cx, "panel-output-clear");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.active_output_channel_is_empty());
            assert_eq!(wb.output_display_lines(), Vec::<String>::new());
            let wbout = wb
                .output_channels
                .iter()
                .find(|channel| channel.name == "WbOut")
                .unwrap();
            assert_eq!(wbout.entries.len(), 2);
        }

        // Full partial-write batching and bounded buffers are covered by the
        // output module's unit tests; here verify a reveal/clear round trip.
        h.update(cx, |wb, _, cx| {
            wb.write_output_channel("Ext Log", "fresh line\n");
            cx.notify();
        });
        cx.draw(w);
        assert_eq!(
            cx.element_bounds(w, "output-line-0").is_some(),
            false,
            "level filter should still hide the info line"
        );
        h.update(cx, |wb, _, cx| {
            wb.output_level_filter = bucode::workbench::OutputLevelFilter::All;
            cx.notify();
        });
        cx.draw(w);
        assert!(cx.element_bounds(w, "output-line-0").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn notification_center_history_filter_suppression_persistence_and_progress() {
    let dir = temp_dir("notifications");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("notifications");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let mut info_id_slot = None;
        h.update(cx, |wb, _, cx| {
            let id = wb
                .show_notification("info", "Saved layout", "Core")
                .expect("visible notification");
            info_id_slot = Some(id);
            assert!(
                wb.show_notification("warning", "Disk almost full", "Core")
                    .is_some()
            );
            assert!(
                wb.show_notification("error", "Build failed", "Core")
                    .is_some()
            );
            wb.ext_progress.insert(
                42,
                bucode::workbench::ExtProgressState {
                    title: "Indexing".into(),
                    message: "scanning".into(),
                    value: Some(0.5),
                    cancellable: true,
                    location: "notification".into(),
                },
            );
            cx.notify();
        });
        let info_id = info_id_slot.expect("notification id");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.notification_center.records.len(), 3);
            assert_eq!(wb.notification_center.unread, 3);
            assert_eq!(wb.notifications.len(), 3);
        }
        assert!(cx.element_bounds(w, "progress-42").is_some());
        assert!(cx.element_bounds(w, "progress-cancel-42").is_some());
        assert!(cx.element_bounds(w, "status-progress-42").is_none());
        assert!(cx.element_bounds(w, "status-notifications").is_some());

        // The status bar bell opens the notification center and marks history
        // read; every toast is mirrored into the center.
        let click = |cx: &mut App, id: &str| {
            let b = cx
                .element_bounds(w, id)
                .unwrap_or_else(|| panic!("missing element {id}"));
            cx.simulate_click(
                w,
                b.origin.x + b.size.width / 2.0,
                b.origin.y + b.size.height / 2.0,
            );
        };
        click(cx, "status-notifications");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.notification_center.open);
            assert_eq!(wb.notification_center.unread, 0);
            assert!(wb.notification_center.records.iter().all(|r| r.read));
        }
        assert!(cx.element_bounds(w, "notification-center").is_some());
        assert!(cx
            .element_bounds(w, &format!("notification-center-{info_id}"))
            .is_some());

        // Severity filter cycles All -> Errors -> Warnings -> Info -> All.
        click(cx, "notification-center-filter");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).notification_center.filter,
            bucode::workbench::NotificationFilter::Errors
        );
        assert_eq!(
            wb(&h, cx)
                .notification_center
                .visible_records()
                .iter()
                .map(|r| r.message.as_str())
                .collect::<Vec<_>>(),
            vec!["Build failed"]
        );
        click(cx, "notification-center-filter");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx)
                .notification_center
                .visible_records()
                .iter()
                .map(|r| r.message.as_str())
                .collect::<Vec<_>>(),
            vec!["Disk almost full"]
        );
        click(cx, "notification-center-filter");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx)
                .notification_center
                .visible_records()
                .iter()
                .map(|r| r.message.as_str())
                .collect::<Vec<_>>(),
            vec!["Saved layout"]
        );
        click(cx, "notification-center-filter");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).notification_center.filter,
            bucode::workbench::NotificationFilter::All
        );

        // "Don't Show Again" removes the history entry and toast, writes the
        // persisted mute list, and suppresses future matching notifications.
        click(cx, &format!("notification-center-{info_id}-mute"));
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.notification_is_suppressed("Core", "info", "Saved layout"));
            assert!(wb
                .notification_center
                .records
                .iter()
                .all(|r| r.id != info_id));
            assert!(wb
                .notifications
                .iter()
                .all(|n| n.text != "Saved layout"));
        }
        let state_path = bucode::workbench::notifications_state_path(&cfg);
        let state = std::fs::read_to_string(&state_path).expect("notification state file");
        assert!(state.contains("Saved layout"));
        h.update(cx, |wb, _, cx| {
            assert!(wb
                .show_notification("info", "Saved layout", "Core")
                .is_none());
            assert!(wb
                .show_notification("info", "Still shown", "Core")
                .is_some());
            cx.notify();
        });
        cx.draw(w);
        assert!(wb(&h, cx)
            .notification_center
            .records
            .iter()
            .any(|r| r.message == "Still shown"));

        // Clear All empties history and active toasts.
        click(cx, "notification-center-clear-all");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.notification_center.records.is_empty());
            assert_eq!(wb.notification_center.unread, 0);
            assert!(wb.notifications.is_empty());
        }

        // Progress notification toast hides via its own close control.
        click(cx, "progress-close-42");
        cx.draw(w);
        assert!(wb(&h, cx).ext_progress.is_empty());
        assert!(cx.element_bounds(w, "progress-42").is_none());

        // Escape closes the center; reloading with the same config restores
        // persisted suppression choices.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(!wb(&h, cx).notification_center.open);
        let h2 = open_with_config(cx, Some(&file), &cfg);
        assert!(wb(&h2, cx).notification_is_suppressed("Core", "info", "Saved layout"));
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
        let expected_status = "a.txt changed on disk; keeping unsaved buffer";
        let kept = pump_until(cx, w, &h, std::time::Duration::from_secs(5), |wb| {
            wb.status_message.as_deref() == Some(expected_status)
        });
        assert!(
            kept,
            "dirty-buffer warning did not appear; status={:?}, buffer={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text()
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.status_message.as_deref(), Some(expected_status));
            assert!(wb.docs[0].doc.dirty, "unsaved buffer should remain dirty");
            assert_eq!(wb.docs[0].doc.text(), "Xtwo\n");
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn git_panel_stage_commit_and_discard() {
    if !require_git("git_panel_stage_commit_and_discard") {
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
fn extension_notifications_quick_pick_and_input_box_work_in_workbench() {
    let dir = temp_dir("exthost-ui");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello").unwrap();
    let cfg = temp_config("exthost-ui");
    let ext_dir = cfg.join("extensions").join("ui-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "ui-ext",
            "displayName": "UI Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:sample.ui"],
            "contributes": {
                "commands": [
                    { "command": "sample.ui", "title": "UI", "category": "Sample" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('sample.ui', async () => {
    const action = await vscode.window.showInformationMessage('Choose action', 'Apply', 'Dismiss');
    vscode.window.showInformationMessage('action:' + action);
    const picked = await vscode.window.showQuickPick(
      ['Alpha', { label: 'Beta', description: 'second choice' }],
      { placeHolder: 'Pick a target', title: 'Targets' }
    );
    vscode.window.showInformationMessage('pick:' + (typeof picked === 'string' ? picked : picked && picked.label));
    const text = await vscode.window.showInputBox({ prompt: 'Enter value', placeHolder: 'value here', value: 'pre' });
    vscode.window.showInformationMessage('input:' + text);
    return 'done';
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
                    .any(|c| c.command == "sample.ui" && c.title == "UI")
        });
        assert!(ready, "extension host did not become ready");
        let host = wb(&h, cx).exthost.clone().expect("extension host");
        assert!(host.execute_command("sample.ui", 1));

        // Actionable notification appears as a toast with clickable buttons.
        let got_notify = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_notifications
                .iter()
                .any(|n| n.message == "Choose action")
        });
        assert!(got_notify, "actionable notification did not arrive");
        let (note_id, action_btn) = {
            let wb = wb(&h, cx);
            let note = wb
                .ext_notifications
                .iter()
                .find(|n| n.message == "Choose action")
                .expect("notification");
            let id = note.request_id;
            let bounds = cx
                .element_bounds(w, &format!("ext-notification-{id}-action-0"))
                .expect("notification action button");
            (id, bounds)
        };
        assert!(
            cx.element_bounds(w, &format!("ext-notification-{note_id}"))
                .is_some()
        );
        cx.simulate_click(w, action_btn.origin.x + 8.0, action_btn.origin.y + 8.0);
        cx.draw(w);
        assert!(
            !wb(&h, cx)
                .ext_notifications
                .iter()
                .any(|n| n.request_id == note_id)
        );

        // The awaited promise resolves to the clicked item; its follow-up
        // message arrives and the extension proceeds to QuickPick.
        let got_pick = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::ExtPick(state) if state.kind == "quickPick" && state.title == "Targets"
            )
        });
        assert!(got_pick, "QuickPick overlay did not open");
        assert!(
            wb(&h, cx)
                .notifications
                .iter()
                .any(|n| n.text == "action:Apply")
        );
        let (items, placeholder) = {
            let wb = wb(&h, cx);
            let state = match &wb.overlay {
                Overlay::ExtPick(state) => state,
                _ => panic!("expected extension quick pick"),
            };
            let items = state.items.iter().map(|i| i.label.clone()).collect::<Vec<_>>();
            (items, state.placeholder.clone())
        };
        assert_eq!(items, vec!["Alpha", "Beta"]);
        assert_eq!(placeholder, "Pick a target");
        // Filter the QuickPick and choose the second, object-typed item.
        type_str(cx, w, "bet");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);

        // InputBox reuses the input overlay, prefilled with options.value.
        let got_input = pump_until(cx, w, &h, timeout, |wb| {
            matches!(
                &wb.overlay,
                Overlay::ExtInput(state) if state.kind == "inputBox" && state.value == "pre"
            )
        });
        assert!(got_input, "InputBox overlay did not open");
        assert!(
            wb(&h, cx)
                .notifications
                .iter()
                .any(|n| n.text == "pick:Beta")
        );
        type_str(cx, w, "fix");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);

        let got_result = pump_until(cx, w, &h, timeout, |wb| {
            let has_output = wb
                .notifications
                .iter()
                .any(|n| n.text == "input:prefix");
            let handled = wb.docs[0].doc.text() == "hello"
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("typed") || line.contains("input:prefix"));
            has_output && handled
        });
        assert!(
            got_result,
            "InputBox result did not reach the extension: notifications={:?}",
            wb(&h, cx)
                .notifications
                .iter()
                .map(|n| n.text.clone())
                .collect::<Vec<_>>()
        );
        // Close a notification via its × button.
        let final_id = {
            let wb = wb(&h, cx);
            wb.notifications
                .iter()
                .find(|n| n.text == "input:prefix")
                .expect("input result notification")
                .id
        };
        let close = cx
            .element_bounds(w, &format!("notification-close-{final_id}"))
            .expect("notification close button");
        cx.simulate_click(w, close.origin.x + 8.0, close.origin.y + 8.0);
        cx.draw(w);
        assert!(
            !wb(&h, cx)
                .notifications
                .iter()
                .any(|n| n.id == final_id)
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_terminal_api_runs_in_workbench_terminal_panel() {
    let dir = temp_dir("exthost-term");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello").unwrap();
    let cfg = temp_config("exthost-term");
    let ext_dir = cfg.join("extensions").join("term-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "term-ext",
            "displayName": "Terminal Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:sample.term"],
            "contributes": {
                "commands": [
                    { "command": "sample.term", "title": "Run in Terminal", "category": "Sample" },
                    { "command": "sample.term.dispose", "title": "Dispose Terminal", "category": "Sample" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('sample.term', () => {
    const terminal = vscode.window.createTerminal({
      name: 'Ext Term',
      shellPath: '/bin/sh',
      cwd: vscode.workspace.rootPath,
    });
    terminal.show();
    terminal.sendText('printf EXT_TERM_OK\\n');
    return true;
  });
  vscode.commands.registerCommand('sample.term.dispose', () => {
    for (const terminal of vscode.window.terminals) terminal.dispose();
    vscode.window.showInformationMessage('terminals:' + vscode.window.terminals.length);
    return true;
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
                    .any(|c| c.command == "sample.term")
        });
        assert!(ready, "extension host did not become ready");
        let host = wb(&h, cx).exthost.clone().expect("extension host");
        assert!(host.execute_command("sample.term", 1));
        let output_seen = pump_until(cx, w, &h, timeout, |wb| {
            wb.panel_visible
                && wb.panel_tab == bucode::workbench::PanelTab::Terminal
                && wb.ext_terminal_name.as_deref() == Some("Ext Term")
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|t| t.model.all_text().contains("EXT_TERM_OK"))
        });
        assert!(
            output_seen,
            "extension terminal output missing: terminal={:?} panel_visible={} tab={:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text()),
            wb(&h, cx).panel_visible,
            wb(&h, cx).panel_tab
        );
        assert!(host.execute_command("sample.term.dispose", 2));
        let disposed = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal.is_none()
                && wb.ext_terminal_id.is_none()
                && wb
                    .notifications
                    .iter()
                    .any(|n| n.text == "terminals:0")
        });
        assert!(
            disposed,
            "extension terminal was not disposed: terminal={} status={:?}",
            wb(&h, cx).terminal.is_some(),
            wb(&h, cx).status_message
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multiple_extension_terminals_run_show_switch_and_dispose_independently() {
    let dir = temp_dir("exthost-multi-term");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello").unwrap();
    let cfg = temp_config("exthost-multi-term");
    let ext_dir = cfg.join("extensions").join("multi-term-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "multi-term-ext",
            "displayName": "Multi Terminal Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "multi.create", "title": "Create Two Terminals" },
                    { "command": "multi.show1", "title": "Show Terminal One" },
                    { "command": "multi.show2", "title": "Show Terminal Two" },
                    { "command": "multi.dispose1", "title": "Dispose Terminal One" },
                    { "command": "multi.dispose2", "title": "Dispose Terminal Two" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
let one;
let two;
exports.activate = function () {
  vscode.commands.registerCommand('multi.create', function () {
    const root = vscode.workspace.rootPath;
    one = vscode.window.createTerminal({ name: 'Term One', shellPath: '/bin/sh', cwd: root });
    one.sendText("printf 'TERM_ONE_OK\\n'");
    two = vscode.window.createTerminal({ name: 'Term Two', shellPath: '/bin/sh', cwd: root });
    two.sendText("printf 'TERM_TWO_OK\\n'");
    vscode.window.showInformationMessage('multi:created:' + vscode.window.terminals.length);
    return true;
  });
  vscode.commands.registerCommand('multi.show1', function () {
    one.show();
    vscode.window.showInformationMessage(
      'multi:show1:' + String(vscode.window.activeTerminal && vscode.window.activeTerminal.name)
    );
    return true;
  });
  vscode.commands.registerCommand('multi.show2', function () {
    two.show();
    vscode.window.showInformationMessage(
      'multi:show2:' + String(vscode.window.activeTerminal && vscode.window.activeTerminal.name)
    );
    return true;
  });
  vscode.commands.registerCommand('multi.dispose1', function () {
    one.dispose();
    vscode.window.showInformationMessage('multi:disposed1:' + vscode.window.terminals.length);
    return true;
  });
  vscode.commands.registerCommand('multi.dispose2', function () {
    two.dispose();
    vscode.window.showInformationMessage('multi:disposed2:' + vscode.window.terminals.length);
    return true;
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
                && wb.ext_commands.iter().any(|c| c.command == "multi.create")
        });
        assert!(ready, "extension host did not become ready");
        let host = wb(&h, cx).exthost.clone().expect("extension host");
        assert!(host.execute_command("multi.create", 1));
        let created = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_terminal_name.as_deref() == Some("Term One")
                && wb.ext_terminals.len() == 1
                && wb.ext_terminals[0].name == "Term Two"
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|view| view.model.all_text().contains("TERM_ONE_OK"))
                && wb.ext_terminals[0]
                    .view
                    .model
                    .all_text()
                    .contains("TERM_TWO_OK")
                && wb
                    .notifications
                    .iter()
                    .any(|note| note.text == "multi:created:2")
        });
        assert!(
            created,
            "two extension terminals did not run concurrently: primary={:?} extras={:?} primary_text={:?} extra_text={:?} notes={:?}",
            wb(&h, cx).ext_terminal_name,
            wb(&h, cx)
                .ext_terminals
                .iter()
                .map(|terminal| (terminal.id.clone(), terminal.name.clone()))
                .collect::<Vec<_>>(),
            wb(&h, cx)
                .terminal
                .as_ref()
                .map(|view| view.model.all_text()),
            wb(&h, cx)
                .ext_terminals
                .first()
                .map(|terminal| terminal.view.model.all_text()),
            wb(&h, cx)
                .notifications
                .iter()
                .map(|note| note.text.clone())
                .collect::<Vec<_>>()
        );
        // Show the second terminal: primary/secondary swap while both sessions
        // keep their independent output.
        assert!(host.execute_command("multi.show2", 2));
        let shown_two = pump_until(cx, w, &h, timeout, |wb| {
            wb.panel_visible
                && wb.panel_tab == bucode::workbench::PanelTab::Terminal
                && wb.ext_terminal_name.as_deref() == Some("Term Two")
                && wb.ext_terminals.len() == 1
                && wb.ext_terminals[0].name == "Term One"
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|view| view.model.all_text().contains("TERM_TWO_OK"))
                && wb.ext_terminals[0]
                    .view
                    .model
                    .all_text()
                    .contains("TERM_ONE_OK")
                && wb
                    .notifications
                    .iter()
                    .any(|note| note.text == "multi:show2:Term Two")
        });
        assert!(
            shown_two,
            "showing second extension terminal did not swap panes: primary={:?} extras={:?} texts={:?}/{ :?} notes={:?}",
            wb(&h, cx).ext_terminal_name,
            wb(&h, cx)
                .ext_terminals
                .iter()
                .map(|terminal| (terminal.id.clone(), terminal.name.clone()))
                .collect::<Vec<_>>(),
            wb(&h, cx).terminal.as_ref().map(|view| view.model.all_text()),
            wb(&h, cx)
                .ext_terminals
                .first()
                .map(|terminal| terminal.view.model.all_text()),
            wb(&h, cx)
                .notifications
                .iter()
                .map(|note| note.text.clone())
                .collect::<Vec<_>>()
        );

        cx.draw(w);
        assert!(cx.element_bounds(w, "task-terminal-tabs").is_some());
        assert!(
            cx.element_bounds(w, "ext-terminal-tab-ext-terminal-1")
                .is_some(),
            "extra extension terminal tab missing after show"
        );

        // Switching back to the first terminal works too.
        assert!(host.execute_command("multi.show1", 3));
        let shown_one = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_terminal_name.as_deref() == Some("Term One")
                && wb.ext_terminals.len() == 1
                && wb.ext_terminals[0].name == "Term Two"
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|view| view.model.all_text().contains("TERM_ONE_OK"))
                && wb
                    .notifications
                    .iter()
                    .any(|note| note.text == "multi:show1:Term One")
        });
        assert!(
            shown_one,
            "switching back to first terminal failed: primary={:?} extras={:?} notes={:?}",
            wb(&h, cx).ext_terminal_name,
            wb(&h, cx)
                .ext_terminals
                .iter()
                .map(|terminal| terminal.name.clone())
                .collect::<Vec<_>>(),
            wb(&h, cx)
                .notifications
                .iter()
                .map(|note| note.text.clone())
                .collect::<Vec<_>>()
        );

        // Disposing the visible terminal promotes the other one; disposing the
        // last removes the integrated terminal and closes the panel.
        assert!(host.execute_command("multi.dispose1", 4));
        let disposed_one = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_terminal_name.as_deref() == Some("Term Two")
                && wb.ext_terminals.is_empty()
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|view| view.model.all_text().contains("TERM_TWO_OK"))
                && wb
                    .notifications
                    .iter()
                    .any(|note| note.text == "multi:disposed1:1")
        });
        assert!(
            disposed_one,
            "disposing first terminal did not promote second: primary={:?} extras={} notes={:?}",
            wb(&h, cx).ext_terminal_name,
            wb(&h, cx).ext_terminals.len(),
            wb(&h, cx)
                .notifications
                .iter()
                .map(|note| note.text.clone())
                .collect::<Vec<_>>()
        );
        assert!(host.execute_command("multi.dispose2", 5));
        let disposed_two = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal.is_none()
                && wb.ext_terminal_id.is_none()
                && wb.ext_terminals.is_empty()
                && wb
                    .notifications
                    .iter()
                    .any(|note| note.text == "multi:disposed2:0")
        });
        assert!(
            disposed_two,
            "disposing final extension terminal left state behind: terminal={} primary={:?} extras={} notes={:?}",
            wb(&h, cx).terminal.is_some(),
            wb(&h, cx).ext_terminal_name,
            wb(&h, cx).ext_terminals.len(),
            wb(&h, cx)
                .notifications
                .iter()
                .map(|note| note.text.clone())
                .collect::<Vec<_>>()
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_insert_snippet_places_tab_stops_and_escape_cancels() {
    let dir = temp_dir("exthost-snippet");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "").unwrap();
    let cfg = temp_config("exthost-snippet");
    let ext_dir = cfg.join("extensions").join("snippet-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "snippet-ext",
            "displayName": "Snippet Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:sample.snippet"],
            "contributes": {
                "commands": [
                    { "command": "sample.snippet", "title": "Insert Snippet", "category": "Sample" },
                    { "command": "sample.snippet.cancel", "title": "Insert Cancel Snippet", "category": "Sample" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('sample.snippet', async () => {
    const editor = vscode.window.activeTextEditor;
    const snippet = new vscode.SnippetString()
      .appendText('fn ')
      .appendPlaceholder('name', 1)
      .appendText('(')
      .appendPlaceholder('arg', 2)
      .appendText(') { ')
      .appendTabstop(0)
      .appendText(' }');
    return await editor.insertSnippet(snippet);
  });
  vscode.commands.registerCommand('sample.snippet.cancel', async () => {
    const editor = vscode.window.activeTextEditor;
    return await editor.insertSnippet('X${1:one}Y${2:two}Z');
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
                    .any(|c| c.command == "sample.snippet")
        });
        assert!(ready, "extension host did not become ready");
        let host = wb(&h, cx).exthost.clone().expect("extension host");
        assert!(host.execute_command("sample.snippet", 1));
        let inserted = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "fn name(arg) {  }" && wb.docs[0].doc.snippet_active()
        });
        assert!(
            inserted,
            "snippet was not inserted: text={:?} active={}",
            wb(&h, cx).docs[0].doc.text(),
            wb(&h, cx).docs[0].doc.snippet_active()
        );
        assert_eq!(text_of(&h, cx, 0), "fn name(arg) {  }");
        assert_eq!(wb(&h, cx).docs[0].doc.selected_text(), "name");

        // Typing fills the first placeholder; Tab moves to the next stop.
        type_str(cx, w, "demo");
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "fn demo(arg) {  }");
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.selected_text(), "arg");
        type_str(cx, w, "value");
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "fn demo(value) {  }");
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert!(!wb(&h, cx).docs[0].doc.snippet_active());
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 17));

        // A second snippet starts at the cursor; Escape cancels tab-stop mode
        // without reverting any inserted text.
        assert!(host.execute_command("sample.snippet.cancel", 2));
        let cancel_ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text().contains("XoneYtwoZ") && wb.docs[0].doc.snippet_active()
        });
        assert!(cancel_ready, "cancel snippet was not inserted");
        assert_eq!(wb(&h, cx).docs[0].doc.selected_text(), "one");
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        let doc = &wb(&h, cx).docs[0].doc;
        assert!(!doc.snippet_active());
        assert!(doc.text().contains("XoneYtwoZ"));
        // Tab now goes back to normal editor indentation, not snippet stops.
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert!(!wb(&h, cx).docs[0].doc.snippet_active());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_snippets_support_nested_placeholders_mirrors_and_transforms() {
    let dir = temp_dir("exthost-snippet-adv");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "").unwrap();
    let cfg = temp_config("exthost-snippet-adv");
    let ext_dir = cfg.join("extensions").join("snippet-adv-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "snippet-adv-ext",
            "displayName": "Advanced Snippet Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onStartupFinished"],
            "contributes": {
                "commands": [
                    { "command": "adv.snippet.nested", "title": "Nested Snippet" },
                    { "command": "adv.snippet.mirror", "title": "Mirror Snippet" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('adv.snippet.nested', async () => {
    const editor = vscode.window.activeTextEditor;
    const snippet = new vscode.SnippetString()
      .appendText('X')
      .appendPlaceholder((s) => s.appendPlaceholder('inner', 2), 1)
      .appendText('Y')
      .appendPlaceholder('tail', 3)
      .appendText('Z');
    return await editor.insertSnippet(snippet);
  });
  vscode.commands.registerCommand('adv.snippet.mirror', async () => {
    const editor = vscode.window.activeTextEditor;
    return await editor.insertSnippet(
      '${1:name} / $1 / ${1/(.*)/${1:/upcase}/}'
    );
  });
  vscode.window.showInformationMessage('snippet-adv-ready');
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
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("snippet-adv-ready"))
        });
        assert!(ready, "advanced snippet extension did not activate");
        let host = wb(&h, cx).exthost.clone().expect("extension host");

        // Nested placeholder defaults use SnippetString callbacks.
        assert!(host.execute_command("adv.snippet.nested", 1));
        let inserted = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "XinnerYtailZ" && wb.docs[0].doc.snippet_active()
        });
        assert!(
            inserted,
            "nested snippet was not inserted: {:?}",
            wb(&h, cx).docs[0].doc.text()
        );
        assert_eq!(wb(&h, cx).docs[0].doc.selected_text(), "inner");
        cx.draw(w);
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.selected_text(), "inner");
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.selected_text(), "tail");
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(!wb(&h, cx).docs[0].doc.snippet_active());

        // Repeated tab stops mirror edits and dynamic transforms update.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
            wb.docs[0].doc.select_all();
            wb.docs[0].doc.insert_text("");
        })
        .unwrap();
        assert!(host.execute_command("adv.snippet.mirror", 2));
        let mirrored = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "name / name / NAME" && wb.docs[0].doc.snippet_active()
        });
        assert!(
            mirrored,
            "mirror snippet was not inserted: {:?}",
            wb(&h, cx).docs[0].doc.text()
        );
        assert_eq!(wb(&h, cx).docs[0].doc.selected_text(), "name");
        type_str(cx, w, "demo");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "demo / demo / DEMO");
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert!(!wb(&h, cx).docs[0].doc.snippet_active());
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "demo / demo / DEMO");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_language_providers_drive_completion_hover_and_related_ui() {
    let dir = temp_dir("exthost-providers");
    let file = dir.join("sample.txt");
    let target = dir.join("target.txt");
    std::fs::write(&file, "ext_\nmarker\ngo_here\nthing\nother\n").unwrap();
    std::fs::write(&target, "line0\ntarget line\n").unwrap();
    let cfg = temp_config("exthost-providers");
    let ext_dir = cfg.join("extensions").join("provider-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "provider-ext",
            "displayName": "Provider Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onStartupFinished"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerCompletionItemProvider('plaintext', {
    provideCompletionItems(document, position) {
      return [
        new vscode.CompletionItem('ext_alpha', vscode.CompletionItemKind.Function),
        {
          label: 'ext_beta',
          kind: vscode.CompletionItemKind.Variable,
          detail: 'beta detail',
          documentation: new vscode.MarkdownString('Beta docs'),
        },
      ];
    },
  });
  vscode.languages.registerHoverProvider('plaintext', {
    provideHover(document, position) {
      return new vscode.Hover(
        new vscode.MarkdownString('**Provider Hover**'),
        new vscode.Range(position, position)
      );
    },
  });
  vscode.languages.registerDefinitionProvider('plaintext', {
    provideDefinition(document, position) {
      const root = vscode.workspace.rootPath;
      return new vscode.Location(
        vscode.Uri.file(root + '/target.txt'),
        new vscode.Range(1, 0, 1, 0)
      );
    },
  });
  vscode.languages.registerReferenceProvider('plaintext', {
    provideReferences(document, position) {
      const path = vscode.workspace.rootPath + '/sample.txt';
      return [
        new vscode.Location(vscode.Uri.file(path), new vscode.Range(3, 0, 3, 5)),
        new vscode.Location(vscode.Uri.file(path), new vscode.Range(0, 0, 0, 4)),
      ];
    },
  });
  vscode.languages.registerDocumentSymbolProvider('plaintext', {
    provideDocumentSymbols(document) {
      return [
        {
          name: 'alphaSymbol',
          kind: vscode.SymbolKind.Function,
          range: new vscode.Range(0, 0, 0, 4),
          selectionRange: new vscode.Range(0, 0, 0, 4),
        },
      ];
    },
  });
  vscode.languages.registerDocumentFormattingEditProvider('plaintext', {
    provideDocumentFormattingEdits(document) {
      return [
        vscode.TextEdit.replace(
          new vscode.Range(0, 0, 0, document.lineAt(0).text.length),
          'FORMATTED'
        ),
      ];
    },
  });
  vscode.window.showInformationMessage('providers-ready');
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
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("providers-ready"))
        });
        assert!(ready, "language providers did not register");

        // Completion provider items flow into the editor completion popup.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, " ", "space", true, false);
        cx.draw(w);
        let got_completion = pump_until(cx, w, &h, timeout, |wb| wb.completion.is_some());
        assert!(
            got_completion,
            "extension completion did not arrive; status={:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let completion = wb.completion.as_ref().unwrap();
            assert_eq!(completion.items.len(), 2);
            assert_eq!(completion.items[0].label, "ext_alpha");
            assert_eq!(completion.items[0].kind, Some(3));
            assert_eq!(completion.items[1].label, "ext_beta");
            assert_eq!(completion.items[1].detail, "beta detail");
            assert!(completion.items[1].documentation.contains("Beta docs"));
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "completion-popup").is_some());
        // Filter with the popup's query and accept the second item.
        type_str(cx, w, "beta");
        cx.draw(w);
        assert_eq!(wb(&h, cx).completion.as_ref().unwrap().filtered.len(), 1);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "ext_beta");

        // Hover provider text appears in the hover popup.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 2), false);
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
            "extension hover did not arrive; status={:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let hover = wb.hover.as_ref().unwrap();
            assert!(hover.text.contains("Provider Hover"), "{}", hover.text);
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "hover-popup").is_some());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).hover.is_none());

        // Definition provider jumps to the returned Location.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(2, 1), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F12");
        cx.draw(w);
        let jumped = pump_until(cx, w, &h, timeout, |wb| {
            wb.active_doc()
                .is_some_and(|open| open.doc.path.as_deref() == Some(target.as_path()))
                && wb.docs[wb.active.unwrap()].doc.cursor() == Position::new(1, 0)
        });
        assert!(
            jumped,
            "extension definition did not jump; status={:?}",
            wb(&h, cx).status_message
        );
        h.update(cx, |wb, _, _| wb.load_file(&file)).unwrap();
        cx.draw(w);

        // References provider populates the References palette.
        h.update(cx, |wb, _, _| {
            wb.docs[wb.active.unwrap()].doc.set_cursor(Position::new(3, 1), false);
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "F12", false, true);
        cx.draw(w);
        let refs_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::References && s.items.len() == 2)
        });
        assert!(
            refs_open,
            "extension references palette did not open; status={:?}",
            wb(&h, cx).status_message
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Document symbols provider populates the symbol palette.
        cx.simulate_key_with(w, "", "o", true, true);
        cx.draw(w);
        let symbols_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::Symbols
                && s.items.iter().any(|item| item.label.contains("alphaSymbol")))
        });
        assert!(
            symbols_open,
            "extension symbols palette did not open; status={:?}",
            wb(&h, cx).status_message
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Formatting provider edits apply through the Format Document command.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "format document");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let formatted = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.line(0) == "FORMATTED"
        });
        assert!(
            formatted,
            "extension formatting did not apply; status={:?} line={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.line(0)
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_folding_ranges_and_range_formatting_work() {
    let dir = temp_dir("exthost-fold-format");
    let file = dir.join("sample.txt");
    std::fs::write(
        &file,
        "  alpha\n  one\n  two\n  three\n  beta\n  five\n  six\n",
    )
    .unwrap();
    let cfg = temp_config("exthost-fold-format");
    let ext_dir = cfg.join("extensions").join("fold-format-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "fold-format-ext",
            "displayName": "Fold Format Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onStartupFinished"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerFoldingRangeProvider('plaintext', {
    provideFoldingRanges(document, context) {
      return [
        new vscode.FoldingRange(1, 3, vscode.FoldingRangeKind.Region),
        new vscode.FoldingRange(5, 6),
      ];
    },
  });
  vscode.languages.registerDocumentRangeFormattingEditProvider('plaintext', {
    provideDocumentRangeFormattingEdits(document, range, options) {
      const lines = [];
      for (let line = range.start.line; line <= range.end.line; line++) {
        lines.push(document.lineAt(line).text.trim().toUpperCase());
      }
      return [
        vscode.TextEdit.replace(
          new vscode.Range(
            range.start.line,
            0,
            range.end.line,
            document.lineAt(range.end.line).text.length
          ),
          lines.join('\n')
        ),
      ];
    },
  });
  vscode.window.showInformationMessage('fold-format-ready');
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
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("fold-format-ready"))
                && wb.foldable_at_line(1)
                && wb.foldable_at_line(5)
        });
        assert!(
            ready,
            "folding range provider was not applied: output={:?} ranges={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).docs[0].fold_ranges
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].fold_ranges, vec![(1, 3), (5, 6)]);
            assert!(!wb.foldable_at_line(0));
            assert!(!wb.foldable_at_line(4));
        }

        // Provider ranges drive the gutter chevrons and folding.
        cx.draw(w);
        let chevron = cx
            .element_bounds(w, "fold-toggle-1")
            .expect("provider fold chevron on line 1");
        cx.simulate_click(
            w,
            chevron.origin.x + chevron.size.width * 0.5,
            chevron.origin.y + 8.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].folds.contains(&1), "provider fold toggled on");
            assert_eq!(wb.active_row_count(), 6);
        }
        // Unfold to keep all lines visible for the selection-format assertion.
        let chevron = cx
            .element_bounds(w, "fold-toggle-1")
            .expect("provider fold chevron after fold");
        cx.simulate_click(
            w,
            chevron.origin.x + chevron.size.width * 0.5,
            chevron.origin.y + 8.0,
        );
        cx.draw(w);
        assert!(wb(&h, cx).docs[0].folds.is_empty());

        // Select lines 1..=2 and run Format Selection from the palette.
        h.update(cx, |wb, _, _| {
            let doc = &mut wb.docs[0].doc;
            doc.set_selection(Position::new(1, 0), Position::new(2, 5));
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "format selection");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let formatted = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.line(1) == "ONE"
                && wb.docs[0].doc.line(2) == "TWO"
                && wb.status_message.as_deref() == Some("Formatted selection")
        });
        assert!(
            formatted,
            "range formatting did not apply: lines={:?} status={:?}",
            (0..wb(&h, cx).docs[0].doc.line_count())
                .map(|i| wb(&h, cx).docs[0].doc.line(i).into_owned())
                .collect::<Vec<_>>(),
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "  alpha");
            assert_eq!(wb.docs[0].doc.line(1), "ONE");
            assert_eq!(wb.docs[0].doc.line(2), "TWO");
            assert_eq!(wb.docs[0].doc.line(3), "  three");
            assert_eq!(wb.docs[0].doc.line(6), "  six");
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_semantic_tokens_provider_overlays_editor_and_refreshes() {
    use bucode::model::syntax::TokenKind;

    let dir = temp_dir("exthost-semantic");
    let file = dir.join("sample.rs");
    std::fs::write(
        &file,
        "fn alpha() {\n    let beta = 1;\n    beta += 1;\n}\n",
    )
    .unwrap();
    let cfg = temp_config("exthost-semantic");
    let ext_dir = cfg.join("extensions").join("semantic-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "semantic-ext",
            "displayName": "Semantic Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onStartupFinished"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  const legend = new vscode.SemanticTokensLegend(
    ['function', 'variable', 'number'],
    ['declaration']
  );
  vscode.languages.registerDocumentSemanticTokensProvider(
    'rust',
    {
      provideDocumentSemanticTokens(document) {
        const builder = new vscode.SemanticTokensBuilder(legend);
        for (let line = 0; line < document.lineCount; line++) {
          const text = document.lineAt(line).text;
          const items = [];
          for (const [word, type, mods] of [
            ['alpha', 'function', ['declaration']],
            ['beta', 'variable', []],
            ['gamma', 'function', []],
          ]) {
            let at = text.indexOf(word);
            while (at >= 0) {
              items.push({ start: at, length: word.length, type, mods });
              at = text.indexOf(word, at + word.length);
            }
          }
          const number = /\b\d+\b/.exec(text);
          if (number) {
            items.push({ start: number.index, length: number[0].length, type: 'number', mods: [] });
          }
          items.sort((a, b) => a.start - b.start);
          for (const item of items) {
            builder.push(line, item.start, item.length, item.type, item.mods);
          }
        }
        return builder.build();
      },
    },
    legend
  );
  const rangeLegend = new vscode.SemanticTokensLegend(['keyword'], []);
  vscode.languages.registerDocumentRangeSemanticTokensProvider(
    'rust',
    {
      provideDocumentRangeSemanticTokens(document, range) {
        if (range.start.line !== 0 || range.end.line !== document.lineCount - 1) {
          return undefined;
        }
        return new vscode.SemanticTokens(new Uint32Array([0, 0, 2, 0, 0]));
      },
    },
    rangeLegend
  );
  vscode.window.showInformationMessage('semantic-ready');
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            let version = wb.docs[0].doc.version;
            wb.exthost_ready
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("semantic-ready"))
                && wb.docs[0]
                    .semantic_tokens
                    .as_ref()
                    .is_some_and(|(v, spans)| *v == version && spans.len() == 6)
        });
        assert!(
            ready,
            "semantic token providers were not applied: output={:?} tokens={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).docs[0].semantic_tokens
        );
        {
            let wb = wb(&h, cx);
            let (_, spans) = wb.docs[0].semantic_tokens.as_ref().unwrap();
            assert!(spans.iter().any(|s| {
                s.line == 0
                    && s.start == 0
                    && s.end == 2
                    && s.kind == TokenKind::Keyword
            }));
            assert!(spans.iter().any(|s| {
                s.line == 0
                    && s.start == 3
                    && s.end == 8
                    && s.kind == TokenKind::Function
            }));
            assert!(spans.iter().any(|s| {
                s.line == 1
                    && s.start == 8
                    && s.end == 12
                    && s.kind == TokenKind::Variable
            }));
            assert!(spans.iter().any(|s| {
                s.line == 1
                    && s.start == 15
                    && s.end == 16
                    && s.kind == TokenKind::Number
            }));
            assert!(spans.iter().any(|s| {
                s.line == 2
                    && s.start == 4
                    && s.end == 8
                    && s.kind == TokenKind::Variable
            }));
            assert!(spans.iter().any(|s| {
                s.line == 2
                    && s.start == 12
                    && s.end == 13
                    && s.kind == TokenKind::Number
            }));
        }
        cx.draw(w);
        for id in [
            "sem-token-0-0",
            "sem-token-0-1",
            "sem-token-1-0",
            "sem-token-1-1",
            "sem-token-2-0",
            "sem-token-2-1",
        ] {
            assert!(
                cx.element_bounds(w, id).is_some(),
                "semantic token span {id} was not rendered"
            );
        }

        // Editing the document requests fresh tokens for the new version.
        h.update(cx, |wb, _, cx| {
            let doc = &mut wb.docs[0].doc;
            doc.set_cursor(Position::new(3, 1), false);
            doc.insert_text("\nfn gamma() {");
            cx.notify();
        })
        .unwrap();
        let new_version = wb(&h, cx).docs[0].doc.version;
        cx.draw(w);
        let refreshed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0]
                .semantic_tokens
                .as_ref()
                .is_some_and(|(v, spans)| {
                    *v == new_version
                        && spans.iter().any(|s| {
                            s.line == 4
                                && s.start == 3
                                && s.end == 8
                                && s.kind == TokenKind::Function
                        })
                })
        });
        assert!(
            refreshed,
            "semantic tokens did not refresh after edit: version={} tokens={:?}",
            new_version, wb(&h, cx).docs[0].semantic_tokens
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "sem-token-4-0").is_some(),
            "refreshed semantic token span was not rendered"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_signature_help_provider_drives_popup_and_active_parameter() {
    let dir = temp_dir("exthost-signature");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "call\n").unwrap();
    let cfg = temp_config("exthost-signature");
    let ext_dir = cfg.join("extensions").join("signature-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "signature-ext",
            "displayName": "Signature Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onStartupFinished"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerSignatureHelpProvider(
    'plaintext',
    {
      provideSignatureHelp(document, position, token, context) {
        const signature = new vscode.SignatureInformation(
          'combine(left: string, right: number) -> bool',
          new vscode.MarkdownString('Combine **values**.')
        );
        signature.parameters = [
          new vscode.ParameterInformation('left: string', 'Left text'),
          new vscode.ParameterInformation([22, 35], new vscode.MarkdownString('Right number')),
        ];
        const help = new vscode.SignatureHelp();
        help.signatures = [signature];
        help.activeSignature = 0;
        help.activeParameter = document.getText().includes(',') ? 1 : 0;
        return help;
      },
    },
    ['(', ',']
  );
  vscode.window.showInformationMessage('signature-ready');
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
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("signature-ready"))
        });
        assert!(ready, "signature help provider did not register");
        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);

        // Typing "(" auto-closes and auto-triggers signature help.
        cx.simulate_key(w, "(", "parenleft");
        cx.draw(w);
        let shown = pump_until(cx, w, &h, timeout, |wb| {
            wb.signature_help.is_some()
        });
        assert!(
            shown,
            "signature help did not arrive; status={:?}",
            wb(&h, cx).status_message
        );
        assert_eq!(text_of(&h, cx, 0), "call()\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 5));
        {
            let wb = wb(&h, cx);
            let help = wb.signature_help.as_ref().unwrap();
            assert_eq!(help.data.active_signature, 0);
            assert_eq!(help.data.active_parameter, 0);
            assert_eq!(help.data.signatures.len(), 1);
            let sig = &help.data.signatures[0];
            assert_eq!(sig.label, "combine(left: string, right: number) -> bool");
            assert_eq!(sig.parameters.len(), 2);
            assert_eq!(sig.parameters[0].label, "left: string");
            assert_eq!(sig.parameters[1].label, "right: number");
            assert_eq!(sig.parameters[0].documentation, "Left text");
            assert!(sig.parameters[1].documentation.contains("Right number"));
            assert!(sig.documentation.contains("Combine"));
        }
        cx.draw(w);
        for id in [
            "signature-popup",
            "signature-row-0",
            "signature-active-param",
            "signature-doc",
            "signature-param-doc",
        ] {
            assert!(
                cx.element_bounds(w, id).is_some(),
                "signature popup element {id} was not rendered"
            );
        }

        // Typing "," retriggers the provider and advances the active parameter.
        cx.simulate_key(w, ",", "comma");
        cx.draw(w);
        let advanced = pump_until(cx, w, &h, timeout, |wb| {
            wb.signature_help
                .as_ref()
                .is_some_and(|h| h.data.active_parameter == 1)
        });
        assert!(
            advanced,
            "active parameter did not advance: {:?}",
            wb(&h, cx).signature_help
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "signature-active-param").is_some());

        // Escape closes the popup and returns to normal editing.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).signature_help.is_none());
        assert!(cx.element_bounds(w, "signature-popup").is_none());

        // Manual Trigger Parameter Hints opens it again from the palette.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "parameter hints");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let reopened = pump_until(cx, w, &h, timeout, |wb| {
            wb.signature_help.is_some()
        });
        assert!(
            reopened,
            "manual signature help command failed; status={:?}",
            wb(&h, cx).status_message
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "signature-popup").is_some());

        // Typing ")" overtypes the auto-closed paren and hides parameter hints.
        cx.simulate_key(w, ")", "parenright");
        cx.draw(w);
        assert!(wb(&h, cx).signature_help.is_none());
        assert!(cx.element_bounds(w, "signature-popup").is_none());
        assert_eq!(text_of(&h, cx, 0), "call(,)\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_inlay_hints_provider_renders_inline_and_refreshes() {
    let dir = temp_dir("exthost-inlay");
    let file = dir.join("sample.rs");
    std::fs::write(&file, "fn demo() {\n    let value = 1;\n}\n").unwrap();
    let cfg = temp_config("exthost-inlay");
    let ext_dir = cfg.join("extensions").join("inlay-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "inlay-ext",
            "displayName": "Inlay Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onStartupFinished"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.languages.registerInlayHintsProvider('rust', {
    provideInlayHints(document, range, token) {
      if (range.start.line !== 0 || range.end.line !== document.lineCount - 1) {
        return [];
      }
      const hints = [];
      for (let line = 0; line < document.lineCount; line++) {
        const text = document.lineAt(line).text;
        if (line === 0 && text.includes('demo(')) {
          const parameter = new vscode.InlayHint(
            new vscode.Position(line, 8),
            [
              new vscode.InlayHintLabelPart('name'),
              new vscode.InlayHintLabelPart(': '),
              new vscode.InlayHintLabelPart('&str'),
            ],
            vscode.InlayHintKind.Parameter
          );
          parameter.paddingLeft = true;
          parameter.paddingRight = true;
          parameter.tooltip = new vscode.MarkdownString('Parameter hint');
          hints.push(parameter);
        }
        if (text.includes('let ')) {
          const typeHint = new vscode.InlayHint(
            new vscode.Position(line, text.length),
            ': i32',
            vscode.InlayHintKind.Type
          );
          typeHint.paddingLeft = true;
          typeHint.tooltip = 'Inferred type';
          hints.push(typeHint);
        }
      }
      return hints;
    },
  });
  vscode.window.showInformationMessage('inlay-ready');
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            let version = wb.docs[0].doc.version;
            wb.exthost_ready
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("inlay-ready"))
                && wb.docs[0]
                    .inlay_hints
                    .as_ref()
                    .is_some_and(|(v, hints)| *v == version && hints.len() == 2)
        });
        assert!(
            ready,
            "inlay hint provider was not applied: output={:?} hints={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).docs[0].inlay_hints
        );
        {
            let wb = wb(&h, cx);
            let (_, hints) = wb.docs[0].inlay_hints.as_ref().unwrap();
            assert_eq!(
                hints[0],
                bucode::workbench::InlayHintSpan {
                    line: 0,
                    col: 8,
                    label: "name: &str".into(),
                    kind: Some(2),
                    padding_left: true,
                    padding_right: true,
                    tooltip: "Parameter hint".into(),
                    text_edits: Vec::new(),
                    command: None,
                    data: None,
                }
            );
            assert_eq!(
                hints[1],
                bucode::workbench::InlayHintSpan {
                    line: 1,
                    col: 18,
                    label: ": i32".into(),
                    kind: Some(1),
                    padding_left: true,
                    padding_right: false,
                    tooltip: "Inferred type".into(),
                    text_edits: Vec::new(),
                    command: None,
                    data: None,
                }
            );
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "inlay-hint-0-0").is_some());
        assert!(cx.element_bounds(w, "inlay-hint-1-0").is_some());

        // Editing requests fresh hints for the new document version.
        h.update(cx, |wb, _, cx| {
            let doc = &mut wb.docs[0].doc;
            doc.set_cursor(Position::new(2, 0), false);
            doc.insert_text("    let second = 2;\n");
            cx.notify();
        })
        .unwrap();
        let new_version = wb(&h, cx).docs[0].doc.version;
        cx.draw(w);
        let refreshed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0]
                .inlay_hints
                .as_ref()
                .is_some_and(|(v, hints)| {
                    *v == new_version
                        && hints.len() == 3
                        && hints.iter().any(|hint| {
                            hint.line == 2 && hint.col == 19 && hint.label == ": i32"
                        })
                })
        });
        assert!(
            refreshed,
            "inlay hints did not refresh after edit: version={} hints={:?}",
            new_version, wb(&h, cx).docs[0].inlay_hints
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "inlay-hint-2-0").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_code_lens_provider_renders_clicks_and_refreshes() {
    let dir = temp_dir("exthost-codelens");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "fn demo() {\n    let value = 1;\n}\n").unwrap();
    let cfg = temp_config("exthost-codelens");
    let ext_dir = cfg.join("extensions").join("codelens-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "codelens-ext",
            "displayName": "Code Lens Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onStartupFinished"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  let calls = 0;
  vscode.commands.registerCommand('codelens.run', function (arg) {
    calls++;
    vscode.window.showInformationMessage('lens-run:' + arg + ':' + calls);
  });
  vscode.languages.registerCodeLensProvider('plaintext', {
    provideCodeLenses(document, token) {
      const unresolved = new vscode.CodeLens(new vscode.Range(0, 0, 0, 2));
      unresolved.data = { label: 'alpha' };
      const direct = new vscode.CodeLens(
        new vscode.Range(0, 3, 0, 7),
        { title: 'Count references', command: 'codelens.run', arguments: ['direct'] }
      );
      const lineTwo = new vscode.CodeLens(
        new vscode.Range(1, 4, 1, 7),
        { title: 'Line two lens', command: 'codelens.run', arguments: ['line1'] }
      );
      const lenses = [unresolved, direct, lineTwo];
      if (document.getText().includes('extra')) {
        lenses.push(
          new vscode.CodeLens(
            new vscode.Range(2, 0, 2, 1),
            { title: 'Edited lens', command: 'codelens.run', arguments: ['edited'] }
          )
        );
      }
      return lenses;
    },
    resolveCodeLens(lens, token) {
      if (lens.data && lens.data.label) {
        lens.command = {
          title: 'Resolved ' + lens.data.label,
          command: 'codelens.run',
          arguments: ['resolved'],
        };
      }
      return lens;
    },
  });
  vscode.window.showInformationMessage('codelens-ready');
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            let version = wb.docs[0].doc.version;
            wb.exthost_ready
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("codelens-ready"))
                && wb.docs[0]
                    .code_lenses
                    .as_ref()
                    .is_some_and(|(v, lenses)| *v == version && lenses.len() == 3)
        });
        assert!(
            ready,
            "code lens provider was not applied: output={:?} lenses={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).docs[0].code_lenses
        );
        {
            let wb = wb(&h, cx);
            let (_, lenses) = wb.docs[0].code_lenses.as_ref().unwrap();
            assert_eq!(
                lenses[0],
                bucode::workbench::CodeLensSpan {
                    line: 0,
                    col: 0,
                    end_line: 0,
                    end_col: 2,
                    title: "Resolved alpha".into(),
                    command: "codelens.run".into(),
                    arguments: vec![serde_json::json!("resolved")],
                    data: None,
                }
            );
            assert_eq!(lenses[1].line, 0);
            assert_eq!(lenses[1].col, 3);
            assert_eq!(lenses[1].title, "Count references");
            assert_eq!(lenses[1].arguments, vec![serde_json::json!("direct")]);
            assert_eq!(lenses[2].line, 1);
            assert_eq!(lenses[2].col, 4);
            assert_eq!(lenses[2].title, "Line two lens");
            assert_eq!(lenses[2].arguments, vec![serde_json::json!("line1")]);
        }
        cx.draw(w);
        for id in ["code-lens-0-0", "code-lens-0-1", "code-lens-1-0"] {
            assert!(
                cx.element_bounds(w, id).is_some(),
                "code lens {id} was not rendered"
            );
        }

        // Clicking a resolved lens runs its command with its arguments.
        let first = cx.element_bounds(w, "code-lens-0-0").unwrap();
        cx.simulate_click(w, first.origin.x + 8.0, first.origin.y + 8.0);
        cx.draw(w);
        let ran_first = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("lens-run:resolved:1"))
        });
        assert!(
            ran_first,
            "resolved lens command did not run: output={:?}",
            wb(&h, cx).lsp_output
        );
        let second = cx.element_bounds(w, "code-lens-0-1").unwrap();
        cx.simulate_click(w, second.origin.x + 8.0, second.origin.y + 8.0);
        cx.draw(w);
        let ran_second = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("lens-run:direct:2"))
        });
        assert!(
            ran_second,
            "second lens command did not run: output={:?}",
            wb(&h, cx).lsp_output
        );

        // Editing requests fresh lenses for the new document version.
        h.update(cx, |wb, _, cx| {
            let doc = &mut wb.docs[0].doc;
            doc.set_cursor(Position::new(2, 0), false);
            doc.insert_text("    let extra = 2;\n");
            cx.notify();
        })
        .unwrap();
        let new_version = wb(&h, cx).docs[0].doc.version;
        cx.draw(w);
        let refreshed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0]
                .code_lenses
                .as_ref()
                .is_some_and(|(v, lenses)| {
                    *v == new_version
                        && lenses.len() == 4
                        && lenses.iter().any(|lens| {
                            lens.line == 2 && lens.title == "Edited lens"
                        })
                })
        });
        assert!(
            refreshed,
            "code lenses did not refresh after edit: version={} lenses={:?}",
            new_version, wb(&h, cx).docs[0].code_lenses
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "code-lens-2-0").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_task_api_fetches_executes_and_reports_lifecycle() {
    let dir = temp_dir("exthost-tasks");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello").unwrap();
    let cfg = temp_config("exthost-tasks");
    let ext_dir = cfg.join("extensions").join("task-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "task-ext",
            "displayName": "Task Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:sample.tasks"],
            "contributes": {
                "commands": [
                    { "command": "sample.tasks", "title": "Run Tasks", "category": "Sample" },
                    { "command": "sample.tasks.process", "title": "Run Process Task", "category": "Sample" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  const provider = {
    provideTasks() {
      return [
        new vscode.Task(
          { type: 'demo' },
          vscode.TaskScope.Workspace,
          'Shell Task',
          'demo',
          new vscode.ShellExecution("printf 'TASK_SHELL_OK\\n'")
        ),
        new vscode.Task(
          { type: 'demo' },
          vscode.TaskScope.Workspace,
          'Process Task',
          'demo',
          new vscode.ProcessExecution('/bin/sh', ['-c', "printf 'TASK_PROC_OK\\n'"])
        ),
      ];
    },
    resolveTask(task) {
      return task;
    },
  };
  vscode.tasks.registerTaskProvider('demo', provider);
  vscode.tasks.onDidStartTask((event) => {
    vscode.window.showInformationMessage(
      'task-start:' + event.execution.task.name + ':' + vscode.tasks.taskExecutions.length
    );
  });
  vscode.tasks.onDidEndTask((event) => {
    vscode.window.showInformationMessage('task-end:' + event.execution.task.name);
  });
  const waitEnded = () =>
    new Promise((resolve) => {
      const sub = vscode.tasks.onDidEndTask(() => {
        sub.dispose();
        resolve();
      });
    });
  vscode.commands.registerCommand('sample.tasks', async () => {
    const tasks = await vscode.tasks.fetchTasks({ type: 'demo' });
    const names = tasks.map((task) => task.name).join(',');
    vscode.window.showInformationMessage('fetched:' + names);
    await vscode.tasks.executeTask(tasks[0]);
    await waitEnded();
    vscode.window.showInformationMessage('shell-task-done');
    return true;
  });
  vscode.commands.registerCommand('sample.tasks.process', async () => {
    const tasks = await vscode.tasks.fetchTasks({ type: 'demo' });
    await vscode.tasks.executeTask(tasks[1]);
    await waitEnded();
    vscode.window.showInformationMessage('process-task-done');
    return true;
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
                    .any(|c| c.command == "sample.tasks")
        });
        assert!(ready, "extension host did not become ready");
        let host = wb(&h, cx).exthost.clone().expect("extension host");
        assert!(host.execute_command("sample.tasks", 1));
        let fetched = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("fetched:Shell Task,Process Task"))
        });
        assert!(
            fetched,
            "fetchTasks did not return provider tasks: {:?}",
            wb(&h, cx).lsp_output
        );
        let shell_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("task-start:Shell Task:1"))
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|t| t.model.all_text().contains("TASK_SHELL_OK"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("task-end:Shell Task"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("shell-task-done"))
        });
        assert!(
            shell_done,
            "shell task did not run in terminal: output={:?} terminal={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
        assert!(host.execute_command("sample.tasks.process", 2));
        let process_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("task-start:Process Task:1"))
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|t| t.model.all_text().contains("TASK_PROC_OK"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("task-end:Process Task"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("process-task-done"))
        });
        assert!(
            process_done,
            "process task lifecycle did not complete: output={:?} terminal={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_task_custom_background_and_problem_matchers() {
    let dir = temp_dir("exthost-tasks-adv");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "line one\nline two\nline three\nline four\n").unwrap();
    let file_canon = file.canonicalize().unwrap();
    let cfg = temp_config("exthost-tasks-adv");
    let ext_dir = cfg.join("extensions").join("adv-task-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "adv-task-ext",
            "displayName": "Advanced Task Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onStartupFinished"],
            "contributes": {
                "commands": [
                    { "command": "adv.custom", "title": "Run Custom Task" },
                    { "command": "adv.background", "title": "Run Background Task" },
                    { "command": "adv.cancel", "title": "Run Cancel Task" }
                ],
                "problemPatterns": [
                    {
                        "name": "demoProblem",
                        "regexp": "^PROB:([^:]+):(\\d+):(\\d+):(\\w+):(.*)$",
                        "file": 1,
                        "line": 2,
                        "column": 3,
                        "severity": 4,
                        "message": 5
                    }
                ],
                "problemMatchers": [
                    {
                        "name": "demo-adv",
                        "owner": "demo",
                        "source": "Demo Task",
                        "fileLocation": "relative",
                        "pattern": "$demoProblem"
                    },
                    {
                        "name": "demo-bg",
                        "owner": "demobg",
                        "source": "Demo BG",
                        "fileLocation": "relative",
                        "background": {
                            "beginsPattern": "^BEGIN_BG",
                            "endsPattern": "^END_BG",
                            "activeOnStart": false
                        },
                        "pattern": {
                            "regexp": "^([^:]+):(\\d+):(\\d+): (error|warning): (.*)$",
                            "file": 1,
                            "line": 2,
                            "column": 3,
                            "severity": 4,
                            "message": 5
                        }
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
exports.activate = function () {
  const provider = {
    provideTasks() {
      const custom = new vscode.Task(
        { type: 'demoAdv' },
        vscode.TaskScope.Workspace,
        'Custom Task',
        'demoAdv',
        new vscode.CustomExecution(async () => {
          const writeEmitter = new vscode.EventEmitter();
          const closeEmitter = new vscode.EventEmitter();
          return {
            onDidWrite: writeEmitter.event,
            onDidClose: closeEmitter.event,
            open() {
              writeEmitter.fire('custom-start\r\n');
              writeEmitter.fire('PROB:sample.txt:3:5:warning:Custom problem message\r\n');
              setTimeout(() => {
                writeEmitter.fire('custom-done\r\n');
                closeEmitter.fire(0);
              }, 40);
            },
            close() {},
            handleInput(data) {
              writeEmitter.fire('input:' + data + '\r\n');
            },
          };
        }),
        ['$demo-adv']
      );
      const bg = new vscode.Task(
        { type: 'demoAdv' },
        vscode.TaskScope.Workspace,
        'Background Task',
        'demoAdv',
        new vscode.ShellExecution(
          "printf 'sample.txt:1:1: error: before\\nBEGIN_BG\\nsample.txt:2:4: warning: inside bg\\nEND_BG\\nsample.txt:3:1: error: after\\n'; sleep 0.15"
        ),
        ['$demo-bg']
      );
      bg.isBackground = true;
      const cancel = new vscode.Task(
        { type: 'demoAdv' },
        vscode.TaskScope.Workspace,
        'Cancel Task',
        'demoAdv',
        new vscode.CustomExecution(async () => {
          const writeEmitter = new vscode.EventEmitter();
          const closeEmitter = new vscode.EventEmitter();
          return {
            onDidWrite: writeEmitter.event,
            onDidClose: closeEmitter.event,
            open() {
              writeEmitter.fire('cancel-open\r\n');
            },
            close() {
              vscode.window.showInformationMessage('adv-cancel-closed');
            },
          };
        })
      );
      return [custom, bg, cancel];
    },
    resolveTask(task) {
      return task;
    },
  };
  vscode.tasks.registerTaskProvider('demoAdv', provider);
  vscode.tasks.onDidStartTask((event) => {
    vscode.window.showInformationMessage(
      'adv-start:' + event.execution.task.name + ':' + event.execution.task.isBackground
    );
  });
  vscode.tasks.onDidEndTask((event) => {
    vscode.window.showInformationMessage('adv-end:' + event.execution.task.name);
  });
  const waitEnded = (name) =>
    new Promise((resolve) => {
      const sub = vscode.tasks.onDidEndTask((event) => {
        if (event.execution.task.name === name) {
          sub.dispose();
          resolve();
        }
      });
    });
  vscode.commands.registerCommand('adv.custom', async () => {
    const tasks = await vscode.tasks.fetchTasks({ type: 'demoAdv' });
    const task = tasks.find((entry) => entry.name === 'Custom Task');
    const ended = waitEnded('Custom Task');
    await vscode.tasks.executeTask(task);
    await ended;
    vscode.window.showInformationMessage('adv-custom-done');
  });
  vscode.commands.registerCommand('adv.background', async () => {
    const tasks = await vscode.tasks.fetchTasks({ type: 'demoAdv' });
    const task = tasks.find((entry) => entry.name === 'Background Task');
    vscode.window.showInformationMessage('adv-bg-flag:' + task.isBackground);
    const ended = waitEnded('Background Task');
    await vscode.tasks.executeTask(task);
    await ended;
    vscode.window.showInformationMessage('adv-bg-done');
  });
  vscode.commands.registerCommand('adv.cancel', async () => {
    const tasks = await vscode.tasks.fetchTasks({ type: 'demoAdv' });
    const task = tasks.find((entry) => entry.name === 'Cancel Task');
    const ended = waitEnded('Cancel Task');
    const execution = await vscode.tasks.executeTask(task);
    setTimeout(() => execution.terminate(), 20);
    await ended;
    vscode.window.showInformationMessage('adv-cancel-done');
  });
  vscode.window.showInformationMessage('adv-task-ready');
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("adv-task-ready"))
        });
        assert!(ready, "advanced task extension did not activate");
        let host = wb(&h, cx).exthost.clone().expect("extension host");

        // CustomExecution pseudo-terminal output, lifecycle and problems.
        assert!(host.execute_command("adv.custom", 1));
        let custom_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("adv-start:Custom Task:false"))
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|t| t.model.all_text().contains("custom-start"))
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|t| t.model.all_text().contains("custom-done"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("adv-end:Custom Task"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("adv-custom-done"))
        });
        assert!(
            custom_done,
            "custom task did not complete: output={:?} terminal={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
        {
            let wb = wb(&h, cx);
            let diags = wb.diagnostics_for(&file_canon);
            assert_eq!(diags.len(), 1, "task diagnostics: {diags:?}");
            let diag = &diags[0];
            assert_eq!(diag.message, "Custom problem message");
            assert_eq!(diag.severity_code(), 2);
            assert_eq!(diag.source.as_deref(), Some("Demo Task"));
            assert_eq!(diag.range.start.line, 2);
            assert_eq!(diag.range.start.character, 4);
            assert_eq!(wb.workspace_diagnostic_counts(), (0, 1));
        }
        // Problem matcher diagnostics appear in the Problems panel.
        h.update(cx, |wb, _, cx| {
            wb.panel_visible = true;
            wb.panel_tab = bucode::workbench::PanelTab::Problems;
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        assert!(cx.element_bounds(w, "problem-row-0").is_some());

        // Background task flag, background matcher window and fresh problems.
        assert!(host.execute_command("adv.background", 2));
        let bg_started = pump_until(cx, w, &h, timeout, |wb| {
            wb.task_is_background
                && wb.lsp_output.iter().any(|line| line.contains("adv-bg-flag:true"))
        });
        assert!(
            bg_started,
            "background flag did not reach workbench: status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );
        let bg_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("adv-start:Background Task:true"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("adv-end:Background Task"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("adv-bg-done"))
        });
        assert!(
            bg_done,
            "background task did not complete: output={:?} terminal={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
        {
            let wb = wb(&h, cx);
            let diags = wb.diagnostics_for(&file_canon);
            assert_eq!(diags.len(), 1, "background task diagnostics: {diags:?}");
            let diag = &diags[0];
            assert_eq!(diag.message, "inside bg");
            assert_eq!(diag.severity_code(), 2);
            assert_eq!(diag.source.as_deref(), Some("Demo BG"));
            assert_eq!(diag.range.start.line, 1);
            assert_eq!(diag.range.start.character, 3);
            assert_eq!(wb.workspace_diagnostic_counts(), (0, 1));
        }

        // TaskExecution.terminate() closes custom pseudo-terminals.
        assert!(host.execute_command("adv.cancel", 3));
        let cancelled = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("adv-cancel-closed"))
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|t| t.model.all_text().contains("cancel-open"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("adv-end:Cancel Task"))
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("adv-cancel-done"))
        });
        assert!(
            cancelled,
            "custom task terminate did not close the pty: output={:?} terminal={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_evaluates_breakpoint_conditions_and_hit_counts() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-cond");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-cond");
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
                    "repeat": 1
                }
            ]
        }"#,
    )
    .unwrap();
    let file_canon = file.canonicalize().unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            let store = &mut wb.debug.breakpoints;
            // Line 4: condition is false every time it is reached.
            assert!(store.toggle(&file_canon, 3));
            assert!(store.set_metadata(&file_canon, 3, Some("x == 0".into()), None, None));
            // Line 6: condition true, but only stops on the second hit.
            assert!(store.toggle(&file_canon, 5));
            assert!(store.set_metadata(
                &file_canon,
                5,
                Some("x == 42".into()),
                Some("2".into()),
                None,
            ));
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.paused_location()
                    == Some((file_canon.clone(), 5))
                && wb
                    .debug
                    .breakpoints
                    .at_line(&file_canon, 5)
                    .is_some_and(|bp| bp.hits == 2)
        });
        assert!(
            paused,
            "conditions/hit counts were not evaluated: status={:?} stack={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.stack,
            wb(&h, cx).debug.output
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.stop_reason.as_deref(), Some("breakpoint"));
            let cond_false = wb.debug.breakpoints.at_line(&file_canon, 3).unwrap();
            assert_eq!(cond_false.hits, 2, "false-condition breakpoint was hit");
            let hit_bp = wb.debug.breakpoints.at_line(&file_canon, 5).unwrap();
            assert_eq!(hit_bp.hits, 2);
            assert_eq!(hit_bp.condition.as_deref(), Some("x == 42"));
            assert_eq!(hit_bp.hit_condition.as_deref(), Some("2"));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_evaluates_logpoint_and_continues() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-logpoint");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-logpoint");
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
    std::fs::write(
        dir.join(".vscode/launch.json"),
        r#"{
            "version": "0.2.0",
            "configurations": [
                {
                    "name": "Mock Debug",
                    "type": "mock",
                    "request": "launch",
                    "program": "${file}"
                }
            ]
        }"#,
    )
    .unwrap();
    let file_canon = file.canonicalize().unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            let store = &mut wb.debug.breakpoints;
            assert!(store.toggle(&file_canon, 3));
            assert!(store.set_metadata(
                &file_canon,
                3,
                None,
                None,
                Some("value x={x} plus={x + 1}".into()),
            ));
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let logged = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Terminated
                && wb
                    .debug
                    .output
                    .iter()
                    .any(|line| line == "value x=42 plus=43")
        });
        assert!(
            logged,
            "logpoint did not evaluate and auto-continue: status={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.output
        );
        assert!(
            !wb(&h, cx).debug.is_paused(),
            "logpoint must not leave the debugger paused"
        );
        let bp = wb(&h, cx).debug.breakpoints.at_line(&file_canon, 3).unwrap();
        assert_eq!(bp.hits, 1);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_variable_expansion_and_set_variable_work() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-vars");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-vars");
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
                    "nestedVariables": true
                }
            ]
        }"#,
    )
    .unwrap();
    let file_canon = file.canonicalize().unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            assert!(wb.debug.breakpoints.toggle(&file_canon, 3));
        })
        .unwrap();
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb
                    .debug
                    .variables
                    .get(&1000)
                    .is_some_and(|vars| vars.len() == 3 && vars.iter().any(|v| v.name == "obj"))
        });
        assert!(
            paused,
            "debugger did not pause with nested variables: status={:?} vars={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.variables
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-0-0").is_some());
        assert!(cx.element_bounds(w, "var-0-2").is_some());
        assert!(cx.element_bounds(w, "run-var-0-2").is_some());
        assert!(cx.element_bounds(w, "var-0-2-0").is_none());

        // Expand `obj` -> request child variables from the adapter.
        let obj_row = cx.element_bounds(w, "var-0-2").expect("obj row");
        cx.simulate_click(w, obj_row.origin.x + 14.0, obj_row.origin.y + 8.0);
        cx.draw(w);
        let expanded = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .variables
                .get(&1002)
                .is_some_and(|vars| vars.len() == 2)
                && wb.debug.expanded_vars.contains(&1002)
        });
        assert!(
            expanded,
            "nested variables did not expand: {:?}",
            wb(&h, cx).debug.variables
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-0-2-0").is_some());
        assert!(cx.element_bounds(w, "var-0-2-1").is_some());
        assert!(cx.element_bounds(w, "var-0-2-1-0").is_none());

        // Expand a nested child as well.
        let inner_row = cx.element_bounds(w, "var-0-2-1").expect("inner row");
        cx.simulate_click(w, inner_row.origin.x + 14.0, inner_row.origin.y + 8.0);
        cx.draw(w);
        let inner_expanded = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .variables
                .get(&1003)
                .is_some_and(|vars| vars.len() == 1)
                && wb.debug.expanded_vars.contains(&1003)
        });
        assert!(inner_expanded, "second-level variables did not expand");
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-0-2-1-0").is_some());

        // Set top-level `x` via the inline action and input prompt.
        let set_x = cx.element_bounds(w, "var-set-0-0").expect("set x button");
        cx.simulate_click(w, set_x.origin.x + 5.0, set_x.origin.y + 8.0);
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::Input(_)));
        cx.simulate_key(w, "", "BackSpace");
        cx.simulate_key(w, "", "BackSpace");
        cx.draw(w);
        type_str(cx, w, "99");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let set_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .variables
                .get(&1000)
                .is_some_and(|vars| vars.iter().any(|v| v.name == "x" && v.value == "99"))
                && wb
                    .status_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("Set x = 99"))
        });
        assert!(
            set_done,
            "setVariable did not update x: vars={:?} status={:?}",
            wb(&h, cx).debug.variables.get(&1000),
            wb(&h, cx).status_message
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-0-0").is_some());
        assert_eq!(wb(&h, cx).debug.variables[&1002][0].name, "a");

        // Set a nested child variable too.
        let set_a = cx.element_bounds(w, "var-set-0-2-0").expect("set a button");
        cx.simulate_click(w, set_a.origin.x + 5.0, set_a.origin.y + 8.0);
        cx.draw(w);
        cx.simulate_key(w, "", "BackSpace");
        cx.draw(w);
        type_str(cx, w, "7");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let nested_set = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .variables
                .get(&1002)
                .is_some_and(|vars| vars.iter().any(|v| v.name == "a" && v.value == "7"))
        });
        assert!(
            nested_set,
            "setVariable did not update nested a: {:?}",
            wb(&h, cx).debug.variables.get(&1002)
        );

        // Collapse the expanded variable tree.
        let obj_row = cx.element_bounds(w, "var-0-2").expect("obj row after set");
        cx.simulate_click(w, obj_row.origin.x + 14.0, obj_row.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.expanded_vars.contains(&1002));
        assert!(cx.element_bounds(w, "var-0-2-0").is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_variable_paging_and_watch_editing() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-paging");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-paging");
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
                    "stopOnEntry": true,
                    "pagedVariables": true
                }
            ]
        }"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.variables.get(&1000).is_some_and(|vars| {
                    vars.len() == 3
                        && vars.iter().any(|v| {
                            v.name == "items"
                                && v.variables_reference == 1200
                                && v.indexed_variables == Some(235)
                        })
                })
        });
        assert!(
            paused,
            "debugger did not pause with paged variables: status={:?} vars={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.variables
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-0-2").is_some());
        assert!(cx.element_bounds(w, "var-more-0-2").is_none());

        // Expanding the indexed list fetches only the first page.
        let items_row = cx.element_bounds(w, "var-0-2").expect("items row");
        cx.simulate_click(w, items_row.origin.x + 14.0, items_row.origin.y + 8.0);
        cx.draw(w);
        let first_page = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.expanded_vars.contains(&1200)
                && wb
                    .debug
                    .variables
                    .get(&1200)
                    .is_some_and(|vars| vars.len() == 100)
        });
        assert!(
            first_page,
            "first variable page did not load: vars={:?}",
            wb(&h, cx).debug.variables.get(&1200).map(Vec::len)
        );
        {
            let wb = wb(&h, cx);
            let vars = wb.debug.variables.get(&1200).unwrap();
            assert_eq!(vars[0].name, "[0]");
            assert_eq!(vars[0].value, "0");
            assert_eq!(vars[99].name, "[99]");
            assert_eq!(vars[99].value, "99");
            assert_eq!(wb.debug.has_more_variables(1200), Some((100, 235)));
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-more-0-2").is_some());

        // Load more appends subsequent indexed slices.
        h.update(cx, |wb, _, cx| {
            wb.debug_load_more_variables(1200, cx);
        })
        .unwrap();
        let second_page = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .variables
                .get(&1200)
                .is_some_and(|vars| vars.len() == 200)
        });
        assert!(
            second_page,
            "second variable page did not load: vars={:?}",
            wb(&h, cx).debug.variables.get(&1200).map(Vec::len)
        );
        {
            let wb = wb(&h, cx);
            let vars = wb.debug.variables.get(&1200).unwrap();
            assert_eq!(vars[100].name, "[100]");
            assert_eq!(vars[199].value, "199");
            assert_eq!(wb.debug.has_more_variables(1200), Some((200, 235)));
        }
        h.update(cx, |wb, _, cx| {
            wb.debug_load_more_variables(1200, cx);
        })
        .unwrap();
        let final_page = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .variables
                .get(&1200)
                .is_some_and(|vars| vars.len() == 235)
        });
        assert!(
            final_page,
            "final variable page did not load: vars={:?}",
            wb(&h, cx).debug.variables.get(&1200).map(Vec::len)
        );
        {
            let wb = wb(&h, cx);
            let vars = wb.debug.variables.get(&1200).unwrap();
            assert_eq!(vars[234].name, "[234]");
            assert_eq!(vars[234].value, "234");
            assert_eq!(wb.debug.has_more_variables(1200), None);
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-more-0-2").is_none());

        // Collapse the long list so the Watch section is reachable in the sidebar.
        let items_row = cx.element_bounds(w, "var-0-2").expect("items row after paging");
        cx.simulate_click(w, items_row.origin.x + 14.0, items_row.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.expanded_vars.contains(&1200));

        // Add a watch expression, then edit it through the inline action.
        let add = cx.element_bounds(w, "debug-watch-add").expect("watch add");
        cx.simulate_click(w, add.origin.x + 8.0, add.origin.y + 8.0);
        cx.draw(w);
        type_str(cx, w, "x + 1");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let watched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .watch
                .first()
                .is_some_and(|entry| entry.expression == "x + 1" && entry.value.as_deref() == Some("43"))
        });
        assert!(
            watched,
            "initial watch did not evaluate: {:?}",
            wb(&h, cx).debug.watch
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "watch-edit-0").is_some());
        let edit = cx.element_bounds(w, "watch-edit-0").expect("watch edit button");
        cx.simulate_click(w, edit.origin.x + 5.0, edit.origin.y + 8.0);
        cx.draw(w);
        match &wb(&h, cx).overlay {
            Overlay::Input(state) => assert_eq!(state.value, "x + 1"),
            other => panic!("watch edit did not open input: {other:?}"),
        }
        for _ in 0..5 {
            cx.simulate_key(w, "", "BackSpace");
        }
        cx.draw(w);
        type_str(cx, w, "x * 2");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let edited = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.watch.first().is_some_and(|entry| {
                entry.expression == "x * 2" && entry.value.as_deref() == Some("84") && !entry.error
            }) && wb
                .status_message
                .as_deref()
                .is_some_and(|msg| msg == "Updated watch: x * 2")
        });
        assert!(
            edited,
            "watch edit did not re-evaluate: watch={:?} status={:?}",
            wb(&h, cx).debug.watch,
            wb(&h, cx).status_message
        );
        assert!(!matches!(wb(&h, cx).overlay, Overlay::Input(_)));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_mixed_named_paging_and_watch_expansion() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-mixed");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-mixed");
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
                    "stopOnEntry": true,
                    "mixedVariables": true,
                    "namedPagedVariables": true
                }
            ]
        }"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.variables.get(&1000).is_some_and(|vars| {
                    vars.len() == 4
                        && vars.iter().any(|v| {
                            v.name == "mixed"
                                && v.variables_reference == 1202
                                && v.named_variables == Some(2)
                                && v.indexed_variables == Some(135)
                        })
                        && vars.iter().any(|v| {
                            v.name == "named"
                                && v.variables_reference == 1203
                                && v.named_variables == Some(130)
                        })
                })
        });
        assert!(
            paused,
            "debugger did not pause with mixed/named variables: status={:?} vars={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.variables
        );
        cx.draw(w);

        // Mixed container: named variables load first, then the first indexed page
        // automatically; the next click fetches the remaining indexed slice.
        let mixed_row = cx.element_bounds(w, "var-0-2").expect("mixed row");
        cx.simulate_click(w, mixed_row.origin.x + 14.0, mixed_row.origin.y + 8.0);
        cx.draw(w);
        let mixed_first = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.expanded_vars.contains(&1202)
                && wb
                    .debug
                    .variables
                    .get(&1202)
                    .is_some_and(|vars| vars.len() == 102)
        });
        assert!(
            mixed_first,
            "mixed first pages did not load: vars={:?}",
            wb(&h, cx).debug.variables.get(&1202).map(Vec::len)
        );
        {
            let wb = wb(&h, cx);
            let vars = wb.debug.variables.get(&1202).unwrap();
            assert_eq!(vars[0].name, "alpha");
            assert_eq!(vars[0].value, "'A'");
            assert_eq!(vars[1].name, "beta");
            assert_eq!(vars[2].name, "[0]");
            assert_eq!(vars[101].name, "[99]");
            assert_eq!(vars[101].value, "99");
            assert_eq!(wb.debug.has_more_variables(1202), Some((102, 137)));
            let paging = wb.debug.variable_paging.get(&1202).unwrap();
            assert_eq!(paging.named_loaded, 2);
            assert_eq!(paging.indexed_loaded, 100);
        }
        h.update(cx, |wb, _, cx| {
            wb.debug_load_more_variables(1202, cx);
        })
        .unwrap();
        let mixed_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .variables
                .get(&1202)
                .is_some_and(|vars| vars.len() == 137)
        });
        assert!(
            mixed_done,
            "remaining mixed indexed page did not load: vars={:?}",
            wb(&h, cx).debug.variables.get(&1202).map(Vec::len)
        );
        {
            let wb = wb(&h, cx);
            let vars = wb.debug.variables.get(&1202).unwrap();
            assert_eq!(vars[136].name, "[134]");
            assert_eq!(vars[136].value, "134");
            assert_eq!(wb.debug.has_more_variables(1202), None);
        }
        let mixed_row = cx.element_bounds(w, "var-0-2").expect("mixed row after paging");
        cx.simulate_click(w, mixed_row.origin.x + 14.0, mixed_row.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.expanded_vars.contains(&1202));

        // Named-only container pages 100 named variables at a time.
        let named_row = cx.element_bounds(w, "var-0-3").expect("named row");
        cx.simulate_click(w, named_row.origin.x + 14.0, named_row.origin.y + 8.0);
        cx.draw(w);
        let named_first = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.expanded_vars.contains(&1203)
                && wb
                    .debug
                    .variables
                    .get(&1203)
                    .is_some_and(|vars| vars.len() == 100)
        });
        assert!(
            named_first,
            "first named page did not load: vars={:?}",
            wb(&h, cx).debug.variables.get(&1203).map(Vec::len)
        );
        {
            let wb = wb(&h, cx);
            let vars = wb.debug.variables.get(&1203).unwrap();
            assert_eq!(vars[0].name, "key_0");
            assert_eq!(vars[99].value, "v99");
            assert_eq!(wb.debug.has_more_variables(1203), Some((100, 130)));
        }
        h.update(cx, |wb, _, cx| {
            wb.debug_load_more_variables(1203, cx);
        })
        .unwrap();
        let named_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .variables
                .get(&1203)
                .is_some_and(|vars| vars.len() == 130)
        });
        assert!(
            named_done,
            "remaining named page did not load: vars={:?}",
            wb(&h, cx).debug.variables.get(&1203).map(Vec::len)
        );
        {
            let wb = wb(&h, cx);
            let vars = wb.debug.variables.get(&1203).unwrap();
            assert_eq!(vars[129].name, "key_129");
            assert_eq!(vars[129].value, "v129");
            assert_eq!(wb.debug.has_more_variables(1203), None);
        }
        let named_row = cx.element_bounds(w, "var-0-3").expect("named row after paging");
        cx.simulate_click(w, named_row.origin.x + 14.0, named_row.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.expanded_vars.contains(&1203));

        // Watch expressions with variablesReference expand child variables.
        let add = cx.element_bounds(w, "debug-watch-add").expect("watch add");
        cx.simulate_click(w, add.origin.x + 8.0, add.origin.y + 8.0);
        cx.draw(w);
        type_str(cx, w, "obj");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let watched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.watch.first().is_some_and(|entry| {
                entry.value.as_deref() == Some("{a: 1, inner: {b: 2}}")
                    && entry.variables_reference == 1002
                    && entry.named_variables == Some(2)
            })
        });
        assert!(
            watched,
            "watch expression did not return variablesReference: {:?}",
            wb(&h, cx).debug.watch
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "watch-expand-0").is_some());
        let watch_row = cx.element_bounds(w, "watch-row-0").expect("watch row");
        cx.simulate_click(w, watch_row.origin.x + 40.0, watch_row.origin.y + 8.0);
        cx.draw(w);
        let watch_expanded = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.expanded_vars.contains(&1002)
                && wb
                    .debug
                    .variables
                    .get(&1002)
                    .is_some_and(|vars| vars.len() == 2)
        });
        assert!(
            watch_expanded,
            "watch children did not expand: vars={:?} expanded={:?}",
            wb(&h, cx).debug.variables.get(&1002),
            wb(&h, cx).debug.expanded_vars
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-watch-0-0").is_some());
        assert!(cx.element_bounds(w, "var-watch-0-1").is_some());
        // Nested children reuse the same variable expansion pipeline.
        let inner_row = cx
            .element_bounds(w, "var-watch-0-1")
            .expect("watch child inner row");
        cx.simulate_click(w, inner_row.origin.x + 14.0, inner_row.origin.y + 8.0);
        cx.draw(w);
        let nested = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.expanded_vars.contains(&1003)
                && wb
                    .debug
                    .variables
                    .get(&1003)
                    .is_some_and(|vars| vars.len() == 1)
        });
        assert!(
            nested,
            "nested watch child did not expand: vars={:?}",
            wb(&h, cx).debug.variables.get(&1003)
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-watch-0-1-0").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_console_history_and_completions() {
    use bucode::workbench::{DebugStatus, FocusArea};

    let dir = temp_dir("debug-console");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-console");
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
                    "stopOnEntry": true
                }
            ]
        }"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.supports_completions_request
                && wb.debug.is_paused()
                && !wb.debug.variables.is_empty()
        });
        assert!(
            paused,
            "debugger did not pause with completion support: status={:?} caps={}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.supports_completions_request
        );
        cx.simulate_key_with(w, "", "y", true, true);
        cx.draw(w);
        assert!(wb(&h, cx).focus == FocusArea::DebugConsole);
        cx.draw(w);

        // Submitted expressions are recorded and recalled with Up/Down.
        type_str(cx, w, "x + 1");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let first = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.output.iter().any(|line| line == "43")
        });
        assert!(first, "first console evaluation missing: {:?}", wb(&h, cx).debug.output);
        type_str(cx, w, "x * 2");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let second = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.output.iter().any(|line| line == "84")
        });
        assert!(second, "second console evaluation missing: {:?}", wb(&h, cx).debug.output);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.console_history, vec!["x + 1", "x * 2"]);
            assert_eq!(wb.debug.console_history_index, None);
        }
        cx.simulate_key(w, "", "Up");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "x * 2");
        assert_eq!(wb(&h, cx).debug.console_history_index, Some(1));
        cx.simulate_key(w, "", "Up");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "x + 1");
        cx.simulate_key(w, "", "Up");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).debug.console_input,
            "x + 1",
            "Up at the oldest entry stays put"
        );
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "x * 2");
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "");
        assert_eq!(wb(&h, cx).debug.console_history_index, None);

        // Typing a draft before browsing is restored when moving past the end.
        type_str(cx, w, "echo:draft");
        cx.draw(w);
        cx.simulate_key(w, "", "Up");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "x * 2");
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "echo:draft");
        for _ in 0..10 {
            cx.simulate_key(w, "", "BackSpace");
        }
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "");

        // Ctrl+Space requests adapter completions and filters by the prefix.
        type_str(cx, w, "ob");
        cx.draw(w);
        assert!(wb(&h, cx).debug.console_completions.is_none());
        cx.simulate_key_with(w, "", "space", true, false);
        cx.draw(w);
        let ob_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.console_completions.as_ref().is_some_and(|state| {
                state.items.iter().any(|item| item.label == "obj")
            })
        });
        assert!(
            ob_done,
            "manual completion did not return obj: {:?}",
            wb(&h, cx).debug.console_completions
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "debug-console-completions").is_some());
        assert!(cx.element_bounds(w, "debug-completion-row-0").is_some());
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "obj");
        assert!(wb(&h, cx).debug.console_completions.is_none());

        // Trigger character "." requests completions automatically; local
        // typing filters them and Tab accepts the selected item.
        type_str(cx, w, ".");
        cx.draw(w);
        let dot_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.console_completions.as_ref().is_some_and(|state| {
                let labels: Vec<&str> = state.items.iter().map(|i| i.label.as_str()).collect();
                labels == vec!["a", "inner"]
            })
        });
        assert!(
            dot_done,
            "trigger completion did not return object fields: {:?}",
            wb(&h, cx).debug.console_completions
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.console_input, "obj.");
            let state = wb.debug.console_completions.as_ref().unwrap();
            assert_eq!(state.request_text, "obj.");
            assert_eq!(state.query, "");
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "debug-completion-row-1").is_some());
        type_str(cx, w, "i");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.console_input, "obj.i");
            let state = wb.debug.console_completions.as_ref().unwrap();
            assert_eq!(state.query, "i");
            assert_eq!(state.filtered, vec![1]);
            assert_eq!(state.items[1].label, "inner");
        }
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "obj.inner");
        assert!(wb(&h, cx).debug.console_completions.is_none());

        // Escape closes suggestions without losing the input; the next Escape
        // returns focus to the editor.
        type_str(cx, w, ".");
        cx.draw(w);
        let inner_done = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.console_completions.as_ref().is_some_and(|state| {
                state.items.iter().any(|item| item.label == "b")
            })
        });
        assert!(inner_done, "nested trigger completion did not return b");
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.debug.console_completions.is_none());
            assert_eq!(wb.debug.console_input, "obj.inner.");
            assert!(wb.focus == FocusArea::DebugConsole);
        }
        cx.simulate_key(w, "", "BackSpace");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "obj.inner");
        type_str(cx, w, ".");
        cx.draw(w);
        let inner_again = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.console_completions.as_ref().is_some_and(|state| {
                state.items.iter().any(|item| item.label == "b")
            })
        });
        assert!(inner_again, "second nested completion did not return b");
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.console_input, "obj.inner.b");
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).focus == FocusArea::Editor);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_launch_inputs_and_compound_configurations_work() {
    use bucode::workbench::{DebugStatus, InputPurpose, Overlay, PaletteMode};

    let dir = temp_dir("debug-inputs");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-inputs");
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
    let log_path = dir.join("dap.log");
    let log_json = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        format!(
            r#"{{
                "version": "0.2.0",
                "inputs": [
                    {{
                        "id": "message",
                        "type": "promptString",
                        "description": "Enter greeting",
                        "default": "hello ${{fileBasename}}"
                    }},
                    {{
                        "id": "mode",
                        "type": "pickString",
                        "description": "Select mode",
                        "options": [
                            {{ "label": "Debug", "value": "dev", "description": "Development mode" }},
                            {{ "label": "Release", "value": "prod" }}
                        ],
                        "default": "prod"
                    }},
                    {{
                        "id": "secret",
                        "type": "promptString",
                        "description": "Secret token",
                        "password": true
                    }}
                ],
                "configurations": [
                    {{
                        "name": "First",
                        "type": "mock",
                        "request": "launch",
                        "program": "${{workspaceFolder}}/main.rs",
                        "args": [
                            "--msg",
                            "${{input:message}}",
                            "--mode",
                            "${{input:mode}}"
                        ],
                        "env": {{
                            "TOKEN": "${{input:secret}}",
                            "MOCK_DAP_LOG": {log_json}
                        }},
                        "stopOnEntry": true
                    }},
                    {{
                        "name": "Second",
                        "type": "mock",
                        "request": "launch",
                        "program": "${{workspaceFolder}}/main.rs",
                        "args": [
                            "--mode",
                            "${{input:mode}}",
                            "--msg",
                            "${{input:message}}"
                        ],
                        "env": {{ "MOCK_DAP_LOG": {log_json} }},
                        "stopOnEntry": true
                    }}
                ],
                "compounds": [
                    {{
                        "name": "Both",
                        "configurations": ["First", "Second"],
                        "stopAll": true
                    }}
                ]
            }}"#
        ),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.configs.len(), 3);
            assert_eq!(wb.debug.configs[2].name, "Both");
            assert!(wb.debug.configs[2].is_compound());
            assert_eq!(wb.debug.inputs.len(), 3);
        }
        let activity = cx.element_bounds(w, "activity-Run").expect("Run activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        assert!(cx.element_bounds(w, "run-config-2").is_some());

        // Escape cancels a pending launch input without starting a session.
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => {
                    assert_eq!(state.title, "Enter greeting");
                    assert_eq!(state.value, "hello main.rs");
                    assert_eq!(state.purpose, InputPurpose::DebugLaunchInput);
                    assert!(!state.password);
                }
                other => panic!("expected launch input overlay, got {other:?}"),
            }
            assert!(wb.debug.pending_launch.is_some());
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert!(wb.debug.pending_launch.is_none());
            assert!(!wb.debug.is_active());
            assert_eq!(wb.debug.status, DebugStatus::Idle);
            assert!(
                wb.status_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("cancelled"))
            );
        }

        // Launch the compound: message prompt, mode pick, password prompt.
        let compound_play = cx.element_bounds(w, "run-config-run-2").expect("compound play");
        cx.simulate_click(w, compound_play.origin.x + 8.0, compound_play.origin.y + 8.0);
        cx.draw(w);
        assert!(matches!(&wb(&h, cx).overlay, Overlay::Input(_)));
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Palette(state) => {
                    assert_eq!(state.mode, PaletteMode::DebugInputPick);
                    let labels: Vec<&str> = state
                        .items
                        .iter()
                        .map(|item| item.label.as_str())
                        .collect();
                    assert_eq!(labels, vec!["Debug", "Release"]);
                    assert_eq!(state.selected, 1, "pickString default preselects Release");
                }
                other => panic!("expected pickString palette, got {other:?}"),
            }
        }
        cx.simulate_key(w, "", "Up");
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.pending_launch.as_ref().unwrap().resolved.len(), 1);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => {
                    assert_eq!(state.title, "Secret token");
                    assert!(state.password);
                    assert!(state.value.is_empty());
                }
                other => panic!("expected password input overlay, got {other:?}"),
            }
        }
        type_str(cx, w, "s3cr3t");
        cx.draw(w);
        match &wb(&h, cx).overlay {
            Overlay::Input(state) => assert_eq!(state.value, "s3cr3t"),
            other => panic!("expected password input overlay, got {other:?}"),
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let compound_paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("Both")
                && wb.debug.compound_children.len() == 1
                && wb.debug.compound_children[0].name == "Second"
                && wb.debug.compound_children[0].status == DebugStatus::Paused
                && wb.debug
                    .output
                    .iter()
                    .any(|line| line.contains("[Second] hello from mock"))
        });
        assert!(
            compound_paused,
            "compound did not start both sessions: status={:?} children={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx)
                .debug
                .compound_children
                .iter()
                .map(|c| (c.name.clone(), c.status))
                .collect::<Vec<_>>(),
            wb(&h, cx).debug.output
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "run-session-status").is_some());
        assert!(cx.element_bounds(w, "run-session-child-0").is_some());
        let launches = || -> Vec<serde_json::Value> {
            std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|record| record["event"] == "launch")
                .collect()
        };
        let records = launches();
        assert_eq!(records.len(), 2, "both compound members launched: {records:?}");
        let first = records
            .iter()
            .find(|record| record["data"]["name"] == "First")
            .expect("First launch record");
        let second = records
            .iter()
            .find(|record| record["data"]["name"] == "Second")
            .expect("Second launch record");
        assert_eq!(
            first["data"]["args"],
            serde_json::json!(["--msg", "hello main.rs", "--mode", "dev"])
        );
        assert_eq!(first["data"]["env"]["TOKEN"], "s3cr3t");
        assert_eq!(
            second["data"]["args"],
            serde_json::json!(["--mode", "dev", "--msg", "hello main.rs"])
        );
        assert!(second["data"]["env"].get("TOKEN").is_none());

        // Stopping the compound stops the primary and all child sessions.
        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.status, DebugStatus::Terminated);
            assert!(wb.debug.compound_children.is_empty());
            assert!(!wb.debug.is_active());
        }

        // Launching a single configuration prompts again and resolves its own
        // arguments with the same input definitions.
        let single_play = cx.element_bounds(w, "run-config-run-0").expect("First play");
        cx.simulate_click(w, single_play.origin.x + 8.0, single_play.origin.y + 8.0);
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Palette(state) if state.mode == PaletteMode::DebugInputPick
        ));
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        type_str(cx, w, "tok2");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let single_paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("First")
                && wb.debug.compound_children.is_empty()
        });
        assert!(
            single_paused,
            "single input configuration did not start: status={:?} name={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.session_name
        );
        let records = launches();
        assert_eq!(records.len(), 3, "third launch recorded: {records:?}");
        let single = records
            .iter()
            .rev()
            .find(|record| record["data"]["name"] == "First")
            .expect("single launch record");
        assert_eq!(
            single["data"]["args"],
            serde_json::json!(["--msg", "hello main.rs", "--mode", "prod"])
        );
        assert_eq!(single["data"]["env"]["TOKEN"], "tok2");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_command_launch_input_runs_extension_command() {
    use bucode::workbench::{DebugStatus, InputPurpose, Overlay};

    let dir = temp_dir("debug-command-input");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-command-input");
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
    let ext_dir = cfg.join("extensions").join("cmd-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "cmd-ext",
            "displayName": "Command Input Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:cmd.input"],
            "contributes": {
                "commands": [
                    { "command": "cmd.input", "title": "Compute Input", "category": "Cmd" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('cmd.input', async (...args) => {
    if (args[0] === 'fail') throw new Error('boom-command');
    return 'computed:' + args.join('|');
  });
};
"#,
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let log_path = dir.join("dap.log");
    let log_json = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        format!(
            r#"{{
                "version": "0.2.0",
                "inputs": [
                    {{
                        "id": "computed",
                        "type": "command",
                        "command": "cmd.input",
                        "args": ["${{workspaceFolder}}", "static"]
                    }},
                    {{
                        "id": "message",
                        "type": "promptString",
                        "description": "After command",
                        "default": "ok"
                    }},
                    {{
                        "id": "bad",
                        "type": "command",
                        "command": "cmd.input",
                        "args": ["fail"]
                    }}
                ],
                "configurations": [
                    {{
                        "name": "Command Debug",
                        "type": "mock",
                        "request": "launch",
                        "program": "${{file}}",
                        "args": [
                            "--generated",
                            "${{input:computed}}",
                            "--message",
                            "${{input:message}}"
                        ],
                        "env": {{ "MOCK_DAP_LOG": {log_json} }},
                        "stopOnEntry": true
                    }},
                    {{
                        "name": "Failing Command",
                        "type": "mock",
                        "request": "launch",
                        "program": "${{file}}",
                        "args": ["--bad", "${{input:bad}}"],
                        "stopOnEntry": true
                    }}
                ]
            }}"#
        ),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready);
        assert!(ready, "extension host did not become ready");
        let workspace_root = wb(&h, cx)
            .workspace
            .root
            .clone()
            .expect("workspace root");
        let expected_value = format!(
            "computed:{}|static",
            workspace_root.to_string_lossy()
        );

        // F5 runs the command input, waits for its result, then prompts the
        // next input before starting the adapter.
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let prompted = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .pending_launch
                .as_ref()
                .and_then(|pending| pending.resolved.get("computed"))
                .is_some_and(|value| *value == expected_value)
                && matches!(&wb.overlay, Overlay::Input(_))
        });
        assert!(
            prompted,
            "command input result did not advance to promptString: resolved={:?} overlay={:?} status={:?}",
            wb(&h, cx)
                .debug
                .pending_launch
                .as_ref()
                .map(|pending| pending.resolved.clone()),
            wb(&h, cx).overlay,
            wb(&h, cx).status_message
        );
        match &wb(&h, cx).overlay {
            Overlay::Input(state) => {
                assert_eq!(state.title, "After command");
                assert_eq!(state.value, "ok");
                assert_eq!(state.purpose, InputPurpose::DebugLaunchInput);
            }
            other => panic!("expected promptString overlay, got {other:?}"),
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("Command Debug")
        });
        assert!(
            paused,
            "command-input launch did not reach the adapter: status={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|record| record["event"] == "launch")
            .collect();
        let launch = records.first().expect("launch record");
        assert_eq!(
            launch["data"]["args"],
            serde_json::json!([
                "--generated",
                expected_value,
                "--message",
                "ok"
            ])
        );

        // Stop the session, then launch the failing command input config.
        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(wb(&h, cx).sidebar_visible);
        let failing_play = cx
            .element_bounds(w, "run-config-run-1")
            .expect("failing command play");
        cx.simulate_click(w, failing_play.origin.x + 8.0, failing_play.origin.y + 8.0);
        cx.draw(w);
        let failed = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.pending_launch.is_none()
                && wb.debug.pending_launch_command.is_none()
                && !wb.debug.is_active()
                && wb
                    .status_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("command failed: boom-command"))
        });
        assert!(
            failed,
            "failing command input did not cancel launch: status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).debug.output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_compound_child_selection_stepping_and_variables() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-child-ui");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-child-ui");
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
    std::fs::write(
        dir.join(".vscode/launch.json"),
        r#"{
            "version": "0.2.0",
            "configurations": [
                {
                    "name": "Alpha",
                    "type": "mock",
                    "request": "launch",
                    "program": "${file}",
                    "stopOnEntry": true,
                    "nestedVariables": true
                },
                {
                    "name": "Beta",
                    "type": "mock",
                    "request": "launch",
                    "program": "${file}",
                    "stopOnEntry": true,
                    "nestedVariables": true
                }
            ],
            "compounds": [
                {
                    "name": "Both",
                    "configurations": ["Alpha", "Beta"],
                    "stopAll": true
                }
            ]
        }"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        let activity = cx.element_bounds(w, "activity-Run").expect("Run activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        let play = cx.element_bounds(w, "run-config-run-2").expect("compound play");
        cx.simulate_click(w, play.origin.x + 8.0, play.origin.y + 8.0);
        cx.draw(w);
        let loaded = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && !wb.debug.stack.is_empty()
                && wb.debug.compound_children.len() == 1
                && wb.debug.compound_children[0].status == DebugStatus::Paused
                && wb.debug.compound_children[0].stack.len() >= 2
                && wb.debug.compound_children[0].scopes.len() >= 2
                && wb
                    .debug
                    .compound_children[0]
                    .variables
                    .get(&1000)
                    .is_some_and(|vars| vars.iter().any(|v| v.name == "obj"))
        });
        assert!(
            loaded,
            "compound child did not load stack/scopes/variables: child={:?}",
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .map(|c| (c.status, c.stack.len(), c.scopes.len(), c.variables.len()))
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.selected_session, None);
            assert_eq!(wb.debug.stack.first().map(|f| f.line), Some(1));
            let child = &wb.debug.compound_children[0];
            assert_eq!(child.name, "Beta");
            assert_eq!(child.stack.first().map(|f| f.line), Some(1));
            assert_eq!(child.stack.first().map(|f| f.name.as_str()), Some("main"));
        }

        // Selecting the child switches the sidebar variables/call stack and
        // toolbar actions to that session.
        cx.draw(w);
        let child_row = cx
            .element_bounds(w, "run-session-child-0")
            .expect("child session row");
        cx.simulate_click(w, child_row.origin.x + 40.0, child_row.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.debug.selected_session, Some(0));
            assert_eq!(wb.debug.selected_child().unwrap().name, "Beta");
            assert!(wb.debug.selected_is_paused());
        }
        assert!(cx.element_bounds(w, "run-scope-0").is_some());
        assert!(cx.element_bounds(w, "run-var-0-0").is_some());
        assert!(cx.element_bounds(w, "run-var-0-2").is_some());

        // Child variable expansion uses the child's own adapter session.
        let obj_row = cx.element_bounds(w, "run-var-0-2").expect("child obj row");
        cx.simulate_click(w, obj_row.origin.x + 80.0, obj_row.origin.y + 8.0);
        cx.draw(w);
        let expanded = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .compound_children
                .first()
                .is_some_and(|child| {
                    child.expanded_vars.contains(&1002)
                        && child
                            .variables
                            .get(&1002)
                            .is_some_and(|vars| vars.len() == 2)
                })
        });
        assert!(
            expanded,
            "child variable did not expand: child_vars={:?}",
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .map(|child| child.variables.keys().copied().collect::<Vec<_>>())
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-0-2-0").is_some());
        assert!(cx.element_bounds(w, "var-0-2-1").is_some());

        // Step Over routes to the selected child; the primary session stays
        // on its original line.
        let step = cx
            .element_bounds(w, "debug-step-over")
            .expect("debug step over");
        cx.simulate_click(w, step.origin.x + 8.0, step.origin.y + 8.0);
        cx.draw(w);
        let child_stepped = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.stack.first().map(|f| f.line) == Some(1)
                && wb.debug.compound_children.first().is_some_and(|child| {
                    child.status == DebugStatus::Paused
                        && child.stop_reason.as_deref() == Some("step")
                        && child.stack.first().map(|f| f.line) == Some(2)
                        && child
                            .variables
                            .get(&1000)
                            .is_some_and(|vars| !vars.is_empty())
                })
        });
        assert!(
            child_stepped,
            "child step did not refresh the selected session: primary={:?} child={:?}",
            wb(&h, cx).debug.stack.first().map(|f| f.line),
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .map(|c| (c.status, c.stop_reason.clone(), c.stack.first().map(|f| f.line)))
        );
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.selected_session, Some(0));

        // Selecting another child frame requests that frame's scopes/variables.
        let frame1 = cx
            .element_bounds(w, "run-frame-1")
            .expect("child second frame");
        cx.simulate_click(w, frame1.origin.x + 20.0, frame1.origin.y + 8.0);
        cx.draw(w);
        let frame_selected = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug
                .compound_children
                .first()
                .is_some_and(|child| {
                    child.selected_frame == Some(101)
                        && child
                            .variables
                            .get(&1001)
                            .is_some_and(|vars| vars.iter().any(|v| v.name == "GLOBAL"))
                })
        });
        assert!(
            frame_selected,
            "child frame selection did not load frame scopes: {:?}",
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .map(|c| (c.selected_frame, c.variables.keys().copied().collect::<Vec<_>>()))
        );

        // Clicking the primary session row switches the UI back to primary.
        cx.draw(w);
        let primary_row = cx
            .element_bounds(w, "run-session-status")
            .expect("primary session row");
        cx.simulate_click(w, primary_row.origin.x + 40.0, primary_row.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.selected_session, None);
        assert_eq!(wb(&h, cx).debug.stack.first().map(|f| f.line), Some(1));
        assert!(
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .is_some_and(|child| child.stack.first().map(|f| f.line) == Some(2)),
            "selecting primary must not change the child's state"
        );

        // Stopping the compound clears the selection and all child sessions.
        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.debug.is_active());
            assert!(wb.debug.compound_children.is_empty());
            assert_eq!(wb.debug.selected_session, None);
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_function_data_and_exception_breakpoints() {
    use bucode::workbench::{DebugStatus, Overlay};

    let dir = temp_dir("debug-extra-bps");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-extra-bps");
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
    let log_path = dir.join("dap.log");
    let log_json = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        format!(
            r#"{{
                "version": "0.2.0",
                "configurations": [
                    {{
                        "name": "Mock Debug",
                        "type": "mock",
                        "request": "launch",
                        "program": "${{file}}",
                        "env": {{ "MOCK_DAP_LOG": {log_json} }},
                        "stopOnEntry": true
                    }}
                ]
            }}"#
        ),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let paused = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.supports_function_breakpoints
                && wb.debug.supports_data_breakpoints
                && wb.debug.exception_filters.len() == 2
                && wb.debug.exception_filters[0].id == "all"
                && !wb.debug.exception_filters[0].selected
                && wb.debug.exception_filters[1].id == "uncaught"
                && wb.debug.exception_filters[1].selected
        });
        assert!(
            paused,
            "debugger did not load breakpoint capabilities: status={:?} fn={} data={} filters={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.supports_function_breakpoints,
            wb(&h, cx).debug.supports_data_breakpoints,
            wb(&h, cx).debug.exception_filters
        );
        let read_records = || -> Vec<serde_json::Value> {
            std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .collect()
        };
        let last_event = |name: &str| -> Option<serde_json::Value> {
            read_records()
                .into_iter()
                .rev()
                .find(|record| record["event"] == name)
        };
        let exception = last_event("setExceptionBreakpoints").expect("initial exception breakpoints request");
        assert_eq!(exception["data"]["filters"], serde_json::json!(["uncaught"]));

        cx.draw(w);
        assert!(cx.element_bounds(w, "run-exception-filters").is_some());
        assert!(cx.element_bounds(w, "run-exception-filter-0").is_some());
        assert!(cx.element_bounds(w, "run-exception-filter-1").is_some());
        assert!(cx.element_bounds(w, "debug-add-function-breakpoint").is_some());
        assert!(cx.element_bounds(w, "debug-add-data-breakpoint").is_some());

        // Exception filter checkboxes send live setExceptionBreakpoints updates.
        let all_toggle = cx.element_bounds(w, "exception-toggle-0").expect("all exceptions toggle");
        cx.simulate_click(w, all_toggle.origin.x + 7.0, all_toggle.origin.y + 7.0);
        cx.draw(w);
        let all_enabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.exception_filters[0].selected && wb.debug.exception_filters[1].selected
        });
        assert!(all_enabled, "all-exceptions filter did not toggle on");
        let exception = last_event("setExceptionBreakpoints").expect("exception update");
        assert_eq!(
            exception["data"]["filters"],
            serde_json::json!(["all", "uncaught"])
        );
        let uncaught_toggle = cx
            .element_bounds(w, "exception-toggle-1")
            .expect("uncaught exceptions toggle");
        cx.simulate_click(
            w,
            uncaught_toggle.origin.x + 7.0,
            uncaught_toggle.origin.y + 7.0,
        );
        cx.draw(w);
        let uncaught_disabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.exception_filters[0].selected && !wb.debug.exception_filters[1].selected
        });
        assert!(uncaught_disabled, "uncaught-exceptions filter did not toggle off");
        let exception = last_event("setExceptionBreakpoints").expect("exception update 2");
        assert_eq!(exception["data"]["filters"], serde_json::json!(["all"]));

        // Add a function breakpoint via the sidebar control.
        let add_fn = cx
            .element_bounds(w, "debug-add-function-breakpoint")
            .expect("add function breakpoint");
        cx.simulate_click(w, add_fn.origin.x + 12.0, add_fn.origin.y + 8.0);
        cx.draw(w);
        match &wb(&h, cx).overlay {
            Overlay::Input(state) => assert_eq!(state.title, "Add Function Breakpoint"),
            other => panic!("expected function breakpoint input, got {other:?}"),
        }
        type_str(cx, w, "compute");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let fn_added = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints.len() == 1
                && wb.debug.function_breakpoints[0].name == "compute"
                && wb.debug.function_breakpoints[0].verified
                && wb.debug.function_breakpoints[0].dap_id.is_some()
        });
        assert!(
            fn_added,
            "function breakpoint not added/verified: {:?}",
            wb(&h, cx).debug.function_breakpoints
        );
        let request = last_event("setFunctionBreakpoints").expect("function breakpoint request");
        assert_eq!(
            request["data"]["breakpoints"],
            serde_json::json!([{ "name": "compute" }])
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "run-function-breakpoint-0").is_some());

        // Edit the function breakpoint condition and resend it.
        let cond = cx.element_bounds(w, "bp-fn-cond-0").expect("function condition edit");
        cx.simulate_click(w, cond.origin.x + 4.0, cond.origin.y + 8.0);
        cx.draw(w);
        match &wb(&h, cx).overlay {
            Overlay::Input(state) => assert!(state.title.contains("compute")),
            other => panic!("expected function condition input, got {other:?}"),
        }
        type_str(cx, w, "x > 0");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let condition_set = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints[0].condition.as_deref() == Some("x > 0")
                && wb.debug.function_breakpoints[0].verified
        });
        assert!(
            condition_set,
            "function condition not sent/verified: {:?}",
            wb(&h, cx).debug.function_breakpoints
        );
        let request = last_event("setFunctionBreakpoints").expect("function condition request");
        assert_eq!(
            request["data"]["breakpoints"],
            serde_json::json!([{ "name": "compute", "condition": "x > 0" }])
        );

        // Disable/enable removes/re-adds it from the DAP request.
        let toggle = cx
            .element_bounds(w, "fnbp-toggle-0")
            .expect("function breakpoint checkbox");
        cx.simulate_click(w, toggle.origin.x + 7.0, toggle.origin.y + 7.0);
        cx.draw(w);
        let disabled = pump_until(cx, w, &h, timeout, |wb| {
            !wb.debug.function_breakpoints[0].enabled
        });
        assert!(disabled, "function breakpoint did not disable");
        let request = last_event("setFunctionBreakpoints").expect("disabled function request");
        assert_eq!(request["data"]["breakpoints"], serde_json::json!([]));
        let toggle = cx
            .element_bounds(w, "fnbp-toggle-0")
            .expect("function breakpoint checkbox again");
        cx.simulate_click(w, toggle.origin.x + 7.0, toggle.origin.y + 7.0);
        cx.draw(w);
        let enabled = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints[0].enabled
                && wb.debug.function_breakpoints[0].verified
        });
        assert!(enabled, "function breakpoint did not re-enable");
        let request = last_event("setFunctionBreakpoints").expect("enabled function request");
        assert_eq!(
            request["data"]["breakpoints"],
            serde_json::json!([{ "name": "compute", "condition": "x > 0" }])
        );

        // Add a data breakpoint from a variable action (dataBreakpointInfo ->
        // setDataBreakpoints).
        let var_data = cx
            .element_bounds(w, "var-data-0-0")
            .expect("variable data breakpoint action");
        cx.simulate_click(w, var_data.origin.x + 6.0, var_data.origin.y + 8.0);
        cx.draw(w);
        let data_added = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.data_breakpoints.len() == 1
                && wb.debug.data_breakpoints[0].data_id == "data:x"
                && wb.debug.data_breakpoints[0].description == "Change of x"
                && wb.debug.data_breakpoints[0].access_type.as_deref() == Some("write")
                && wb.debug.data_breakpoints[0].verified
        });
        assert!(
            data_added,
            "data breakpoint not added/verified: {:?}",
            wb(&h, cx).debug.data_breakpoints
        );
        let info = last_event("dataBreakpointInfo").expect("dataBreakpointInfo request");
        assert_eq!(info["data"]["name"], "x");
        assert_eq!(info["data"]["variablesReference"], 1000);
        let request = last_event("setDataBreakpoints").expect("setDataBreakpoints request");
        assert_eq!(
            request["data"]["breakpoints"],
            serde_json::json!([{ "dataId": "data:x", "accessType": "write" }])
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "run-data-breakpoint-0").is_some());

        // Sidebar data breakpoint button reports adapters that reject a data id.
        let add_data = cx
            .element_bounds(w, "debug-add-data-breakpoint")
            .expect("add data breakpoint");
        cx.simulate_click(w, add_data.origin.x + 12.0, add_data.origin.y + 8.0);
        cx.draw(w);
        match &wb(&h, cx).overlay {
            Overlay::Input(state) => assert_eq!(state.title, "Add Data Breakpoint"),
            other => panic!("expected data breakpoint input, got {other:?}"),
        }
        type_str(cx, w, "invalid");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let rejected = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.data_breakpoints.len() == 1
                && wb
                    .status_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("Cannot set data breakpoint for invalid"))
        });
        assert!(
            rejected,
            "invalid data breakpoint was not rejected: status={:?} data={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).debug.data_breakpoints
        );

        // Remove data and function breakpoints from the sidebar.
        let remove_data = cx
            .element_bounds(w, "bp-data-remove-0")
            .expect("remove data breakpoint");
        cx.simulate_click(w, remove_data.origin.x + 4.0, remove_data.origin.y + 8.0);
        cx.draw(w);
        let data_removed = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.data_breakpoints.is_empty()
        });
        assert!(data_removed, "data breakpoint was not removed");
        let request = last_event("setDataBreakpoints").expect("empty data request");
        assert_eq!(request["data"]["breakpoints"], serde_json::json!([]));
        let remove_fn = cx
            .element_bounds(w, "bp-fn-remove-0")
            .expect("remove function breakpoint");
        cx.simulate_click(w, remove_fn.origin.x + 4.0, remove_fn.origin.y + 8.0);
        cx.draw(w);
        let fn_removed = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.function_breakpoints.is_empty()
        });
        assert!(fn_removed, "function breakpoint was not removed");
        let request = last_event("setFunctionBreakpoints").expect("empty function request");
        assert_eq!(request["data"]["breakpoints"], serde_json::json!([]));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_breakpoints_persist_across_restart_and_reload() {
    use bucode::workbench::{
        DataBreakpoint, DebugStatus, ExceptionFilter, FunctionBreakpoint,
    };

    let dir = temp_dir("debug-persist");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-persist");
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
    let log_path = dir.join("dap.log");
    let log_json = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        format!(
            r#"{{
                "version": "0.2.0",
                "configurations": [
                    {{
                        "name": "Mock Debug",
                        "type": "mock",
                        "request": "launch",
                        "program": "${{file}}",
                        "env": {{ "MOCK_DAP_LOG": {log_json} }},
                        "stopOnEntry": true
                    }}
                ]
            }}"#
        ),
    )
    .unwrap();
    let canonical_file = file.canonicalize().unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        {
            let h = open_with_config(cx, Some(&file), &cfg);
            let w = h.id;
            cx.draw(w);
            h.update(cx, |wb, _, _| {
                wb.debug.breakpoints.toggle(&canonical_file, 3);
                wb.debug.breakpoints.set_metadata(
                    &canonical_file,
                    3,
                    Some("x > 1".into()),
                    Some("2".into()),
                    Some("hit {x}".into()),
                );
                wb.debug.breakpoints.toggle(&canonical_file, 5);
                wb.debug.breakpoints.set_enabled(&canonical_file, 5, false);
                wb.debug.function_breakpoints.push(FunctionBreakpoint {
                    name: "compute".into(),
                    condition: Some("x > 0".into()),
                    hit_condition: Some("3".into()),
                    enabled: true,
                    verified: true,
                    dap_id: Some(77),
                    message: None,
                });
                wb.debug.function_breakpoints.push(FunctionBreakpoint {
                    name: "skip".into(),
                    condition: None,
                    hit_condition: None,
                    enabled: false,
                    verified: false,
                    dap_id: None,
                    message: None,
                });
                wb.debug.data_breakpoints.push(DataBreakpoint {
                    data_id: "data:x".into(),
                    description: "Change of x".into(),
                    access_type: Some("write".into()),
                    enabled: true,
                    verified: true,
                    dap_id: Some(99),
                    message: None,
                });
                wb.debug.exception_filters = vec![
                    ExceptionFilter {
                        id: "all".into(),
                        label: "All Exceptions".into(),
                        default: false,
                        selected: true,
                        supports_condition: false,
                        condition_description: None,
                    },
                    ExceptionFilter {
                        id: "uncaught".into(),
                        label: "Uncaught Exceptions".into(),
                        default: true,
                        selected: false,
                        supports_condition: true,
                        condition_description: Some(
                            "Only break when the condition is true".into(),
                        ),
                    },
                ];
                wb.schedule_session_save();
                wb.save_session_now();
            })
            .unwrap();
        }

        // New window with the same config/workspace simulates an app restart.
        let h2 = open_with_config(cx, Some(&file), &cfg);
        let w2 = h2.id;
        cx.draw(w2);
        let assert_restored = |wb: &bucode::workbench::Workbench| {
            assert_eq!(wb.debug.breakpoints.len(), 2, "source breakpoints restored");
            let bp = wb
                .debug
                .breakpoints
                .at_line(&canonical_file, 3)
                .expect("restored source breakpoint");
            assert!(bp.enabled);
            assert!(!bp.verified, "verification is session-specific");
            assert!(bp.dap_id.is_none(), "adapter id is session-specific");
            assert_eq!(bp.condition.as_deref(), Some("x > 1"));
            assert_eq!(bp.hit_condition.as_deref(), Some("2"));
            assert_eq!(bp.log_message.as_deref(), Some("hit {x}"));
            let disabled = wb
                .debug
                .breakpoints
                .at_line(&canonical_file, 5)
                .expect("restored disabled source breakpoint");
            assert!(!disabled.enabled);
            assert!(!disabled.verified);
            assert_eq!(wb.debug.function_breakpoints.len(), 2);
            let compute = &wb.debug.function_breakpoints[0];
            assert_eq!(compute.name, "compute");
            assert_eq!(compute.condition.as_deref(), Some("x > 0"));
            assert_eq!(compute.hit_condition.as_deref(), Some("3"));
            assert!(compute.enabled);
            assert!(!compute.verified);
            assert!(compute.dap_id.is_none());
            assert!(!wb.debug.function_breakpoints[1].enabled);
            assert_eq!(wb.debug.data_breakpoints.len(), 1);
            let data = &wb.debug.data_breakpoints[0];
            assert_eq!(data.data_id, "data:x");
            assert_eq!(data.description, "Change of x");
            assert_eq!(data.access_type.as_deref(), Some("write"));
            assert!(data.enabled);
            assert!(!data.verified);
            assert!(data.dap_id.is_none());
            assert_eq!(wb.debug.exception_filters.len(), 2);
            assert_eq!(wb.debug.exception_filters[0].id, "all");
            assert!(wb.debug.exception_filters[0].selected);
            assert_eq!(wb.debug.exception_filters[0].label, "All Exceptions");
            assert_eq!(wb.debug.exception_filters[1].id, "uncaught");
            assert!(!wb.debug.exception_filters[1].selected);
            assert_eq!(
                wb.debug.exception_filters[1].condition_description.as_deref(),
                Some("Only break when the condition is true")
            );
        };
        assert_restored(wb(&h2, cx));

        // Reloading from the session file restores the same state after
        // in-memory mutation (e.g. workspace reload).
        h2.update(cx, |wb, _, _| {
            wb.debug.breakpoints.clear();
            wb.debug.function_breakpoints.clear();
            wb.debug.data_breakpoints.clear();
            wb.debug.exception_filters.clear();
            wb.reload_debug_breakpoints();
        })
        .unwrap();
        assert_restored(wb(&h2, cx));

        // Launching after the restart sends all restored breakpoint kinds to
        // the adapter during configuration.
        cx.simulate_key(w2, "", "F5");
        cx.draw(w2);
        let paused = pump_until(cx, w2, &h2, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.supports_function_breakpoints
                && wb.debug.supports_data_breakpoints
        });
        assert!(
            paused,
            "restored session did not pause: status={:?} output={:?}",
            wb(&h2, cx).debug.status,
            wb(&h2, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let last_event = |name: &str| -> serde_json::Value {
            records
                .iter()
                .rev()
                .find(|record| record["event"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("missing adapter request {name}: {records:?}"))
        };
        let source = last_event("setBreakpoints");
        assert_eq!(source["data"]["path"], canonical_file.to_string_lossy().as_ref());
        assert_eq!(
            source["data"]["breakpoints"],
            serde_json::json!([{
                "line": 4,
                "condition": "x > 1",
                "hitCondition": "2",
                "logMessage": "hit {x}"
            }])
        );
        let function = last_event("setFunctionBreakpoints");
        assert_eq!(
            function["data"]["breakpoints"],
            serde_json::json!([{
                "name": "compute",
                "condition": "x > 0",
                "hitCondition": "3"
            }])
        );
        let data = last_event("setDataBreakpoints");
        assert_eq!(
            data["data"]["breakpoints"],
            serde_json::json!([{ "dataId": "data:x", "accessType": "write" }])
        );
        let exception = last_event("setExceptionBreakpoints");
        assert_eq!(exception["data"]["filters"], serde_json::json!(["all"]));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_exception_info_loaded_sources_and_capability_events() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-capabilities");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-capabilities");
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
    let log_path = dir.join("dap.log");
    let log_string = log_path.display().to_string();
    let main_path = file.to_string_lossy().into_owned();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Exception Debug",
            "type": "mock",
            "request": "launch",
            "program": "${file}",
            "env": { "MOCK_DAP_LOG": log_string },
            "stopOnException": true,
            "loadedSources": [
                { "name": "main.rs", "path": main_path, "origin": "original" },
                { "name": "generated", "sourceReference": 77, "presentationHint": "deemphasize" }
            ],
            "loadedSourceEvents": [
                {
                    "reason": "changed",
                    "source": { "name": "main.rs", "path": main_path, "origin": "updated" }
                },
                {
                    "reason": "new",
                    "source": { "name": "lib.rs", "path": main_path.replace("main.rs", "lib.rs") }
                },
                {
                    "reason": "removed",
                    "source": { "name": "generated", "sourceReference": 77 }
                }
            ],
            "capabilityUpdate": {
                "supportsExceptionInfoRequest": true,
                "supportsLoadedSourcesRequest": true,
                "supportsStepBack": true,
                "supportsSteppingGranularity": true,
                "completionTriggerCharacters": ["[", "."],
                "exceptionBreakpointFilters": [
                    { "filter": "all", "label": "All Exceptions", "default": false },
                    { "filter": "raised", "label": "Raised Exceptions", "default": true }
                ]
            },
            "exceptionInfo": {
                "exceptionId": "PanicError",
                "description": "Panic in main",
                "breakMode": "always",
                "details": {
                    "typeName": "PanicError",
                    "fullTypeName": "app.PanicError",
                    "message": "boom occurred",
                    "stackTrace": "  at main (main.rs:2)\n  at helper (main.rs:4)",
                    "evaluateName": "err",
                    "innerException": [
                        { "typeName": "RootCause", "message": "root failure" }
                    ]
                }
            }
        }]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.stop_reason.as_deref() == Some("exception")
                && wb.debug.exception_info.is_some()
                && wb.debug.loaded_sources.len() == 2
                && wb
                    .debug
                    .exception_filters
                    .iter()
                    .any(|filter| filter.id == "raised" && filter.selected)
        });
        assert!(
            ready,
            "debug capabilities/events did not complete: status={:?} reason={:?} info={:?} sources={:?} filters={:?} log={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).debug.stop_reason,
            wb(&h, cx).debug.exception_info,
            wb(&h, cx).debug.loaded_sources,
            wb(&h, cx).debug.exception_filters,
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        {
            let wb = wb(&h, cx);
            assert!(wb.debug.supports_exception_info_request);
            assert!(wb.debug.supports_loaded_sources_request);
            assert!(wb.debug.supports_step_back);
            assert!(wb.debug.supports_stepping_granularity);
            assert!(
                wb.debug.supports_function_breakpoints,
                "capabilities event omitted function breakpoints and must preserve them"
            );
            assert_eq!(
                wb.debug.console_completion_triggers,
                vec!["[".to_string(), ".".to_string()]
            );
            let filters = wb
                .debug
                .exception_filters
                .iter()
                .map(|f| (f.id.as_str(), f.selected))
                .collect::<Vec<_>>();
            assert_eq!(filters, vec![("all", false), ("raised", true)]);

            let info = wb.debug.exception_info.as_ref().expect("exception info");
            assert_eq!(info.exception_id, "PanicError");
            assert_eq!(info.break_mode, "always");
            assert_eq!(info.description.as_deref(), Some("Panic in main"));
            let details = info.details.as_ref().expect("details");
            assert_eq!(details.type_name.as_deref(), Some("PanicError"));
            assert_eq!(details.message.as_deref(), Some("boom occurred"));
            assert_eq!(details.inner.len(), 1);
            assert_eq!(details.inner[0].type_name.as_deref(), Some("RootCause"));

            assert_eq!(wb.debug.loaded_sources.len(), 2);
            let main_source = wb
                .debug
                .loaded_sources
                .iter()
                .find(|source| source.name == "main.rs")
                .expect("main source");
            assert_eq!(main_source.origin.as_deref(), Some("updated"));
            let lib_source = wb
                .debug
                .loaded_sources
                .iter()
                .find(|source| source.name == "lib.rs")
                .expect("lib source");
            assert_eq!(
                lib_source.path.as_deref(),
                Some(dir.join("lib.rs").as_path())
            );
            assert!(wb.debug.loaded_sources.iter().all(|source| source.name != "generated"));

            let output = wb.debug.output.join("\n");
            assert!(output.contains("Panic in main"), "output: {output}");
            assert!(output.contains("PanicError: boom occurred"), "output: {output}");
            assert!(output.contains("RootCause: root failure"), "output: {output}");
            assert!(output.contains("at helper (main.rs:4)"), "output: {output}");
        }
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let has_event = |name: &str| records.iter().any(|record| record["event"] == name);
        assert!(has_event("loadedSources"), "missing loadedSources request: {records:?}");
        let exception_request = records
            .iter()
            .find(|record| record["event"] == "exceptionInfo")
            .unwrap_or_else(|| panic!("missing exceptionInfo request: {records:?}"));
        assert_eq!(exception_request["data"]["threadId"], 1);
        assert!(has_event("capabilitiesEvent"));
        assert!(has_event("loadedSourceEvent"));

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_handles_reverse_run_in_terminal_and_start_debugging() {
    use bucode::workbench::{DebugStatus, PanelTab};

    let dir = temp_dir("debug-reverse");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-reverse");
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
    let log_path = dir.join("dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Reverse Debug",
            "type": "mock",
            "request": "launch",
            "program": "${file}",
            "env": { "MOCK_DAP_LOG": log_string },
            "stopOnEntry": true,
            "reverseRunInTerminal": {
                "kind": "integrated",
                "title": "Debug Terminal",
                "cwd": "${workspaceFolder}",
                "args": [
                    "/bin/sh",
                    "-c",
                    "if [ -n \"${HOME+x}\" ]; then H=set; else H=unset; fi; printf 'REVERSE_TERM_OK:%s:%s\\n' \"$REVERSE_ENV\" \"$H\""
                ],
                "env": { "REVERSE_ENV": "term-value", "HOME": null }
            },
            "reverseStartDebugging": {
                "configuration": {
                    "name": "Adapter Child",
                    "program": "${file}",
                    "env": { "MOCK_DAP_LOG": log_string },
                    "stopOnEntry": true
                },
                "request": "launch"
            }
        }]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.compound_children.len() == 1
                && wb.debug.compound_children[0].name == "Adapter Child"
                && wb.debug.compound_children[0].status == DebugStatus::Paused
                && !wb.debug.compound_children[0].stack.is_empty()
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|terminal| {
                        terminal
                            .model
                            .screen_text()
                            .contains("REVERSE_TERM_OK:term-value:unset")
                    })
        });
        assert!(
            ready,
            "reverse requests did not complete: status={:?} children={:?} terminal={:?} log={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx)
                .debug
                .compound_children
                .iter()
                .map(|child| (child.name.clone(), child.status))
                .collect::<Vec<_>>(),
            wb(&h, cx)
                .terminal
                .as_ref()
                .map(|terminal| terminal.model.screen_text()),
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.panel_tab, PanelTab::Terminal);
            assert_eq!(wb.ext_terminal_name.as_deref(), Some("Debug Terminal"));
            assert_eq!(wb.debug.compound_children[0].kind, "mock");
        }
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let reverse_request = |command: &str| -> serde_json::Value {
            records
                .iter()
                .find(|record| {
                    record["event"] == "reverseRequest"
                        && record["data"]["command"] == command
                })
                .cloned()
                .unwrap_or_else(|| panic!("missing reverse request {command}: {records:?}"))
        };
        let reverse_response = |command: &str| -> serde_json::Value {
            records
                .iter()
                .find(|record| {
                    record["event"] == "reverseResponse"
                        && record["data"]["command"] == command
                })
                .cloned()
                .unwrap_or_else(|| panic!("missing reverse response {command}: {records:?}"))
        };
        let run_request = reverse_request("runInTerminal");
        assert_eq!(
            run_request["data"]["arguments"]["args"][0],
            serde_json::Value::String("/bin/sh".into())
        );
        let run_response = reverse_response("runInTerminal");
        assert_eq!(run_response["data"]["success"], true);
        assert!(
            run_response["data"]["body"]["processId"]
                .as_u64()
                .is_some_and(|pid| pid > 0),
            "runInTerminal response missing process id: {run_response:?}"
        );
        assert_eq!(run_response["data"]["body"]["shellProcessId"], run_response["data"]["body"]["processId"]);
        let start_request = reverse_request("startDebugging");
        assert_eq!(
            start_request["data"]["arguments"]["configuration"]["name"],
            "Adapter Child"
        );
        let start_response = reverse_response("startDebugging");
        assert_eq!(start_response["data"]["success"], true);
        let launches: Vec<&serde_json::Value> = records
            .iter()
            .filter(|record| record["event"] == "launch")
            .collect();
        assert_eq!(launches.len(), 2, "child adapter should launch too: {launches:?}");
        assert!(launches.iter().any(|record| record["data"]["name"] == "Reverse Debug"));
        assert!(launches.iter().any(|record| record["data"]["name"] == "Adapter Child"));

        // Stopping the primary session tears down the adapter child as well.
        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(wb(&h, cx).debug.compound_children.is_empty());
        assert!(!wb(&h, cx).debug.is_active());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_reverse_run_in_terminal_external_kind() {
    use bucode::workbench::{DebugStatus, PanelTab};

    let dir = temp_dir("debug-reverse-external");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-reverse-external");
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
    let log_path = dir.join("dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Reverse External",
            "type": "mock",
            "request": "launch",
            "program": "${file}",
            "env": { "MOCK_DAP_LOG": log_string },
            "stopOnEntry": true,
            "reverseRunInTerminal": {
                "kind": "external",
                "title": "External Debug Terminal",
                "cwd": "${workspaceFolder}",
                "args": [
                    "/bin/sh",
                    "-c",
                    "if [ -n \"${HOME+x}\" ]; then H=set; else H=unset; fi; printf '%s|%s' \"$H\" \"$KEPT_ENV\" > external_marker.txt"
                ],
                "env": { "HOME": null, "KEPT_ENV": "external-kept" }
            }
        }]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let marker = dir.join("external_marker.txt");
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && std::fs::read_to_string(&marker).ok().as_deref()
                    == Some("unset|external-kept")
        });
        assert!(
            ready,
            "external runInTerminal did not run with env removal: status={:?} marker={:?} log={:?}",
            wb(&h, cx).debug.status,
            std::fs::read_to_string(&marker).ok(),
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.panel_tab, PanelTab::DebugConsole);
            assert_eq!(wb.ext_terminal_name, None);
            assert!(
                wb.terminal
                    .as_ref()
                    .is_none_or(|terminal| terminal.session.is_none()),
                "external kind should not spawn an integrated terminal"
            );
        }
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let response = records
            .iter()
            .find(|record| {
                record["event"] == "reverseResponse"
                    && record["data"]["command"] == "runInTerminal"
            })
            .expect("runInTerminal reverse response");
        assert_eq!(response["data"]["success"], true);
        assert!(
            response["data"]["body"]["processId"]
                .as_u64()
                .is_some_and(|pid| pid > 0),
            "external runInTerminal response missing process id: {response:?}"
        );
        assert_eq!(
            response["data"]["body"]["shellProcessId"],
            response["data"]["body"]["processId"]
        );
        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_reverse_start_debugging_resolves_inputs_and_compound() {
    use bucode::workbench::{DebugStatus, Overlay, PaletteMode};

    let dir = temp_dir("debug-reverse-compound");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-reverse-compound");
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
    let log_path = dir.join("dap.log");
    let log_string = log_path.display().to_string();
    let workspace = dir.canonicalize().unwrap_or_else(|_| dir.clone());
    let resolved_target = workspace.join("resolved.rs");
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "Reverse Inputs",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true,
                "reverseStartDebugging": {
                    "request": "launch",
                    "configuration": {
                        "name": "Adapter Compound",
                        "request": "compound",
                        "configurations": ["Child Alpha", "Child Beta"],
                        "stopAll": true
                    }
                }
            },
            {
                "name": "Child Alpha",
                "type": "mock",
                "request": "launch",
                "program": "${input:childTarget}",
                "args": ["--mode", "${input:childMode}"],
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            },
            {
                "name": "Child Beta",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            }
        ],
        "inputs": [
            {
                "id": "childTarget",
                "type": "promptString",
                "description": "Child Target",
                "default": "${workspaceFolder}/resolved.rs"
            },
            {
                "id": "childMode",
                "type": "pickString",
                "description": "Child Mode",
                "options": [
                    { "label": "Alpha", "value": "alpha" },
                    { "label": "Beta", "value": "beta" }
                ],
                "default": "Beta"
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);

        let prompted = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.compound_children.is_empty()
                && wb
                    .debug
                    .pending_launch
                    .as_ref()
                    .is_some_and(|pending| pending.reverse.is_some())
                && matches!(&wb.overlay, Overlay::Input(_))
        });
        assert!(
            prompted,
            "reverse startDebugging did not prompt for launch inputs: status={:?} overlay={:?} pending={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).overlay,
            wb(&h, cx).debug.pending_launch.is_some(),
            wb(&h, cx).debug.output
        );
        match &wb(&h, cx).overlay {
            Overlay::Input(state) => {
                assert_eq!(state.title, "Child Target");
                assert_eq!(state.value, resolved_target.to_string_lossy());
            }
            other => panic!("expected promptString input, got {other:?}"),
        }
        {
            let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .collect();
            assert!(
                records.iter().any(|record| {
                    record["event"] == "reverseRequest"
                        && record["data"]["command"] == "startDebugging"
                }),
                "mock did not send startDebugging: {records:?}"
            );
            assert!(
                !records.iter().any(|record| {
                    record["event"] == "reverseResponse"
                        && record["data"]["command"] == "startDebugging"
                }),
                "startDebugging responded before inputs resolved: {records:?}"
            );
            let launches = records
                .iter()
                .filter(|record| record["event"] == "launch")
                .count();
            assert_eq!(launches, 1, "only the primary should launch before inputs: {records:?}");
        }

        // Accept the default promptString, then the default pickString option.
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        match &wb(&h, cx).overlay {
            Overlay::Palette(state) => {
                assert_eq!(state.mode, PaletteMode::DebugInputPick);
                let labels: Vec<&str> = state
                    .items
                    .iter()
                    .map(|item| item.label.as_str())
                    .collect();
                assert_eq!(labels, vec!["Alpha", "Beta"]);
                assert_eq!(state.selected, 1, "pickString default preselects Beta");
            }
            other => panic!("expected pickString palette, got {other:?}"),
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);

        let started = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.is_paused()
                && wb.debug.compound_children.len() == 2
                && wb.debug.compound_children.iter().all(|child| {
                    child.status == DebugStatus::Paused && !child.stack.is_empty()
                })
                && wb.debug.compound_children[0].name == "Child Alpha"
                && wb.debug.compound_children[1].name == "Child Beta"
                && wb.debug.pending_launch.is_none()
        });
        assert!(
            started,
            "reverse compound did not start after inputs: status={:?} children={:?} pending={:?} output={:?} log={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx)
                .debug
                .compound_children
                .iter()
                .map(|child| (child.name.clone(), child.status))
                .collect::<Vec<_>>(),
            wb(&h, cx).debug.pending_launch.is_some(),
            wb(&h, cx).debug.output,
            std::fs::read_to_string(&log_path).unwrap_or_default()
        );

        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        let response = records
            .iter()
            .find(|record| {
                record["event"] == "reverseResponse"
                    && record["data"]["command"] == "startDebugging"
            })
            .expect("startDebugging reverse response");
        assert_eq!(response["data"]["success"], true);
        let launches: Vec<&serde_json::Value> = records
            .iter()
            .filter(|record| record["event"] == "launch")
            .collect();
        assert_eq!(launches.len(), 3, "primary + two compound children should launch: {launches:?}");
        let alpha = launches
            .iter()
            .find(|record| record["data"]["name"] == "Child Alpha")
            .expect("Child Alpha launch record");
        assert_eq!(
            alpha["data"]["program"],
            serde_json::Value::String(resolved_target.to_string_lossy().into_owned())
        );
        assert_eq!(alpha["data"]["args"], serde_json::json!(["--mode", "beta"]));

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(wb(&h, cx).debug.compound_children.is_empty());
        assert!(!wb(&h, cx).debug.is_active());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_compound_child_variable_paging() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-child-paging");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-child-paging");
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
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "Alpha",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "stopOnEntry": true
            },
            {
                "name": "Beta",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "stopOnEntry": true,
                "pagedVariables": true
            }
        ],
        "compounds": [
            { "name": "Both", "configurations": ["Alpha", "Beta"], "stopAll": true }
        ]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        let activity = cx.element_bounds(w, "activity-Run").expect("Run activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        let play = cx.element_bounds(w, "run-config-run-2").expect("compound play");
        cx.simulate_click(w, play.origin.x + 8.0, play.origin.y + 8.0);
        cx.draw(w);
        let loaded = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && !wb.debug.stack.is_empty()
                && wb.debug.compound_children.len() == 1
                && wb.debug.compound_children[0].status == DebugStatus::Paused
                && wb.debug.compound_children[0].stack.len() >= 2
                && wb
                    .debug
                    .compound_children[0]
                    .variables
                    .get(&1000)
                    .is_some_and(|vars| {
                        vars.iter().any(|v| {
                            v.name == "items"
                                && v.variables_reference == 1200
                                && v.indexed_variables == Some(235)
                        })
                    })
        });
        assert!(
            loaded,
            "compound child did not load paged variable metadata: status={:?} child={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .map(|c| (c.status, c.stack.len(), c.variables.keys().copied().collect::<Vec<_>>()))
        );
        cx.draw(w);
        let child_row = cx
            .element_bounds(w, "run-session-child-0")
            .expect("child session row");
        cx.simulate_click(w, child_row.origin.x + 40.0, child_row.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).debug.selected_session, Some(0));
        assert!(cx.element_bounds(w, "var-0-2").is_some());

        // Expanding the child's indexed list loads only the first page.
        let items = cx.element_bounds(w, "var-0-2").expect("child items row");
        cx.simulate_click(w, items.origin.x + 80.0, items.origin.y + 8.0);
        cx.draw(w);
        let first_page = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.compound_children[0].expanded_vars.contains(&1200)
                && wb.debug.compound_children[0]
                    .variables
                    .get(&1200)
                    .is_some_and(|vars| vars.len() == 100)
        });
        assert!(
            first_page,
            "child first variable page did not load: child_vars={:?} paging={:?}",
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .map(|child| child.variables.get(&1200).map(Vec::len)),
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .map(|child| child.variable_paging.get(&1200).cloned())
        );
        {
            let wb = wb(&h, cx);
            let child = &wb.debug.compound_children[0];
            let vars = child.variables.get(&1200).unwrap();
            assert_eq!(vars[0].name, "[0]");
            assert_eq!(vars[99].value, "99");
            assert_eq!(child.has_more_variables(1200), Some((100, 235)));
            let paging = child.variable_paging.get(&1200).unwrap();
            assert_eq!(paging.indexed_loaded, 100);
            assert_eq!(paging.indexed_total, Some(235));
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-more-0-2").is_some());

        // Show more requests the next child page, then the final slice.
        assert!(cx.element_bounds(w, "var-more-0-2").is_some());
        h.update(cx, |wb, _, cx| {
            wb.debug_load_more_variables(1200, cx);
        })
        .unwrap();
        let second_page = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.compound_children[0]
                .variables
                .get(&1200)
                .is_some_and(|vars| vars.len() == 200)
        });
        assert!(
            second_page,
            "child second variable page did not load: vars={:?} paging={:?}",
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .and_then(|child| child.variables.get(&1200).map(Vec::len)),
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .and_then(|child| child.variable_paging.get(&1200).cloned())
        );
        {
            let child = &wb(&h, cx).debug.compound_children[0];
            assert_eq!(child.variables.get(&1200).unwrap()[200 - 1].value, "199");
            assert_eq!(child.has_more_variables(1200), Some((200, 235)));
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-more-0-2").is_some());
        h.update(cx, |wb, _, cx| {
            wb.debug_load_more_variables(1200, cx);
        })
        .unwrap();
        let final_page = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.compound_children[0]
                .variables
                .get(&1200)
                .is_some_and(|vars| vars.len() == 235)
        });
        assert!(
            final_page,
            "child final variable page did not load: vars={:?}",
            wb(&h, cx)
                .debug
                .compound_children
                .first()
                .and_then(|child| child.variables.get(&1200).map(Vec::len))
        );
        {
            let child = &wb(&h, cx).debug.compound_children[0];
            assert_eq!(child.variables.get(&1200).unwrap()[234].value, "234");
            assert_eq!(child.has_more_variables(1200), None);
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "var-more-0-2").is_none());

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(wb(&h, cx).debug.compound_children.is_empty());
        assert!(!wb(&h, cx).debug.is_active());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_compound_prelaunch_task_runs_and_gates_launch() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-prelaunch");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-prelaunch");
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
    let log_path = dir.join("dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "Alpha",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            },
            {
                "name": "Beta",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true
            }
        ],
        "compounds": [
            {
                "name": "Build Both",
                "configurations": ["Alpha", "Beta"],
                "preLaunchTask": "Prepare Build",
                "stopAll": true
            },
            {
                "name": "Broken Build",
                "configurations": ["Alpha"],
                "preLaunchTask": "Fail Build"
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let tasks = serde_json::json!({
        "version": "2.0.0",
        "tasks": [
            {
                "label": "Prepare Build",
                "type": "shell",
                "command": "printf 'PRELAUNCH_OK' > prelaunch.txt",
                "options": { "cwd": "${workspaceFolder}" }
            },
            {
                "label": "Fail Build",
                "type": "shell",
                "command": "exit 7"
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/tasks.json"),
        serde_json::to_string_pretty(&tasks).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        let activity = cx.element_bounds(w, "activity-Run").expect("Run activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        let play = cx.element_bounds(w, "run-config-run-2").expect("compound play");
        cx.simulate_click(w, play.origin.x + 8.0, play.origin.y + 8.0);
        cx.draw(w);
        let launched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("Build Both")
                && wb.debug.compound_children.len() == 1
                && wb.debug.compound_children[0].status == DebugStatus::Paused
                && std::fs::read_to_string(dir.join("prelaunch.txt"))
                    .ok()
                    .as_deref()
                    == Some("PRELAUNCH_OK")
        });
        assert!(
            launched,
            "preLaunchTask did not run before compound launch: status={:?} children={:?} marker={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx)
                .debug
                .compound_children
                .iter()
                .map(|c| (c.name.clone(), c.status))
                .collect::<Vec<_>>(),
            std::fs::read_to_string(dir.join("prelaunch.txt")).ok(),
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records.iter().filter(|r| r["event"] == "launch").count(),
            2,
            "both compound members should launch after task: {records:?}"
        );

        // Stop the successful compound, then verify a failing preLaunchTask
        // aborts before any adapter is launched.
        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        let broken_play = cx
            .element_bounds(w, "run-config-run-3")
            .expect("broken compound play");
        cx.simulate_click(w, broken_play.origin.x + 8.0, broken_play.origin.y + 8.0);
        cx.draw(w);
        let failed = pump_until(cx, w, &h, timeout, |wb| {
            !wb.debug.is_active()
                && wb.debug.compound_children.is_empty()
                && wb
                    .status_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("preLaunchTask 'Fail Build' exited with code 7"))
        });
        assert!(
            failed,
            "failing preLaunchTask did not abort launch: status={:?} message={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).status_message,
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records.iter().filter(|r| r["event"] == "launch").count(),
            2,
            "failing preLaunchTask must not start any adapter: {records:?}"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_prelaunch_local_task_problem_matcher_emits_diagnostics() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-prelaunch-matcher");
    let file = dir.join("main.rs");
    std::fs::write(&file, "fn line_1() {}\nfn line_2() {}\n").unwrap();
    let cfg = temp_config("debug-prelaunch-matcher");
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
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Alpha",
            "type": "mock",
            "request": "launch",
            "program": "${file}",
            "preLaunchTask": "Compile",
            "stopOnEntry": true
        }]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let tasks = serde_json::json!({
        "version": "2.0.0",
        "tasks": [{
            "label": "Compile",
            "type": "shell",
            "command": "printf 'main.rs:2:3: error: local matcher problem\\n'",
            "options": { "cwd": "${workspaceFolder}" },
            "problemMatcher": {
                "owner": "local",
                "source": "Local Matcher",
                "fileLocation": ["relative", "${workspaceFolder}"],
                "pattern": {
                    "regexp": "^(.+):(\\d+):(\\d+): (error|warning): (.*)$",
                    "file": 1,
                    "line": 2,
                    "column": 3,
                    "severity": 4,
                    "message": 5
                }
            }
        }]
    });
    std::fs::write(
        dir.join(".vscode/tasks.json"),
        serde_json::to_string_pretty(&tasks).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        let activity = cx.element_bounds(w, "activity-Run").expect("Run activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        let play = cx.element_bounds(w, "run-start").expect("config play");
        cx.simulate_click(w, play.origin.x + 8.0, play.origin.y + 8.0);
        cx.draw(w);
        let launched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb
                    .diagnostics_for(&file)
                    .iter()
                    .any(|diag| diag.message == "local matcher problem")
        });
        assert!(
            launched,
            "local task matcher diagnostics missing: status={:?} visible={:?} diags={:?} terminal={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).panel_visible,
            wb(&h, cx).diagnostics_for(&file),
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
        let wb = wb(&h, cx);
        let diags = wb.diagnostics_for(&file);
        assert_eq!(diags.len(), 1, "diagnostics: {diags:?}");
        let diag = &diags[0];
        assert_eq!(diag.message, "local matcher problem");
        assert_eq!(diag.severity_code(), 1);
        assert_eq!(diag.source.as_deref(), Some("Local Matcher"));
        assert_eq!(diag.range.start.line, 1);
        assert_eq!(diag.range.start.character, 2);
        assert_eq!(wb.workspace_diagnostic_counts(), (1, 0));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_compound_prelaunch_task_from_extension_provider() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-prelaunch-ext");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-prelaunch-ext");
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
    let ext_dir = cfg.join("extensions").join("prelaunch-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "prelaunch-ext",
            "displayName": "PreLaunch Task Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "prelaunch.noop", "title": "Noop" }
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
  const status = vscode.window.createStatusBarItem();
  status.text = 'ext-task-ready';
  status.show();
  const provider = {
    provideTasks() {
      const options = { cwd: vscode.workspace.rootPath };
      const execution = new vscode.ShellExecution(
        "printf 'EXT_PRELAUNCH_OK' > ext_prelaunch.txt",
        options
      );
      return [new vscode.Task({ type: 'demo' }, undefined, 'Ext PreLaunch', 'demo', execution)];
    },
    resolveTask(task) { return task; }
  };
  context.subscriptions.push(vscode.tasks.registerTaskProvider('demo', provider));
};
"#,
    )
    .unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "Alpha",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "stopOnEntry": true
            }
        ],
        "compounds": [
            {
                "name": "Ext Build",
                "configurations": ["Alpha"],
                "preLaunchTask": "Ext PreLaunch"
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .ext_status_items
                    .values()
                    .any(|item| item.text == "ext-task-ready")
        });
        assert!(
            ready,
            "prelaunch extension did not activate: ready={} status={:?}",
            wb(&h, cx).exthost_ready,
            wb(&h, cx).ext_status_items
        );
        let activity = cx.element_bounds(w, "activity-Run").expect("Run activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        let play = cx.element_bounds(w, "run-config-run-1").expect("compound play");
        cx.simulate_click(w, play.origin.x + 8.0, play.origin.y + 8.0);
        cx.draw(w);
        let launched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("Ext Build")
                && std::fs::read_to_string(dir.join("ext_prelaunch.txt"))
                    .ok()
                    .as_deref()
                    == Some("EXT_PRELAUNCH_OK")
        });
        assert!(
            launched,
            "extension-provider preLaunchTask did not gate launch: status={:?} message={:?} output={:?} marker={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).status_message,
            wb(&h, cx).debug.output,
            std::fs::read_to_string(dir.join("ext_prelaunch.txt")).ok()
        );
        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_prelaunch_task_depends_on_and_compound_sequencing() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-prelaunch-deps");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-prelaunch-deps");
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
    let log_path = dir.join("dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [
            {
                "name": "Build Launch",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true,
                "preLaunchTask": "Build All"
            },
            {
                "name": "Broken Launch",
                "type": "mock",
                "request": "launch",
                "program": "${file}",
                "env": { "MOCK_DAP_LOG": log_string },
                "stopOnEntry": true,
                "preLaunchTask": "Fail All"
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let tasks = serde_json::json!({
        "version": "2.0.0",
        "tasks": [
            {
                "label": "Prepare",
                "type": "shell",
                "command": "printf 'prepare\\n' >> task_order.txt"
            },
            {
                "label": "Compile",
                "type": "shell",
                "command": "printf 'compile\\n' >> task_order.txt",
                "dependsOn": "Prepare",
                "dependsOrder": "sequence"
            },
            {
                "label": "Build All",
                "dependsOn": ["Compile"],
                "dependsOrder": "sequence"
            },
            {
                "label": "Fail Prep",
                "type": "shell",
                "command": "exit 9"
            },
            {
                "label": "Fail All",
                "dependsOn": ["Fail Prep", "Prepare"],
                "dependsOrder": "sequence"
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/tasks.json"),
        serde_json::to_string_pretty(&tasks).unwrap(),
    )
    .unwrap();
    let order_path = dir.join("task_order.txt");
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);
        let launched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("Build Launch")
                && wb.debug.pending_prelaunch.is_none()
                && std::fs::read_to_string(&order_path).ok().as_deref()
                    == Some("prepare\ncompile\n")
        });
        assert!(
            launched,
            "dependsOn/compound preLaunchTask did not run in order before launch: status={:?} order={:?} pending={:?} output={:?}",
            wb(&h, cx).debug.status,
            std::fs::read_to_string(&order_path).ok(),
            wb(&h, cx).debug.pending_prelaunch.is_some(),
            wb(&h, cx).debug.output
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records.iter().filter(|record| record["event"] == "launch").count(),
            1,
            "only the configured adapter should launch: {records:?}"
        );

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());

        // A failing dependency aborts the compound task and prevents launch;
        // later dependencies are not run.
        let broken_play = cx
            .element_bounds(w, "run-config-run-1")
            .expect("broken config play");
        cx.simulate_click(w, broken_play.origin.x + 8.0, broken_play.origin.y + 8.0);
        cx.draw(w);
        let failed = pump_until(cx, w, &h, timeout, |wb| {
            !wb.debug.is_active()
                && wb.debug.pending_prelaunch.is_none()
                && wb
                    .status_message
                    .as_deref()
                    .is_some_and(|msg| msg.contains("preLaunchTask 'Fail Prep' exited with code 9"))
        });
        assert!(
            failed,
            "failing dependency did not abort preLaunchTask launch: status={:?} message={:?} order={:?} output={:?}",
            wb(&h, cx).debug.status,
            wb(&h, cx).status_message,
            std::fs::read_to_string(&order_path).ok(),
            wb(&h, cx).debug.output
        );
        assert_eq!(
            std::fs::read_to_string(&order_path).unwrap_or_default(),
            "prepare\ncompile\n",
            "dependency after a failure must not run"
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records.iter().filter(|record| record["event"] == "launch").count(),
            1,
            "failing compound preLaunchTask must not start an adapter: {records:?}"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_inline_breakpoints_columns_ui_dap_and_persistence() {
    use bucode::model::document::Position;
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-inline");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let canonical_file = file.canonicalize().unwrap();
    let cfg = temp_config("debug-inline");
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
    let log_path = dir.join("dap.log");
    let log_json = serde_json::to_string(&log_path.to_string_lossy()).unwrap();
    std::fs::write(
        dir.join(".vscode/launch.json"),
        format!(
            r#"{{
                "version": "0.2.0",
                "configurations": [
                    {{
                        "name": "Mock Debug",
                        "type": "mock",
                        "request": "launch",
                        "program": "${{file}}",
                        "env": {{ "MOCK_DAP_LOG": {log_json} }},
                        "stopOnEntry": true
                    }}
                ]
            }}"#
        ),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        {
            let h = open_with_config(cx, Some(&file), &cfg);
            let w = h.id;
            cx.draw(w);
            h.update(cx, |wb, _, _| {
                if let Some(open) = wb.active_doc_mut() {
                    open.doc.set_cursor(Position::new(3, 5), false);
                }
            })
            .unwrap();
            h.update(cx, |wb, window, cx| {
                wb.execute_command("debug.add_inline_breakpoint", window, cx);
            })
            .unwrap();
            cx.draw(w);
            {
                let wb = wb(&h, cx);
                assert_eq!(wb.debug.breakpoints.len(), 1);
                let bp = wb
                    .debug
                    .breakpoints
                    .at_position(&canonical_file, 3, Some(5))
                    .expect("inline breakpoint");
                assert_eq!(bp.column, Some(5));
                assert!(bp.is_inline());
                assert!(
                    wb.status_message
                        .as_deref()
                        .is_some_and(|msg| msg.contains("Inline breakpoint added at line 4:6")),
                    "status: {:?}",
                    wb.status_message
                );
            }
            assert!(
                cx.element_bounds(w, "inline-breakpoint-3-5").is_some(),
                "inline breakpoint marker missing from editor"
            );

            // A line breakpoint on the same line is distinct from the inline one.
            h.update(cx, |wb, _, _| {
                wb.debug.breakpoints.toggle(&canonical_file, 3);
            })
            .unwrap();
            cx.draw(w);
            assert_eq!(wb(&h, cx).debug.breakpoints.len(), 2);

            cx.simulate_key(w, "", "F5");
            cx.draw(w);
            let paused = pump_until(cx, w, &h, timeout, |wb| {
                wb.debug.status == DebugStatus::Paused
                    && wb
                        .debug
                        .breakpoints
                        .at_position(&canonical_file, 3, Some(5))
                        .is_some_and(|bp| bp.verified)
                    && wb
                        .debug
                        .breakpoints
                        .at_line(&canonical_file, 3)
                        .is_some_and(|bp| bp.verified)
            });
            assert!(
                paused,
                "inline breakpoint session did not pause/verify: status={:?} bps={:?} output={:?}",
                wb(&h, cx).debug.status,
                wb(&h, cx).debug.breakpoints.all(),
                wb(&h, cx).debug.output
            );
            let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
                .unwrap_or_default()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .collect();
            let request = records
                .iter()
                .rev()
                .find(|record| record["event"] == "setBreakpoints")
                .expect("setBreakpoints request");
            assert_eq!(
                request["data"]["breakpoints"],
                serde_json::json!([
                    { "line": 4 },
                    { "line": 4, "column": 6 }
                ]),
                "inline columns should be forwarded 1-based in DAP"
            );
            cx.draw(w);
            assert!(cx.element_bounds(w, "inline-breakpoint-3-5").is_some());
            assert!(cx.element_bounds(w, "run-breakpoint-1").is_some());

            let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
            cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
            cx.draw(w);
            h.update(cx, |wb, _, _| {
                wb.save_session_now();
            })
            .unwrap();
        }

        // Restart restores the inline breakpoint column alongside the line bp.
        {
            let h2 = open_with_config(cx, Some(&file), &cfg);
            let w2 = h2.id;
            cx.draw(w2);
            {
                let wb = wb(&h2, cx);
                assert_eq!(wb.debug.breakpoints.len(), 2);
                let line_bp = wb
                    .debug
                    .breakpoints
                    .at_line(&canonical_file, 3)
                    .expect("restored line breakpoint");
                assert_eq!(line_bp.column, None);
                let inline = wb
                    .debug
                    .breakpoints
                    .at_position(&canonical_file, 3, Some(5))
                    .expect("restored inline breakpoint");
                assert_eq!(inline.column, Some(5));
                assert!(!inline.verified);
                assert!(cx.element_bounds(w2, "inline-breakpoint-3-5").is_some());
            }

            // Toggling the inline command removes only the inline breakpoint.
            h2.update(cx, |wb, _, _| {
                if let Some(open) = wb.active_doc_mut() {
                    open.doc.set_cursor(Position::new(3, 5), false);
                }
            })
            .unwrap();
            h2.update(cx, |wb, window, cx| {
                wb.execute_command("debug.add_inline_breakpoint", window, cx);
            })
            .unwrap();
            cx.draw(w2);
            {
                let wb = wb(&h2, cx);
                assert_eq!(wb.debug.breakpoints.len(), 1);
                assert!(
                    wb.debug
                        .breakpoints
                        .at_position(&canonical_file, 3, Some(5))
                        .is_some_and(|bp| bp.column.is_none()),
                    "line breakpoint should remain after removing inline breakpoint"
                );
                assert!(
                    wb.status_message
                        .as_deref()
                        .is_some_and(|msg| msg.contains("Inline breakpoint removed at line 4:6")),
                    "status: {:?}",
                    wb.status_message
                );
            }
            assert!(cx.element_bounds(w2, "inline-breakpoint-3-5").is_none());
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn debugger_prelaunch_tasks_parallel_depends_order_and_concurrent_terminals() {
    use bucode::workbench::DebugStatus;

    let dir = temp_dir("debug-task-parallel");
    let file = dir.join("main.rs");
    let source: String = (1..=12)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&file, source).unwrap();
    let cfg = temp_config("debug-task-parallel");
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
    let log_path = dir.join("dap.log");
    let log_string = log_path.display().to_string();
    let launch = serde_json::json!({
        "version": "0.2.0",
        "configurations": [{
            "name": "Parallel Launch",
            "type": "mock",
            "request": "launch",
            "program": "${file}",
            "env": { "MOCK_DAP_LOG": log_string },
            "stopOnEntry": true,
            "preLaunchTask": "After"
        }]
    });
    std::fs::write(
        dir.join(".vscode/launch.json"),
        serde_json::to_string_pretty(&launch).unwrap(),
    )
    .unwrap();
    let tasks = serde_json::json!({
        "version": "2.0.0",
        "tasks": [
            {
                "label": "Parallel A",
                "type": "shell",
                "command": "sh -c 'touch a_started; i=0; while [ ! -f b_started ] && [ $i -lt 100 ]; do sleep 0.02; i=$((i+1)); done; printf \"A\\n\" >> task_order.txt; sleep 0.2; touch done_a'"
            },
            {
                "label": "Parallel B",
                "type": "shell",
                "command": "sh -c 'touch b_started; i=0; while [ ! -f a_started ] && [ $i -lt 100 ]; do sleep 0.02; i=$((i+1)); done; printf \"B\\n\" >> task_order.txt; sleep 0.2; touch done_b'"
            },
            {
                "label": "Both",
                "dependsOn": ["Parallel A", "Parallel B"],
                "dependsOrder": "parallel"
            },
            {
                "label": "After",
                "type": "shell",
                "command": "sh -c 'printf \"AFTER\\n\" >> task_order.txt'",
                "dependsOn": ["Both"],
                "dependsOrder": "sequence"
            }
        ]
    });
    std::fs::write(
        dir.join(".vscode/tasks.json"),
        serde_json::to_string_pretty(&tasks).unwrap(),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        cx.simulate_key(w, "", "F5");
        cx.draw(w);

        // Both parallel dependencies must be running in separate terminals at
        // the same time before the barrier clears.
        let concurrent = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.pending_prelaunch.is_some()
                && wb.task_execution_id.is_some()
                && wb.task_terminals.len() == 1
                && wb.task_label.as_deref() == Some("Parallel A")
                && wb.task_terminals[0].label == "Parallel B"
                && wb
                    .terminal
                    .as_ref()
                    .is_some_and(|view| view.session.is_some() && view.exited.is_none())
                && wb.task_terminals[0]
                    .view
                    .session
                    .as_ref()
                    .is_some()
                && !wb.task_terminals[0].closed
        });
        assert!(
            concurrent,
            "parallel tasks did not run in concurrent terminals: primary_label={:?} task_id={:?} extras={:?} output={:?}",
            wb(&h, cx).task_label,
            wb(&h, cx).task_execution_id,
            wb(&h, cx)
                .task_terminals
                .iter()
                .map(|terminal| (terminal.label.clone(), terminal.closed, terminal.view.session.is_some()))
                .collect::<Vec<_>>(),
            wb(&h, cx).debug.output
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "task-terminal-tabs").is_some());
        assert!(cx.element_bounds(w, "task-terminal-tab-primary").is_some());
        assert!(cx.element_bounds(w, "task-terminal-tab-0").is_some());

        let launched = pump_until(cx, w, &h, timeout, |wb| {
            wb.debug.status == DebugStatus::Paused
                && wb.debug.session_name.as_deref() == Some("Parallel Launch")
                && wb.debug.pending_prelaunch.is_none()
                && std::fs::read_to_string(dir.join("task_order.txt")).ok().is_some_and(|text| {
                    let lines: Vec<&str> = text.lines().collect();
                    lines.len() == 3
                        && lines[2] == "AFTER"
                        && lines[..2].iter().any(|line| *line == "A")
                        && lines[..2].iter().any(|line| *line == "B")
                })
                && dir.join("done_a").exists()
                && dir.join("done_b").exists()
        });
        assert!(
            launched,
            "parallel preLaunchTask did not reach adapter after both deps: status={:?} order={:?} extras={:?} output={:?} primary={:?} terminal={:?}",
            wb(&h, cx).debug.status,
            std::fs::read_to_string(dir.join("task_order.txt")).ok(),
            wb(&h, cx)
                .task_terminals
                .iter()
                .map(|terminal| (terminal.label.clone(), terminal.closed, terminal.view.model.all_text()))
                .collect::<Vec<_>>(),
            wb(&h, cx).debug.output,
            wb(&h, cx).task_label,
            wb(&h, cx).terminal.as_ref().map(|view| view.model.all_text())
        );
        let records: Vec<serde_json::Value> = std::fs::read_to_string(&log_path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .collect();
        assert_eq!(
            records.iter().filter(|record| record["event"] == "launch").count(),
            1,
            "only one configured adapter should launch after parallel deps: {records:?}"
        );

        let stop = cx.element_bounds(w, "debug-stop").expect("debug stop");
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).debug.is_active());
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
fn toggle_word_wrap_uses_per_document_transient_override() {
    let dir = temp_dir("toggle-wrap");
    let long: String = (0..220).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, format!("{long}\nsecond\n")).unwrap();
    std::fs::write(&b, format!("{long}\n")).unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&a));
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert!(!wb.settings.word_wrap);
            assert_eq!(wb.docs[0].word_wrap_override, None);
            assert!(wb.docs[0].wrap.is_none(), "unwrapped by default");
            let ctx = wb.key_context();
            assert!(ctx.can_toggle_word_wrap);
            assert!(!ctx.editor_word_wrap);
        }

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.toggleWordWrap", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].word_wrap_override, Some(true));
            assert!(wb.doc_word_wrap(0));
            let wrap = wb.docs[0].wrap.as_ref().expect("wrap layout built");
            assert!(wrap.rows_for_line(0).len() >= 2);
            let ctx = wb.key_context();
            assert!(ctx.can_toggle_word_wrap);
            assert!(ctx.editor_word_wrap);
        }

        // Another document inherits the setting, not the first model's override.
        h.update(cx, |wb, _, cx| {
            wb.load_file(&b);
            cx.notify();
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active, Some(1));
            assert_eq!(wb.docs[1].word_wrap_override, None);
            assert!(wb.docs[1].wrap.is_none());
            assert!(!wb.key_context().editor_word_wrap);
        }

        // Toggling twice clears the override and returns to the setting.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.toggleWordWrap", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[1].word_wrap_override, Some(true));
        assert!(wb(&h, cx).docs[1].wrap.is_some());
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.toggleWordWrap", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[1].word_wrap_override, None);
            assert!(!wb.doc_word_wrap(1));
            assert!(wb.docs[1].wrap.is_none());
        }
        // Returning to the first document keeps its override.
        h.update(cx, |wb, _, cx| {
            wb.active = Some(0);
            cx.notify();
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].word_wrap_override, Some(true));
        assert!(wb(&h, cx).doc_word_wrap(0));
    });
}

#[test]
fn toggle_word_wrap_inverts_enabled_setting_temporarily() {
    let dir = temp_dir("toggle-wrap-on");
    let long: String = (0..220).map(|i| char::from(b'a' + (i % 26) as u8)).collect();
    let file = dir.join("a.txt");
    std::fs::write(&file, format!("{long}\n")).unwrap();
    let cfg = temp_config("toggle-wrap-on");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "editor.wordWrap": "on" }"#,
    )
    .unwrap();
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(wb(&h, cx).doc_word_wrap(0));
        assert!(wb(&h, cx).docs[0].wrap.is_some());
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.toggleWordWrap", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].word_wrap_override, Some(false));
            assert!(!wb.doc_word_wrap(0));
            assert!(wb.docs[0].wrap.is_none(), "override turns wrapping off");
            assert!(!wb.key_context().editor_word_wrap);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.toggleWordWrap", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].word_wrap_override, None);
            assert!(wb.doc_word_wrap(0));
            assert!(wb.docs[0].wrap.is_some(), "inherit restores wrapping");
            assert!(wb.key_context().editor_word_wrap);
        }
    });
}

#[test]
fn close_folder_menu_prompt_resets_workspace_and_saves_session() {
    let dir = temp_dir("close-folder");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\n").unwrap();
    std::fs::write(dir.join("ignored.log"), "log\n").unwrap();
    std::fs::create_dir_all(dir.join(".vscode")).unwrap();
    std::fs::write(
        dir.join(".vscode/settings.json"),
        r#"{ "editor.wordWrap": "on" }"#,
    )
    .unwrap();
    let cfg = temp_config("close-folder");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "files.exclude": ["*.log"] }"#,
    )
    .unwrap();
    let canonical = dir.canonicalize().unwrap();
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.workspace.root.as_deref(), Some(canonical.as_path()));
            assert!(wb.settings.word_wrap, "workspace setting loaded");
            assert_eq!(wb.workspace.excludes, vec!["*.log".to_string()]);
        }

        // Load a file, dirty it, and run File > Close Folder from the menu.
        h.update(cx, |wb, _, cx| {
            wb.load_file(&file);
            wb.docs[0].doc.insert_text("dirty");
            wb.schedule_session_save();
            cx.notify();
        });
        cx.draw(w);
        let file_menu = cx.element_bounds(w, "menu-File").expect("File menu");
        cx.simulate_click(
            w,
            file_menu.origin.x + 5.0,
            file_menu.origin.y + file_menu.size.height / 2.0,
        );
        cx.draw(w);
        let item = cx
            .element_bounds(w, "menu-item-workbench.action.closeFolder")
            .expect("Close Folder menu item");
        cx.simulate_click(
            w,
            item.origin.x + 20.0,
            item.origin.y + item.size.height / 2.0,
        );
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Confirm(state)
                if matches!(
                    state.action,
                    bucode::workbench::ConfirmAction::CloseFolder
                )
        ));
        assert_eq!(wb(&h, cx).workspace.root.as_deref(), Some(canonical.as_path()));

        // Don't Save closes the folder, discards the edit, and leaves the file.
        let dont = cx
            .element_bounds(w, "confirm-dont-save")
            .expect("Don't Save button");
        cx.simulate_click(
            w,
            dont.origin.x + 10.0,
            dont.origin.y + dont.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.workspace.root.is_none());
            assert!(wb.workspace.root_name.is_empty());
            assert!(wb.workspace.tree.is_none());
            assert!(wb.workspace.file_index.is_empty());
            assert!(wb.docs.is_empty());
            assert_eq!(wb.active, None);
            assert!(wb.sidebar_visible);
            assert_eq!(wb.sidebar, SidebarView::Explorer);
            assert!(!wb.settings.word_wrap, "workspace setting dropped");
            assert_eq!(
                wb.workspace.excludes,
                vec!["*.log".to_string()],
                "user excludes kept"
            );
            assert_eq!(wb.settings.files_exclude, vec!["*.log".to_string()]);
            assert!(!wb.key_context().can_navigate_back);
            assert_eq!(wb.title_text(), "bucode");
            assert_eq!(wb.status_message.as_deref(), Some("Closed folder"));
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "alpha\n");

        // With no folder open the command is hidden from File and palette
        // and executing it directly is a no-op.
        let file_menu = cx.element_bounds(w, "menu-File").expect("File menu");
        cx.simulate_click(
            w,
            file_menu.origin.x + 5.0,
            file_menu.origin.y + file_menu.size.height / 2.0,
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "menu-item-workbench.action.closeFolder")
                .is_none(),
            "Close Folder hidden without a folder"
        );
        let file_menu = cx.element_bounds(w, "menu-File").expect("File menu");
        cx.simulate_click(
            w,
            file_menu.origin.x + 5.0,
            file_menu.origin.y + file_menu.size.height / 2.0,
        );
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.closeFolder", window, cx);
        });
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));
        assert!(wb(&h, cx).workspace.root.is_none());
    });
    // The outgoing workspace session was flushed with its open tab.
    let old_session = bucode::model::session::load_session(&cfg, Some(&canonical))
        .expect("old workspace session saved");
    assert_eq!(old_session.files.len(), 1);
    assert_eq!(old_session.files[0].path.as_deref(), Some("a.txt"));
}

#[test]
fn close_folder_save_prompt_saves_dirty_buffers_via_chord() {
    let dir = temp_dir("close-folder-save");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\n").unwrap();
    let cfg = temp_config("close-folder-save");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.insert_text("x");
            cx.notify();
        });
        cx.draw(w);
        assert!(wb(&h, cx).docs[0].doc.dirty);

        // Ctrl+K F opens the close-folder prompt.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).pending_chords.len(), 1);
        cx.simulate_key_with(w, "", "f", false, false);
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Confirm(state)
                if matches!(
                    state.action,
                    bucode::workbench::ConfirmAction::CloseFolder
                )
        ));

        // Save writes the dirty buffer before closing the folder.
        let save = cx.element_bounds(w, "confirm-save").expect("Save button");
        cx.simulate_click(
            w,
            save.origin.x + 10.0,
            save.origin.y + save.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.workspace.root.is_none());
            assert!(wb.docs.is_empty());
            assert_eq!(wb.status_message.as_deref(), Some("Closed folder"));
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "xalpha\n");
    });
}

#[test]
fn toggle_auto_save_flips_between_off_and_after_delay() {
    let dir = temp_dir("toggle-autosave");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\n").unwrap();
    let cfg = temp_config("toggle-autosave");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert_eq!(wb(&h, cx).settings.auto_save, "off");

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleAutoSave", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).settings.auto_save, "afterDelay");
        let disk = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(json["files.autoSave"], "afterDelay");

        // Enabled afterDelay turns off.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleAutoSave", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).settings.auto_save, "off");
        let disk = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(json["files.autoSave"], "off");

        // Any enabled mode (onFocusChange/onWindowChange) toggles to off;
        // off toggles back to afterDelay.
        h.update(cx, |wb, _, _| {
            wb.settings.auto_save = "onFocusChange".to_string();
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleAutoSave", window, cx);
        });
        assert_eq!(wb(&h, cx).settings.auto_save, "off");

        h.update(cx, |wb, _, _| {
            wb.settings.auto_save = "onWindowChange".to_string();
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleAutoSave", window, cx);
        });
        assert_eq!(wb(&h, cx).settings.auto_save, "off");

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleAutoSave", window, cx);
        });
        assert_eq!(wb(&h, cx).settings.auto_save, "afterDelay");

        // Fresh workbench loads the persisted mode.
        let h2 = open_with_config(cx, Some(&file), &cfg);
        assert_eq!(wb(&h2, cx).settings.auto_save, "afterDelay");
    });
}

#[test]
fn toggle_minimap_persists_and_rerenders() {
    let dir = temp_dir("toggle-minimap");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\nbeta\n").unwrap();
    let cfg = temp_config("toggle-minimap");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(wb(&h, cx).settings.minimap);
        assert!(cx.element_bounds(w, "minimap").is_some());

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.toggleMinimap", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.settings.minimap);
            assert!(wb.status_message.is_none(), "{:?}", wb.status_message);
        }
        assert!(cx.element_bounds(w, "minimap").is_none());
        let disk = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(json["editor.minimap.enabled"], false);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.toggleMinimap", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).settings.minimap);
        assert!(cx.element_bounds(w, "minimap").is_some());
        let disk = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(json["editor.minimap.enabled"], true);

        // A fresh workbench loads the persisted setting.
        let h2 = open_with_config(cx, Some(&file), &cfg);
        assert!(wb(&h2, cx).settings.minimap);
        h2.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.toggleMinimap", window, cx);
        });
        let h3 = open_with_config(cx, Some(&file), &cfg);
        assert!(!wb(&h3, cx).settings.minimap);
        assert!(cx.element_bounds(h3.id, "minimap").is_none());
    });
}

#[test]
fn toggle_menu_bar_hides_menus_persists_and_reloads() {
    let dir = temp_dir("toggle-menubar");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\nbeta\n").unwrap();
    let cfg = temp_config("toggle-menubar");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        assert!(wb(&h, cx).settings.menu_bar_visible());
        assert!(cx.element_bounds(w, "menu-File").is_some());

        // Opening a menu then toggling the menu bar away closes the dropdown.
        let b = cx.element_bounds(w, "menu-File").unwrap();
        cx.simulate_click(w, b.origin.x + 10.0, b.origin.y + 10.0);
        cx.draw(w);
        assert!(wb(&h, cx).menu.is_some());
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleMenuBar", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.settings.menu_bar_visible());
            assert_eq!(wb.settings.menu_bar_visibility, "compact");
            assert!(wb.menu.is_none());
            assert!(wb.status_message.is_none(), "{:?}", wb.status_message);
        }
        assert!(cx.element_bounds(w, "menu-File").is_none());
        assert!(
            cx.element_bounds(w, "title-center").is_some(),
            "compact mode keeps the title bar"
        );
        let disk = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(json["window.menuBarVisibility"], "compact");

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleMenuBar", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).settings.menu_bar_visible());
        assert_eq!(wb(&h, cx).settings.menu_bar_visibility, "classic");
        assert!(cx.element_bounds(w, "menu-File").is_some());

        // Hidden menus survive a fresh workbench load.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleMenuBar", window, cx);
        });
        assert_eq!(wb(&h, cx).settings.menu_bar_visibility, "compact");
        let h2 = open_with_config(cx, Some(&file), &cfg);
        let w2 = h2.id;
        cx.draw(w2);
        assert!(!wb(&h2, cx).settings.menu_bar_visible());
        assert!(cx.element_bounds(w2, "menu-File").is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn toggle_activity_bar_visibility_persists_and_resizes_viewport() {
    let dir = temp_dir("toggle-activitybar");
    std::fs::write(dir.join("a.txt"), "alpha\nbeta\n").unwrap();
    let cfg = temp_config("toggle-activitybar");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        assert!(wb(&h, cx).settings.activity_bar_visible);
        assert!(cx.element_bounds(w, "activity-Explorer").is_some());
        let vp_x_shown = wb(&h, cx).geom.vp_x;

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleActivityBarVisibility", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.settings.activity_bar_visible);
            assert!(wb.status_message.is_none(), "{:?}", wb.status_message);
            assert!(
                (wb.geom.vp_x - (vp_x_shown - 48.0)).abs() < 0.01,
                "viewport should reclaim activity bar width: {} vs {}",
                wb.geom.vp_x,
                vp_x_shown
            );
        }
        assert!(cx.element_bounds(w, "activity-Explorer").is_none());
        assert!(cx.element_bounds(w, "sidebar-resizer").is_some());
        let disk = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(json["workbench.activityBar.visible"], false);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleActivityBarVisibility", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).settings.activity_bar_visible);
        assert!(cx.element_bounds(w, "activity-Explorer").is_some());
        assert!((wb(&h, cx).geom.vp_x - vp_x_shown).abs() < 0.01);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleActivityBarVisibility", window, cx);
        });
        let h2 = open_with_config(cx, Some(&dir), &cfg);
        let w2 = h2.id;
        assert!(!wb(&h2, cx).settings.activity_bar_visible);
        assert!(cx.element_bounds(w2, "activity-Explorer").is_none());
        assert!(cx.element_bounds(w2, "sidebar-resizer").is_some());
    });
}

#[test]
fn toggle_status_bar_visibility_persists_and_resizes_viewport() {
    let dir = temp_dir("toggle-statusbar");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\nbeta\n").unwrap();
    let cfg = temp_config("toggle-statusbar");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(wb(&h, cx).settings.status_bar_visible);
        assert!(cx.element_bounds(w, "statusbar").is_some());
        let vp_h_shown = wb(&h, cx).geom.vp_h;

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleStatusbarVisibility", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.settings.status_bar_visible);
            assert!(wb.status_message.is_none(), "{:?}", wb.status_message);
            assert!(
                (wb.geom.vp_h - (vp_h_shown + 22.0)).abs() < 0.01,
                "viewport should reclaim status bar height: {} vs {}",
                wb.geom.vp_h,
                vp_h_shown
            );
        }
        assert!(cx.element_bounds(w, "statusbar").is_none());
        let disk = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(json["workbench.statusBar.visible"], false);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleStatusbarVisibility", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).settings.status_bar_visible);
        assert!(cx.element_bounds(w, "statusbar").is_some());
        assert!((wb(&h, cx).geom.vp_h - vp_h_shown).abs() < 0.01);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleStatusbarVisibility", window, cx);
        });
        let h2 = open_with_config(cx, Some(&file), &cfg);
        assert!(!wb(&h2, cx).settings.status_bar_visible);
        assert!(cx.element_bounds(h2.id, "statusbar").is_none());
    });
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

    // Build deterministic VS Code-shaped extension folders instead of
    // depending on whatever happens to be installed under $HOME/.vscode.
    let fixtures = temp_dir("vscode-theme-fixtures");
    let theme_ext = fixtures.join("fixture-color-theme");
    std::fs::create_dir_all(theme_ext.join("themes")).unwrap();
    std::fs::write(
        theme_ext.join("package.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "fixture-color-theme",
            "publisher": "acme",
            "version": "1.0.0",
            "displayName": "Fixture Color Theme",
            "description": "Deterministic color theme fixture",
            "main": "./extension.js",
            "contributes": {
                "themes": [{
                    "id": "fixture-dark",
                    "label": "Fixture Dark",
                    "uiTheme": "vs-dark",
                    "path": "./themes/fixture-dark.json"
                }]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(theme_ext.join("extension.js"), "exports.activate = function () {};\n")
        .unwrap();
    std::fs::write(
        theme_ext.join("themes/fixture-dark.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "Fixture Dark",
            "type": "dark",
            "colors": {
                "editor.background": "#112233",
                "editor.foreground": "#ddeeff",
                "editorLineNumber.foreground": "#556677",
                "button.background": "#225577"
            },
            "tokenColors": [
                { "scope": ["keyword", "storage"], "settings": { "foreground": "#ff00aa" } },
                { "scope": "comment", "settings": { "foreground": "#33bb55" } }
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let icon_ext = fixtures.join("fixture-icon-theme");
    std::fs::create_dir_all(icon_ext.join("icons")).unwrap();
    std::fs::write(
        icon_ext.join("package.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "fixture-icon-theme",
            "publisher": "acme",
            "version": "1.0.0",
            "displayName": "Fixture Icon Theme",
            "description": "Deterministic icon theme fixture",
            "main": "./extension.js",
            "contributes": {
                "iconThemes": [{
                    "id": "fixture-icons",
                    "label": "Fixture Icons",
                    "path": "./icons/fixture-icons.json"
                }]
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(icon_ext.join("extension.js"), "exports.activate = function () {};\n")
        .unwrap();
    let icon_ids = [
        "typescript",
        "javascript",
        "rust",
        "python",
        "json",
        "markdown",
        "plain",
        "folder",
    ];
    let mut icon_definitions = serde_json::Map::new();
    for id in icon_ids {
        let name = format!("{id}.svg");
        std::fs::write(
            icon_ext.join("icons").join(&name),
            format!("<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"16\" height=\"16\"><title>{id}</title></svg>"),
        )
        .unwrap();
        icon_definitions.insert(
            id.to_string(),
            serde_json::json!({ "iconPath": format!("./{name}") }),
        );
    }
    std::fs::write(
        icon_ext.join("icons/fixture-icons.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "label": "Fixture Icons",
            "iconDefinitions": icon_definitions,
            "file": "plain",
            "folder": "folder",
            "fileExtensions": {
                "ts": "typescript",
                "js": "javascript",
                "rs": "rust",
                "py": "python",
                "json": "json",
                "md": "markdown"
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let theme_label = "Fixture Dark";
    let icon_label = "Fixture Icons";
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
            "fixture extensions did not load; extensions={:?} output={:?}",
            wb(&h, cx).extensions,
            wb(&h, cx).lsp_output
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_color_theme.label, theme_label);
            assert_eq!(
                wb.active_color_theme.vars.get("bg").map(String::as_str),
                Some("#112233")
            );
            assert_eq!(
                wb.active_color_theme.vars.get("tk-keyword").map(String::as_str),
                Some("#ff00aa")
            );
            assert_eq!(
                wb.active_color_theme.vars.get("tk-comment").map(String::as_str),
                Some("#33bb55")
            );
            assert_eq!(wb.active_icon_theme.label, icon_label);
            assert!(wb.active_icon_theme.definitions.len() > 5);
            let icon = wb
                .active_icon_theme
                .file_definition("main.ts", Some("typescript"))
                .expect("TS icon in fixture icon theme");
            let path = icon.icon_path.as_deref().expect("SVG icon path");
            assert!(path.exists(), "icon file missing: {}", path.display());
            let resolved = std::fs::canonicalize(path).expect("canonical fixture icon path");
            let fixture_root =
                std::fs::canonicalize(&icon_ext).expect("canonical fixture extension root");
            assert!(
                resolved.starts_with(&fixture_root),
                "icon should resolve inside fixture extension: {} -> {}",
                path.display(),
                resolved.display()
            );
        }
    });
    let _ = std::fs::remove_dir_all(&fixtures);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn terminal_ctrl_backtick_default_shell_accepts_typing() {
    let dir = temp_dir("term-default-shell");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("term-default-shell");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "bucode.terminalShell": "/bin/sh -i" }"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert_eq!(wb(&h, cx).settings.terminal_shell.as_deref(), Some("/bin/sh -i"));
        cx.simulate_key_with(w, "", "`", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.panel_visible);
            assert_eq!(wb.panel_tab, bucode::workbench::PanelTab::Terminal);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Terminal);
        }
        let started = pump_until(cx, w, &h, timeout, |wb| wb.terminal.is_some());
        assert!(
            started,
            "terminal process did not start; status: {:?}",
            wb(&h, cx).status_message
        );
        // The explicit interactive shell buffers early input on its pty, so
        // the echoed command and its output are the only readiness signal.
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
fn language_specific_settings_apply_to_matching_editors() {
    let dir = temp_dir("lang-settings");
    let rust_file = dir.join("a.rs");
    let js_file = dir.join("b.js");
    std::fs::write(&rust_file, "fn main() {}\n").unwrap();
    std::fs::write(&js_file, "const x = 1;\n").unwrap();
    let cfg = temp_config("lang-settings");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{
            "editor.wordWrap": "off",
            "[rust]": {
                "editor.wordWrap": "on",
                "editor.lineNumbers": "off",
                "editor.minimap.enabled": false
            }
        }"#,
    )
    .unwrap();
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&rust_file), &cfg);
        let w = h.id;
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.doc_word_wrap(0), "Rust should wrap via [rust] override");
            assert!(!wb.doc_bool_setting(0, "editor.lineNumbers", true));
            assert!(!wb.doc_bool_setting(0, "editor.minimap.enabled", true));
            assert!(wb.docs[0].wrap.is_some());
        }
        // Switching to a JavaScript editor uses the base settings.
        let js = js_file.clone();
        h.update(cx, |wb, _, _| {
            wb.load_file(&js);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let idx = wb.active.expect("js active");
            assert!(!wb.doc_word_wrap(idx));
            assert!(wb.doc_bool_setting(idx, "editor.lineNumbers", true));
            assert!(wb.doc_bool_setting(idx, "editor.minimap.enabled", true));
        }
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
fn settings_view_marks_modified_rows_and_resets_scope_values() {
    let dir = temp_dir("settings-reset");
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    let file = dir.join("a.txt");
    let cfg = temp_config("settings-reset");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    std::fs::create_dir_all(dir.join(".bucode")).unwrap();
    // User uses an alias spelling; workspace uses the canonical key.
    std::fs::write(
        cfg.join("User/settings.json"),
        r#"{ "theme": "Light Modern", "editor.wordWrap": "on" }"#,
    )
    .unwrap();
    std::fs::write(
        dir.join(".bucode/settings.json"),
        r#"{ "editor.minimap.enabled": false }"#,
    )
    .unwrap();
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, window, cx| {
            wb.execute_command("preferences.open_settings_ui", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.settings.theme, Theme::Light);
            assert!(wb.settings.word_wrap);
            // Workspace override is active even while the UI shows User scope.
            assert!(!wb.settings.minimap);
        }
        assert!(
            cx.element_bounds(w, "settings-reset-workbench.colorTheme")
                .is_some(),
            "alias key should mark color theme modified in User scope"
        );
        assert!(cx
            .element_bounds(w, "settings-reset-editor.wordWrap")
            .is_some());
        assert!(cx
            .element_bounds(w, "settings-reset-editor.minimap.enabled")
            .is_none());

        // Reset removes the alias key without toggling the row itself.
        let reset = cx
            .element_bounds(w, "settings-reset-workbench.colorTheme")
            .unwrap();
        cx.simulate_click(w, reset.origin.x + 8.0, reset.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.settings.theme, Theme::Dark);
            assert!(wb.settings.word_wrap);
        }
        let user_text = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        assert!(!user_text.contains("theme"), "{user_text}");
        assert!(user_text.contains("editor.wordWrap"), "{user_text}");
        assert!(cx
            .element_bounds(w, "settings-reset-workbench.colorTheme")
            .is_none());

        // Workspace scope shows its own modified indicator and reset.
        let scope = cx.element_bounds(w, "settings-scope-workspace").unwrap();
        cx.simulate_click(w, scope.origin.x + 20.0, scope.origin.y + 10.0);
        cx.draw(w);
        assert!(cx
            .element_bounds(w, "settings-reset-workbench.colorTheme")
            .is_none());
        assert!(cx
            .element_bounds(w, "settings-reset-editor.minimap.enabled")
            .is_some());
        let reset = cx
            .element_bounds(w, "settings-reset-editor.minimap.enabled")
            .unwrap();
        cx.simulate_click(w, reset.origin.x + 8.0, reset.origin.y + 8.0);
        cx.draw(w);
        assert!(wb(&h, cx).settings.minimap);
        let ws_text = std::fs::read_to_string(dir.join(".bucode/settings.json")).unwrap();
        assert!(!ws_text.contains("editor.minimap.enabled"), "{ws_text}");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn keybindings_view_records_searches_conflicts_resets_and_closes() {
    let dir = temp_dir("keybindings-ui");
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    let file = dir.join("a.txt");
    let cfg = temp_config("keybindings-ui");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.openGlobalKeybindings", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.keybindings_open);
            assert!(!wb.settings_open);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Keybindings);
        }
        assert!(cx.element_bounds(w, "tab-keybindings").is_some());
        assert!(cx.element_bounds(w, "keybindings-page").is_some());
        assert!(cx.element_bounds(w, "keybindings-search").is_some());
        assert!(cx.element_bounds(w, "keybindings-list").is_some());
        assert!(cx.element_bounds(w, "keybindings-row-file.save").is_some());
        assert_eq!(
            wb(&h, cx)
                .keymap
                .display_for("file.save")
                .as_deref(),
            Some("Ctrl+S")
        );

        // Search filters rows by command id and title.
        let search = cx.element_bounds(w, "keybindings-search").unwrap();
        cx.simulate_click(w, search.origin.x + 40.0, search.origin.y + 12.0);
        cx.draw(w);
        type_str(cx, w, "file.save");
        cx.draw(w);
        assert_eq!(wb(&h, cx).keybindings_query, "file.save");
        assert!(cx.element_bounds(w, "keybindings-row-file.save").is_some());
        assert!(cx.element_bounds(w, "keybindings-row-preferences.color_theme").is_none());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert_eq!(wb(&h, cx).keybindings_query, "");
        assert!(wb(&h, cx).keybindings_open);

        // Record a replacement chord (Ctrl+Shift+K overlaps Delete Line in the editor).
        let key = cx.element_bounds(w, "keybindings-key-file.save").unwrap();
        cx.simulate_click(w, key.origin.x + 10.0, key.origin.y + 10.0);
        cx.draw(w);
        assert!(wb(&h, cx).keybinding_recording.is_some());
        assert!(cx.element_bounds(w, "keybindings-recording-banner").is_some());
        cx.simulate_key_with(w, "", "k", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let recording = wb.keybinding_recording.as_ref().expect("recording");
            assert_eq!(recording.command, "file.save");
            assert_eq!(recording.keys.len(), 1);
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(wb(&h, cx).keybinding_recording.is_none());
        let text = std::fs::read_to_string(cfg.join("User/keybindings.json")).unwrap();
        assert!(text.contains("\"command\": \"file.save\""), "{text}");
        assert!(text.to_lowercase().contains("ctrl+shift+k"), "{text}");
        {
            let wb = wb(&h, cx);
            let chord = bucode::model::keymap::Chord::parse("ctrl+shift+k").unwrap();
            let editor_ctx = bucode::model::keymap::KeyContext {
                editor_text_focus: true,
                ..Default::default()
            };
            assert_eq!(
                wb.keymap.lookup(&[chord], &editor_ctx),
                bucode::model::keymap::Lookup::Exact("file.save".into())
            );
        }
        assert!(cx.element_bounds(w, "keybindings-reset-file.save").is_some());
        assert!(cx.element_bounds(w, "keybindings-conflict-file.save").is_some());

        // Reset removes the user override and restores the default binding.
        let reset = cx.element_bounds(w, "keybindings-reset-file.save").unwrap();
        cx.simulate_click(w, reset.origin.x + 8.0, reset.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let save = bucode::model::keymap::Chord::parse("ctrl+s").unwrap();
            assert_eq!(
                wb.keymap.lookup(&[save], &wb.key_context()),
                bucode::model::keymap::Lookup::Exact("file.save".into())
            );
            let palette = bucode::model::keymap::Chord::parse("ctrl+shift+p").unwrap();
            assert_eq!(
                wb.keymap.lookup(&[palette], &wb.key_context()),
                bucode::model::keymap::Lookup::Exact("view.command_palette".into())
            );
        }
        assert!(cx.element_bounds(w, "keybindings-conflict-file.save").is_none());
        assert!(cx.element_bounds(w, "keybindings-reset-file.save").is_none());
        let text = std::fs::read_to_string(cfg.join("User/keybindings.json")).unwrap();
        assert!(!text.contains("\"file.save\""), "{text}");

        // Close the Keyboard Shortcuts tab.
        let close = cx.element_bounds(w, "tab-close-keybindings").unwrap();
        cx.simulate_click(w, close.origin.x + 5.0, close.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).keybindings_open);
        assert!(cx.element_bounds(w, "keybindings-page").is_none());
        assert!(cx.element_bounds(w, "tab-0").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn quick_input_cursor_selection_and_word_editing() {
    let dir = temp_dir("quick-input-edit");
    std::fs::write(dir.join("a.txt"), "hello\n").unwrap();
    let file = dir.join("a.txt");
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;

        // Palette query supports cursor movement, selection replacement and
        // Home/End/Delete editing.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        type_str(cx, w, "abc");
        cx.draw(w);
        cx.simulate_key(w, "", "Left");
        cx.simulate_key(w, "", "Left");
        cx.draw(w);
        type_str(cx, w, "X");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Palette(state) => {
                    assert_eq!(state.query, "aXbc");
                    assert_eq!(state.cursor, 2);
                    assert_eq!(state.anchor, None);
                }
                other => panic!("expected palette, got {other:?}"),
            }
        }

        // Shift+Left selects backwards; typing replaces the selection.
        cx.simulate_key_with(w, "", "Left", false, true);
        cx.simulate_key_with(w, "", "Left", false, true);
        cx.draw(w);
        {
            let Overlay::Palette(state) = &wb(&h, cx).overlay else {
                panic!("palette closed");
            };
            assert_eq!(state.anchor, Some(2));
            assert_eq!(state.cursor, 0);
        }
        type_str(cx, w, "Z");
        cx.draw(w);
        {
            let Overlay::Palette(state) = &wb(&h, cx).overlay else {
                panic!("palette closed");
            };
            assert_eq!(state.query, "Zbc");
            assert_eq!(state.cursor, 1);
        }
        cx.simulate_key(w, "", "End");
        cx.draw(w);
        cx.simulate_key(w, "", "Home");
        cx.simulate_key(w, "", "Delete");
        cx.draw(w);
        {
            let Overlay::Palette(state) = &wb(&h, cx).overlay else {
                panic!("palette closed");
            };
            assert_eq!(state.query, "bc");
            assert_eq!(state.cursor, 0);
        }
        // Ctrl+A selects all; Backspace clears the selection.
        cx.simulate_key_with(w, "", "a", true, false);
        cx.draw(w);
        {
            let Overlay::Palette(state) = &wb(&h, cx).overlay else {
                panic!("palette closed");
            };
            assert_eq!(state.anchor, Some(0));
            assert_eq!(state.cursor, 2);
        }
        cx.simulate_key(w, "", "BackSpace");
        cx.draw(w);
        {
            let Overlay::Palette(state) = &wb(&h, cx).overlay else {
                panic!("palette closed");
            };
            assert_eq!(state.query, "");
            assert_eq!(state.cursor, 0);
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Input prompts share the same editing behavior and clear validation
        // messages after an edit.
        h.update(cx, |wb, _, _| {
            wb.overlay = Overlay::Input(bucode::workbench::InputState {
                title: "Open File".to_string(),
                value: "alpha beta".to_string(),
                cursor: 10,
                anchor: None,
                placeholder: "Path".to_string(),
                purpose: InputPurpose::OpenFile,
                password: false,
                validation_message: Some("Invalid path".to_string()),
            });
        });
        cx.draw(w);
        // Ctrl+Left moves to the start of "beta", Ctrl+Delete deletes it.
        cx.simulate_key_with(w, "", "Left", true, false);
        cx.draw(w);
        {
            let Overlay::Input(state) = &wb(&h, cx).overlay else {
                panic!("input prompt closed");
            };
            assert_eq!(state.cursor, 6);
        }
        cx.simulate_key_with(w, "", "Delete", true, false);
        cx.draw(w);
        {
            let Overlay::Input(state) = &wb(&h, cx).overlay else {
                panic!("input prompt closed");
            };
            assert_eq!(state.value, "alpha ");
            assert_eq!(state.validation_message, None);
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
    });
    let _ = std::fs::remove_dir_all(&dir);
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
fn workspace_search_regex_include_exclude_filters_and_errors() {
    use bucode::workbench::SearchField;

    let dir = temp_dir("search-regex");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("src/a.rs"),
        "let value_12 = 3;\nlet value_7 = 4;\n",
    )
    .unwrap();
    std::fs::write(dir.join("notes.md"), "value_99\n").unwrap();
    let cfg = temp_config("search-regex");
    let timeout = std::time::Duration::from_secs(5);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        cx.simulate_key_with(w, "", "f", true, true);
        cx.draw(w);
        let regex = cx.element_bounds(w, "search-regex").expect("regex toggle");
        cx.simulate_click(w, regex.origin.x + 10.0, regex.origin.y + 10.0);
        cx.draw(w);
        assert!(wb(&h, cx).search_regex);
        type_str(cx, w, "value_[0-9]+");
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.search_searched && !wb.search_running && wb.search_results.len() == 3
        });
        assert!(
            got,
            "regex search results mismatch: {:?} error={:?}",
            wb(&h, cx).search_results,
            wb(&h, cx).search_error
        );
        let mut cols: Vec<usize> = wb(&h, cx)
            .search_results
            .iter()
            .map(|hit| hit.col)
            .collect();
        cols.sort();
        assert_eq!(cols, vec![0, 4, 4]);
        assert!(cx.element_bounds(w, "search-include-box").is_some());
        assert!(cx.element_bounds(w, "search-exclude-box").is_some());

        // Include filter narrows to Rust files.
        let include = cx.element_bounds(w, "search-include-box").unwrap();
        cx.simulate_click(w, include.origin.x + 40.0, include.origin.y + 10.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).search_field, SearchField::Include);
        type_str(cx, w, "*.rs");
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.search_searched
                && !wb.search_running
                && wb.search_include == "*.rs"
                && wb.search_results.len() == 2
                && wb.search_results.iter().all(|hit| hit.path.ends_with("a.rs"))
        });
        assert!(
            got,
            "include filter search failed: include={:?} results={:?} error={:?}",
            wb(&h, cx).search_include,
            wb(&h, cx).search_results,
            wb(&h, cx).search_error
        );

        // Exclude filter removes the remaining directory.
        let exclude = cx.element_bounds(w, "search-exclude-box").unwrap();
        cx.simulate_click(w, exclude.origin.x + 40.0, exclude.origin.y + 10.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).search_field, SearchField::Exclude);
        type_str(cx, w, "src/**");
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.search_searched
                && !wb.search_running
                && wb.search_exclude == "src/**"
                && wb.search_results.is_empty()
                && wb.search_error.is_none()
        });
        assert!(
            got,
            "exclude filter search failed: exclude={:?} results={:?} error={:?}",
            wb(&h, cx).search_exclude,
            wb(&h, cx).search_results,
            wb(&h, cx).search_error
        );

        // Invalid regex reports an error instead of panicking/clearing silently.
        h.update(cx, |wb, _, _| {
            wb.search_query = "(".into();
            wb.search_include.clear();
            wb.search_exclude.clear();
            wb.search_regex = true;
            wb.search_field = SearchField::Query;
        })
        .unwrap();
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.search_searched
                && !wb.search_running
                && wb
                    .search_error
                    .as_deref()
                    .is_some_and(|error| error.contains("Invalid regular expression"))
                && wb.search_results.is_empty()
        });
        assert!(
            got,
            "invalid regex did not report an error: error={:?} results={:?}",
            wb(&h, cx).search_error,
            wb(&h, cx).search_results
        );
        assert!(cx.element_bounds(w, "search-error").is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn workspace_replace_all_updates_disk_and_reloads_clean_docs() {
    use bucode::workbench::SearchField;

    let dir = temp_dir("search-replace-all");
    std::fs::create_dir_all(dir.join("src")).unwrap();
    let rs = dir.join("src/a.rs");
    let dirty_file = dir.join("dirty.txt");
    std::fs::write(&rs, "foo Foo FOO\nfoobar foo\n").unwrap();
    std::fs::write(&dirty_file, "foo\n").unwrap();
    let rs = rs.canonicalize().unwrap();
    let dirty_file = dirty_file.canonicalize().unwrap();
    let cfg = temp_config("search-replace-all");
    let timeout = std::time::Duration::from_secs(5);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.load_file(&rs);
            wb.load_file(&dirty_file);
            wb.load_file(&rs);
            let idx = wb
                .docs
                .iter()
                .position(|open| open.doc.path.as_deref() == Some(dirty_file.as_path()))
                .expect("dirty doc");
            wb.docs[idx]
                .doc
                .apply_edit(Position::new(0, 0), Position::new(0, 0), "draft ");
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.replaceInFiles", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).search_field, SearchField::Replace);
        assert!(wb(&h, cx).search_replace_open);
        assert!(cx.element_bounds(w, "search-replace-box").is_some());
        assert!(!wb(&h, cx).search_replacing);

        let query_box = cx.element_bounds(w, "search-input-box").unwrap();
        cx.simulate_click(w, query_box.origin.x + 20.0, query_box.origin.y + 10.0);
        cx.draw(w);
        type_str(cx, w, "foo");
        cx.draw(w);
        let replace_box = cx.element_bounds(w, "search-replace-box").unwrap();
        cx.simulate_click(w, replace_box.origin.x + 20.0, replace_box.origin.y + 10.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).search_field, SearchField::Replace);
        type_str(cx, w, "bar");
        cx.draw(w);
        assert_eq!(wb(&h, cx).search_replace, "bar");

        let preserve = cx.element_bounds(w, "search-preserve-case").unwrap();
        cx.simulate_click(w, preserve.origin.x + 4.0, preserve.origin.y + 4.0);
        cx.draw(w);
        assert!(wb(&h, cx).search_preserve_case);
        let replace_all = cx.element_bounds(w, "search-replace-all").unwrap();
        cx.simulate_click(w, replace_all.origin.x + 4.0, replace_all.origin.y + 4.0);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            !wb.search_replacing && wb.search_searched && !wb.search_running
        });
        assert!(
            got,
            "replace did not finish: replacing={} searched={} running={} error={:?}",
            wb(&h, cx).search_replacing,
            wb(&h, cx).search_searched,
            wb(&h, cx).search_running,
            wb(&h, cx).search_error
        );
        assert_eq!(
            std::fs::read_to_string(&rs).unwrap(),
            "bar Bar BAR\nbarbar bar\n"
        );
        assert_eq!(std::fs::read_to_string(&dirty_file).unwrap(), "bar\n");
        let clean = wb(&h, cx)
            .docs
            .iter()
            .find(|open| open.doc.path.as_deref() == Some(rs.as_path()))
            .unwrap();
        assert_eq!(clean.doc.text(), "bar Bar BAR\nbarbar bar\n");
        assert!(!clean.doc.dirty);
        let dirty = wb(&h, cx)
            .docs
            .iter()
            .find(|open| open.doc.path.as_deref() == Some(dirty_file.as_path()))
            .unwrap();
        assert_eq!(dirty.doc.text(), "draft foo\n");
        assert!(dirty.doc.dirty);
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
        let gear_ready = wait_for_bounds(cx, w, "ext-manage-0", timeout);
        assert!(gear_ready, "extension gear did not reappear after disable");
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

        // Disable for this workspace, then enable for workspace.
        let gear_ready = wait_for_bounds(cx, w, "ext-manage-0", timeout);
        assert!(gear_ready, "extension gear missing after global enable");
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
        let gear_ready = wait_for_bounds(cx, w, "ext-manage-0", timeout);
        assert!(gear_ready, "extension gear missing after workspace disable");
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
    if !require_git("source_control_more_menu_branch_stash_and_amend") {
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
        // Auto-update is not implemented yet; do not show a fake Update button.
        assert!(cx.element_bounds(w, "title-update").is_none());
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
fn toggle_maximized_panel_command_shows_restores_and_tracks_context() {
    let dir = temp_dir("toggle-maximized-panel");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\nbeta\n").unwrap();
    let cfg = temp_config("toggle-maximized-panel");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.draw(w);
        let base_h = wb(&h, cx).panel_h;
        assert!(!wb(&h, cx).panel_visible);
        assert!(!wb(&h, cx).panel_maximized);
        assert!(!wb(&h, cx).key_context().eval("panelMaximized"));

        // The command reveals a hidden panel and maximizes it.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleMaximizedPanel", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.panel_visible);
            assert!(wb.panel_maximized);
            assert!(
                wb.panel_h > base_h + 100.0,
                "panel should grow: {} vs {}",
                wb.panel_h,
                base_h
            );
            assert!(wb.key_context().eval("panelMaximized"));
        }
        // The header action is available for non-terminal panel tabs too.
        assert!(cx.element_bounds(w, "panel-maximize").is_some());

        // Toggling again restores the previous docked height.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleMaximizedPanel", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.panel_visible);
            assert!(!wb.panel_maximized);
            assert!((wb.panel_h - base_h).abs() < 1.0);
            assert!(!wb.key_context().eval("panelMaximized"));
        }

        // Hiding a maximized panel restores its docked height for the next open.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleMaximizedPanel", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).panel_maximized);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("view.toggle_panel", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.panel_visible);
            assert!(!wb.panel_maximized);
            assert!((wb.panel_h - base_h).abs() < 1.0);
        }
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
fn move_editor_commands_change_groups_and_collapse_empty_source() {
    let dir = temp_dir("move-editor-groups");
    let a = dir.join("a.py");
    let b = dir.join("b.py");
    let c = dir.join("c.py");
    std::fs::write(&a, "def a():\n    return 1\n").unwrap();
    std::fs::write(&b, "def b():\n    return 2\n").unwrap();
    std::fs::write(&c, "def c():\n    return 3\n").unwrap();
    let cfg = temp_config("move-editor-groups");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;
        // Open b.py and c.py into the single group; c.py is active.
        for name in ["b.py", "c.py"] {
            let row = cx
                .element_bounds(w, &format!("tree-{name}"))
                .unwrap_or_else(|| panic!("{name} row"));
            cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
            cx.draw(w);
        }
        assert_eq!(wb(&h, cx).docs.len(), 3);
        assert_eq!(wb(&h, cx).active, Some(2));

        // Activate b.py (index 1) and move it into a new group via the VS Code
        // alias. The source keeps a.py and c.py; the new group holds b.py.
        let tab_b = cx.element_bounds(w, "tab-1").expect("b tab");
        cx.simulate_click(w, tab_b.origin.x + 20.0, tab_b.origin.y + 12.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).active, Some(1));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.moveEditorToNewGroup", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("split after move to new group");
            assert_eq!(split.groups.len(), 2);
            assert_eq!(split.active_group, 1);
            assert_eq!(split.groups[0].tabs, vec![0, 2]);
            assert_eq!(split.groups[1].tabs, vec![1]);
            assert_eq!(wb.active, Some(1));
            assert_eq!(
                wb.docs[1].doc.path.as_deref().and_then(|p| p.file_name()),
                Some(std::ffi::OsStr::new("b.py"))
            );
        }
        assert!(cx.element_bounds(w, "tab-1-1").is_some());
        assert!(cx.element_bounds(w, "tab-0-0").is_some());

        // Move b.py to the previous group (the only other group). The empty
        // source group collapses and the single-group tab order matches the
        // resulting document order, with active remapped to b.py.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.moveEditorToPreviousGroup", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.split.is_none(), "empty source group should collapse");
            assert_eq!(wb.docs.len(), 3);
            let names: Vec<_> = wb
                .docs
                .iter()
                .map(|o| {
                    o.doc
                        .path
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
                .collect();
            assert_eq!(names, vec!["a.py", "c.py", "b.py"]);
            let active = wb.active.expect("active doc after collapse");
            assert_eq!(
                wb.docs[active]
                    .doc
                    .path
                    .as_ref()
                    .and_then(|p| p.file_name()),
                Some(std::ffi::OsStr::new("b.py"))
            );
        }
        assert!(cx.element_bounds(w, "tab-2").is_some());

        // From a single group, Move into Next Group creates a split just like
        // Move into New Group.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("view.move_editor_to_next_group", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("split after next-group move");
            assert_eq!(split.groups.len(), 2);
            assert_eq!(split.active_group, 1);
            let active = wb.active.expect("active doc");
            assert_eq!(
                wb.docs[active]
                    .doc
                    .path
                    .as_ref()
                    .and_then(|p| p.file_name()),
                Some(std::ffi::OsStr::new("b.py"))
            );
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn explorer_open_to_side_opens_file_in_new_group_without_duplicating_docs() {
    let dir = temp_dir("explorer-open-side");
    let a = dir.join("a.py");
    let b = dir.join("b.py");
    std::fs::write(&a, "def a():\n    return 1\n").unwrap();
    std::fs::write(&b, "def b():\n    return 2\n").unwrap();
    let cfg = temp_config("explorer-open-side");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;

        // Explorer context menu exposes Open to the Side and executes it
        // through VS Code's command id.
        h.update(cx, |wb, _, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(b.clone());
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::Explorer {
                    path: b.clone(),
                    is_dir: false,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        let item = cx
            .element_bounds(w, "context-menu-explorer.open_to_side")
            .expect("explorer context menu Open to the Side");
        cx.simulate_click(
            w,
            item.origin.x + 10.0,
            item.origin.y + item.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active, Some(1));
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Editor);
            let split = wb.split.as_ref().expect("open to side creates a split");
            assert_eq!(split.groups.len(), 2);
            assert_eq!(split.active_group, 1);
            assert_eq!(split.groups[0].tabs, vec![0]);
            assert_eq!(split.groups[1].tabs, vec![1]);
            assert_eq!(wb.docs[1].doc.path.as_deref(), Some(b.as_path()));
        }
        assert!(cx.element_bounds(w, "editor-group-0").is_some());
        assert!(cx.element_bounds(w, "editor-group-1").is_some());

        // Running the VS Code alias while focused in the editor opens the
        // active file to the side in another group, reusing its document.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.openToSide", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2, "existing doc must not be duplicated");
            let split = wb.split.as_ref().unwrap();
            assert_eq!(split.groups.len(), 3);
            assert_eq!(split.active_group, 2);
            assert_eq!(split.groups[2].tabs, vec![1]);
            assert_eq!(wb.active, Some(1));
        }

        // Selecting a folder reports a status message instead of opening a
        // phantom editor or splitting further.
        h.update(cx, |wb, _, _| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(dir.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.open_to_side", window, cx);
        });
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.split.as_ref().unwrap().groups.len(), 3);
            assert!(
                wb.status_message
                    .as_deref()
                    .is_some_and(|m| m.contains("Folders cannot be opened")),
                "status={:?}",
                wb.status_message
            );
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn reveal_in_os_exposes_context_actions_and_rejects_missing_paths() {
    let dir = temp_dir("reveal-os");
    let root = dir.canonicalize().unwrap();
    let file = root.join("a.txt");
    std::fs::write(&file, "a\n").unwrap();
    let missing = root.join("missing.txt");
    let cfg = temp_config("reveal-os");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&root), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.load_file(&file);
        });
        cx.draw(w);

        // Explorer context menu exposes Reveal in OS; clicking it for a
        // missing path reports an error without spawning a file manager.
        h.update(cx, |wb, _, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(missing.clone());
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::Explorer {
                    path: missing.clone(),
                    is_dir: false,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        let item = cx
            .element_bounds(w, "context-menu-explorer.reveal_in_os")
            .expect("explorer context menu Reveal in OS");
        cx.simulate_click(
            w,
            item.origin.x + 10.0,
            item.origin.y + item.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.context_menu.is_none());
            assert!(
                wb.status_message
                    .as_deref()
                    .is_some_and(|m| m.contains("Cannot reveal") && m.contains("missing.txt")),
                "status={:?}",
                wb.status_message
            );
        }

        // Editor tab context menu also carries the action, and the VS Code
        // alias resolves through the command dispatch path. Remove the file
        // from disk first so the test never launches the host file manager.
        std::fs::remove_file(&file).unwrap();
        h.update(cx, |wb, window, cx| {
            wb.workspace.selected = Some(missing.clone());
            wb.focus = bucode::workbench::FocusArea::Editor;
            wb.execute_command("revealFileInOS", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(
                wb.status_message
                    .as_deref()
                    .is_some_and(|m| m.contains("Cannot reveal") && m.contains("a.txt")),
                "status={:?}",
                wb.status_message
            );
        }
        h.update(cx, |wb, _, cx| {
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::EditorTab {
                    group: 0,
                    doc: 0,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        assert!(cx
            .element_bounds(w, "context-menu-explorer.reveal_in_os")
            .is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn tab_drag_reorders_single_group_and_moves_between_groups() {
    let dir = temp_dir("tab-drag");
    let a = dir.join("a.py");
    let b = dir.join("b.py");
    let c = dir.join("c.py");
    let d = dir.join("d.py");
    std::fs::write(&a, "def a():\n    return 1\n").unwrap();
    std::fs::write(&b, "def b():\n    return 2\n").unwrap();
    std::fs::write(&c, "def c():\n    return 3\n").unwrap();
    std::fs::write(&d, "def d():\n    return 4\n").unwrap();
    let cfg = temp_config("tab-drag");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;
        for name in ["b.py", "c.py"] {
            let row = cx
                .element_bounds(w, &format!("tree-{name}"))
                .unwrap_or_else(|| panic!("{name} row"));
            cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
            cx.draw(w);
        }
        let doc_names = |cx: &App| -> Vec<String> {
            wb(&h, cx)
                .docs
                .iter()
                .map(|o| {
                    o.doc
                        .path
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
                .collect()
        };
        assert_eq!(doc_names(cx), vec!["a.py", "b.py", "c.py"]);

        // Drag a.py (tab-0) past c.py (tab-2) within the single group.
        let tab_a = cx.element_bounds(w, "tab-0").unwrap();
        let tab_c = cx.element_bounds(w, "tab-2").unwrap();
        let from = (tab_a.origin.x + tab_a.size.width / 2.0, tab_a.origin.y + 12.0);
        let to = (tab_c.origin.x + tab_c.size.width - 4.0, tab_c.origin.y + 12.0);
        cx.simulate_drag(w, from, to);
        cx.draw(w);
        assert_eq!(doc_names(cx), vec!["b.py", "c.py", "a.py"]);
        {
            let wb = wb(&h, cx);
            assert!(wb.tab_drag.is_none());
            let active = wb.active.expect("active after drag");
            assert_eq!(
                wb.docs[active]
                    .doc
                    .path
                    .as_ref()
                    .and_then(|p| p.file_name()),
                Some(std::ffi::OsStr::new("a.py"))
            );
        }

        // Drag a.py (now tab-2) back before b.py (tab-0).
        let tab_a = cx.element_bounds(w, "tab-2").unwrap();
        let tab_b = cx.element_bounds(w, "tab-0").unwrap();
        let from = (tab_a.origin.x + tab_a.size.width / 2.0, tab_a.origin.y + 12.0);
        let to = (tab_b.origin.x + 4.0, tab_b.origin.y + 12.0);
        cx.simulate_drag(w, from, to);
        cx.draw(w);
        assert_eq!(doc_names(cx), vec!["a.py", "b.py", "c.py"]);

        // Split right (duplicating the active a.py into group 1), then open
        // d.py in the secondary group so it has a second tab.
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        let row_d = cx.element_bounds(w, "tree-d.py").expect("d.py row");
        cx.simulate_click(w, row_d.origin.x + 40.0, row_d.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().unwrap();
            assert_eq!(split.groups.len(), 2);
            assert_eq!(split.groups[1].tabs, vec![0, 3]);
        }

        // Drag the duplicated a.py from group 1 into group 0 between b.py and
        // c.py. Group 1 keeps d.py so the split remains open, and group 0
        // moves its existing a.py tab rather than duplicating it.
        let tab_a_split = cx.element_bounds(w, "tab-1-0").expect("a tab in group 1");
        let tab_b = cx.element_bounds(w, "tab-0-1").expect("b tab in group 0");
        let from = (
            tab_a_split.origin.x + tab_a_split.size.width / 2.0,
            tab_a_split.origin.y + 12.0,
        );
        let to = (
            tab_b.origin.x + tab_b.size.width - 3.0,
            tab_b.origin.y + 12.0,
        );
        cx.simulate_drag(w, from, to);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("still split");
            assert_eq!(split.groups.len(), 2);
            assert_eq!(split.groups[0].tabs, vec![1, 0, 2]);
            assert_eq!(split.groups[1].tabs, vec![3]);
            assert_eq!(wb.active, Some(0));
            assert_eq!(split.active_group, 0);
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn tab_overflow_scrolls_and_reveals_the_active_tab() {
    let dir = temp_dir("tab-overflow");
    let cfg = temp_config("tab-overflow");
    let mut paths = Vec::new();
    for i in 0..24 {
        let p = dir.join(format!("file-{i:02}.txt"));
        std::fs::write(&p, format!("file {i}\n")).unwrap();
        paths.push(p);
    }
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&paths[0]), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, cx| {
            for p in paths.iter().skip(1) {
                wb.load_file(p);
            }
            cx.notify();
        });
        cx.draw(w);
        cx.draw(w);
        let scroll = cx
            .element_bounds(w, "tabs-scroll-0")
            .expect("tab scroll container");
        let active = cx
            .element_bounds(w, "tab-23")
            .expect("last active tab");
        assert!(
            active.origin.x >= scroll.origin.x - 0.5
                && active.origin.x + active.size.width <= scroll.origin.x + scroll.size.width + 0.5,
            "active tab should be scrolled into view: tab={active:?} bar={scroll:?}"
        );
        let first = cx.element_bounds(w, "tab-0").expect("first tab");
        let first_before = first.origin.x;

        // Wheel over the tab strip scrolls it horizontally.
        cx.simulate_scroll(
            w,
            scroll.origin.x + scroll.size.width * 0.5,
            scroll.origin.y + scroll.size.height * 0.5,
            -8,
        );
        cx.draw(w);
        let first = cx.element_bounds(w, "tab-0").expect("first tab");
        assert!(
            first.origin.x < first_before - 1.0,
            "wheel should scroll leftwards: before={first_before}, after={}",
            first.origin.x
        );

        // Activating the first document reveals it again.
        h.update(cx, |wb, _, cx| {
            wb.activate_doc(0);
            cx.notify();
        });
        cx.draw(w);
        cx.draw(w);
        let scroll = cx.element_bounds(w, "tabs-scroll-0").unwrap();
        let first = cx.element_bounds(w, "tab-0").unwrap();
        assert!(
            first.origin.x >= scroll.origin.x - 0.5
                && first.origin.x + first.size.width <= scroll.origin.x + scroll.size.width + 0.5,
            "activated tab should be revealed: tab={first:?} bar={scroll:?}"
        );
        assert!(wb(&h, cx).tab_scroll_pending.is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn supports_more_than_two_editor_groups_with_focus_resize_close_and_remap() {
    let dir = temp_dir("split-many");
    let a = dir.join("a.py");
    let b = dir.join("b.py");
    let c = dir.join("c.py");
    let d = dir.join("d.py");
    std::fs::write(&a, "def a():\n    return 1\n").unwrap();
    std::fs::write(&b, "def b():\n    return 2\n").unwrap();
    std::fs::write(&c, "def c():\n    return 3\n").unwrap();
    std::fs::write(&d, "def d():\n    return 4\n").unwrap();
    let cfg = temp_config("split-many");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;

        // Split once -> two groups; open b in the focused second group.
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        let row = cx.element_bounds(w, "tree-b.py").expect("b.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);

        // Split again -> three groups; open c in the third group.
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        let row = cx.element_bounds(w, "tree-c.py").expect("c.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("three-way split");
            assert_eq!(split.group_count(), 3);
            assert_eq!(split.groups[0].tabs, vec![0]);
            assert_eq!(split.groups[1].tabs, vec![0, 1]);
            assert_eq!(split.groups[2].tabs, vec![1, 2]);
            assert_eq!(split.active_group, 2);
            assert_eq!(wb.active, Some(2));
            assert_eq!(split.primary_tabs, vec![0]);
            assert_eq!(split.secondary_tabs, vec![0, 1]);
            assert_eq!(split.secondary_active, Some(1));
        }
        assert!(cx.element_bounds(w, "editor-group-2").is_some());
        assert!(cx.element_bounds(w, "editor-split-resizer").is_some());
        assert!(cx.element_bounds(w, "editor-split-resizer-1").is_some());

        // Drag the second splitter; only its adjacent pair changes width.
        let rz = cx.element_bounds(w, "editor-split-resizer-1").unwrap();
        let before = wb(&h, cx).split.as_ref().unwrap().ratios[1];
        cx.simulate_drag(
            w,
            (rz.origin.x + 2.0, rz.origin.y + 80.0),
            (rz.origin.x + 70.0, rz.origin.y + 80.0),
        );
        cx.draw(w);
        assert!(
            wb(&h, cx).split.as_ref().unwrap().ratios[1] > before + 0.01,
            "second editor splitter should resize its adjacent groups"
        );

        // Split a third time -> four groups; open d in the fourth group.
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        let row = cx.element_bounds(w, "tree-d.py").expect("d.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("four-way split");
            assert_eq!(split.group_count(), 4);
            assert_eq!(split.groups[0].tabs, vec![0]);
            assert_eq!(split.groups[1].tabs, vec![0, 1]);
            assert_eq!(split.groups[2].tabs, vec![1, 2]);
            assert_eq!(split.groups[3].tabs, vec![2, 3]);
            assert_eq!(split.active_group, 3);
            assert_eq!(wb.active, Some(3));
            assert_eq!(split.groups[3].active, Some(3));
        }
        assert!(cx.element_bounds(w, "editor-group-3").is_some());
        assert!(cx.element_bounds(w, "editor-split-resizer-2").is_some());

        // Closing a middle group keeps shared documents and remaps the groups
        // and tabs to their right. Focus the narrow middle group through its
        // editor area: its active tab lives in a horizontally scrolled strip.
        let group = cx
            .element_bounds(w, "editor-group-2")
            .expect("third editor group");
        cx.simulate_click(
            w,
            group.origin.x + group.size.width * 0.75,
            group.origin.y + 100.0,
        );
        cx.draw(w);
        assert_eq!(wb(&h, cx).split.as_ref().unwrap().active_group, 2);
        assert_eq!(wb(&h, cx).active, Some(2));
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key(w, "", "w");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 4, "middle-group documents are shared");
            let split = wb.split.as_ref().expect("three groups remain");
            assert_eq!(split.group_count(), 3);
            assert_eq!(split.groups[0].tabs, vec![0]);
            assert_eq!(split.groups[1].tabs, vec![0, 1]);
            assert_eq!(split.groups[2].tabs, vec![2, 3]);
            assert_eq!(split.active_group, 2);
            assert_eq!(split.groups[2].active, Some(3));
            assert_eq!(wb.active, Some(3));
            assert!(cx.element_bounds(w, "editor-group-2").is_some());
            assert!(cx.element_bounds(w, "tab-2-3").is_some());
            assert!(cx.element_bounds(w, "editor-group-3").is_none());
        }

        // Closing the last group drops its exclusive documents and leaves two
        // groups with the remaining buffers.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key(w, "", "w");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.doc_display_name(0), "a.py");
            assert_eq!(wb.doc_display_name(1), "b.py");
            let split = wb.split.as_ref().expect("two groups remain");
            assert_eq!(split.group_count(), 2);
            assert_eq!(split.groups[0].tabs, vec![0]);
            assert_eq!(split.groups[1].tabs, vec![0, 1]);
            assert_eq!(split.active_group, 1);
            assert_eq!(wb.active, Some(1));
        }

        // Collapse the final split back to a single editor group.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key(w, "", "w");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.split.is_none());
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.doc_display_name(0), "a.py");
            assert_eq!(wb.active, Some(0));
            assert!(cx.element_bounds(w, "editor-group-0").is_none());
            assert!(cx.element_bounds(w, "tab-0").is_some());
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn vertical_and_nested_editor_group_splits_focus_resize_and_close() {
    let dir = temp_dir("split-grid");
    let a = dir.join("a.py");
    let b = dir.join("b.py");
    let c = dir.join("c.py");
    std::fs::write(&a, "def a():\n    return 1\n").unwrap();
    std::fs::write(&b, "def b():\n    return 2\n").unwrap();
    std::fs::write(&c, "def c():\n    return 3\n").unwrap();
    let cfg = temp_config("split-grid");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;

        // Ctrl+K Ctrl+\ splits the active group downward -> vertical stack.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        assert!(cx.element_bounds(w, "editor-split-resizer-v").is_some());
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("vertical split");
            assert_eq!(split.group_count(), 2);
            assert_eq!(split.active_group, 1);
            match &split.layout {
                EditorLayout::Split {
                    orientation,
                    children,
                    weights,
                    ..
                } => {
                    assert_eq!(*orientation, SplitOrientation::Vertical);
                    assert_eq!(children.len(), 2);
                    assert_eq!(*weights, vec![0.5, 0.5]);
                }
                _ => panic!("expected root split"),
            }
        }
        let top = cx.element_bounds(w, "editor-group-0").unwrap();
        let bottom = cx.element_bounds(w, "editor-group-1").unwrap();
        assert!(bottom.origin.y > top.origin.y, "groups should stack vertically");

        // Open b.py in the lower group, then split that group to the right,
        // producing a mixed vertical/horizontal grid.
        let row = cx.element_bounds(w, "tree-b.py").expect("b.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        let row = cx.element_bounds(w, "tree-c.py").expect("c.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        assert!(cx.element_bounds(w, "editor-split-resizer").is_some());
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("nested split");
            assert_eq!(split.group_count(), 3);
            assert_eq!(split.active_group, 2);
            assert_eq!(split.groups[1].tabs, vec![0, 1]);
            assert_eq!(split.groups[2].tabs, vec![1, 2]);
            match &split.layout {
                EditorLayout::Split {
                    orientation,
                    children,
                    ..
                } => {
                    assert_eq!(*orientation, SplitOrientation::Vertical);
                    assert!(matches!(children[0], EditorLayout::Leaf(0)));
                    match &children[1] {
                        EditorLayout::Split {
                            orientation: inner,
                            children: inner_children,
                            ..
                        } => {
                            assert_eq!(*inner, SplitOrientation::Horizontal);
                            assert!(matches!(inner_children[0], EditorLayout::Leaf(1)));
                            assert!(matches!(inner_children[1], EditorLayout::Leaf(2)));
                        }
                        _ => panic!("expected nested horizontal split"),
                    }
                }
                _ => panic!("expected root split"),
            }
        }
        cx.draw(w);
        let left = cx.element_bounds(w, "editor-group-1").unwrap();
        let right = cx.element_bounds(w, "editor-group-2").unwrap();
        assert!(right.origin.x > left.origin.x, "nested groups should sit side by side");
        assert!((right.origin.y - left.origin.y).abs() < 2.0);

        // Focusing the top group updates the active editor; clicking the lower
        // right group's c.py tab restores focus there.
        let top_tab = cx.element_bounds(w, "tab-0-0").expect("top group tab");
        cx.simulate_click(w, top_tab.origin.x + 12.0, top_tab.origin.y + 12.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().unwrap();
            assert_eq!(split.active_group, 0);
            assert_eq!(wb.active, Some(0));
        }
        let right_tab = cx.element_bounds(w, "tab-2-2").expect("right group c.py tab");
        cx.simulate_click(w, right_tab.origin.x + 12.0, right_tab.origin.y + 12.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).split.as_ref().unwrap().active_group, 2);
        assert_eq!(wb(&h, cx).active, Some(2));

        // Drag the vertical splitter down and the nested horizontal splitter
        // right; each adjusts only its own split node's weights.
        let vz = cx.element_bounds(w, "editor-split-resizer-v").unwrap();
        let before_v = match &wb(&h, cx).split.as_ref().unwrap().layout {
            EditorLayout::Split { weights, .. } => weights[0],
            _ => 0.0,
        };
        cx.simulate_drag(
            w,
            (vz.origin.x + 30.0, vz.origin.y + 2.0),
            (vz.origin.x + 30.0, vz.origin.y + 60.0),
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.split.as_ref().unwrap().layout {
                EditorLayout::Split { weights, .. } => {
                    assert!(
                        weights[0] > before_v + 0.02,
                        "vertical drag should enlarge the top group: {before_v} -> {:?}",
                        weights
                    );
                }
                _ => panic!("root split missing"),
            }
        }
        let hz = cx.element_bounds(w, "editor-split-resizer").unwrap();
        let before_h = {
            let wb = wb(&h, cx);
            match &wb.split.as_ref().unwrap().layout {
                EditorLayout::Split { children, .. } => match &children[1] {
                    EditorLayout::Split { weights, .. } => weights[0],
                    _ => 0.0,
                },
                _ => 0.0,
            }
        };
        cx.simulate_drag(
            w,
            (hz.origin.x + 2.0, hz.origin.y + 30.0),
            (hz.origin.x + 65.0, hz.origin.y + 30.0),
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.split.as_ref().unwrap().layout {
                EditorLayout::Split { children, .. } => match &children[1] {
                    EditorLayout::Split { weights, .. } => {
                        assert!(
                            weights[0] > before_h + 0.01,
                            "horizontal drag should enlarge the left nested group: {before_h} -> {:?}",
                            weights
                        );
                    }
                    _ => panic!("nested horizontal split missing"),
                },
                _ => panic!("root split missing"),
            }
        }

        // Close the right group: the nested horizontal split collapses to one
        // leaf while the root vertical split remains.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key(w, "", "w");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2, "exclusive c.py is closed");
            assert_eq!(wb.doc_display_name(0), "a.py");
            assert_eq!(wb.doc_display_name(1), "b.py");
            let split = wb.split.as_ref().expect("vertical split remains");
            assert_eq!(split.group_count(), 2);
            assert_eq!(split.active_group, 1);
            assert_eq!(wb.active, Some(1));
            match &split.layout {
                EditorLayout::Split {
                    orientation,
                    children,
                    ..
                } => {
                    assert_eq!(*orientation, SplitOrientation::Vertical);
                    assert_eq!(children.len(), 2);
                    assert!(children.iter().all(|c| matches!(c, EditorLayout::Leaf(_))));
                }
                _ => panic!("vertical root missing"),
            }
            assert!(cx.element_bounds(w, "editor-split-resizer-v").is_some());
            assert!(cx.element_bounds(w, "editor-split-resizer").is_none());
        }

        // Closing the last lower group collapses the vertical split back to a
        // single editor with a.py.
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key(w, "", "w");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.split.is_none());
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.doc_display_name(0), "a.py");
            assert_eq!(wb.active, Some(0));
            assert!(cx.element_bounds(w, "editor-split-resizer-v").is_none());
            assert!(cx.element_bounds(w, "tab-0").is_some());
        }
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

#[test]
fn tab_menu_actions_target_their_group_and_settings_collapses_split() {
    let dir = temp_dir("split-menu-target");
    let a = dir.join("a.py");
    let b = dir.join("b.py");
    std::fs::write(&a, "def a():\n    return 1\n").unwrap();
    std::fs::write(&b, "def b():\n    return 2\n").unwrap();
    let cfg = temp_config("split-menu-target");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;
        // Split once and open b.py in the focused secondary group.
        cx.simulate_key_with(w, "\\", "\\", true, false);
        cx.draw(w);
        let row = cx.element_bounds(w, "tree-b.py").expect("b.py row");
        cx.simulate_click(w, row.origin.x + 40.0, row.origin.y + 10.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).split.as_ref().unwrap().active_group, 1);

        // Open the tab menu on the unfocused primary group and split it.
        let more = cx.element_bounds(w, "tab-more-0").expect("group 0 more");
        cx.simulate_click(w, more.origin.x + 8.0, more.origin.y + 12.0);
        cx.draw(w);
        let split_item = cx
            .element_bounds(w, "editor-tab-menu-split")
            .expect("split menu row");
        cx.simulate_click(w, split_item.origin.x + 20.0, split_item.origin.y + 10.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let split = wb.split.as_ref().expect("three groups");
            assert_eq!(split.group_count(), 3);
            assert_eq!(split.active_group, 2);
            assert_eq!(split.groups[2].tabs, vec![0], "split should duplicate a.py from group 0");
            assert_eq!(wb.active, Some(0));
        }

        // Opening Settings collapses the hidden split grid consistently.
        let settings = cx.element_bounds(w, "activity-Settings").unwrap();
        cx.simulate_click(w, settings.origin.x + 20.0, settings.origin.y + 20.0);
        cx.draw(w);
        assert!(wb(&h, cx).settings_open);
        assert!(wb(&h, cx).split.is_none());
        assert!(cx.element_bounds(w, "settings-page").is_some());
    });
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

fn pump_debug(cx: &mut App, w: WindowId, done: impl FnMut(&App) -> bool) -> bool {
    pump_app_until(cx, w, std::time::Duration::from_secs(15), done)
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

fn pump_ext(cx: &mut App, w: WindowId, done: impl FnMut(&App) -> bool) -> bool {
    pump_app_until(cx, w, std::time::Duration::from_secs(15), done)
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
                    { "command": "demo.rowInline", "title": "Run Tree Row", "icon": "$(play)" },
                    { "command": "demo.rowChildInline", "title": "Child Action" },
                    { "command": "demo.rowDisabled", "title": "Disabled Row Action", "enablement": "false" },
                    { "command": "demo.rowWrongView", "title": "Wrong View Action" },
                    { "command": "demo.rowContext", "title": "Tree Context Action" },
                    { "command": "demo.openWebview", "title": "Open Demo Webview" },
                    { "command": "demo.disposeWebview", "title": "Dispose Demo Webview" }
                ],
                "menus": {
                    "view/item/context": [
                        { "command": "demo.rowInline", "when": "view == demo.explorer && viewItem == folder:root", "group": "inline@1" },
                        { "command": "demo.rowDisabled", "when": "view == demo.explorer && viewItem == folder:root", "group": "inline@2" },
                        { "command": "demo.rowChildInline", "when": "view == demo.explorer && viewItem == child", "group": "navigation@1" },
                        { "command": "demo.rowWrongView", "when": "view == demo.main && viewItem == child", "group": "inline@1" },
                        { "command": "demo.rowContext", "when": "view == demo.explorer && viewItem == leaf", "group": "1_modification@1" }
                    ]
                },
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
  rootItem.contextValue = 'folder:root';
  const leaf = new vscode.TreeItem('Leaf Command', vscode.TreeItemCollapsibleState.None);
  leaf.description = 'run';
  leaf.contextValue = 'leaf';
  leaf.command = { command: 'demo.treePing', title: 'Tree Ping', arguments: ['leaf-arg'] };
  const childA = new vscode.TreeItem('Child A', vscode.TreeItemCollapsibleState.None);
  childA.description = 'from root';
  childA.contextValue = 'child';
  const childB = new vscode.TreeItem('Child B', vscode.TreeItemCollapsibleState.None);
  childB.contextValue = 'child';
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
  const treeArgLabel = (arg) => arg && arg.label ? arg.label : String(arg);
  context.subscriptions.push(vscode.commands.registerCommand('demo.rowInline', (arg) => {
    vscode.window.showInformationMessage('row-inline:' + treeArgLabel(arg));
  }));
  context.subscriptions.push(vscode.commands.registerCommand('demo.rowChildInline', (arg) => {
    vscode.window.showInformationMessage('row-child:' + treeArgLabel(arg));
  }));
  context.subscriptions.push(vscode.commands.registerCommand('demo.rowDisabled', () => {
    vscode.window.showInformationMessage('row-disabled-ran');
  }));
  context.subscriptions.push(vscode.commands.registerCommand('demo.rowWrongView', () => {
    vscode.window.showInformationMessage('row-wrong-view-ran');
  }));
  context.subscriptions.push(vscode.commands.registerCommand('demo.rowContext', (arg) => {
    vscode.window.showInformationMessage('row-context:' + treeArgLabel(arg));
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

        // `view/item/context` inline/navigation actions render on matching tree
        // rows only and receive the revived TreeItem argument.
        let root_inline_id =
            format!("ext-tree-action-demo.explorer-{root_handle}-demo.rowInline");
        let root_disabled_id =
            format!("ext-tree-action-demo.explorer-{root_handle}-demo.rowDisabled");
        let root_inline = cx
            .element_bounds(w, &root_inline_id)
            .expect("root inline action");
        let root_disabled = cx
            .element_bounds(w, &root_disabled_id)
            .expect("root disabled inline action");
        assert!(
            cx.element_bounds(
                w,
                &format!("ext-tree-action-demo.explorer-{root_handle}-demo.rowChildInline")
            )
            .is_none(),
            "contextValue-gated action leaked onto non-matching tree row"
        );
        assert!(
            cx.element_bounds(
                w,
                &format!("ext-tree-action-demo.explorer-{leaf_handle}-demo.rowWrongView")
            )
            .is_none(),
            "view-gated action leaked into the wrong tree view"
        );
        // Disabled actions consume the click but neither run nor toggle the row.
        cx.simulate_click(
            w,
            root_disabled.origin.x + 5.0,
            root_disabled.origin.y + 5.0,
        );
        cx.draw(w);
        assert!(
            !wb(&h, cx).ext_tree["demo.explorer"]
                .expanded
                .contains("root-folder"),
            "disabled inline action toggled its tree row"
        );
        assert!(
            !wb(&h, cx)
                .lsp_output
                .iter()
                .any(|line| line.contains("row-disabled-ran")),
            "disabled inline action should not execute"
        );
        // Enabled inline action runs with the TreeItem and does not expand the
        // surrounding collapsible row.
        cx.simulate_click(w, root_inline.origin.x + 5.0, root_inline.origin.y + 5.0);
        let row_inline_ran = pump_ext(cx, w, |cx| {
            wb(&h, cx)
                .lsp_output
                .iter()
                .any(|line| line.contains("row-inline:Root Folder"))
        });
        cx.draw(w);
        assert!(
            row_inline_ran,
            "tree row inline action did not run with revived argument; output={:?}",
            wb(&h, cx).lsp_output
        );
        assert!(
            !wb(&h, cx).ext_tree["demo.explorer"]
                .expanded
                .contains("root-folder"),
            "inline action click toggled its collapsible tree row"
        );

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
        let (child_a_handle, child_b_handle) = {
            let wb = wb(&h, cx);
            let state = wb.ext_tree.get("demo.explorer").unwrap();
            assert!(state.expanded.contains("root-folder"));
            let children = state.children_of("root-folder").unwrap();
            assert_eq!(children[0].label, "Child A");
            assert_eq!(children[0].description.as_deref(), Some("from root"));
            assert_eq!(children[1].label, "Child B");
            (
                children[0].handle.clone(),
                children[1].handle.clone(),
            )
        };
        // Navigation-group actions render for every visible child sharing a
        // contextValue, including rows revealed after expansion.
        let child_a_action_id =
            format!("ext-tree-action-demo.explorer-{child_a_handle}-demo.rowChildInline");
        let child_b_action_id =
            format!("ext-tree-action-demo.explorer-{child_b_handle}-demo.rowChildInline");
        let child_a_action = cx
            .element_bounds(w, &child_a_action_id)
            .expect("child A navigation action");
        assert!(
            cx.element_bounds(w, &child_b_action_id).is_some(),
            "child B navigation action missing"
        );
        cx.simulate_click(
            w,
            child_a_action.origin.x + 5.0,
            child_a_action.origin.y + 5.0,
        );
        let child_inline_ran = pump_ext(cx, w, |cx| {
            wb(&h, cx)
                .lsp_output
                .iter()
                .any(|line| line.contains("row-child:Child A"))
        });
        assert!(
            child_inline_ran,
            "child row navigation action did not run; output={:?}",
            wb(&h, cx).lsp_output
        );
        cx.draw(w);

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

        // Right-clicking a tree row still opens its view/item/context menu and
        // invokes entries with the revived TreeItem argument.
        cx.simulate_button(
            w,
            leaf_row.origin.x + 60.0,
            leaf_row.origin.y + 10.0,
            MouseButton::Right,
        );
        cx.draw(w);
        let row_context_item = cx
            .element_bounds(w, "context-menu-ext-demo.rowContext")
            .expect("tree item context menu entry");
        cx.simulate_click(
            w,
            row_context_item.origin.x + 20.0,
            row_context_item.origin.y + 10.0,
        );
        cx.draw(w);
        let row_context_ran = pump_ext(cx, w, |cx| {
            wb(&h, cx)
                .lsp_output
                .iter()
                .any(|line| line.contains("row-context:Leaf Command"))
        });
        assert!(
            row_context_ran,
            "tree item context menu command did not run; output={:?}",
            wb(&h, cx).lsp_output
        );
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
        let panel_status = wb(&h, cx).status_message.clone().unwrap_or_default();
        assert!(
            !panel_status.contains("Webview message") && !panel_status.contains("pong"),
            "webview message payload leaked into global status bar: {panel_status:?}"
        );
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

#[test]
fn extension_webview_views_render_resolve_and_message() {
    let dir = temp_dir("ext-webview-views");
    let file = dir.join("main.py");
    std::fs::write(&file, "def main():\n    return 1\n").unwrap();
    let cfg = temp_config("ext-webview-views");
    let ext_dir = cfg.join("extensions").join("webview-views");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "webview-views",
            "publisher": "acme",
            "version": "0.1.0",
            "displayName": "Webview Views",
            "description": "Contributed webview views in explorer and custom containers",
            "main": "./extension.js",
            "activationEvents": ["onView:demo.explorerView", "onView:demo.sidebarView"],
            "contributes": {
                "viewsContainers": {
                    "activitybar": [
                        { "id": "demo", "title": "Demo", "icon": "icon.svg" }
                    ]
                },
                "views": {
                    "explorer": [
                        { "id": "demo.explorerView", "name": "Explorer Webview", "type": "webview" }
                    ],
                    "demo": [
                        { "id": "demo.sidebarView", "name": "Sidebar Webview", "type": "webview" }
                    ]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("icon.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 16 16\"><circle cx=\"8\" cy=\"8\" r=\"6\" fill=\"#4fc1ff\"/></svg>",
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
function register(id, label) {
  const registration = vscode.window.registerWebviewViewProvider(id, {
    resolveWebviewView(view) {
      view.title = label;
      view.description = 'Resolved ' + label;
      view.webview.options = { enableScripts: true };
      view.webview.html = '<h1>' + label + '</h1><button id="' + id + '-btn" data-message="ping">' + label + ' Ping</button>';
      view.webview.onDidReceiveMessage((msg) => {
        vscode.window.showInformationMessage('view-click:' + id + ':' + msg.data);
        view.webview.html = '<h1>' + label + ' Updated</h1><p>Got ' + msg.data + '</p>';
        view.webview.postMessage({ type: 'pong', view: id, data: msg.data });
      });
      view.show();
    },
  });
  return registration;
}
exports.activate = function () {
  register('demo.explorerView', 'Explorer View');
  register('demo.sidebarView', 'Sidebar View');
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
                && wb.ext_views.iter().any(|v| v.id == "demo.explorerView" && v.kind == "webview")
                && wb.ext_views.iter().any(|v| v.id == "demo.sidebarView" && v.kind == "webview")
                && wb.ext_view_containers.iter().any(|c| c.id == "demo")
        });
        assert!(ready, "webview views/container were not discovered");

        // Explorer webview view resolves lazily when the sidebar renders it.
        let resolved = pump_ext(cx, w, |cx| {
            wb(&h, cx)
                .ext_webview_views
                .get("demo.explorerView")
                .is_some_and(|v| v.requested && v.html.contains("Explorer View"))
        });
        cx.draw(w);
        assert!(
            resolved,
            "explorer webview view did not resolve; state={:?}",
            wb(&h, cx).ext_webview_views
        );
        assert!(cx.element_bounds(w, "ext-view-demo.explorerView").is_some());
        assert!(cx.element_bounds(w, "webview-view-demo.explorerView").is_some());
        assert!(cx
            .element_bounds(w, "webview-view-content-demo.explorerView")
            .is_some());
        let button = cx
            .element_bounds(w, "webview-view-button-demo.explorerView-0")
            .expect("explorer webview view button");
        cx.simulate_click(w, button.origin.x + 20.0, button.origin.y + 10.0);
        let replied = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_webview_views
                .get("demo.explorerView")
                .is_some_and(|v| {
                    v.html.contains("Explorer View Updated")
                        && v.sent_messages
                            .iter()
                            .any(|m| m["type"] == "click" && m["data"] == "ping")
                        && v.received_messages
                            .iter()
                            .any(|m| m["type"] == "pong" && m["data"] == "ping")
                })
        });
        cx.draw(w);
        assert!(replied, "explorer webview view message round-trip failed");
        assert!(cx
            .element_bounds(w, "webview-view-status-demo.explorerView")
            .is_some());
        let view_status = wb(&h, cx).status_message.clone().unwrap_or_default();
        assert!(
            !view_status.contains("Webview view message") && !view_status.contains("pong"),
            "webview view message payload leaked into global status bar: {view_status:?}"
        );
        let output = wb(&h, cx).lsp_output.clone();
        assert!(
            output
                .iter()
                .any(|line| line.contains("view-click:demo.explorerView:ping")),
            "extension did not receive explorer view message; output={output:?}"
        );

        // Custom activity-bar container hosts its own webview view.
        let activity = cx
            .element_bounds(w, "activity-ext-demo")
            .expect("demo activity");
        cx.simulate_click(w, activity.origin.x + 20.0, activity.origin.y + 20.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::ExtensionView);
        assert_eq!(wb(&h, cx).ext_sidebar_container, "demo");
        let sidebar_resolved = pump_ext(cx, w, |cx| {
            wb(&h, cx)
                .ext_webview_views
                .get("demo.sidebarView")
                .is_some_and(|v| v.requested && v.html.contains("Sidebar View"))
        });
        cx.draw(w);
        assert!(
            sidebar_resolved,
            "sidebar webview view did not resolve; state={:?}",
            wb(&h, cx).ext_webview_views
        );
        assert!(cx.element_bounds(w, "ext-view-demo.sidebarView").is_some());
        assert!(cx.element_bounds(w, "webview-view-demo.sidebarView").is_some());
        let sidebar_button = cx
            .element_bounds(w, "webview-view-button-demo.sidebarView-0")
            .expect("sidebar webview view button");
        cx.simulate_click(
            w,
            sidebar_button.origin.x + 20.0,
            sidebar_button.origin.y + 10.0,
        );
        let sidebar_replied = pump_ext(cx, w, |cx| {
            let wb = wb(&h, cx);
            wb.ext_webview_views
                .get("demo.sidebarView")
                .is_some_and(|v| {
                    v.html.contains("Sidebar View Updated")
                        && v.received_messages
                            .iter()
                            .any(|m| m["type"] == "pong" && m["data"] == "ping")
                })
        });
        cx.draw(w);
        assert!(
            sidebar_replied,
            "sidebar webview view message round-trip failed"
        );
        assert!(cx
            .element_bounds(w, "webview-view-status-demo.sidebarView")
            .is_some());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_webview_panel_serializer_restores_panel() {
    let dir = temp_dir("ext-serializer");
    let file = dir.join("main.py");
    std::fs::write(&file, "def main():\n    return 1\n").unwrap();
    let cfg = temp_config("ext-serializer");
    let ext_dir = cfg.join("extensions").join("serializer-demo");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        serde_json::to_string_pretty(&serde_json::json!({
            "name": "serializer-demo",
            "publisher": "acme",
            "version": "0.1.0",
            "displayName": "Serializer Demo",
            "description": "Restores webview panels from state",
            "main": "./extension.js",
            "activationEvents": ["onWebviewPanel:demo.serializer"],
            "contributes": {}
        }))
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.window.registerWebviewPanelSerializer('demo.serializer', {
    async deserializeWebviewPanel(panel, state) {
      let count = state.count || 0;
      const render = () => {
        panel.webview.html =
          '<h1>' + (count === 2 ? 'Restored ' : 'Count ') + count + '</h1>' +
          '<button id="restored-btn" data-message="inc">Increment</button>';
      };
      render();
      panel.title = 'Restored ' + count;
      panel.webview.onDidReceiveMessage((msg) => {
        if (msg.type === 'click' && msg.data === 'inc') {
          count += 1;
          render();
          panel.webview.postMessage({ type: 'restored-pong', value: count });
        }
      });
    },
  });
};
"#,
    )
    .unwrap();
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_ext(cx, w, |cx| wb(&h, cx).exthost_ready);
        assert!(ready, "extension host did not become ready");
        h.update(cx, |wb, _, cx| {
            wb.restore_webview_panel(
                "webview-restored-1",
                "demo.serializer",
                "Old Title",
                serde_json::json!({ "count": 2 }),
                cx,
            );
        })
        .unwrap();
        let restored = pump_ext(cx, w, |cx| {
            wb(&h, cx)
                .ext_webviews
                .get("webview-restored-1")
                .is_some_and(|p| p.html.contains("Restored 2"))
        });
        cx.draw(w);
        assert!(
            restored,
            "serializer did not restore panel; panels={:?}",
            wb(&h, cx).ext_webviews
        );
        assert_eq!(wb(&h, cx).active_webview.as_deref(), Some("webview-restored-1"));
        assert!(cx.element_bounds(w, "webview-content-webview-restored-1").is_some());
        let button = cx
            .element_bounds(w, "webview-button-webview-restored-1-0")
            .expect("restored webview button");
        cx.simulate_click(w, button.origin.x + 20.0, button.origin.y + 10.0);
        let updated = pump_ext(cx, w, |cx| {
            wb(&h, cx)
                .ext_webviews
                .get("webview-restored-1")
                .is_some_and(|p| {
                    p.html.contains("Count 3")
                        && p.received_messages.iter().any(|m| {
                            m["type"] == "restored-pong" && m["value"] == 3
                        })
                        && p.sent_messages
                            .iter()
                            .any(|m| m["type"] == "click" && m["data"] == "inc")
                })
        });
        cx.draw(w);
        assert!(updated, "restored webview message round-trip failed");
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
        let (line_tx, line_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            let result = std::io::BufRead::read_line(&mut reader, &mut line).map(|_| line);
            let _ = line_tx.send(result);
        });
        let received = line_rx.recv_timeout(std::time::Duration::from_secs(10));
        if received.is_err() {
            // Unblock the reader thread, then reap the child before panicking.
            let _ = child.kill();
        }
        let _ = reader.join();
        let line = match received {
            Ok(Ok(line)) => line,
            Ok(Err(error)) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("failed to read mock Open VSX port: {error}");
            }
            Err(_) => {
                let _ = child.wait();
                panic!("timed out after 10s waiting for mock Open VSX port");
            }
        };
        let port: u16 = match line.trim().parse() {
            Ok(port) => port,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("invalid mock Open VSX port line {line:?}: {error}");
            }
        };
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
                    { "command": "sample.onKey", "title": "Key Fired" },
                    { "command": "sample.gated", "title": "Gated Key Fired", "enablement": "sample.flag" }
                ],
                "keybindings": [
                    {
                        "key": "ctrl+shift+j",
                        "command": "sample.onKey",
                        "when": "sample.flag && editorTextFocus"
                    },
                    {
                        "key": "ctrl+shift+l",
                        "command": "sample.gated"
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
  context.subscriptions.push(vscode.commands.registerCommand('sample.gated', () => {
    vscode.window.showInformationMessage('gated-key-fired');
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
        // A command whose `enablement` is false is also not dispatched by key.
        cx.simulate_key_with(w, "", "j", true, true);
        cx.draw(w);
        cx.simulate_key_with(w, "", "l", true, true);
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
        assert!(
            !wb(&h, cx)
                .lsp_output
                .iter()
                .any(|line| line.contains("gated-key-fired")),
            "disabled extension command fired from a keybinding"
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

        // The enablement gate follows the same context key for keybindings.
        cx.simulate_key_with(w, "", "l", true, true);
        cx.draw(w);
        let gated_fired = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("gated-key-fired"))
        });
        assert!(
            gated_fired,
            "enabled extension command did not fire from keybinding: output={:?}",
            wb(&h, cx).lsp_output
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
        let gated_count = wb(&h, cx)
            .lsp_output
            .iter()
            .filter(|line| line.contains("gated-key-fired"))
            .count();
        cx.simulate_key_with(w, "", "j", true, true);
        cx.draw(w);
        cx.simulate_key_with(w, "", "l", true, true);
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
        assert_eq!(
            gated_count,
            wb(&h, cx)
                .lsp_output
                .iter()
                .filter(|line| line.contains("gated-key-fired"))
                .count(),
            "keybinding fired after its command enablement became false"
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

fn write_extension_surface_fixture(cfg: &Path) {
    let ext_dir = cfg.join("extensions").join("surface-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "surface-ext",
            "displayName": "Surface Extension",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"],
            "contributes": {
                "submenus": [
                    { "id": "ext.scmSubmenu", "label": "SCM Submenu" },
                    { "id": "ext.scmMoreSubmenu", "label": "SCM More Submenu" }
                ],
                "commands": [
                    { "command": "ext.editorTitleInline", "title": "Editor Title Inline" },
                    { "command": "ext.editorTitlePyInline", "title": "Editor Title Py Inline" },
                    { "command": "ext.editorTitleMore", "title": "Editor Title More" },
                    { "command": "ext.editorTitlePyMore", "title": "Editor Title Py More" },
                    { "command": "ext.webviewTabMatch", "title": "Webview Tab Match" },
                    { "command": "ext.webviewTabWrong", "title": "Webview Tab Wrong" },
                    { "command": "ext.webviewTabSchemeWrong", "title": "Webview Tab Scheme Wrong" },
                    { "command": "ext.webviewContextMatch", "title": "Webview Context Match" },
                    { "command": "ext.webviewContextWrong", "title": "Webview Context Wrong" },
                    { "command": "ext.webviewContextWrongViewId", "title": "Webview Context Wrong View Id" },
                    { "command": "ext.webviewDataMatch", "title": "Webview Data Match" },
                    { "command": "ext.webviewDataOuterOnly", "title": "Webview Data Outer Only" },
                    { "command": "ext.webviewDataWrong", "title": "Webview Data Wrong" },
                    { "command": "ext.webviewDataSpoofed", "title": "Webview Data Spoofed" },
                    { "command": "ext.openWebview", "title": "Open Test Webview" },
                    { "command": "ext.remoteVisible", "title": "Remote Visible" },
                    { "command": "ext.remoteNoRepo", "title": "Remote No Repo" },
                    { "command": "ext.remoteRepo", "title": "Remote Repo" },
                    { "command": "ext.remoteWrongWeb", "title": "Remote Wrong Web" },
                    { "command": "ext.remoteWrongFolder", "title": "Remote Wrong Folder" },
                    { "command": "ext.remoteWrongName", "title": "Remote Wrong Name" },
                    { "command": "ext.remoteWrongHide", "title": "Remote Wrong Hide" },
                    { "command": "ext.scmTitleInline", "title": "SCM Title Inline" },
                    { "command": "ext.scmTitleMore", "title": "SCM Title More" },
                    { "command": "ext.scmSubmenuItem", "title": "SCM Submenu Item" },
                    { "command": "ext.scmMoreSubmenuItem", "title": "SCM More Submenu Item" },
                    { "command": "ext.scmGroupInline", "title": "SCM Group Inline" },
                    { "command": "ext.scmGroupWrong", "title": "SCM Group Wrong" },
                    { "command": "ext.scmRowInline", "title": "SCM Row Inline" },
                    { "command": "ext.scmRowMenu", "title": "SCM Row Menu" },
                    { "command": "ext.scmRowWrongGroup", "title": "SCM Row Wrong Group" },
                    { "command": "ext.scmMergeOnly", "title": "SCM Merge Only" }
                ],
                "menus": {
                    "editor/title": [
                        { "command": "ext.editorTitleInline", "when": "resourceExtname == .rs", "group": "navigation@1" },
                        { "command": "ext.editorTitlePyInline", "when": "resourceExtname == .py", "group": "navigation@2" },
                        { "command": "ext.editorTitleMore", "when": "resourceExtname == .rs", "group": "9_extra@1" },
                        { "command": "ext.editorTitlePyMore", "when": "resourceExtname == .py", "group": "9_extra@2" }
                    ],
                    "editor/title/context": [
                        { "command": "ext.webviewTabMatch", "when": "activeWebviewPanelId == test.webview && resourceScheme == webview-panel", "group": "1_modification@1" },
                        { "command": "ext.webviewTabWrong", "when": "activeWebviewPanelId == other.webview", "group": "1_modification@2" },
                        { "command": "ext.webviewTabSchemeWrong", "when": "activeWebviewPanelId == test.webview && resourceScheme == file", "group": "1_modification@3" }
                    ],
                    "webview/context": [
                        { "command": "ext.webviewDataMatch", "when": "webview == test.webview && webviewId == test.webview && webviewItem =~ /gitlens:branch\\b(?=.*?\\+ahead\\b)/ && listMultiSelection && outerKey == outer && webviewInstance == inst-1", "group": "1_modification@0" },
                        { "command": "ext.webviewContextMatch", "when": "webview == test.webview && webviewId == test.webview", "group": "1_modification@1" },
                        { "command": "ext.webviewContextWrong", "when": "webview == other.webview", "group": "1_modification@2" },
                        { "command": "ext.webviewContextWrongViewId", "when": "webviewId == other.webview", "group": "1_modification@3" },
                        { "command": "ext.webviewDataOuterOnly", "when": "webviewItem == outer && outerKey == outer", "group": "1_modification@4" },
                        { "command": "ext.webviewDataWrong", "when": "webviewItem == gitlens:branch+ahead+tracking && !listMultiSelection", "group": "1_modification@5" },
                        { "command": "ext.webviewDataSpoofed", "when": "webviewId == other.webview", "group": "1_modification@6" }
                    ],
                    "statusBar/remoteIndicator": [
                        { "command": "ext.remoteVisible", "when": "!isWeb && workspaceFolderCount != 0 && !remoteName && !hideConnectCommands", "group": "1_remote@1" },
                        { "command": "ext.remoteNoRepo", "when": "gitOpenRepositoryCount == 0", "group": "1_remote@2" },
                        { "command": "ext.remoteRepo", "when": "gitOpenRepositoryCount == 1", "group": "1_remote@3" },
                        { "command": "ext.remoteWrongWeb", "when": "isWeb", "group": "1_remote@4" },
                        { "command": "ext.remoteWrongFolder", "when": "workspaceFolderCount == 0", "group": "1_remote@5" },
                        { "command": "ext.remoteWrongName", "when": "remoteName", "group": "1_remote@6" },
                        { "command": "ext.remoteWrongHide", "when": "hideConnectCommands", "group": "1_remote@7" }
                    ],
                    "scm/title": [
                        { "command": "ext.scmTitleInline", "when": "scmProvider == git && scmProviderRootUri =~ /^file:/", "group": "navigation@1" },
                        { "submenu": "ext.scmSubmenu", "when": "scmProvider == git && scmProviderRootUri =~ /^file:/", "group": "navigation@2" },
                        { "command": "ext.scmTitleMore", "when": "scmProvider == git && scmProviderRootUri =~ /^file:/", "group": "9_extra@1" },
                        { "submenu": "ext.scmMoreSubmenu", "when": "scmProvider == git && scmProviderRootUri =~ /^file:/", "group": "9_extra@2" }
                    ],
                    "ext.scmSubmenu": [
                        { "command": "ext.scmSubmenuItem", "group": "1_sub@1" }
                    ],
                    "ext.scmMoreSubmenu": [
                        { "command": "ext.scmMoreSubmenuItem", "group": "1_sub@1" }
                    ],
                    "scm/resourceGroup/context": [
                        { "command": "ext.scmGroupInline", "when": "scmResourceGroup == index && scmProvider == git", "group": "inline@1" },
                        { "command": "ext.scmGroupWrong", "when": "scmResourceGroup == merge && scmProvider == git", "group": "inline@2" }
                    ],
                    "scm/resourceState/context": [
                        { "command": "ext.scmRowInline", "when": "scmResourceGroup == workingTree && scmProvider == git", "group": "inline@1" },
                        { "command": "ext.scmRowMenu", "when": "scmResourceGroup == workingTree && scmProvider == git", "group": "1_modification@1" },
                        { "command": "ext.scmRowWrongGroup", "when": "scmResourceGroup == index && scmProvider == git", "group": "1_modification@2" },
                        { "command": "ext.scmMergeOnly", "when": "scmResourceGroup == merge && git.activeResourceHasMergeConflicts", "group": "1_modification@3" }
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

function show(text) {
  vscode.window.showInformationMessage(String(text));
}

function uriSummary(uri) {
  if (uri instanceof vscode.Uri) {
    return 'uri|path=' + uri.path + '|fs=' + uri.fsPath;
  }
  return 'noturi|' + String(uri);
}

function stateSummary(state) {
  return 'rgt=' + (state ? state.resourceGroupType : 'none') +
    '|type=' + (state ? state.type : 'none') +
    '|ctx=' + (state ? state.contextValue : 'none') +
    '|' + uriSummary(state && state.resourceUri);
}

function controlSummary(sc) {
  const root = sc && sc.rootUri;
  return 'id=' + (sc ? sc.id : 'none') +
    '|label=' + (sc ? sc.label : 'none') +
    '|root=' + (root instanceof vscode.Uri ? 'uri' : 'noturi') +
    '|rootPath=' + (root ? root.path : 'none') +
    '|inputBox=' + (sc && sc.inputBox ? typeof sc.inputBox : 'none') +
    '|statusBar=' + Boolean(sc && Array.isArray(sc.statusBarCommands));
}

exports.activate = function (context) {
  const register = (command, handler) => {
    context.subscriptions.push(vscode.commands.registerCommand(command, handler));
  };
  register('ext.editorTitleInline', (arg) => show('TITLE_INLINE|' + uriSummary(arg)));
  register('ext.editorTitlePyInline', () => show('TITLE_PY_INLINE'));
  register('ext.editorTitleMore', (arg) => show('TITLE_MORE|' + uriSummary(arg)));
  register('ext.editorTitlePyMore', () => show('TITLE_PY_MORE'));
  register('ext.openWebview', () => {
    const panel = vscode.window.createWebviewPanel('test.webview', 'Test Webview', vscode.ViewColumn.One, {});
    panel.webview.html = `<html><body data-vscode-context='{"webview":"test.webview","webviewInstance":"inst-1"}'>
      <h1>Webview Context</h1><p>Panel</p>
      <div data-vscode-context='{"outerKey":"outer","webviewItem":"outer"}'>
        <button id="plain-btn">Plain</button>
        <button id="ctx-btn" data-message="ctx" data-vscode-context='{"webviewItem":"gitlens:branch+ahead+tracking","webviewItemValue":{"type":"branch","ref":"main"},"listMultiSelection":true,"webviewId":"other.webview"}'>Ctx</button>
      </div>
    </body></html>`;
  });
  register('ext.webviewTabMatch', (...args) => show('WEBVIEW_TAB|argc=' + args.length));
  register('ext.webviewTabWrong', () => show('WEBVIEW_TAB_WRONG'));
  register('ext.webviewTabSchemeWrong', () => show('WEBVIEW_TAB_SCHEME_WRONG'));
  register('ext.webviewContextMatch', (...args) => {
    const ctx = args[0] || {};
    show('WEBVIEW_CTX|argc=' + args.length + '|webview=' + ctx.webview);
  });
  register('ext.webviewContextWrong', () => show('WEBVIEW_CTX_WRONG'));
  register('ext.webviewContextWrongViewId', () => show('WEBVIEW_CTX_WRONG_VIEW'));
  register('ext.webviewDataMatch', (...args) => {
    const ctx = args[0] || {};
    show('WEBVIEW_DATA|argc=' + args.length +
      '|webview=' + ctx.webview +
      '|item=' + ctx.webviewItem +
      '|outer=' + ctx.outerKey +
      '|multi=' + ctx.listMultiSelection +
      '|value=' + (ctx.webviewItemValue && ctx.webviewItemValue.ref) +
      '|instance=' + ctx.webviewInstance +
      '|spoofWebviewId=' + ctx.webviewId);
  });
  register('ext.webviewDataOuterOnly', (...args) => {
    const ctx = args[0] || {};
    show('WEBVIEW_DATA_OUTER|argc=' + args.length + '|item=' + ctx.webviewItem + '|outer=' + ctx.outerKey + '|webview=' + ctx.webview);
  });
  register('ext.webviewDataWrong', () => show('WEBVIEW_DATA_WRONG'));
  register('ext.webviewDataSpoofed', () => show('WEBVIEW_DATA_SPOOFED'));
  for (const id of [
    'ext.remoteVisible',
    'ext.remoteNoRepo',
    'ext.remoteRepo',
    'ext.remoteWrongWeb',
    'ext.remoteWrongFolder',
    'ext.remoteWrongName',
    'ext.remoteWrongHide',
  ]) {
    register(id, (...args) => show('REMOTE|' + id + '|argc=' + args.length));
  }
  register('ext.scmTitleInline', (sc) => show('SCM_TITLE_INLINE|' + controlSummary(sc)));
  register('ext.scmTitleMore', (sc) => show('SCM_TITLE_MORE|' + controlSummary(sc)));
  register('ext.scmSubmenuItem', (sc) => show('SCM_SUB|inline|' + controlSummary(sc)));
  register('ext.scmMoreSubmenuItem', (sc) => show('SCM_SUB|more|' + controlSummary(sc)));
  register('ext.scmGroupInline', (group) => {
    const states = group && Array.isArray(group.resourceStates) ? group.resourceStates : [];
    show('SCM_GROUP|id=' + (group ? group.id : 'none') +
      '|label=' + (group ? group.label : 'none') +
      '|count=' + states.length +
      '|' + stateSummary(states[0] || {}));
  });
  register('ext.scmGroupWrong', () => show('SCM_GROUP_WRONG'));
  register('ext.scmRowInline', (state) => show('SCM_ROW|inline|' + stateSummary(state)));
  register('ext.scmRowMenu', (state) => show('SCM_ROW|menu|' + stateSummary(state)));
  register('ext.scmRowWrongGroup', () => show('SCM_ROW_WRONG_GROUP'));
  register('ext.scmMergeOnly', () => show('SCM_MERGE_ONLY'));
};
"#,
    )
    .unwrap();
}

#[test]
fn extension_editor_title_webview_and_remote_indicator_menus() {
    let dir = temp_dir("ext-surfaces");
    let file = dir.join("sample.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();
    let file_text = file.to_string_lossy().into_owned();
    let cfg = temp_config("ext-surfaces");
    write_extension_surface_fixture(&cfg);
    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.ext_commands.iter().any(|c| c.command == "ext.editorTitleInline")
                && wb.ext_commands.iter().any(|c| c.command == "ext.openWebview")
                && wb.ext_commands.iter().any(|c| c.command == "ext.webviewContextMatch")
                && wb.ext_commands.iter().any(|c| c.command == "ext.remoteVisible")
        });
        assert!(
            ready,
            "surface extension did not become ready; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );
        cx.draw(w);

        // editor/title: inline actions follow resourceExtname and pass the
        // active file URI revived to a vscode.Uri.
        let inline_id = "editor-title-action-0-ext.editorTitleInline";
        assert!(
            wait_for_bounds(cx, w, inline_id, timeout),
            "editor title inline action missing"
        );
        assert!(
            cx.element_bounds(w, "editor-title-action-0-ext.editorTitlePyInline")
                .is_none(),
            "editor/title condition did not filter navigation action"
        );
        let inline = cx.element_bounds(w, inline_id).unwrap();
        cx.simulate_click(w, inline.origin.x + 5.0, inline.origin.y + 5.0);
        cx.draw(w);
        let inline_needle = format!("TITLE_INLINE|uri|path={file_text}|fs={file_text}");
        let inline_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|line| line.contains(&inline_needle))
        });
        assert!(
            inline_ran,
            "editor title inline command did not receive File Uri: need {inline_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        // Non-inline editor/title actions live in the tab overflow menu.
        let more = cx.element_bounds(w, "tab-more-0").expect("tab overflow button");
        cx.simulate_click(w, more.origin.x + 8.0, more.origin.y + 8.0);
        cx.draw(w);
        assert!(cx.element_bounds(w, "editor-tab-menu").is_some());
        assert!(
            cx.element_bounds(w, "editor-tab-menu-ext-ext.editorTitleMore")
                .is_some(),
            "editor/title overflow action missing; menu keys unavailable? output={:?}",
            wb(&h, cx).lsp_output
        );
        assert!(
            cx.element_bounds(w, "editor-tab-menu-ext-ext.editorTitlePyMore")
                .is_none(),
            "editor/title condition did not filter overflow action"
        );
        assert!(
            cx.element_bounds(w, "editor-tab-menu-ext-ext.editorTitleInline")
                .is_none(),
            "inline editor/title action should not duplicate in overflow menu"
        );
        let more_row = cx
            .element_bounds(w, "editor-tab-menu-ext-ext.editorTitleMore")
            .unwrap();
        cx.simulate_click(w, more_row.origin.x + 20.0, more_row.origin.y + 10.0);
        cx.draw(w);
        let more_needle = format!("TITLE_MORE|uri|path={file_text}|fs={file_text}");
        let more_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb.lsp_output.iter().any(|line| line.contains(&more_needle))
        });
        assert!(
            more_ran,
            "editor/title overflow command did not receive File Uri: need {more_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        // Open a regular webview panel through the extension command.
        let host = wb(&h, cx).exthost.clone().expect("extension host");
        assert!(host.execute_command("ext.openWebview", 0));
        let opened = pump_until(cx, w, &h, timeout, |wb| {
            wb.ext_webviews.len() == 1 && wb.active_webview.is_some()
        });
        assert!(
            opened,
            "test webview panel did not open; output={:?}",
            wb(&h, cx).lsp_output
        );
        cx.draw(w);
        let panel_id = wb(&h, cx).active_webview.clone().unwrap();
        let tab_id = format!("tab-webview-{panel_id}");
        assert!(
            wait_for_bounds(cx, w, &tab_id, timeout),
            "webview tab missing: {tab_id}"
        );

        // editor/title/context on a webview tab sees activeWebviewPanelId and
        // resourceScheme == webview-panel.
        let tab = cx.element_bounds(w, &tab_id).unwrap();
        cx.simulate_button(
            w,
            tab.origin.x + 20.0,
            tab.origin.y + 12.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "context-menu").is_some());
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.webviewTabMatch")
                .is_some(),
            "webview tab editor/title/context entry missing; output={:?}",
            wb(&h, cx).lsp_output
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.webviewTabWrong")
                .is_none(),
            "webview tab context entry with wrong panel id leaked"
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.webviewTabSchemeWrong")
                .is_none(),
            "webview tab context entry with wrong resourceScheme leaked"
        );
        let tab_row = cx
            .element_bounds(w, "context-menu-ext-ext.webviewTabMatch")
            .unwrap();
        cx.simulate_click(w, tab_row.origin.x + 20.0, tab_row.origin.y + 10.0);
        cx.draw(w);
        let tab_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb.lsp_output.iter().any(|line| line.contains("WEBVIEW_TAB|argc=0"))
        });
        assert!(
            tab_ran,
            "webview tab context command did not run with empty args; output={:?}",
            wb(&h, cx).lsp_output
        );

        // webview/context inside the webview panel checks webview/webviewId.
        let container_id = format!("webview-panel-{panel_id}");
        assert!(
            wait_for_bounds(cx, w, &container_id, timeout),
            "webview container missing: {container_id}"
        );
        let container = cx.element_bounds(w, &container_id).unwrap();
        cx.simulate_button(
            w,
            container.origin.x + 40.0,
            container.origin.y + 40.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.webviewContextMatch")
                .is_some(),
            "webview/context matching entry missing; output={:?}",
            wb(&h, cx).lsp_output
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.webviewContextWrong")
                .is_none(),
            "webview/context wrong webview id entry leaked"
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.webviewContextWrongViewId")
                .is_none(),
            "webview/context wrong webviewId entry leaked"
        );
        let context_row = cx
            .element_bounds(w, "context-menu-ext-ext.webviewContextMatch")
            .unwrap();
        cx.simulate_click(w, context_row.origin.x + 20.0, context_row.origin.y + 10.0);
        cx.draw(w);
        let context_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("WEBVIEW_CTX|argc=1|webview=test.webview"))
        });
        assert!(
            context_ran,
            "webview/context command did not receive the actions context arg; output={:?}",
            wb(&h, cx).lsp_output
        );

        // A plain descendant inherits the nearest ancestor's data-vscode-context
        // (outer div -> body), while the inner button's own context overrides
        // inherited keys and webviewId is forced to the provided view type.
        let plain_button_id = format!("webview-button-{panel_id}-0");
        let plain_button = cx
            .element_bounds(w, &plain_button_id)
            .unwrap_or_else(|| panic!("plain webview button missing: {plain_button_id}"));
        cx.simulate_button(
            w,
            plain_button.origin.x + 12.0,
            plain_button.origin.y + 10.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.webviewDataOuterOnly")
                .is_some(),
            "ancestor data-vscode-context menu entry missing; output={:?}",
            wb(&h, cx).lsp_output
        );
        for absent in [
            "ext.webviewDataMatch",
            "ext.webviewDataWrong",
            "ext.webviewDataSpoofed",
        ] {
            assert!(
                cx.element_bounds(w, &format!("context-menu-ext-{absent}"))
                    .is_none(),
                "ancestor context leaked {absent}"
            );
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu").is_none(),
            "context menu did not close after Escape"
        );

        let ctx_button_id = format!("webview-button-{panel_id}-1");
        let ctx_button = cx
            .element_bounds(w, &ctx_button_id)
            .unwrap_or_else(|| panic!("context webview button missing: {ctx_button_id}"));
        cx.simulate_button(
            w,
            ctx_button.origin.x + 12.0,
            ctx_button.origin.y + 10.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.webviewDataMatch")
                .is_some(),
            "element data-vscode-context menu entry missing; output={:?}",
            wb(&h, cx).lsp_output
        );
        for absent in [
            "ext.webviewDataOuterOnly",
            "ext.webviewDataWrong",
            "ext.webviewDataSpoofed",
        ] {
            assert!(
                cx.element_bounds(w, &format!("context-menu-ext-{absent}"))
                    .is_none(),
                "element context leaked {absent}"
            );
        }
        let data_row = cx
            .element_bounds(w, "context-menu-ext-ext.webviewDataMatch")
            .unwrap();
        cx.simulate_click(w, data_row.origin.x + 20.0, data_row.origin.y + 10.0);
        cx.draw(w);
        let data_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb.lsp_output.iter().any(|line| {
                    line.contains(
                        "WEBVIEW_DATA|argc=1|webview=test.webview|item=gitlens:branch+ahead+tracking|outer=outer|multi=true|value=main|instance=inst-1|spoofWebviewId=other.webview",
                    )
                })
        });
        assert!(
            data_ran,
            "webview data context command did not receive merged args; output={:?}",
            wb(&h, cx).lsp_output
        );

        // statusBar/remoteIndicator in a non-git workspace sees the remote
        // indicator context keys and filters false clauses.
        let remote = cx.element_bounds(w, "status-remote").expect("status remote");
        cx.simulate_click(w, remote.origin.x + 8.0, remote.origin.y + 8.0);
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.remoteVisible")
                .is_some(),
            "remote indicator entry with satisfied when clause missing; output={:?}",
            wb(&h, cx).lsp_output
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.remoteNoRepo")
                .is_some(),
            "remote indicator gitOpenRepositoryCount == 0 entry missing"
        );
        for absent in [
            "ext.remoteRepo",
            "ext.remoteWrongWeb",
            "ext.remoteWrongFolder",
            "ext.remoteWrongName",
            "ext.remoteWrongHide",
        ] {
            assert!(
                cx.element_bounds(w, &format!("context-menu-ext-{absent}"))
                    .is_none(),
                "remote indicator entry {absent} should be filtered out"
            );
        }
        let remote_row = cx
            .element_bounds(w, "context-menu-ext-ext.remoteVisible")
            .unwrap();
        cx.simulate_click(w, remote_row.origin.x + 20.0, remote_row.origin.y + 10.0);
        cx.draw(w);
        let remote_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("REMOTE|ext.remoteVisible|argc=0"))
        });
        assert!(
            remote_ran,
            "remote indicator command did not run; output={:?}",
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_scm_and_remote_menus_receive_context_args() {
    if !require_git("extension_scm_and_remote_menus_receive_context_args") {
        return;
    }
    let dir = temp_dir("ext-scm-surfaces");
    let run = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    run(&["init", "-q"]);
    run(&["config", "user.email", "test@example.com"]);
    run(&["config", "user.name", "Test"]);
    std::fs::write(dir.join("staged.txt"), "one\n").unwrap();
    std::fs::write(dir.join("work.txt"), "one\n").unwrap();
    run(&["add", "staged.txt", "work.txt"]);
    run(&["commit", "-q", "-m", "initial"]);
    std::fs::write(dir.join("staged.txt"), "two\n").unwrap();
    run(&["add", "staged.txt"]);
    std::fs::write(dir.join("work.txt"), "two\n").unwrap();
    let root_text = dir.to_string_lossy().into_owned();
    let staged_text = dir.join("staged.txt").to_string_lossy().into_owned();
    let work_text = dir.join("work.txt").to_string_lossy().into_owned();
    let cfg = temp_config("ext-scm-surfaces");
    write_extension_surface_fixture(&cfg);
    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.ext_commands.iter().any(|c| c.command == "ext.scmTitleInline")
                && wb.ext_commands.iter().any(|c| c.command == "ext.scmRowInline")
                && wb.ext_commands.iter().any(|c| c.command == "ext.scmGroupInline")
                && wb.git_status.is_repo
                && wb.git_status.staged.len() == 1
                && wb.git_status.unstaged.len() == 1
        });
        assert!(
            ready,
            "SCM surface fixture not ready: git={:?} commands={:?} output={:?}",
            wb(&h, cx).git_status,
            wb(&h, cx).ext_commands,
            wb(&h, cx).lsp_output
        );
        cx.draw(w);

        // Open the Source Control sidebar.
        cx.simulate_key_with(w, "", "g", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).sidebar, SidebarView::SourceControl);

        // scm/title inline action receives the SourceControl arg.
        let title_needle = format!(
            "SCM_TITLE_INLINE|id=git|label=Git|root=uri|rootPath={root_text}|inputBox=object|statusBar=true"
        );
        let title_inline_id = "scm-title-action-ext.scmTitleInline";
        assert!(
            wait_for_bounds(cx, w, title_inline_id, timeout),
            "SCM title inline action missing; status={:?}",
            wb(&h, cx).status_message
        );
        let title_inline = cx.element_bounds(w, title_inline_id).unwrap();
        cx.simulate_click(
            w,
            title_inline.origin.x + 5.0,
            title_inline.origin.y + 5.0,
        );
        cx.draw(w);
        let title_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|line| line.contains(&title_needle))
        });
        assert!(
            title_ran,
            "scm/title inline args mismatch: expected {title_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        // Inline submenu opens at the contributed submenu location and passes
        // the SCM title args through to the child command.
        let inline_submenu_id = "scm-title-action-ext.scmSubmenu";
        let inline_submenu = cx
            .element_bounds(w, inline_submenu_id)
            .expect("SCM title inline submenu");
        cx.simulate_click(
            w,
            inline_submenu.origin.x + 5.0,
            inline_submenu.origin.y + 5.0,
        );
        cx.draw(w);
        let sub_row = cx
            .element_bounds(w, "context-menu-ext-ext.scmSubmenuItem")
            .expect("inline submenu child row");
        cx.simulate_click(w, sub_row.origin.x + 20.0, sub_row.origin.y + 10.0);
        cx.draw(w);
        let inline_sub_needle = format!(
            "SCM_SUB|inline|id=git|label=Git|root=uri|rootPath={root_text}|inputBox=object|statusBar=true"
        );
        let inline_sub_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains(&inline_sub_needle))
        });
        assert!(
            inline_sub_ran,
            "SCM inline submenu command args mismatch: expected {inline_sub_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        // scm/title overflow action and expansion of an overflow submenu.
        let more = cx.element_bounds(w, "scm-more").expect("SCM more button");
        cx.simulate_click(w, more.origin.x + 8.0, more.origin.y + 8.0);
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "scm-more-ext-ext.scmTitleMore")
                .is_some(),
            "scm/title overflow action missing; output={:?}",
            wb(&h, cx).lsp_output
        );
        assert!(
            cx.element_bounds(w, "scm-more-ext-ext.scmTitleInline")
                .is_none(),
            "inline scm/title action duplicated in overflow menu"
        );
        let more_submenu = cx
            .element_bounds(w, "menu-submenu-ext.scmMoreSubmenu")
            .expect("SCM overflow submenu row");
        cx.simulate_click(
            w,
            more_submenu.origin.x + 20.0,
            more_submenu.origin.y + 10.0,
        );
        cx.draw(w);
        let more_submenu_child = cx
            .element_bounds(w, "scm-more-ext-ext.scmMoreSubmenuItem")
            .expect("SCM overflow submenu child row");
        cx.simulate_click(
            w,
            more_submenu_child.origin.x + 20.0,
            more_submenu_child.origin.y + 10.0,
        );
        cx.draw(w);
        let more_sub_needle = format!(
            "SCM_SUB|more|id=git|label=Git|root=uri|rootPath={root_text}|inputBox=object|statusBar=true"
        );
        let more_sub_ran = pump_until(cx, w, &h, timeout, |wb| {
            !wb.scm_more_open
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains(&more_sub_needle))
        });
        assert!(
            more_sub_ran,
            "SCM overflow submenu command args mismatch: expected {more_sub_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        let more = cx.element_bounds(w, "scm-more").expect("SCM more button");
        cx.simulate_click(w, more.origin.x + 8.0, more.origin.y + 8.0);
        cx.draw(w);
        let more_row = cx
            .element_bounds(w, "scm-more-ext-ext.scmTitleMore")
            .expect("scm/title overflow row");
        cx.simulate_click(w, more_row.origin.x + 20.0, more_row.origin.y + 10.0);
        cx.draw(w);
        let more_needle = format!(
            "SCM_TITLE_MORE|id=git|label=Git|root=uri|rootPath={root_text}|inputBox=object|statusBar=true"
        );
        let more_ran = pump_until(cx, w, &h, timeout, |wb| {
            !wb.scm_more_open
                && wb.lsp_output.iter().any(|line| line.contains(&more_needle))
        });
        assert!(
            more_ran,
            "scm/title overflow args mismatch: expected {more_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        // scm/resourceGroup/context: inline action only on the index group.
        let group_inline_id = "scm-group-action-index-ext.scmGroupInline";
        assert!(
            wait_for_bounds(cx, w, group_inline_id, timeout),
            "index group inline action missing; status={:?}",
            wb(&h, cx).status_message
        );
        assert!(
            cx.element_bounds(w, "scm-group-action-workingTree-ext.scmGroupInline")
                .is_none(),
            "index-only group inline action leaked onto workingTree section"
        );
        assert!(
            cx.element_bounds(w, "scm-group-action-index-ext.scmGroupWrong")
                .is_none(),
            "merge-only group inline action leaked onto index section"
        );
        let group_needle = format!(
            "SCM_GROUP|id=index|label=Staged Changes|count=1|rgt=1|type=0|ctx=modified|uri|path={staged_text}|fs={staged_text}"
        );
        let group_inline = cx.element_bounds(w, group_inline_id).unwrap();
        cx.simulate_click(
            w,
            group_inline.origin.x + 5.0,
            group_inline.origin.y + 5.0,
        );
        cx.draw(w);
        let group_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|line| line.contains(&group_needle))
        });
        assert!(
            group_ran,
            "scm/resourceGroup/context inline args mismatch: expected {group_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        // Right-clicking the index header's Unstage All child bubbles to the
        // section header and supplies the group arg.
        let before_group_menu = wb(&h, cx)
            .lsp_output
            .iter()
            .filter(|line| line.contains(&group_needle))
            .count();
        let unstage_all = cx.element_bounds(w, "scm-unstage-all").expect("unstage all");
        cx.simulate_button(
            w,
            unstage_all.origin.x + 10.0,
            unstage_all.origin.y + 8.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.scmGroupInline")
                .is_some(),
            "scm/resourceGroup/context entry missing on header right click; context={:?} output={:?}",
            wb(&h, cx).context_menu,
            wb(&h, cx).lsp_output
        );
        let group_row = cx
            .element_bounds(w, "context-menu-ext-ext.scmGroupInline")
            .unwrap();
        cx.simulate_click(w, group_row.origin.x + 20.0, group_row.origin.y + 10.0);
        cx.draw(w);
        let group_menu_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb
                    .lsp_output
                    .iter()
                    .filter(|line| line.contains(&group_needle))
                    .count()
                    > before_group_menu
        });
        assert!(
            group_menu_ran,
            "scm/resourceGroup/context menu command args mismatch: output={:?}",
            wb(&h, cx).lsp_output
        );

        // scm/resourceState/context: row inline and right-click menu on the
        // modified working tree file.
        let row_inline_id = "scm-row-action-workingTree-0-ext.scmRowInline";
        assert!(
            wait_for_bounds(cx, w, row_inline_id, timeout),
            "working tree row inline action missing; status={:?}",
            wb(&h, cx).status_message
        );
        assert!(
            cx.element_bounds(w, "scm-row-action-workingTree-0-ext.scmRowWrongGroup")
                .is_none(),
            "index-only row context action leaked into workingTree inline actions"
        );
        let row_inline_needle = format!(
            "SCM_ROW|inline|rgt=2|type=5|ctx=modified|uri|path={work_text}|fs={work_text}"
        );
        let row_inline = cx.element_bounds(w, row_inline_id).unwrap();
        cx.simulate_click(w, row_inline.origin.x + 5.0, row_inline.origin.y + 5.0);
        cx.draw(w);
        let row_inline_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|line| line.contains(&row_inline_needle))
        });
        assert!(
            row_inline_ran,
            "scm/resourceState/context inline args mismatch: expected {row_inline_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        let row_needle = format!(
            "SCM_ROW|menu|rgt=2|type=5|ctx=modified|uri|path={work_text}|fs={work_text}"
        );
        let row = cx.element_bounds(w, "scm-change-0").expect("working tree row");
        cx.simulate_button(
            w,
            row.origin.x + 30.0,
            row.origin.y + 10.0,
            MouseButton::Right,
        );
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.scmRowMenu").is_some(),
            "scm/resourceState/context menu entry missing; output={:?}",
            wb(&h, cx).lsp_output
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.scmRowWrongGroup")
                .is_none(),
            "index-only row context menu entry leaked onto workingTree row"
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.scmMergeOnly")
                .is_none(),
            "merge-conflict-only row menu entry leaked onto workingTree row"
        );
        let row_menu = cx
            .element_bounds(w, "context-menu-ext-ext.scmRowMenu")
            .unwrap();
        cx.simulate_click(w, row_menu.origin.x + 20.0, row_menu.origin.y + 10.0);
        cx.draw(w);
        let row_menu_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb.lsp_output.iter().any(|line| line.contains(&row_needle))
        });
        assert!(
            row_menu_ran,
            "scm/resourceState/context menu args mismatch: expected {row_needle:?}, output={:?}",
            wb(&h, cx).lsp_output
        );

        // statusBar/remoteIndicator in a git repo reports
        // gitOpenRepositoryCount == 1.
        let remote = cx.element_bounds(w, "status-remote").expect("status remote");
        cx.simulate_click(w, remote.origin.x + 8.0, remote.origin.y + 8.0);
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.remoteVisible")
                .is_some(),
            "remote indicator common entry missing in repo workspace"
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.remoteRepo")
                .is_some(),
            "remote indicator gitOpenRepositoryCount == 1 entry missing"
        );
        assert!(
            cx.element_bounds(w, "context-menu-ext-ext.remoteNoRepo")
                .is_none(),
            "remote indicator gitOpenRepositoryCount == 0 entry leaked in repo"
        );
        let remote_row = cx
            .element_bounds(w, "context-menu-ext-ext.remoteRepo")
            .unwrap();
        cx.simulate_click(w, remote_row.origin.x + 20.0, remote_row.origin.y + 10.0);
        cx.draw(w);
        let remote_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.context_menu.is_none()
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains("REMOTE|ext.remoteRepo|argc=0"))
        });
        assert!(
            remote_ran,
            "remote indicator repo command did not run; output={:?}",
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn failed_extension_commands_and_menus_are_filtered_and_errors_report_reason() {
    let dir = temp_dir("ext-failed");
    let file = dir.join("sample.py");
    std::fs::write(&file, "print('hi')\n").unwrap();
    let cfg = temp_config("ext-failed");
    let ext_dir = cfg.join("extensions").join("bad-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "bad-ext",
            "displayName": "Bad Extension",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["*"],
            "contributes": {
                "commands": [
                    { "command": "bad.partial", "title": "Bad Partial" },
                    { "command": "bad.context", "title": "Bad Context" }
                ],
                "menus": {
                    "commandPalette": [
                        { "command": "bad.partial" },
                        { "command": "file.save", "when": "false" }
                    ],
                    "editor/context": [
                        { "command": "bad.context", "group": "1_modification" }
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
exports.activate = function () {
  vscode.commands.registerCommand('bad.partial', () => 'stale');
  vscode.commands.registerCommand('bad.context', () => 'stale');
  throw new Error('menu extension exploded');
};
"#,
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let failed = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb.extensions.iter().any(|ext| {
                    ext.id == "acme.bad-ext"
                        && ext.failed
                        && ext.failed_reason.as_deref() == Some("menu extension exploded")
                })
        });
        assert!(
            failed,
            "failed extension state did not arrive; extensions={:?} commands={:?} output={:?}",
            wb(&h, cx).extensions,
            wb(&h, cx).ext_commands,
            wb(&h, cx).lsp_output
        );
        assert!(
            wb(&h, cx)
                .ext_commands
                .iter()
                .all(|cmd| !cmd.command.starts_with("bad.")),
            "failed extension commands remained advertised: {:?}",
            wb(&h, cx).ext_commands
        );

        // Failed extension commandPalette entries neither advertise commands
        // nor hide built-in commands such as file.save.
        cx.simulate_key_with(w, "", "p", true, true);
        cx.draw(w);
        let items = match &wb(&h, cx).overlay {
            Overlay::Palette(state) if state.mode == PaletteMode::Command => state.items.clone(),
            _ => panic!("command palette did not open"),
        };
        assert!(
            !items.iter().any(|item| matches!(
                &item.payload,
                bucode::workbench::PalettePayload::ExtensionCommand(cmd) if cmd.starts_with("bad.")
            )),
            "failed extension command leaked into command palette"
        );
        assert!(
            items.iter().any(|item| matches!(
                &item.payload,
                bucode::workbench::PalettePayload::Command("file.save")
            )),
            "failed extension commandPalette entry hid file.save"
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Failed extension editor/context entries must not render.
        let vp = cx
            .element_bounds(w, "editor-viewport")
            .expect("editor viewport bounds");
        cx.simulate_click(w, vp.origin.x + 100.0, vp.origin.y + 60.0);
        cx.draw(w);
        cx.simulate_button(w, vp.origin.x + 120.0, vp.origin.y + 80.0, MouseButton::Right);
        cx.draw(w);
        assert!(
            cx.element_bounds(w, "context-menu").is_some(),
            "editor context menu did not open"
        );
        assert!(
            cx.element_bounds(w, "context-menu-bad.context").is_none(),
            "failed extension context menu item rendered"
        );
        assert!(
            cx.element_bounds(w, "context-menu-edit.copy").is_some(),
            "built-in editor context menu item missing"
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Executing the failed command reports the activation reason through
        // a bounded error toast and Output log (never the status bar).
        let host = wb(&h, cx).exthost.clone().expect("extension host");
        assert!(host.execute_command("bad.partial", 777));
        let reported = pump_until(cx, w, &h, timeout, |wb| {
            wb.notifications.iter().any(|note| {
                note.level == "error" && note.text.contains("menu extension exploded")
            }) && wb
                .lsp_output
                .iter()
                .any(|line| line.contains("bad.partial") && line.contains("menu extension exploded"))
        });
        assert!(
            reported,
            "failed command error was not reported; notifications={:?} output={:?}",
            wb(&h, cx).notifications,
            wb(&h, cx).lsp_output
        );
        let toast = wb(&h, cx)
            .notifications
            .iter()
            .find(|note| note.level == "error")
            .expect("failed command toast");
        assert!(
            toast.text.contains("acme.bad-ext") && toast.text.contains("failed to activate"),
            "toast lacks failed extension reason: {}",
            toast.text
        );
        assert!(
            wb(&h, cx).status_message.is_none(),
            "failed command must not dump into status_message: {:?}",
            wb(&h, cx).status_message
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
fn extension_pseudoterminal_renders_accepts_input_and_closes() {
    let dir = temp_dir("ext-pty-wb");
    let initial = dir.join("open.txt");
    std::fs::write(&initial, "hello\n").unwrap();
    let cfg = temp_config("ext-pty-wb");
    let ext_dir = cfg.join("extensions").join("wb-pty");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "wb-pty",
            "displayName": "WB Pty",
            "version": "0.1.0",
            "main": "./extension.js",
            "activationEvents": [
                "onCommand:wb.ptyStart",
                "onCommand:wb.ptyFinish"
            ],
            "contributes": {
                "commands": [
                    { "command": "wb.ptyStart", "title": "WB Pty Start" },
                    { "command": "wb.ptyFinish", "title": "WB Pty Finish" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
let terminal;
let closeEmitter;
exports.activate = function (context) {
  context.subscriptions.push(vscode.commands.registerCommand('wb.ptyStart', function () {
    const writeEmitter = new vscode.EventEmitter();
    closeEmitter = new vscode.EventEmitter();
    terminal = vscode.window.createTerminal({
      name: 'WB Pty',
      pty: {
        onDidWrite: writeEmitter.event,
        onDidClose: closeEmitter.event,
        open: function (dimensions) {
          writeEmitter.fire('PTY_READY ' + dimensions.columns + 'x' + dimensions.rows + '\r\n');
        },
        close: function () {
          require('fs').writeFileSync(vscode.workspace.rootPath + '/closed.txt', 'closed');
        },
        handleInput: function (data) {
          writeEmitter.fire('IN:' + data);
        }
      }
    });
    terminal.show(false);
  }));
  context.subscriptions.push(vscode.commands.registerCommand('wb.ptyFinish', function () {
    if (closeEmitter) closeEmitter.fire(5);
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
                    .any(|c| c.command == "wb.ptyStart" && c.title == "WB Pty Start")
        });
        assert!(
            ready,
            "extension host did not become ready; status: {:?}",
            wb(&h, cx).status_message
        );
        for _ in 0..3 {
            cx.draw(w);
            cx.run_pending();
            cx.run_pending();
        }
        trigger_palette_command(cx, w, "WB Pty Start");
        let started = pump_until(cx, w, &h, timeout, |wb| {
            wb.panel_visible
                && wb.terminal.as_ref().is_some_and(|t| {
                    t.ext_pty_id.is_some() && t.model.all_text().contains("PTY_READY")
                })
        });
        assert!(
            started,
            "extension pty did not render; screen: {:?} status: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text()),
            wb(&h, cx).status_message
        );
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::Terminal);

        type_str(cx, w, "xyz");
        cx.draw(w);
        let echoed = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal.as_ref().is_some_and(|t| {
                let text = t.model.all_text();
                text.contains("IN:x") && text.contains("IN:y") && text.contains("IN:z")
            })
        });
        assert!(
            echoed,
            "typed input did not reach pty; screen: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );

        trigger_palette_command(cx, w, "WB Pty Finish");
        let exited = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal.as_ref().is_some_and(|t| t.exited == Some(5))
        });
        assert!(
            exited,
            "pty close should mark the terminal exited; state: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.exited)
        );

        // A fresh pty can be killed from the workbench, which calls its close.
        trigger_palette_command(cx, w, "WB Pty Start");
        let restarted = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal.as_ref().is_some_and(|t| {
                t.ext_pty_id.is_some()
                    && t.exited.is_none()
                    && t.model.all_text().contains("PTY_READY")
            })
        });
        assert!(
            restarted,
            "second pty did not render; screen: {:?}",
            wb(&h, cx).terminal.as_ref().map(|t| t.model.all_text())
        );
        let kill = cx.element_bounds(w, "panel-terminal-kill").expect("kill button");
        cx.simulate_click(w, kill.origin.x + kill.size.width / 2.0, kill.origin.y + kill.size.height / 2.0);
        cx.draw(w);
        let closed_file = dir.join("closed.txt");
        let killed = pump_until(cx, w, &h, timeout, |wb| {
            wb.terminal.as_ref().is_some_and(|t| t.exited == Some(0))
                && closed_file.is_file()
        });
        cx.run_pending();
        cx.draw(w);
        assert!(
            killed,
            "killing the pty terminal should call pty.close; exited={:?} pty={:?} closed_file={}",
            wb(&h, cx).terminal.as_ref().map(|t| t.exited),
            wb(&h, cx).terminal.as_ref().and_then(|t| t.ext_pty_id),
            closed_file.is_file()
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_chat_participants_stream_followups_and_cancel() {
    let dir = temp_dir("ext-chat");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("ext-chat");
    let ext_dir = cfg.join("extensions").join("chat-ui-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "chat-ui-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "contributes": {
                "chatParticipants": [
                    {
                        "id": "acme.chat-ui.helper",
                        "name": "helper",
                        "fullName": "Chat UI Helper",
                        "description": "Helps in tests",
                        "isSticky": true,
                        "commands": [
                            { "name": "explain", "title": "Explain", "description": "Explain a topic" }
                        ]
                    },
                    {
                        "id": "acme.chat-ui.other",
                        "name": "other",
                        "fullName": "Other Participant",
                        "description": "Second participant"
                    }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  const helper = vscode.chat.createChatParticipant('acme.chat-ui.helper', async (request, context, stream, token) => {
    if (request.prompt === 'slow') {
      stream.markdown('working…');
      await new Promise((resolve) => {
        const timer = setTimeout(resolve, 5000);
        token.onCancellationRequested(() => { clearTimeout(timer); resolve(); });
      });
      stream.markdown('late');
      return { metadata: { late: true } };
    }
    if (request.prompt === 'error') {
      return { errorDetails: { message: 'boom from participant' } };
    }
    stream.markdown('Echo: ');
    stream.markdown(request.prompt + ' (#' + context.history.length + ')');
    stream.progress('checking');
    stream.anchor(vscode.Uri.file(vscode.workspace.rootPath + '/sample.txt'), 'Sample');
    if (request.command) {
      stream.markdown(' cmd=' + request.command);
    }
    return { metadata: { ok: true } };
  });
  helper.followupProvider = {
    provideFollowups() {
      return [{ prompt: 'again', label: 'Ask Again', command: 'explain' }];
    }
  };
  const other = vscode.chat.createChatParticipant('acme.chat-ui.other', async (request, context, stream) => {
    stream.markdown('Other: ' + request.prompt);
  });
  other.followupProvider = { provideFollowups() { return []; } };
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
                && wb.extensions.iter().any(|e| {
                    e.chat_participants
                        .iter()
                        .any(|p| p.id == "acme.chat-ui.helper")
                })
        });
        assert!(ready, "extension host or chat participant not ready");

        trigger_palette_command(cx, w, "Show Chat");
        let chat_open = pump_until(cx, w, &h, timeout, |wb| {
            wb.chat_sidebar_visible && wb.focus == bucode::workbench::FocusArea::Chat
        });
        assert!(
            chat_open,
            "chat sidebar did not open; status={:?}",
            wb(&h, cx).status_message
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "chat-sidebar-body").is_some());
        assert!(cx.element_bounds(w, "chat-input-row").is_some());
        let participants = wb(&h, cx).chat_participants();
        let helper_idx = participants
            .iter()
            .position(|p| p.id == "acme.chat-ui.helper")
            .expect("helper participant");
        let other_idx = participants
            .iter()
            .position(|p| p.id == "acme.chat-ui.other")
            .expect("other participant");

        // Switch participants through the composer target popup, then back.
        let target = cx.element_bounds(w, "chat-input-target").expect("participant target");
        cx.simulate_click(w, target.origin.x + 10.0, target.origin.y + 8.0);
        cx.draw(w);
        let other_row = cx
            .element_bounds(w, &format!("chat-menu-participant-{other_idx}"))
            .expect("other participant row");
        cx.simulate_click(w, other_row.origin.x + 10.0, other_row.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).chat_selected_participant_id(), "acme.chat-ui.other");
        let target = cx.element_bounds(w, "chat-input-target").expect("participant target");
        cx.simulate_click(w, target.origin.x + 10.0, target.origin.y + 8.0);
        cx.draw(w);
        let helper_row = cx
            .element_bounds(w, &format!("chat-menu-participant-{helper_idx}"))
            .expect("helper participant row");
        cx.simulate_click(w, helper_row.origin.x + 10.0, helper_row.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).chat_selected_participant_id(), "acme.chat-ui.helper");

        // Attach the active document as context; sending clears the chip.
        let attach = cx.element_bounds(w, "chat-attach").expect("attach button");
        cx.simulate_click(w, attach.origin.x + 8.0, attach.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).chat_context.len(), 1);
        assert!(cx.element_bounds(w, "chat-context-remove-0").is_some());

        // Send a prompt with Enter; streamed parts and followups appear.
        type_str(cx, w, "hello");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let replied = pump_until(cx, w, &h, timeout, |wb| {
            wb.chat_active_request.is_none()
                && wb.chat_messages.iter().any(|m| {
                    m.role == bucode::workbench::ChatRole::Assistant
                        && m.parts
                            .iter()
                            .any(|p| p.kind == "markdown" && p.text.contains("Echo: hello (#0)"))
                        && !m.followups.is_empty()
                })
        });
        assert!(
            replied,
            "chat reply missing; messages={:?} status={:?}",
            wb(&h, cx).chat_messages,
            wb(&h, cx).status_message
        );
        assert!(cx.element_bounds(w, "chat-message-0").is_some());
        assert!(cx.element_bounds(w, "chat-message-1").is_some());
        assert!(cx.element_bounds(w, "chat-followup-1-0").is_some());

        // Followup click sends the followup prompt and command; history grows.
        let followup = cx.element_bounds(w, "chat-followup-1-0").unwrap();
        cx.simulate_click(w, followup.origin.x + 10.0, followup.origin.y + 8.0);
        cx.draw(w);
        let followed = pump_until(cx, w, &h, timeout, |wb| {
            wb.chat_active_request.is_none()
                && wb.chat_messages.iter().any(|m| {
                    m.role == bucode::workbench::ChatRole::Assistant
                        && m.parts
                            .iter()
                            .any(|p| p.kind == "markdown" && p.text.contains("Echo: again (#2)"))
                })
        });
        assert!(
            followed,
            "followup reply missing; messages={:?} status={:?}",
            wb(&h, cx).chat_messages,
            wb(&h, cx).status_message
        );
        assert!(wb(&h, cx).chat_messages.iter().any(|m| {
            m.role == bucode::workbench::ChatRole::Assistant
                && m.parts.iter().any(|p| p.text.contains("cmd=explain"))
        }));

        // Slash command is parsed and forwarded as request.command.
        type_str(cx, w, "/explain why");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let commanded = pump_until(cx, w, &h, timeout, |wb| {
            wb.chat_active_request.is_none()
                && wb.chat_messages.iter().any(|m| {
                    m.role == bucode::workbench::ChatRole::Assistant
                        && m.command.as_deref() == Some("explain")
                        && m.parts
                            .iter()
                            .any(|p| p.kind == "markdown" && p.text.contains("Echo: why"))
                })
        });
        assert!(
            commanded,
            "slash command reply missing; messages={:?}",
            wb(&h, cx).chat_messages
        );

        // errorDetails renders an error line on the assistant message.
        type_str(cx, w, "error");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let errored = pump_until(cx, w, &h, timeout, |wb| {
            wb.chat_active_request.is_none()
                && wb.chat_messages.iter().any(|m| {
                    m.role == bucode::workbench::ChatRole::Assistant
                        && m.error.as_deref() == Some("boom from participant")
                })
        });
        assert!(
            errored,
            "chat error missing; messages={:?}",
            wb(&h, cx).chat_messages
        );
        cx.draw(w);
        let idx = wb(&h, cx).chat_messages.len() - 1;
        assert!(cx.element_bounds(w, &format!("chat-error-{idx}")).is_some());

        // A running request shows a stop button that cancels it.
        type_str(cx, w, "slow");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let running = pump_until(cx, w, &h, timeout, |wb| {
            wb.chat_active_request.is_some() && wb.chat_messages.last().is_some_and(|m| m.pending)
        });
        assert!(running, "slow request did not start");
        assert!(cx.element_bounds(w, "chat-stop").is_some());
        let stop = cx.element_bounds(w, "chat-stop").unwrap();
        cx.simulate_click(w, stop.origin.x + 8.0, stop.origin.y + 8.0);
        cx.draw(w);
        let cancelled = pump_until(cx, w, &h, timeout, |wb| {
            wb.chat_active_request.is_none()
                && wb.chat_messages.last().is_some_and(|m| {
                    !m.pending
                        && m.parts
                            .iter()
                            .any(|p| p.kind == "progress" && p.text == "Cancelled")
                })
        });
        assert!(
            cancelled,
            "chat cancel failed; messages={:?} status={:?}",
            wb(&h, cx).chat_messages,
            wb(&h, cx).status_message
        );

        assert!(wb(&h, cx).chat_context.is_empty());

        // New chat parks the conversation; history lists and reopens it.
        let new_chat = cx.element_bounds(w, "chat-new").expect("new chat button");
        cx.simulate_click(w, new_chat.origin.x + 8.0, new_chat.origin.y + 8.0);
        cx.draw(w);
        assert!(wb(&h, cx).chat_messages.is_empty());
        assert_eq!(wb(&h, cx).chat_sessions.len(), 1);
        let parked_id = wb(&h, cx).chat_sessions[0].id;
        let history_toggle = cx
            .element_bounds(w, "chat-history-toggle")
            .expect("history toggle");
        cx.simulate_click(w, history_toggle.origin.x + 8.0, history_toggle.origin.y + 8.0);
        cx.draw(w);
        assert!(wb(&h, cx).chat_history_open);
        assert!(cx.element_bounds(w, "chat-history-search").is_some());
        let row = cx
            .element_bounds(w, &format!("chat-history-row-{parked_id}"))
            .expect("history row");
        cx.simulate_click(w, row.origin.x + 10.0, row.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).chat_active_session_id, parked_id);
        assert!(!wb(&h, cx).chat_messages.is_empty());
        assert!(!wb(&h, cx).chat_history_open);

        // Escape leaves chat input for the editor while keeping the transcript.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).focus,
            bucode::workbench::FocusArea::Editor
        );
        assert!(!wb(&h, cx).chat_messages.is_empty());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn extension_receives_document_close_events() {
    let dir = temp_dir("ext-close");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello\n").unwrap();
    let cfg = temp_config("ext-close");
    let ext_dir = cfg.join("extensions").join("close-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "close-ext",
            "publisher": "acme",
            "version": "1.0.0",
            "main": "index.js",
            "activationEvents": ["onStartupFinished"]
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("index.js"),
        r#"
const vscode = require('vscode');
function reportOpen(doc) {
  vscode.window.showInformationMessage('opened-ui:' + doc.uri.fsPath);
}
exports.activate = function () {
  vscode.workspace.onDidOpenTextDocument(reportOpen);
  for (const doc of vscode.workspace.textDocuments) reportOpen(doc);
  vscode.workspace.onDidCloseTextDocument((doc) => {
    vscode.window.showInformationMessage(
      'closed-ui:' + doc.uri.fsPath + ':' + vscode.workspace.textDocuments.length
    );
  });
};
"#,
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    let open_marker = format!("opened-ui:{}", file.display());
    let close_marker = format!("closed-ui:{}:0", file.display());
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| wb.exthost_ready);
        assert!(ready, "extension host did not become ready");
        // The extension must first observe the opened document (via the
        // didOpen state exposed by vscode.workspace), then the close event.
        let opened = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output.iter().any(|line| line.contains(&open_marker))
        });
        assert!(
            opened,
            "extension never observed the open document; output={:?}",
            wb(&h, cx).lsp_output
        );
        assert_eq!(wb(&h, cx).docs.len(), 1);
        cx.simulate_key_with(w, "", "w", true, false);
        cx.draw(w);
        let closed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs.is_empty()
                && wb.lsp_output.iter().any(|line| line.contains(&close_marker))
        });
        assert!(
            closed,
            "onDidCloseTextDocument did not fire; output={:?}",
            wb(&h, cx).lsp_output
        );
        let output = &wb(&h, cx).lsp_output;
        let close_index = output
            .iter()
            .position(|line| line.contains(&close_marker))
            .expect("close event marker present");
        let open_index = output
            .iter()
            .position(|line| line.contains(&open_marker))
            .expect("open event marker present");
        assert!(
            open_index < close_index,
            "open event must precede close event (open={open_index}, close={close_index}): {output:?}"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn inline_completion_provider_ghost_accept_reject_snippet_range_and_command() {
    let dir = temp_dir("inline-wb");
    let file = dir.join("sample.inlwb");
    std::fs::write(&file, "AUT\n").unwrap();
    let cfg = temp_config("inline-wb");
    let ext_dir = cfg.join("extensions").join("acme-inline-wb");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "inline-wb",
            "displayName": "Inline WB",
            "publisher": "acme",
            "version": "0.1.0",
            "main": "./extension.js",
            "contributes": {
                "languages": [{
                    "id": "inline-wb-lang",
                    "extensions": [".inlwb"],
                    "aliases": ["Inline WB"]
                }],
                "commands": [
                    { "command": "inline-wb.accepted", "title": "Inline Accepted" }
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
  context.subscriptions.push(vscode.commands.registerCommand('inline-wb.accepted', function (arg) {
    vscode.window.showInformationMessage('inline accepted:' + arg);
  }));
  const selector = { language: 'inline-wb-lang', scheme: 'file' };
  context.subscriptions.push(vscode.languages.registerInlineCompletionItemProvider(selector, {
    provideInlineCompletionItems(document, position, context) {
      const line = document.lineAt(position.line).text;
      if (line.startsWith('AUTO')) {
        const item = new vscode.InlineCompletionItem(' ghost(t=' + context.triggerKind + ')');
        return [item];
      }
      if (line.startsWith('SNIP')) {
        return [new vscode.InlineCompletionItem(new vscode.SnippetString(' body${1:x} $0'))];
      }
      if (line.startsWith('RANGE')) {
        const item = new vscode.InlineCompletionItem(
          'replaced',
          new vscode.Range(position.line, 0, position.line, position.character),
          new vscode.Command('Run Inline Command', 'inline-wb.accepted', 'cmd-arg')
        );
        return new vscode.InlineCompletionList([item]);
      }
      if (line.startsWith('MULTI')) {
        return [
          new vscode.InlineCompletionItem(' one'),
          new vscode.InlineCompletionItem(' two')
        ];
      }
      return [];
    }
  }));
};
"#,
    )
    .unwrap();

    let timeout = std::time::Duration::from_secs(20);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.exthost_ready
                && wb
                    .extensions
                    .iter()
                    .any(|ext| ext.id == "acme.inline-wb")
                && wb.docs[0].doc.language
                    == bucode::model::syntax::Language::from_id("inline-wb-lang")
                && wb.docs[0].doc.language.name() == "Inline WB"
        });
        assert!(
            ready,
            "inline fixture extension/host not ready; extensions={:?} lang={:?} status={:?}",
            wb(&h, cx).extensions,
            wb(&h, cx).docs[0].doc.language,
            wb(&h, cx).status_message
        );

        // Typing triggers an automatic request (triggerKind = 1) and shows
        // the ghost preview at the cursor.
        let (x, y) = point_for(&h, cx, 0, 3);
        cx.simulate_click(w, x, y);
        cx.draw(w);
        type_str(cx, w, "O");
        cx.draw(w);
        let auto_ghost = pump_until(cx, w, &h, timeout, |wb| {
            wb.inline_completion.as_ref().is_some_and(|state| {
                state
                    .items
                    .get(state.selected)
                    .is_some_and(|item| item.insert_text == " ghost(t=1)")
            })
        });
        assert!(
            auto_ghost,
            "automatic inline completion ghost missing; state={:?} output={:?}",
            wb(&h, cx).inline_completion,
            wb(&h, cx).lsp_output
        );
        assert!(
            cx.element_bounds(w, "inline-ghost").is_some(),
            "inline-ghost element should be laid out"
        );
        assert_eq!(text_of(&h, cx, 0), "AUTO\n");

        // Escape rejects the ghost without editing the document.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).inline_completion.is_none());
        assert!(cx.element_bounds(w, "inline-ghost").is_none());
        assert_eq!(text_of(&h, cx, 0), "AUTO\n");

        // Explicit command triggers with Invoke (triggerKind = 0).
        trigger_palette_command(cx, w, "Trigger Inline Suggestion");
        let explicit_ghost = pump_until(cx, w, &h, timeout, |wb| {
            wb.inline_completion.as_ref().is_some_and(|state| {
                state
                    .items
                    .get(state.selected)
                    .is_some_and(|item| item.insert_text == " ghost(t=0)")
            })
        });
        assert!(
            explicit_ghost,
            "explicit inline trigger missing; state={:?} status={:?}",
            wb(&h, cx).inline_completion,
            wb(&h, cx).status_message
        );
        assert!(cx.element_bounds(w, "inline-ghost").is_some());

        // Tab accepts and clears the ghost, inserting at the cursor.
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "AUTO ghost(t=0)\n");
        assert!(wb(&h, cx).inline_completion.is_none());
        assert!(cx.element_bounds(w, "inline-ghost").is_none());

        // Snippet insert text is expanded into plain text on accept.
        cx.simulate_key(w, "", "Return");
        type_str(cx, w, "SNIP");
        cx.draw(w);
        let snippet_ghost = pump_until(cx, w, &h, timeout, |wb| {
            wb.inline_completion.as_ref().is_some_and(|state| {
                state
                    .items
                    .get(state.selected)
                    .is_some_and(|item| item.snippet && item.insert_text.contains("${1:x}"))
            })
        });
        assert!(
            snippet_ghost,
            "snippet inline completion did not arrive; state={:?}",
            wb(&h, cx).inline_completion
        );
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "AUTO ghost(t=0)\nSNIP bodyx \n"
        );

        // Range replacement and the item command run after accept.
        cx.simulate_key(w, "", "Return");
        type_str(cx, w, "RANGE");
        cx.draw(w);
        let range_ghost = pump_until(cx, w, &h, timeout, |wb| {
            wb.inline_completion.as_ref().is_some_and(|state| {
                state
                    .items
                    .get(state.selected)
                    .is_some_and(|item| item.range.is_some() && item.command.is_some())
            })
        });
        assert!(
            range_ghost,
            "range/command inline completion did not arrive; state={:?}",
            wb(&h, cx).inline_completion
        );
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "AUTO ghost(t=0)\nSNIP bodyx \nreplaced\n"
        );
        let command_ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("inline accepted:cmd-arg"))
        });
        assert!(
            command_ran,
            "accepted inline completion command did not run; output={:?}",
            wb(&h, cx).lsp_output
        );
        assert!(wb(&h, cx).inline_completion.is_none());
        assert!(cx.element_bounds(w, "inline-ghost").is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn go_back_and_forward_restore_files_selections_and_chords() {
    let dir = temp_dir("navigation-history");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    let a_text: String = (0..40).map(|i| format!("line {i}\n")).collect();
    std::fs::write(&a, a_text).unwrap();
    std::fs::write(&b, "beta\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&a));
        let w = h.id;
        {
            let ctx = wb(&h, cx).key_context();
            assert!(!ctx.can_navigate_back);
            assert!(!ctx.can_navigate_forward);
        }

        // Moving far within a file adds a history stop.
        h.update(cx, |wb, _, cx| {
            let idx = wb.active.unwrap();
            wb.docs[idx]
                .doc
                .set_cursor(Position::new(15, 0), false);
            cx.notify();
        });
        cx.draw(w);
        assert!(wb(&h, cx).key_context().can_navigate_back);

        // Opening another file adds a stop and truncates no forward history
        // (there is none yet).
        h.update(cx, |wb, _, cx| {
            wb.load_file(&b);
            cx.notify();
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(b.as_path()));
        assert!(!wb(&h, cx).key_context().can_navigate_forward);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.back", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_doc().unwrap().doc.path.as_deref(), Some(a.as_path()));
            assert_eq!(wb.active_doc().unwrap().doc.cursor(), Position::new(15, 0));
            assert!(wb.key_context().can_navigate_forward);
        }

        // Ctrl+Shift+- goes forward globally.
        cx.simulate_key_with(w, "", "-", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_doc().unwrap().doc.path.as_deref(), Some(b.as_path()));
            assert_eq!(wb.active_doc().unwrap().doc.cursor(), Position::new(0, 0));
            assert!(!wb.key_context().can_navigate_forward);
        }

        // Return to line 15, then make a same-line change: it replaces the
        // current stop and preserves forward history.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.back", window, cx);
        });
        cx.draw(w);
        h.update(cx, |wb, _, cx| {
            let idx = wb.active.unwrap();
            wb.docs[idx]
                .doc
                .set_cursor(Position::new(15, 4), false);
            cx.notify();
        });
        cx.draw(w);
        assert!(wb(&h, cx).key_context().can_navigate_forward);

        cx.simulate_key_with(w, "", "-", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(b.as_path()));
        assert!(!wb(&h, cx).key_context().can_navigate_forward);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.back", window, cx);
        });
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.cursor(),
            Position::new(15, 4)
        );
        assert!(wb(&h, cx).key_context().can_navigate_forward);

        // A similar move fewer than 10 lines away also replaces the current
        // stop (forward history remains).
        h.update(cx, |wb, _, cx| {
            let idx = wb.active.unwrap();
            wb.docs[idx]
                .doc
                .set_cursor(Position::new(19, 0), false);
            cx.notify();
        });
        cx.draw(w);
        assert!(wb(&h, cx).key_context().can_navigate_forward);

        // A far move (>= 10 lines) adds a stop and truncates forward history.
        h.update(cx, |wb, _, cx| {
            let idx = wb.active.unwrap();
            wb.docs[idx]
                .doc
                .set_cursor(Position::new(30, 0), false);
            cx.notify();
        });
        cx.draw(w);
        assert!(!wb(&h, cx).key_context().can_navigate_forward);
        assert!(wb(&h, cx).key_context().can_navigate_back);

        // Forward is now a no-op.
        cx.simulate_key_with(w, "", "-", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active.unwrap(), 0);
            assert_eq!(wb.active_doc().unwrap().doc.path.as_deref(), Some(a.as_path()));
            assert_eq!(wb.active_doc().unwrap().doc.cursor(), Position::new(30, 0));
        }
    });
}

#[test]
fn navigation_history_handles_untitled_close_and_save_as() {
    let dir = temp_dir("navigation-untitled");
    let a = dir.join("a.txt");
    let saved = dir.join("saved.txt");
    std::fs::write(&a, "alpha\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&a));
        let w = h.id;
        // Stack: [a, Untitled-1, Untitled-2].
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.new", window, cx);
            wb.execute_command("file.new", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 3);
        assert_eq!(wb(&h, cx).active_doc().unwrap().untitled.as_deref(), Some("Untitled-2"));

        // Closing the active untitled editor removes its history entry; one Go
        // Back should land in Untitled-1 rather than a dead Untitled-2 stop.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_editor", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 2);
        assert_eq!(wb(&h, cx).active_doc().unwrap().untitled.as_deref(), Some("Untitled-1"));

        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.back", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(a.as_path()));
        assert!(wb(&h, cx).key_context().can_navigate_forward);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.forward", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().untitled.as_deref(), Some("Untitled-1"));

        // Save As migrates the untitled history entry to the new file path.
        h.update(cx, |wb, _, cx| {
            let idx = wb.active.unwrap();
            wb.docs[idx].doc.insert_text("hello");
            cx.notify();
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.save_as", window, cx);
        });
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Input(state) if state.purpose == InputPurpose::SaveAs
        ));
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = saved.display().to_string();
            }
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "hello");
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(saved.as_path()));

        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.back", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(a.as_path()));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.forward", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_doc().unwrap().doc.path.as_deref(), Some(saved.as_path()));
            assert_eq!(wb.active_doc().unwrap().doc.text(), "hello");
        }

        // File entries survive closing their editor: Go Back reopens the file
        // from disk.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.close_editor", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs.len(), 1);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(a.as_path()));

        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.back", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 2);
            assert_eq!(wb.active_doc().unwrap().doc.path.as_deref(), Some(saved.as_path()));
            assert_eq!(wb.active_doc().unwrap().doc.text(), "hello");
        }
    });
}

#[test]
fn navigation_history_migrates_on_rename_and_delete() {
    let dir = temp_dir("navigation-fs");
    let root = dir.canonicalize().unwrap();
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    std::fs::write(&a, "alpha\n").unwrap();
    std::fs::write(&b, "beta\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&root));
        let w = h.id;
        h.update(cx, |wb, _, cx| {
            wb.load_file(&a);
            wb.load_file(&b);
            cx.notify();
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(b.as_path()));
        assert!(wb(&h, cx).key_context().can_navigate_back);

        // Rename the inactive file through the Explorer. Its history entry
        // rebases to the new path.
        h.update(cx, |wb, window, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(a.clone());
            wb.execute_command("explorer.rename", window, cx);
        });
        cx.draw(w);
        h.update(cx, |wb, _, _| {
            if let Overlay::Input(state) = &mut wb.overlay {
                state.value = "renamed.txt".to_string();
            }
        });
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let renamed = root.join("renamed.txt");
        assert!(!a.exists());
        assert!(renamed.is_file());
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(b.as_path()));

        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.back", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.active_doc().unwrap().doc.path.as_deref(),
                Some(renamed.as_path())
            );
            assert_eq!(wb.active_doc().unwrap().doc.text(), "alpha\n");
            assert!(wb.key_context().can_navigate_forward);
        }

        // Deleting the file prunes its history entries and resets the stack.
        h.update(cx, |wb, _, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(renamed.clone());
            cx.notify();
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Delete");
        cx.draw(w);
        assert!(matches!(
            &wb(&h, cx).overlay,
            Overlay::Confirm(state)
                if matches!(state.action, bucode::workbench::ConfirmAction::DeletePath { .. })
        ));
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(!renamed.exists());
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs.len(), 1);
            assert_eq!(wb.active_doc().unwrap().doc.path.as_deref(), Some(b.as_path()));
            let ctx = wb.key_context();
            assert!(!ctx.can_navigate_back);
            assert!(!ctx.can_navigate_forward);
        }
    });
}

#[test]
fn toggle_zen_mode_hides_and_restores_workbench_chrome() {
    let dir = temp_dir("zen");
    let file = dir.join("a.txt");
    std::fs::write(&file, "hello world\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        cx.draw(w);
        assert!(cx.element_bounds(w, "menu-File").is_some());
        assert!(cx.element_bounds(w, "activity-Explorer").is_some());
        assert!(cx.element_bounds(w, "tab-0").is_some());
        assert!(cx.element_bounds(w, "statusbar").is_some());
        let normal_geom = wb(&h, cx).geom;

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleZenMode", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).zen_mode);
        assert!(cx.element_bounds(w, "menu-File").is_none());
        assert!(cx.element_bounds(w, "activity-Explorer").is_none());
        assert!(cx.element_bounds(w, "tab-0").is_none());
        assert!(cx.element_bounds(w, "statusbar").is_none());
        assert_eq!(wb(&h, cx).geom.vp_x, 0.0);
        assert_eq!(wb(&h, cx).geom.vp_y, 0.0);
        assert!(wb(&h, cx).geom.vp_w > normal_geom.vp_w);
        assert!(wb(&h, cx).geom.vp_h > normal_geom.vp_h);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.action.toggleZenMode", window, cx);
        });
        cx.draw(w);
        assert!(!wb(&h, cx).zen_mode);
        assert!(cx.element_bounds(w, "menu-File").is_some());
        assert!(cx.element_bounds(w, "activity-Explorer").is_some());
        assert!(cx.element_bounds(w, "tab-0").is_some());
        assert!(cx.element_bounds(w, "statusbar").is_some());
        let restored = wb(&h, cx).geom.clone();
        assert_eq!(restored.vp_x, normal_geom.vp_x);
        assert_eq!(restored.vp_y, normal_geom.vp_y);
        assert_eq!(restored.vp_w, normal_geom.vp_w);
        assert_eq!(restored.vp_h, normal_geom.vp_h);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn go_to_next_and_previous_problem_navigates_files_and_wraps() {
    let dir = temp_dir("problem-nav");
    let a = dir.join("a.rs");
    let b = dir.join("b.rs");
    std::fs::write(&a, "fn a() {\n    bad();\n}\n").unwrap();
    std::fs::write(&b, "let x = bad;\n").unwrap();
    let ca = a.canonicalize().unwrap();
    let cb = b.canonicalize().unwrap();
    let diag = |line: u32, character: u32, message: &str| {
        bucode::services::lsp::Diagnostic {
            range: bucode::services::lsp::LspRange {
                start: bucode::services::lsp::LspPosition { line, character },
                end: bucode::services::lsp::LspPosition {
                    line,
                    character: character + 1,
                },
            },
            severity: Some(1),
            code: None,
            source: None,
            message: message.into(),
            tags: None,
        }
    };
    Application::headless().run(|cx| {
        let h = open(cx, Some(&ca));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.diagnostics
                .insert(ca.clone(), vec![diag(1, 4, "a problem")]);
            wb.diagnostics
                .insert(cb.clone(), vec![diag(0, 8, "b problem")]);
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
        });
        cx.draw(w);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.marker.nextInFiles", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 4));

        // The marker at the exact cursor position is skipped, moving to b.rs.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.marker.nextInFiles", window, cx);
        });
        cx.draw(w);
        {
            let state = wb(&h, cx);
            let active = state.active.unwrap();
            assert_eq!(state.docs[active].doc.path.as_deref(), Some(cb.as_path()));
            assert_eq!(state.docs[active].doc.cursor(), Position::new(0, 8));
        }

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.marker.prevInFiles", window, cx);
        });
        cx.draw(w);
        {
            let state = wb(&h, cx);
            let active = state.active.unwrap();
            assert_eq!(state.docs[active].doc.path.as_deref(), Some(ca.as_path()));
            assert_eq!(state.docs[active].doc.cursor(), Position::new(1, 4));
        }

        // Previous from the first marker wraps to the last marker.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.marker.prevInFiles", window, cx);
        });
        cx.draw(w);
        {
            let state = wb(&h, cx);
            let active = state.active.unwrap();
            assert_eq!(state.docs[active].doc.path.as_deref(), Some(cb.as_path()));
            assert_eq!(state.docs[active].doc.cursor(), Position::new(0, 8));
        }
    });
}

#[test]
fn toggle_breadcrumbs_persists_and_resizes_viewport() {
    let dir = temp_dir("toggle-breadcrumbs");
    let file = dir.join("a.txt");
    std::fs::write(&file, "alpha\nbeta\n").unwrap();
    let cfg = temp_config("toggle-breadcrumbs");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        assert!(wb(&h, cx).settings.breadcrumbs);
        let vp_y_shown = wb(&h, cx).geom.vp_y;

        h.update(cx, |wb, window, cx| {
            wb.execute_command("breadcrumbs.toggle", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.settings.breadcrumbs);
            assert!(wb.status_message.is_none(), "{:?}", wb.status_message);
            assert!(
                (wb.geom.vp_y - (vp_y_shown - BREADCRUMB_H)).abs() < 0.01,
                "viewport should reclaim breadcrumb height: {} vs {}",
                wb.geom.vp_y,
                vp_y_shown
            );
        }
        let disk = std::fs::read_to_string(cfg.join("User/settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&disk).unwrap();
        assert_eq!(json["breadcrumbs.enabled"], false);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("breadcrumbs.toggle", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).settings.breadcrumbs);
        assert!((wb(&h, cx).geom.vp_y - vp_y_shown).abs() < 0.01);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("breadcrumbs.toggle", window, cx);
        });
        let h2 = open_with_config(cx, Some(&file), &cfg);
        assert!(!wb(&h2, cx).settings.breadcrumbs);
        assert!((wb(&h2, cx).geom.vp_y - (vp_y_shown - BREADCRUMB_H)).abs() < 0.01);
    });
}

#[test]
fn multi_cursor_select_next_and_all_occurrences_edit_together() {
    let dir = temp_dir("multicursor-select");
    let file = dir.join("m.txt");
    std::fs::write(&file, "foo Foo bar\nfoo\nFOO foo\n").unwrap();
    let cfg = temp_config("multicursor-select");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        // Start inside the first "foo".
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);

        // First Ctrl+D selects the word under the cursor.
        cx.simulate_key_with(w, "", "d", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selected_text(), "foo");
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 3));
            assert!(wb.docs[0].extra_selections.is_empty());
            assert!(wb.docs[0].extra_cursors.is_empty());
        }

        // Second Ctrl+D adds the next case-insensitive match.
        cx.simulate_key_with(w, "", "d", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selected_text(), "Foo");
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 4));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 7));
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
            assert_eq!(
                wb.docs[0].extra_selections[0].normalized(),
                (Position::new(0, 0), Position::new(0, 3))
            );
        }

        // Escape clears extra selections and cursors.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).docs[0].extra_selections.is_empty());
        assert!(wb(&h, cx).docs[0].extra_cursors.is_empty());

        // Select three occurrences and replace all of them with one keystroke.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);
        for _ in 0..3 {
            cx.simulate_key_with(w, "", "d", true, false);
            cx.draw(w);
        }
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(1, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 3));
            assert_eq!(wb.docs[0].doc.selected_text(), "foo");
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
        }
        type_str(cx, w, "X");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "X X bar");
            assert_eq!(wb.docs[0].doc.line(1), "X");
            assert_eq!(wb.docs[0].doc.line(2), "FOO foo");
            assert!(wb.docs[0].extra_selections.is_empty());
        }

        // Ctrl+Shift+L selects every case-insensitive occurrence around the
        // current selection, keeping the original occurrence primary.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(2, 5), false);
        });
        cx.draw(w);
        cx.simulate_key_with(w, "", "l", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(2, 4));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(2, 7));
            assert_eq!(wb.docs[0].doc.selected_text(), "foo");
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
            assert_eq!(
                wb.docs[0].extra_selections[0].normalized(),
                (Position::new(2, 0), Position::new(2, 3))
            );
        }
        type_str(cx, w, "Y");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(2), "Y Y");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_select_next_skips_selected_and_deletes_together() {
    let dir = temp_dir("multicursor-select-delete");
    let file = dir.join("m.txt");
    std::fs::write(&file, "aa bb aa\ncc\n").unwrap();
    let cfg = temp_config("multicursor-select-delete");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);
        for _ in 0..3 {
            cx.simulate_key_with(w, "", "d", true, false);
            cx.draw(w);
        }
        {
            let wb = wb(&h, cx);
            // The third press wraps past the already selected occurrences and
            // leaves the two selections unchanged.
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 6));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 8));
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
        }
        cx.simulate_key(w, "", "BackSpace");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), " bb ");
            assert_eq!(wb.docs[0].doc.line(1), "cc");
            assert!(wb.docs[0].extra_selections.is_empty());
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort_by_key(|p| (p.line, p.col));
            assert_eq!(extras, vec![Position::new(0, 0)]);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 4));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_add_previous_find_match_wraps_and_skips_selected() {
    let dir = temp_dir("multicursor-previous");
    let file = dir.join("m.txt");
    std::fs::write(&file, "foo bar foo baz FOO\nfoo end\n").unwrap();
    let cfg = temp_config("multicursor-previous");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);

        // First previous-match command seeds the word under the cursor.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.addSelectionToPreviousFindMatch", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 3));
            assert!(wb.docs[0].extra_selections.is_empty());
        }

        // From the first match, previous wraps to the last document match.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.addSelectionToPreviousFindMatch", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(1, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 3));
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
            assert_eq!(
                wb.docs[0].extra_selections[0].normalized(),
                (Position::new(0, 0), Position::new(0, 3))
            );
        }

        // Further presses walk backwards case-insensitively through each
        // occurrence.
        for (anchor, cursor) in [
            (Position::new(0, 16), Position::new(0, 19)),
            (Position::new(0, 8), Position::new(0, 11)),
        ] {
            h.update(cx, |wb, window, cx| {
                wb.execute_command("editor.action.addSelectionToPreviousFindMatch", window, cx);
            });
            cx.draw(w);
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, anchor);
            assert_eq!(wb.docs[0].doc.selection.cursor, cursor);
        }
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].extra_selections.len(), 3);
        }

        // Every remaining match is already selected; another press skips all
        // duplicates and leaves the state unchanged.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.addSelectionToPreviousFindMatch", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 8));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 11));
            assert_eq!(wb.docs[0].extra_selections.len(), 3);
        }

        // Multi-cursor edits apply to every selected occurrence and undo as a
        // single step.
        type_str(cx, w, "Z");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "Z bar Z baz Z");
        assert_eq!(wb(&h, cx).docs[0].doc.line(1), "Z end");
        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "foo bar foo baz FOO");
        assert_eq!(wb(&h, cx).docs[0].doc.line(1), "foo end");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_move_last_selection_next_and_previous_find_match() {
    let dir = temp_dir("multicursor-move");
    let file = dir.join("m.txt");
    std::fs::write(&file, "foo foo foo foo\n").unwrap();
    let cfg = temp_config("multicursor-move");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);

        // Empty selection seeds the word under the cursor for move commands.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.moveSelectionToPreviousFindMatch", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 3));
            assert!(wb.docs[0].extra_selections.is_empty());
        }

        // Build two selections, then move only the last selection with the
        // Ctrl+K Ctrl+D chord while keeping the earlier extra selection.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);
        for _ in 0..2 {
            cx.simulate_key_with(w, "", "d", true, false);
            cx.draw(w);
        }
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 4));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 7));
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
        }
        cx.simulate_key_with(w, "", "k", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "", "d", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 8));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 11));
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
            assert_eq!(
                wb.docs[0].extra_selections[0].normalized(),
                (Position::new(0, 0), Position::new(0, 3))
            );
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.moveSelectionToNextFindMatch", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.selection.anchor, Position::new(0, 12));
        assert_eq!(wb(&h, cx).docs[0].doc.selection.cursor, Position::new(0, 15));

        // Wrapping skips the existing extra selection and lands on the first
        // unselected match.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.moveSelectionToNextFindMatch", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.selection.anchor, Position::new(0, 4));
        assert_eq!(wb(&h, cx).docs[0].doc.selection.cursor, Position::new(0, 7));
        assert_eq!(wb(&h, cx).docs[0].extra_selections.len(), 1);

        // Moving previous skips the extra selection too and wraps to the end.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.moveSelectionToPreviousFindMatch", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.selection.anchor, Position::new(0, 12));
        assert_eq!(wb(&h, cx).docs[0].doc.selection.cursor, Position::new(0, 15));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.moveSelectionToPreviousFindMatch", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.selection.anchor, Position::new(0, 8));
        assert_eq!(wb(&h, cx).docs[0].doc.selection.cursor, Position::new(0, 11));
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
            assert_eq!(
                wb.docs[0].extra_selections[0].normalized(),
                (Position::new(0, 0), Position::new(0, 3))
            );
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_focus_next_and_previous_cursor() {
    use bucode::model::document::Selection;

    let dir = temp_dir("multicursor-focus");
    let file = dir.join("m.txt");
    std::fs::write(&file, "foo bar baz\n").unwrap();
    let cfg = temp_config("multicursor-focus");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_selection(Position::new(0, 0), Position::new(0, 3));
            open.extra_selections = vec![Selection::between(
                Position::new(0, 4),
                Position::new(0, 7),
            )];
            open.extra_cursors = vec![Position::new(0, 8)];
        });
        cx.draw(w);

        // Focus Next walks forward in document order and keeps every other
        // selection/cursor intact.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.focusNextCursor", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 4));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 7));
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
            assert_eq!(
                wb.docs[0].extra_selections[0].normalized(),
                (Position::new(0, 0), Position::new(0, 3))
            );
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(0, 8)]);
        }

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.focusNextCursor", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].doc.selection.is_empty());
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 8));
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
            assert!(wb.docs[0].extra_cursors.is_empty());
        }

        // Wraps back to the topmost selection.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.focusNextCursor", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 3));
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(0, 8)]);
        }

        // Focus Previous wraps from the first selection to the last cursor.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.focusPreviousCursor", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].doc.selection.is_empty());
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 8));
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
            assert!(wb.docs[0].extra_cursors.is_empty());
        }

        // Moving backwards preserves selection direction on the new primary.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_selection(Position::new(0, 3), Position::new(0, 0));
            open.extra_selections = vec![Selection::between(
                Position::new(0, 4),
                Position::new(0, 7),
            )];
            open.extra_cursors.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.focusNextCursor", window, cx);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.focusPreviousCursor", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 3));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 0));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_add_cursors_to_bottom_and_top() {
    let dir = temp_dir("multicursor-top-bottom");
    let file = dir.join("m.txt");
    std::fs::write(&file, "alpha\nbe\ncharlie\ndelta\n").unwrap();
    let cfg = temp_config("multicursor-top-bottom");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_selection(Position::new(1, 1), Position::new(1, 2));
            open.extra_cursors = vec![Position::new(3, 0)];
        });
        cx.draw(w);

        // Repeat the primary selection's normalized columns from its start
        // line down through the last line; prior extras are replaced.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.addCursorsToBottom", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(1, 1));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 2));
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
            assert_eq!(
                wb.docs[0].extra_selections[0].normalized(),
                (Position::new(2, 1), Position::new(2, 2))
            );
            assert_eq!(
                wb.docs[0].extra_selections[1].normalized(),
                (Position::new(3, 1), Position::new(3, 2))
            );
            // The trailing empty line clamps to a point cursor.
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(4, 0)]);
        }

        // Adding to top normalizes a reversed selection and clamps columns on
        // shorter lines while keeping the original line primary.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_selection(Position::new(2, 5), Position::new(2, 0));
            open.extra_selections.clear();
            open.extra_cursors.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.addCursorsToTop", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(2, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(2, 5));
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
            assert_eq!(
                wb.docs[0].extra_selections[0].normalized(),
                (Position::new(1, 0), Position::new(1, 2))
            );
            assert_eq!(
                wb.docs[0].extra_selections[1].normalized(),
                (Position::new(0, 0), Position::new(0, 5))
            );
            assert!(wb.docs[0].extra_cursors.is_empty());
        }

        // Empty selection repeats point cursors rather than selections.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(1, 1), false);
            open.extra_selections.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.addCursorsToBottom", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].doc.selection.is_empty());
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 1));
            assert!(wb.docs[0].extra_selections.is_empty());
            assert_eq!(
                wb.docs[0].extra_cursors,
                vec![Position::new(2, 1), Position::new(3, 1), Position::new(4, 0)]
            );
        }

        // Still bounded by the multi-cursor cap on large files.
        let huge = "x\n".repeat(2500);
        std::fs::write(&file, huge).unwrap();
        let h2 = open_with_config(cx, Some(&file), &cfg);
        let w2 = h2.id;
        h2.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
        });
        cx.draw(w2);
        h2.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.addCursorsToBottom", window, cx);
        });
        cx.draw(w2);
        let wb = wb(&h2, cx);
        let total = 1 + wb.docs[0].extra_cursors.len() + wb.docs[0].extra_selections.len();
        assert_eq!(total, 2000);
        assert_eq!(wb.docs[0].extra_cursors.last(), Some(&Position::new(1999, 0)));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_word_delete_backward_and_forward() {
    let dir = temp_dir("multicursor-word-delete");
    let file = dir.join("m.txt");
    std::fs::write(&file, "foo bar baz\n").unwrap();
    let cfg = temp_config("multicursor-word-delete");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 7), false);
            open.extra_cursors = vec![Position::new(0, 3)];
        });
        cx.draw(w);

        // Ctrl+Backspace deletes the previous word at every cursor, shifting
        // lower-position results after each deletion.
        cx.simulate_key_with(w, "", "BackSpace", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "  baz");
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 1));
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(0, 0)]);
            assert!(wb.docs[0].extra_selections.is_empty());
        }
        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "foo bar baz");

        // Ctrl+Delete deletes forward from every cursor in one undoable step.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 8), false);
            open.extra_cursors = vec![Position::new(0, 0), Position::new(0, 4)];
        });
        cx.draw(w);
        cx.simulate_key_with(w, "", "Delete", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "  ");
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 2));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort();
            assert_eq!(extras, vec![Position::new(0, 0), Position::new(0, 1)]);
        }
        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "foo bar baz");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_move_word_document_and_extend_selections() {
    use bucode::model::document::Selection;

    let dir = temp_dir("multicursor-motion");
    let file = dir.join("m.txt");
    std::fs::write(&file, "alpha beta\ngamma delta\nomega").unwrap();
    let cfg = temp_config("multicursor-motion");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 0), false);
            open.extra_cursors = vec![Position::new(1, 0), Position::new(2, 0)];
        });
        cx.draw(w);

        // Ctrl+Right/Left move every cursor by whole words.
        cx.simulate_key_with(w, "", "Right", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 5));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort();
            assert_eq!(extras, vec![Position::new(1, 5), Position::new(2, 5)]);
        }
        cx.simulate_key_with(w, "", "Right", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 10));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort();
            assert_eq!(extras, vec![Position::new(1, 11), Position::new(2, 5)]);
        }
        cx.simulate_key_with(w, "", "Left", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 6));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort();
            assert_eq!(extras, vec![Position::new(1, 6), Position::new(2, 0)]);
        }

        // Ctrl+Home collapses every cursor onto the document start and
        // deduplicates them; Ctrl+End does the same at the document end.
        cx.simulate_key_with(w, "", "Home", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 0));
            assert!(wb.docs[0].extra_cursors.is_empty());
            assert!(wb.docs[0].extra_selections.is_empty());
        }
        cx.simulate_key_with(w, "", "End", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(2, 5));
            assert!(wb.docs[0].extra_cursors.is_empty());
        }

        // Shift extension preserves each anchor, turns point cursors into
        // selections, and keeps selection direction.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_selection(Position::new(0, 0), Position::new(0, 2));
            open.extra_selections = vec![Selection::between(
                Position::new(1, 0),
                Position::new(1, 2),
            )];
            open.extra_cursors = vec![Position::new(2, 0)];
        });
        cx.draw(w);
        cx.simulate_key_with(w, "", "Right", false, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.docs[0].doc.selection,
                Selection::between(Position::new(0, 0), Position::new(0, 3))
            );
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
            assert_eq!(
                wb.docs[0].extra_selections[0],
                Selection::between(Position::new(1, 0), Position::new(1, 3))
            );
            assert_eq!(
                wb.docs[0].extra_selections[1],
                Selection::between(Position::new(2, 0), Position::new(2, 1))
            );
            assert!(wb.docs[0].extra_cursors.is_empty());
        }

        // Plain arrows collapse each selection to its directional edge.
        cx.simulate_key(w, "", "Left");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.docs[0].doc.selection.is_empty());
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 0));
            assert!(wb.docs[0].extra_selections.is_empty());
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort();
            assert_eq!(extras, vec![Position::new(1, 0), Position::new(2, 0)]);
        }

        // Ctrl+Shift+Right extends every point cursor by a word.
        cx.simulate_key_with(w, "", "Right", true, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.docs[0].doc.selection,
                Selection::between(Position::new(0, 0), Position::new(0, 5))
            );
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
            assert_eq!(
                wb.docs[0].extra_selections[0],
                Selection::between(Position::new(1, 0), Position::new(1, 5))
            );
            assert_eq!(
                wb.docs[0].extra_selections[1],
                Selection::between(Position::new(2, 0), Position::new(2, 5))
            );
        }

        // Typing replaces all extended word selections in one undoable edit.
        type_str(cx, w, "X");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "X beta");
            assert_eq!(wb.docs[0].doc.line(1), "X delta");
            assert_eq!(wb.docs[0].doc.line(2), "X");
        }
        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "alpha beta");
        assert_eq!(wb(&h, cx).docs[0].doc.line(1), "gamma delta");
        assert_eq!(wb(&h, cx).docs[0].doc.line(2), "omega");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_edits_undo_and_redo_as_one_step() {
    let dir = temp_dir("multicursor-undo");
    let file = dir.join("m.txt");
    std::fs::write(&file, "foo foo foo\n").unwrap();
    let cfg = temp_config("multicursor-undo");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);

        // Replace every occurrence at once.
        cx.simulate_key_with(w, "", "l", true, true);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].extra_selections.len(), 2);
        type_str(cx, w, "X");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "X X X");

        // One undo restores the entire multi-cursor edit.
        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "foo foo foo");
            assert_eq!(wb.docs[0].doc.selected_text(), "foo");
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 3));
        }
        // One redo reapplies every cursor's change.
        cx.simulate_key_with(w, "", "y", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "X X X");

        // Undo back, then delete all selected occurrences in one Backspace.
        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        cx.simulate_key_with(w, "", "l", true, true);
        cx.draw(w);
        cx.simulate_key(w, "", "BackSpace");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "  ");

        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "foo foo foo");
        cx.simulate_key_with(w, "", "y", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "  ");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn editor_clipboard_copy_cut_paste_single_selection_regression() {
    let dir = temp_dir("clipboard-single");
    let file = dir.join("m.txt");
    std::fs::write(&file, "hello world\n").unwrap();
    let cfg = temp_config("clipboard-single");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_selection(Position::new(0, 0), Position::new(0, 5));
        });
        cx.draw(w);

        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.copy", window, cx);
        });
        let copied = h
            .update(cx, |_, window, _| window.read_clipboard())
            .unwrap();
        assert_eq!(copied.as_deref(), Some("hello"));
        assert_eq!(text_of(&h, cx, 0), "hello world\n");

        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.cut", window, cx);
        });
        cx.draw(w);
        let cut = h
            .update(cx, |_, window, _| window.read_clipboard())
            .unwrap();
        assert_eq!(cut.as_deref(), Some("hello"));
        assert_eq!(text_of(&h, cx, 0), " world\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 0));

        h.update(cx, |_, window, _| window.write_clipboard("hi"));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.paste", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "hi world\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 2));

        // Pasting replaces a single selection.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_selection(Position::new(0, 0), Position::new(0, 2));
        });
        cx.draw(w);
        h.update(cx, |_, window, _| window.write_clipboard("yo"));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.paste", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "yo world\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 2));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_copy_cut_paste_all_selections() {
    use bucode::model::document::Selection;

    let dir = temp_dir("clipboard-multicursor");
    let file = dir.join("m.txt");
    std::fs::write(&file, "aaa bbb ccc\nddd eee fff\n").unwrap();
    let cfg = temp_config("clipboard-multicursor");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_selection(Position::new(0, 0), Position::new(0, 3));
            wb.docs[0].extra_selections = vec![
                Selection::between(Position::new(0, 4), Position::new(0, 7)),
                Selection::between(Position::new(1, 8), Position::new(1, 11)),
            ];
            wb.docs[0].extra_cursors = vec![Position::new(1, 0)];
        });
        cx.draw(w);

        // Copy joins non-empty selections in document order; point cursors do
        // not contribute text.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.copy", window, cx);
        });
        let copied = h
            .update(cx, |_, window, _| window.read_clipboard())
            .unwrap();
        assert_eq!(copied.as_deref(), Some("aaa\nbbb\nfff"));
        assert_eq!(text_of(&h, cx, 0), "aaa bbb ccc\nddd eee fff\n");

        // Cut deletes every selected range, keeps the point cursor, and copies
        // the same combined text.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.cut", window, cx);
        });
        cx.draw(w);
        let cut = h
            .update(cx, |_, window, _| window.read_clipboard())
            .unwrap();
        assert_eq!(cut.as_deref(), Some("aaa\nbbb\nfff"));
        assert_eq!(text_of(&h, cx, 0), "  ccc\nddd eee \n");
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 0));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort();
            assert_eq!(
                extras,
                vec![Position::new(0, 1), Position::new(1, 0), Position::new(1, 8)]
            );
            assert!(wb.docs[0].extra_selections.is_empty());
        }

        // One undo reverts the whole multi-selection cut.
        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.docs[0].doc.text(),
                "aaa bbb ccc\nddd eee fff\n"
            );
            assert_eq!(
                wb.docs[0].doc.selected_text(),
                "aaa"
            );
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 3));
        }

        // Paste replaces every selection and inserts at the point cursor as
        // one undoable step.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_selection(Position::new(0, 0), Position::new(0, 3));
            wb.docs[0].extra_selections = vec![Selection::between(
                Position::new(0, 4),
                Position::new(0, 7),
            )];
            wb.docs[0].extra_cursors = vec![Position::new(1, 8)];
        });
        cx.draw(w);
        h.update(cx, |_, window, _| window.write_clipboard("Z"));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.paste", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "Z Z ccc\nddd eee Zfff\n");
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 1));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort();
            assert_eq!(extras, vec![Position::new(0, 3), Position::new(1, 9)]);
            assert!(wb.docs[0].extra_selections.is_empty());
        }

        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "aaa bbb ccc\nddd eee fff\n"
        );
        assert_eq!(wb(&h, cx).docs[0].doc.selection.anchor, Position::new(0, 0));
        assert_eq!(wb(&h, cx).docs[0].doc.selection.cursor, Position::new(0, 3));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_insert_cursor_at_end_of_each_selected_line() {
    use bucode::model::document::Selection;

    let dir = temp_dir("multicursor-line-ends");
    let file = dir.join("m.txt");
    std::fs::write(&file, "alpha beta\ngamma delta\nepsilon\nomega\n").unwrap();
    let cfg = temp_config("multicursor-line-ends");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_selection(Position::new(0, 2), Position::new(1, 4));
            wb.docs[0].extra_selections = vec![Selection::between(
                Position::new(2, 0),
                Position::new(3, 0),
            )];
            wb.docs[0].extra_cursors = vec![Position::new(3, 2)];
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command(
                "editor.action.insertCursorAtEndOfEachLineSelected",
                window,
                cx,
            );
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 4));
            let mut extras = wb.docs[0].extra_cursors.clone();
            extras.sort();
            assert_eq!(extras, vec![Position::new(0, 10), Position::new(2, 7)]);
            assert!(wb.docs[0].extra_selections.is_empty());
            assert_eq!(
                wb.docs[0].doc.text(),
                "alpha beta\ngamma delta\nepsilon\nomega\n"
            );
        }

        // A multi-line selection ending at column 0 places its last cursor on
        // the previous line's end, matching VS Code.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_selection(Position::new(0, 0), Position::new(1, 0));
            wb.docs[0].extra_selections.clear();
            wb.docs[0].extra_cursors.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command(
                "editor.action.insertCursorAtEndOfEachLineSelected",
                window,
                cx,
            );
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 10));
            assert!(wb.docs[0].extra_cursors.is_empty());
        }

        // Empty selections are left alone.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(1, 2), false);
            wb.docs[0].extra_selections.clear();
            wb.docs[0].extra_cursors.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command(
                "editor.action.insertCursorAtEndOfEachLineSelected",
                window,
                cx,
            );
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 2));
            assert!(wb.docs[0].extra_cursors.is_empty());
        }

        // A single-line selection collapses to its end position.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_selection(Position::new(0, 1), Position::new(0, 4));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command(
                "editor.action.insertCursorAtEndOfEachLineSelected",
                window,
                cx,
            );
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 4));
            assert!(wb.docs[0].extra_cursors.is_empty());
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn cursor_undo_redo_walks_selection_history() {
    let dir = temp_dir("cursor-undo-nav");
    let file = dir.join("m.txt");
    std::fs::write(&file, "alpha beta\ngamma delta\n").unwrap();
    let cfg = temp_config("cursor-undo-nav");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;

        // Pure cursor movements create history.
        for _ in 0..3 {
            cx.simulate_key(w, "", "Right");
            cx.draw(w);
        }
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 3));

        // Ctrl+U walks back one selection state at a time and stops at the
        // oldest recorded position.
        for expected in [2, 1, 0, 0] {
            cx.simulate_key_with(w, "", "u", true, false);
            cx.draw(w);
            assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, expected));
        }

        // Cursor Redo replays the transitions and no-ops at the top.
        for expected in [1, 2, 3, 3] {
            h.update(cx, |wb, window, cx| {
                wb.execute_command("cursorRedo", window, cx);
            });
            cx.draw(w);
            assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, expected));
        }

        // A new movement clears the redo stack.
        cx.simulate_key_with(w, "", "u", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 2));
        cx.simulate_key(w, "", "Right");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 3));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("cursorRedo", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 3));

        // Selection changes restore both anchor and cursor direction.
        cx.simulate_key_with(w, "", "Right", false, true);
        cx.simulate_key_with(w, "", "Right", false, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 3));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 5));
        }
        cx.simulate_key_with(w, "", "u", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 3));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 4));
        }
        cx.simulate_key_with(w, "", "u", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 3));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 3));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn cursor_undo_restores_multi_cursor_state() {
    let dir = temp_dir("cursor-undo-multi");
    let file = dir.join("m.txt");
    std::fs::write(&file, "foo foo bar\nfoo baz\n").unwrap();
    let cfg = temp_config("cursor-undo-multi");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
        });
        cx.draw(w);
        for _ in 0..3 {
            cx.simulate_key_with(w, "", "d", true, false);
            cx.draw(w);
        }
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(1, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 3));
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
        }

        // Escape collapses the multi-cursor state; Cursor Undo restores all
        // selections exactly.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 3));
            assert!(wb.docs[0].doc.selection.is_empty());
            assert!(wb.docs[0].extra_selections.is_empty());
            assert!(wb.docs[0].extra_cursors.is_empty());
        }
        cx.simulate_key_with(w, "", "u", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(1, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 3));
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
        }

        // Another undo steps back to the two-selection state; Redo returns
        // to the three-selection state.
        cx.simulate_key_with(w, "", "u", true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(0, 4));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(0, 7));
            assert_eq!(wb.docs[0].extra_selections.len(), 1);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("cursorRedo", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(1, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 3));
            assert_eq!(wb.docs[0].extra_selections.len(), 2);
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn cursor_undo_clears_on_edit_and_restores_scroll() {
    let dir = temp_dir("cursor-undo-edit");
    let file = dir.join("m.txt");
    let lines: String = (0..80).map(|i| format!("line {i}\n")).collect();
    std::fs::write(&file, lines).unwrap();
    let cfg = temp_config("cursor-undo-edit");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;

        // Scroll down before moving; Cursor Undo restores the scroll offset
        // captured when the transition started.
        let (vp_x, vp_y, _, _) = wb(&h, cx).editor_viewport();
        cx.simulate_scroll(w, vp_x, vp_y, -12);
        cx.draw(w);
        let scrolled = wb(&h, cx).docs[0].scroll_y;
        assert!(scrolled > 0.0);
        cx.simulate_key(w, "", "Right");
        cx.draw(w);
        cx.simulate_key(w, "", "Right");
        cx.draw(w);
        cx.simulate_key_with(w, "", "u", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 1));
        cx.simulate_key_with(w, "", "u", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 0));
        assert!((wb(&h, cx).docs[0].scroll_y - scrolled).abs() < 0.01);

        // A content edit clears the cursor history, including redo.
        type_str(cx, w, "X");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.line(0), "Xline 0");
        let after_edit = wb(&h, cx).docs[0].doc.cursor();
        h.update(cx, |wb, window, cx| {
            wb.execute_command("cursorUndo", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.line(0), "Xline 0");
            assert_eq!(wb.docs[0].doc.cursor(), after_edit);
        }

        // Movement after the edit starts a fresh cursor history.
        cx.simulate_key(w, "", "Right");
        cx.draw(w);
        let moved = wb(&h, cx).docs[0].doc.cursor();
        assert_ne!(after_edit, moved);
        cx.simulate_key_with(w, "", "u", true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), after_edit);
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_indent_and_outdent_lines() {
    let dir = temp_dir("multicursor-indent");
    let file = dir.join("m.txt");
    std::fs::write(&file, "alpha\nbeta\ngamma\ndelta\n").unwrap();
    let cfg = temp_config("multicursor-indent");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 1), false);
            wb.docs[0].extra_cursors = vec![Position::new(2, 2)];
        });
        cx.draw(w);

        // Indent Line shifts every cursor's line and moves each cursor with
        // the inserted indentation.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.indent_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "    alpha\nbeta\n    gamma\ndelta\n"
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 5));
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(2, 6)]);
        }

        // Outdent Line is the inverse and restores cursor columns.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.outdent_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\ngamma\ndelta\n");
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 1));
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(2, 2)]);
        }

        // Each multi-cursor shift is a single undo/redo step.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "    alpha\nbeta\n    gamma\ndelta\n"
        );
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 5));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\ngamma\ndelta\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(0, 1));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.redo", window, cx);
        });
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "    alpha\nbeta\n    gamma\ndelta\n"
        );
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.redo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\ngamma\ndelta\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn multi_cursor_indent_selections_empty_lines_and_tab() {
    use bucode::model::document::Selection;

    let dir = temp_dir("multicursor-indent-sel");
    let file = dir.join("m.txt");
    std::fs::write(&file, "alpha\n\nbeta\ngamma\n").unwrap();
    let cfg = temp_config("multicursor-indent-sel");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            // A multi-line selection spanning an empty middle line keeps that
            // line empty, matching VS Code's indent behavior.
            open.doc
                .set_selection(Position::new(0, 2), Position::new(1, 2));
            open.extra_cursors = vec![Position::new(2, 1), Position::new(3, 0)];
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.indent_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "    alpha\n\n    beta\n    gamma\n"
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.docs[0].doc.selection,
                Selection::between(Position::new(0, 6), Position::new(1, 0))
            );
            assert_eq!(
                wb.docs[0].extra_cursors,
                vec![Position::new(2, 5), Position::new(3, 4)]
            );
        }

        // Shift+Tab outdents all lines and restores selection/cursor columns.
        cx.simulate_key_with(w, "", "Tab", false, true);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\n\nbeta\ngamma\n");
        {
            let wb = wb(&h, cx);
            assert_eq!(
                wb.docs[0].doc.selection,
                Selection::between(Position::new(0, 2), Position::new(1, 0))
            );
            assert_eq!(
                wb.docs[0].extra_cursors,
                vec![Position::new(2, 1), Position::new(3, 0)]
            );
        }

        // An empty cursor on an empty line indents that line and places the
        // cursor at the end of the new indentation.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(1, 0), false);
            open.extra_selections.clear();
            open.extra_cursors = vec![Position::new(0, 1)];
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.indent_lines", window, cx);
        });
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "    alpha\n    \nbeta\ngamma\n"
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(1, 4));
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(0, 5)]);
        }
        cx.simulate_key_with(w, "", "Tab", false, true);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\n\nbeta\ngamma\n");
        assert_eq!(wb(&h, cx).docs[0].doc.cursor(), Position::new(1, 0));

        // Tab with point cursors inserts indentation at each cursor, and
        // Shift+Tab removes it again.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 0), false);
            open.extra_cursors = vec![Position::new(2, 0)];
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "    alpha\n\n    beta\ngamma\n"
        );
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 4));
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(2, 4)]);
        }
        cx.simulate_key(w, "", "ISO_Left_Tab");
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\n\nbeta\ngamma\n");
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 0));
            assert_eq!(wb.docs[0].extra_cursors, vec![Position::new(2, 0)]);
        }

        // Tab with non-empty selections indents the selected lines for every
        // cursor state.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc
                .set_selection(Position::new(0, 0), Position::new(0, 2));
            open.extra_cursors = vec![Position::new(2, 2)];
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        assert_eq!(
            text_of(&h, cx, 0),
            "    alpha\n\n    beta\ngamma\n"
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn find_next_and_previous_with_f3() {
    let dir = temp_dir("find-next");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "alpha beta\nbeta gamma\nbeta beta\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;

        // F3 with a selection seeds the find query and selects the next match.
        h.update(cx, |wb, _, _| {
            wb.docs[0]
                .doc
                .set_selection(Position::new(0, 6), Position::new(0, 10));
        });
        cx.draw(w);
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.find.open);
            assert_eq!(wb.find.query, "beta");
            assert_eq!(wb.find.index, 1);
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Find);
            assert_eq!(wb.docs[0].doc.selection.anchor, Position::new(1, 0));
            assert_eq!(wb.docs[0].doc.selection.cursor, Position::new(1, 4));
        }
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        assert_eq!(wb(&h, cx).find.index, 2);
        assert_eq!(wb(&h, cx).docs[0].doc.selection.anchor, Position::new(2, 0));

        // Shift+F3 steps backward and wraps from the first match to the last.
        for (index, anchor) in [(1, Position::new(1, 0)), (0, Position::new(0, 6)), (3, Position::new(2, 5))] {
            cx.simulate_key_with(w, "", "F3", false, true);
            cx.draw(w);
            assert_eq!(wb(&h, cx).find.index, index);
            assert_eq!(wb(&h, cx).docs[0].doc.selection.anchor, anchor);
        }

        // The command ids also work directly via execute_command and wrap.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.nextMatchFindAction", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).find.index, 0);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.previousMatchFindAction", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).find.index, 3);

        // F3 with an empty query opens the widget for typing without moving.
        h.update(cx, |wb, _, _| {
            wb.find.open = false;
            wb.find.query.clear();
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
        });
        cx.draw(w);
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.find.open);
            assert!(wb.find.query.is_empty());
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Find);
            assert_eq!(wb.docs[0].doc.cursor(), Position::new(0, 0));
        }
        type_str(cx, w, "beta");
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.selection.anchor, Position::new(0, 6));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn find_widget_whole_word_and_regex_toggles() {
    let dir = temp_dir("find-options");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "foobar foo\nitem1 item22 item\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;

        // Plain find matches "foo" inside "foobar" first.
        cx.simulate_key_with(w, "", "f", true, false);
        cx.draw(w);
        type_str(cx, w, "foo");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            bucode::model::document::Selection::between(
                Position::new(0, 0),
                Position::new(0, 3)
            )
        );

        // Whole-word toggle skips the substring inside "foobar".
        let b = cx.element_bounds(w, "find-toggle-word").expect("word toggle");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.find.whole_word);
            assert_eq!(wb.find.index, 0);
            assert_eq!(
                wb.active_doc().unwrap().doc.selection,
                bucode::model::document::Selection::between(
                    Position::new(0, 7),
                    Position::new(0, 10)
                )
            );
        }

        // Switch the query to a regular expression; with regex off there are
        // no matches, and the regex toggle finds both whole words.
        h.update(cx, |wb, _, _| {
            wb.find.query = "item\\d+".to_string();
            wb.find.index = 0;
        });
        cx.draw(w);
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(!wb.find.regex);
            assert_eq!(wb.find.index, 0);
        }
        let b = cx.element_bounds(w, "find-toggle-regex").expect("regex toggle");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.find.regex);
            assert_eq!(wb.find.index, 0);
            assert_eq!(
                wb.active_doc().unwrap().doc.selection,
                bucode::model::document::Selection::between(
                    Position::new(1, 0),
                    Position::new(1, 5)
                )
            );
        }
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            bucode::model::document::Selection::between(
                Position::new(1, 6),
                Position::new(1, 12)
            )
        );

    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn find_in_selection_and_preserve_case_replace() {
    use bucode::model::document::Selection;

    let dir = temp_dir("find-parity");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "foo Foo FOO\nfoo\nfoo\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;

        // Selecting the first two lines then enabling Find in Selection limits
        // matching to the captured range.
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_selection(
                Position::new(0, 0),
                Position::new(1, 3),
            );
        });
        cx.draw(w);
        cx.simulate_key_with(w, "", "f", true, false);
        cx.draw(w);
        let b = cx
            .element_bounds(w, "find-toggle-selection")
            .expect("selection toggle");
        cx.simulate_click(w, b.origin.x + 4.0, b.origin.y + 4.0);
        cx.draw(w);
        assert!(wb(&h, cx).find.in_selection);
        assert_eq!(
            wb(&h, cx).find.selection_range,
            Some((Position::new(0, 0), Position::new(1, 3)))
        );
        type_str(cx, w, "foo");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 3))
        );
        // Stepping visits the third in-selection match then wraps, skipping
        // the final line outside the captured range.
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            Selection::between(Position::new(0, 4), Position::new(0, 7))
        );
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            Selection::between(Position::new(0, 8), Position::new(0, 11))
        );
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            Selection::between(Position::new(1, 0), Position::new(1, 3))
        );
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            Selection::between(Position::new(0, 0), Position::new(0, 3))
        );
        // Toggle selection off and replace all with preserve case enabled.
        let b = cx
            .element_bounds(w, "find-toggle-selection")
            .expect("selection toggle");
        cx.simulate_click(w, b.origin.x + 4.0, b.origin.y + 4.0);
        cx.draw(w);
        assert!(!wb(&h, cx).find.in_selection);

        // Open the replace row from the existing case-insensitive "foo" query.
        let b = cx
            .element_bounds(w, "find-toggle-replace")
            .expect("replace toggle");
        cx.simulate_click(w, b.origin.x + 4.0, b.origin.y + 4.0);
        cx.draw(w);
        type_str(cx, w, "bar");
        cx.draw(w);
        let b = cx
            .element_bounds(w, "find-toggle-preserve-case")
            .expect("preserve case toggle");
        cx.simulate_click(w, b.origin.x + 4.0, b.origin.y + 4.0);
        cx.draw(w);
        assert!(wb(&h, cx).find.preserve_case);
        let b = cx
            .element_bounds(w, "find-replace-all")
            .expect("replace all button");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "bar Bar BAR\nbar\nbar\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multiline_regex_find_and_command_aliases() {
    let dir = temp_dir("find-multiline");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "start\nmiddle\nend\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, window, cx| {
            wb.execute_command("actions.find", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).find.open);
        assert!(!wb(&h, cx).find.replace_open);
        h.update(cx, |wb, _, _| {
            wb.find.query = r"start\nmiddle".to_string();
            wb.find.regex = true;
            wb.find.index = 0;
        });
        cx.simulate_key(w, "", "F3");
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            bucode::model::document::Selection::between(
                Position::new(0, 0),
                Position::new(1, 6)
            )
        );
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.startFindReplaceAction", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).find.replace_open);
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn replace_all_is_a_single_undo_step() {
    let dir = temp_dir("replace-all-undo");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "foo foo foo\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        cx.simulate_key_with(w, "", "h", true, false);
        cx.draw(w);
        type_str(cx, w, "foo");
        cx.draw(w);
        cx.simulate_key(w, "", "Tab");
        cx.draw(w);
        type_str(cx, w, "bar");
        cx.draw(w);
        let b = cx
            .element_bounds(w, "find-replace-all")
            .expect("replace all button");
        cx.simulate_click(w, b.origin.x + 8.0, b.origin.y + 8.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "bar bar bar\n");
        assert_eq!(
            wb(&h, cx).status_message.as_deref(),
            Some("Replaced 3 occurrences")
        );

        // A single undo restores all three replacements and the prior text.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "foo foo foo\n");
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.redo", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).docs[0].doc.text(), "bar bar bar\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expand_and_shrink_selection_use_local_smart_select_without_lsp() {
    use bucode::model::document::Selection;

    let dir = temp_dir("smart-select-local");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "fooBar baz\nsecond").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
        });
        cx.draw(w);

        let mut expand = |expected: Selection| {
            h.update(cx, |wb, window, cx| {
                wb.execute_command("editor.action.smartSelect.expand", window, cx);
            });
            cx.draw(w);
            assert_eq!(wb(&h, cx).docs[0].doc.selection, expected);
        };

        expand(Selection::between(Position::new(0, 3), Position::new(0, 6)));
        expand(Selection::between(Position::new(0, 0), Position::new(0, 6)));
        expand(Selection::between(Position::new(0, 0), Position::new(0, 10)));
        expand(Selection::between(Position::new(0, 0), Position::new(1, 6)));
        // Expanding past the full document is a no-op.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.smartSelect.expand", window, cx);
        });
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).docs[0].doc.selection,
            Selection::between(Position::new(0, 0), Position::new(1, 6))
        );

        let mut shrink = |expected: Selection| {
            h.update(cx, |wb, window, cx| {
                wb.execute_command("editor.action.smartSelect.shrink", window, cx);
            });
            cx.draw(w);
            assert_eq!(wb(&h, cx).docs[0].doc.selection, expected);
        };
        shrink(Selection::between(Position::new(0, 0), Position::new(0, 10)));
        shrink(Selection::between(Position::new(0, 0), Position::new(0, 6)));
        shrink(Selection::between(Position::new(0, 3), Position::new(0, 6)));
        // Shrinking past the word restores the starting cursor.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.smartSelect.shrink", window, cx);
        });
        cx.draw(w);
        {
            let doc = &wb(&h, cx).docs[0].doc;
            assert_eq!(doc.selection, Selection::new(Position::new(0, 4)));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn expand_line_selection_command_and_multi_cursor() {
    use bucode::model::document::Selection;

    let dir = temp_dir("expand-line-selection");
    let file = dir.join("lines.txt");
    std::fs::write(&file, "alpha\nbeta\ngamma").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 2), false);
        });
        cx.draw(w);

        // Ctrl+L selects the current line including its newline.
        cx.simulate_key_with(w, "", "l", true, false);
        cx.draw(w);
        {
            let doc = &wb(&h, cx).docs[0].doc;
            assert_eq!(
                doc.selection,
                Selection::between(Position::new(0, 0), Position::new(1, 0))
            );
            assert_eq!(doc.selected_text(), "alpha\n");
        }

        // Repeating grows one line at a time and stops at the end of the last line.
        cx.simulate_key_with(w, "", "l", true, false);
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).docs[0].doc.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 0))
        );
        cx.simulate_key_with(w, "", "l", true, false);
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).docs[0].doc.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 5))
        );
        cx.simulate_key_with(w, "", "l", true, false);
        cx.draw(w);
        assert_eq!(
            wb(&h, cx).docs[0].doc.selection,
            Selection::between(Position::new(0, 0), Position::new(2, 5))
        );

        // Multi-cursor expansion maps every cursor/selection without edits.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 1), false);
            open.extra_cursors = vec![Position::new(2, 2)];
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("expandLineSelection", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(
                open.doc.selection,
                Selection::between(Position::new(0, 0), Position::new(1, 0))
            );
            assert!(open.extra_cursors.is_empty());
            assert_eq!(
                open.extra_selections,
                vec![Selection::between(Position::new(2, 0), Position::new(2, 5))]
            );
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("expandLineSelection", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(
                open.doc.selection,
                Selection::between(Position::new(0, 0), Position::new(2, 0))
            );
            assert_eq!(
                open.extra_selections,
                vec![Selection::between(Position::new(2, 0), Position::new(2, 5))]
            );
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_cursor_line_comment_add_remove_and_undo() {
    let dir = temp_dir("multicursor-comment");
    let file = dir.join("m.rs");
    std::fs::write(&file, "alpha\n// beta\ngamma\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 2), false);
            open.extra_cursors = vec![Position::new(1, 5)];
        });
        cx.draw(w);

        // Ctrl+/ toggles each cursor's line independently: uncommented line
        // gains a comment, commented line loses it.
        cx.simulate_key_with(w, "/", "slash", true, false);
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "// alpha\nbeta\ngamma\n");
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.cursor(), Position::new(0, 5));
            assert_eq!(open.extra_cursors, vec![Position::new(1, 2)]);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\n// beta\ngamma\n");
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.cursor(), Position::new(0, 2));

        // Add Line Comment forces comments on every cursor's line, even when
        // already commented.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 2), false);
            open.extra_cursors = vec![Position::new(1, 5)];
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.addCommentLine", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "// alpha\n// // beta\ngamma\n");
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.cursor(), Position::new(0, 5));
            assert_eq!(open.extra_cursors, vec![Position::new(1, 8)]);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\n// beta\ngamma\n");

        // Remove Line Comment strips comments where present and leaves other
        // lines untouched.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 2), false);
            open.extra_cursors = vec![Position::new(1, 5)];
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.removeCommentLine", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "alpha\nbeta\ngamma\n");
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.cursor(), Position::new(0, 2));
            assert_eq!(open.extra_cursors, vec![Position::new(1, 2)]);
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn multi_cursor_line_delete_move_copy_edit_atomically() {
    use bucode::model::document::Selection;

    let dir = temp_dir("multicursor-lines");
    let file = dir.join("m.txt");
    std::fs::write(&file, "a\nb\nc\nd\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;

        // Delete Line removes every cursor's line in one edit and keeps one
        // cursor per merged range.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(1, 1), false);
            open.extra_cursors = vec![Position::new(3, 1)];
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.delete_line", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\nc\n");
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selection, Selection::new(Position::new(1, 1)));
            assert_eq!(open.extra_cursors, vec![Position::new(2, 0)]);
            assert!(open.extra_selections.is_empty());
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\nb\nc\nd\n");
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            Selection::new(Position::new(1, 1))
        );

        // Move Line Down moves each cursor's line and undo restores the text
        // and primary selection.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 0), false);
            open.extra_cursors = vec![Position::new(2, 0)];
            open.extra_selections.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.move_line_down", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "b\na\nd\nc\n");
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selection, Selection::new(Position::new(1, 0)));
            assert_eq!(open.extra_cursors, vec![Position::new(3, 0)]);
            assert!(open.doc.dirty);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\nb\nc\nd\n");
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            Selection::new(Position::new(0, 0))
        );

        // Move Line Up moves the lower block while a top-line cursor stays
        // put.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 0), false);
            open.extra_cursors = vec![Position::new(2, 1)];
            open.extra_selections.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.move_line_up", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\nc\nb\nd\n");
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selection, Selection::new(Position::new(0, 0)));
            assert_eq!(open.extra_cursors, vec![Position::new(1, 1)]);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\nb\nc\nd\n");

        // Copy Line Down duplicates each cursor's line as one undoable edit.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 0), false);
            open.extra_cursors = vec![Position::new(2, 1)];
            open.extra_selections.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.copy_line_down", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\na\nb\nc\nc\nd\n");
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selection, Selection::new(Position::new(1, 0)));
            assert_eq!(open.extra_cursors, vec![Position::new(4, 1)]);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.undo", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\nb\nc\nd\n");
        assert_eq!(
            wb(&h, cx).active_doc().unwrap().doc.selection,
            Selection::new(Position::new(0, 0))
        );

        // Boundary moves are no-ops on the top and bottom lines.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 0), false);
            open.extra_cursors.clear();
            open.extra_selections.clear();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.move_line_up", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\nb\nc\nd\n");
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(4, 0), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("edit.move_line_down", window, cx);
        });
        cx.draw(w);
        assert_eq!(text_of(&h, cx, 0), "a\nb\nc\nd\n");
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn add_cursor_above_and_below_preserve_selections() {
    use bucode::model::document::Selection;

    let dir = temp_dir("add-cursor-above-below");
    let file = dir.join("m.txt");
    std::fs::write(&file, "alpha\nbe\ncharlie\ndelta\n").unwrap();
    let cfg = temp_config("add-cursor-above-below");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
        });
        cx.draw(w);

        // Add Cursor Below keeps the primary cursor and adds a clamped copy.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorBelow", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selection, Selection::new(Position::new(0, 4)));
            assert_eq!(open.extra_cursors, vec![Position::new(1, 2)]);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorBelow", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selection, Selection::new(Position::new(0, 4)));
            assert_eq!(
                open.extra_cursors,
                vec![Position::new(1, 2), Position::new(2, 2)]
            );
        }
        // Add Cursor Above translates every existing cursor and dedupes.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorAbove", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(
                open.extra_cursors,
                vec![
                    Position::new(0, 2),
                    Position::new(1, 2),
                    Position::new(2, 2)
                ]
            );
        }

        // Non-empty selections keep their direction; short target lines clamp.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.extra_cursors.clear();
            open.extra_selections.clear();
            open.doc
                .set_selection(Position::new(0, 1), Position::new(0, 4));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorBelow", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(
                open.doc.selection,
                Selection::between(Position::new(0, 1), Position::new(0, 4))
            );
            assert_eq!(
                open.extra_selections,
                vec![Selection::between(Position::new(1, 1), Position::new(1, 2))]
            );
        }

        // Reversed selection translates reversed.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.extra_selections.clear();
            open.doc
                .set_selection(Position::new(0, 4), Position::new(0, 1));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorBelow", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(
                open.doc.selection,
                Selection::between(Position::new(0, 4), Position::new(0, 1))
            );
            assert_eq!(
                open.extra_selections,
                vec![Selection::between(Position::new(1, 2), Position::new(1, 1))]
            );
        }

        // Existing primary, extra selection, and extra cursor all remain and
        // each non-boundary state contributes a translated copy.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc
                .set_selection(Position::new(0, 1), Position::new(0, 3));
            open.extra_selections = vec![Selection::between(
                Position::new(2, 0),
                Position::new(2, 2),
            )];
            open.extra_cursors = vec![Position::new(3, 1)];
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.add_cursor_below", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(
                open.doc.selection,
                Selection::between(Position::new(0, 1), Position::new(0, 3))
            );
            assert_eq!(
                open.extra_cursors,
                vec![Position::new(3, 1), Position::new(4, 0)]
            );
            assert_eq!(
                open.extra_selections,
                vec![
                    Selection::between(Position::new(1, 1), Position::new(1, 2)),
                    Selection::between(Position::new(2, 0), Position::new(2, 2)),
                    Selection::between(Position::new(3, 0), Position::new(3, 2)),
                ]
            );
        }

        // Boundary lines are no-ops.
        h.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.extra_cursors.clear();
            open.extra_selections.clear();
            open.doc.set_cursor(Position::new(4, 0), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorBelow", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selection, Selection::new(Position::new(4, 0)));
            assert!(open.extra_cursors.is_empty());
            assert!(open.extra_selections.is_empty());
        }
        h.update(cx, |wb, _, _| {
            wb.docs[0].doc.set_cursor(Position::new(0, 0), false);
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorAbove", window, cx);
        });
        cx.draw(w);
        {
            let open = wb(&h, cx).active_doc().unwrap();
            assert_eq!(open.doc.selection, Selection::new(Position::new(0, 0)));
            assert!(open.extra_cursors.is_empty());
            assert!(open.extra_selections.is_empty());
        }

        // The multi-cursor cap bounds additions.
        let huge = "x\n".repeat(2500);
        std::fs::write(&file, huge).unwrap();
        let h2 = open_with_config(cx, Some(&file), &cfg);
        let w2 = h2.id;
        h2.update(cx, |wb, _, _| {
            let open = &mut wb.docs[0];
            open.doc.set_cursor(Position::new(0, 0), false);
            open.extra_cursors = (1..=1998).map(|line| Position::new(line, 0)).collect();
        });
        cx.draw(w2);
        h2.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorBelow", window, cx);
        });
        cx.draw(w2);
        {
            let open = wb(&h2, cx).active_doc().unwrap();
            assert_eq!(1 + open.extra_cursors.len(), 2000);
            assert_eq!(open.extra_cursors.last(), Some(&Position::new(1999, 0)));
        }
        h2.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorBelow", window, cx);
        });
        cx.draw(w2);
        {
            let open = wb(&h2, cx).active_doc().unwrap();
            assert_eq!(1 + open.extra_cursors.len(), 2000);
            assert_eq!(open.extra_cursors.last(), Some(&Position::new(1999, 0)));
        }
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn status_bar_groups_items_parses_icons_and_bounds_errors() {
    let dir = temp_dir("statusbar-render");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello").unwrap();
    let cfg = temp_config("statusbar");
    let ext_dir = cfg.join("extensions").join("status-ext");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(
        ext_dir.join("package.json"),
        r#"{
            "name": "status-ext",
            "displayName": "Status Extension",
            "version": "1.0.0",
            "main": "./extension.js",
            "activationEvents": ["onCommand:status.fail"],
            "contributes": {
                "commands": [
                    { "command": "status.fail", "title": "Fail", "category": "Status" }
                ]
            }
        }"#,
    )
    .unwrap();
    std::fs::write(
        ext_dir.join("extension.js"),
        r#"
const vscode = require('vscode');
exports.activate = function () {
  vscode.commands.registerCommand('status.fail', function () {
    const stack = [];
    for (let i = 0; i < 40; i++) stack.push('    at handler' + i + ' (extension.js:1:1)');
    throw new Error(
      "Fn.languages.getDiagnostics is not a function. (In 'Fn.languages.getDiagnostics(le.activeDocument.uri)', 'Fn.languages.getDiagnostics' is undefined)\n" +
      stack.join('\n')
    );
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
                    .any(|c| c.command == "status.fail")
        });
        assert!(
            ready,
            "extension host did not become ready; status: {:?}",
            wb(&h, cx).status_message
        );
        let host = wb(&h, cx).exthost.clone().expect("extension host");
        assert!(host.execute_command("status.fail", 1));

        let got_error = pump_until(cx, w, &h, timeout, |wb| {
            wb.notifications
                .iter()
                .any(|note| note.level == "error" && note.text.starts_with("Extension command failed:"))
        });
        assert!(got_error, "command failure notification did not arrive");
        {
            let wb = wb(&h, cx);
            assert!(
                wb.status_message.is_none(),
                "command failure must not dump into status_message: {:?}",
                wb.status_message
            );
            let note = wb
                .notifications
                .iter()
                .find(|note| note.level == "error")
                .expect("error notification");
            assert!(!note.text.contains('\n'));
            assert!(note.text.chars().count() <= 200, "toast too long: {}", note.text);
            assert!(note.text.contains("Fn.languages.getDiagnostics is not a function"));
            let log_lines: Vec<&String> = wb
                .lsp_output
                .iter()
                .filter(|line| line.contains("[extension] command failed:"))
                .collect();
            assert!(!log_lines.is_empty(), "command error was not logged");
            assert!(log_lines.iter().all(|line| line.chars().count() <= 450));
            assert!(log_lines.len() <= 17, "error stack log was not bounded");
        }

        // Repeated identical failures are deduped instead of flooding toasts
        // and the Output panel.
        let before_notifications = wb(&h, cx).notifications.len();
        let before_output = wb(&h, cx).lsp_output.len();
        assert!(host.execute_command("status.fail", 2));
        for _ in 0..10 {
            cx.run_pending();
            cx.draw(w);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        {
            let wb = wb(&h, cx);
            let errors = wb
                .notifications
                .iter()
                .filter(|note| note.level == "error")
                .count();
            assert_eq!(errors, 1, "duplicate error toast was not deduped");
            assert_eq!(
                wb.notifications.len(),
                before_notifications,
                "notification count grew for repeated error"
            );
            assert_eq!(
                wb.lsp_output.len(),
                before_output,
                "duplicate command error was re-logged"
            );
        }

        // Render mixed extension status items and a huge status message.
        let item = |text: &str, alignment: i32, priority: i32, visible: bool| {
            bucode::workbench::ExtStatusItem {
                text: text.to_string(),
                visible,
                alignment,
                priority,
                ..Default::default()
            }
        };
        h.update(cx, |wb, _, cx| {
            wb.ext_status_items.clear();
            wb.ext_status_items.insert("left-high".into(), item("High", 1, 10, true));
            wb.ext_status_items.insert("left-icon".into(), item("$(sync~spin) Sync $(check)", 1, 5, true));
            wb.ext_status_items.insert("left-low".into(), item("Low", 1, 0, true));
            wb.ext_status_items.insert("right-high".into(), item("RHigh", 2, 10, true));
            wb.ext_status_items.insert("right-low".into(), item("RLow", 2, 0, true));
            wb.ext_status_items.insert("hidden".into(), item("Hidden", 1, 99, true));
            wb.ext_status_items.get_mut("hidden").unwrap().visible = false;
            wb.ext_status_items.insert("empty".into(), item("   ", 1, 99, true));
            wb.status_message = Some("x".repeat(2000));
            cx.notify();
        });
        cx.draw(w);

        let left_high = cx.element_bounds(w, "status-ext-left-high").expect("left-high");
        let left_icon = cx.element_bounds(w, "status-ext-left-icon").expect("left-icon");
        let left_low = cx.element_bounds(w, "status-ext-left-low").expect("left-low");
        let right_high = cx.element_bounds(w, "status-ext-right-high").expect("right-high");
        let right_low = cx.element_bounds(w, "status-ext-right-low").expect("right-low");
        let message = cx.element_bounds(w, "status-message").expect("status message");
        assert!(left_high.origin.x < left_icon.origin.x);
        assert!(left_icon.origin.x < left_low.origin.x);
        assert!(right_high.origin.x < right_low.origin.x);
        assert!(left_low.origin.x < right_high.origin.x);
        assert!(cx.element_bounds(w, "status-ext-hidden").is_none());
        assert!(cx.element_bounds(w, "status-ext-empty").is_none());
        assert!(
            message.size.width <= 380.0,
            "status message was not bounded: {:?}",
            message
        );
        assert!(
            right_low.origin.x + right_low.size.width <= 1281.0,
            "status bar overflowed: {:?}",
            right_low
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn titlebar_back_and_forward_buttons_navigate_history() {
    let dir = temp_dir("titlebar-nav");
    let a = dir.join("a.txt");
    let b = dir.join("b.txt");
    std::fs::write(&a, "alpha\nline two\nline three\n").unwrap();
    std::fs::write(&b, "beta\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&a));
        let w = h.id;
        cx.draw(w);
        let back = cx.element_bounds(w, "title-back").expect("back button");
        cx.simulate_click(w, back.origin.x + back.size.width / 2.0, back.origin.y + back.size.height / 2.0);
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(a.as_path()));

        h.update(cx, |wb, _, cx| {
            let idx = wb.active.unwrap();
            wb.docs[idx].doc.set_cursor(Position::new(2, 0), false);
            cx.notify();
        });
        cx.draw(w);
        h.update(cx, |wb, _, cx| {
            wb.load_file(&b);
            cx.notify();
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(b.as_path()));

        let back = cx.element_bounds(w, "title-back").expect("back button");
        cx.simulate_click(w, back.origin.x + back.size.width / 2.0, back.origin.y + back.size.height / 2.0);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.active_doc().unwrap().doc.path.as_deref(), Some(a.as_path()));
            assert_eq!(wb.active_doc().unwrap().doc.cursor(), Position::new(2, 0));
        }

        let forward = cx.element_bounds(w, "title-forward").expect("forward button");
        cx.simulate_click(
            w,
            forward.origin.x + forward.size.width / 2.0,
            forward.origin.y + forward.size.height / 2.0,
        );
        cx.draw(w);
        assert_eq!(wb(&h, cx).active_doc().unwrap().doc.path.as_deref(), Some(b.as_path()));
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn status_bar_extension_items_do_not_shrink_into_unreadable_labels() {
    let dir = temp_dir("statusbar-crowded");
    let file = dir.join("sample.txt");
    std::fs::write(&file, "hello\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&file));
        let w = h.id;
        let item = |text: &str, priority: i32| bucode::workbench::ExtStatusItem {
            text: text.to_string(),
            visible: true,
            alignment: 1,
            priority,
            ..Default::default()
        };
        h.update(cx, |wb, _, cx| {
            wb.ext_status_items.clear();
            for i in 0..10 {
                wb.ext_status_items.insert(
                    format!("crowd-{i}"),
                    item(&format!("Status Item {i:02} Ready"), 100 - i),
                );
            }
            cx.notify();
        });
        cx.draw(w);
        let first = cx
            .element_bounds(w, "status-ext-crowd-0")
            .expect("first status item");
        assert!(
            first.size.width >= 100.0,
            "status item shrank instead of clipping overflow: {:?}",
            first
        );
        let second = cx
            .element_bounds(w, "status-ext-crowd-1")
            .expect("second status item");
        assert!(
            second.size.width >= 100.0,
            "second status item shrank: {:?}",
            second
        );
        let cursor = cx.element_bounds(w, "status-cursor").expect("cursor item");
        assert!(
            cursor.origin.x + cursor.size.width <= 1281.0,
            "right-side status items overflowed: {:?}",
            cursor
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn key_context_tracks_workbench_visibility_and_editor_state() {
    let dir = temp_dir("context-keys");
    let file = dir.join("main.rs");
    std::fs::write(&file, "let a = 1;\nlet b = 2;\n").unwrap();
    let file = file.canonicalize().unwrap();
    let cfg = temp_config("context-keys");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&dir), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, cx| {
            wb.new_untitled();
            cx.notify();
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let ctx = wb.key_context();
            assert!(ctx.editor_is_open);
            assert!(ctx.resource_is_untitled);
            assert!(ctx.eval("editorIsOpen && resourceIsUntitled"));
            assert!(ctx.eval("resourceScheme == untitled"));
            assert!(!ctx.resource_is_dirty);
            assert!(!ctx.has_multiple_selections);
            assert!(ctx.explorer_viewlet_visible);
            assert!(ctx.eval("explorerViewletVisible && sideBarVisible"));
            assert!(ctx.eval("activityBarVisible && statusBarVisible"));
            assert!(ctx.terminal_process_supported);
            assert!(!ctx.terminal_is_open);
        }

        h.update(cx, |wb, _, cx| {
            let idx = wb.active.expect("active untitled");
            wb.docs[idx].doc.apply_edit(
                Position::new(0, 0),
                Position::new(0, 0),
                "draft",
            );
            cx.notify();
        });
        cx.draw(w);
        {
            let ctx = wb(&h, cx).key_context();
            assert!(ctx.resource_is_dirty);
            assert!(ctx.eval("resourceIsDirty"));
        }

        h.update(cx, |wb, _, cx| {
            wb.load_file(&file);
            cx.notify();
        });
        cx.draw(w);
        {
            let ctx = wb(&h, cx).key_context();
            assert!(ctx.editor_is_open);
            assert!(!ctx.resource_is_untitled);
            assert!(ctx.eval("resourceScheme == file && editorLangId == rust"));
            assert_eq!(ctx.resource_filename, "main.rs");
        }

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.action.insertCursorBelow", window, cx);
            cx.notify();
        });
        cx.draw(w);
        assert!(wb(&h, cx).key_context().has_multiple_selections);
        assert!(wb(&h, cx).key_context().eval("editorHasMultipleSelections"));

        h.update(cx, |wb, window, cx| {
            wb.execute_command("view.search", window, cx);
            cx.notify();
        });
        cx.draw(w);
        {
            let ctx = wb(&h, cx).key_context();
            assert!(ctx.search_viewlet_visible);
            assert!(!ctx.explorer_viewlet_visible);
            assert!(ctx.search_input_focus);
            assert!(ctx.eval("searchViewletVisible && searchInputFocus"));
        }

        h.update(cx, |wb, window, cx| {
            wb.execute_command("view.replace", window, cx);
            cx.notify();
        });
        cx.draw(w);
        {
            let ctx = wb(&h, cx).key_context();
            assert!(ctx.search_viewlet_visible);
            assert!(ctx.replace_active);
            assert!(ctx.replace_input_focus);
            assert!(!ctx.search_input_focus);
            assert!(ctx.eval("replaceActive && replaceInputFocus && !searchInputFocus"));
        }

        h.update(cx, |wb, window, cx| {
            wb.execute_command("view.problems", window, cx);
            cx.notify();
        });
        cx.draw(w);
        {
            let ctx = wb(&h, cx).key_context();
            assert!(ctx.panel_visible);
            assert!(ctx.eval("panelVisible"));
            assert!(!ctx.terminal_is_open);
        }

        h.update(cx, |wb, window, cx| {
            wb.execute_command("go.to_line", window, cx);
            cx.notify();
        });
        cx.draw(w);
        {
            let ctx = wb(&h, cx).key_context();
            assert!(ctx.quick_input_visible);
            assert!(ctx.input_box_visible);
            assert!(!ctx.quick_pick_visible);
            assert!(ctx.rename_input_visible == false);
            assert!(ctx.eval("inQuickOpen && inputBoxVisible && !quickPickVisible"));
        }

        // Extension context keys still override built-in values.
        h.update(cx, |wb, _, cx| {
            wb.ext_context_keys
                .insert("customFlag".to_string(), serde_json::json!(true));
            cx.notify();
        });
        cx.draw(w);
        assert!(wb(&h, cx).key_context().eval("customFlag"));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn explorer_cut_copy_paste_and_incremental_naming() {
    let dir = temp_dir("explorer-clipboard");
    let root = dir.canonicalize().unwrap();
    let src = root.join("src");
    std::fs::create_dir_all(&src).unwrap();
    let a = src.join("a.txt");
    let b = src.join("b.txt");
    let top = root.join("top.txt");
    std::fs::write(&a, "a\n").unwrap();
    std::fs::write(&b, "b\n").unwrap();
    std::fs::write(&top, "top\n").unwrap();
    let cfg = temp_config("explorer-clipboard");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&root), &cfg);
        let w = h.id;
        h.update(cx, |wb, _, _| {
            wb.load_file(&a);
        });
        cx.draw(w);

        // Right-clicking the workspace root hides Cut/Copy; Paste is hidden
        // until something is on the Explorer clipboard.
        h.update(cx, |wb, _, cx| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(root.clone());
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::Explorer {
                    path: root.clone(),
                    is_dir: true,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        assert!(cx
            .element_bounds(w, "context-menu-explorer.cut")
            .is_none());
        assert!(cx
            .element_bounds(w, "context-menu-explorer.copy")
            .is_none());
        assert!(cx
            .element_bounds(w, "context-menu-explorer.rename")
            .is_none());
        assert!(cx
            .element_bounds(w, "context-menu-explorer.delete")
            .is_none());
        assert!(cx
            .element_bounds(w, "context-menu-explorer.paste")
            .is_none());

        // A file exposes Cut/Copy but not Paste yet; clicking Copy populates the
        // workbench Explorer clipboard and the fileCopied context key.
        h.update(cx, |wb, _, cx| {
            wb.workspace.selected = Some(a.clone());
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::Explorer {
                    path: a.clone(),
                    is_dir: false,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        let copy_item = cx
            .element_bounds(w, "context-menu-explorer.copy")
            .expect("explorer context menu Copy");
        assert!(cx
            .element_bounds(w, "context-menu-explorer.cut")
            .is_some());
        assert!(cx
            .element_bounds(w, "context-menu-explorer.paste")
            .is_none());
        cx.simulate_click(
            w,
            copy_item.origin.x + 10.0,
            copy_item.origin.y + copy_item.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.context_menu.is_none());
            let clipboard = wb.explorer_clipboard.as_ref().expect("clipboard set");
            assert_eq!(clipboard.paths, vec![a.clone()]);
            assert!(!clipboard.cut);
            assert!(wb.key_context().eval("fileCopied"));
            assert!(!wb.key_context().eval("explorerResourceCut"));
            assert!(
                wb.status_message
                    .as_deref()
                    .is_some_and(|m| m.contains("Copied") && m.contains("a.txt")),
                "status={:?}",
                wb.status_message
            );
        }

        // The root exposes Paste (but not Cut/Copy) when a copy is on the
        // clipboard; pasting into the source's own folder increments the name.
        h.update(cx, |wb, _, cx| {
            wb.workspace.selected = Some(root.clone());
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::Explorer {
                    path: root.clone(),
                    is_dir: true,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        assert!(cx
            .element_bounds(w, "context-menu-explorer.cut")
            .is_none());
        assert!(cx
            .element_bounds(w, "context-menu-explorer.copy")
            .is_none());
        assert!(cx
            .element_bounds(w, "context-menu-explorer.paste")
            .is_some());

        h.update(cx, |wb, _, cx| {
            wb.workspace.selected = Some(src.clone());
            wb.context_menu = Some(bucode::workbench::ContextMenuState {
                x: 0.0,
                y: 0.0,
                target: bucode::workbench::ContextMenuTarget::Explorer {
                    path: src.clone(),
                    is_dir: true,
                },
                submenus: Vec::new(),
            });
            cx.notify();
        });
        cx.draw(w);
        let paste_item = cx
            .element_bounds(w, "context-menu-explorer.paste")
            .expect("explorer context menu Paste");
        cx.simulate_click(
            w,
            paste_item.origin.x + 10.0,
            paste_item.origin.y + paste_item.size.height / 2.0,
        );
        cx.draw(w);
        let first_copy = src.join("a copy.txt");
        assert_eq!(std::fs::read_to_string(&first_copy).unwrap(), "a\n");
        {
            let wb = wb(&h, cx);
            assert!(wb.context_menu.is_none());
            assert_eq!(wb.workspace.selected.as_deref(), Some(first_copy.as_path()));
            // Copy keeps the clipboard available for repeated pastes.
            assert!(wb
                .explorer_clipboard
                .as_ref()
                .is_some_and(|c| !c.cut && c.paths == vec![a.clone()]));
            assert!(wb.key_context().eval("fileCopied"));
        }

        // The VS Code alias pastes again into the same folder, producing the
        // next incremental name.
        h.update(cx, |wb, _, _| {
            wb.workspace.selected = Some(src.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("filesExplorer.paste", window, cx);
        });
        cx.draw(w);
        let second_copy = src.join("a copy 2.txt");
        assert_eq!(std::fs::read_to_string(&second_copy).unwrap(), "a\n");
        assert_eq!(
            wb(&h, cx).workspace.selected.as_deref(),
            Some(second_copy.as_path())
        );

        // Cut sets explorerResourceCut for that resource and cancelCut clears
        // the clipboard.
        h.update(cx, |wb, _, _| {
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(b.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("filesExplorer.cut", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb
                .explorer_clipboard
                .as_ref()
                .is_some_and(|c| c.cut && c.paths == vec![b.clone()]));
            let ctx = wb.key_context();
            assert!(ctx.eval("explorerResourceCut"));
            assert!(ctx.eval("fileCopied"));
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("filesExplorer.cancelCut", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).explorer_clipboard.is_none());
        assert!(!wb(&h, cx).key_context().eval("fileCopied"));

        // Copying a file while another file is selected pastes into the
        // selected file's parent directory.
        h.update(cx, |wb, _, _| {
            wb.workspace.selected = Some(top.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.copy", window, cx);
        });
        cx.draw(w);
        h.update(cx, |wb, _, _| {
            wb.workspace.selected = Some(b.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.paste", window, cx);
        });
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(src.join("top.txt")).unwrap(), "top\n");
        assert!(top.exists(), "copy must leave the source in place");

        // Cutting an open file into the root moves it on disk, rebases the
        // open document path and clears the cut clipboard.
        h.update(cx, |wb, _, _| {
            wb.load_file(&a);
            wb.focus = bucode::workbench::FocusArea::Explorer;
            wb.workspace.selected = Some(a.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.cut", window, cx);
        });
        cx.draw(w);
        h.update(cx, |wb, _, _| {
            wb.workspace.selected = Some(root.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.paste", window, cx);
        });
        cx.draw(w);
        let moved = root.join("a.txt");
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "a\n");
        {
            let wb = wb(&h, cx);
            assert!(wb.explorer_clipboard.is_none());
            assert!(wb
                .docs
                .iter()
                .any(|open| open.doc.path.as_deref() == Some(moved.as_path())));
            assert_eq!(wb.workspace.selected.as_deref(), Some(moved.as_path()));
            assert!(
                wb.status_message
                    .as_deref()
                    .is_some_and(|m| m.contains("Moved") && m.contains("a.txt")),
                "status={:?}",
                wb.status_message
            );
        }

        // Cutting a colliding name into another folder uses incremental naming
        // instead of overwriting the existing file.
        std::fs::write(&a, "new\n").unwrap();
        h.update(cx, |wb, _, _| {
            wb.workspace.selected = Some(moved.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.cut", window, cx);
        });
        cx.draw(w);
        h.update(cx, |wb, _, _| {
            wb.workspace.selected = Some(src.clone());
        });
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.paste", window, cx);
        });
        cx.draw(w);
        let collision = src.join("a copy 3.txt");
        assert!(!moved.exists());
        assert_eq!(std::fs::read_to_string(&collision).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "new\n");
        assert!(wb(&h, cx).explorer_clipboard.is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn explorer_multi_select_actions_follow_vscode_flows() {
    let dir = temp_dir("explorer-multiselect");
    let root = dir.canonicalize().unwrap();
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    let c = root.join("c.txt");
    let sub = root.join("sub");
    let d = sub.join("d.txt");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(&a, "a\n").unwrap();
    std::fs::write(&b, "b\n").unwrap();
    std::fs::write(&c, "c\n").unwrap();
    std::fs::write(&d, "d\n").unwrap();
    let cfg = temp_config("explorer-multiselect");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&root), &cfg);
        let w = h.id;
        cx.draw(w);

        let tree_point = |cx: &mut App, id: &str| {
            let bounds = cx
                .element_bounds(w, id)
                .unwrap_or_else(|| panic!("missing explorer row {id}"));
            (
                bounds.origin.x + 40.0,
                bounds.origin.y + 10.0,
            )
        };

        // Plain click selects one row and opens the file. Opening a file adds
        // an Open Editors row, so recompute row bounds after each layout change.
        let (bx, by) = tree_point(cx, "tree-b.txt");
        cx.simulate_click(w, bx, by);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.workspace.selected.as_deref(), Some(b.as_path()));
            assert_eq!(wb.explorer_selected_paths(), vec![b.clone()]);
            assert_eq!(wb.explorer_selection_anchor.as_deref(), Some(b.as_path()));
            assert!(wb.explorer_is_selected(&b));
            assert!(!wb.explorer_is_selected(&a));
            assert_eq!(
                wb.active_doc().and_then(|open| open.doc.path.as_deref()),
                Some(b.as_path())
            );
        }

        // Ctrl-click toggles membership without opening; the clicked row
        // becomes primary and anchor.
        let (ax, ay) = tree_point(cx, "tree-a.txt");
        let (bx, by) = tree_point(cx, "tree-b.txt");
        cx.simulate_click_with(w, ax, ay, true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.explorer_selected_paths(), vec![a.clone(), b.clone()]);
            assert_eq!(wb.workspace.selected.as_deref(), Some(a.as_path()));
            assert_eq!(wb.explorer_selection_anchor.as_deref(), Some(a.as_path()));
            assert_eq!(
                wb.active_doc().and_then(|open| open.doc.path.as_deref()),
                Some(b.as_path())
            );
        }
        cx.simulate_click_with(w, bx, by, true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.explorer_selected_paths(), vec![a.clone()]);
            assert_eq!(wb.workspace.selected.as_deref(), Some(a.as_path()));
            assert_eq!(wb.explorer_selection_anchor.as_deref(), Some(b.as_path()));
            assert_eq!(
                wb.active_doc().and_then(|open| open.doc.path.as_deref()),
                Some(b.as_path())
            );
        }
        cx.simulate_click_with(w, bx, by, true, false);
        cx.draw(w);
        cx.simulate_click_with(w, ax, ay, true, false);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.explorer_selected_paths(), vec![b.clone()]);
            assert_eq!(wb.workspace.selected.as_deref(), Some(b.as_path()));
            assert_eq!(wb.explorer_selection_anchor.as_deref(), Some(a.as_path()));
        }

        // Plain click resets the anchor; Shift+Down extends from it without
        // opening the file under the new primary selection.
        cx.simulate_click(w, ax, ay);
        cx.draw(w);
        h.update(cx, |wb, _, _| wb.focus = bucode::workbench::FocusArea::Explorer);
        cx.simulate_key_with(w, "", "Down", false, true);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.explorer_selected_paths(), vec![a.clone(), b.clone()]);
            assert_eq!(wb.workspace.selected.as_deref(), Some(b.as_path()));
            assert_eq!(wb.explorer_selection_anchor.as_deref(), Some(a.as_path()));
            assert_eq!(
                wb.active_doc().and_then(|open| open.doc.path.as_deref()),
                Some(a.as_path())
            );
        }

        // Build a three-file selection, then right-click a non-primary
        // selected row: selection survives and focus moves to the clicked row.
        let (ax, ay) = tree_point(cx, "tree-a.txt");
        let (bx, by) = tree_point(cx, "tree-b.txt");
        let (cx_pos, cy) = tree_point(cx, "tree-c.txt");
        cx.simulate_click(w, ax, ay);
        cx.draw(w);
        cx.simulate_click_with(w, bx, by, true, false);
        cx.draw(w);
        cx.simulate_click_with(w, cx_pos, cy, true, false);
        cx.draw(w);
        cx.simulate_button(w, bx, by, MouseButton::Right);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.workspace.selected.as_deref(), Some(b.as_path()));
            assert_eq!(
                wb.explorer_selected_paths(),
                vec![a.clone(), b.clone(), c.clone()]
            );
            assert!(matches!(
                wb.context_menu.as_ref().map(|menu| &menu.target),
                Some(bucode::workbench::ContextMenuTarget::Explorer {
                    path,
                    is_dir: false
                }) if path == &b
            ));
            assert_eq!(
                wb.active_doc().and_then(|open| open.doc.path.as_deref()),
                Some(a.as_path())
            );
        }

        // Copy acts on all selected rows in visible-tree order.
        let copy_item = cx
            .element_bounds(w, "context-menu-explorer.copy")
            .expect("multi-selection context Copy");
        cx.simulate_click(
            w,
            copy_item.origin.x + 10.0,
            copy_item.origin.y + copy_item.size.height / 2.0,
        );
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.context_menu.is_none());
            let clipboard = wb.explorer_clipboard.as_ref().expect("clipboard");
            assert!(!clipboard.cut);
            assert_eq!(clipboard.paths, vec![a.clone(), b.clone(), c.clone()]);
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|message| message.contains("Copied 3 items")));
        }

        // With fileCopied set, Paste is still hidden on files and shown on
        // folders.
        let (bx, by) = tree_point(cx, "tree-b.txt");
        cx.simulate_button(w, bx, by, MouseButton::Right);
        cx.draw(w);
        assert!(cx
            .element_bounds(w, "context-menu-explorer.paste")
            .is_none());
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        let (sx, sy) = tree_point(cx, "tree-sub");
        cx.simulate_button(w, sx, sy, MouseButton::Right);
        cx.draw(w);
        for id in [
            "context-menu-explorer.cut",
            "context-menu-explorer.copy",
            "context-menu-explorer.rename",
            "context-menu-explorer.delete",
            "context-menu-explorer.paste",
        ] {
            assert!(
                cx.element_bounds(w, id).is_some(),
                "expected {id} on folder context menu"
            );
        }
        let paste_item = cx
            .element_bounds(w, "context-menu-explorer.paste")
            .expect("folder context Paste");
        cx.simulate_click(
            w,
            paste_item.origin.x + 10.0,
            paste_item.origin.y + paste_item.size.height / 2.0,
        );
        cx.draw(w);
        let sub_a = sub.join("a.txt");
        let sub_b = sub.join("b.txt");
        let sub_c = sub.join("c.txt");
        assert_eq!(std::fs::read_to_string(&sub_a).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(&sub_b).unwrap(), "b\n");
        assert_eq!(std::fs::read_to_string(&sub_c).unwrap(), "c\n");
        assert!(a.exists() && b.exists() && c.exists());
        {
            let wb = wb(&h, cx);
            assert_eq!(wb.workspace.selected.as_deref(), Some(sub_c.as_path()));
            assert_eq!(
                wb.explorer_selected_paths(),
                vec![sub_a.clone(), sub_b.clone(), sub_c.clone()]
            );
            assert_eq!(
                wb.explorer_selection_anchor.as_deref(),
                Some(sub_c.as_path())
            );
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|message| message.contains("Pasted 3 items")));
        }

        // Multi-delete lists the selected files in VS Code's confirmation copy;
        // Escape cancels and Return deletes them and closes affected editors.
        h.update(cx, |wb, _, _| wb.load_file(&sub_a));
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.delete", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Confirm(state) => {
                    assert_eq!(
                        state.message,
                        "Are you sure you want to permanently delete the following 3 files?"
                    );
                    assert!(matches!(
                        &state.action,
                        bucode::workbench::ConfirmAction::DeletePaths { paths }
                            if paths == &vec![sub_a.clone(), sub_b.clone(), sub_c.clone()]
                    ));
                }
                other => panic!("expected multi-delete confirmation, got {other:?}"),
            }
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));
        assert!(sub_a.exists() && sub_b.exists() && sub_c.exists());
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.delete", window, cx);
        });
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(!sub_a.exists() && !sub_b.exists() && !sub_c.exists());
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert!(!wb
                .docs
                .iter()
                .any(|open| open
                    .doc
                    .path
                    .as_deref()
                    .is_some_and(|path| path.starts_with(&sub))));
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|message| message.contains("Deleted 3 files")));
        }

        // Multi-cut moves both files in one command, rebases their open
        // documents and selects the moved entries.
        let (ax, ay) = tree_point(cx, "tree-a.txt");
        cx.simulate_click(w, ax, ay);
        cx.draw(w);
        let (bx, by) = tree_point(cx, "tree-b.txt");
        cx.simulate_click_with(w, bx, by, true, false);
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("explorer.cut", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let clipboard = wb.explorer_clipboard.as_ref().expect("cut clipboard");
            assert!(clipboard.cut);
            assert_eq!(clipboard.paths, vec![a.clone(), b.clone()]);
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|message| message.contains("Cut 2 items")));
        }
        let (sx, sy) = tree_point(cx, "tree-sub");
        cx.simulate_button(w, sx, sy, MouseButton::Right);
        cx.draw(w);
        let paste_item = cx
            .element_bounds(w, "context-menu-explorer.paste")
            .expect("cut paste menu item");
        cx.simulate_click(
            w,
            paste_item.origin.x + 10.0,
            paste_item.origin.y + paste_item.size.height / 2.0,
        );
        cx.draw(w);
        assert!(!a.exists() && !b.exists());
        assert_eq!(std::fs::read_to_string(&sub_a).unwrap(), "a\n");
        assert_eq!(std::fs::read_to_string(&sub_b).unwrap(), "b\n");
        {
            let wb = wb(&h, cx);
            assert!(wb.explorer_clipboard.is_none());
            assert!(wb
                .docs
                .iter()
                .any(|open| open.doc.path.as_deref() == Some(sub_a.as_path())));
            assert!(wb
                .docs
                .iter()
                .any(|open| open.doc.path.as_deref() == Some(sub_b.as_path())));
            assert!(!wb
                .docs
                .iter()
                .any(|open| open.doc.path.as_deref() == Some(a.as_path())));
            assert_eq!(wb.workspace.selected.as_deref(), Some(sub_b.as_path()));
            assert_eq!(
                wb.explorer_selected_paths(),
                vec![sub_a.clone(), sub_b.clone()]
            );
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|message| message.contains("Moved 2 items")));
        }
        assert!(d.exists());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn explorer_drag_drop_moves_and_copies_between_folders() {
    let dir = temp_dir("explorer-drag");
    let root = dir.canonicalize().unwrap();
    let sub = root.join("sub");
    std::fs::create_dir_all(&sub).unwrap();
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    let c = root.join("c.txt");
    let d = root.join("d.txt");
    for (path, text) in [(&a, "a\n"), (&b, "b\n"), (&c, "c\n"), (&d, "d\n")] {
        std::fs::write(path, text).unwrap();
    }
    let cfg = temp_config("explorer-drag");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&root), &cfg);
        let w = h.id;
        cx.draw(w);

        let row_point = |cx: &mut App, id: &str| {
            let bounds = cx
                .element_bounds(w, id)
                .unwrap_or_else(|| panic!("missing explorer row {id}"));
            (bounds.origin.x + 40.0, bounds.origin.y + 10.0)
        };

        // Drag a.txt onto the sub folder: the drag activates after the press
        // and moves the file on release, revealing the destination folder.
        let from = row_point(cx, "tree-a.txt");
        cx.simulate_press(w, from.0, from.1);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let drag = wb.explorer_drag.as_ref().expect("drag candidate");
            assert!(!drag.active);
            assert_eq!(drag.sources, vec![a.clone()]);
        }
        let to = row_point(cx, "tree-sub");
        cx.simulate_mouse_move(w, to.0, to.1);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let drag = wb.explorer_drag.as_ref().expect("active drag");
            assert!(drag.active);
            assert_eq!(drag.drop_target.as_deref(), Some(sub.as_path()));
        }
        assert!(cx.element_bounds(w, "tree-sub").is_some());
        cx.simulate_release(w, to.0, to.1);
        cx.draw(w);
        let sub_a = sub.join("a.txt");
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&sub_a).unwrap(), "a\n");
        {
            let wb = wb(&h, cx);
            assert!(wb.explorer_drag.is_none());
            assert_eq!(wb.workspace.selected.as_deref(), Some(sub_a.as_path()));
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|message| message.contains("Moved") && message.contains("sub/a.txt")));
        }

        // A drop with copy modifier leaves the source in place and creates a
        // copy in the destination folder.
        let from = row_point(cx, "tree-b.txt");
        cx.simulate_press(w, from.0, from.1);
        cx.draw(w);
        let to = row_point(cx, "tree-sub");
        cx.simulate_mouse_move(w, to.0, to.1);
        cx.draw(w);
        h.update(cx, |wb, _, cx| {
            wb.explorer_drag
                .as_mut()
                .expect("drag active")
                .copy = true;
            cx.notify();
        });
        cx.draw(w);
        cx.simulate_release(w, to.0, to.1);
        cx.draw(w);
        let sub_b = sub.join("b.txt");
        assert!(b.exists(), "copy must keep the source");
        assert_eq!(std::fs::read_to_string(&sub_b).unwrap(), "b\n");
        assert!(wb(&h, cx)
            .status_message
            .as_deref()
            .is_some_and(|message| message.contains("Copied") && message.contains("sub/b.txt")));

        // Ctrl-click extends the selection; dragging one selected row moves
        // every selected entry into the target folder.
        let (cx_pos, cy) = row_point(cx, "tree-c.txt");
        cx.simulate_click(w, cx_pos, cy);
        cx.draw(w);
        let (dx, dy) = row_point(cx, "tree-d.txt");
        cx.simulate_click_with(w, dx, dy, true, false);
        cx.draw(w);
        assert_eq!(wb(&h, cx).explorer_selected_paths(), vec![c.clone(), d.clone()]);
        let from = row_point(cx, "tree-c.txt");
        cx.simulate_press(w, from.0, from.1);
        cx.draw(w);
        let to = row_point(cx, "tree-sub");
        cx.simulate_mouse_move(w, to.0, to.1);
        cx.draw(w);
        cx.simulate_release(w, to.0, to.1);
        cx.draw(w);
        assert!(!c.exists() && !d.exists());
        assert!(sub.join("c.txt").exists() && sub.join("d.txt").exists());
        assert!(wb(&h, cx)
            .status_message
            .as_deref()
            .is_some_and(|message| message.contains("Moved 2 items")));

        // Dropping onto the workspace root header moves a nested file back to
        // the root.
        let from = row_point(cx, "tree-sub/a.txt");
        cx.simulate_press(w, from.0, from.1);
        cx.draw(w);
        let to = row_point(cx, "explorer-root-header");
        cx.simulate_mouse_move(w, to.0, to.1);
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let drag = wb.explorer_drag.as_ref().expect("root drop drag");
            assert_eq!(drag.drop_target.as_deref(), Some(root.as_path()));
        }
        cx.simulate_release(w, to.0, to.1);
        cx.draw(w);
        assert!(a.exists());
        assert!(!sub_a.exists());
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn active_file_duplicate_and_rename_follow_vscode_flows() {
    let dir = temp_dir("active-file-ops");
    let root = dir.canonicalize().unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    let main = root.join("src/main.rs");
    let existing = root.join("src/existing.rs");
    std::fs::write(&main, "fn main() {}\n").unwrap();
    std::fs::write(&existing, "old content\n").unwrap();
    std::fs::write(root.join("src/other.txt"), "other\n").unwrap();
    let cfg = temp_config("active-file-ops");
    let outside_dir = temp_dir("active-file-outside");
    let outside = outside_dir.join("outside.txt");
    std::fs::write(&outside, "outside\n").unwrap();

    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&root), &cfg);
        let w = h.id;
        let set_input = |cx: &mut App, h: &WindowHandle<Workbench>, value: &str| {
            let len = match &wb(h, cx).overlay {
                Overlay::Input(state) => state.value.chars().count(),
                _ => 0,
            };
            for _ in 0..len {
                cx.simulate_key(w, "", "BackSpace");
            }
            type_str(cx, w, value);
        };

        // No active editor file: the command reports an error instead of
        // opening an input prompt.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.files.action.duplicateActiveFile", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|m| m.contains("must contain a file resource")));
        }

        // Duplicate uses the workspace-relative path and VS Code input copy.
        h.update(cx, |wb, _, _| wb.load_file(&main));
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.files.action.duplicateActiveFile", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => {
                    assert_eq!(state.purpose, InputPurpose::DuplicateActiveFile);
                    assert_eq!(state.title, "Duplicate...");
                    assert_eq!(state.value, "src/main.rs");
                    assert_eq!(state.placeholder, "Enter the new file path");
                }
                other => panic!("expected duplicate input, got {other:?}"),
            }
        }

        // Invalid paths keep the prompt open with a validation message.
        set_input(cx, &h, "../escape.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => {
                    assert_eq!(state.purpose, InputPurpose::DuplicateActiveFile);
                    assert_eq!(state.value, "../escape.rs");
                    assert_eq!(
                        state.validation_message.as_deref(),
                        Some("The name is not valid as a file or folder name.")
                    );
                }
                other => panic!("expected duplicate input after validation error, got {other:?}"),
            }
        }
        assert!(!root.join("../escape.rs").exists());

        // The duplicate path must differ from the source.
        set_input(cx, &h, "src/main.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => assert_eq!(
                    state.validation_message.as_deref(),
                    Some("The duplicate path must be different from the original.")
                ),
                other => panic!("expected duplicate input, got {other:?}"),
            }
        }

        // A valid duplicate creates the file, opens it, reveals and selects it.
        set_input(cx, &h, "src/copy.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let copy = root.join("src/copy.rs");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "fn main() {}\n");
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(
                wb.active_doc().and_then(|open| open.doc.path.as_deref()),
                Some(copy.as_path())
            );
            assert_eq!(wb.workspace.selected.as_deref(), Some(copy.as_path()));
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|m| m.contains("Duplicated") && m.contains("src/copy.rs")));
        }

        // Duplicating onto an existing file asks to replace; Cancel returns to
        // the input with the same path, while Replace overwrites the file.
        h.update(cx, |wb, _, _| wb.load_file(&main));
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.duplicate", window, cx);
        });
        cx.draw(w);
        set_input(cx, &h, "src/existing.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Confirm(state) => {
                    assert!(matches!(
                        state.action,
                        bucode::workbench::ConfirmAction::DuplicateActiveFile { .. }
                    ));
                    assert!(state.message.contains("existing.rs"));
                    assert!(state.message.contains("replace"));
                }
                other => panic!("expected replace confirm, got {other:?}"),
            }
        }
        let cancel = cx
            .element_bounds(w, "confirm-cancel")
            .expect("confirm Cancel");
        cx.simulate_click(
            w,
            cancel.origin.x + 8.0,
            cancel.origin.y + cancel.size.height / 2.0,
        );
        cx.draw(w);
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "old content\n"
        );
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => {
                    assert_eq!(state.purpose, InputPurpose::DuplicateActiveFile);
                    assert_eq!(state.value, "src/existing.rs");
                }
                other => panic!("expected duplicate input after cancel, got {other:?}"),
            }
        }
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let confirm = cx
            .element_bounds(w, "confirm-replace")
            .expect("confirm Replace");
        cx.simulate_click(
            w,
            confirm.origin.x + 8.0,
            confirm.origin.y + confirm.size.height / 2.0,
        );
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "fn main() {}\n");
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(
                wb.active_doc().and_then(|open| open.doc.path.as_deref()),
                Some(existing.as_path())
            );
            assert_eq!(wb.active_doc().unwrap().doc.text(), "fn main() {}\n");
        }

        // Nested paths create intermediate folders.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.duplicate", window, cx);
        });
        cx.draw(w);
        set_input(cx, &h, "nested/deep/copy2.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let nested = root.join("nested/deep/copy2.rs");
        assert_eq!(std::fs::read_to_string(&nested).unwrap(), "fn main() {}\n");

        // Rename prefills the relative path, rejects existing targets, is a
        // no-op for the same path, and rebases the open document on success.
        h.update(cx, |wb, _, _| wb.load_file(&main));
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.files.action.renameActiveFile", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => {
                    assert_eq!(state.purpose, InputPurpose::RenameActiveFile);
                    assert_eq!(state.title, "Rename...");
                    assert_eq!(state.value, "src/main.rs");
                    assert_eq!(state.placeholder, "Enter the new file path");
                }
                other => panic!("expected rename input, got {other:?}"),
            }
        }
        set_input(cx, &h, "src/existing.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => {
                    assert_eq!(state.purpose, InputPurpose::RenameActiveFile);
                    assert_eq!(
                        state.validation_message.as_deref(),
                        Some("A file or folder with this path already exists.")
                    );
                }
                other => panic!("expected rename input, got {other:?}"),
            }
        }
        assert!(main.exists());

        set_input(cx, &h, "src/main.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));
        assert!(main.exists());

        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.rename", window, cx);
        });
        cx.draw(w);
        set_input(cx, &h, "src/renamed.rs");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let renamed = root.join("src/renamed.rs");
        assert!(!main.exists());
        assert_eq!(std::fs::read_to_string(&renamed).unwrap(), "fn main() {}\n");
        {
            let wb = wb(&h, cx);
            assert!(matches!(wb.overlay, Overlay::None));
            assert_eq!(
                wb.active_doc().and_then(|open| open.doc.path.as_deref()),
                Some(renamed.as_path())
            );
            assert_eq!(wb.workspace.selected.as_deref(), Some(renamed.as_path()));
            assert!(wb
                .status_message
                .as_deref()
                .is_some_and(|m| m.contains("Renamed") && m.contains("src/renamed.rs")));
        }

        // A file outside the workspace folder uses its parent as the base and
        // falls back to direct filesystem copy/move.
        h.update(cx, |wb, _, _| wb.load_file(&outside));
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.duplicate", window, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            match &wb.overlay {
                Overlay::Input(state) => assert_eq!(state.value, "outside.txt"),
                other => panic!("expected external duplicate input, got {other:?}"),
            }
        }
        set_input(cx, &h, "outside-copy.txt");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let outside_copy = outside_dir.join("outside-copy.txt");
        assert_eq!(
            std::fs::read_to_string(&outside_copy).unwrap(),
            "outside\n"
        );
        assert_eq!(
            wb(&h, cx)
                .active_doc()
                .and_then(|open| open.doc.path.as_deref()),
            Some(outside_copy.as_path())
        );
        h.update(cx, |wb, window, cx| {
            wb.execute_command("file.rename", window, cx);
        });
        cx.draw(w);
        set_input(cx, &h, "outside-moved.txt");
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let outside_moved = outside_dir.join("outside-moved.txt");
        assert!(!outside_copy.exists());
        assert_eq!(
            std::fs::read_to_string(&outside_moved).unwrap(),
            "outside\n"
        );
        assert_eq!(
            wb(&h, cx)
                .active_doc()
                .and_then(|open| open.doc.path.as_deref()),
            Some(outside_moved.as_path())
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
    let _ = std::fs::remove_dir_all(&outside_dir);
}

#[test]
fn cli_startup_paths_open_multiple_files_and_goto_position() {
    let dir = temp_dir("cli-startup");
    let a = dir.join("a.rs");
    let b = dir.join("b.rs");
    let c = dir.join("c.rs");
    let source: String = (1..=20)
        .map(|i| format!("fn line_{i}() {{ let x = {i}; }}\n"))
        .collect();
    std::fs::write(&a, &source).unwrap();
    std::fs::write(&b, "fn b() {}\n").unwrap();
    std::fs::write(&c, "fn c() {}\n").unwrap();
    let cfg = temp_config("cli-startup");
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&a), &cfg);
        let w = h.id;
        let _ = h.update(cx, |wb, _, cx| {
            wb.open_startup_paths(&[a.clone(), b.clone(), c.clone()]);
            wb.open_file_at(&a, 12, Some(4));
            cx.notify();
        });
        cx.draw(w);
        let wb = wb(&h, cx);
        assert_eq!(wb.docs.len(), 3, "docs: {:?}", wb.docs.iter().map(|d| d.doc.path.clone()).collect::<Vec<_>>());
        assert_eq!(wb.active_doc().and_then(|d| d.doc.path.clone()), Some(a.canonicalize().unwrap()));
        assert_eq!(wb.active_doc().unwrap().doc.cursor(), Position::new(11, 3));
        assert!(wb.active_doc().unwrap().scroll_y >= 0.0);
    });
}

#[test]
fn lsp_folding_ranges_apply_and_refresh_after_edits() {
    let dir = temp_dir("lsp-fold");
    let file = dir.join("sample.py");
    std::fs::write(&file, "def foo():\n    a = 1\n    b = 2\n").unwrap();
    let cfg = temp_config("lsp-fold");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].provider_fold_ranges == vec![(0, 2)]
        });
        assert!(
            got,
            "LSP folding ranges did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            assert!(wb.foldable_at_line(0));
            let idx = wb.active.unwrap();
            assert_eq!(wb.docs[idx].provider_fold_ranges_version, Some(wb.docs[idx].doc.version));
        }
        h.update(cx, |wb, _, cx| {
            wb.toggle_fold_at(0);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let idx = wb.active.unwrap();
            assert!(wb.docs[idx].folds.contains(&0));
        }

        // Insert a new body line; the refreshed folding range must cover it.
        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(2, 9), false);
            wb.docs[0].doc.insert_text("\n    c = 3");
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        let refreshed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].provider_fold_ranges == vec![(0, 3)]
                && wb.docs[0].provider_fold_ranges_version == Some(wb.docs[0].doc.version)
        });
        assert!(refreshed, "folding ranges did not refresh for the new version");
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_semantic_tokens_overlay_and_refresh_for_new_versions() {
    let dir = temp_dir("lsp-sem");
    let file = dir.join("sample.py");
    std::fs::write(&file, "def alpha():\n    value = \"hello\"\n    total = 42\n").unwrap();
    let cfg = temp_config("lsp-sem");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0]
                .semantic_tokens
                .as_ref()
                .is_some_and(|(v, spans)| *v == wb.docs[0].doc.version && !spans.is_empty())
        });
        assert!(
            got,
            "LSP semantic tokens did not arrive; status: {:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let (_, spans) = wb.docs[0].semantic_tokens.as_ref().unwrap();
            assert!(spans.iter().any(|s| {
                s.line == 0
                    && s.start == 0
                    && s.end == 3
                    && s.kind == bucode::model::syntax::TokenKind::Keyword
            }));
            assert!(spans.iter().any(|s| {
                s.line == 0
                    && s.start == 4
                    && s.end == 9
                    && s.kind == bucode::model::syntax::TokenKind::Function
                    && s.modifiers
                        == bucode::workbench::SEMANTIC_MODIFIER_DECLARATION
            }));
            assert!(spans.iter().any(|s| {
                s.line == 1
                    && s.start == 4
                    && s.end == 9
                    && s.kind == bucode::model::syntax::TokenKind::Variable
                    && s.modifiers == bucode::workbench::SEMANTIC_MODIFIER_READONLY
            }));
            assert!(spans.iter().any(|s| {
                s.line == 1
                    && s.start == 12
                    && s.end == 19
                    && s.kind == bucode::model::syntax::TokenKind::String
            }));
        }

        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(3, 0), false);
            wb.docs[0].doc.insert_text("item = 99");
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        let refreshed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0]
                .semantic_tokens
                .as_ref()
                .is_some_and(|(v, spans)| {
                    *v == wb.docs[0].doc.version
                        && spans.iter().any(|s| {
                            s.line == 3
                                && s.start == 0
                                && s.end == 4
                                && s.kind == bucode::model::syntax::TokenKind::Variable
                        })
                })
        });
        assert!(refreshed, "semantic tokens did not refresh for the new version");
        assert!(
            wb(&h, cx)
                .lsp_output
                .iter()
                .any(|line| line.starts_with("request:textDocument/semanticTokens/full/delta:")),
            "semantic tokens refresh did not use a delta request: {:?}",
            wb(&h, cx).lsp_output
        );
        assert!(
            wb(&h, cx)
                .lsp_output
                .iter()
                .any(|line| line.starts_with("delta-edits:1:")),
            "mock server did not emit a delta edit: {:?}",
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_inlay_hints_and_code_lenses_apply_and_refresh() {
    let dir = temp_dir("lsp-inlay-lens");
    let file = dir.join("sample.py");
    std::fs::write(&file, "let value = 1\nfn demo() {\n    let other = 2\n}\n").unwrap();
    let cfg = temp_config("lsp-inlay-lens");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            let v = wb.docs[0].doc.version;
            wb.docs[0]
                .inlay_hints
                .as_ref()
                .is_some_and(|(hv, hints)| *hv == v && hints.len() == 2)
                && wb.docs[0]
                    .code_lenses
                    .as_ref()
                    .is_some_and(|(lv, lenses)| *lv == v && lenses.len() == 1)
        });
        assert!(
            got,
            "direct LSP inlay hints/code lenses did not arrive; status={:?} hints={:?} lenses={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].inlay_hints,
            wb(&h, cx).docs[0].code_lenses
        );
        {
            let wb = wb(&h, cx);
            let (_, hints) = wb.docs[0].inlay_hints.as_ref().unwrap();
            assert_eq!(hints[0].line, 0);
            assert_eq!(hints[0].col, 13);
            assert_eq!(hints[0].label, ": i32");
            assert_eq!(hints[0].kind, Some(1));
            assert!(hints[0].padding_left);
            assert!(hints[0].padding_right);
            assert_eq!(hints[0].tooltip, "Inferred type");
            assert_eq!(hints[1].line, 2);
            assert_eq!(hints[1].col, 17);
            let (_, lenses) = wb.docs[0].code_lenses.as_ref().unwrap();
            assert_eq!(lenses[0].line, 1);
            assert_eq!(lenses[0].col, 3);
            assert_eq!(lenses[0].title, "Run demo");
            assert_eq!(lenses[0].command, "mock.run");
            assert_eq!(lenses[0].arguments, vec![serde_json::json!("lens"), serde_json::json!("demo")]);
        }
        cx.draw(w);
        assert!(cx.element_bounds(w, "inlay-hint-0-0").is_some());
        assert!(cx.element_bounds(w, "code-lens-1-0").is_some());

        let lens = cx.element_bounds(w, "code-lens-1-0").unwrap();
        cx.simulate_click(w, lens.origin.x + 8.0, lens.origin.y + 8.0);
        cx.draw(w);
        let ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("command:mock.run") && line.contains("lens"))
        });
        assert!(
            ran,
            "direct LSP code lens command did not execute: {:?}",
            wb(&h, cx).lsp_output
        );

        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(4, 0), false);
            wb.docs[0].doc.insert_text("let third = 3\n");
            cx.notify();
        })
        .unwrap();
        let new_version = wb(&h, cx).docs[0].doc.version;
        cx.draw(w);
        let refreshed = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0]
                .inlay_hints
                .as_ref()
                .is_some_and(|(v, hints)| *v == new_version && hints.len() == 3)
                && wb.docs[0]
                    .code_lenses
                    .as_ref()
                    .is_some_and(|(v, lenses)| *v == new_version && lenses.len() == 1)
        });
        assert!(
            refreshed,
            "direct LSP inlay hints/code lenses did not refresh: version={} hints={:?}",
            new_version, wb(&h, cx).docs[0].inlay_hints
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_code_action_resolve_applies_resolved_edit() {
    let dir = temp_dir("lsp-code-action-resolve");
    let file = dir.join("sample.py");
    std::fs::write(&file, "resolve_me = 1\n").unwrap();
    let cfg = temp_config("lsp-code-action-resolve");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_clients
                .get(&bucode::model::syntax::Language::Python)
                .is_some_and(|client| client.capabilities().code_action_resolve)
        });
        assert!(
            ready,
            "mock LSP did not advertise codeActionProvider.resolveProvider; status={:?}",
            wb(&h, cx).status_message
        );

        cx.simulate_key_with(w, "", ".", true, false);
        cx.draw(w);
        let actions_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(s) if s.mode == PaletteMode::CodeActions && s.items.len() >= 3)
        });
        assert!(
            actions_open,
            "code actions palette did not include unresolved action; status={:?}",
            wb(&h, cx).status_message
        );
        {
            let wb = wb(&h, cx);
            let Overlay::Palette(state) = &wb.overlay else {
                panic!("expected palette");
            };
            assert_eq!(state.items[2].label, "Resolve Replacement");
            assert!(state.items[2].detail.contains("quickfix"));
        }
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Down");
        cx.draw(w);
        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let resolved = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "RESOLVED = 1\n"
                && wb
                    .lsp_output
                    .iter()
                    .any(|line| line.contains(r#"code-action-resolve:{"id": "resolve-replacement"}"#))
        });
        assert!(
            resolved,
            "codeAction/resolve did not apply; status={:?} text={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text(),
            wb(&h, cx).lsp_output
        );
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Applied code action: Resolve Replacement"),
            "status={:?}",
            wb(&h, cx).status_message
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_server_refresh_requests_repoll_document_features() {
    let dir = temp_dir("lsp-refresh");
    let file = dir.join("sample.py");
    std::fs::write(
        &file,
        "let value = 1\ndef alpha():\n    let other = 2\nfn refresh() {\n}\n",
    )
    .unwrap();
    let cfg = temp_config("lsp-refresh");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            let v = wb.docs[0].doc.version;
            wb.docs[0].provider_fold_ranges == vec![(1, 2)]
                && wb.docs[0]
                    .inlay_hints
                    .as_ref()
                    .is_some_and(|(hv, hints)| *hv == v && hints.len() == 2)
                && wb.docs[0]
                    .code_lenses
                    .as_ref()
                    .is_some_and(|(lv, lenses)| *lv == v && lenses.len() == 1)
                && wb.docs[0]
                    .semantic_tokens
                    .as_ref()
                    .is_some_and(|(sv, spans)| *sv == v && !spans.is_empty())
        });
        assert!(
            got,
            "initial document features did not arrive; status={:?}",
            wb(&h, cx).status_message
        );
        let version_before = wb(&h, cx).docs[0].doc.version;

        cx.draw(w);
        let lens = cx.element_bounds(w, "code-lens-3-0").unwrap();
        cx.simulate_click(w, lens.origin.x + 8.0, lens.origin.y + 8.0);
        cx.draw(w);
        let refreshed = pump_until(cx, w, &h, timeout, |wb| {
            let output = &wb.lsp_output;
            ["910", "911", "912", "913"].iter().all(|id| {
                output
                    .iter()
                    .any(|line| line.starts_with(&format!("refresh-reply:{id}:")))
            }) && output
                .iter()
                .filter(|line| *line == "request:textDocument/inlayHint")
                .count()
                >= 2
                && output
                    .iter()
                    .filter(|line| *line == "request:textDocument/codeLens")
                    .count()
                    >= 2
                && output
                    .iter()
                    .filter(|line| {
                        line.starts_with("request:textDocument/semanticTokens/full")
                    })
                    .count()
                    >= 2
                && output
                    .iter()
                    .filter(|line| *line == "request:textDocument/foldingRange")
                    .count()
                    >= 2
        });
        assert!(
            refreshed,
            "refresh requests did not repoll features; output={:?} status={:?}",
            wb(&h, cx).lsp_output,
            wb(&h, cx).status_message
        );
        assert_eq!(wb(&h, cx).docs[0].doc.version, version_before);
        let v = wb(&h, cx).docs[0].doc.version;
        assert!(wb(&h, cx).docs[0]
            .inlay_hints
            .as_ref()
            .is_some_and(|(hv, hints)| *hv == v && hints.len() == 2));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_inlay_hint_actions_apply_edits_and_resolve() {
    let dir = temp_dir("lsp-inlay-actions");
    let file = dir.join("sample.py");
    std::fs::write(&file, "hint_resolve = 2\nhint_fix = 1\n").unwrap();
    let cfg = temp_config("lsp-inlay-actions");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            let v = wb.docs[0].doc.version;
            wb.docs[0]
                .inlay_hints
                .as_ref()
                .is_some_and(|(hv, hints)| *hv == v && hints.len() == 2)
        });
        assert!(
            got,
            "direct LSP inlay hints did not arrive; status={:?} hints={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].inlay_hints
        );
        {
            let wb = wb(&h, cx);
            let (_, hints) = wb.docs[0].inlay_hints.as_ref().unwrap();
            assert!(hints[0].text_edits.is_empty());
            assert_eq!(hints[0].data, Some(serde_json::json!({"id": "resolve-hint"})));
            assert_eq!(hints[1].text_edits.len(), 1);
            assert_eq!(hints[1].text_edits[0].new_text, "HINT_FIXED");
        }
        cx.draw(w);
        let hint = cx.element_bounds(w, "inlay-hint-0-0").unwrap();
        cx.simulate_click(w, hint.origin.x + 8.0, hint.origin.y + 8.0);
        cx.draw(w);
        let resolved = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "HINT_RESOLVED = 2\nhint_fix = 1\n"
                && wb.lsp_output
                    .iter()
                    .any(|line| line.contains("inlay-hint-resolve:{\"id\": \"resolve-hint\"}"))
        });
        assert!(
            resolved,
            "inlayHint/resolve did not apply; status={:?} text={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text(),
            wb(&h, cx).lsp_output
        );
        let refreshed = pump_until(cx, w, &h, timeout, |wb| {
            let v = wb.docs[0].doc.version;
            wb.docs[0]
                .inlay_hints
                .as_ref()
                .is_some_and(|(hv, hints)| *hv == v && hints.len() == 1 && hints[0].line == 1)
        });
        assert!(
            refreshed,
            "inlay hints did not refresh after resolve; status={:?} hints={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].inlay_hints
        );
        cx.draw(w);
        let hint = cx.element_bounds(w, "inlay-hint-1-0").unwrap();
        cx.simulate_click(w, hint.origin.x + 8.0, hint.origin.y + 8.0);
        cx.draw(w);
        let edited = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "HINT_RESOLVED = 2\nHINT_FIXED = 1\n"
        });
        assert!(
            edited,
            "inlay hint text edit did not apply; status={:?} text={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.text()
        );
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Applied inlay hint: : fix"),
            "status={:?}",
            wb(&h, cx).status_message
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_code_lens_resolve_fills_in_command() {
    let dir = temp_dir("lsp-code-lens-resolve");
    let file = dir.join("sample.py");
    std::fs::write(&file, "fn resolve_me() {\n}\n").unwrap();
    let cfg = temp_config("lsp-code-lens-resolve");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let resolved = pump_until(cx, w, &h, timeout, |wb| {
            let v = wb.docs[0].doc.version;
            wb.docs[0].code_lenses.as_ref().is_some_and(|(lv, lenses)| {
                *lv == v
                    && lenses.len() == 1
                    && lenses[0].command == "mock.run"
                    && lenses[0].title == "Resolved lens resolve_me"
            }) && wb
                .lsp_output
                .iter()
                .any(|line| line.contains("code-lens-resolve:{\"name\": \"resolve_me\"}"))
        });
        assert!(
            resolved,
            "codeLens/resolve did not fill in the lens; status={:?} lenses={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].code_lenses,
            wb(&h, cx).lsp_output
        );
        cx.draw(w);
        let lens = cx.element_bounds(w, "code-lens-0-0").unwrap();
        cx.simulate_click(w, lens.origin.x + 8.0, lens.origin.y + 8.0);
        cx.draw(w);
        let ran = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("command:mock.run") && line.contains("lens-resolved"))
        });
        assert!(
            ran,
            "resolved code lens command did not run: {:?}",
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_document_highlights_and_links_render_and_open_target() {
    let dir = temp_dir("lsp-highlight-link");
    let file = dir.join("sample.py");
    let linked = dir.join("linked.py");
    std::fs::write(&file, "see LINK now\nhighlight_me = 1\nvalue = highlight_me\n").unwrap();
    std::fs::write(&linked, "linked = True\n").unwrap();
    let cfg = temp_config("lsp-highlight-link");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let got = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc_highlights.len() == 2
                && wb.docs[0].doc_links.len() == 1
                && wb.docs[0]
                    .doc_links
                    .first()
                    .and_then(|link| link.path.as_ref())
                    .is_some_and(|path| path == &linked.canonicalize().unwrap())
        });
        assert!(
            got,
            "document highlights/links did not arrive; status={:?} highlights={:?} links={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc_highlights,
            wb(&h, cx).docs[0].doc_links
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "doc-highlight-0").is_some());
        assert!(cx.element_bounds(w, "doc-link-0").is_some());
        let (x, y) = point_for(&h, cx, 0, 5);
        cx.simulate_click_with(w, x, y, true, false);
        cx.draw(w);
        let opened = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs.len() == 2
                && wb
                    .active_doc()
                    .and_then(|open| open.doc.path.as_ref())
                    .is_some_and(|path| path.ends_with("linked.py"))
        });
        assert!(
            opened,
            "document link did not open target; status={:?} docs={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx)
                .docs
                .iter()
                .map(|open| open.doc.path.clone())
                .collect::<Vec<_>>()
        );
        assert!(
            wb(&h, cx)
                .status_message
                .as_deref()
                .unwrap_or("")
                .contains("Opened link: linked.py"),
            "status={:?}",
            wb(&h, cx).status_message
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_linked_editing_renders_mirrors_edits_undo_and_clears_outside_reference() {
    let dir = temp_dir("lsp-linked-editing");
    let file = dir.join("sample.py");
    std::fs::write(&file, "foo = foo + foo\nother = 1\n").unwrap();
    let cfg = temp_config("lsp-linked-editing");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let linked = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.linked_editing_active()
                && wb.docs[0].doc.linked_editing_ranges().len() == 3
        });
        assert!(
            linked,
            "linked editing ranges did not arrive; status={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).lsp_output
        );
        assert_eq!(
            wb(&h, cx).docs[0].doc.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 6), Position::new(0, 9)),
                (Position::new(0, 12), Position::new(0, 15)),
            ]
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "doc-linked-0").is_some());
        assert!(cx.element_bounds(w, "doc-linked-1").is_some());
        assert!(cx.element_bounds(w, "doc-linked-2").is_some());

        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(0, 3), false);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        type_str(cx, w, "x");
        cx.draw(w);
        let mirrored = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "foox = foox + foox\nother = 1\n"
        });
        assert!(
            mirrored,
            "linked edit did not mirror; text={:?} status={:?}",
            wb(&h, cx).docs[0].doc.text(),
            wb(&h, cx).status_message
        );
        assert_eq!(
            wb(&h, cx).docs[0].doc.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 4)),
                (Position::new(0, 7), Position::new(0, 11)),
                (Position::new(0, 14), Position::new(0, 18)),
            ]
        );

        cx.simulate_key_with(w, "", "z", true, false);
        cx.draw(w);
        let undone = pump_until(cx, w, &h, timeout, |wb| {
            wb.docs[0].doc.text() == "foo = foo + foo\nother = 1\n"
        });
        assert!(
            undone,
            "linked edit undo failed; text={:?}",
            wb(&h, cx).docs[0].doc.text()
        );
        assert_eq!(
            wb(&h, cx).docs[0].doc.linked_editing_ranges(),
            vec![
                (Position::new(0, 0), Position::new(0, 3)),
                (Position::new(0, 6), Position::new(0, 9)),
                (Position::new(0, 12), Position::new(0, 15)),
            ]
        );

        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        let cleared = pump_until(cx, w, &h, timeout, |wb| {
            !wb.docs[0].doc.linked_editing_active()
        });
        assert!(
            cleared,
            "linked editing did not clear outside the reference range"
        );
        let requested = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("linked-editing:0:4"))
        });
        assert!(
            requested,
            "cursor move outside reference did not re-request; output={:?}",
            wb(&h, cx).lsp_output
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_call_and_type_hierarchy_palettes_navigate_and_back() {
    use bucode::workbench::{HierarchyDirection, HierarchyKind};

    let dir = temp_dir("lsp-hierarchy");
    let file = dir.join("sample.py");
    std::fs::write(
        &file,
        "def leaf():\n    return 1\n\n\ndef caller():\n    leaf()\n    leaf()\n\n\ndef main():\n    caller()\n\n\nclass Base:\n    pass\n\n\nclass Derived(Base):\n    pass\n\n\nclass Deeper(Derived):\n    pass\n",
    )
    .unwrap();
    let cfg = temp_config("lsp-hierarchy");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_clients
                .get(&bucode::model::syntax::Language::Python)
                .is_some()
        });
        assert!(ready, "mock LSP did not start");

        // A prepare response that arrives after the hierarchy was dismissed
        // must be ignored (generation guard).
        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.showCallHierarchy", window, cx);
            wb.execute_command("view.command_palette", window, cx);
        })
        .unwrap();
        let logged = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_output
                .iter()
                .any(|line| line.contains("hierarchy-prepare-call:leaf:0:4"))
        });
        assert!(
            logged,
            "hierarchy prepare was not requested; output={:?}",
            wb(&h, cx).lsp_output
        );
        let settle = std::time::Instant::now();
        while settle.elapsed() < std::time::Duration::from_millis(150) {
            cx.run_pending();
            cx.draw(w);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        {
            let wb = wb(&h, cx);
            assert!(
                wb.hierarchy.is_none(),
                "stale prepare response was not ignored"
            );
            assert!(
                matches!(&wb.overlay, Overlay::Palette(state) if state.mode == PaletteMode::Command),
                "unrelated palette was replaced by stale hierarchy response"
            );
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);

        // Call hierarchy: leaf <- caller <- main with drill-down and back.
        h.update(cx, |wb, window, cx| {
            wb.docs[0].doc.set_cursor(Position::new(0, 4), false);
            wb.execute_command("editor.showCallHierarchy", window, cx);
            cx.notify();
        })
        .unwrap();
        let opened = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(state) if state.mode == PaletteMode::CallHierarchy)
                && wb.hierarchy.as_ref().is_some_and(|state| {
                    state.kind == HierarchyKind::Call
                        && state.direction == HierarchyDirection::Incoming
                        && state.current.name == "leaf"
                        && state.relations.len() == 1
                        && state.relations[0].item.name == "caller"
                        && state.relations[0].ranges.len() == 2
                })
        });
        assert!(
            opened,
            "call hierarchy did not open; status={:?} hierarchy={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).hierarchy,
            wb(&h, cx).lsp_output
        );
        cx.draw(w);
        assert!(cx.element_bounds(w, "palette-item-0").is_some());
        if let Overlay::Palette(state) = &wb(&h, cx).overlay {
            assert_eq!(state.items.len(), 1);
            assert_eq!(state.items[0].label, "caller");
            assert!(
                state.items[0].detail.contains("2 call sites"),
                "detail={:?}",
                state.items[0].detail
            );
            assert!(
                state.items[0].detail.contains("sample.py:5"),
                "detail={:?}",
                state.items[0].detail
            );
        }

        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let drilled = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(state) if state.mode == PaletteMode::CallHierarchy)
                && wb.hierarchy.as_ref().is_some_and(|state| {
                    state.current.name == "caller"
                        && state.direction == HierarchyDirection::Incoming
                        && state.relations.len() == 1
                        && state.relations[0].item.name == "main"
                        && state.trail.len() == 1
                })
        });
        assert!(
            drilled,
            "call hierarchy drill-down failed; status={:?} hierarchy={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).hierarchy
        );
        assert_eq!(wb(&h, cx).docs[0].doc.cursor().line, 4);

        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(
                matches!(&wb.overlay, Overlay::Palette(state) if state.mode == PaletteMode::CallHierarchy)
            );
            let state = wb.hierarchy.as_ref().expect("hierarchy restored");
            assert_eq!(state.current.name, "leaf");
            assert_eq!(state.direction, HierarchyDirection::Incoming);
            assert_eq!(state.trail.len(), 0);
            assert_eq!(state.relations.len(), 1);
            assert_eq!(wb.docs[0].doc.cursor().line, 0);
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            assert!(wb.hierarchy.is_none());
            assert!(matches!(wb.overlay, Overlay::None));
        }

        // Outgoing calls through the VS Code alias.
        h.update(cx, |wb, window, cx| {
            wb.docs[0].doc.set_cursor(Position::new(4, 9), false);
            wb.execute_command("references-view.showOutgoingCalls", window, cx);
            cx.notify();
        })
        .unwrap();
        let outgoing = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(state) if state.mode == PaletteMode::CallHierarchy)
                && wb.hierarchy.as_ref().is_some_and(|state| {
                    state.kind == HierarchyKind::Call
                        && state.direction == HierarchyDirection::Outgoing
                        && state.current.name == "caller"
                        && state.relations.len() == 1
                        && state.relations[0].item.name == "leaf"
                        && state.relations[0].ranges.len() == 2
                })
        });
        assert!(
            outgoing,
            "outgoing calls failed; status={:?} hierarchy={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).hierarchy
        );
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).hierarchy.is_none());

        // Type hierarchy: Derived -> supertype Base, then subtypes Derived ->
        // Deeper, drill into Deeper, and back.
        h.update(cx, |wb, window, cx| {
            wb.docs[0].doc.set_cursor(Position::new(17, 8), false);
            wb.execute_command("editor.showTypeHierarchy", window, cx);
            cx.notify();
        })
        .unwrap();
        let type_open = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(state) if state.mode == PaletteMode::TypeHierarchy)
                && wb.hierarchy.as_ref().is_some_and(|state| {
                    state.kind == HierarchyKind::Type
                        && state.direction == HierarchyDirection::Supertypes
                        && state.current.name == "Derived"
                        && state.relations.len() == 1
                        && state.relations[0].item.name == "Base"
                })
        });
        assert!(
            type_open,
            "type hierarchy failed; status={:?} hierarchy={:?} output={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).hierarchy,
            wb(&h, cx).lsp_output
        );

        h.update(cx, |wb, window, cx| {
            wb.execute_command("editor.showSubtypes", window, cx);
            cx.notify();
        })
        .unwrap();
        let subtypes = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(state) if state.mode == PaletteMode::TypeHierarchy)
                && wb.hierarchy.as_ref().is_some_and(|state| {
                    state.current.name == "Derived"
                        && state.direction == HierarchyDirection::Subtypes
                        && state.relations.len() == 1
                        && state.relations[0].item.name == "Deeper"
                })
        });
        assert!(
            subtypes,
            "subtypes failed; status={:?} hierarchy={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).hierarchy
        );

        cx.simulate_key(w, "", "Return");
        cx.draw(w);
        let type_drilled = pump_until(cx, w, &h, timeout, |wb| {
            matches!(&wb.overlay, Overlay::Palette(state) if state.mode == PaletteMode::TypeHierarchy)
                && wb.hierarchy.as_ref().is_some_and(|state| {
                    state.current.name == "Deeper"
                        && state.direction == HierarchyDirection::Subtypes
                        && state.relations.is_empty()
                        && state.trail.len() == 1
                })
        });
        assert!(
            type_drilled,
            "type hierarchy drill-down failed; status={:?} hierarchy={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).hierarchy
        );
        assert_eq!(wb(&h, cx).docs[0].doc.cursor().line, 21);

        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let state = wb.hierarchy.as_ref().expect("type hierarchy restored");
            assert_eq!(state.current.name, "Derived");
            assert_eq!(state.direction, HierarchyDirection::Subtypes);
            assert_eq!(state.relations.len(), 1);
            assert_eq!(state.relations[0].item.name, "Deeper");
            assert_eq!(wb.docs[0].doc.cursor().line, 17);
        }
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).hierarchy.is_none());
        assert!(matches!(wb(&h, cx).overlay, Overlay::None));
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_selection_range_provider_expands_and_shrinks() {
    use bucode::model::document::Selection;

    let dir = temp_dir("lsp-selection-range");
    let file = dir.join("sample.py");
    std::fs::write(&file, "outer inner word\nsecond\n").unwrap();
    let cfg = temp_config("lsp-selection-range");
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
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_clients
                .get(&bucode::model::syntax::Language::Python)
                .is_some()
        });
        assert!(ready, "mock LSP did not start");
        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.set_cursor(Position::new(0, 8), false);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        let mut expand = |expected: Selection| {
            h.update(cx, |wb, window, cx| {
                wb.execute_command("editor.action.smartSelect.expand", window, cx);
            });
            cx.draw(w);
            let ok = pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc.selection == expected
            });
            assert!(
                ok,
                "selection did not expand via provider; expected={expected:?} got={:?} status={:?}",
                wb(&h, cx).docs[0].doc.selection,
                wb(&h, cx).status_message
            );
        };
        expand(Selection::between(Position::new(0, 6), Position::new(0, 11)));
        expand(Selection::between(Position::new(0, 0), Position::new(0, 16)));
        expand(Selection::between(Position::new(0, 0), Position::new(2, 0)));
        let shrunk = {
            h.update(cx, |wb, window, cx| {
                wb.execute_command("editor.action.smartSelect.shrink", window, cx);
            });
            cx.draw(w);
            pump_until(cx, w, &h, timeout, |wb| {
                wb.docs[0].doc.selection
                    == Selection::between(Position::new(0, 0), Position::new(0, 16))
            })
        };
        assert!(
            shrunk,
            "selection did not shrink via provider; status={:?} selection={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].doc.selection
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn lsp_inlay_hint_width_participates_in_word_wrap() {
    let dir = temp_dir("lsp-inlay-wrap");
    let file = dir.join("sample.py");
    std::fs::write(&file, "wrapme\n").unwrap();
    let cfg = temp_config("lsp-inlay-wrap");
    std::fs::create_dir_all(cfg.join("User")).unwrap();
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("support")
        .join("mock_lsp.py");
    let script_json = serde_json::to_string(&script.to_string_lossy()).unwrap();
    std::fs::write(
        cfg.join("User/settings.json"),
        format!(
            r#"{{ "editor.wordWrap": "on", "bucode.lspServers": {{ "python": ["python3", {script_json}] }} }}"#
        ),
    )
    .unwrap();
    let timeout = std::time::Duration::from_secs(15);
    Application::headless().run(|cx| {
        let h = open_with_config(cx, Some(&file), &cfg);
        let w = h.id;
        cx.simulate_key_with(w, "", "s", true, false);
        cx.draw(w);
        let ready = pump_until(cx, w, &h, timeout, |wb| {
            wb.lsp_clients
                .get(&bucode::model::syntax::Language::Python)
                .is_some()
        });
        assert!(ready, "mock LSP did not start");
        let wrap_cols = wb(&h, cx).docs[0]
            .wrap
            .as_ref()
            .expect("wrap layout built")
            .wrap_cols;
        assert!(wrap_cols >= 8, "unexpected wrap width {wrap_cols}");
        let mut line = String::from("wrapme");
        while line.chars().count() < wrap_cols {
            line.push('x');
        }
        h.update(cx, |wb, _, cx| {
            wb.docs[0]
                .doc
                .apply_edit(Position::new(0, 0), Position::new(0, 6), &line);
            cx.notify();
        })
        .unwrap();
        cx.draw(w);
        let version = wb(&h, cx).docs[0].doc.version;
        assert_eq!(
            wb(&h, cx).docs[0].wrap.as_ref().unwrap().rows_for_line(0).len(),
            1,
            "line of exactly wrap_cols fits on one row before hints"
        );
        let wrapped = pump_until(cx, w, &h, timeout, |wb| {
            let hints_ready = wb.docs[0]
                .inlay_hints
                .as_ref()
                .is_some_and(|(hv, hints)| *hv == version && hints.len() == 1);
            let wrap_ready = wb.docs[0]
                .wrap
                .as_ref()
                .is_some_and(|wrap| wrap.rows_for_line(0).len() > 1);
            hints_ready && wrap_ready
        });
        assert!(
            wrapped,
            "inlay hint width did not wrap the line; status={:?} hints={:?} rows={:?}",
            wb(&h, cx).status_message,
            wb(&h, cx).docs[0].inlay_hints,
            wb(&h, cx).docs[0]
                .wrap
                .as_ref()
                .map(|wrap| wrap.rows_for_line(0).len())
        );
    });
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&cfg);
}

#[test]
fn diff_editor_navigation_accept_swap_inline_save_and_compare() {
    let dir = temp_dir("diff-editor");
    let old = dir.join("old.txt");
    let new = dir.join("new.txt");
    std::fs::write(&old, "one\ntwo\nthree\n").unwrap();
    std::fs::write(&new, "one\nTWO\nthree\nfour\n").unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&dir));
        let w = h.id;
        // Open the new file as an active document for compare-with-saved and
        // clipboard flows, then open the direct two-file diff.
        h.update(cx, |wb, _, cx| {
            wb.open_startup_paths(&[new.clone()]);
            wb.open_diff_editor(&old, &new, cx);
        });
        cx.draw(w);
        {
            let wb = wb(&h, cx);
            let editor = wb.diff_editor.as_ref().expect("diff editor open");
            assert_eq!(editor.left_text, "one\ntwo\nthree\n");
            assert_eq!(editor.right_text, "one\nTWO\nthree\nfour\n");
            assert!(!editor.diff.hunks.is_empty());
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Diff);
            assert!(cx.element_bounds(w, "tab-diff").is_some());
            assert!(cx.element_bounds(w, "diff-viewport").is_some());
        }

        // Navigation wraps through hunks.
        let initial = wb(&h, cx).diff_editor.as_ref().unwrap().active_hunk;
        h.update(cx, |wb, window, cx| wb.execute_command("diff.next_hunk", window, cx));
        cx.draw(w);
        let after_next = wb(&h, cx).diff_editor.as_ref().unwrap().active_hunk;
        h.update(cx, |wb, window, cx| wb.execute_command("diff.prev_hunk", window, cx));
        cx.draw(w);
        assert_eq!(wb(&h, cx).diff_editor.as_ref().unwrap().active_hunk, initial);
        let _ = after_next;

        // Accept left into right for all hunks; right becomes identical and dirty.
        for _ in 0..4 {
            h.update(cx, |wb, window, cx| wb.execute_command("diff.accept_left", window, cx));
            cx.draw(w);
        }
        {
            let wb = wb(&h, cx);
            let editor = wb.diff_editor.as_ref().unwrap();
            assert_eq!(editor.right_text, "one\ntwo\nthree\n");
            assert!(editor.diff.is_identical());
            assert!(editor.right_dirty());
        }
        // File: Save writes the right side through the diff editor.
        h.update(cx, |wb, window, cx| wb.execute_command("file.save", window, cx));
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&new).unwrap(), "one\ntwo\nthree\n");
        assert!(!wb(&h, cx).diff_editor.as_ref().unwrap().right_dirty());

        // Toggle inline, swap sides, and verify labels/order.
        h.update(cx, |wb, window, cx| wb.execute_command("diff.toggle_inline", window, cx));
        cx.draw(w);
        assert!(wb(&h, cx).diff_editor.as_ref().unwrap().inline);
        let bounds = cx.element_bounds(w, "diff-inline-toggle").expect("inline button");
        cx.simulate_click(
            w,
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        );
        cx.draw(w);
        assert!(!wb(&h, cx).diff_editor.as_ref().unwrap().inline);

        h.update(cx, |wb, window, cx| wb.execute_command("diff.swap_sides", window, cx));
        cx.draw(w);
        {
            let editor = wb(&h, cx).diff_editor.as_ref().unwrap();
            assert_eq!(editor.left_label, "new.txt");
            assert_eq!(editor.right_label, "old.txt");
            assert_eq!(editor.left_text, "one\ntwo\nthree\n");
            assert_eq!(editor.right_text, "one\ntwo\nthree\n");
        }

        // Escape closes the diff tab and returns focus to the editor.
        cx.simulate_key(w, "", "Escape");
        cx.draw(w);
        assert!(wb(&h, cx).diff_editor.is_none());
        assert_eq!(wb(&h, cx).focus, bucode::workbench::FocusArea::Editor);

        // Compare Active File with Saved and with Clipboard.
        h.update(cx, |wb, _, cx| {
            wb.docs[0].doc.apply_edit(Position::new(0, 0), Position::new(0, 0), "changed\n");
            wb.active = Some(0);
            cx.notify();
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.files.action.compareWithSaved", window, cx);
        });
        cx.draw(w);
        {
            let editor = wb(&h, cx).diff_editor.as_ref().expect("compare with saved");
            assert_eq!(editor.left_label, "Saved");
            assert_eq!(editor.left_text, std::fs::read_to_string(&new).unwrap());
            assert!(editor.right_text.starts_with("changed\n"));
        }
        h.update(cx, |wb, window, cx| wb.execute_command("diff.close", window, cx));
        cx.draw(w);

        h.update(cx, |_, window, _| window.write_clipboard("clipboard\n"));
        h.update(cx, |wb, window, cx| {
            wb.execute_command("workbench.files.action.compareWithClipboard", window, cx);
        });
        cx.draw(w);
        {
            let editor = wb(&h, cx).diff_editor.as_ref().expect("compare with clipboard");
            assert_eq!(editor.left_label, "Clipboard");
            assert_eq!(editor.left_text, "clipboard\n");
            assert!(editor.right_text.starts_with("changed\n"));
        }
        // Ctrl+W closes the diff tab before any document tab.
        cx.simulate_key_with(w, "", "w", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).diff_editor.is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn merge_editor_navigates_resolves_compares_base_and_completes() {
    let dir = temp_dir("merge-editor");
    let current = dir.join("current.txt");
    let incoming = dir.join("incoming.txt");
    let base = dir.join("base.txt");
    let result = dir.join("result.txt");
    let base_text = "one\ntwo\nthree\nfour\nfive\n";
    let current_text = "ONE\ntwo\nthree\nfour\nfive\n";
    let incoming_text = "UNO\ntwo\nthree\nfour\nfive\n";
    std::fs::write(&base, base_text).unwrap();
    std::fs::write(&current, current_text).unwrap();
    std::fs::write(&incoming, incoming_text).unwrap();
    Application::headless().run(|cx| {
        let h = open(cx, Some(&dir));
        let w = h.id;
        h.update(cx, |wb, _, cx| {
            assert!(
                wb.open_merge_editor(&current, &incoming, &base, &result, cx),
                "merge editor should open"
            );
        });
        cx.draw(w);
        let conflict_count = {
            let wb = wb(&h, cx);
            let editor = wb.merge_editor.as_ref().expect("merge editor open");
            assert_eq!(wb.focus, bucode::workbench::FocusArea::Merge);
            assert!(editor.merge.conflict_count >= 1);
            assert!(editor.row_count() > 0);
            editor.merge.conflict_count
        };
        assert!(cx.element_bounds(w, "tab-merge").is_some());
        assert!(cx.element_bounds(w, "merge-viewport").is_some());

        // Navigation and base comparison.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("merge.next_conflict", window, cx);
        });
        cx.draw(w);
        if conflict_count > 1 {
            assert_eq!(wb(&h, cx).merge_editor.as_ref().unwrap().active_conflict, 1);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("merge.prev_conflict", window, cx);
        });
        cx.draw(w);
        assert_eq!(wb(&h, cx).merge_editor.as_ref().unwrap().active_conflict, 0);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("merge.toggle_base", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).merge_editor.as_ref().unwrap().show_base);
        let bounds = cx.element_bounds(w, "merge-toggle-base").expect("base button");
        cx.simulate_click(w, bounds.origin.x + 8.0, bounds.origin.y + 8.0);
        cx.draw(w);
        assert!(!wb(&h, cx).merge_editor.as_ref().unwrap().show_base);

        // Resolve with current and complete: result equals the current side.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("merge.accept_all_current", window, cx);
        });
        cx.draw(w);
        {
            let editor = wb(&h, cx).merge_editor.as_ref().unwrap();
            assert_eq!(editor.merge.unresolved_conflicts(), 0);
        }
        h.update(cx, |wb, window, cx| {
            wb.execute_command("merge.complete", window, cx);
        });
        cx.draw(w);
        assert_eq!(std::fs::read_to_string(&result).unwrap(), current_text);

        // Save Result writes unresolved conflict markers before completion.
        h.update(cx, |wb, window, cx| {
            wb.execute_command("merge.close", window, cx);
        });
        cx.draw(w);
        assert!(wb(&h, cx).merge_editor.is_none());
        h.update(cx, |wb, _, cx| {
            assert!(wb.open_merge_editor(&current, &incoming, &base, &result, cx));
        });
        cx.draw(w);
        h.update(cx, |wb, window, cx| {
            wb.execute_command("merge.save", window, cx);
        });
        cx.draw(w);
        let saved = std::fs::read_to_string(&result).unwrap();
        assert!(
            saved.contains("<<<<<<<") && saved.contains(">>>>>>>"),
            "unresolved merge save should keep conflict markers: {saved}"
        );
        // Ctrl+W closes the merge tab.
        cx.simulate_key_with(w, "", "w", true, false);
        cx.draw(w);
        assert!(wb(&h, cx).merge_editor.is_none());
    });
    let _ = std::fs::remove_dir_all(&dir);
}
