// Minimal bucode extension: one notification command and one buffer edit.
// Copy this folder to `<config>/extensions/hello-bucode/` or
// `<workspace>/.bucode/extensions/hello-bucode/` and run the commands from
// the command palette (Ctrl+Shift+P).
const vscode = require('vscode');

exports.activate = (context) => {
	context.subscriptions.push(
		vscode.commands.registerCommand('hello-bucode.hello', () => {
			vscode.window.showInformationMessage('Hello from a bucode extension');
		}),
		vscode.commands.registerCommand('hello-bucode.insertTimestamp', async () => {
			const editor = vscode.window.activeTextEditor;
			if (!editor) {
				vscode.window.showWarningMessage('Open a file first');
				return;
			}
			const doc = editor.document;
			const pos = doc.lineAt(doc.lineCount - 1).range.end;
			const stamp = new Date().toISOString();
			await editor.edit((edit) => edit.insert(pos, ` ${stamp}`));
		}),
	);
};

exports.deactivate = () => {};
