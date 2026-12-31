'use strict';

const assert = require('node:assert/strict');
const { disclosure } = require('./disclosure');
const { EventEmitter } = require('node:events');
const { PassThrough, Writable } = require('node:stream');
const test = require('node:test');
const { OwnerClient, committedItems, redactStderr, safeProblemMessage } = require('../src/owner');
const { MAX_ITEM_PAGE_BYTES, MAX_JSONL_BYTES, PROTOCOL } = require('../src/protocol');

function fakeChild() {
  const child = new EventEmitter();
  child.stdout = new PassThrough();
  child.stderr = new PassThrough();
  child.stdin = Object.assign(new EventEmitter(), {
    destroyed: false,
    ended: false,
    writes: [],
    write(value, callback) {
      this.writes.push(String(value));
      if (callback) callback();
      return true;
    },
    end() { this.ended = true; },
  });
  return child;
}

function makeFrame(kind, payload, { turnId = null, cursor = 0, sessionId = 'session-test', sequence = null } = {}) {
  return `${JSON.stringify({
    protocol: PROTOCOL,
    kind,
    required: true,
    session_id: sessionId,
    turn_id: turnId,
    sequence,
    cursor,
    payload: kind === 'invocation.disclosure' ? disclosure(payload) : payload,
  })}\n`;
}

function durable(sequence, kind, payload = {}, turnId = 'turn-replay') {
  return makeFrame('event.durable', {
    schema_version: { major: 1, minor: 5 },
    event_id: `event-${sequence}`,
    session_id: 'session-test',
    turn_id: turnId,
    sequence,
    timestamp: { unix_milliseconds: 0, source: 'test' },
    canonical_digest_input_version: 1,
    event: { kind, payload },
  }, { turnId, sequence, cursor: sequence });
}

function durableReference(sequence, eventKind, turnId = 'turn-replay') {
  return makeFrame('event.durable_reference', {
    event_kind: eventKind,
    item: { kind: 'event', sequence },
  }, { turnId, sequence, cursor: sequence });
}

function cleanChild(t, child) {
  t.after(() => {
    child.stdin.end();
    child.stdout.destroy();
    child.stderr.destroy();
  });
}

function launchFake(child = fakeChild(), disclosureCursor = 0) {
  const spawnCalls = [];
  const owner = OwnerClient.launch({
    spawnImpl: (executable, args, options) => {
      spawnCalls.push({ executable, args, options });
      return child;
    },
    executable: '/opt/codepursuit/bin/codepursuit',
    configPath: '/home/user/.config/codepursuit.json',
    sessionId: 'session-test',
    workspaceRoot: '/home/user/project',
  });
  child.stdout.write(makeFrame('invocation.disclosure', { workspace: { root: '/home/user/project' } }, { cursor: disclosureCursor }));
  return { owner, child, spawnCalls };
}

function ack(child, commandId, { turnId = null, cursor = 0 } = {}) {
  child.stdout.write(makeFrame('command.ack', { command_id: commandId }, { turnId, cursor }));
}

function snapshot(child, revision, turn = null, cursor = 1, observation = undefined) {
  const payload = { revision, turn };
  if (observation !== undefined) payload.current_attempt_observation = observation;
  child.stdout.write(makeFrame('snapshot', payload, { cursor }));
}

async function assertStdinFailureMarksUnknown({ owner, child, send, writeCount, streamError, triggerFailure }) {
  const notifications = [];
  owner.on('unknown', (message) => notifications.push(message));
  const pending = send();
  if (triggerFailure) triggerFailure();
  await assert.rejects(pending, /Headless owner stdin failed; no request was replayed/);
  if (streamError) await streamError;

  assert.equal(owner.state, 'unknown');
  assert.equal(notifications.length, 1, 'the failure path emits one unknown transition');
  assert.ok(child.stdin.ended || child.stdin.writableEnded || child.stdin.destroyed, 'unknown closes the input stream');
  const writesBeforeRetry = writeCount();
  await assert.rejects(
    owner.sendControl('command.start_turn', { input: 'retry' }, 'turn-retry'),
    /not available/,
  );
  assert.equal(writeCount(), writesBeforeRetry, 'the owner does not write or replay a later request');
  assert.equal(owner.exitResult, null, 'unknown does not imply the child process has closed');
  child.emit('close', 1, null);
  assert.deepEqual(owner.exitResult, { code: 1, signal: null });
  return notifications;
}

test('launch uses an argument vector, shell=false, and lets Node inherit the host environment', async () => {
  const { owner, spawnCalls } = launchFake();
  await owner.waitForDisclosure(100);
  assert.deepEqual(spawnCalls[0].args, [
    'headless', '/home/user/.config/codepursuit.json', '--session', 'session-test', '--local-approvals',
  ]);
  assert.equal(spawnCalls[0].options.shell, false);
  assert.deepEqual(spawnCalls[0].options.stdio, ['pipe', 'pipe', 'pipe']);
  assert.equal(Object.hasOwn(spawnCalls[0].options, 'env'), false);
});

for (const order of ['ack-then-snapshot', 'earlier-snapshot-before-ack']) {
  test(`observe resolves with the snapshot after its acknowledgement (${order})`, async (t) => {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const observed = owner.observe();
    const request = JSON.parse(child.stdin.writes.at(-1));
    assert.equal(request.kind, 'command.observe');
    assert.equal(request.cursor, 0);
    const observation = {
      attempt_id: 'capacity-attempt',
      outcome: 'completed',
      response_rejection: { kind: 'replay_capacity_exceeded', actual_bytes: 300000, limit_bytes: 262144 },
    };

    if (order === 'ack-then-snapshot') {
      ack(child, request.payload.command_id);
      assert.equal(owner.snapshot, null);
      snapshot(child, 7, null, 2, observation);
    } else {
      snapshot(child, 7, null, 2);
      let completed = false;
      observed.then(() => { completed = true; });
      await new Promise((resolve) => setImmediate(resolve));
      assert.equal(completed, false);
      ack(child, request.payload.command_id);
      await new Promise((resolve) => setImmediate(resolve));
      assert.equal(completed, false, 'an earlier command can still be publishing its snapshot');
      snapshot(child, 8, null, 3, observation);
    }
    const result = await observed;
    assert.equal(result.revision, order === 'ack-then-snapshot' ? 7 : 8);
    assert.deepEqual(result.current_attempt_observation, observation);
    assert.equal(owner.initialObservationConfirmed, true);
    const nextObservation = owner.observe();
    const nextRequest = JSON.parse(child.stdin.writes.at(-1));
    ack(child, nextRequest.payload.command_id, { cursor: 3 });
    snapshot(child, 9, null, 3);
    await nextObservation;
    assert.equal(nextRequest.cursor, 0, 'snapshots do not consume durable events');
  });
}

