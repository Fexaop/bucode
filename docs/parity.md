# bucode core parity matrix

Source of truth for the core-parity roadmap in the plan. It tracks the core
surfaces bucode exposes to users, keybindings, menus, and extension
contributions, together with the known gaps that are still being closed.

`tests/parity.rs` checks this file against the code:

- every internal command ID in `COMMANDS` must appear exactly once in the
  command catalog, and no stale ID may be listed;
- every command ID or VS Code alias in the alias table must resolve through
  `canonical_command_id` to an existing `COMMANDS` entry;
- every settings key and alias in the settings table must be known to
  `model::settings::SETTING_KEYS`, and every known key must be documented.

When a new core command or setting is added, update this file in the same
commit.

## Status legend

- `implemented` — wired through the command/keybinding/settings path and covered
  by at least one test.
- `partial` — available on some surfaces or with documented limits.
- `gap` — planned and tracked; not yet available in core.
- `intentional` — deliberately differs from VS Code; reason recorded below.

## Commands

### Core command catalog

Every ID in `src/model/commands.rs` (`COMMANDS`) is listed below by group.

**File** — `file.new`, `file.open_file`, `file.open_folder`, `file.save`, `file.save_as`, `file.save_all`, `file.revert`, `file.duplicate`, `file.rename`, `file.close_editor`, `file.close_all`, `file.close_saved`, `file.close_others`, `file.close_to_right`, `file.reopen_closed_editor`, `file.reopen_with`, `workbench.action.toggleAutoSave`
**Workspaces** — `workbench.action.closeFolder`
**Explorer** — `explorer.new_file`, `explorer.new_folder`, `explorer.rename`, `explorer.delete`, `explorer.refresh`, `explorer.collapse_folders`, `explorer.reveal_active_file`, `explorer.open_to_side`, `explorer.reveal_in_os`, `explorer.copy_path`, `explorer.copy_relative_path`, `explorer.cut`, `explorer.copy`, `explorer.paste`, `explorer.cancel_cut`
**View** — `view.next_editor`, `view.prev_editor`, `view.split_editor`, `view.split_editor_down`, `view.close_editor_group`, `view.move_editor_to_next_group`, `view.move_editor_to_previous_group`, `view.move_editor_to_new_group`, `editor.toggle_fold`, `editor.fold`, `editor.unfold`, `editor.fold_recursively`, `editor.unfold_recursively`, `editor.toggle_fold_recursively`, `editor.fold_all`, `editor.unfold_all`, `editor.fold_all_except`, `editor.unfold_all_except`, `editor.fold_level_1`, `editor.fold_level_2`, `editor.fold_level_3`, `editor.fold_level_4`, `editor.fold_level_5`, `editor.fold_level_6`, `editor.fold_level_7`, `editor.create_manual_fold`, `editor.remove_manual_folds`, `editor.fold_all_marker_regions`, `editor.unfold_all_marker_regions`, `editor.fold_all_block_comments`, `editor.toggle_import_fold`, `view.command_palette`, `view.quick_open`, `view.toggle_sidebar`, `breadcrumbs.toggle`, `editor.action.toggleWordWrap`, `editor.action.toggleMinimap`, `workbench.action.toggleMenuBar`, `workbench.action.toggleActivityBarVisibility`, `workbench.action.toggleStatusbarVisibility`, `view.explorer`, `view.search`, `view.replace`, `view.source_control`, `view.extensions`, `workbench.action.toggleMaximizedPanel`, `workbench.action.toggleZenMode`, `view.toggle_panel`, `view.problems`, `view.output`, `view.debug_console`, `view.chat`, `view.toggle_chat_sidebar`
**Edit** — `edit.undo`, `edit.redo`, `edit.cut`, `edit.copy`, `edit.paste`, `edit.find`, `editor.action.nextMatchFindAction`, `editor.action.previousMatchFindAction`, `editor.completion`, `editor.action.inlineSuggest.trigger`, `editor.hover`, `editor.signature_help`, `editor.format`, `editor.format_selection`, `editor.rename`, `editor.references`, `editor.code_action`, `edit.replace`, `edit.toggle_comment`, `editor.action.addCommentLine`, `editor.action.removeCommentLine`, `edit.toggle_block_comment`, `edit.delete_line`, `edit.insert_line_above`, `edit.insert_line_below`, `edit.indent_lines`, `edit.outdent_lines`, `edit.move_line_up`, `edit.move_line_down`, `edit.copy_line_up`, `edit.copy_line_down`, `edit.duplicate_selection`, `edit.transpose`, `edit.delete_all_left`, `edit.delete_all_right`, `edit.delete_duplicate_lines`, `edit.sort_lines_ascending`, `edit.sort_lines_descending`, `edit.join_lines`, `edit.reverse_lines`, `edit.trim_trailing_whitespace`, `edit.transform_to_uppercase`, `edit.transform_to_lowercase`, `edit.transform_to_title_case`, `edit.transform_to_snake_case`, `edit.transform_to_kebab_case`, `edit.transform_to_camel_case`, `edit.transform_to_pascal_case`
**Selection** — `editor.action.insertCursorAbove`, `editor.action.insertCursorBelow`, `selection.select_all`, `editor.action.addSelectionToNextFindMatch`, `editor.action.addSelectionToPreviousFindMatch`, `editor.action.moveSelectionToNextFindMatch`, `editor.action.moveSelectionToPreviousFindMatch`, `editor.action.focusNextCursor`, `editor.action.focusPreviousCursor`, `editor.action.addCursorsToBottom`, `editor.action.addCursorsToTop`, `editor.action.selectHighlights`, `editor.action.insertCursorAtEndOfEachLineSelected`, `cursorUndo`, `cursorRedo`, `expandLineSelection`, `editor.expand_selection_range`, `editor.shrink_selection_range`, `editor.action.selectToBracket`
**Go** — `editor.action.marker.nextInFiles`, `editor.action.marker.prevInFiles`, `editor.goto_parent_fold`, `editor.goto_previous_fold`, `editor.goto_next_fold`, `go.back`, `go.forward`, `go.definition`, `go.symbol`, `go.workspace_symbol`, `go.to_line`, `editor.action.jumpToBracket`, `go.line_start`, `go.line_end`, `editor.showCallHierarchy`, `editor.showIncomingCalls`, `editor.showOutgoingCalls`, `editor.showTypeHierarchy`, `editor.showSupertypes`, `editor.showSubtypes`
**Run** — `run.start`, `debug.open`, `debug.select_configuration`, `debug.add_watch`, `debug.open_launch`, `debug.create_launch`, `debug.add_inline_breakpoint`, `debug.remove_all_breakpoints`, `run.run_without_debugging`, `run.stop`, `run.restart`, `debug.continue`, `debug.toggle_breakpoint`, `debug.step_over`, `debug.step_into`, `debug.step_out`, `debug.pause`
**Extensions** — `extensions.install_vsix`
**Preferences** — `preferences.open_settings`, `preferences.open_settings_ui`, `preferences.open_workspace_settings`, `preferences.open_keybindings_ui`, `preferences.open_keybindings`, `preferences.color_theme`, `preferences.icon_theme`
**Source control** — `git.refresh`, `git.fetch`, `git.pull`, `git.push`, `git.stash`, `git.stash_apply`, `git.stash_pop`, `git.stash_drop`, `git.create_branch`, `git.checkout`, `git.merge`, `git.merge_abort`, `git.rebase`, `git.rebase_continue`, `git.rebase_skip`, `git.rebase_abort`
**Terminal** — `terminal.toggle`, `terminal.new`, `terminal.new_with_profile`, `terminal.select_default_profile`, `terminal.find`
**Diff** — `diff.compare_saved`, `diff.compare_clipboard`, `diff.next_hunk`, `diff.prev_hunk`, `diff.accept_left`, `diff.accept_right`, `diff.swap_sides`, `diff.toggle_inline`, `diff.close`
**Merge** — `merge.next_conflict`, `merge.prev_conflict`, `merge.accept_current`, `merge.accept_incoming`, `merge.accept_both`, `merge.accept_base`, `merge.accept_all_current`, `merge.accept_all_incoming`, `merge.toggle_base`, `merge.complete`, `merge.save`, `merge.close`
**Help** — `help.about`

