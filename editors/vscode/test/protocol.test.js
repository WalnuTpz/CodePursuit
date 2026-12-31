'use strict';

const assert = require('node:assert/strict');
const test = require('node:test');
const {
  MAX_JSONL_BYTES,
  JsonlDecoder,
  decodeEnvelope,
  encodeEnvelope,
} = require('../src/protocol');

function request(payload) {
  return {
    kind: 'command.observe',
    sessionId: 'session-test',
    turnId: null,
    cursor: 0,
    payload,
  };
}

test('outbound JSONL bound includes its terminating newline', () => {
  const fixed = Buffer.byteLength(JSON.stringify({
    protocol: 'skein.interface.v1',
    kind: 'command.observe',
    required: true,
    session_id: 'session-test',
    turn_id: null,
    sequence: null,
    cursor: 0,
    payload: { text: '' },
  }));
  const atLimit = encodeEnvelope(request({ text: 'x'.repeat(MAX_JSONL_BYTES - fixed - 1) }));
  assert.equal(Buffer.byteLength(atLimit), MAX_JSONL_BYTES);
  assert.throws(() => encodeEnvelope(request({ text: 'x'.repeat(MAX_JSONL_BYTES - fixed) })), RangeError);
});

test('decoder handles split UTF-8 JSONL frames and rejects an incomplete bounded line', () => {
  const wire = encodeEnvelope(request({ text: '雪🌱' }));
  const bytes = Buffer.from(wire, 'utf8');
  const decoder = new JsonlDecoder();
  const lines = [
    ...decoder.push(bytes.subarray(0, bytes.length - 3)),
    ...decoder.push(bytes.subarray(bytes.length - 3)),
  ];
  decoder.finish();
  assert.equal(lines.length, 1);
  assert.equal(decodeEnvelope(lines[0]).payload.text, '雪🌱');

  const bounded = new JsonlDecoder(8);
  assert.throws(() => bounded.push('12345678'), /exceeds 8 bytes/);
  const boundedCrlf = new JsonlDecoder(8);
  assert.throws(() => boundedCrlf.push('1234567\r\n'), /exceeds 8 bytes/);
  assert.throws(() => decodeEnvelope(`${'x'.repeat(MAX_JSONL_BYTES - 1)}\n`), RangeError);
});