test('owner observes an assistant text capacity rejection', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  await owner.waitForDisclosure(100);
  const pending = owner.observe();
  const request = JSON.parse(child.stdin.writes.at(-1));
  const observation = {
    attempt_id: 'capacity-attempt', outcome: 'completed',
    response_rejection: { kind: 'assistant_text_capacity_exceeded', actual_bytes: 65537, limit_bytes: 65536 },
  };
  ack(child, request.payload.command_id);
  snapshot(child, 2, null, 3, observation);
  assert.deepEqual((await pending).current_attempt_observation, observation);
});

test('owner rejects invalid assistant text capacity rejection fields', async (t) => {
  const rejection = { kind: 'assistant_text_capacity_exceeded', actual_bytes: 65537, limit_bytes: 65536 };
  const good = { attempt_id: 'capacity-attempt', outcome: 'completed', response_rejection: rejection };
  for (const observation of [
    { ...good, response_rejection: { ...rejection, kind: 'future_capacity_exceeded' } },
    { ...good, response_rejection: { ...rejection, kind: null } },
    { ...good, response_rejection: { ...rejection, kind: [] } },
    { ...good, response_rejection: { ...rejection, extra: true } },
    { ...good, response_rejection: { kind: rejection.kind, actual_bytes: 65537 } },
    { ...good, response_rejection: { ...rejection, actual_bytes: '65537' } },
    { ...good, response_rejection: { ...rejection, actual_bytes: true } },
    { ...good, response_rejection: { ...rejection, actual_bytes: -1 } },
    { ...good, response_rejection: { ...rejection, limit_bytes: 65536.5 } },
    { ...good, response_rejection: { ...rejection, limit_bytes: null } },
    { ...good, dispatch_not_started: { reason: 'not sent', truncated: false } },
  ]) {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const pending = owner.observe();
    snapshot(child, 2, null, 3, observation);
    await assert.rejects(pending, /invalid current attempt observation/);
    assert.equal(owner.state, 'unknown');
  }
});

test('owner accepts not-sent facts and rejects ambiguous or impossible snapshot observations', async (t) => {
  const good = { attempt_id: 'not-sent-attempt', outcome: null, dispatch_not_started: { reason: 'budget exhausted', truncated: true } };
  for (const reason of ['', 'a'.repeat(1024), `${'界'.repeat(341)}x`]) {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const pending = owner.observe();
    const request = JSON.parse(child.stdin.writes.at(-1));
    ack(child, request.payload.command_id);
    const valid = { ...good, dispatch_not_started: { reason, truncated: false } };
    snapshot(child, 2, null, 3, valid);
    assert.deepEqual((await pending).current_attempt_observation, valid);
  }
  const rejection = { kind: 'replay_capacity_exceeded', actual_bytes: 300000, limit_bytes: 262144 };
  for (const observation of [
    { attempt_id: 'a', outcome: null },
    { ...good, response_rejection: rejection },
    { ...good, outcome: 'failed' },
    { ...good, dispatch_not_started: null },
    { ...good, response_rejection: null },
    { ...good, dispatch_not_started: { reason: 'x', truncated: false, extra: true } },
    { ...good, dispatch_not_started: { reason: 'x', truncated: 1 } },
    { ...good, dispatch_not_started: { reason: '界'.repeat(342), truncated: true } },
  ]) {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const pending = owner.observe();
    snapshot(child, 2, null, 3, observation);
    await assert.rejects(pending, /invalid current attempt observation/);
    assert.equal(owner.state, 'unknown');
  }
});

test('owner strictly parses an independent Provider retry snapshot', async (t) => {
  const good = {
    attempt_id: 'failed-attempt', retry_at_unix_ms: 1795990000000,
    terminal_cause: { kind: 'failure', class: 'overload', code: 'service_unavailable', message: 'HTTP 503' },
  };
  for (const retry of [good, null, { ...good, terminal_cause: { ...good.terminal_cause, message: `${'界'.repeat(341)}x` } }]) {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const pending = owner.observe();
    const request = JSON.parse(child.stdin.writes.at(-1));
    ack(child, request.payload.command_id);
    child.stdout.write(makeFrame('snapshot', { revision: 2, turn: null, current_provider_retry: retry }));
    assert.deepEqual((await pending).current_provider_retry, retry);
  }
  for (const retry of [
    { ...good, extra: true },
    { ...good, attempt_id: '' },
    { ...good, attempt_id: ' \u0085' },
    { ...good, retry_at_unix_ms: -1 },
    { ...good, retry_at_unix_ms: Number.MAX_SAFE_INTEGER + 1 },
    { ...good, retry_at_unix_ms: '1795990000000' },
    { ...good, terminal_cause: { ...good.terminal_cause, extra: true } },
    { ...good, terminal_cause: { ...good.terminal_cause, kind: 'incomplete' } },
    { ...good, terminal_cause: { ...good.terminal_cause, class: 'unknown' } },
    { ...good, terminal_cause: { ...good.terminal_cause, code: ' \u0085' } },
    { ...good, terminal_cause: { ...good.terminal_cause, message: '界'.repeat(342) } },
  ]) {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const pending = owner.observe();
    child.stdout.write(makeFrame('snapshot', { revision: 2, turn: null, current_provider_retry: retry }));
    await assert.rejects(pending, /invalid Provider retry observation/);
  }
});

