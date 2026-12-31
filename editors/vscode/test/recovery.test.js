'use strict';

const assert = require('node:assert/strict');
const { EventEmitter } = require('node:events');
const { PassThrough } = require('node:stream');
const test = require('node:test');
const { runRecovery } = require('../src/recovery');

const owner = {
  executable: '/opt/Code Pursuit/bin/codepursuit', workspaceRoot: '/work/a b',
  configPath: '/personal/config $(ignored).json', sessionId: 'session;1',
  disclosure: { workspace: { workspace_id: 'primary', linked_workspaces: [{ workspace_id: 'linked' }] } },
};
const checkpointId = 'session;1:checkpoint:r2';
const previewId = 'a'.repeat(64);
const childId = 'session;1:rewind:session;1:checkpoint:r2:r9';
const checkpoint = {
  schema_version: 2, session_id: owner.sessionId, checkpoint_id: checkpointId,
  revision: 2, cursor: 3, ledger_entries: 1, managed_mutations: 0, context_epoch: 0,
  workspace_ids: ['linked', 'primary'],
};
const file = { workspace_id: 'linked', path: 'src/工具.js' };
const plan = {
  schema_version: 4, session_id: owner.sessionId, checkpoint_id: checkpointId, checkpoint_revision: 2,
  preview_id: previewId, managed_coverage: 'managed_full', unmanaged_workspace_coverage: 'not_enumerated',
  existing_child_session_id: null, completed_paths: [], discarded_ledger_entries: 5,
  changes: [{ ...file, operation: 'replace', requires_reconciliation: false }],
  blockers: [], limitations: [], outcome: null,
};
const outcome = {
  child_session_id: childId, state: 'completed', managed_paths: 1, completed_paths: [file], unresolved_paths: [],
};
const preview = { action: 'preview', checkpointId };
const apply = { action: 'apply', checkpointId, previewId };

function reply(json, code = 0, stderr = '', signal = null, calls = []) {
  return (...args) => {
    calls.push(args);
    const child = Object.assign(new EventEmitter(), { stdout: new PassThrough(), stderr: new PassThrough() });
    process.nextTick(() => {
      const bytes = Buffer.from(typeof json === 'string' ? json : JSON.stringify(json));
      const split = bytes.indexOf('工') + 1;
      child.stdout.write(bytes.subarray(0, split));
      child.stdout.end(bytes.subarray(split));
      child.stderr.end(stderr);
      child.emit('close', code, signal);
    });
    return child;
  };
}

test('recovery uses the selected owner and pins both IDs on apply, even after a latest preview', async () => {
  const args = ['--config', owner.configPath, '--json'];
  for (const [request, result, command] of [
    [{ action: 'checkpoint' }, checkpoint, ['checkpoint', ...args]],
    [{ action: 'preview', checkpointId: '' }, plan, ['rewind', ...args]],
    [preview, plan, ['rewind', ...args, '--to', checkpointId]],
    [apply, { ...plan, outcome }, ['rewind', ...args, '--to', checkpointId, '--apply', '--confirm-scope', previewId]],
  ]) {
    const calls = [];
    assert.deepEqual(await runRecovery(owner, request, reply(result, 0, '', null, calls)), result);
    assert.deepEqual(calls, [[owner.executable, [...command, owner.sessionId],
      { cwd: owner.workspaceRoot, shell: false, stdio: ['ignore', 'pipe', 'pipe'] }]]);
  }
});

test('a missing selection or confirmation never launches a write or falls back to latest', async () => {
  const calls = [];
  for (const request of [{ action: 'other' }, { ...apply, checkpointId: '' }, { ...apply, previewId: undefined }]) {
    await assert.rejects(runRecovery(owner, request, reply('', 0, '', null, calls)));
  }
  assert.equal(calls.length, 0);
});

test('preview preserves blockers, limitations and previous progress, and distinguishes no checkpoint', async () => {
  const blocked = { ...plan, changes: [], managed_coverage: 'blocked', blockers: [{ ...file, kind: 'workspace_drift' }] };
  assert.deepEqual(await runRecovery(owner, preview, reply(blocked, 4)), blocked);
  await assert.rejects(runRecovery(owner, apply, reply(blocked, 4)), { result: blocked, message: /blocked/i });
  const partial = { ...plan, managed_coverage: 'managed_only', limitations: [{ kind: 'external_effect', operation: 'send' }] };
  assert.deepEqual(await runRecovery(owner, preview, reply(partial)), partial);
  await assert.rejects(runRecovery(owner, { action: 'preview' },
    reply('', 4, 'codepursuit: rewind.action_required: Session has no checkpoint. Create one or pass --to')), /no checkpoint/i);
});

