import * as vscode from 'vscode';
import * as net from 'net';
import {
  LanguageClient,
  LanguageClientOptions,
  ServerOptions,
  StreamInfo
} from 'vscode-languageclient/node';

let client: LanguageClient;

export function activate(context: vscode.ExtensionContext) {
  const config = vscode.workspace.getConfiguration('drift');
  const port = config.get<number>('lsp.port', 2099);
  const host = config.get<string>('lsp.host', '127.0.0.1');

  const serverOptions: ServerOptions = function(): Promise<StreamInfo> {
    return new Promise((resolve, reject) => {
      const socket = net.connect(port, host, () => {
        resolve({
          reader: socket,
          writer: socket
        });
      });

      socket.on('error', (err) => {
        vscode.window.showErrorMessage(
          `Failed to connect to Drift LSP server at ${host}:${port}. ` +
          `Please ensure the server is running. Error: ${err.message}`
        );
        reject(err);
      });
    });
  };

  const clientOptions: LanguageClientOptions = {
    documentSelector: [{ scheme: 'file', language: 'drift' }],
    synchronize: {
      configurationSection: 'drift',
      fileEvents: vscode.workspace.createFileSystemWatcher('**/.drift')
    }
  };

  client = new LanguageClient(
    'drift-lsp',
    'Drift LSP',
    serverOptions,
    clientOptions
  );

  client.start();

  const disposable = vscode.commands.registerCommand('drift.restartLsp', () => {
    if (client) {
      client.stop().then(() => {
        client.start();
        vscode.window.showInformationMessage('Drift LSP client restarted');
      });
    }
  });

  context.subscriptions.push(disposable);
}

export function deactivate(): Thenable<void> | undefined {
  if (client) {
    return client.stop();
  }
  return undefined;
}