test('CLIENTS-01 requests use the consumed cursor for observe/control and the snapshot cursor for queries', async (t) => {
  const { owner, child } = launchFake(fakeChild(), 10);
  cleanChild(t, child);
  await owner.waitForDisclosure(100);
  const observing = owner.observe();
  const observeRequest = JSON.parse(child.stdin.writes.at(-1));
  ack(child, observeRequest.payload.command_id, { cursor: 10 });
  child.stdout.write(durable(2, 'TurnStarted'));
  child.stdout.write(durable(8, 'AssistantItemCommitted', { attempt_id: 'attempt-1', assistant_item_id: 'answer-1' }));
  const turn = {
    turn_id: 'turn-replay', state: 'active',
    pending_approvals: [{ approval_id: 'approval-1', tool_call_id: 'tool-1', intent_digest: 'digest-1' }],
  };
  snapshot(child, 6, turn, 10);
  await observing;

  const item = { kind: 'assistant', assistant_item_id: 'answer-1' };
  const reading = owner.readItem(item, 'turn-replay');
  const readRequest = JSON.parse(child.stdin.writes.at(-1));
  const content = JSON.stringify({ kind: 'assistant', value: { text: 'Persisted answer is visible.' } });
  child.stdout.write(makeFrame('item.read', {
    command_id: readRequest.payload.command_id, item, offset: 0, content,
    next_offset: Buffer.byteLength(content), done: true,
  }, { turnId: 'turn-replay', cursor: 10 }));
  const result = await reading;

  const previewing = owner.query('command.preview_approval', {
    expected_revision: 6, approval_id: 'approval-1', intent_digest: 'digest-1',
  }, 'turn-replay');
  const previewRequest = JSON.parse(child.stdin.writes.at(-1));
  child.stdout.write(makeFrame('approval.preview', {
    command_id: previewRequest.payload.command_id, revision: 6, approval_id: 'approval-1', intent_digest: 'digest-1',
    tool: { tool_call_id: 'tool-1', intent_digest: 'digest-1' }, managed_preview: null,
  }, {
    turnId: 'turn-replay', cursor: 10,
  }));
  await previewing;

  const control = owner.sendControl('command.interrupt', { expected_revision: 6 }, 'turn-replay');
  const controlRequest = JSON.parse(child.stdin.writes.at(-1));
  ack(child, controlRequest.payload.command_id, { turnId: 'turn-replay', cursor: 10 });
  const interrupting = { ...turn, state: 'interrupting' };
  snapshot(child, 7, interrupting, 10);
  await control;
  const rejected = owner.sendControl('command.interrupt', { expected_revision: 6 }, 'turn-replay');
  child.stdout.write(makeFrame('problem', { code: 'stale', message: 'Try observing again.' }, { cursor: 10 }));
  await assert.rejects(rejected, /Try observing again/);

  const observingAgain = owner.observe();
  const nextObserveRequest = JSON.parse(child.stdin.writes.at(-1));
  ack(child, nextObserveRequest.payload.command_id, { cursor: 10 });
  snapshot(child, 7, interrupting, 10);
  await observingAgain;

  assert.equal(observeRequest.cursor, 0);
  assert.equal(readRequest.cursor, 10);
  assert.equal(previewRequest.cursor, 10);
  assert.equal(controlRequest.cursor, 8);
  assert.equal(nextObserveRequest.cursor, 8, 'disclosure, ACK, replies, problem and snapshot do not consume events');
  assert.deepEqual(result, { kind: 'assistant', value: { text: 'Persisted answer is visible.' } });
  assert.deepEqual(owner.items.map((entry) => entry.item), [item]);
});

test('CLIENTS-01 replays gapped durable batches across stdout chunks without clearing items on an old TurnStarted', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  await owner.waitForDisclosure(100);
  const received = [];
  owner.on('durable', (event) => received.push(event.sequence));
  const observing = owner.observe();
  const request = JSON.parse(child.stdin.writes.at(-1));
  const firstBatch = makeFrame('command.ack', { command_id: request.payload.command_id }, { cursor: 10 })
    + durable(2, 'TurnStarted');
  const secondBatch = durable(8, 'AssistantItemCommitted', { attempt_id: 'attempt-1', assistant_item_id: 'answer-1' })
    + durable(2, 'TurnStarted')
    + makeFrame('snapshot', { revision: 6, turn: { turn_id: 'turn-replay', state: 'committed' } }, { cursor: 10 });
  child.stdout.write(firstBatch.slice(0, 17));
  child.stdout.write(firstBatch.slice(17));
  await new Promise((resolve) => setImmediate(resolve));
  child.stdout.write(secondBatch.slice(0, 23));
  child.stdout.write(secondBatch.slice(23));
  await observing;
  const observingAgain = owner.observe();
  const nextRequest = JSON.parse(child.stdin.writes.at(-1));
  ack(child, nextRequest.payload.command_id, { cursor: 10 });
  snapshot(child, 6, { turn_id: 'turn-replay', state: 'committed' }, 10);
  await observingAgain;

  assert.deepEqual(owner.items.map((entry) => entry.item), [{ kind: 'assistant', assistant_item_id: 'answer-1' }]);
  assert.deepEqual(received, [2, 8]);
  assert.equal(request.cursor, 0);
  assert.equal(nextRequest.cursor, 8);
});

test('failed preparation leaves no readable tool for the rejected edit, even after reconnect', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  const edit = { attempt_id: 'edit', tool_call_id: 'call' };
  const failed = { turn_id: 'turn-replay', state: 'failed' };
  const problems = [];
  owner.on('problem', (problem) => problems.push(problem.code));
  child.stdout.write(durable(1, 'TurnStarted')
    + durable(5, 'ToolProposalRecorded', edit)
    + durable(6, 'ApprovalRequested', { ...edit, approval_id: 'approval' })
    + durable(9, 'ApprovalResolved', { ...edit, approval_id: 'approval', decision: 'AllowOnce', rejection_note: null })
    + durable(12, 'TurnFailed')
    + makeFrame('problem', { code: 'session.tool_preparation_rejected', message: 'File changed' }, { cursor: 12 }));
  snapshot(child, 9, failed, 12);
  assert.deepEqual(problems, ['session.tool_preparation_rejected']);
  assert.equal(owner.consumedCursor, 12);
  assert.deepEqual(await committedItems(owner, failed.turn_id), []);
  const reopened = launchFake();
  cleanChild(t, reopened.child);
  reopened.owner.items = structuredClone(owner.items);
  reopened.owner.consumedCursor = owner.consumedCursor;
  snapshot(reopened.child, 9, failed, 12);
  assert.deepEqual(await committedItems(reopened.owner, failed.turn_id), []);
  assert.equal(child.stdin.writes.length + reopened.child.stdin.writes.length, 0);
});

test('interrupted approval reads an explicit NotExecuted outcome but never a proposal alone', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  const call = { attempt_id: 'edit', tool_call_id: 'call' };
  const turn = { turn_id: 'turn-replay', state: 'interrupted' };
  child.stdout.write(durable(1, 'TurnStarted')
    + durable(2, 'ToolProposalRecorded', call)
    + durable(3, 'ApprovalRequested', { ...call, approval_id: 'approval' }));
  snapshot(child, 3, { ...turn, state: 'interrupting' }, 3);
  const pending = structuredClone(owner.items);
  child.stdout.write(durable(4, 'ToolOutcomeCommitted', {
    ...call, outcome: { kind: 'NotExecuted', payload: { reason: 'InterruptedBeforeStart' } },
  }) + durable(5, 'TurnInterrupted'));
  snapshot(child, 5, turn, 5);
  assert.deepEqual((await committedItems(owner, turn.turn_id)).map(({ item }) => item), [{ kind: 'tool', ...call }]);
  assert.deepEqual(await committedItems({ snapshot: { turn }, items: pending }, turn.turn_id), []);
});

