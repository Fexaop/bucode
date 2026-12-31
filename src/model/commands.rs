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
    SourceControl,
    Extensions,
    Preferences,
    Workspaces,
    Diff,
    Merge,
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
            CommandGroup::SourceControl => "Git",
            CommandGroup::Extensions => "Extensions",
            CommandGroup::Preferences => "Preferences",
            CommandGroup::Workspaces => "Workspaces",
            CommandGroup::Diff => "Diff",
            CommandGroup::Merge => "Merge",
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

    /// Whether this command is listed in the menu bar. Palette-only commands
    /// such as Reopen Editor With are excluded, matching VS Code's menu
    /// registrations.
    pub fn in_menu_bar(&self) -> bool {
        !matches!(self.id, "file.reopen_with")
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
        id: "file.duplicate",
        title: "Duplicate...",
        group: CommandGroup::File,
        keybinding: None,
    },
    Command {
        id: "file.rename",
        title: "Rename...",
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
        id: "file.reopen_with",
        title: "Reopen Editor With...",
        group: CommandGroup::View,
        keybinding: None,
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
        id: "explorer.open_to_side",
        title: "Open to the Side",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.reveal_in_os",
        title: "Open Containing Folder",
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
        id: "explorer.cut",
        title: "Cut",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.copy",
        title: "Copy",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.paste",
        title: "Paste",
        group: CommandGroup::Explorer,
        keybinding: None,
    },
    Command {
        id: "explorer.cancel_cut",
        title: "Cancel Cut",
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
        id: "view.move_editor_to_next_group",
        title: "Move Editor into Next Group",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Alt+Right"),
    },
    Command {
        id: "view.move_editor_to_previous_group",
        title: "Move Editor into Previous Group",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Alt+Left"),
    },
    Command {
        id: "view.move_editor_to_new_group",
        title: "Move Editor into New Group",
        group: CommandGroup::View,
        keybinding: None,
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
        id: "editor.showCallHierarchy",
        title: "Show Call Hierarchy",
        group: CommandGroup::Go,
        keybinding: Some("Shift+Alt+H"),
    },
    Command {
        id: "editor.showIncomingCalls",
        title: "Show Incoming Calls",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "editor.showOutgoingCalls",
        title: "Show Outgoing Calls",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "editor.showTypeHierarchy",
        title: "Show Type Hierarchy",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "editor.showSupertypes",
        title: "Show Supertypes",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "editor.showSubtypes",
        title: "Show Subtypes",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "editor.toggle_fold",
        title: "Toggle Fold",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+L"),
    },
    Command {
        id: "editor.fold",
        title: "Fold",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+["),
    },
    Command {
        id: "editor.unfold",
        title: "Unfold",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+]"),
    },
    Command {
        id: "editor.fold_recursively",
        title: "Fold Recursively",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+["),
    },
    Command {
        id: "editor.unfold_recursively",
        title: "Unfold Recursively",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+]"),
    },
    Command {
        id: "editor.toggle_fold_recursively",
        title: "Toggle Fold Recursively",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+Shift+L"),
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
        id: "editor.fold_all_except",
        title: "Fold All Except Selected",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+-"),
    },
    Command {
        id: "editor.unfold_all_except",
        title: "Unfold All Except Selected",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+="),
    },
    Command {
        id: "editor.fold_level_1",
        title: "Fold Level 1",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+1"),
    },
    Command {
        id: "editor.fold_level_2",
        title: "Fold Level 2",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+2"),
    },
    Command {
        id: "editor.fold_level_3",
        title: "Fold Level 3",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+3"),
    },
    Command {
        id: "editor.fold_level_4",
        title: "Fold Level 4",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+4"),
    },
    Command {
        id: "editor.fold_level_5",
        title: "Fold Level 5",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+5"),
    },
    Command {
        id: "editor.fold_level_6",
        title: "Fold Level 6",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+6"),
    },
    Command {
        id: "editor.fold_level_7",
        title: "Fold Level 7",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+7"),
    },
    Command {
        id: "editor.goto_parent_fold",
        title: "Go to Parent Fold",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "editor.goto_previous_fold",
        title: "Go to Previous Folding Range",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "editor.goto_next_fold",
        title: "Go to Next Folding Range",
        group: CommandGroup::Go,
        keybinding: None,
    },
    Command {
        id: "editor.create_manual_fold",
        title: "Create Folding Range from Selection",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+,"),
    },
    Command {
        id: "editor.remove_manual_folds",
        title: "Remove Manual Folding Ranges",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+."),
    },
    Command {
        id: "editor.fold_all_marker_regions",
        title: "Fold All Regions",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+8"),
    },
    Command {
        id: "editor.unfold_all_marker_regions",
        title: "Unfold All Regions",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+9"),
    },
    Command {
        id: "editor.fold_all_block_comments",
        title: "Fold All Block Comments",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+K Ctrl+/"),
    },
    Command {
        id: "editor.toggle_import_fold",
        title: "Toggle Import Fold",
        group: CommandGroup::View,
        keybinding: None,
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
        id: "edit.indent_using_spaces",
        title: "Indent Using Spaces",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.indent_using_tabs",
        title: "Indent Using Tabs",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.change_tab_display_size",
        title: "Change Tab Display Size",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.convert_indentation_to_spaces",
        title: "Convert Indentation to Spaces",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.convert_indentation_to_tabs",
        title: "Convert Indentation to Tabs",
        group: CommandGroup::Edit,
        keybinding: None,
    },
    Command {
        id: "edit.detect_indentation",
        title: "Detect Indentation",
        group: CommandGroup::Edit,
        keybinding: None,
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
        id: "view.replace",
        title: "Replace in Files",
        group: CommandGroup::View,
        keybinding: Some("Ctrl+Shift+H"),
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
        id: "debug.continue",
        title: "Continue",
        group: CommandGroup::Run,
        keybinding: Some("F5"),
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
        id: "preferences.open_keybindings_ui",
        title: "Open Keyboard Shortcuts",
        group: CommandGroup::Preferences,
        keybinding: Some("Ctrl+K Ctrl+S"),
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
        id: "git.refresh",
        title: "Refresh",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.fetch",
        title: "Fetch",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.pull",
        title: "Pull",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.push",
        title: "Push",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.stash",
        title: "Stash Changes",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.stash_apply",
        title: "Apply Stash...",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.stash_pop",
        title: "Pop Stash",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.stash_drop",
        title: "Drop Stash...",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.create_branch",
        title: "Create Branch...",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.checkout",
        title: "Checkout to Branch...",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.merge",
        title: "Merge Branch...",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.merge_abort",
        title: "Abort Merge",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.rebase",
        title: "Rebase Branch...",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.rebase_continue",
        title: "Continue Rebase",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.rebase_skip",
        title: "Skip Rebase Commit",
        group: CommandGroup::SourceControl,
        keybinding: None,
    },
    Command {
        id: "git.rebase_abort",
        title: "Abort Rebase",
        group: CommandGroup::SourceControl,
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
        id: "terminal.new_with_profile",
        title: "Create New Terminal (With Profile)",
        group: CommandGroup::Terminal,
        keybinding: None,
    },
    Command {
        id: "terminal.select_default_profile",
        title: "Select Default Profile",
        group: CommandGroup::Terminal,
        keybinding: None,
    },
    Command {
        id: "terminal.find",
        title: "Find",
        group: CommandGroup::Terminal,
        keybinding: None,
    },
    Command {
        id: "diff.compare_saved",
        title: "Compare Active File with Saved",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "diff.compare_clipboard",
        title: "Compare Active File with Clipboard",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "diff.next_hunk",
        title: "Next Difference",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "diff.prev_hunk",
        title: "Previous Difference",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "diff.accept_left",
        title: "Apply Left Change to Right",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "diff.accept_right",
        title: "Apply Right Change to Left",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "diff.swap_sides",
        title: "Swap Diff Sides",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "diff.toggle_inline",
        title: "Toggle Inline View",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "diff.close",
        title: "Close Diff Editor",
        group: CommandGroup::Diff,
        keybinding: None,
    },
    Command {
        id: "merge.next_conflict",
        title: "Go to Next Conflict",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.prev_conflict",
        title: "Go to Previous Conflict",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.accept_current",
        title: "Accept Current Change",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.accept_incoming",
        title: "Accept Incoming Change",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.accept_both",
        title: "Accept Both Changes",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.accept_base",
        title: "Accept Base",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.accept_all_current",
        title: "Accept All Current Changes",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.accept_all_incoming",
        title: "Accept All Incoming Changes",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.toggle_base",
        title: "Toggle Base Comparison",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.complete",
        title: "Complete Merge",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.save",
        title: "Save Merge Result",
        group: CommandGroup::Merge,
        keybinding: None,
    },
    Command {
        id: "merge.close",
        title: "Close Merge Editor",
        group: CommandGroup::Merge,
        keybinding: None,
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

/// Normalize VS Code built-in command ids (used by extension commands,
/// keybindings, menus, and contributed command references) to bucode's
/// internal dispatch ids. Non-alias ids pass through unchanged.
pub fn canonical_command_id(id: &str) -> &str {
    match id {
        // File and editor group
        "workbench.action.files.newUntitledFile" => "file.new",
        "workbench.action.files.openFile" | "workbench.action.files.openFileFolder" => {
            "file.open_file"
        }
        "workbench.action.files.openFolder"
        | "workbench.action.files.openFolderViaWorkspace" => "file.open_folder",
        "workbench.action.files.save" => "file.save",
        "workbench.action.files.saveAs" => "file.save_as",
        "workbench.action.files.saveAll" => "file.save_all",
        "workbench.action.files.revert" | "workbench.action.files.revertFile" => "file.revert",
        "workbench.files.action.duplicateActiveFile" => "file.duplicate",
        "workbench.files.action.renameActiveFile" => "file.rename",
        "workbench.action.closeActiveEditor" => "file.close_editor",
        "workbench.action.closeAllEditors" => "file.close_all",
        "workbench.action.closeSavedEditors" => "file.close_saved",
        "workbench.action.closeEditorsInOtherGroups" => "file.close_others",
        "workbench.action.closeEditorsToTheRight" => "file.close_to_right",
        "workbench.action.reopenClosedEditor" => "file.reopen_closed_editor",
        "workbench.action.reopenWithEditor" => "file.reopen_with",

        // Explorer
        "explorer.newFile" => "explorer.new_file",
        "explorer.newFolder" => "explorer.new_folder",
        "renameFile" => "explorer.rename",
        "deleteFile" => "explorer.delete",
        "workbench.files.action.refreshFilesExplorer" => "explorer.refresh",
        "workbench.files.action.collapseExplorerFolders" => "explorer.collapse_folders",
        "workbench.files.action.showActiveFileInExplorer" => "explorer.reveal_active_file",
        "explorer.openToSide" => "explorer.open_to_side",
        "revealFileInOS" | "workbench.action.files.revealActiveFileInWindows" => {
            "explorer.reveal_in_os"
        }
        "copyFilePath" => "explorer.copy_path",
        "copyRelativeFilePath" => "explorer.copy_relative_path",
        "filesExplorer.cut" => "explorer.cut",
        "filesExplorer.copy" => "explorer.copy",
        "filesExplorer.paste" => "explorer.paste",
        "filesExplorer.cancelCut" => "explorer.cancel_cut",

        // Workbench views, panels, preferences
        "workbench.action.showCommands" => "view.command_palette",
        "workbench.action.quickOpen" => "view.quick_open",
        "workbench.action.nextEditor" | "workbench.action.nextEditorInGroup" => "view.next_editor",
        "workbench.action.previousEditor" | "workbench.action.previousEditorInGroup" => {
            "view.prev_editor"
        }
        "workbench.action.splitEditor" => "view.split_editor",
        "workbench.action.splitEditorDown" | "workbench.action.splitEditorOrthogonal" => {
            "view.split_editor_down"
        }
        "workbench.action.closeActiveEditorGroup" | "workbench.action.closeAllGroups" => {
            "view.close_editor_group"
        }
        "workbench.action.moveEditorToNextGroup" => "view.move_editor_to_next_group",
        "workbench.action.moveEditorToPreviousGroup" => "view.move_editor_to_previous_group",
        "workbench.action.moveEditorToNewGroup" => "view.move_editor_to_new_group",
        "workbench.action.toggleSidebarVisibility" => "view.toggle_sidebar",
        "workbench.action.togglePanel" => "view.toggle_panel",
        "workbench.action.problems.focus" => "view.problems",
        "workbench.action.output.toggleOutput" => "view.output",
        "workbench.action.debug.console" | "workbench.debug.action.toggleRepl" => {
            "view.debug_console"
        }
        "workbench.action.chat.open" => "view.chat",
        "workbench.view.explorer" => "view.explorer",
        "workbench.view.search" | "workbench.action.findInFiles" => "view.search",
        "workbench.action.replaceInFiles" => "view.replace",
        "workbench.view.scm" => "view.source_control",
        "workbench.view.extensions" => "view.extensions",
        "workbench.view.debug" | "debug.openView" => "debug.open",
        "workbench.action.openSettings" => "preferences.open_settings_ui",
        "workbench.action.openGlobalSettings" => "preferences.open_settings_ui",
        "workbench.action.openSettingsJson" => "preferences.open_settings",
        "workbench.action.openWorkspaceSettings" => "preferences.open_workspace_settings",
        "workbench.action.openGlobalKeybindings" => "preferences.open_keybindings_ui",
        "workbench.action.openGlobalKeybindingsFile" => "preferences.open_keybindings",
        "workbench.action.selectTheme" => "preferences.color_theme",
        "workbench.action.selectIconTheme" => "preferences.icon_theme",
        "workbench.action.showAboutDialog" => "help.about",

        // Terminal
        "workbench.action.terminal.toggleTerminal" => "terminal.toggle",
        "workbench.action.terminal.new" => "terminal.new",
        "workbench.action.terminal.newWithProfile" => "terminal.new_with_profile",
        "workbench.action.terminal.selectDefaultShell" => "terminal.select_default_profile",
        "workbench.action.terminal.focusFind" => "terminal.find",

        // Diff and merge editors
        "workbench.files.action.compareWithSaved" => "diff.compare_saved",
        "workbench.files.action.compareWithClipboard" => "diff.compare_clipboard",
        "workbench.action.compareEditor.nextChange" => "diff.next_hunk",
        "workbench.action.compareEditor.previousChange" => "diff.prev_hunk",
        "workbench.action.compareEditor.swapSides" => "diff.swap_sides",
        "workbench.action.compareEditor.toggleInlineView"
        | "workbench.action.compareEditor.toggleInlineDiff" => "diff.toggle_inline",
        "merge-conflict.next" | "merge-conflict.nextConflict" => "merge.next_conflict",
        "merge-conflict.previous" | "merge-conflict.previousConflict" => "merge.prev_conflict",
        "merge-conflict.accept.current" | "merge-conflict.accept.currentChange" => {
            "merge.accept_current"
        }
        "merge-conflict.accept.incoming" | "merge-conflict.accept.incomingChange" => {
            "merge.accept_incoming"
        }
        "merge-conflict.accept.both" | "merge-conflict.accept.bothChanges" => "merge.accept_both",
        "merge-conflict.accept.base" => "merge.accept_base",
        "merge-conflict.accept.all-current" => "merge.accept_all_current",
        "merge-conflict.accept.all-incoming" => "merge.accept_all_incoming",
        "merge-conflict.compare" => "merge.toggle_base",
        "merge-conflict.complete" => "merge.complete",

        // Debug
        "workbench.action.debug.start" => "run.start",
        "workbench.action.debug.run" => "run.run_without_debugging",
        "workbench.action.debug.stop" => "run.stop",
        "workbench.action.debug.restart" => "run.restart",
        "workbench.action.debug.continue" => "debug.continue",
        "workbench.action.debug.pause" => "debug.pause",
        "workbench.action.debug.stepOver" => "debug.step_over",
        "workbench.action.debug.stepInto" => "debug.step_into",
        "workbench.action.debug.stepOut" => "debug.step_out",
        "workbench.action.debug.configure" => "debug.open_launch",
        "workbench.action.debug.selectandstart" => "debug.select_configuration",
        "debug.toggleBreakpoint" | "editor.debug.action.toggleBreakpoint" => {
            "debug.toggle_breakpoint"
        }
        "debug.removeAllBreakpoints" => "debug.remove_all_breakpoints",
        "editor.debug.action.conditionalBreakpoint" => "debug.add_inline_breakpoint",

        // Navigation and symbols
        "workbench.action.navigateBack" => "go.back",
        "workbench.action.navigateForward" => "go.forward",
        "editor.action.revealDefinition" | "editor.action.goToDeclaration" => "go.definition",
        "workbench.action.gotoSymbol" | "editor.action.quickOutline" => "go.symbol",
        "workbench.action.showAllSymbols" => "go.workspace_symbol",
        "workbench.action.gotoLine" | "editor.action.gotoLine" => "go.to_line",
        "editor.action.findReferences"
        | "editor.action.goToReferences"
        | "editor.action.referenceSearch.trigger" => "editor.references",
        "editor.action.quickFix" | "editor.action.codeAction" => "editor.code_action",
        "references-view.showCallHierarchy" | "editor.action.showCallHierarchy" => {
            "editor.showCallHierarchy"
        }
        "references-view.showIncomingCalls" => "editor.showIncomingCalls",
        "references-view.showOutgoingCalls" => "editor.showOutgoingCalls",
        "references-view.showTypeHierarchy" => "editor.showTypeHierarchy",
        "references-view.showSupertypes" => "editor.showSupertypes",
        "references-view.showSubtypes" => "editor.showSubtypes",
        "editor.action.rename" => "editor.rename",
        "editor.action.showHover" => "editor.hover",
        "editor.action.triggerSuggest" => "editor.completion",
        "editor.action.triggerParameterHints" => "editor.signature_help",
        "editor.action.inlineSuggest.trigger" => "editor.action.inlineSuggest.trigger",
        "editor.action.formatDocument" => "editor.format",
        "editor.action.formatSelection" => "editor.format_selection",
        "editor.action.marker.next" | "editor.action.marker.nextInFiles" => {
            "editor.action.marker.nextInFiles"
        }
        "editor.action.marker.prev" | "editor.action.marker.prevInFiles" => {
            "editor.action.marker.prevInFiles"
        }
        "editor.action.jumpToBracket" => "editor.action.jumpToBracket",
        "editor.action.selectToBracket" => "editor.action.selectToBracket",
        "editor.toggleFold" => "editor.toggle_fold",
        "editor.foldRecursively" => "editor.fold_recursively",
        "editor.unfoldRecursively" => "editor.unfold_recursively",
        "editor.toggleFoldRecursively" => "editor.toggle_fold_recursively",
        "editor.foldAll" => "editor.fold_all",
        "editor.unfoldAll" => "editor.unfold_all",
        "editor.foldAllExcept" => "editor.fold_all_except",
        "editor.unfoldAllExcept" => "editor.unfold_all_except",
        "editor.foldLevel1" => "editor.fold_level_1",
        "editor.foldLevel2" => "editor.fold_level_2",
        "editor.foldLevel3" => "editor.fold_level_3",
        "editor.foldLevel4" => "editor.fold_level_4",
        "editor.foldLevel5" => "editor.fold_level_5",
        "editor.foldLevel6" => "editor.fold_level_6",
        "editor.foldLevel7" => "editor.fold_level_7",
        "editor.gotoParentFold" => "editor.goto_parent_fold",
        "editor.gotoPreviousFold" => "editor.goto_previous_fold",
        "editor.gotoNextFold" => "editor.goto_next_fold",
        "editor.createFoldingRangeFromSelection" => "editor.create_manual_fold",
        "editor.removeManualFoldingRanges" => "editor.remove_manual_folds",
        "editor.foldAllMarkerRegions" => "editor.fold_all_marker_regions",
        "editor.unfoldAllMarkerRegions" => "editor.unfold_all_marker_regions",
        "editor.foldAllBlockComments" => "editor.fold_all_block_comments",
        "editor.toggleImportFold" => "editor.toggle_import_fold",

        // Find and replace
        "actions.find" => "edit.find",
        "editor.action.startFindReplaceAction" => "edit.replace",
        "editor.action.nextMatchFindAction" | "editor.action.nextSelectionMatchFindAction" => {
            "editor.action.nextMatchFindAction"
        }
        "editor.action.previousMatchFindAction"
        | "editor.action.previousSelectionMatchFindAction" => {
            "editor.action.previousMatchFindAction"
        }

        // Selection, comments, lines, clipboard, case
        "editor.action.smartSelect.expand" | "editor.action.smartSelect.grow" => {
            "editor.expand_selection_range"
        }
        "editor.action.smartSelect.shrink" => "editor.shrink_selection_range",
        "editor.action.commentLine" => "edit.toggle_comment",
        "editor.action.blockComment" => "edit.toggle_block_comment",
        "editor.action.clipboardCopyAction" => "edit.copy",
        "editor.action.clipboardCutAction" => "edit.cut",
        "editor.action.clipboardPasteAction" => "edit.paste",
        "editor.action.selectAll" => "selection.select_all",
        "editor.action.deleteLines" => "edit.delete_line",
        "editor.action.insertLineBefore" => "edit.insert_line_above",
        "editor.action.insertLineAfter" => "edit.insert_line_below",
        "editor.action.indentLines" => "edit.indent_lines",
        "editor.action.outdentLines" => "edit.outdent_lines",
        "editor.action.indentUsingSpaces" => "edit.indent_using_spaces",
        "editor.action.indentUsingTabs" => "edit.indent_using_tabs",
        "editor.action.changeTabDisplaySize" => "edit.change_tab_display_size",
        "editor.action.indentationToSpaces" => "edit.convert_indentation_to_spaces",
        "editor.action.indentationToTabs" => "edit.convert_indentation_to_tabs",
        "editor.action.detectIndentation" => "edit.detect_indentation",
        "editor.action.moveLinesUpAction" => "edit.move_line_up",
        "editor.action.moveLinesDownAction" => "edit.move_line_down",
        "editor.action.copyLinesUpAction" => "edit.copy_line_up",
        "editor.action.copyLinesDownAction" => "edit.copy_line_down",
        "editor.action.duplicateSelection" => "edit.duplicate_selection",
        "editor.action.transpose" => "edit.transpose",
        "deleteAllLeft" => "edit.delete_all_left",
        "deleteAllRight" => "edit.delete_all_right",
        "editor.action.removeDuplicateLines" => "edit.delete_duplicate_lines",
        "editor.action.sortLinesAscending" => "edit.sort_lines_ascending",
        "editor.action.sortLinesDescending" => "edit.sort_lines_descending",
        "editor.action.joinLines" => "edit.join_lines",
        "editor.action.reverseLines" => "edit.reverse_lines",
        "editor.action.trimTrailingWhitespace" => "edit.trim_trailing_whitespace",
        "editor.action.transformToUppercase" => "edit.transform_to_uppercase",
        "editor.action.transformToLowercase" => "edit.transform_to_lowercase",
        "editor.action.transformToTitlecase" => "edit.transform_to_title_case",
        "editor.action.transformToSnakecase" => "edit.transform_to_snake_case",
        "editor.action.transformToKebabcase" => "edit.transform_to_kebab_case",
        "editor.action.transformToCamelcase" => "edit.transform_to_camel_case",
        "editor.action.transformToPascalcase" => "edit.transform_to_pascal_case",

        _ => id,
    }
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
    fn reopen_with_is_palette_only_and_maps_vs_code_alias() {
        let c = find("file.reopen_with").unwrap();
        assert_eq!(c.palette_label(), "View: Reopen Editor With...");
        assert!(!c.in_menu_bar());
        assert_eq!(canonical_command_id("workbench.action.reopenWithEditor"), "file.reopen_with");
        assert!(find("file.save").unwrap().in_menu_bar());
    }

    #[test]
    fn close_folder_uses_workspaces_palette_label_and_file_menu() {
        let c = find("workbench.action.closeFolder").unwrap();
        assert_eq!(c.palette_label(), "Workspaces: Close Workspace");
        assert_eq!(c.menu_title(), "Close Folder");
        assert_eq!(c.menu_group(), CommandGroup::File);
        assert_eq!(c.keybinding, Some("Ctrl+K F"));
    }

    #[test]
    fn canonical_command_id_maps_vs_code_builtins() {
        let aliases = [
            ("workbench.action.files.save", "file.save"),
            ("workbench.action.files.saveAll", "file.save_all"),
            ("workbench.files.action.duplicateActiveFile", "file.duplicate"),
            ("workbench.files.action.renameActiveFile", "file.rename"),
            ("workbench.action.closeActiveEditor", "file.close_editor"),
            ("workbench.action.reopenWithEditor", "file.reopen_with"),
            ("explorer.newFile", "explorer.new_file"),
            ("explorer.openToSide", "explorer.open_to_side"),
            ("revealFileInOS", "explorer.reveal_in_os"),
            ("filesExplorer.cut", "explorer.cut"),
            ("filesExplorer.copy", "explorer.copy"),
            ("filesExplorer.paste", "explorer.paste"),
            ("filesExplorer.cancelCut", "explorer.cancel_cut"),
            ("workbench.action.showCommands", "view.command_palette"),
            ("workbench.action.openSettings", "preferences.open_settings_ui"),
            ("workbench.action.openSettingsJson", "preferences.open_settings"),
            ("workbench.action.toggleSidebarVisibility", "view.toggle_sidebar"),
            ("workbench.action.findInFiles", "view.search"),
            ("workbench.action.replaceInFiles", "view.replace"),
            ("workbench.action.terminal.toggleTerminal", "terminal.toggle"),
            ("workbench.action.terminal.newWithProfile", "terminal.new_with_profile"),
            ("workbench.action.terminal.selectDefaultShell", "terminal.select_default_profile"),
            ("workbench.action.terminal.focusFind", "terminal.find"),
            ("workbench.action.debug.start", "run.start"),
            ("workbench.action.gotoSymbol", "go.symbol"),
            ("editor.action.smartSelect.expand", "editor.expand_selection_range"),
            ("editor.action.smartSelect.grow", "editor.expand_selection_range"),
            ("editor.action.smartSelect.shrink", "editor.shrink_selection_range"),
            ("editor.action.commentLine", "edit.toggle_comment"),
            ("editor.action.blockComment", "edit.toggle_block_comment"),
            ("editor.action.formatDocument", "editor.format"),
            ("editor.action.quickFix", "editor.code_action"),
            ("references-view.showCallHierarchy", "editor.showCallHierarchy"),
            ("editor.action.showCallHierarchy", "editor.showCallHierarchy"),
            ("references-view.showIncomingCalls", "editor.showIncomingCalls"),
            ("references-view.showOutgoingCalls", "editor.showOutgoingCalls"),
            ("references-view.showTypeHierarchy", "editor.showTypeHierarchy"),
            ("references-view.showSupertypes", "editor.showSupertypes"),
            ("references-view.showSubtypes", "editor.showSubtypes"),
            ("editor.action.rename", "editor.rename"),
            ("editor.action.deleteLines", "edit.delete_line"),
            ("editor.action.transformToTitlecase", "edit.transform_to_title_case"),
            ("editor.action.clipboardCopyAction", "edit.copy"),
            ("editor.action.addCommentLine", "editor.action.addCommentLine"),
            ("deleteAllLeft", "edit.delete_all_left"),
            ("editor.toggleFold", "editor.toggle_fold"),
            ("editor.foldRecursively", "editor.fold_recursively"),
            ("editor.foldLevel7", "editor.fold_level_7"),
            ("editor.createFoldingRangeFromSelection", "editor.create_manual_fold"),
            ("editor.removeManualFoldingRanges", "editor.remove_manual_folds"),
            ("editor.foldAllMarkerRegions", "editor.fold_all_marker_regions"),
            ("editor.unfoldAllMarkerRegions", "editor.unfold_all_marker_regions"),
            ("editor.foldAllBlockComments", "editor.fold_all_block_comments"),
            ("editor.toggleImportFold", "editor.toggle_import_fold"),
        ];
        for (alias, expected) in aliases {
            assert_eq!(canonical_command_id(alias), expected, "alias {alias}");
            // Every target must be an actual bucode command.
            assert!(
                find(expected).is_some(),
                "alias {alias} targets unknown command {expected}"
            );
        }
        // Internal ids and unknown ids pass through unchanged.
        assert_eq!(canonical_command_id("file.save"), "file.save");
        assert_eq!(canonical_command_id("sample.extension"), "sample.extension");
    }
}
