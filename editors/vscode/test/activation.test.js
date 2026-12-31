'use strict';

const assert = require('node:assert/strict');
const test = require('node:test');
const { disclosure } = require('./disclosure');
const manifest = require('../package.json');
const extension = require('..');

// Supply the VS Code API only to the extension entry point. Run its real activate().
function activateHost(t, kind = 1, sideBySide = true) {
  const handlers = new Map();
  const providers = new Map();
  const output = [];
  const subscriptions = [];
  const vscode = {
    Uri: { parse(value) {
      const uri = new URL(value);
      return { scheme: uri.protocol.slice(0, -1), path: uri.pathname };
    } },
    window: {
      activeColorTheme: { kind },
      createOutputChannel(name) {
        assert.equal(name, 'CodePursuit');
        return { appendLine(line) { output.push(line); }, dispose() {} };
      },
      showErrorMessage(message) { assert.fail(message); },
    },
    commands: {
      registerCommand(id, handler) {
        assert.ok(!handlers.has(id), id);
        handlers.set(id, handler);
        return { dispose: () => handlers.delete(id) };
      },
    },
    workspace: {
      isTrusted: true,
      textDocuments: [],
      getConfiguration(section) {
        return { get(key) { if (section === 'diffEditor' && key === 'renderSideBySide') return sideBySide; } };
      },
      registerTextDocumentContentProvider(scheme, provider) {
        providers.set(scheme, provider);
        return { dispose: () => providers.delete(scheme) };
      },
    },
  };
  const entry = require.cache[require.resolve('..')];
  const load = entry.require.bind(entry);
  const injected = t.mock.method(entry, 'require', id => id === 'vscode' ? vscode : load(id));
  t.after(() => { for (const subscription of subscriptions) subscription.dispose(); });
  const client = extension.activate({ subscriptions, workspaceState: new Map() });
  injected.mock.restore();
  return { client, vscode, handlers, providers, output };
}

test('the palette, activation events and registered handlers expose the same commands', (t) => {
  const { handlers } = activateHost(t);
  const commands = ['askContinue', 'checkpoint', 'interrupt', 'release', 'rewind', 'switchWorkspace']
    .map(name => `codepursuit.${name}`);
  assert.deepEqual(manifest.contributes.commands.map(item => item.command).sort(), commands);
  assert.deepEqual([...manifest.activationEvents].sort(), commands.map(id => `onCommand:${id}`));
  assert.deepEqual([...handlers.keys()].sort(), commands);
  for (const { command, title } of manifest.contributes.commands) {
    assert.match(title, /^CodePursuit: \S/);
    assert.equal(typeof handlers.get(command), 'function');
  }
});

test('workspace and history commands call the matching controller actions', async (t) => {
  const { client, handlers } = activateHost(t);
  const actions = ['switchWorkspace', 'checkpoint', 'rewind'];
  const calls = [];
  for (const action of actions) {
    assert.equal(typeof client[action], 'function', action);
    t.mock.method(client, action, () => calls.push(action));
  }
  for (const action of actions) await handlers.get(`codepursuit.${action}`)();
  assert.deepEqual(calls, actions);
});

test('only Ask / Continue has a default chord, scoped to a trusted editable editor', () => {
  assert.deepEqual(manifest.contributes.keybindings, [{
    command: 'codepursuit.askContinue',
    key: 'ctrl+k ctrl+alt+p',
    when: 'editorTextFocus && !editorReadonly && !terminalFocus && isWorkspaceTrusted && workbenchState != empty',
  }]);
});

test('invoking Ask / Continue directly in an untrusted workspace still stops before connecting', async (t) => {
  const { vscode, handlers, output } = activateHost(t);
  vscode.workspace.isTrusted = false;
  const errors = [];
  vscode.window.showErrorMessage = message => errors.push(message);
  await handlers.get('codepursuit.askContinue')();
  assert.match(errors.join('\n'), /trusted.*workspace/i);
  assert.match(output.join('\n'), /trusted.*workspace/i);
});

for (const [theme, kind] of [['Light', 1], ['Dark', 2], ['HighContrast', 3]]) {
  for (const sideBySide of [false, true]) {
    test(`Ask / Continue delegates the read-only ${sideBySide ? 'side-by-side' : 'inline'} diff and Output to the ${theme} host`, async (t) => {
      const { client, vscode, handlers, providers, output } = activateHost(t, kind, sideBySide);
      const approval = { approval_id: 'approval-1', tool_call_id: 'tool-1', intent_digest: 'digest-1' };
      const snapshot = { revision: 7, turn: { turn_id: 'turn-1', state: 'active', pending_approvals: [approval] } };
      const managed = {
        status: 'text', operation: 'replace', workspace_id: 'primary', path: 'src/greeting.txt',
        before_text: 'hello\n', after_text: '你好\n',
      };
      const decisions = [];
      client.ensureOwner = async () => ({
        workspaceRoot: '/project',
        disclosure: disclosure({ credential: { environment_variable: 'TEST_KEY' } }),
        snapshot,
        async observe() { return snapshot; },
        async query(command) {
          assert.equal(command, 'command.preview_approval');
          return { payload: {
            ...approval, revision: snapshot.revision, managed_preview: managed,
            tool: { ...approval, operation: 'workspace.managed_mutation.v1', state: 'awaiting_approval' },
          } };
        },
        async sendControl(...args) { decisions.push(args); },
      });
      client.watchTurn = () => {};
      const docs = new Map();
      vscode.workspace.openTextDocument = async uri => {
        assert.equal(uri.scheme, 'codepursuit-preview');
        const text = await providers.get(uri.scheme).provideTextDocumentContent(uri);
        docs.set(uri, text);
        return { uri };
      };
      const actions = [];
      vscode.commands.executeCommand = async (id, left, right, title, options) => {
        assert.equal(id, 'vscode.diff');
        assert.match(title, /src\/greeting\.txt/);
        // Leave layout and theme to VS Code, including inline mode and high contrast.
        assert.deepEqual(options, { preview: true });
        assert.deepEqual([docs.get(left), docs.get(right)], [managed.before_text, managed.after_text]);
        actions.push(id);
      };
      vscode.window.showQuickPick = async items => {
        actions.push(items.map(item => item.value));
        return undefined; // Escape keeps the decision pending.
      };
      await handlers.get('codepursuit.askContinue')();
      assert.deepEqual(actions, ['vscode.diff', ['allow', 'deny']]);
      assert.deepEqual(decisions, []);
      assert.match(output.join('\n'), /\[diff\] Read-only preview opened for replace src\/greeting\.txt/);
      assert.doesNotMatch(output.join('\n'), /hello|你好/);
    });
  }
}
