//! Built-in workbench icons: VS Code's codicon font glyphs and CSS-masked
//! image icons for extension-contributed activity-bar icons and icon themes.
//!
//! Codicons are stored as UTF-8 PUA characters (U+EA60..) and rendered via
//! the bundled `codicon.ttf` family registered in `app::load_fonts`. BUI has
//! no `::before` pseudo-elements, so the glyph lives in the element itself.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use blenderui::prelude::*;

use super::themes::shared_theme_decls;

// Codicon codepoints (name map from Microsoft's codicon font).
pub const ADD: &str = "\u{ea60}";
pub const ACCOUNT: &str = "\u{eb99}";
pub const ARROW_LEFT: &str = "\u{ea9b}";
pub const ATTACH: &str = "\u{ec34}";
pub const CHAT_SPARKLE: &str = "\u{ec4f}";
pub const HISTORY: &str = "\u{ea82}";
pub const ARROW_RIGHT: &str = "\u{ea9c}";
pub const CHECK: &str = "\u{eab2}";
pub const CHEVRON_DOWN: &str = "\u{eab4}";
pub const CHEVRON_RIGHT: &str = "\u{eab6}";
pub const CHEVRON_UP: &str = "\u{eab7}";
pub const CHROME_CLOSE: &str = "\u{eab8}";
pub const CHROME_MAXIMIZE: &str = "\u{eab9}";
pub const CHROME_MINIMIZE: &str = "\u{eaba}";
pub const CIRCLE_OUTLINE: &str = "\u{eabc}";
pub const CLEAR_ALL: &str = "\u{eabf}";
pub const CLOSE: &str = "\u{ea76}";
pub const DEBUG_ALT: &str = "\u{eb91}";
pub const DEBUG_CONTINUE: &str = "\u{eacf}";
pub const DEBUG_PAUSE: &str = "\u{ead1}";
pub const DEBUG_RESTART: &str = "\u{ead2}";
pub const DEBUG_START: &str = "\u{ead3}";
pub const DEBUG_BREAKPOINT_DATA: &str = "\u{eaa9}";
pub const DESKTOP_DOWNLOAD: &str = "\u{ea78}";
pub const DEBUG_STEP_INTO: &str = "\u{ead4}";
pub const DEBUG_STEP_OUT: &str = "\u{ead5}";
pub const DEBUG_STEP_OVER: &str = "\u{ead6}";
pub const DEBUG_STOP: &str = "\u{ead7}";
pub const DISCARD: &str = "\u{eae2}";
pub const EDIT: &str = "\u{ea73}";
pub const ELLIPSIS: &str = "\u{ea7c}";
pub const ERROR: &str = "\u{ea87}";
pub const EXTENSIONS: &str = "\u{eae6}";
pub const FILES: &str = "\u{eaf0}";
pub const GEAR: &str = "\u{eaf8}";
pub const GLOBE: &str = "\u{eb01}";
pub const INFO: &str = "\u{ea74}";
pub const LAYOUT_PANEL: &str = "\u{ebf2}";
pub const LAYOUT_SIDEBAR_LEFT: &str = "\u{ebf3}";
pub const PLAY: &str = "\u{eb2c}";
pub const REFRESH: &str = "\u{eb37}";
pub const REMOTE: &str = "\u{eb3a}";
pub const REMOVE: &str = "\u{eb3b}";
pub const SEARCH: &str = "\u{ea6d}";
pub const SEND: &str = "\u{ec0f}";
pub const SETTINGS_GEAR: &str = "\u{eb51}";
pub const SOURCE_CONTROL: &str = "\u{ea68}";
pub const SPLIT_HORIZONTAL: &str = "\u{eb56}";
pub const SYNC: &str = "\u{ea77}";
pub const TERMINAL: &str = "\u{ea85}";
pub const TRASH: &str = "\u{ea81}";
pub const WARNING: &str = "\u{ea6c}";

/// A codicon glyph element (inherits color and is centered by `.codicon`).
pub(super) fn icon(glyph: &str) -> Div {
    div().class("codicon").child(glyph.to_string())
}

