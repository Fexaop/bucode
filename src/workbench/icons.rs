//! Built-in workbench icons: VS Code's codicon font glyphs and CSS-masked
//! image icons for extension-contributed activity-bar icons and icon themes.
//!
//! Codicons are stored as UTF-8 PUA characters (U+EA60..) and rendered via
//! the bundled `codicon.ttf` family registered in `app::load_fonts`. BUI has
//! no `::before` pseudo-elements, so the glyph lives in the element itself.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use blenderui::prelude::*;

use super::themes::shared_theme_decls;

// Codicon codepoints (name map from Microsoft's codicon font).
pub const ADD: &str = "\u{ea60}";
pub const ACCOUNT: &str = "\u{eb99}";
pub const ARROW_LEFT: &str = "\u{ea9b}";
pub const ATTACH: &str = "\u{ec34}";
pub const CHAT_SPARKLE: &str = "\u{ec4f}";
pub const HISTORY: &str = "\u{ea82}";
pub const KEYBOARD: &str = "\u{ea65}";
pub const ARROW_RIGHT: &str = "\u{ea9c}";
pub const BELL: &str = "\u{eaa2}";
pub const BELL_DOT: &str = "\u{eb9a}";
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
pub const PINNED: &str = "\u{eba0}";
pub const DEBUG_ALT: &str = "\u{eb91}";
pub const DEBUG_CONTINUE: &str = "\u{eacf}";
pub const DEBUG_PAUSE: &str = "\u{ead1}";
pub const DEBUG_RESTART: &str = "\u{ead2}";
pub const DEBUG_START: &str = "\u{ead3}";
pub const DEBUG_BREAKPOINT_DATA: &str = "\u{eaa9}";
pub const DESKTOP_DOWNLOAD: &str = "\u{ea78}";
pub const DIFF: &str = "\u{eae1}";
pub const GIT_MERGE: &str = "\u{eafe}";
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
pub const LOCK: &str = "\u{ea75}";
pub const UNLOCK: &str = "\u{eb74}";
pub const WORD_WRAP: &str = "\u{eb80}";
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