### VS Code command aliases

`canonical_command_id` maps VS Code built-in IDs to bucode's internal command
registry before dispatch. Aliases are accepted through `execute_command`,
keybindings, menus, and extension command references.

| VS Code command IDs | bucode command | Status |
| --- | --- | --- |
| `workbench.action.files.newUntitledFile` | `file.new` | implemented |
| `workbench.action.files.openFile`, `workbench.action.files.openFileFolder` | `file.open_file` | implemented |
| `workbench.action.files.openFolder`, `workbench.action.files.openFolderViaWorkspace` | `file.open_folder` | implemented |
| `workbench.action.files.save` | `file.save` | implemented |
| `workbench.action.files.saveAs` | `file.save_as` | implemented |
| `workbench.action.files.saveAll` | `file.save_all` | implemented |
| `workbench.action.files.revert`, `workbench.action.files.revertFile` | `file.revert` | implemented |
| `workbench.files.action.duplicateActiveFile` | `file.duplicate` | implemented |
| `workbench.files.action.renameActiveFile` | `file.rename` | implemented |
| `workbench.action.closeActiveEditor` | `file.close_editor` | implemented |
| `workbench.action.closeAllEditors` | `file.close_all` | implemented |
| `workbench.action.closeSavedEditors` | `file.close_saved` | implemented |
| `workbench.action.closeEditorsInOtherGroups` | `file.close_others` | implemented |
| `workbench.action.closeEditorsToTheRight` | `file.close_to_right` | implemented |
| `workbench.action.reopenClosedEditor` | `file.reopen_closed_editor` | implemented |
| `workbench.action.reopenWithEditor` | `file.reopen_with` | implemented |
| `explorer.newFile` | `explorer.new_file` | implemented |
| `explorer.newFolder` | `explorer.new_folder` | implemented |
| `renameFile` | `explorer.rename` | implemented |
| `deleteFile` | `explorer.delete` | implemented |
| `workbench.files.action.refreshFilesExplorer` | `explorer.refresh` | implemented |
| `workbench.files.action.collapseExplorerFolders` | `explorer.collapse_folders` | implemented |
| `workbench.files.action.showActiveFileInExplorer` | `explorer.reveal_active_file` | implemented |
| `explorer.openToSide` | `explorer.open_to_side` | implemented |
| `revealFileInOS`, `workbench.action.files.revealActiveFileInWindows` | `explorer.reveal_in_os` | implemented |
| `copyFilePath` | `explorer.copy_path` | implemented |
| `copyRelativeFilePath` | `explorer.copy_relative_path` | implemented |
| `filesExplorer.cut` | `explorer.cut` | implemented |
| `filesExplorer.copy` | `explorer.copy` | implemented |
| `filesExplorer.paste` | `explorer.paste` | implemented |
| `filesExplorer.cancelCut` | `explorer.cancel_cut` | implemented |
| `workbench.action.showCommands` | `view.command_palette` | implemented |
| `workbench.action.quickOpen` | `view.quick_open` | implemented |
| `workbench.action.nextEditor`, `workbench.action.nextEditorInGroup` | `view.next_editor` | implemented |
| `workbench.action.previousEditor`, `workbench.action.previousEditorInGroup` | `view.prev_editor` | implemented |
| `workbench.action.splitEditor` | `view.split_editor` | implemented |
| `workbench.action.splitEditorDown`, `workbench.action.splitEditorOrthogonal` | `view.split_editor_down` | implemented |
| `workbench.action.closeActiveEditorGroup`, `workbench.action.closeAllGroups` | `view.close_editor_group` | implemented |
| `workbench.action.moveEditorToNextGroup` | `view.move_editor_to_next_group` | implemented |
| `workbench.action.moveEditorToPreviousGroup` | `view.move_editor_to_previous_group` | implemented |
| `workbench.action.moveEditorToNewGroup` | `view.move_editor_to_new_group` | implemented |
| `workbench.action.toggleSidebarVisibility` | `view.toggle_sidebar` | implemented |
| `workbench.action.togglePanel` | `view.toggle_panel` | implemented |
| `workbench.action.problems.focus` | `view.problems` | implemented |
| `workbench.action.output.toggleOutput` | `view.output` | implemented |
| `workbench.action.debug.console`, `workbench.debug.action.toggleRepl` | `view.debug_console` | implemented |
| `workbench.action.chat.open` | `view.chat` | implemented |
| `workbench.view.explorer` | `view.explorer` | implemented |
| `workbench.view.search`, `workbench.action.findInFiles` | `view.search` | implemented |
| `workbench.action.replaceInFiles` | `view.replace` | implemented |
| `workbench.view.scm` | `view.source_control` | implemented |
| `workbench.view.extensions` | `view.extensions` | implemented |
| `workbench.view.debug`, `debug.openView` | `debug.open` | implemented |
| `workbench.action.openSettings`, `workbench.action.openGlobalSettings` | `preferences.open_settings_ui` | implemented |
| `workbench.action.openSettingsJson` | `preferences.open_settings` | implemented |
| `workbench.action.openWorkspaceSettings` | `preferences.open_workspace_settings` | implemented |
| `workbench.action.openGlobalKeybindings` | `preferences.open_keybindings_ui` | implemented |
| `workbench.action.openGlobalKeybindingsFile` | `preferences.open_keybindings` | implemented |
| `workbench.action.selectTheme` | `preferences.color_theme` | implemented |
| `workbench.action.selectIconTheme` | `preferences.icon_theme` | implemented |
| `workbench.action.showAboutDialog` | `help.about` | implemented |
| `workbench.action.terminal.toggleTerminal` | `terminal.toggle` | implemented |
| `workbench.action.terminal.new` | `terminal.new` | implemented |
| `workbench.action.terminal.newWithProfile` | `terminal.new_with_profile` | implemented |
| `workbench.action.terminal.selectDefaultShell` | `terminal.select_default_profile` | implemented |
| `workbench.action.terminal.focusFind` | `terminal.find` | implemented |
| `workbench.files.action.compareWithSaved` | `diff.compare_saved` | implemented |
| `workbench.files.action.compareWithClipboard` | `diff.compare_clipboard` | implemented |
| `workbench.action.compareEditor.nextChange` | `diff.next_hunk` | implemented |
| `workbench.action.compareEditor.previousChange` | `diff.prev_hunk` | implemented |
| `workbench.action.compareEditor.swapSides` | `diff.swap_sides` | implemented |
| `workbench.action.compareEditor.toggleInlineView`, `workbench.action.compareEditor.toggleInlineDiff` | `diff.toggle_inline` | implemented |
| `merge-conflict.next`, `merge-conflict.nextConflict` | `merge.next_conflict` | implemented |
| `merge-conflict.previous`, `merge-conflict.previousConflict` | `merge.prev_conflict` | implemented |
| `merge-conflict.accept.current`, `merge-conflict.accept.currentChange` | `merge.accept_current` | implemented |
| `merge-conflict.accept.incoming`, `merge-conflict.accept.incomingChange` | `merge.accept_incoming` | implemented |
| `merge-conflict.accept.both`, `merge-conflict.accept.bothChanges` | `merge.accept_both` | implemented |
| `merge-conflict.accept.base` | `merge.accept_base` | implemented |
| `merge-conflict.accept.all-current` | `merge.accept_all_current` | implemented |
| `merge-conflict.accept.all-incoming` | `merge.accept_all_incoming` | implemented |
| `merge-conflict.compare` | `merge.toggle_base` | implemented |
| `merge-conflict.complete` | `merge.complete` | implemented |
| `workbench.action.debug.start` | `run.start` | implemented |
| `workbench.action.debug.run` | `run.run_without_debugging` | implemented |
| `workbench.action.debug.stop` | `run.stop` | implemented |
| `workbench.action.debug.restart` | `run.restart` | implemented |
| `workbench.action.debug.continue` | `debug.continue` | implemented |
| `workbench.action.debug.pause` | `debug.pause` | implemented |
| `workbench.action.debug.stepOver` | `debug.step_over` | implemented |
| `workbench.action.debug.stepInto` | `debug.step_into` | implemented |
| `workbench.action.debug.stepOut` | `debug.step_out` | implemented |
| `workbench.action.debug.configure` | `debug.open_launch` | implemented |
| `workbench.action.debug.selectandstart` | `debug.select_configuration` | implemented |
| `debug.toggleBreakpoint`, `editor.debug.action.toggleBreakpoint` | `debug.toggle_breakpoint` | implemented |
| `debug.removeAllBreakpoints` | `debug.remove_all_breakpoints` | implemented |
| `editor.debug.action.conditionalBreakpoint` | `debug.add_inline_breakpoint` | implemented |
| `workbench.action.navigateBack` | `go.back` | implemented |
| `workbench.action.navigateForward` | `go.forward` | implemented |
| `editor.action.revealDefinition`, `editor.action.goToDeclaration` | `go.definition` | implemented |
| `workbench.action.gotoSymbol`, `editor.action.quickOutline` | `go.symbol` | implemented |
| `workbench.action.showAllSymbols` | `go.workspace_symbol` | implemented |
| `workbench.action.gotoLine`, `editor.action.gotoLine` | `go.to_line` | implemented |
| `editor.action.findReferences`, `editor.action.goToReferences`, `editor.action.referenceSearch.trigger` | `editor.references` | implemented |
| `editor.action.quickFix`, `editor.action.codeAction` | `editor.code_action` | implemented |
| `references-view.showCallHierarchy`, `editor.action.showCallHierarchy` | `editor.showCallHierarchy` | implemented |
| `references-view.showIncomingCalls` | `editor.showIncomingCalls` | implemented |
| `references-view.showOutgoingCalls` | `editor.showOutgoingCalls` | implemented |
| `references-view.showTypeHierarchy` | `editor.showTypeHierarchy` | implemented |
| `references-view.showSupertypes` | `editor.showSupertypes` | implemented |
| `references-view.showSubtypes` | `editor.showSubtypes` | implemented |
| `editor.action.rename` | `editor.rename` | implemented |
| `editor.action.showHover` | `editor.hover` | implemented |
| `editor.action.triggerSuggest` | `editor.completion` | implemented |
| `editor.action.triggerParameterHints` | `editor.signature_help` | implemented |
| `editor.action.formatDocument` | `editor.format` | implemented |
| `editor.action.formatSelection` | `editor.format_selection` | implemented |
| `editor.action.marker.next` | `editor.action.marker.nextInFiles` | implemented |
| `editor.action.marker.prev` | `editor.action.marker.prevInFiles` | implemented |
| `editor.toggleFold` | `editor.toggle_fold` | implemented |
| `editor.foldRecursively` | `editor.fold_recursively` | implemented |
| `editor.unfoldRecursively` | `editor.unfold_recursively` | implemented |
| `editor.toggleFoldRecursively` | `editor.toggle_fold_recursively` | implemented |
| `editor.foldAll` | `editor.fold_all` | implemented |
| `editor.unfoldAll` | `editor.unfold_all` | implemented |
| `editor.foldAllExcept` | `editor.fold_all_except` | implemented |
| `editor.unfoldAllExcept` | `editor.unfold_all_except` | implemented |
| `editor.foldLevel1` | `editor.fold_level_1` | implemented |
| `editor.foldLevel2` | `editor.fold_level_2` | implemented |
| `editor.foldLevel3` | `editor.fold_level_3` | implemented |
| `editor.foldLevel4` | `editor.fold_level_4` | implemented |
| `editor.foldLevel5` | `editor.fold_level_5` | implemented |
| `editor.foldLevel6` | `editor.fold_level_6` | implemented |
| `editor.foldLevel7` | `editor.fold_level_7` | implemented |
| `editor.gotoParentFold` | `editor.goto_parent_fold` | implemented |
| `editor.gotoPreviousFold` | `editor.goto_previous_fold` | implemented |
| `editor.gotoNextFold` | `editor.goto_next_fold` | implemented |
| `editor.createFoldingRangeFromSelection` | `editor.create_manual_fold` | implemented |
| `editor.removeManualFoldingRanges` | `editor.remove_manual_folds` | implemented |
| `editor.foldAllMarkerRegions` | `editor.fold_all_marker_regions` | implemented |
| `editor.unfoldAllMarkerRegions` | `editor.unfold_all_marker_regions` | implemented |
| `editor.foldAllBlockComments` | `editor.fold_all_block_comments` | implemented |
| `editor.toggleImportFold` | `editor.toggle_import_fold` | implemented |
| `actions.find` | `edit.find` | implemented |
| `editor.action.startFindReplaceAction` | `edit.replace` | implemented |
| `editor.action.nextSelectionMatchFindAction` | `editor.action.nextMatchFindAction` | implemented |
| `editor.action.previousSelectionMatchFindAction` | `editor.action.previousMatchFindAction` | implemented |
| `editor.action.smartSelect.expand`, `editor.action.smartSelect.grow` | `editor.expand_selection_range` | implemented |
| `editor.action.smartSelect.shrink` | `editor.shrink_selection_range` | implemented |
| `editor.action.commentLine` | `edit.toggle_comment` | implemented |
| `editor.action.blockComment` | `edit.toggle_block_comment` | implemented |
| `editor.action.clipboardCopyAction` | `edit.copy` | implemented |
| `editor.action.clipboardCutAction` | `edit.cut` | implemented |
| `editor.action.clipboardPasteAction` | `edit.paste` | implemented |
| `editor.action.selectAll` | `selection.select_all` | implemented |
| `editor.action.deleteLines` | `edit.delete_line` | implemented |
| `editor.action.insertLineBefore` | `edit.insert_line_above` | implemented |
| `editor.action.insertLineAfter` | `edit.insert_line_below` | implemented |
| `editor.action.indentLines` | `edit.indent_lines` | implemented |
| `editor.action.outdentLines` | `edit.outdent_lines` | implemented |
| `editor.action.moveLinesUpAction` | `edit.move_line_up` | implemented |
| `editor.action.moveLinesDownAction` | `edit.move_line_down` | implemented |
| `editor.action.copyLinesUpAction` | `edit.copy_line_up` | implemented |
| `editor.action.copyLinesDownAction` | `edit.copy_line_down` | implemented |
| `editor.action.duplicateSelection` | `edit.duplicate_selection` | implemented |
| `editor.action.transpose` | `edit.transpose` | implemented |
| `deleteAllLeft` | `edit.delete_all_left` | implemented |
| `deleteAllRight` | `edit.delete_all_right` | implemented |
| `editor.action.removeDuplicateLines` | `edit.delete_duplicate_lines` | implemented |
| `editor.action.sortLinesAscending` | `edit.sort_lines_ascending` | implemented |
| `editor.action.sortLinesDescending` | `edit.sort_lines_descending` | implemented |
| `editor.action.joinLines` | `edit.join_lines` | implemented |
| `editor.action.reverseLines` | `edit.reverse_lines` | implemented |
| `editor.action.trimTrailingWhitespace` | `edit.trim_trailing_whitespace` | implemented |
| `editor.action.transformToUppercase` | `edit.transform_to_uppercase` | implemented |
| `editor.action.transformToLowercase` | `edit.transform_to_lowercase` | implemented |
| `editor.action.transformToTitlecase` | `edit.transform_to_title_case` | implemented |
| `editor.action.transformToSnakecase` | `edit.transform_to_snake_case` | implemented |
| `editor.action.transformToKebabcase` | `edit.transform_to_kebab_case` | implemented |
| `editor.action.transformToCamelcase` | `edit.transform_to_camel_case` | implemented |
| `editor.action.transformToPascalcase` | `edit.transform_to_pascal_case` | implemented |

