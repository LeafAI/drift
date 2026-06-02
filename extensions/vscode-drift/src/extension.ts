import * as vscode from 'vscode';
import * as net from 'net';
import * as cp from 'child_process';
import * as fs from 'fs';
import * as path from 'path';
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
  StreamInfo
} from 'vscode-languageclient/node';

let client: LanguageClient;
let serverProcess: cp.ChildProcess | undefined;
let lspPort: number | undefined;
let statusBarItem: vscode.StatusBarItem;
let outputChannel: vscode.OutputChannel;
let lspStarting = false;

// ── helpers ──

function getBinaryPath(context: vscode.ExtensionContext): string {
  const binaryName = process.platform === 'win32' ? 'drift-lsp.exe' : 'drift-lsp';
  return path.join(context.extensionPath, 'bin', binaryName);
}

function getDriftBinary(): string {
  return vscode.workspace.getConfiguration('drift').get<string>('binaryPath', 'drift');
}

function findFreePort(): Promise<number> {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.listen(0, '127.0.0.1', () => {
      const addr = server.address() as net.AddressInfo;
      const port = addr.port;
      server.close(() => resolve(port));
    });
    server.on('error', reject);
  });
}

function sleep(ms: number): Promise<void> {
  return new Promise(resolve => setTimeout(resolve, ms));
}

async function connectWithRetry(port: number, host: string, maxRetries: number = 10): Promise<StreamInfo> {
  for (let attempt = 0; attempt < maxRetries; attempt++) {
    try {
      return await new Promise<StreamInfo>((resolve, reject) => {
        const socket = net.connect(port, host, () => {
          resolve({ reader: socket, writer: socket });
        });
        socket.on('error', reject);
      });
    } catch (err: any) {
      if (attempt === maxRetries - 1) {
        throw err;
      }
      const delay = Math.min(100 * Math.pow(2, attempt), 2000);
      log(`LSP connection attempt ${attempt + 1} failed, retrying in ${delay}ms: ${err.message}`);
      await sleep(delay);
    }
  }
  throw new Error('unreachable');
}

function log(msg: string) {
  outputChannel.appendLine(`[${new Date().toLocaleTimeString()}] ${msg}`);
}

function updateStatusBar() {
  if (client && client.isRunning()) {
    statusBarItem.text = `$(check) Drift LSP`;
    statusBarItem.tooltip = `LSP running on port ${lspPort ?? '?'}`;
    statusBarItem.backgroundColor = undefined;
  } else {
    statusBarItem.text = `$(x) Drift LSP`;
    statusBarItem.tooltip = 'LSP not running';
    statusBarItem.backgroundColor = new vscode.ThemeColor('statusBarItem.warningBackground');
  }
}

// ── LSP lifecycle ──

async function startLsp(context: vscode.ExtensionContext) {
  if (client && client.isRunning()) {
    vscode.window.showInformationMessage('Drift LSP is already running');
    return;
  }

  if (lspStarting) {
    log('LSP start already in progress, skipping');
    return;
  }
  lspStarting = true;

  try {
    const binaryPath = getBinaryPath(context);

    if (!fs.existsSync(binaryPath)) {
      vscode.window.showWarningMessage(
        'Bundled drift-lsp binary not found. Will attempt TCP connection to external server.'
      );
      log('Bundled binary not found, using external server');
    }

    const serverOptions = await createServerOptions(context);
    const clientOptions: LanguageClientOptions = {
      documentSelector: [{ scheme: 'file', language: 'drift' }],
      outputChannel: outputChannel,
      synchronize: {
        configurationSection: 'drift',
        fileEvents: vscode.workspace.createFileSystemWatcher('**/.drift')
      }
    };

    client = new LanguageClient('drift-lsp', 'Drift LSP', serverOptions, clientOptions);
    client.start();
    updateStatusBar();
  } finally {
    lspStarting = false;
  }
}

async function stopLsp() {
  if (serverProcess) {
    serverProcess.kill();
    serverProcess = undefined;
    log('LSP server process terminated');
  }
  if (client) {
    await client.stop();
    log('LSP client stopped');
  }
  lspPort = undefined;
  updateStatusBar();
}

async function restartLsp(context: vscode.ExtensionContext) {
  log('Restarting LSP...');
  await stopLsp();
  await startLsp(context);
  vscode.window.showInformationMessage('Drift LSP client restarted');
}

async function createServerOptions(context: vscode.ExtensionContext): Promise<ServerOptions> {
  const binaryPath = getBinaryPath(context);

  if (fs.existsSync(binaryPath)) {
    lspPort = await findFreePort();

    serverProcess = cp.spawn(binaryPath, ['--port', String(lspPort), '--host', '127.0.0.1'], {
      stdio: ['ignore', 'pipe', 'pipe']
    });

    serverProcess.stdout?.on('data', (data: Buffer) => {
      log(`[lsp-out] ${data.toString().trim()}`);
    });

    serverProcess.stderr?.on('data', (data: Buffer) => {
      log(`[lsp-err] ${data.toString().trim()}`);
    });

    serverProcess.on('error', (err) => {
      log(`LSP process error: ${err.message}`);
      vscode.window.showErrorMessage(`Failed to start Drift LSP server: ${err.message}`);
    });

    serverProcess.on('exit', (code) => {
      log(`LSP process exited with code ${code}`);
    });

    log(`LSP server started on 127.0.0.1:${lspPort}`);
    updateStatusBar();

    return () => connectWithRetry(lspPort!, '127.0.0.1');
  }

  const config = vscode.workspace.getConfiguration('drift');
  const port = config.get<number>('lsp.port', 2099);
  const host = config.get<string>('lsp.host', '127.0.0.1');
  lspPort = port;
  log(`Using external LSP server at ${host}:${port}`);

  return () => connectWithRetry(port, host);
}

