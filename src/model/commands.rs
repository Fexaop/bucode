//! Command registry. Every user-visible action goes through a command id so
//! keybindings, menus and the command palette execute the same code.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandGroup {
    File,
    Edit,
    Selection,
    View,
    Go,
    Run,
    Terminal,
    Explorer,
    Extensions,
    Preferences,
    Workspaces,
    Help,
}

#[derive(Clone, Copy, Debug)]
pub struct Command {
    pub id: &'static str,
    pub title: &'static str,
    pub group: CommandGroup,
    pub keybinding: Option<&'static str>,
}

/// Display label like VS Code's "File: Save".
impl Command {
    pub fn palette_label(&self) -> String {
        let cat = match self.group {
            CommandGroup::File => "File",
            CommandGroup::Edit => "Edit",
            CommandGroup::Selection => "Selection",
            CommandGroup::View => "View",
            CommandGroup::Go => "Go",
            CommandGroup::Run => "Run",
            CommandGroup::Terminal => "Terminal",
            CommandGroup::Explorer => "Explorer",
            CommandGroup::Extensions => "Extensions",
            CommandGroup::Preferences => "Preferences",
            CommandGroup::Workspaces => "Workspaces",
            CommandGroup::Help => "Help",
        };
        format!("{cat}: {}", self.title)
    }

    /// Menu bar group this command belongs to. Most commands match their
    /// palette group; Workspaces actions live under the File menu in VS Code.
    pub fn menu_group(&self) -> CommandGroup {
        match self.id {
            "workbench.action.closeFolder" => CommandGroup::File,
            _ => self.group,
        }
    }

    /// Label shown in titlebar menus (VS Code overrides some palette titles
    /// per menu, e.g. File > Close Folder for Close Workspace).
    pub fn menu_title(&self) -> &'static str {
        match self.id {
            "workbench.action.closeFolder" => "Close Folder",
            _ => self.title,
        }
    }
}