Commands whose VS Code IDs already equal bucode's internal ID pass through
unchanged (for example `editor.action.addCommentLine`,
`editor.action.removeCommentLine`, and `editor.action.inlineSuggest.trigger`).

### Command execution contracts

| Surface | Status | Notes |
| --- | --- | --- |
| Palette/menu dispatch | implemented | `COMMANDS` is the palette source; menus use the same IDs. |
| `canonical_command_id` normalization | implemented | Applied at the top of `Workbench::execute_command_inner`. |
| Arguments and return values | partial | Tests cover core editing/search calls; extension command return values are tracked by the extension workstream. |
| Context-key enablement | partial | `when` evaluation works for keybindings/menus; full per-command enablement metadata is still being built out. |
| Unknown command diagnostics | partial | Dispatched commands fall through to the explicit missing-command path; extension errors are surfaced. |

## Settings

Settings are parsed from JSONC layers (user, `.vscode/settings.json`,
`.bucode/settings.json`) with alias normalization before merging. Language
override blocks (`"[rust]": { ... }` and combined selectors such as
`"[javascript][typescript]"`) merge across layers and apply to matching
editors for wrap, line numbers, minimap, indentation guides, rulers,
whitespace rendering, breadcrumbs, formatting on save, and save-participant
settings. The settings UI currently edits a subset (`partial`);
aliases are accepted on every layer, modified rows are marked per selected
scope, and resetting a row removes all alias spellings from that scope. Search
supports `@id:`, `@modified`, and `@lang:<id>` filters; `@lang:` restricts rows
to language-overridable settings and switches edits/resets to the selected
scope's `"[lang]"` block (with a removable language chip).