test('a failed Turn retains committed results, including a reused call ID and a referenced outcome', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  const first = { attempt_id: 'check', tool_call_id: 'call' };
  const second = { attempt_id: 'read', tool_call_id: 'call' };
  const outcome = { kind: 'Effect', payload: { effect_id: 'result', outcome: 'Failed', result: null } };
  child.stdout.write(durable(1, 'TurnStarted')
    + durable(2, 'ToolProposalRecorded', first)
    + durable(3, 'ToolOutcomeCommitted', { ...first, outcome })
    + durable(4, 'ToolProposalRecorded', second)
    + durableReference(5, 'ToolOutcomeCommitted')
    + durable(6, 'AssistantItemCommitted', { attempt_id: 'edit', assistant_item_id: 'answer' })
    + durable(7, 'ToolProposalRecorded', { attempt_id: 'edit', tool_call_id: 'call' })
    + durable(8, 'TurnFailed'));
  snapshot(child, 8, { turn_id: 'turn-replay', state: 'failed' }, 8);
  const event = {
    schema_version: { major: 1, minor: 7 }, event_id: 'event-5', session_id: owner.sessionId,
    turn_id: 'turn-replay', sequence: 5, timestamp: { unix_milliseconds: 0, source: 'test' },
    canonical_digest_input_version: 1,
    event: { kind: 'ToolOutcomeCommitted', payload: {
      ...second, outcome: { kind: 'Effect', payload: {
        effect_id: 'read-effect', outcome: 'Applied', result: {
          sensitivity: 'Workspace', injection_boundary: 'ToolOutput', content: { kind: 'Text', value: '\u0001'.repeat(23000) },
        },
      } },
    } },
  };
  const content = JSON.stringify(event);
  assert.ok(Buffer.byteLength(content) > MAX_JSONL_BYTES);
  const reading = committedItems(owner, 'turn-replay');
  for (let offset = 0; offset < content.length; offset += MAX_ITEM_PAGE_BYTES) {
    if (offset) await new Promise((resolve) => setImmediate(resolve));
    const request = JSON.parse(child.stdin.writes.at(-1));
    assert.equal(request.kind, 'command.read_item');
    assert.equal(request.turn_id, 'turn-replay');
    assert.deepEqual(request.payload.item, { kind: 'event', sequence: 5 });
    assert.equal(request.payload.offset, offset);
    const page = content.slice(offset, offset + MAX_ITEM_PAGE_BYTES);
    child.stdout.write(makeFrame('item.read', {
      command_id: request.payload.command_id, item: request.payload.item, offset, content: page,
      next_offset: offset + page.length, done: offset + page.length === content.length,
    }, { turnId: 'turn-replay', cursor: 8 }));
  }
  const entries = await reading;
  assert.deepEqual(entries.map((entry) => entry.item), [
    { kind: 'tool', ...first }, { kind: 'tool', ...second }, { kind: 'assistant', assistant_item_id: 'answer' },
  ]);
  const read = t.mock.method(owner, 'readItem', async () => ({ ...event, sequence: 4 }));
  await assert.rejects(committedItems(owner, 'turn-replay'), /does not match/);
  read.mock.mockImplementation(async () => { throw new Error('interface.item_not_found'); });
  await assert.rejects(committedItems(owner, 'turn-replay'), /interface.item_not_found/);
});

for (const delivery of ['durable', 'reference']) {
  test(`TurnStarted ${delivery} switches the item index while retaining event references`, async (t) => {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const transitions = [];
    const captureTransition = (sequence) => {
      if (sequence === 5) transitions.push({ cursor: owner.consumedCursor, items: [...owner.items] });
    };
    owner.on('durable', (event) => captureTransition(event.sequence));
    owner.on('durableReference', (frame) => captureTransition(frame.sequence));
    const observing = owner.observe();
    const request = JSON.parse(child.stdin.writes.at(-1));
    const started = delivery === 'durable'
      ? durable(5, 'TurnStarted', {}, 'turn-new')
      : durableReference(5, 'TurnStarted', 'turn-new');
    child.stdout.write(makeFrame('command.ack', { command_id: request.payload.command_id }, { cursor: 12 })
      + durable(1, 'TurnStarted', {}, 'turn-old')
      + durable(2, 'AssistantItemCommitted', { attempt_id: 'attempt-1', assistant_item_id: 'old-answer' }, 'turn-old')
      + durable(3, 'ToolProposalRecorded', { attempt_id: 'old-attempt', tool_call_id: 'old-tool' }, 'turn-old')
      + durableReference(4, 'EffectOutcomeRecorded', 'turn-old')
      + started
      + durable(6, 'ToolProposalRecorded', { attempt_id: 'new-attempt', tool_call_id: 'new-tool' }, 'turn-new')
      + durable(7, 'AssistantItemCommitted', { attempt_id: 'attempt-1', assistant_item_id: 'new-answer' }, 'turn-new')
      + started
      + makeFrame('snapshot', { revision: 6, turn: { turn_id: 'turn-new', state: 'committed' } }, { cursor: 12 }));
    await observing;

    const oldReference = {
      key: 'turn-old:event:4', turnId: 'turn-old', item: { kind: 'event', sequence: 4 }, eventKind: 'EffectOutcomeRecorded',
    };
    const newReference = {
      key: 'turn-new:event:5', turnId: 'turn-new', item: { kind: 'event', sequence: 5 }, eventKind: 'TurnStarted',
    };
    const retainedReferences = [oldReference, ...(delivery === 'reference' ? [newReference] : [])];
    assert.deepEqual(transitions, [{ cursor: 5, items: retainedReferences }]);
    assert.deepEqual(owner.items, [
      ...retainedReferences,
      { key: 'turn-new:tool:new-attempt:new-tool', turnId: 'turn-new', item: { kind: 'tool', attempt_id: 'new-attempt', tool_call_id: 'new-tool' } },
      { key: 'turn-new:assistant:new-answer', turnId: 'turn-new', item: { kind: 'assistant', assistant_item_id: 'new-answer' } },
    ]);
    assert.equal(owner.consumedCursor, 7);
    assert.equal(owner.snapshotCursor, 12);
  });
}