pub const COMMANDS: &[Command] = &[
    Command {
        id: "file.new",
        title: "New Text File",
        group: CommandGroup::File,
        keybinding: Some("Ctrl+N"),
    },
    Command {
        id: "file.open_file",
        title: "Open File...",
        group: CommandGroup::File,
        keybinding: Some("Ctrl+O"),
    },
    Command {
        id: "file.open_folder",
        title: "Open Folder...",
        group: CommandGroup::File,
        keybinding: None,
    },
    Command {
        id: "file.save",
        title: "Save",
        group: CommandGroup::File,
        keybinding: Some("Ctrl+S"),
    },
    Command {
        id: "file.save_as",
        title: "Save As...",
        group: CommandGroup::File,
        keybinding: Some("Ctrl+Shift+S"),
    },
    Command {
        id: "file.save_all",
        title: "Save All",
        group: CommandGroup::File,
        keybinding: Some("Ctrl+K S"),
    },
    Command {
        id: "file.revert",
        title: "Revert File",
        group: CommandGroup::File,
        keybinding: None,
    },
    Command {
        id: "file.close_editor",
        title: "Close Editor",
        group: CommandGroup::File,
        keybinding: Some("Ctrl+W"),
    },
    Command {
        id: "file.close_all",
        title: "Close All Editors",
        group: CommandGroup::File,
        keybinding: None,
    },
    Command {
        id: "file.close_saved",
        title: "Close Saved Editors",
        group: CommandGroup::File,
        keybinding: None,
    },
    Command {
        id: "file.close_others",
        title: "Close Other Editors",
        group: CommandGroup::File,
        keybinding: None,
    },
    Command {
        id: "file.close_to_right",
        title: "Close Editors to the Right",
        group: CommandGroup::File,
        keybinding: None,
    },
    Command {
        id: "file.reopen_closed_editor",
        title: "Reopen Closed Editor",
        group: CommandGroup::File,
        keybinding: Some("Ctrl+Shift+T"),
    },
    Command {
        id: "workbench.action.toggleAutoSave",
        title: "Toggle Auto Save",
        group: CommandGroup::File,
        keybinding: None,
    },
    Command {
        id: "workbench.action.closeFolder",
        title: "Close Workspace",
        group: CommandGroup::Workspaces,
        keybinding: Some("Ctrl+K F"),
    },
    Command {
        id: "explorer.new_file",
        title: "New File...",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.new_folder",
        title: "New Folder...",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.rename",
        title: "Rename...",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.delete",
        title: "Delete",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.refresh",
        title: "Refresh Explorer",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.collapse_folders",
        title: "Collapse Folders in Explorer",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.reveal_active_file",
        title: "Reveal Active File in Explorer",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.copy_path",
        title: "Copy Path",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.copy_relative_path",
        title: "Copy Relative Path",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "view.next_editor",
        title: "Next Editor",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Tab"),
    },
    Command {
        id: "view.prev_editor",
        title: "Previous Editor",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+Tab"),
    },
    Command {
        id: "view.split_editor",
        title: "Split Editor Right",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+\\"),
    },
    Command {
        id: "view.split_editor_down",
        title: "Split Editor Down",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+\\"),
    },
    Command {
        id: "view.close_editor_group",
        title: "Close Editor Group",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K W"),
    },
    Command {
        id: "edit.undo",
        title: "Undo",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Z"),
    },
    Command {
        id: "edit.redo",
        title: "Redo",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Y"),
    },
    Command {
        id: "edit.cut",
        title: "Cut",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+X"),
    },
    Command {
        id: "edit.copy",
        title: "Copy",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+C"),
    },
    Command {
        id: "edit.paste",
        title: "Paste",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+V"),
    },
    Command {
        id: "edit.find",
        title: "Find",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+F"),
    },
    Command {
        id: "editor.action.nextMatchFindAction",
        title: "Find Next",
        group: CommandGroup::Edit,
        keybinding: Some("F3"),
    },
    Command {
        id: "editor.action.previousMatchFindAction",
        title: "Find Previous",
        group: CommandGroup::Edit,
        keybinding: Some("Shift+F3"),
    },
    Command {
        id: "editor.completion",
        title: "Trigger Suggest",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Space"),
    },
    Command {
        id: "editor.action.inlineSuggest.trigger",
        title: "Trigger Inline Suggestion",
        group: CommandGroup::Edit,
        keybinding: Some("Alt+\\"),
    },
    Command {
        id: "editor.hover",
        title: "Show Hover",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+K Ctrl+I"),
    },
    Command {
        id: "editor.signature_help",
        title: "Trigger Parameter Hints",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Shift+Space"),
    },
    Command {
        id: "editor.format",
        title: "Format Document",
        group: CommandGroup::Edit,
        keybinding: Some("Shift+Alt+F"),
    },
    Command {
        id: "editor.format_selection",
        title: "Format Selection",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+K Ctrl+F"),
    },
    Command {
        id: "editor.rename",
        title: "Rename Symbol",
        group: CommandGroup::Edit,
        keybinding: Some("F2"),
    },
    Command {
        id: "editor.references",
        title: "Find All References",
        group: CommandGroup::Edit,
        keybinding: Some("Shift+F12"),
    },
    Command {
        id: "editor.code_action",
        title: "Quick Fix...",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+."),
    },
    Command {
        id: "editor.toggle_fold",
        title: "Toggle Fold",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+L"),
    },
    Command {
        id: "editor.fold_all",
        title: "Fold All",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+0"),
    },
    Command {
        id: "editor.unfold_all",
        title: "Unfold All",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+J"),
    },
    Command {
        id: "editor.action.insertCursorAbove",
        title: "Add Cursor Above",
        group: CommandGroup::Selection,
        keybinding: Some("Shift+Alt+Up"),
    },
    Command {
        id: "editor.action.insertCursorBelow",
        title: "Add Cursor Below",
        group: CommandGroup::Selection,
        keybinding: Some("Shift+Alt+Down"),
    },
    Command {
        id: "edit.replace",
        title: "Replace",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+H"),
    },
    Command {
        id: "edit.toggle_comment",
        title: "Toggle Line Comment",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+/"),
    },
    Command {
        id: "editor.action.addCommentLine",
        title: "Add Line Comment",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+K Ctrl+C"),
    },
    Command {
        id: "editor.action.removeCommentLine",
        title: "Remove Line Comment",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+K Ctrl+U"),
    },
    Command {
        id: "edit.toggle_block_comment",
        title: "Toggle Block Comment",
        group: CommandGroup::Edit,
        keybinding: Some("Shift+Alt+A"),
    },
    Command {
        id: "edit.delete_line",
        title: "Delete Line",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Shift+K"),
    },
    Command {
        id: "edit.insert_line_above",
        title: "Insert Line Above",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Shift+Enter"),
    },
    Command {
        id: "edit.insert_line_below",
        title: "Insert Line Below",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Enter"),
    },
    Command {
        id: "edit.indent_lines",
        title: "Indent Line",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+]"),
    },
    Command {
        id: "edit.outdent_lines",
        title: "Outdent Line",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+["),
    },
    Command {
        id: "edit.move_line_up",
        title: "Move Line Up",
        group: CommandGroup::Edit,
        keybinding: Some("Alt+Up"),
    },
    Command {
        id: "edit.move_line_down",
        title: "Move Line Down",
        group: CommandGroup::Edit,
        keybinding: Some("Alt+Down"),
    },
    Command {
        id: "edit.copy_line_up",
        title: "Copy Line Up",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Shift+Alt+Up"),
    },
    Command {
        id: "edit.copy_line_down",
        title: "Copy Line Down",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+Shift+Alt+Down"),
    },
    Command {
        id: "edit.duplicate_selection",
        title: "Duplicate Selection",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.transpose",
        title: "Transpose Characters around the Cursor",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.delete_all_left",
        title: "Delete All Left",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.delete_all_right",
        title: "Delete All Right",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.delete_duplicate_lines",
        title: "Delete Duplicate Lines",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.sort_lines_ascending",
        title: "Sort Lines Ascending",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.sort_lines_descending",
        title: "Sort Lines Descending",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.join_lines",
        title: "Join Lines",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.reverse_lines",
        title: "Reverse Lines",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.trim_trailing_whitespace",
        title: "Trim Trailing Whitespace",
        group: CommandGroup::Edit,
        keybinding: Some("Ctrl+K Ctrl+X"),
    },
    Command {
        id: "edit.transform_to_uppercase",
        title: "Transform to Uppercase",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.transform_to_lowercase",
        title: "Transform to Lowercase",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.transform_to_title_case",
        title: "Transform to Title Case",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.transform_to_snake_case",
        title: "Transform to Snake Case",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.transform_to_kebab_case",
        title: "Transform to Kebab Case",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.transform_to_camel_case",
        title: "Transform to Camel Case",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.transform_to_pascal_case",
        title: "Transform to Pascal Case",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "selection.select_all",
        title: "Select All",
        group: CommandGroup::Selection,
        keybinding: Some("Ctrl+A"),
    },
    Command {
        id: "editor.action.addSelectionToNextFindMatch",
        title: "Add Selection To Next Find Match",
        group: CommandGroup::Selection,
        keybinding: Some("Ctrl+D"),
    },
    Command {
        id: "editor.action.addSelectionToPreviousFindMatch",
        title: "Add Selection To Previous Find Match",
        group: CommandGroup::Selection,
        keybinding: None,
    },
    Command {
        id: "editor.action.moveSelectionToNextFindMatch",
        title: "Move Last Selection To Next Find Match",
        group: CommandGroup::Selection,
        keybinding: Some("Ctrl+K Ctrl+D"),
    },
    Command {
        id: "editor.action.moveSelectionToPreviousFindMatch",
        title: "Move Last Selection To Previous Find Match",
        group: CommandGroup::Selection,
        keybinding: None,
    },
    Command {
        id: "editor.action.focusNextCursor",
        title: "Focus Next Cursor",
        group: CommandGroup::Selection,
        keybinding: None,
    },
    Command {
        id: "editor.action.focusPreviousCursor",
        title: "Focus Previous Cursor",
        group: CommandGroup::Selection,
        keybinding: None,
    },
    Command {
        id: "editor.action.addCursorsToBottom",
        title: "Add Cursors to Bottom",
        group: CommandGroup::Selection,
        keybinding: None,
    },
    Command {
        id: "editor.action.addCursorsToTop",
        title: "Add Cursors to Top",
        group: CommandGroup::Selection,
        keybinding: None,
    },
    Command {
        id: "editor.action.selectHighlights",
        title: "Select All Occurrences of Find Match",
        group: CommandGroup::Selection,
        keybinding: Some("Ctrl+Shift+L"),
    },
    Command {
        id: "editor.action.insertCursorAtEndOfEachLineSelected",
        title: "Add Cursors to Line Ends",
        group: CommandGroup::Selection,
        keybinding: Some("Shift+Alt+I"),
    },
    Command {
        id: "cursorUndo",
        title: "Cursor Undo",
        group: CommandGroup::Selection,
        keybinding: Some("Ctrl+U"),
    },
    Command {
        id: "cursorRedo",
        title: "Cursor Redo",
        group: CommandGroup::Selection,
        keybinding: None,
    },
    Command {
        id: "expandLineSelection",
        title: "Expand Line Selection",
        group: CommandGroup::Selection,
        keybinding: Some("Ctrl+L"),
    },
    Command {
        id: "editor.expand_selection_range",
        title: "Expand Selection",
        group: CommandGroup::Selection,
        keybinding: Some("Shift+Alt+Right"),
    },
    Command {
        id: "editor.shrink_selection_range",
        title: "Shrink Selection",
        group: CommandGroup::Selection,
        keybinding: Some("Shift+Alt+Left"),
    },
    Command {
        id: "view.command_palette",
        title: "Show All Commands",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+P"),
    },
    Command {
        id: "view.quick_open",
        title: "Go to File...",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+P"),
    },
    Command {
        id: "view.toggle_sidebar",
        title: "Toggle Side Bar",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+B"),
    },
    Command {
        id: "breadcrumbs.toggle",
        title: "Toggle Breadcrumbs",
        group: CommandGroup::View,
        keybinding: None,
    },
    Command {
        id: "editor.action.toggleWordWrap",
        title: "Toggle Word Wrap",
        group: CommandGroup::View,
        keybinding: Some("Alt+Z"),
    },
    Command {
        id: "editor.action.toggleMinimap",
        title: "Toggle Minimap",
        group: CommandGroup::View,
        keybinding: None,
    },
    Command {
        id: "workbench.action.toggleMenuBar",
        title: "Toggle Menu Bar",
        group: CommandGroup::View,
        keybinding: None,
    },
    Command {
        id: "workbench.action.toggleActivityBarVisibility",
        title: "Toggle Activity Bar Visibility",
        group: CommandGroup::View,
        keybinding: None,
    },
    Command {
        id: "workbench.action.toggleStatusbarVisibility",
        title: "Toggle Status Bar Visibility",
        group: CommandGroup::View,
        keybinding: None,
    },
    Command {
        id: "view.explorer",
        title: "Show Explorer",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+E"),
    },
    Command {
        id: "view.search",
        title: "Show Search",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+F"),
    },
    Command {
        id: "view.source_control",
        title: "Show Source Control",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+G"),
    },
    Command {
        id: "view.extensions",
        title: "Show Extensions",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+X"),
    },
    Command {
        id: "editor.action.marker.nextInFiles",
        title: "Go to Next Problem in Files (Error, Warning, Info, Hint)",
        group: CommandGroup::Go,
        keybinding: Some("F8"),
    },
    Command {
        id: "editor.action.marker.prevInFiles",
        title: "Go to Previous Problem in Files (Error, Warning, Info, Hint)",
        group: CommandGroup::Go,
        keybinding: Some("Shift+F8"),
    },
    Command {
        id: "go.back",
        title: "Go Back",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "go.forward",
        title: "Go Forward",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "go.definition",
        title: "Go to Definition",
        group: CommandGroup::Go,
        keybinding: Some("F12"),
    },
    Command {
        id: "go.symbol",
        title: "Go to Symbol in Editor...",
        group: CommandGroup::Go,
        keybinding: Some("Ctrl+Shift+O"),
    },
    Command {
        id: "go.workspace_symbol",
        title: "Go to Symbol in Workspace...",
        group: CommandGroup::Go,
        keybinding: Some("Ctrl+T"),
    },
    Command {
        id: "go.to_line",
        title: "Go to Line/Column...",
        group: CommandGroup::Go,
        keybinding: Some("Ctrl+G"),
    },
    Command {
        id: "editor.action.jumpToBracket",
        title: "Go to Bracket",
        group: CommandGroup::Go,
        keybinding: Some("Ctrl+Shift+\\"),
    },
    Command {
        id: "editor.action.selectToBracket",
        title: "Select to Bracket",
        group: CommandGroup::Selection,
        keybinding: None,
    },
    Command {
        id: "go.line_start",
        title: "Go to Beginning of Line",
        group: CommandGroup::Go,
        keybinding: Some("Home"),
    },
    Command {
        id: "go.line_end",
        title: "Go to End of Line",
        group: CommandGroup::Go,
        keybinding: Some("End"),
    },
    Command {
        id: "run.start",
        title: "Start Debugging",
        group: CommandGroup::Run,
        keybinding: Some("F5"),
    },
    Command {
        id: "debug.open",
        title: "Show Run and Debug",
        group: CommandGroup::Run,
        keybinding: Some("Ctrl+Shift+D"),
    },
    Command {
        id: "debug.select_configuration",
        title: "Select Debug Configuration",
        group: CommandGroup::Run,
        keybinding: None,
    },
    Command {
        id: "debug.add_watch",
        title: "Add Watch Expression",
        group: CommandGroup::Run,
        keybinding: None,
    },
    Command {
        id: "debug.open_launch",
        title: "Open launch.json",
        group: CommandGroup::Run,
        keybinding: None,
    },
    Command {
        id: "debug.create_launch",
        title: "Create launch.json",
        group: CommandGroup::Run,
        keybinding: None,
    },
    Command {
        id: "debug.add_inline_breakpoint",
        title: "Add Inline Breakpoint",
        group: CommandGroup::Run,
        keybinding: None,
    },
    Command {
        id: "debug.remove_all_breakpoints",
        title: "Remove All Breakpoints",
        group: CommandGroup::Run,
        keybinding: None,
    },
    Command {
        id: "run.run_without_debugging",
        title: "Run Without Debugging",
        group: CommandGroup::Run,
        keybinding: Some("Ctrl+F5"),
    },
    Command {
        id: "run.stop",
        title: "Stop",
        group: CommandGroup::Run,
        keybinding: Some("Shift+F5"),
    },
    Command {
        id: "run.restart",
        title: "Restart Debugging",
        group: CommandGroup::Run,
        keybinding: Some("Ctrl+Shift+F5"),
    },
    Command {
        id: "debug.toggle_breakpoint",
        title: "Toggle Breakpoint",
        group: CommandGroup::Run,
        keybinding: Some("F9"),
    },
    Command {
        id: "debug.step_over",
        title: "Step Over",
        group: CommandGroup::Run,
        keybinding: Some("F10"),
    },
    Command {
        id: "debug.step_into",
        title: "Step Into",
        group: CommandGroup::Run,
        keybinding: Some("F11"),
    },
    Command {
        id: "debug.step_out",
        title: "Step Out",
        group: CommandGroup::Run,
        keybinding: Some("Shift+F11"),
    },
    Command {
        id: "debug.pause",
        title: "Pause",
        group: CommandGroup::Run,
        keybinding: Some("F6"),
    },
    Command {
        id: "extensions.install_vsix",
        title: "Install from VSIX...",
        group: CommandGroup::Extensions,
        keybinding: None,
    },
    Command {
        id: "preferences.open_settings",
        title: "Open Settings (JSON)",
        group: CommandGroup::Preferences,
        keybinding: Some("Ctrl+,"),
    },
    Command {
        id: "preferences.open_settings_ui",
        title: "Settings",
        group: CommandGroup::Preferences,
        keybinding: Some("Ctrl+Alt+,"),
    },
    Command {
        id: "preferences.open_workspace_settings",
        title: "Open Workspace Settings (.bucode/settings.json)",
        group: CommandGroup::Preferences,
        keybinding: None,
    },
    Command {
        id: "preferences.open_keybindings",
        title: "Open Keyboard Shortcuts (JSON)",
        group: CommandGroup::Preferences,
        keybinding: None,
    },
    Command {
        id: "preferences.color_theme",
        title: "Color Theme",
        group: CommandGroup::Preferences,
        keybinding: Some("Ctrl+K Ctrl+T"),
    },
    Command {
        id: "preferences.icon_theme",
        title: "File Icon Theme",
        group: CommandGroup::Preferences,
        keybinding: Some("Ctrl+K Ctrl+M"),
    },
    Command {
        id: "workbench.action.toggleMaximizedPanel",
        title: "Toggle Maximized Panel",
        group: CommandGroup::View,
        keybinding: None,
    },
    Command {
        id: "workbench.action.toggleZenMode",
        title: "Toggle Zen Mode",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Z"),
    },
    Command {
        id: "view.toggle_panel",
        title: "Toggle Panel",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+J"),
    },
    Command {
        id: "view.problems",
        title: "Problems",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+M"),
    },
    Command {
        id: "view.output",
        title: "Show Output",
        group: CommandGroup::View,
        keybinding: None,
    },
    Command {
        id: "view.debug_console",
        title: "Show Debug Console",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+Y"),
    },
    Command {
        id: "view.chat",
        title: "Show Chat",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Alt+I"),
    },
    Command {
        id: "view.toggle_chat_sidebar",
        title: "Toggle Secondary Side Bar",
        group: CommandGroup::View,
        keybinding: None,
    },
    Command {
        id: "terminal.toggle",
        title: "Toggle Terminal",
        group: CommandGroup::Terminal,
        keybinding: Some("Ctrl+`"),
    },
    Command {
        id: "terminal.new",
        title: "Create New Terminal",
        group: CommandGroup::Terminal,
        keybinding: Some("Ctrl+Shift+`"),
    },
    Command {
        id: "help.about",
        title: "About bucode",
        group: CommandGroup::Help,
        keybinding: None,
    },
];

pub fn find(id: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_ids_are_unique() {
        let mut ids: Vec<&str> = COMMANDS.iter().map(|c| c.id).collect();
        ids.sort();
        let n = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), n);
    }

    #[test]
    fn palette_label_has_category() {
        let c = find("file.save").unwrap();
        assert_eq!(c.palette_label(), "File: Save");
    }

    #[test]
    fn close_folder_uses_workspaces_palette_label_and_file_menu() {
        let c = find("workbench.action.closeFolder").unwrap();
        assert_eq!(c.palette_label(), "Workspaces: Close Workspace");
        assert_eq!(c.menu_title(), "Close Folder");
        assert_eq!(c.menu_group(), CommandGroup::File);
        assert_eq!(c.keybinding, Some("Ctrl+K F"));
    }
}