| Canonical key | Accepted aliases | Default | Scope | Status |
| --- | --- | --- | --- | --- |
| `workbench.colorTheme` | `theme` | `"Dark Modern"` | user, workspace | implemented |
| `workbench.iconTheme` | — | `"Bucode Classic"` | user, workspace | implemented |
| `editor.wordWrap` | `wordWrap`, `word_wrap` | `false` | user, workspace | implemented |
| `editor.minimap.enabled` | `minimap` | `true` | user, workspace | implemented |
| `editor.minimap.size` | — | `"proportional"` (accepts `"fit"`/`"none"`) | user, workspace, language | implemented |
| `editor.minimap.showSlider` | — | `"mouseover"` (accepts `"always"`/`"never"`) | user, workspace | implemented |
| `editor.minimap.renderCharacters` | — | `true` | user, workspace, language | implemented |
| `editor.guides.indentation` | — | `true` | user, workspace, language | implemented |
| `editor.guides.highlightActiveIndentation` | — | `true` (accepts `"always"`/`"lag"`/`false`) | user, workspace, language | implemented |
| `editor.rulers` | — | `[]` (numbers or `{ column }` objects, capped at 64) | user, workspace, language | implemented |
| `editor.renderWhitespace` | — | `"none"` (accepts `"boundary"`, `"selection"`, `"trailing"`, `"all"`) | user, workspace, language | implemented |
| `editor.scrollBeyondLastLine` | — | `true` | user, workspace, language | implemented |
| `editor.cursorSurroundingLines` | — | `0` | user, workspace, language | implemented |
| `editor.guides.bracketPairs` | — | `false` (accepts `true`/`false`/`"active"`) | user, workspace, language | implemented |
| `editor.bracketPairColorization.enabled` | — | `true` | user, workspace, language | implemented |
| `editor.stickyScroll.enabled` | — | `true` | user, workspace, language | implemented |
| `editor.stickyScroll.maxLineCount` | — | `5` (clamped to 1–20) | user, workspace, language | implemented |
| `editor.cursorSmoothCaretAnimation` | — | `"off"` (accepts `"explicit"`/`"on"`) | user, workspace, language | implemented |
| `editor.lineNumbers` | `lineNumbers`, `line_numbers` | `true` | user, workspace | implemented |
| `breadcrumbs.enabled` | `breadcrumbs` | `true` | user, workspace | implemented |
| `workbench.statusBar.visible` | — | `true` | user, workspace | implemented |
| `workbench.activityBar.visible` | `activityBar.visible` | `true` | user, workspace | implemented |
| `workbench.activityBar.location` | — | visible (unset) | user, workspace | implemented |
| `window.menuBarVisibility` | — | `"classic"` | user, workspace | implemented |
| `files.autoSave` | `autoSave`, `auto_save` | `"off"` | user, workspace | implemented |
| `files.autoSaveDelay` | `autoSaveDelay` | `1000` | user, workspace | implemented |
| `editor.formatOnSave` | `formatOnSave` | `false` | user, workspace | implemented |
| `files.trimTrailingWhitespace` | `trimTrailingWhitespace` | `false` | user, workspace | implemented |
| `files.trimTrailingWhitespaceInRegexAndStrings` | `trimTrailingWhitespaceInRegexAndStrings` | `true` | user, workspace | implemented |
| `files.trimFinalNewlines` | `trimFinalNewlines` | `false` | user, workspace | implemented |
| `files.insertFinalNewline` | `insertFinalNewline` | `false` | user, workspace | implemented |
| `bucode.filesExclude` | `files.exclude` | `[]` | user, workspace | implemented |
| `bucode.searchExclude` | `search.exclude` | `[]` | user, workspace | implemented |
| `explorer.incrementalNaming` | — | `"simple"` | user, workspace | implemented |
| `bucode.terminalShell` | `terminal.integrated.shell` | unset | user, workspace | implemented |
| `terminal.integrated.profiles.linux` | — | `{}` | user, workspace | implemented |
| `terminal.integrated.profiles.osx` | — | `{}` | user, workspace | implemented |
| `terminal.integrated.profiles.windows` | — | `{}` | user, workspace | implemented |
| `terminal.integrated.defaultProfile.linux` | — | unset | user, workspace | implemented |
| `terminal.integrated.defaultProfile.osx` | — | unset | user, workspace | implemented |
| `terminal.integrated.defaultProfile.windows` | — | unset | user, workspace | implemented |
| `bucode.lspServers` | `lspServers` | `{}` | user, workspace | implemented |
| `bucode.debugAdapters` | `debugAdapters` | `{}` | user, workspace | implemented |