test('durable references retain their original Turn and can be read by page without impersonating event bodies', async (t) => {
  const { owner, child } = launchFake(fakeChild(), 40);
  cleanChild(t, child);
  await owner.waitForDisclosure(100);
  const durableSequences = [];
  const references = [];
  owner.on('durable', (event) => durableSequences.push(event.sequence));
  owner.on('durableReference', (frame) => references.push(frame));
  const observing = owner.observe();
  const request = JSON.parse(child.stdin.writes.at(-1));
  ack(child, request.payload.command_id, { cursor: 40 });
  const batch = durable(2, 'TurnStarted', {}, 'turn-old')
    + durable(3, 'ToolProposalRecorded', { attempt_id: 'old-attempt', tool_call_id: 'old-tool' }, 'turn-old')
    + durableReference(4, 'EffectOutcomeRecorded', 'turn-old')
    + durableReference(4, 'EffectOutcomeRecorded', 'turn-old')
    + durable(5, 'TurnStarted')
    + durable(6, 'ToolProposalRecorded', { attempt_id: 'attempt-1', tool_call_id: 'tool-1' })
    + durableReference(7, 'ToolOutcomeCommitted')
    + durable(8, 'AssistantItemCommitted', { attempt_id: 'attempt-1', assistant_item_id: 'answer-1' })
    + durableReference(7, 'ToolOutcomeCommitted');
  child.stdout.write(batch.slice(0, 77));
  child.stdout.write(batch.slice(77));
  snapshot(child, 6, { turn_id: 'turn-replay', state: 'committed' }, 40);
  await observing;

  assert.deepEqual(durableSequences, [2, 3, 5, 6, 8]);
  assert.deepEqual(references.map((frame) => [frame.session_id, frame.turn_id, frame.sequence, frame.cursor]), [
    ['session-test', 'turn-old', 4, 4], ['session-test', 'turn-replay', 7, 7],
  ]);
  assert.deepEqual(owner.items, [
    { key: 'turn-old:event:4', turnId: 'turn-old', item: { kind: 'event', sequence: 4 }, eventKind: 'EffectOutcomeRecorded' },
    { key: 'turn-replay:tool:attempt-1:tool-1', turnId: 'turn-replay', item: { kind: 'tool', attempt_id: 'attempt-1', tool_call_id: 'tool-1' } },
    { key: 'turn-replay:event:7', turnId: 'turn-replay', item: { kind: 'event', sequence: 7 }, eventKind: 'ToolOutcomeCommitted' },
    { key: 'turn-replay:assistant:answer-1', turnId: 'turn-replay', item: { kind: 'assistant', assistant_item_id: 'answer-1' } },
  ]);
  assert.equal(owner.consumedCursor, 8);
  assert.equal(owner.snapshotCursor, 40);
  assert.equal(child.stdin.writes.length, 1, 'receiving references does not fetch their bodies');

  const original = {
    schema_version: { major: 1, minor: 5 }, event_id: 'event-4',
    session_id: 'session-test', turn_id: 'turn-old', sequence: 4,
    timestamp: { unix_milliseconds: 0, source: 'test' }, canonical_digest_input_version: 1,
    event: { kind: 'EffectOutcomeRecorded', payload: {
      attempt_id: 'old-attempt', tool_call_id: 'old-tool', effect_id: 'effect-1', outcome: 'Applied',
      result: { sensitivity: 'Workspace', injection_boundary: 'ToolOutput', content: { kind: 'Text', value: '\u0001'.repeat(23000) + '你好' } },
    } },
  };
  const json = JSON.stringify(original);
  const bytes = Buffer.from(json, 'utf8');
  assert.ok(bytes.length > MAX_JSONL_BYTES);
  const pages = [];
  for (let start = 0; start < bytes.length;) {
    let end = Math.min(start + MAX_ITEM_PAGE_BYTES, bytes.length);
    while (end < bytes.length && (bytes[end] & 0xc0) === 0x80) end -= 1;
    pages.push(bytes.subarray(start, end).toString('utf8'));
    start = end;
  }
  const reference = owner.items[0];
  const reading = owner.readItem(reference.item, reference.turnId);
  let offset = 0;
  for (const [index, content] of pages.entries()) {
    if (index) await new Promise((resolve) => setImmediate(resolve));
    const pageRequest = JSON.parse(child.stdin.writes.at(-1));
    assert.equal(pageRequest.kind, 'command.read_item');
    assert.equal(pageRequest.turn_id, 'turn-old');
    assert.equal(pageRequest.cursor, 40);
    assert.deepEqual(pageRequest.payload.item, { kind: 'event', sequence: 4 });
    assert.equal(pageRequest.payload.limit, MAX_ITEM_PAGE_BYTES);
    assert.equal(pageRequest.payload.offset, offset);
    const nextOffset = offset + Buffer.byteLength(content, 'utf8');
    child.stdout.write(makeFrame('item.read', {
      command_id: pageRequest.payload.command_id, item: reference.item,
      offset, content, next_offset: nextOffset, done: index === pages.length - 1,
    }, { turnId: 'turn-old', cursor: 40 }));
    offset = nextOffset;
  }
  assert.deepEqual(await reading, original);
  assert.equal(owner.consumedCursor, 8);
  assert.deepEqual(durableSequences, [2, 3, 5, 6, 8]);
  const observingAgain = owner.observe();
  const nextRequest = JSON.parse(child.stdin.writes.at(-1));
  ack(child, nextRequest.payload.command_id, { cursor: 40 });
  snapshot(child, 6, { turn_id: 'turn-replay', state: 'committed' }, 40);
  await observingAgain;
  assert.equal(nextRequest.cursor, 8);
});

test('an older snapshot cannot confirm an observe after reconnect', async (t) => {
  for (const cursor of [8, 10]) {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    owner.consumedCursor = 8;
    owner.hasEventSequence = true;
    const pending = owner.observe();
    const command = JSON.parse(child.stdin.writes.at(-1));
    child.stdout.write(makeFrame('command.ack', { command_id: command.payload.command_id, accepted_revision: 7 }));
    const started = { ...JSON.parse(durable(9, 'TurnStarted')), previous_event_sequence: 8 };
    child.stdout.write(JSON.stringify(started) + '\n');
    const stale = JSON.parse(makeFrame('snapshot', {
      revision: cursor === 8 ? 7 : 6, turn: { turn_id: 'old', state: 'committed' },
    }, { cursor }));
    child.stdout.write(JSON.stringify({ ...stale, previous_event_sequence: 9 }) + '\n');
    await assert.rejects(pending, /stale snapshot/);
    assert.equal(owner.initialObservationConfirmed, false);
    assert.equal(owner.snapshot, null);
    assert.equal(owner.consumedCursor, 9);
  }
});

test('public sequence checks tolerate private records, replays and optional hints', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  await owner.waitForDisclosure(100);
  const mark = (line, previous) => JSON.stringify({ ...JSON.parse(line), previous_event_sequence: previous }) + '\n';
  const hint = { ...JSON.parse(makeFrame('event.hint', {})), required: false };
  const first = mark(durable(2, 'TurnStarted'), 0);
  const next = mark(durableReference(8, 'ToolOutcomeCommitted'), 2);
  child.stdout.write(first + JSON.stringify(hint) + '\n' + next + first
    + mark(makeFrame('snapshot', { revision: 1, turn: null }, { cursor: 10 }), 8));
  assert.equal(owner.consumedCursor, 8);
  assert.equal(owner.snapshotCursor, 10);
  child.stdout.write(durable(11, 'TurnStarted'));
  assert.equal(owner.state, 'unknown');
  assert.equal(owner.consumedCursor, 8);
});

test('a missing public event prevents a later frame from advancing the saved position', async (t) => {
  for (const line of [
    durable(9, 'TurnStarted'), durableReference(9, 'ToolOutcomeCommitted'),
    makeFrame('snapshot', { revision: 2, turn: null }, { cursor: 10 }),
  ]) {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const afterGap = { ...JSON.parse(line), previous_event_sequence: 7 };
    child.stdout.write(durable(2, 'TurnStarted') + JSON.stringify(afterGap) + '\n' + durable(11, 'TurnStarted'));
    assert.equal(owner.state, 'unknown');
    assert.equal(owner.consumedCursor, 2);
    assert.equal(owner.snapshot, null);
  }
});