/// A codicon glyph with an extra class (e.g. for sizing or state).
pub(super) fn icon_class(glyph: &str, class: &'static str) -> Div {
    div().class("codicon").class(class).child(glyph.to_string())
}

pub(super) fn css_url_safe(path: &str) -> bool {
    !path.is_empty()
        && !path
            .chars()
            .any(|c| c == '"' || c == '\\' || c.is_control())
}

const MASK_CACHE_LIMIT: usize = 64;

thread_local! {
    static MASK_CACHE: RefCell<HashMap<String, Option<Arc<[blenderui::css::Decl]>>>> =
        RefCell::new(HashMap::new());
}

/// Cached CSS declarations that paint `path` as an alpha mask filled with the
/// element's current color. Returns `None` for paths the CSS parser cannot
/// represent safely or that do not parse to any declaration.
pub(super) fn mask_decls(path: &str) -> Option<Arc<[blenderui::css::Decl]>> {
    if !css_url_safe(path) {
        return None;
    }
    MASK_CACHE.with(|cache| {
        if let Some(hit) = cache.borrow().get(path) {
            return hit.clone();
        }
        let css = format!(
            "mask-image: url(\"{path}\"); mask-size: contain; mask-repeat: no-repeat; \
             mask-position: center; background-color: currentColor;"
        );
        let decls = shared_theme_decls(&css);
        let value = (!decls.is_empty()).then_some(decls);
        let mut map = cache.borrow_mut();
        if map.len() >= MASK_CACHE_LIMIT {
            map.clear();
        }
        map.insert(path.to_owned(), value.clone());
        value
    })
}

/// Cached validity of an extension activity-bar icon path: it must be a
/// readable file that the image decoder accepts. Kept separate from
/// `file_pixels`' cache so a broken file falls back to the generic codicon
/// instead of an empty 24px box.
const MASK_VALID_LIMIT: usize = 64;

thread_local! {
    static MASK_VALID: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

pub(super) fn readable_mask_path(path: &std::path::Path) -> Option<String> {
    let text = path.to_str()?;
    if !css_url_safe(text) {
        return None;
    }
    if let Some(valid) = MASK_VALID.with(|cache| cache.borrow().get(text).copied()) {
        return valid.then(|| text.to_owned());
    }
    let valid = path.is_file() && Image::open(text).is_some();
    MASK_VALID.with(|cache| {
        let mut map = cache.borrow_mut();
        if map.len() >= MASK_VALID_LIMIT {
            map.clear();
        }
        map.insert(text.to_owned(), valid);
    });
    valid.then(|| text.to_owned())
}

/// A masked image element (24px activity-bar box or 16px theme icon).
pub(super) fn mask_icon(path: &str, class: &'static str) -> Option<Div> {
    let decls = mask_decls(path)?;
    Some(
        div()
            .class(class)
            .style(decls.as_ref()),
    )
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn css_url_safety_and_mask_decls_cache() {
        assert!(css_url_safe("/tmp/icon.svg"));
        assert!(!css_url_safe(""));
        assert!(!css_url_safe("/tmp/a\"b.svg"));
        assert!(!css_url_safe("/tmp/a\\b.svg"));
        let first = mask_decls("/tmp/icon.svg").expect("mask declarations");
        let second = mask_decls("/tmp/icon.svg").expect("cached mask declarations");
        assert!(Arc::ptr_eq(&first, &second));
        assert!(mask_decls("/tmp/a\"b.svg").is_none());
    }

    #[test]
    fn readable_mask_path_requires_a_readable_image_inside_caller_checks() {
        let dir = std::env::temp_dir().join(format!(
            "bucode-mask-path-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let valid = dir.join("valid.svg");
        std::fs::write(
            &valid,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"24\" height=\"24\"><rect width=\"24\" height=\"24\"/></svg>",
        )
        .unwrap();
        let broken = dir.join("broken.svg");
        std::fs::write(&broken, "not an image").unwrap();
        assert_eq!(
            readable_mask_path(&valid),
            Some(valid.to_string_lossy().into_owned())
        );
        assert!(readable_mask_path(&broken).is_none());
        assert!(readable_mask_path(&dir.join("missing.svg")).is_none());
        assert!(readable_mask_path(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