Known settings gaps (Workstream 2.2): folder/remote scopes, schema
metadata/validation, profile sync, `@ext:`/`@tag:`/`@feature:` search filters,
and `onDidChangeConfiguration` coverage for every key remain `partial`/`gap`.

## Keybindings, context keys, and menus

| Area | Status | Notes |
| --- | --- | --- |
| Default keybindings from `COMMANDS` | implemented | `default_bindings` adds chords and VS Code Linux extras. |
| User `keybindings.json` overlay/removal | implemented | Later user entries replace defaults; `-command` removes. |
| Extension-contributed keybindings | implemented | Loaded before user bindings so user wins. |
| Context-dependent chords (`when`) | implemented | `when` grammar covers `&&`, `||`, `!`, parentheses, comparisons, regex, and unknown keys. |
| Full workbench context keys | implemented | Focus, visibility, search/find, quick input, debug, dirty/untitled, multi-selection, terminal, SCM conflict. |
| Keybinding editor UI | implemented | Keyboard Shortcuts page with search, chord recording, duplicate-chord conflict warnings, Reset to defaults, and JSON file sync. |
| Menu contribution points | partial | Core titlebar/editor/explorer/tab menus exist; extension contribution lookup is being hardened. |
| Keybinding/context hot-path cache | gap | Parsed `when` expressions are not cached yet; measure before optimizing. |

