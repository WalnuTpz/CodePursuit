'use strict';

// Replay the same JSONL bytes through the editor's production stdout decoder.
const { EventEmitter } = require('node:events');
const { PassThrough } = require('node:stream');
const { readFileSync } = require('node:fs');
const { OwnerClient } = require(process.argv[2]);

const child = Object.assign(new EventEmitter(), { stdin: new PassThrough(), stdout: new PassThrough() });
const owner = new OwnerClient({ child, sessionId: 'eval-wire' });
const saved = JSON.parse(process.argv[3]);
if (saved) {
  owner.consumedCursor = saved.cursor;
  owner.hasEventSequence = saved.hasEventSequence;
  owner.items = saved.items;
}
const events = [];
owner.on('durable', frame => events.push(frame.sequence));
owner.on('durableReference', frame => events.push(frame.sequence));
const disclosed = owner.waitForDisclosure().then(() => true, () => false);
// OwnerClient checks for an incomplete final line on end.
child.stdout.once('end', async () => {
  const cursor = owner.consumedCursor;
  console.log(JSON.stringify({
    checkpoint: { cursor, hasEventSequence: owner.hasEventSequence, items: owner.items },
    cursor, events, stopped: !(await disclosed) || owner.state === 'unknown',
    answers: owner.items.filter(x => x.item.kind === 'assistant').map(x => x.item.assistant_item_id),
    references: owner.items.filter(x => x.item.kind === 'event').map(x => [x.turnId, x.eventKind, x.item.sequence]),
    committed: owner.snapshot?.turn?.state === 'committed',
  }));
});
child.stdout.write(readFileSync(0));
// Replay owns this EOF. The decoder still checks its last line.
owner.releasing = true;
child.stdout.end();