/// Sorted `(name, glyph)` pairs parsed from the codicon stylesheets
/// shipped by installed extensions. Names are bare CSS names without
/// the `codicon-` prefix; aliases that share a glyph are kept as entries.
static CODICON_GLYPHS: &[(&str, &str)] = &[
    ("account", "\u{eb99}"),
    ("activate-breakpoints", "\u{ea97}"),
    ("add", "\u{ea60}"),
    ("alert", "\u{ea6c}"),
    ("archive", "\u{ea98}"),
    ("array", "\u{ea8a}"),
    ("arrow-both", "\u{ea99}"),
    ("arrow-circle-down", "\u{ebfc}"),
    ("arrow-circle-left", "\u{ebfd}"),
    ("arrow-circle-right", "\u{ebfe}"),
    ("arrow-circle-up", "\u{ebff}"),
    ("arrow-down", "\u{ea9a}"),
    ("arrow-left", "\u{ea9b}"),
    ("arrow-right", "\u{ea9c}"),
    ("arrow-small-down", "\u{ea9d}"),
    ("arrow-small-left", "\u{ea9e}"),
    ("arrow-small-right", "\u{ea9f}"),
    ("arrow-small-up", "\u{eaa0}"),
    ("arrow-swap", "\u{ebcb}"),
    ("arrow-up", "\u{eaa1}"),
    ("azure", "\u{ebd8}"),
    ("azure-devops", "\u{ebe8}"),
    ("beaker", "\u{ea79}"),
    ("beaker-stop", "\u{ebe1}"),
    ("bell", "\u{eaa2}"),
    ("bell-dot", "\u{eb9a}"),
    ("bell-slash", "\u{ec08}"),
    ("bell-slash-dot", "\u{ec09}"),
    ("blank", "\u{ec03}"),
    ("bold", "\u{eaa3}"),
    ("book", "\u{eaa4}"),
    ("bookmark", "\u{eaa5}"),
    ("bracket", "\u{eb0f}"),
    ("bracket-dot", "\u{ebe5}"),
    ("bracket-error", "\u{ebe6}"),
    ("briefcase", "\u{eaac}"),
    ("broadcast", "\u{eaad}"),
    ("browser", "\u{eaae}"),
    ("bug", "\u{eaaf}"),
    ("calendar", "\u{eab0}"),
    ("call-incoming", "\u{eb92}"),
    ("call-outgoing", "\u{eb93}"),
    ("case-sensitive", "\u{eab1}"),
    ("check", "\u{eab2}"),
    ("check-all", "\u{ebb1}"),
    ("checklist", "\u{eab3}"),
    ("chevron-down", "\u{eab4}"),
    ("chevron-left", "\u{eab5}"),
    ("chevron-right", "\u{eab6}"),
    ("chevron-up", "\u{eab7}"),
    ("chip", "\u{ec19}"),
    ("chrome-close", "\u{eab8}"),
    ("chrome-maximize", "\u{eab9}"),
    ("chrome-minimize", "\u{eaba}"),
    ("chrome-restore", "\u{eabb}"),
    ("circle", "\u{eabc}"),
    ("circle-filled", "\u{ea71}"),
    ("circle-large", "\u{ebb5}"),
    ("circle-large-filled", "\u{ebb4}"),
    ("circle-large-outline", "\u{ebb5}"),
    ("circle-outline", "\u{eabc}"),
    ("circle-slash", "\u{eabd}"),
    ("circle-small", "\u{ec07}"),
    ("circle-small-filled", "\u{eb8a}"),
    ("circuit-board", "\u{eabe}"),
    ("clear-all", "\u{eabf}"),
    ("clippy", "\u{eac0}"),
    ("clock", "\u{ea82}"),
    ("clone", "\u{ea78}"),
    ("close", "\u{ea76}"),
    ("close-all", "\u{eac1}"),
    ("close-dirty", "\u{ea71}"),
    ("cloud", "\u{ebaa}"),
    ("cloud-download", "\u{eac2}"),
    ("cloud-upload", "\u{eac3}"),
    ("code", "\u{eac4}"),
    ("code-oss", "\u{ec2b}"),
    ("coffee", "\u{ec15}"),
    ("collapse-all", "\u{eac5}"),
    ("color-mode", "\u{eac6}"),
    ("combine", "\u{ebb6}"),
    ("comment", "\u{ea6b}"),
    ("comment-add", "\u{ea6b}"),
    ("comment-discussion", "\u{eac7}"),
    ("comment-draft", "\u{ec0e}"),
    ("comment-unresolved", "\u{ec0a}"),
    ("compare-changes", "\u{eafd}"),
    ("compass", "\u{ebd5}"),
    ("compass-active", "\u{ebd7}"),
    ("compass-dot", "\u{ebd6}"),
    ("console", "\u{ea85}"),
    ("copilot", "\u{ec1e}"),
    ("copy", "\u{ebcc}"),
    ("coverage", "\u{ec2e}"),
    ("credit-card", "\u{eac9}"),
    ("dash", "\u{eacc}"),
    ("dashboard", "\u{eacd}"),
    ("database", "\u{eace}"),
    ("debug", "\u{ead8}"),
    ("debug-all", "\u{ebdc}"),
    ("debug-alt", "\u{eb91}"),
    ("debug-alt-small", "\u{eba8}"),
    ("debug-breakpoint", "\u{ea71}"),
    ("debug-breakpoint-conditional", "\u{eaa7}"),
    ("debug-breakpoint-conditional-disabled", "\u{eaa7}"),
    ("debug-breakpoint-conditional-unverified", "\u{eaa6}"),
    ("debug-breakpoint-data", "\u{eaa9}"),
    ("debug-breakpoint-data-disabled", "\u{eaa9}"),
    ("debug-breakpoint-data-unverified", "\u{eaa8}"),
    ("debug-breakpoint-disabled", "\u{ea71}"),
    ("debug-breakpoint-function", "\u{eb88}"),
    ("debug-breakpoint-function-disabled", "\u{eb88}"),
    ("debug-breakpoint-function-unverified", "\u{eb87}"),
    ("debug-breakpoint-log", "\u{eaab}"),
    ("debug-breakpoint-log-disabled", "\u{eaab}"),
    ("debug-breakpoint-log-unverified", "\u{eaaa}"),
    ("debug-breakpoint-unsupported", "\u{eb8c}"),
    ("debug-breakpoint-unverified", "\u{eabc}"),
    ("debug-console", "\u{eb9b}"),
    ("debug-continue", "\u{eacf}"),
    ("debug-continue-small", "\u{ebe0}"),
    ("debug-coverage", "\u{ebdd}"),
    ("debug-disconnect", "\u{ead0}"),
    ("debug-hint", "\u{ea71}"),
    ("debug-line-by-line", "\u{ebd0}"),
    ("debug-pause", "\u{ead1}"),
    ("debug-rerun", "\u{ebc0}"),
    ("debug-restart", "\u{ead2}"),
    ("debug-restart-frame", "\u{eb90}"),
    ("debug-reverse-continue", "\u{eb8e}"),
    ("debug-stackframe", "\u{eb8b}"),
    ("debug-stackframe-active", "\u{eb89}"),
    ("debug-stackframe-dot", "\u{eb8a}"),
    ("debug-stackframe-focused", "\u{eb8b}"),
    ("debug-start", "\u{ead3}"),
    ("debug-step-back", "\u{eb8f}"),
    ("debug-step-into", "\u{ead4}"),
    ("debug-step-out", "\u{ead5}"),
    ("debug-step-over", "\u{ead6}"),
    ("debug-stop", "\u{ead7}"),
    ("desktop-download", "\u{ea78}"),
    ("device-camera", "\u{eada}"),
    ("device-camera-video", "\u{ead9}"),
    ("device-desktop", "\u{ea7a}"),
    ("device-mobile", "\u{eadb}"),
    ("diff", "\u{eae1}"),
    ("diff-added", "\u{eadc}"),
    ("diff-ignored", "\u{eadd}"),
    ("diff-modified", "\u{eade}"),
    ("diff-multiple", "\u{ec23}"),
    ("diff-removed", "\u{eadf}"),
    ("diff-renamed", "\u{eae0}"),
    ("diff-sidebyside", "\u{eae1}"),
    ("diff-single", "\u{ec22}"),
    ("discard", "\u{eae2}"),
    ("edit", "\u{ea73}"),
    ("editor-layout", "\u{eae3}"),
    ("ellipsis", "\u{ea7c}"),
    ("empty-window", "\u{eae4}"),
    ("error", "\u{ea87}"),
    ("error-small", "\u{ebfb}"),
    ("exclude", "\u{eae5}"),
    ("expand-all", "\u{eb95}"),
    ("export", "\u{ebac}"),
    ("extensions", "\u{eae6}"),
    ("eye", "\u{ea70}"),
    ("eye-closed", "\u{eae7}"),
    ("eye-unwatch", "\u{ea70}"),
    ("eye-watch", "\u{ea70}"),
    ("feedback", "\u{eb96}"),
    ("file", "\u{ea7b}"),
    ("file-add", "\u{ea7f}"),
    ("file-binary", "\u{eae8}"),
    ("file-code", "\u{eae9}"),
    ("file-directory", "\u{ea83}"),
    ("file-directory-create", "\u{ea80}"),
    ("file-media", "\u{eaea}"),
    ("file-pdf", "\u{eaeb}"),
    ("file-submodule", "\u{eaec}"),
    ("file-symlink-directory", "\u{eaed}"),
    ("file-symlink-file", "\u{eaee}"),
    ("file-text", "\u{ea7b}"),
    ("file-zip", "\u{eaef}"),
    ("files", "\u{eaf0}"),
    ("filter", "\u{eaf1}"),
    ("filter-filled", "\u{ebce}"),
    ("flame", "\u{eaf2}"),
    ("fold", "\u{eaf5}"),
    ("fold-down", "\u{eaf3}"),
    ("fold-horizontal", "\u{ec05}"),
    ("fold-horizontal-filled", "\u{ec06}"),
    ("fold-up", "\u{eaf4}"),
    ("fold-vertical", "\u{ec30}"),
    ("fold-vertical-filled", "\u{ec31}"),
    ("folder", "\u{ea83}"),
    ("folder-active", "\u{eaf6}"),
    ("folder-library", "\u{ebdf}"),
    ("folder-opened", "\u{eaf7}"),
    ("game", "\u{ec17}"),
    ("gather", "\u{ebb6}"),
    ("gear", "\u{eaf8}"),
    ("gift", "\u{eaf9}"),
    ("gist", "\u{eafb}"),
    ("gist-fork", "\u{ea63}"),
    ("gist-new", "\u{ea60}"),
    ("gist-private", "\u{ea75}"),
    ("gist-secret", "\u{eafa}"),
    ("git-branch", "\u{ea68}"),
    ("git-branch-create", "\u{ea68}"),
    ("git-branch-delete", "\u{ea68}"),
    ("git-commit", "\u{eafc}"),
    ("git-compare", "\u{eafd}"),
    ("git-fetch", "\u{f101}"),
    ("git-fork-private", "\u{ea75}"),
    ("git-merge", "\u{eafe}"),
    ("git-pull-request", "\u{ea64}"),
    ("git-pull-request-abandoned", "\u{ea64}"),
    ("git-pull-request-assignee", "\u{eb99}"),
    ("git-pull-request-closed", "\u{ebda}"),
    ("git-pull-request-create", "\u{ebbc}"),
    ("git-pull-request-draft", "\u{ebdb}"),
    ("git-pull-request-go-to-changes", "\u{ec0b}"),
    ("git-pull-request-label", "\u{ea66}"),
    ("git-pull-request-milestone", "\u{eb20}"),
    ("git-pull-request-new-changes", "\u{ec0c}"),
    ("git-pull-request-reviewer", "\u{eb96}"),
    ("git-stash", "\u{ec26}"),
    ("git-stash-apply", "\u{ec27}"),
    ("git-stash-pop", "\u{ec28}"),
    ("github", "\u{ea84}"),
    ("github-action", "\u{eaff}"),
    ("github-alt", "\u{eb00}"),
    ("github-inverted", "\u{eba1}"),
    ("github-project", "\u{ec2f}"),
    ("globe", "\u{eb01}"),
    ("go-to-file", "\u{ea94}"),
    ("go-to-search", "\u{ec32}"),
    ("grabber", "\u{eb02}"),
    ("graph", "\u{eb03}"),
    ("graph-left", "\u{ebad}"),
    ("graph-line", "\u{ebe2}"),
    ("graph-scatter", "\u{ebe3}"),
    ("gripper", "\u{eb04}"),
    ("group-by-ref-type", "\u{eb97}"),
    ("heart", "\u{eb05}"),
    ("heart-filled", "\u{ec04}"),
    ("history", "\u{ea82}"),
    ("home", "\u{eb06}"),
    ("horizontal-rule", "\u{eb07}"),
    ("hubot", "\u{eb08}"),
    ("inbox", "\u{eb09}"),
    ("indent", "\u{ebf9}"),
    ("info", "\u{ea74}"),
    ("insert", "\u{ec11}"),
    ("inspect", "\u{ebd1}"),
    ("issue-closed", "\u{eba4}"),
    ("issue-draft", "\u{ebd9}"),
    ("issue-opened", "\u{ea74}"),
    ("issue-reopened", "\u{eb0b}"),
    ("issues", "\u{eb0c}"),
    ("italic", "\u{eb0d}"),
    ("jersey", "\u{eb0e}"),
    ("json", "\u{eb0f}"),
    ("kebab-horizontal", "\u{ea7c}"),
    ("kebab-vertical", "\u{eb10}"),
    ("key", "\u{eb11}"),
    ("keyboard", "\u{ea65}"),
    ("law", "\u{eb12}"),
    ("layers", "\u{ebd2}"),
    ("layers-active", "\u{ebd4}"),
    ("layers-dot", "\u{ebd3}"),
    ("layout", "\u{ebeb}"),
    ("layout-activitybar-left", "\u{ebec}"),
    ("layout-activitybar-right", "\u{ebed}"),
    ("layout-centered", "\u{ebf7}"),
    ("layout-menubar", "\u{ebf6}"),
    ("layout-panel", "\u{ebf2}"),
    ("layout-panel-center", "\u{ebef}"),
    ("layout-panel-justify", "\u{ebf0}"),
    ("layout-panel-left", "\u{ebee}"),
    ("layout-panel-off", "\u{ec01}"),
    ("layout-panel-right", "\u{ebf1}"),
    ("layout-sidebar-left", "\u{ebf3}"),
    ("layout-sidebar-left-off", "\u{ec02}"),
    ("layout-sidebar-right", "\u{ebf4}"),
    ("layout-sidebar-right-off", "\u{ec00}"),
    ("layout-statusbar", "\u{ebf5}"),
    ("library", "\u{eb9c}"),
    ("light-bulb", "\u{ea61}"),
    ("lightbulb", "\u{ea61}"),
    ("lightbulb-autofix", "\u{eb13}"),
    ("lightbulb-sparkle", "\u{ec1f}"),
    ("link", "\u{eb15}"),
    ("link-external", "\u{eb14}"),
    ("list-filter", "\u{eb83}"),
    ("list-flat", "\u{eb84}"),
    ("list-ordered", "\u{eb16}"),
    ("list-selection", "\u{eb85}"),
    ("list-tree", "\u{eb86}"),
    ("list-unordered", "\u{eb17}"),
    ("live-share", "\u{eb18}"),
    ("loading", "\u{eb19}"),
    ("location", "\u{eb1a}"),
    ("lock", "\u{ea75}"),
    ("lock-small", "\u{ebe7}"),
    ("log-in", "\u{ea6f}"),
    ("log-out", "\u{ea6e}"),
    ("logo-github", "\u{ea84}"),
    ("magnet", "\u{ebae}"),
    ("mail", "\u{eb1c}"),
    ("mail-read", "\u{eb1b}"),
    ("mail-reply", "\u{ea7d}"),
    ("map", "\u{ec05}"),
    ("map-filled", "\u{ec06}"),
    ("map-horizontal", "\u{ec05}"),
    ("map-horizontal-filled", "\u{ec06}"),
    ("map-vertical", "\u{ec30}"),
    ("map-vertical-filled", "\u{ec31}"),
    ("mark-github", "\u{ea84}"),
    ("markdown", "\u{eb1d}"),
    ("megaphone", "\u{eb1e}"),
    ("mention", "\u{eb1f}"),
    ("menu", "\u{eb94}"),
    ("merge", "\u{ebab}"),
    ("mic", "\u{ec12}"),
    ("mic-filled", "\u{ec1c}"),
    ("microscope", "\u{ea79}"),
    ("milestone", "\u{eb20}"),
    ("mirror", "\u{ea69}"),
    ("mirror-private", "\u{ea75}"),
    ("mirror-public", "\u{ea69}"),
    ("more", "\u{ea7c}"),
    ("mortar-board", "\u{eb21}"),
    ("move", "\u{eb22}"),
    ("multiple-windows", "\u{eb23}"),
    ("music", "\u{ec1b}"),
    ("mute", "\u{eb24}"),
    ("new-file", "\u{ea7f}"),
    ("new-folder", "\u{ea80}"),
    ("newline", "\u{ebea}"),
    ("no-newline", "\u{eb25}"),
    ("note", "\u{eb26}"),
    ("notebook", "\u{ebaf}"),
    ("notebook-template", "\u{ebbf}"),
    ("octoface", "\u{eb27}"),
    ("open-preview", "\u{eb28}"),
    ("organization", "\u{ea7e}"),
    ("organization-filled", "\u{ea7e}"),
    ("organization-outline", "\u{ea7e}"),
    ("output", "\u{eb9d}"),
    ("package", "\u{eb29}"),
    ("paintcan", "\u{eb2a}"),
    ("pass", "\u{eba4}"),
    ("pass-filled", "\u{ebb3}"),
    ("pencil", "\u{ea73}"),
    ("percentage", "\u{ec33}"),
    ("person", "\u{ea67}"),
    ("person-add", "\u{ebcd}"),
    ("person-filled", "\u{ea67}"),
    ("person-follow", "\u{ea67}"),
    ("person-outline", "\u{ea67}"),
    ("piano", "\u{ec1a}"),
    ("pie-chart", "\u{ebe4}"),
    ("pin", "\u{eb2b}"),
    ("pinned", "\u{eba0}"),
    ("pinned-dirty", "\u{ebb2}"),
    ("play", "\u{eb2c}"),
    ("play-circle", "\u{eba6}"),
    ("plug", "\u{eb2d}"),
    ("plus", "\u{ea60}"),
    ("preserve-case", "\u{eb2e}"),
    ("preview", "\u{eb2f}"),
    ("primitive-dot", "\u{ea71}"),
    ("primitive-square", "\u{ea72}"),
    ("project", "\u{eb30}"),
    ("pulse", "\u{eb31}"),
    ("question", "\u{eb32}"),
    ("quote", "\u{eb33}"),
    ("radio-tower", "\u{eb34}"),
    ("reactions", "\u{eb35}"),
    ("record", "\u{eba7}"),
    ("record-keys", "\u{ea65}"),
    ("record-small", "\u{ebfa}"),
    ("redo", "\u{ebb0}"),
    ("references", "\u{eb36}"),
    ("refresh", "\u{eb37}"),
    ("regex", "\u{eb38}"),
    ("remote", "\u{eb3a}"),
    ("remote-explorer", "\u{eb39}"),
    ("remove", "\u{eb3b}"),
    ("remove-close", "\u{ea76}"),
    ("repl", "\u{ea85}"),
    ("replace", "\u{eb3d}"),
    ("replace-all", "\u{eb3c}"),
    ("reply", "\u{ea7d}"),
    ("repo", "\u{ea62}"),
    ("repo-clone", "\u{eb3e}"),
    ("repo-create", "\u{ea60}"),
    ("repo-delete", "\u{ea62}"),
    ("repo-fetch", "\u{ec1d}"),
    ("repo-force-push", "\u{eb3f}"),
    ("repo-forked", "\u{ea63}"),
    ("repo-pull", "\u{eb40}"),
    ("repo-push", "\u{eb41}"),
    ("repo-sync", "\u{ea77}"),
    ("report", "\u{eb42}"),
    ("request-changes", "\u{eb43}"),
    ("robot", "\u{ec20}"),
    ("rocket", "\u{eb44}"),
    ("root-folder", "\u{eb46}"),
    ("root-folder-opened", "\u{eb45}"),
    ("rss", "\u{eb47}"),
    ("ruby", "\u{eb48}"),
    ("run", "\u{eb2c}"),
    ("run-above", "\u{ebbd}"),
    ("run-all", "\u{eb9e}"),
    ("run-all-coverage", "\u{ec2d}"),
    ("run-below", "\u{ebbe}"),
    ("run-coverage", "\u{ec2c}"),
    ("run-errors", "\u{ebde}"),
    ("save", "\u{eb4b}"),
    ("save-all", "\u{eb49}"),
    ("save-as", "\u{eb4a}"),
    ("screen-full", "\u{eb4c}"),
    ("screen-normal", "\u{eb4d}"),
    ("search", "\u{ea6d}"),
    ("search-fuzzy", "\u{ec0d}"),
    ("search-save", "\u{ea6d}"),
    ("search-stop", "\u{eb4e}"),
    ("selection", "\u{eb85}"),
    ("send", "\u{ec0f}"),
    ("server", "\u{eb50}"),
    ("server-environment", "\u{eba3}"),
    ("server-process", "\u{eba2}"),
    ("settings", "\u{eb52}"),
    ("settings-gear", "\u{eb51}"),
    ("share", "\u{ec25}"),
    ("shield", "\u{eb53}"),
    ("sign-in", "\u{ea6f}"),
    ("sign-out", "\u{ea6e}"),
    ("smiley", "\u{eb54}"),
    ("snake", "\u{ec16}"),
    ("sort-percentage", "\u{ec33}"),
    ("sort-precedence", "\u{eb55}"),
    ("source-control", "\u{ea68}"),
    ("sparkle", "\u{ec10}"),
    ("sparkle-filled", "\u{ec21}"),
    ("split-horizontal", "\u{eb56}"),
    ("split-vertical", "\u{eb57}"),
    ("squirrel", "\u{eb58}"),
    ("star", "\u{ea6a}"),
    ("star-add", "\u{ea6a}"),
    ("star-delete", "\u{ea6a}"),
    ("star-empty", "\u{ea6a}"),
    ("star-full", "\u{eb59}"),
    ("star-half", "\u{eb5a}"),
    ("stop", "\u{ea87}"),
    ("stop-circle", "\u{eba5}"),
    ("surround-with", "\u{ec24}"),
    ("symbol-array", "\u{ea8a}"),
    ("symbol-boolean", "\u{ea8f}"),
    ("symbol-class", "\u{eb5b}"),
    ("symbol-color", "\u{eb5c}"),
    ("symbol-constant", "\u{eb5d}"),
    ("symbol-constructor", "\u{ea8c}"),
    ("symbol-enum", "\u{ea95}"),
    ("symbol-enum-member", "\u{eb5e}"),
    ("symbol-event", "\u{ea86}"),
    ("symbol-field", "\u{eb5f}"),
    ("symbol-file", "\u{eb60}"),
    ("symbol-folder", "\u{ea83}"),
    ("symbol-function", "\u{ea8c}"),
    ("symbol-interface", "\u{eb61}"),
    ("symbol-key", "\u{ea93}"),
    ("symbol-keyword", "\u{eb62}"),
    ("symbol-method", "\u{ea8c}"),
    ("symbol-misc", "\u{eb63}"),
    ("symbol-module", "\u{ea8b}"),
    ("symbol-namespace", "\u{ea8b}"),
    ("symbol-null", "\u{ea8f}"),
    ("symbol-number", "\u{ea90}"),
    ("symbol-numeric", "\u{ea90}"),
    ("symbol-object", "\u{ea8b}"),
    ("symbol-operator", "\u{eb64}"),
    ("symbol-package", "\u{ea8b}"),
    ("symbol-parameter", "\u{ea92}"),
    ("symbol-property", "\u{eb65}"),
    ("symbol-reference", "\u{ea94}"),
    ("symbol-ruler", "\u{ea96}"),
    ("symbol-snippet", "\u{eb66}"),
    ("symbol-string", "\u{eb8d}"),
    ("symbol-struct", "\u{ea91}"),
    ("symbol-structure", "\u{ea91}"),
    ("symbol-text", "\u{ea93}"),
    ("symbol-type-parameter", "\u{ea92}"),
    ("symbol-unit", "\u{ea96}"),
    ("symbol-value", "\u{ea95}"),
    ("symbol-variable", "\u{ea88}"),
    ("sync", "\u{ea77}"),
    ("sync-ignored", "\u{eb9f}"),
    ("table", "\u{ebb7}"),
    ("tag", "\u{ea66}"),
    ("tag-add", "\u{ea66}"),
    ("tag-remove", "\u{ea66}"),
    ("target", "\u{ebf8}"),
    ("tasklist", "\u{eb67}"),
    ("telescope", "\u{eb68}"),
    ("terminal", "\u{ea85}"),
    ("terminal-bash", "\u{ebca}"),
    ("terminal-cmd", "\u{ebc4}"),
    ("terminal-debian", "\u{ebc5}"),
    ("terminal-decoration-error", "\u{ebfb}"),
    ("terminal-decoration-incomplete", "\u{eabc}"),
    ("terminal-decoration-mark", "\u{eb8a}"),
    ("terminal-decoration-success", "\u{ea71}"),
    ("terminal-linux", "\u{ebc6}"),
    ("terminal-powershell", "\u{ebc7}"),
    ("terminal-tmux", "\u{ebc8}"),
    ("terminal-ubuntu", "\u{ebc9}"),
    ("text-size", "\u{eb69}"),
    ("three-bars", "\u{eb6a}"),
    ("thumbsdown", "\u{eb6b}"),
    ("thumbsdown-filled", "\u{ec13}"),
    ("thumbsup", "\u{eb6c}"),
    ("thumbsup-filled", "\u{ec14}"),
    ("tools", "\u{eb6d}"),
    ("trash", "\u{ea81}"),
    ("trashcan", "\u{ea81}"),
    ("triangle-down", "\u{eb6e}"),
    ("triangle-left", "\u{eb6f}"),
    ("triangle-right", "\u{eb70}"),
    ("triangle-up", "\u{eb71}"),
    ("twitter", "\u{eb72}"),
    ("type-hierarchy", "\u{ebb9}"),
    ("type-hierarchy-sub", "\u{ebba}"),
    ("type-hierarchy-super", "\u{ebbb}"),
    ("unfold", "\u{eb73}"),
    ("ungroup-by-ref-type", "\u{eb98}"),
    ("unlock", "\u{eb74}"),
    ("unmute", "\u{eb75}"),
    ("unverified", "\u{eb76}"),
    ("variable", "\u{ea88}"),
    ("variable-group", "\u{ebb8}"),
    ("verified", "\u{eb77}"),
    ("verified-filled", "\u{ebe9}"),
    ("versions", "\u{eb78}"),
    ("vm", "\u{ea7a}"),
    ("vm-active", "\u{eb79}"),
    ("vm-connect", "\u{eba9}"),
    ("vm-outline", "\u{eb7a}"),
    ("vm-running", "\u{eb7b}"),
    ("vr", "\u{ec18}"),
    ("vscode", "\u{ec29}"),
    ("vscode-insiders", "\u{ec2a}"),
    ("wand", "\u{ebcf}"),
    ("warning", "\u{ea6c}"),
    ("watch", "\u{eb7c}"),
    ("whitespace", "\u{eb7d}"),
    ("whole-word", "\u{eb7e}"),
    ("window", "\u{eb7f}"),
    ("word-wrap", "\u{eb80}"),
    ("workspace-trusted", "\u{ebc1}"),
    ("workspace-unknown", "\u{ebc3}"),
    ("workspace-untrusted", "\u{ebc2}"),
    ("wrench", "\u{eb65}"),
    ("wrench-subaction", "\u{eb65}"),
    ("x", "\u{ea76}"),
    ("zap", "\u{ea86}"),
    ("zoom-in", "\u{eb81}"),
    ("zoom-out", "\u{eb82}"),
];