## Language and diagnostics

| Capability | Status | Notes |
| --- | --- | --- |
| LSP initialize/document sync/diagnostics | implemented | Push and pull diagnostics, version guards, Problems integration. |
| Completion/hover/signature help/code actions | implemented | Completion supports request `context` trigger kinds/characters, `completionItem/resolve` lazy details/edits/commands, `itemDefaults` materialization, snippet/plain edits, insert/replace selection ranges, commit characters, additional edits, preselect/deprecated/label details, and extension context mapping; hover, signature help, and deferred codeAction/resolve covered by mock LSP integration tests. |
| Rename/references/definition/symbols | implemented | Workspace edits and symbol palettes wired. |
| Formatting (document/selection/on save) | implemented | Runs through active language server. |
| Folding | partial | Heuristic brace/indent plus comment `#region`/`// region`/`#pragma region` markers, LSP/extension ranges and server refresh requests; gutter chevrons, fold/unfold at cursor, recursive fold/unfold/toggle, fold all/unfold all, fold/unfold all except selected, fold levels 1–7, create/remove user-defined folding ranges, fold/unfold marker regions and block comments, toggle import folding, and fold persistence in session restore/reopen; folding strategy settings and comment/import kinds from providers remain partial. |
| Semantic tokens | partial | Direct LSP full-document and `full/delta` (with `resultId`, bounded delta application, full-response fallback), standard token modifier flags and CSS classes, server refresh requests, and extension-provider tokens styled with shared overlays; range requests and theme-specific modifier tuning remain partial. |
| Inlay hints / code lenses | implemented | Direct LSP and extension providers render, refresh (including server refresh requests), participate in word-wrap width, execute commands, apply clickable inlay hint edits/commands or inlayHint/resolve, and resolve deferred code lenses via codeLens/resolve. |
| Selection ranges / document links / document highlights | implemented | Direct LSP and extension providers cover smart-select chains, clickable file links with underlines, and cursor highlights. |
| Linked editing | implemented | `textDocument/linkedEditingRange` capability/request, range validation, `wordPattern` enforcement, atomic mirrored edits with undo/redo tracking, provider refresh/clear guards, and editor decorations; covered by model and mock-LSP headless tests. |
| Call hierarchy / type hierarchy | partial | Direct LSP prepare, incoming/outgoing calls and supertypes/subtypes with palette drill-down, back trail, navigation and stale-response guards; extension-provider hierarchy bridging deferred. |
| Built-in TS/JS/JSON/CSS/HTML/Markdown services | partial | Markdown preview and config schemas exist; bundled language-service parity is incomplete. |

