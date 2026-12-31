'use strict';

// Test-only host. The parent controls grants via stdin. Peers only get the
// synthetic approval preview and a way to deny it on the same connection.
const { randomBytes } = require('node:crypto');
const { createServer } = require('node:net');
const { dirname, join } = require('node:path');
const { createInterface } = require('node:readline');
const { isDeepStrictEqual } = require('node:util');
const { launch, preview, submitDenial, settlement } = require('./local_handoff.cjs');

async function host(executable, configPath) {
  const owner = launch(executable, configPath);
  const roles = { reader: {}, reviewer: {} };
  const peers = new Set();
  let reading, resolving, resolved;
  owner.on('durable', ({ turn_id, event }) => {
    if (event.kind === 'ApprovalResolved') {
      const { approval_id, decision } = event.payload;
      resolved = { turn_id, approval_id, decision };
    }
  });

  function control(command) {
    const { role, revoke } = command;
    if (!Object.hasOwn(roles, role)) throw new Error('Unknown role');
    const seat = roles[role];
    if (revoke) {
      delete seat.code;
      seat.peer?.destroy();
      delete seat.peer;
      return { revoked: role };
    }
    seat.code = randomBytes(16).toString('base64url');
    seat.deadline = performance.now() + 60000;
    return { code: seat.code };
  }

  function pair(peer, code) {
    for (const [role, seat] of Object.entries(roles)) {
      if (typeof code !== 'string' || code !== seat.code) continue;
      delete seat.code;
      if (performance.now() >= seat.deadline) break;
      if (seat.peer) return { error: 'occupied' };
      seat.peer = peer;
      return { role };
    }
    return { error: 'unpaired' };
  }

  async function request(peer, input) {
    const reviewer = roles.reviewer.peer === peer;
    if (!reviewer && roles.reader.peer !== peer) return pair(peer, input?.pair);
    if (input === 'view') {
      // Serialize Headless commands only until the control snapshot. The model
      // can still be answering while a reconnected peer checks the decision.
      if (resolving) await resolving.sent;
      reading ??= preview(owner).finally(() => { reading = undefined; });
      const { start, binding, change } = await reading;
      const { turn, revision } = start;
      const result = { turn_id: turn.turn_id, state: turn.state, revision };
      if (resolved?.turn_id === turn.turn_id) {
        result.approval = { approval_id: resolved.approval_id, decision: resolved.decision };
      }
      if (binding) {
        result.preview = { path: change.path, after_text: change.after_text };
        result.binding = binding;
        if (reviewer) peer.review = { binding, turnId: turn.turn_id };
      }
      return result;
    }
    if (!reviewer) return { error: 'read_only' };
    const review = peer.review;
    if (!input?.deny) return { error: 'unsupported' };
    if (!review) return { error: 'preview_required' };
    if (!isDeepStrictEqual(input, { deny: review.binding })) return { error: 'binding_mismatch' };
    if (reading || resolving) return { error: 'busy' };
    delete peer.review;
    const sent = submitDenial(owner, review.binding, review.turnId);
    const done = sent.then(() => settlement(owner, review.turnId));
    resolving = { sent, done };
    const settled = await done;
    resolving = undefined;
    return { approval_id: review.binding.approval_id, revision: settled.revision, state: settled.turn.state };
  }

  const server = createServer(peer => {
    peers.add(peer);
    const drop = () => {
      for (const seat of Object.values(roles)) {
        if (seat.peer === peer) delete seat.peer;
      }
      peers.delete(peer);
    };
    peer.on('end', drop);
    peer.on('close', drop);
    const send = value => peer.write(JSON.stringify(value) + '\n');
    createInterface({ input: peer }).on('line', line => {
      if (peer.destroyed) return;
      let input;
      try { input = JSON.parse(line); }
      catch { return send({ error: 'invalid_json' }); }
      request(peer, input).then(result => {
        if (!peer.destroyed) send(result);
      });
    });
  });

  try {
    await owner.waitForDisclosure();
    await owner.observe();
    const path = join(dirname(configPath), 'handoff.sock');
    await new Promise(resolve => server.listen(path, resolve));
    console.log(JSON.stringify({ ready: owner.child.pid }));
    for await (const line of createInterface({ input: process.stdin })) {
      console.log(JSON.stringify(control(JSON.parse(line))));
    }
    // A missing response never warrants resending a decision.
    for (const peer of peers) peer.destroy();
    server.close();
    await resolving?.done;
    await reading;
    await owner.releaseInput();
  } finally {
    if (owner.child.exitCode === null && owner.child.signalCode === null) owner.child.kill();
  }
}

host(...process.argv.slice(2)).catch(error => {
  console.error(error);
  process.exitCode = 1;
});