fn lookup_glyph(name: &str) -> Option<&'static str> {
    CODICON_GLYPHS
        .binary_search_by(|entry| entry.0.cmp(name))
        .ok()
        .map(|index| CODICON_GLYPHS[index].1)
}

fn bare_icon_name(name: &str) -> &str {
    let trimmed = name.trim();
    let body = trimmed
        .strip_prefix("$(")
        .and_then(|inner| inner.strip_suffix(')'))
        .unwrap_or(trimmed)
        .trim();
    body.strip_prefix("codicon-").unwrap_or(body)
}

/// The bare icon id from `$(id)`, `codicon-id`, or `id`.
pub(super) fn icon_lookup_name(name: &str) -> &str {
    bare_icon_name(name)
}

/// Whether a manifest/API icon value names a glyph rather than a file path.
pub(super) fn is_named_icon(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with("$(") || trimmed.starts_with("codicon-")
}

/// Resolve a codicon name to its UTF-8 glyph.
///
/// Accepts `filter`, `$(filter)`, or `codicon-filter` (trimmed). Matches
/// case-sensitively first, then falls back to the ASCII-lowercased name.
pub(super) fn glyph_for_name(name: &str) -> Option<&'static str> {
    let bare = bare_icon_name(name);
    if let Some(glyph) = lookup_glyph(bare) {
        return Some(glyph);
    }
    if !bare.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let lower = bare.to_ascii_lowercase();
    let lower_bare = lower.strip_prefix("codicon-").unwrap_or(&lower);
    lookup_glyph(lower_bare)
}