## Workbench surfaces

| Surface | Status | Notes |
| --- | --- | --- |
| Activity bar, sidebar, status bar, title bar menus | implemented | Visibility toggles, menu bar modes, zen mode, panel maximize. |
| Editor groups, split/move/close | implemented | Horizontal/vertical splits, group focus, close group, move tab commands. |
| Editor visual surface | partial | Indentation guides with active-guide highlighting, rulers (`editor.rulers` columns and `{ column }` objects), whitespace rendering (`editor.renderWhitespace` none/boundary/selection/trailing/all with `·`/`→` markers), scroll past end (`editor.scrollBeyondLastLine`), surrounding cursor lines (`editor.cursorSurroundingLines`), word wrap, minimap click-centering and drag with viewport shading; ruler/whitespace/scroll/bracket settings are language-overridable. Bracket-pair coloring (`editor.bracketPairColorization.enabled`, 6 theme colors) and cross-line bracket guide overlays (`editor.guides.bracketPairs` off/active/all). Sticky scroll pins nested enclosing scope headers with line labels (`editor.stickyScroll.enabled`, `editor.stickyScroll.maxLineCount`; click-to-scroll). Smooth caret animation (`editor.cursorSmoothCaretAnimation` off/explicit/on via CSS left/top transitions), minimap size/showSlider/renderCharacters settings, and minimap decorations (selection bands, diagnostic markers, find matches). Other minimap settings (maxColumn, side) and accessibility modes remain gaps. |
| Tab drag/reorder | implemented | Pointer drag reorders single-group tabs and moves tabs between split groups with a drop marker; empty source groups collapse. |
| Tab overflow scrolling | implemented | Tab strip scrolls horizontally with the wheel and reveals the active tab on activation; bar actions stay pinned. |
| Explorer file operations | partial | Create/rename/delete/copy path/reveal active/open to side/reveal in OS/cut/copy/paste with incremental naming/cut-move rebasing, File: Duplicate/Rename active file, multi-select (click/Ctrl/Shift/keyboard), batch copy/cut/paste/delete, VS Code root/folder/paste menu gating, pointer drag/drop move and copy with multi-select sources and root/folder targets; undo gaps. |
| Workspace search and replace | implemented | Filters, include/exclude, regex/whole-word/preserve-case, background replace, atomic writes. |
| Search editor | gap | Workspace search only; no dedicated search editor. |
| Quick input / palette / confirm dialogs | partial | Single/multi pick, extension pick/input, confirm flows; shared single-line editing with cursor/selection/word motion and deletion; full VS Code QuickPick events/buttons and input validation partial. |
| Notifications | partial | Severity, actions, dedupe, notification center history with severity filter/clear/read state, persisted do-not-show-again, source labels, notification-location progress toasts with cancellation; per-toast timers/settings and source attribution for extension API messages gaps. |
| Output channels | partial | Separate bounded per-channel buffers with selector, extension append/clear/show selection, per-channel filter/level/timestamp/word-wrap/scroll-lock state, clear, and channel removal; extension-driven disposal events remain a gap. |
| Source control | partial | Core git CLI flows: statuses, staging, commit, branches, branch create/checkout/merge/rebase with continue/skip/abort and in-progress operation state, stash push/apply/pop/drop (indexed), diff preview, SCM menus and `Git:` palette commands; partial staging, multi-repo, and conflict editor integration gaps. |
| Debug | partial | Primary session plus compounds, breakpoints, variables, watch, console, exceptionInfo/loadedSources and capabilities events; remaining reverse requests and settings UI gaps. |
| Terminal | partial | PTY-backed VT100, tabs via task/extension terminals, platform `profiles.*`/`defaultProfile.*` settings with profile picker and default-profile persistence, find widget with case toggle/next/previous match highlighting and scrollback navigation; splits, reflow, mouse reporting gaps. |
| Tasks | partial | `tasks.json` with per-task platform overrides, local `problemMatcher` declarations/inline/built-in catalogs producing Problems diagnostics, `applyTo` open/closed/all document filtering, `fileLocation: ["search", {include, exclude}]` resolution, extension matchers, custom execution; extension task dependency composition gap. |
| Testing / Comments / Notebooks | gap | Core UI surfaces and extension contracts still to be built. |
| Chat | partial | Built-in participant UI and context; full agent/tool/extension LM integration depends on extension track. |
| Diff and merge editors | partial | Side-by-side and inline diff views with hunk navigation, accept left/right, swap, compare with saved/clipboard, save; three-way merge with current/incoming/base panes, conflict navigation, accept current/incoming/both/base/all, base comparison, completion and result saving; editable text buffers and full VS Code inline editor actions remain gaps. |
| Session restore / hot exit | partial | Editors/groups/scroll/selection/folds restore; untitled buffers and dirty saved files restore dirty from hot-exit backups (captured after a quiet period and on shutdown); native close prompt and explicit crash-recovery UI remain gaps. |