test('a completed child reported with exit 4 is a stale confirmation, never a fresh success', async () => {
  const previous = { ...plan, preview_id: 'b'.repeat(64), existing_child_session_id: childId,
    completed_paths: [file], changes: [], outcome };
  assert.deepEqual(await runRecovery(owner, preview, reply(previous)), previous);
  await assert.rejects(runRecovery(owner, apply, reply(previous, 4)), { result: previous, message: /preview/i });
});

test('partial writes report unresolved paths on apply and on the next preview', async () => {
  for (const state of ['conflict', 'recovery_required']) {
    const partial = { ...plan, outcome: { ...outcome, state, managed_paths: 0, completed_paths: [], unresolved_paths: [file] } };
    await assert.rejects(runRecovery(owner, apply, reply(partial, 4)), { result: partial });
    const reopened = { ...partial, managed_coverage: 'blocked', existing_child_session_id: childId };
    assert.deepEqual(await runRecovery(owner, preview, reply(reopened, 4)), reopened);
  }
});

test('unrelated or incomplete plans cannot be confirmed', async () => {
  for (const fields of [
    { schema_version: 3 }, { session_id: 'other' }, { checkpoint_id: 'other' }, { preview_id: '' },
    { blockers: null }, { limitations: [{ kind: 'external_effect', operation: 'publish' }] },
    { limitations: [null] }, { completed_paths: [{ ...file, workspace_id: 'other' }] },
    { changes: [{ ...plan.changes[0], operation: 'move', destination: '../outside' }] },
    { changes: [{ ...plan.changes[0], operation: 'move' }] },
    { changes: [{ ...plan.changes[0], path: '/outside' }] },
    { existing_child_session_id: 'other', outcome }, { managed_coverage: 'blocked' },
  ]) await assert.rejects(runRecovery(owner, preview, reply({ ...plan, ...fields })));
  for (const fields of [{ session_id: 'other' }, { workspace_ids: ['other'] }, { revision: -1 }]) {
    await assert.rejects(runRecovery(owner, { action: 'checkpoint' }, reply({ ...checkpoint, ...fields })), { name: 'OutcomeUnknown' });
  }
});

test('an unconfirmed write stays unknown and is never replayed', async () => {
  for (const [json, code, signal] of [
    ['{', 0], [plan, 0], [{ ...plan, outcome, preview_id: 'b'.repeat(64) }, 0],
    [{ ...plan, outcome: { ...outcome, child_session_id: owner.sessionId } }, 0],
    [{ ...plan, outcome: { ...outcome, child_session_id: 'unrelated-session' } }, 0],
    [{ ...plan, outcome: { ...outcome, completed_paths: [{ ...file, path: 'other.js' }] } }, 0],
    [{ ...plan, outcome: { ...outcome, unresolved_paths: [file] } }, 0],
    [{ ...plan, outcome }, null, 'SIGINT'], ['', 130], ['', 3],
  ]) {
    const calls = [];
    await assert.rejects(runRecovery(owner, apply, reply(json, code, '', signal, calls)), { name: 'OutcomeUnknown' });
    assert.equal(calls.length, 1);
  }
});

test('preview cancellation, launch errors and redacted CLI failures are distinct', async () => {
  await assert.rejects(runRecovery(owner, preview, reply('', null, '', 'SIGINT')), { name: 'AbortError' });
  await assert.rejects(runRecovery(owner, apply, () => {
    const child = Object.assign(new EventEmitter(), { stdout: new PassThrough(), stderr: new PassThrough() });
    process.nextTick(() => child.emit('error', Object.assign(new Error('spawn failed'), { code: 'ENOENT' })));
    return child;
  }), /ENOENT/);
  await assert.rejects(runRecovery(owner, preview, reply('', 3, 'codepursuit: rewind failed: token=TOPSECRET')),
    error => /rewind failed/.test(error.message) && !error.message.includes('TOPSECRET'));
});
