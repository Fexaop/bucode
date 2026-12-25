// Recorded by bench.py: launch time to the first answer this extension gets
// from the editor's main thread. `commands.getCommands` is main-thread work in
// VS Code and rscode; bucode's shim answers from the extension host, so the
// number there also includes host startup and module activation.
const { writeFileSync } = require('node:fs');
const vscode = require('vscode');

exports.activate = async () => {
	await vscode.commands.getCommands(true);
	writeFileSync(`${process.env.BENCH_DATA}/first-call`, String(Date.now() / 1000));
};