/// A registered glyph from an extension's `contributes.icons` font.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CustomIcon {
    pub(super) family: String,
    pub(super) glyph: String,
}

pub(super) type CustomIconMap = HashMap<String, HashMap<String, CustomIcon>>;

/// Render a custom icon glyph. The inline family overrides `.codicon`'s
/// font-family while keeping its sizing/centering classes.
pub(super) fn custom_icon(custom: &CustomIcon) -> Div {
    div()
        .class("codicon")
        .font_family(custom.family.as_str())
        .child(custom.glyph.clone())
}

fn lookup_custom_icon<'a>(
    map: &'a CustomIconMap,
    extension: Option<&str>,
    icon: &str,
) -> Option<&'a CustomIcon> {
    let name = icon_lookup_name(icon);
    if name.is_empty() {
        return None;
    }
    if let Some(ext) = extension {
        if let Some(icons) = map.get(ext) {
            if let Some(custom) = icons.get(name) {
                return Some(custom);
            }
        }
        if let Some((_, icons)) = map
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(ext))
        {
            if let Some(custom) = icons.get(name) {
                return Some(custom);
            }
        }
    }
    map.values().find_map(|icons| icons.get(name))
}

/// Resolve a contributed icon name: custom extension icon first (scoped to
/// the contributing extension when known), then a built-in codicon.
pub(super) fn extension_named_icon(
    map: &CustomIconMap,
    extension: Option<&str>,
    icon: &str,
) -> Option<Div> {
    if let Some(custom) = lookup_custom_icon(map, extension, icon) {
        return Some(custom_icon(custom));
    }
    glyph_for_name(icon).map(|glyph| self::icon(glyph))
}