test('invalid durable references stop consumption even when later frames arrive in the same chunk', async (t) => {
  const cases = [
    ['selector sequence differs', { event_kind: 'EffectOutcomeRecorded', item: { kind: 'event', sequence: 5 } }, { turnId: 'turn-old', sequence: 4, cursor: 4 }],
    ['cursor differs', { event_kind: 'EffectOutcomeRecorded', item: { kind: 'event', sequence: 4 } }, { turnId: 'turn-old', sequence: 4, cursor: 5 }],
    ['selector is not an event', { event_kind: 'EffectOutcomeRecorded', item: { kind: 'tool', sequence: 4 } }, { turnId: 'turn-old', sequence: 4, cursor: 4 }],
    ['selector is missing', { event_kind: 'EffectOutcomeRecorded' }, { turnId: 'turn-old', sequence: 4, cursor: 4 }],
    ['event kind is missing', { item: { kind: 'event', sequence: 4 } }, { turnId: 'turn-old', sequence: 4, cursor: 4 }],
    ['Turn is missing', { event_kind: 'EffectOutcomeRecorded', item: { kind: 'event', sequence: 4 } }, { sequence: 4, cursor: 4 }],
    ['sequence is not an integer', { event_kind: 'EffectOutcomeRecorded', item: { kind: 'event', sequence: 4.5 } }, { turnId: 'turn-old', sequence: 4.5, cursor: 4 }],
    ['an invalid duplicate is still rejected', { event_kind: 'EffectOutcomeRecorded', item: { kind: 'event', sequence: 1 } }, { turnId: 'turn-old', sequence: 2, cursor: 2 }],
    ['Session differs', { event_kind: 'EffectOutcomeRecorded', item: { kind: 'event', sequence: 4 } }, { sessionId: 'another-session', turnId: 'turn-old', sequence: 4, cursor: 4 }, /different Session/],
  ];
  for (const [name, payload, identity, expected = /invalid durable event reference/] of cases) {
    await t.test(name, async (subtest) => {
      const { owner, child } = launchFake();
      cleanChild(subtest, child);
      await owner.waitForDisclosure(100);
      const observing = owner.observe();
      child.stdout.write(durable(2, 'AssistantItemCommitted', { attempt_id: 'attempt-1', assistant_item_id: 'answer-1' }));
      child.stdout.write(makeFrame('event.durable_reference', payload, identity)
        + durable(8, 'TurnStarted')
        + makeFrame('snapshot', { revision: 9, turn: null }, { cursor: 9 }));
      await assert.rejects(observing, expected);
      child.stdout.write(durable(10, 'TurnStarted'));
      assert.equal(owner.state, 'unknown');
      assert.equal(owner.consumedCursor, 2);
      assert.equal(owner.snapshot, null);
      assert.deepEqual(owner.items.map((entry) => entry.item), [{ kind: 'assistant', assistant_item_id: 'answer-1' }]);
    });
  }
});

test('unknown required responses stop later event and snapshot consumption', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  await owner.waitForDisclosure(100);
  const observing = owner.observe();
  child.stdout.write(durable(2, 'TurnStarted')
    + makeFrame('event.future_required', {}, { turnId: 'turn-replay', sequence: 4, cursor: 4 })
    + durableReference(5, 'EffectOutcomeRecorded')
    + makeFrame('snapshot', { revision: 9, turn: null }, { cursor: 9 }));
  await assert.rejects(observing, /unsupported required response/);
  assert.equal(owner.state, 'unknown');
  assert.equal(owner.consumedCursor, 2);
  assert.deepEqual(owner.items, []);
  assert.equal(owner.snapshot, null);
});

for (const order of ['before observe', 'during observe']) {
  test(`extension startup warnings leave the observation intact (${order})`, async (t) => {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const warnings = [];
    owner.on('problem', (problem) => warnings.push(problem.code));
    const notify = () => {
      for (const code of ['mcp.server_unavailable', 'lsp.server_unavailable']) {
        child.stdout.write(makeFrame('problem', {
          code, message: 'Optional server timed out', cause_class: 'recovery',
          remediation: 'Check the server and reopen the Session.',
        }, { turnId: 'old-turn' }));
      }
    };
    if (order === 'before observe') notify();
    const observing = owner.observe();
    if (order === 'during observe') notify();
    const request = JSON.parse(child.stdin.writes.at(-1));
    ack(child, request.payload.command_id);
    snapshot(child, 3);
    assert.equal((await observing).revision, 3);
    assert.equal(owner.initialObservationConfirmed, true);
    assert.deepEqual(warnings, ['mcp.server_unavailable', 'lsp.server_unavailable']);
    assert.equal(child.stdin.writes.length, 1);
  });
}

test('startup diagnostics remain available after disclosure until the first observed snapshot', async () => {
  const { owner, child } = launchFake();
  await owner.waitForDisclosure(100);
  child.stderr.write('MCP unavailable while checking configured credentials\n');
  const observing = owner.observe();
  const request = JSON.parse(child.stdin.writes.at(-1));
  child.stdout.write(makeFrame('problem', {
    code: 'credential.missing',
    message: 'The configured credential is missing.',
  }, { cursor: 1 }));
  await assert.rejects(observing, /MCP unavailable/);
  assert.equal(owner.initialObservationConfirmed, false);
  assert.equal(JSON.parse(child.stdin.writes[0]).payload.command_id, request.payload.command_id);
});

test('control holds the request slot through ACK until the Turn snapshot arrives', async () => {
  const { owner, child } = launchFake();
  await owner.waitForDisclosure(100);
  owner.snapshot = { revision: 4, turn: { turn_id: 'turn-1', state: 'running' } };
  const accepted = owner.sendControl('command.interrupt', { expected_revision: 4 }, 'turn-1');
  const req = JSON.parse(child.stdin.writes.at(-1));
  await assert.rejects(owner.query('command.preview_approval', {}, 'turn-1'), /already outstanding/);
  ack(child, req.payload.command_id, { turnId: 'turn-1' });
  assert.equal(owner.inflight?.commandId, req.payload.command_id);
  await assert.rejects(owner.observe(), /already outstanding/);
  assert.equal(owner.snapshot.turn.state, 'running');
  snapshot(child, 5, { turn_id: 'turn-1', state: 'interrupting' });
  assert.equal((await accepted).turn.state, 'interrupting');
});

function startWhileCompacting(t) {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  const previous = { turn_id: 'previous', state: 'committed' };
  snapshot(child, 25, previous, 40);
  const pending = owner.sendControl('command.start_turn', {
    expected_revision: 25, turn_id: 'follow-up', input: 'Check FR-17 once',
  }, 'follow-up');
  const request = JSON.parse(child.stdin.writes[0]);
  ack(child, request.payload.command_id, { turnId: 'follow-up', cursor: 40 });
  snapshot(child, 25, previous, 40);
  return { owner, child, pending };
}

