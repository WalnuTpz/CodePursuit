'use strict';

// Drive the editor's actual pipe client, without a VS Code desktop.
const assert = require('node:assert/strict');
const { spawn, spawnSync } = require('node:child_process');
const { readFileSync } = require('node:fs');
const { resolve } = require('node:path');
const { OwnerClient } = require(resolve('editors/vscode/src/owner.js'));

function launch(executable, configPath) {
  const { session_id: sessionId, workspace_root: workspaceRoot } = JSON.parse(readFileSync(configPath));
  return OwnerClient.launch({ spawnImpl: spawn, executable, configPath, sessionId, workspaceRoot });
}

async function preview(owner) {
  const disclosure = await owner.waitForDisclosure();
  assert.equal(disclosure.approval_authority, 'local');
  assert.equal(disclosure.workspace.root, owner.workspaceRoot);
  const start = await owner.observe();
  const { turn } = start;
  if (!turn.pending_approvals.length) return { start };
  assert.equal(turn.pending_approvals.length, 1);
  const { approval_id, intent_digest } = turn.pending_approvals[0];
  const binding = { approval_id, intent_digest, expected_revision: start.revision };
  const { payload } = await owner.query('command.preview_approval', binding, turn.turn_id);
  assert.equal(payload.approval_id, approval_id);
  assert.equal(payload.intent_digest, intent_digest);
  assert.equal(payload.revision, start.revision);
  assert.equal(payload.managed_preview.path, 'summary.txt');
  assert.equal(payload.managed_preview.after_text, 'total=42\n');

  return { start, binding, change: payload.managed_preview };
}

function submitDenial(owner, binding, turnId) {
  return owner.sendControl('command.approval', {
    ...binding, decision: 'Deny', rejection_note: 'Keep the project unchanged.',
  }, turnId);
}

async function settlement(owner, turnId) {
  const settled = await owner.waitForTerminal(turnId);
  assert.deepEqual(settled.turn.pending_approvals, []);
  return settled;
}

async function review() {
  const [, , executable, configPath, expectedState] = process.argv;
  const owner = launch(executable, configPath);
  try {
    const { sessionId, workspaceRoot } = owner;
    const { start, binding } = await preview(owner);
    const { turn } = start;
    const { approval_id } = binding;
    const options = { cwd: workspaceRoot, encoding: 'utf8', timeout: 5000 };
    const reader = spawnSync(executable, ['inspect', '--config', configPath, '--json', sessionId], options);
    assert.equal(reader.status, 0, reader.stderr);
    const view = JSON.parse(reader.stdout);
    assert.equal(view.session_id, sessionId);
    assert.deepEqual(view.runtime.turn, turn);
    assert.equal(view.runtime.revision, start.revision);
    const contender = spawnSync(executable, ['headless', configPath, '--session', sessionId], options);
    assert.equal(contender.status, 3, contender.stderr);
    assert.match(contender.stderr, /Session already has a writer/);
    assert.deepEqual(contender.stdout.trim().split('\n').map(line => JSON.parse(line).kind),
      ['invocation.disclosure']);

    assert.deepEqual(await owner.observe(), start);
    await submitDenial(owner, binding, turn.turn_id);
    const settled = await settlement(owner, turn.turn_id);
    assert.equal(settled.turn.state, expectedState);
    await owner.releaseInput();
    console.log(JSON.stringify({ approval_id, revision: settled.revision }));
  } finally {
    if (owner.child.exitCode === null && owner.child.signalCode === null) owner.child.kill();
  }
}

module.exports = { launch, preview, submitDenial, settlement };

if (require.main === module) {
  review().catch(error => {
    console.error(error);
    process.exitCode = 1;
  });
}