/// Decode a manifest `fontCharacter` value: a literal character or a CSS/JS
/// style escape such as `\f101`, `\uE900`, `U+E900`, or `0xE900`.
pub(super) fn decode_font_character(raw: &str) -> Option<char> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let escaped = trimmed.starts_with('\\');
    let body = trimmed.trim_start_matches('\\');
    let looks_hex = escaped
        || body.len() > 1
        || body.starts_with("0x")
        || body.starts_with("0X")
        || body.starts_with("U+")
        || body.starts_with("u+");
    if looks_hex {
        let mut hex = body;
        if let Some(rest) = hex.strip_prefix("0x").or_else(|| hex.strip_prefix("0X")) {
            hex = rest;
        } else if let Some(rest) = hex
            .strip_prefix("U+")
            .or_else(|| hex.strip_prefix("u+"))
        {
            hex = rest;
        } else if let Some(rest) = hex.strip_prefix('u').or_else(|| hex.strip_prefix('U')) {
            hex = rest
                .strip_prefix('{')
                .and_then(|value| value.strip_suffix('}'))
                .unwrap_or(rest);
        } else if let Some(rest) = hex.strip_prefix('x').or_else(|| hex.strip_prefix('X')) {
            hex = rest;
        }
        if !hex.is_empty()
            && hex.len() <= 6
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            if let Ok(value) = u32::from_str_radix(hex, 16) {
                if let Some(ch) = char::from_u32(value) {
                    return Some(ch);
                }
            }
        }
    }
    let mut chars = trimmed.chars();
    let ch = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some(ch)
}