test('a previous Turn snapshot during compaction leaves the start request outstanding', async (t) => {
  const { owner, child, pending } = startWhileCompacting(t);
  const outstanding = owner.inflight?.turnId;
  const turn = { turn_id: 'follow-up', state: 'active' };
  child.stdout.write(durable(41, 'TurnStarted', {}, turn.turn_id));
  snapshot(child, 28, turn, 41);
  assert.deepEqual((await pending).turn, turn);
  assert.equal(outstanding, turn.turn_id);
  assert.equal(owner.inflight, null);
  assert.equal(child.stdin.writes.length, 1);
});

test('a failed summary reports the original problem and frees the request slot', async (t) => {
  const { owner, child, pending } = startWhileCompacting(t);
  child.stdout.write(makeFrame('problem', {
    code: 'session.compaction_failed', message: 'Summary request failed with HTTP 400',
  }, { turnId: 'previous', cursor: 40 }));
  await assert.rejects(pending, /session.compaction_failed.*HTTP 400/);
  assert.equal(owner.inflight, null);
  assert.equal(owner.state, 'running');
});

test('stdout EOF during compaction stops waiting before the old process exits', async (t) => {
  const { owner, child, pending } = startWhileCompacting(t);
  child.stdout.end();
  await assert.rejects(pending, /stdout/);
  assert.equal(owner.inflight, null);
  assert.equal(owner.state, 'unknown');
  assert.equal(owner.exitResult, null);
  assert.equal(child.stdin.ended, true);
  assert.equal(child.stdin.writes.length, 1);
  child.emit('close', 1, null);
  assert.equal(owner.exitResult.code, 1);
});

test('an idle snapshot after ACK cannot confirm a new Turn', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  const pending = owner.sendControl('command.start_turn', {
    expected_revision: 0, turn_id: 'turn-new', input: '/skill missing review this',
  }, 'turn-new');
  const request = JSON.parse(child.stdin.writes.at(-1));
  ack(child, request.payload.command_id, { turnId: 'turn-new' });
  snapshot(child, 0);
  await assert.rejects(pending, /did not confirm.*turn-new/);
  assert.equal(owner.inflight, null);
});

test('item pages reconstruct UTF-8 byte slices without losing a multibyte character', async () => {
  const { owner, child } = launchFake();
  await owner.waitForDisclosure(100);
  const turnId = 'turn-utf8';
  const item = { kind: 'assistant', assistant_item_id: 'assistant-1' };
  const source = ['{"kind":"assistant","value":{"text":"', '你好', '"}}'];
  const offsets = [0];
  for (const piece of source) offsets.push(offsets.at(-1) + Buffer.byteLength(piece, 'utf8'));
  const resultPromise = owner.readItem(item, turnId);
  for (let index = 0; index < source.length; index += 1) {
    await new Promise((resolve) => setImmediate(resolve));
    const req = JSON.parse(child.stdin.writes.at(-1));
    assert.equal(req.kind, 'command.read_item');
    assert.equal(req.payload.offset, offsets[index]);
    child.stdout.write(makeFrame('item.read', {
      command_id: req.payload.command_id,
      item,
      offset: offsets[index],
      content: source[index],
      next_offset: offsets[index + 1],
      done: index === source.length - 1,
    }, { turnId, cursor: 9 }));
  }
  assert.deepEqual(await resultPromise, { kind: 'assistant', value: { text: '你好' } });
});

test('provider observation item pages use the original Turn and preserve the selector', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  await owner.waitForDisclosure(100);
  snapshot(child, 6, { turn_id: 'turn-new', state: 'committed' }, 40);
  const turnId = 'turn-original';
  const item = { kind: 'provider_observation', attempt_id: 'attempt-old', assistant_item_id: 'item-old' };
  const record = {
    source_session_id: 'session-test', turn_id: turnId, attempt_id: item.attempt_id,
    assistant_item_id: item.assistant_item_id, outcome: 'outcome_unknown', terminal_cause: null,
    observed_bytes: 6, retained_bytes: 6, truncated: false, text: '你好',
  };
  const serialized = JSON.stringify(record);
  const textOffset = serialized.indexOf('你好');
  const pages = [serialized.slice(0, textOffset), '你好', serialized.slice(textOffset + 2)];
  const reading = owner.readItem(item, turnId);
  let offset = 0;
  for (const [index, content] of pages.entries()) {
    if (index) await new Promise((resolve) => setImmediate(resolve));
    const request = JSON.parse(child.stdin.writes.at(-1));
    assert.equal(request.kind, 'command.read_item');
    assert.equal(request.turn_id, turnId);
    assert.equal(request.cursor, 40);
    assert.deepEqual(request.payload.item, item);
    assert.equal(request.payload.offset, offset);
    assert.equal(request.payload.limit, MAX_ITEM_PAGE_BYTES);
    const nextOffset = offset + Buffer.byteLength(content, 'utf8');
    child.stdout.write(makeFrame('item.read', {
      command_id: request.payload.command_id, item, offset, content,
      next_offset: nextOffset, done: index === pages.length - 1,
    }, { turnId, cursor: 40 }));
    offset = nextOffset;
  }
  assert.deepEqual(await reading, record);

  const invalid = owner.readItem(item, turnId);
  const request = JSON.parse(child.stdin.writes.at(-1));
  child.stdout.write(makeFrame('item.read', {
    command_id: request.payload.command_id, item, offset: 0, content: '{}', next_offset: 1, done: true,
  }, { turnId, cursor: 40 }));
  await assert.rejects(invalid, /invalid item page length/);
});

test('snapshot rejects malformed Provider observation metadata before indexing sources', async (t) => {
  const item = { assistant_item_id: 'item-one', observed_bytes: 10, retained_bytes: 6, truncated: true };
  const good = { turn_id: 'turn-current', attempt_id: 'attempt-current', items: [item], omitted_items: 0, omitted_bytes: 0 };
  const oversizedItems = Array.from({ length: 5 }, (_, index) => ({
    assistant_item_id: `item-${index}`, observed_bytes: 65536, retained_bytes: 65536, truncated: false,
  }));
  for (const observation of [
    { ...good, items: [{ ...item, observed_bytes: 1, retained_bytes: 9, truncated: false }] },
    { ...good, items: [{ ...item, truncated: false }] },
    { ...good, items: [{ ...item, observed_bytes: 6, truncated: true }] },
    { ...good, items: [{ ...item, observed_bytes: 65537 }] },
    { ...good, items: [{ ...item, retained_bytes: true }] },
    { ...good, items: [{ ...item, extra: true }] },
    { ...good, items: [item, item] },
    { ...good, items: oversizedItems },
    { ...good, omitted_bytes: 1 },
    { ...good, omitted_items: 2, omitted_bytes: 1 },
    { ...good, extra: true },
    { ...good, turn_id: 'turn-other' },
  ]) {
    const { owner, child } = launchFake();
    cleanChild(t, child);
    await owner.waitForDisclosure(100);
    const notifications = [];
    owner.on('unknown', (message) => notifications.push(message));
    child.stdout.write(makeFrame('snapshot', {
      revision: 1, turn: { turn_id: 'turn-current', state: 'failed' },
      current_provider_observation: observation,
    }));
    assert.equal(owner.state, 'unknown');
    assert.match(notifications[0], /invalid Provider output observation/);
    assert.deepEqual(owner.items, []);
  }
});