// ── check / run ──

function currentFilePath(): string | undefined {
  const editor = vscode.window.activeTextEditor;
  if (!editor) {
    vscode.window.showWarningMessage('No active editor');
    return undefined;
  }
  if (editor.document.languageId !== 'drift') {
    vscode.window.showWarningMessage('Active file is not a Drift Script (.drift)');
    return undefined;
  }
  return editor.document.uri.fsPath;
}

async function runCheck() {
  const filePath = currentFilePath();
  if (!filePath) { return; }

  const driftBin = getDriftBinary();
  log(`Running: ${driftBin} run --check ${filePath}`);

  outputChannel.show(true);

  return new Promise<void>((resolve) => {
    const proc = cp.spawn(driftBin, ['run', '--check', filePath]);
    let stdout = '';
    let stderr = '';

    proc.stdout.on('data', (d: Buffer) => { stdout += d.toString(); });
    proc.stderr.on('data', (d: Buffer) => { stderr += d.toString(); });

    proc.on('error', (err) => {
      log(`Check failed: ${err.message}`);
      vscode.window.showErrorMessage(`Failed to run drift: ${err.message}`);
      resolve();
    });

    proc.on('close', (code) => {
      log(stdout.trim());
      if (stderr) { log(`[stderr] ${stderr.trim()}`); }

      if (code === 0) {
        vscode.window.showInformationMessage('Drift Script check passed');
      } else {
        vscode.window.showErrorMessage('Drift Script check failed — see output for details');
      }
      resolve();
    });
  });
}

async function runScript() {
  const filePath = currentFilePath();
  if (!filePath) { return; }

  const saved = await vscode.window.activeTextEditor?.document.save();
  if (!saved) {
    log('Document saved before run');
  }

  const driftBin = getDriftBinary();
  log(`Running: ${driftBin} run ${filePath}`);
  outputChannel.show(true);

  const proc = cp.spawn(driftBin, ['run', filePath]);
  let stdout = '';

  proc.stdout.on('data', (d: Buffer) => {
    const text = d.toString();
    stdout += text;
    log(text.trimEnd());
  });

  proc.stderr.on('data', (d: Buffer) => {
    log(`[stderr] ${d.toString().trim()}`);
  });

  proc.on('error', (err) => {
    log(`Run failed: ${err.message}`);
    vscode.window.showErrorMessage(`Failed to run drift: ${err.message}`);
  });

  proc.on('close', (code) => {
    log(`Process exited with code ${code}`);
    if (code === 0) {
      vscode.window.showInformationMessage('Drift Script completed successfully');
    } else {
      vscode.window.showErrorMessage(`Drift Script exited with code ${code}`);
    }
  });
}

// ── format ──

class DriftFormattingProvider implements vscode.DocumentFormattingEditProvider {
  async provideDocumentFormattingEdits(
    document: vscode.TextDocument,
    options: vscode.FormattingOptions,
    token: vscode.CancellationToken
  ): Promise<vscode.TextEdit[] | undefined> {
    const clientInstance = client;
    if (!clientInstance || !clientInstance.isRunning()) {
      return undefined;
    }

    try {
      const params = {
        textDocument: { uri: document.uri.toString() },
        options: {
          tabSize: options.tabSize,
          insertSpaces: options.insertSpaces,
        },
      };

      const result = await clientInstance.sendRequest('textDocument/formatting', params, token);
      if (result && Array.isArray(result)) {
        return result.map((edit: any) =>
          new vscode.TextEdit(
            new vscode.Range(
              edit.range.start.line, edit.range.start.character,
              edit.range.end.line, edit.range.end.character
            ),
            edit.newText
          )
        );
      }
    } catch {
      // LSP server doesn't support formatting yet — expected
    }

    return undefined;
  }
}

// ── activate / deactivate ──

export async function activate(context: vscode.ExtensionContext) {
  outputChannel = vscode.window.createOutputChannel('Drift');
  log('Drift extension activating...');

  statusBarItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  statusBarItem.command = 'drift.showOutput';
  context.subscriptions.push(statusBarItem);
  updateStatusBar();

  // Register all command handlers synchronously before starting LSP.
  // If LSP start fails, commands must still be executable.
  context.subscriptions.push(
    vscode.commands.registerCommand('drift.startLsp', () => startLsp(context)),
    vscode.commands.registerCommand('drift.stopLsp', () => stopLsp()),
    vscode.commands.registerCommand('drift.restartLsp', () => restartLsp(context)),
    vscode.commands.registerCommand('drift.check', () => runCheck()),
    vscode.commands.registerCommand('drift.run', () => runScript()),
    vscode.commands.registerCommand('drift.format', () => vscode.commands.executeCommand('editor.action.formatDocument')),
    vscode.commands.registerCommand('drift.showOutput', () => outputChannel.show(true)),
    vscode.languages.registerDocumentFormattingEditProvider('drift', new DriftFormattingProvider())
  );

  // Start LSP in background — don't block activation on it.
  startLsp(context).catch(err => log(`LSP start error: ${err}`));

  log('Drift extension activated');
}

export function deactivate(): Thenable<void> | undefined {
  log('Drift extension deactivating...');
  if (serverProcess) {
    serverProcess.kill();
    serverProcess = undefined;
  }
  if (client) {
    return client.stop();
  }
  return undefined;
}