const MAX_CUSTOM_FONT_BYTES: u64 = 2 * 1024 * 1024;
const MAX_CUSTOM_FONT_TOTAL_BYTES: usize = 8 * 1024 * 1024;
/// BlenderUI keeps 64 faces globally (the app registers 4 bundled faces).
const MAX_CUSTOM_FONTS: usize = 24;

#[derive(Default)]
struct CustomFontRegistry {
    by_path: HashMap<PathBuf, Option<String>>,
    faces: usize,
    bytes: usize,
}

static CUSTOM_FONTS: LazyLock<Mutex<CustomFontRegistry>> =
    LazyLock::new(|| Mutex::new(CustomFontRegistry::default()));

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Register an extension icon font once per process and return the family
/// name to use with `.font_family(...)`. BUI copies the bytes and rejects
/// WOFF2; limits keep untrusted manifests bounded.
pub(super) fn register_custom_font(path: &Path) -> Option<String> {
    let key = std::fs::canonicalize(path).ok()?;
    let mut registry = CUSTOM_FONTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = registry.by_path.get(&key) {
        return cached.clone();
    }
    let registered = (|| {
        if registry.faces >= MAX_CUSTOM_FONTS {
            return None;
        }
        let metadata = std::fs::metadata(&key).ok()?;
        if !metadata.is_file() {
            return None;
        }
        let size = metadata.len();
        if size == 0 || size > MAX_CUSTOM_FONT_BYTES {
            return None;
        }
        if registry.bytes.saturating_add(size as usize) > MAX_CUSTOM_FONT_TOTAL_BYTES {
            return None;
        }
        let file = std::fs::File::open(&key).ok()?;
        let mut reader = file.take(MAX_CUSTOM_FONT_BYTES + 1);
        let mut bytes = Vec::with_capacity(size as usize);
        reader.read_to_end(&mut bytes).ok()?;
        if bytes.is_empty() || bytes.len() as u64 > MAX_CUSTOM_FONT_BYTES {
            return None;
        }
        if bytes.starts_with(b"wOF2") {
            return None;
        }
        let family = format!(
            "bucode-ext-icon-{:016x}",
            fnv1a64(key.to_string_lossy().as_bytes())
        );
        if !blenderui::add_font(&family, false, false, &bytes) {
            return None;
        }
        registry.faces += 1;
        registry.bytes = registry.bytes.saturating_add(bytes.len());
        Some(family)
    })();
    registry.by_path.insert(key, registered.clone());
    registered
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
    fn custom_font_character_decoding_handles_manifest_escapes() {
        assert_eq!(decode_font_character("D"), Some('D'));
        assert_eq!(decode_font_character("H"), Some('H'));
        assert_eq!(decode_font_character("\\f101"), Some('\u{f101}'));
        assert_eq!(decode_font_character("\\uE900"), Some('\u{e900}'));
        assert_eq!(decode_font_character("0xE900"), Some('\u{e900}'));
        assert_eq!(decode_font_character("U+E900"), Some('\u{e900}'));
        assert_eq!(decode_font_character("\\u{1F600}"), Some('\u{1f600}'));
        assert_eq!(decode_font_character(""), None);
        assert_eq!(decode_font_character("  "), None);
    }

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