test('snapshot discovers current Provider observations and retains them until the next Turn', async (t) => {
  const { owner, child } = launchFake();
  cleanChild(t, child);
  await owner.waitForDisclosure(100);
  const turnId = 'turn-original';
  const item = { assistant_item_id: 'same-item', observed_bytes: 10, retained_bytes: 6, truncated: true };
  const turn = { turn_id: turnId, state: 'active' };
  const source = {
    turn_id: turnId, attempt_id: 'attempt-one', items: [item], omitted_items: 0, omitted_bytes: 0,
  };
  child.stdout.write(makeFrame('snapshot', { revision: 1, turn, current_provider_observation: source }, { cursor: 40 }));
  const nextSource = { ...source, attempt_id: 'attempt-two' };
  const next = makeFrame('snapshot', { revision: 2, turn, current_provider_observation: nextSource }, { cursor: 41 });
  child.stdout.write(next + next);
  assert.deepEqual(owner.items.map((entry) => ({ turnId: entry.turnId, item: entry.item })), [
    { turnId, item: { kind: 'provider_observation', attempt_id: 'attempt-one', assistant_item_id: 'same-item' } },
    { turnId, item: { kind: 'provider_observation', attempt_id: 'attempt-two', assistant_item_id: 'same-item' } },
  ]);

  const omittedOnly = { ...source, attempt_id: 'attempt-omitted', items: [], omitted_items: 1, omitted_bytes: 60 };
  child.stdout.write(makeFrame('snapshot', { revision: 3, turn, current_provider_observation: omittedOnly }, { cursor: 41 }));
  assert.equal(owner.state, 'running');
  assert.equal(owner.items.length, 2);

  child.stdout.write(durable(42, 'TurnStarted', {}, 'turn-next'));
  assert.deepEqual(owner.items, []);
});

test('unexpected exit marks outcome unknown and never replays a pending command', async () => {
  const { owner, child } = launchFake();
  await owner.waitForDisclosure(100);
  const pending = owner.sendControl('command.start_turn', {
    expected_revision: 1,
    turn_id: 'turn-new',
    input: 'go',
  }, 'turn-new');
  assert.equal(child.stdin.writes.length, 1);
  child.emit('exit', 1, null);
  await assert.rejects(pending, /disconnected unexpectedly/);
  assert.equal(owner.state, 'unknown');
  assert.equal(child.stdin.ended, true, 'unknown outcome requests EOF release but does not claim closure');
  await assert.rejects(owner.sendControl('command.start_turn', { input: 'retry' }, 'turn-new'), /not available/);
  assert.equal(child.stdin.writes.length, 1);
  child.emit('close', 1, null);
  assert.deepEqual(owner.exitResult, { code: 1, signal: null });
});

test('a real Writable write error marks unknown once and waits for process close', async () => {
  const child = fakeChild();
  const writeError = Object.assign(new Error('dedicated Writable EPIPE probe'), { code: 'EPIPE' });
  const stdin = new Writable({
    write(_chunk, _encoding, callback) { callback(writeError); },
  });
  let writeCalls = 0;
  const realWrite = stdin.write.bind(stdin);
  stdin.write = (...args) => {
    writeCalls += 1;
    return realWrite(...args);
  };
  child.stdin = stdin;
  const { owner } = launchFake(child);
  await owner.waitForDisclosure(100);
  assert.equal(stdin.listenerCount('error'), 1, 'OwnerClient handles Writable error events');
  const streamError = new Promise((resolve) => stdin.once('error', resolve));

  const notifications = await assertStdinFailureMarksUnknown({
    owner,
    child,
    send: () => owner.sendControl('command.interrupt', { expected_revision: 1 }, 'turn-write-error'),
    writeCount: () => writeCalls,
    streamError,
  });
  assert.equal(await streamError, writeError);
  assert.equal(notifications[0], 'The Headless owner stdin failed; no request was replayed.');
  assert.equal(writeCalls, 1);
});

test('an stdin error event alone marks unknown and rejects a pending request', async () => {
  const { owner, child } = launchFake();
  await owner.waitForDisclosure(100);
  const writeError = new Error('dedicated stdin error event');
  const streamError = new Promise((resolve) => child.stdin.once('error', resolve));

  await assertStdinFailureMarksUnknown({
    owner,
    child,
    send: () => owner.sendControl('command.interrupt', { expected_revision: 1 }, 'turn-stdin-error'),
    writeCount: () => child.stdin.writes.length,
    streamError,
    triggerFailure: () => child.stdin.emit('error', writeError),
  });
  assert.equal(await streamError, writeError);
});

test('a synchronous stdin write throw follows the same unknown transition', async () => {
  const { owner, child } = launchFake();
  await owner.waitForDisclosure(100);
  child.stdin.write = function writeThenThrow(value) {
    this.writes.push(String(value));
    throw new Error('synchronous stdin write failure');
  };

  const notifications = await assertStdinFailureMarksUnknown({
    owner,
    child,
    send: () => owner.sendControl('command.interrupt', { expected_revision: 1 }, 'turn-sync-throw'),
    writeCount: () => child.stdin.writes.length,
  });
  assert.equal(notifications[0], 'The Headless owner stdin failed; no request was replayed.');
  assert.equal(child.stdin.writes.length, 1);
});

test('a mismatched ACK closes input as release-only and waits for confirmed process close', async () => {
  const { owner, child } = launchFake();
  await owner.waitForDisclosure(100);
  const pending = owner.sendControl('command.interrupt', { expected_revision: 2 }, 'turn-1');
  const request = JSON.parse(child.stdin.writes.at(-1));
  child.stdout.write(makeFrame('command.ack', { command_id: 'another-command' }, { turnId: 'turn-1' }));
  await assert.rejects(pending, /did not match the outstanding request/);
  assert.equal(owner.state, 'unknown');
  assert.equal(child.stdin.ended, true);
  assert.equal(owner.exitResult, null);
  child.emit('close', 1, null);
  assert.deepEqual(owner.exitResult, { code: 1, signal: null });
  assert.equal(JSON.parse(child.stdin.writes[0]).payload.command_id, request.payload.command_id);
});

test('startup stderr is short and secret-filtered; safe problems do not expose token values', () => {
  const detail = redactStderr('debug progress\nProvider credential is missing\nconfig error: token=supersecret\nprovider response body: secret\nMCP unavailable\n');
  assert.match(detail, /token=\[redacted\]/);
  assert.match(detail, /Provider credential is missing/);
  assert.match(detail, /MCP unavailable/);
  assert.doesNotMatch(detail, /supersecret|provider response body/);
  const problem = safeProblemMessage({ code: 'bad', message: 'request failed?token=secretvalue' });
  assert.match(problem, /token=\[redacted\]/);
  assert.doesNotMatch(problem, /secretvalue/);
});
