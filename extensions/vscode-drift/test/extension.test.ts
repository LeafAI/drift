import * as assert from 'assert';
import * as fs from 'fs';
import * as path from 'path';

suite('Drift Script VSCode Extension Tests', () => {
  const extensionRoot = path.resolve(__dirname, '../../');

  test('Token Allocation: Syntax grammar should define all required token scopes', () => {
    const grammarPath = path.join(extensionRoot, 'syntaxes/drift.tmLanguage.json');
    const grammar = JSON.parse(fs.readFileSync(grammarPath, 'utf8'));

    assert.strictEqual(grammar.scopeName, 'source.drift', 'Grammar should have correct scope name');
    assert.ok(grammar.patterns.length > 0, 'Grammar should have patterns');

    const repo = grammar.repository;
    assert.ok(repo.comments, 'Grammar should define comments');
    assert.ok(repo.keywords, 'Grammar should define keywords');
    assert.ok(repo.types, 'Grammar should define types');
    assert.ok(repo.strings, 'Grammar should define strings');
    assert.ok(repo['template-literals'], 'Grammar should define template literals');
    assert.ok(repo.numbers, 'Grammar should define numbers');
    assert.ok(repo.punctuation, 'Grammar should define punctuation');
    assert.ok(repo.operators, 'Grammar should define operators');
    assert.ok(repo.identifiers, 'Grammar should define identifiers');
  });

  test('Token Allocation: Keywords should include all required tokens', () => {
    const grammarPath = path.join(extensionRoot, 'syntaxes/drift.tmLanguage.json');
    const grammar = JSON.parse(fs.readFileSync(grammarPath, 'utf8'));

    const keywordsPattern = grammar.repository.keywords.patterns;
    const allKeywords = keywordsPattern.map((p: any) => p.match).join('|');

    const requiredKeywords = ['let', 'const', 'function', 'async', 'await', 'if', 'for', 'while', 'return', 'throw', 'try', 'import', 'export'];
    requiredKeywords.forEach(keyword => {
      assert.ok(allKeywords.includes(keyword), `Grammar should include keyword: ${keyword}`);
    });
  });

  test('Token Allocation: Types should include all type annotations', () => {
    const grammarPath = path.join(extensionRoot, 'syntaxes/drift.tmLanguage.json');
    const grammar = JSON.parse(fs.readFileSync(grammarPath, 'utf8'));

    const typesPattern = grammar.repository.types.patterns[0].match;
    const requiredTypes = ['string', 'number', 'boolean', 'object', 'array', 'any', 'void'];

    requiredTypes.forEach(type => {
      assert.ok(typesPattern.includes(type), `Grammar should include type: ${type}`);
    });
  });

  test('Bracket Matching: Language configuration should define bracket pairs', () => {
    const configPath = path.join(extensionRoot, 'language-configuration.json');
    const config = JSON.parse(fs.readFileSync(configPath, 'utf8'));

    const expectedBrackets = [
      ['{', '}'],
      ['[', ']'],
      ['(', ')']
    ];

    assert.deepStrictEqual(config.brackets, expectedBrackets, 'Should define correct bracket pairs');
    assert.ok(config.brackets.length >= 3, 'Should have at least 3 bracket pair types');
  });

  test('Bracket Matching: Auto-closing pairs should include all bracket types and quotes', () => {
    const configPath = path.join(extensionRoot, 'language-configuration.json');
    const config = JSON.parse(fs.readFileSync(configPath, 'utf8'));

    const autoClosingPairs = config.autoClosingPairs;
    const expectedPairs = [
      ['{', '}'],
      ['[', ']'],
      ['(', ')'],
      ['"', '"'],
      ["'", "'"],
      ['`', '`']
    ];

    expectedPairs.forEach(pair => {
      const found = autoClosingPairs.some((p: string[]) => p[0] === pair[0] && p[1] === pair[1]);
      assert.ok(found, `Auto-closing pairs should include: ${pair[0]}${pair[1]}`);
    });
  });

  test('Bracket Matching: Surrounding pairs should match auto-closing pairs', () => {
    const configPath = path.join(extensionRoot, 'language-configuration.json');
    const config = JSON.parse(fs.readFileSync(configPath, 'utf8'));

    assert.deepStrictEqual(
      config.surroundingPairs,
      config.autoClosingPairs,
      'Surrounding pairs should match auto-closing pairs'
    );
  });

  test('Snippet Expansion: Snippets file should contain all required snippets', () => {
    const snippetsPath = path.join(extensionRoot, 'snippets/drift.json');
    const snippets = JSON.parse(fs.readFileSync(snippetsPath, 'utf8'));

    const requiredSnippets = [
      'Let Statement',
      'Const Statement',
      'Function Declaration',
      'Async Function Declaration',
      'If Statement',
      'If-Else Statement',
      'For-Of Loop',
      'While Loop',
      'Try-Catch',
      'Import Statement',
      'Export Statement',
      'Console Log',
      'Return Statement'
    ];

    requiredSnippets.forEach(snippetName => {
      assert.ok(snippets[snippetName], `Snippets should include: ${snippetName}`);
    });
  });

  test('Snippet Expansion: Each snippet should have prefix, body, and description', () => {
    const snippetsPath = path.join(extensionRoot, 'snippets/drift.json');
    const snippets = JSON.parse(fs.readFileSync(snippetsPath, 'utf8'));

    Object.entries(snippets).forEach(([name, snippet]: [string, any]) => {
      assert.ok(snippet.prefix, `Snippet "${name}" should have a prefix`);
      assert.ok(Array.isArray(snippet.body), `Snippet "${name}" should have a body array`);
      assert.ok(snippet.body.length > 0, `Snippet "${name}" body should not be empty`);
      assert.ok(snippet.description, `Snippet "${name}" should have a description`);
    });
  });

  test('Snippet Expansion: Function snippet should have correct structure', () => {
    const snippetsPath = path.join(extensionRoot, 'snippets/drift.json');
    const snippets = JSON.parse(fs.readFileSync(snippetsPath, 'utf8'));

    const funcSnippet = snippets['Function Declaration'];
    assert.ok(funcSnippet.body.includes('function ${1:name}(${2:params}) {'), 'Function snippet should have declaration');
    assert.ok(funcSnippet.body.includes('}'), 'Function snippet should have closing brace');
  });

  test('LSP Activation: package.json should have correct activation events', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    assert.ok(Array.isArray(pkg.activationEvents), 'activationEvents should be an array');
    assert.ok(pkg.activationEvents.includes('onLanguage:drift'), 'Should activate on drift language');
  });

  test('LSP Activation: Extension should contribute drift language', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    const languages = pkg.contributes.languages;
    assert.ok(Array.isArray(languages), 'Should contribute languages');
    
    const driftLang = languages.find((l: any) => l.id === 'drift');
    assert.ok(driftLang, 'Should contribute drift language');
    assert.deepStrictEqual(driftLang.extensions, ['.drift'], 'Should associate .drift files');
    assert.strictEqual(driftLang.configuration, './language-configuration.json', 'Should reference language config');
  });

  test('LSP Activation: Extension should contribute grammar', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    const grammars = pkg.contributes.grammars;
    assert.ok(Array.isArray(grammars), 'Should contribute grammars');
    
    const driftGrammar = grammars.find((g: any) => g.language === 'drift');
    assert.ok(driftGrammar, 'Should contribute drift grammar');
    assert.strictEqual(driftGrammar.scopeName, 'source.drift', 'Should have correct scope name');
    assert.strictEqual(driftGrammar.path, './syntaxes/drift.tmLanguage.json', 'Should reference grammar file');
  });

  test('LSP Activation: Extension should have LSP client dependency', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    assert.ok(pkg.dependencies['vscode-languageclient'], 'Should have vscode-languageclient dependency');
  });

  test('LSP Activation: Source file should export activate and deactivate functions', () => {
    const extPath = path.join(extensionRoot, 'src/extension.ts');
    const extContent = fs.readFileSync(extPath, 'utf8');

    assert.ok(extContent.includes('export function activate'), 'Should export activate function');
    assert.ok(extContent.includes('export function deactivate'), 'Should export deactivate function');
  });

  test('LSP Activation: Extension should spawn bundled binary or fall back to TCP', () => {
    const extPath = path.join(extensionRoot, 'src/extension.ts');
    const extContent = fs.readFileSync(extPath, 'utf8');

    assert.ok(extContent.includes('2099'), 'Should reference default port 2099');
    assert.ok(extContent.includes('net.connect'), 'Should use net.connect for TCP connection');
    assert.ok(extContent.includes('LanguageClient'), 'Should use LanguageClient');
    assert.ok(extContent.includes('child_process'), 'Should use child_process for spawning binary');
    assert.ok(extContent.includes('getBinaryPath'), 'Should resolve bundled binary path');
    assert.ok(extContent.includes('findFreePort'), 'Should find a free port dynamically');
  });

  test('Extension Packaging: package.json should have required fields', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    assert.ok(pkg.name, 'Should have name');
    assert.ok(pkg.displayName, 'Should have displayName');
    assert.ok(pkg.description, 'Should have description');
    assert.ok(pkg.version, 'Should have version');
    assert.ok(pkg.publisher, 'Should have publisher');
    assert.ok(pkg.engines.vscode, 'Should have vscode engine version');
    assert.ok(pkg.main, 'Should have main entry point');
  });

  test('Extension Packaging: package.json should have correct scripts', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    assert.ok(pkg.scripts.compile, 'Should have compile script');
    assert.ok(pkg.scripts.watch, 'Should have watch script');
    assert.ok(pkg.scripts.test, 'Should have test script');
    assert.ok(pkg.scripts.package, 'Should have package script');
    assert.ok(pkg.scripts['vscode:prepublish'], 'Should have vscode:prepublish script');
  });

  test('Extension Packaging: All referenced files should exist', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    const filesToCheck = [
      path.join(extensionRoot, pkg.main.replace('./out', './src').replace('.js', '.ts')),
      path.join(extensionRoot, pkg.contributes.languages[0].configuration),
      path.join(extensionRoot, pkg.contributes.grammars[0].path),
      path.join(extensionRoot, pkg.contributes.snippets[0].path),
      path.join(extensionRoot, 'tsconfig.json')
    ];

    filesToCheck.forEach(filePath => {
      assert.ok(fs.existsSync(filePath), `File should exist: ${filePath}`);
    });
  });

  test('Extension Packaging: Should have vsce as devDependency', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    assert.ok(pkg.devDependencies['@vscode/vsce'], 'Should have vsce devDependency for packaging');
  });

  test('Extension Packaging: Categories should include valid VSCode categories', () => {
    const pkgPath = path.join(extensionRoot, 'package.json');
    const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));

    const validCategories = ['Programming Languages', 'Snippets', 'Linters', 'Formatters'];
    pkg.categories.forEach((cat: string) => {
      assert.ok(validCategories.includes(cat), `Category "${cat}" should be a valid VSCode category`);
    });
  });
});