## Platform, CLI, and lifecycle

| Area | Status | Notes |
| --- | --- | --- |
| Linux/X11 primary target | implemented | Development and benchmark target. |
| macOS / Windows | partial | Compiles/experimental; native menus, dialogs, and window controls unverified. |
| Native dirty-close prompt | gap | blenderui 0.6.0 `on_window_closed` fires after closure; needs workaround. |
| `code`-compatible CLI flags | partial | Multiple files, `--goto`, `--diff`, `--merge` (opens the diff/merge editors), `--user-data-dir`, `--profile`, `--extensions-dir`, `--disable-extensions`/`--disable-extension`, and `--status` work; `--wait`/`--new-window`/`--reuse-window` parse but single-instance window handoff is still a gap. |
| URI / deep-link handling | partial | Bounded `vscode://file`, `vscode://settings`, `vscode://command`, and `command:` URI parsing/dispatch for CLI arguments and workbench deep links; OS protocol registration and other `vscode://` targets remain gaps. |
| Accessibility and localization | gap | No AT-SPI/screen-reader layer or core localization infrastructure yet. |
| Packaging / auto-update / crash logs | gap | Release binary footprint is tracked, but distribution/update surfaces are not built. |

## Known intentional differences

- **No Electron/DOM/JS UI runtime.** bucode renders natively through BUI;
  extension UI and webviews are bridged separately by the extension workstream.
- **Extension host is optional and external.** Core startup and the benchmarks
  do not require Bun or an extension host unless extensions are activated.
- **Git is CLI-backed.** bucode shells out to the installed `git` binary rather
  than embedding a git implementation; workflows require `git` on `PATH`.
- **Workspace search has bounded caps.** Large workspaces cap file/result volume
  to keep memory bounded; limits are tracked as a parity gap (search editor /
  configurable paging).
