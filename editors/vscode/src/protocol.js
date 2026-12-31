'use strict';

const MAX_JSONL_BYTES = 128 * 1024;
const MAX_ITEM_PAGE_BYTES = 16 * 1024;
const PROTOCOL = 'skein.interface.v1';

function encodeEnvelope({ kind, sessionId, turnId = null, cursor, payload }) {
  if (!kind || !sessionId || !Number.isSafeInteger(cursor) || cursor < 0) {
    throw new TypeError('incomplete Headless envelope');
  }
  const line = JSON.stringify({
    protocol: PROTOCOL,
    kind,
    required: true,
    session_id: sessionId,
    turn_id: turnId,
    sequence: null,
    cursor,
    payload,
  });
  const bytes = Buffer.byteLength(line, 'utf8') + 1;
  if (bytes > MAX_JSONL_BYTES) {
    throw new RangeError(`Headless JSONL request is ${bytes} bytes; limit is ${MAX_JSONL_BYTES}`);
  }
  return `${line}\n`;
}

function decodeEnvelope(line) {
  if (Buffer.byteLength(line, 'utf8') + 1 > MAX_JSONL_BYTES) {
    throw new RangeError(`Headless JSONL response exceeds ${MAX_JSONL_BYTES} bytes`);
  }
  const value = JSON.parse(line);
  if (!value || value.protocol !== PROTOCOL || typeof value.kind !== 'string' || !value.payload) {
    throw new TypeError('response is not a skein.interface.v1 envelope');
  }
  if (typeof value.session_id !== 'string' || !Number.isSafeInteger(value.cursor) || value.cursor < 0) {
    throw new TypeError('response envelope has invalid session or cursor');
  }
  return value;
}

class JsonlDecoder {
  constructor(maxBytes = MAX_JSONL_BYTES) {
    this.maxBytes = maxBytes;
    this.pending = '';
    this.failed = false;
  }

  push(chunk) {
    if (this.failed) throw new Error('JSONL decoder is already failed');
    this.pending += Buffer.isBuffer(chunk) ? chunk.toString('utf8') : String(chunk);
    const lines = [];
    let newline;
    while ((newline = this.pending.indexOf('\n')) !== -1) {
      const rawLine = this.pending.slice(0, newline);
      this.pending = this.pending.slice(newline + 1);
      if (Buffer.byteLength(rawLine, 'utf8') + 1 > this.maxBytes) {
        this.failed = true;
        throw new RangeError(`Headless JSONL response exceeds ${this.maxBytes} bytes`);
      }
      let line = rawLine;
      if (line.endsWith('\r')) line = line.slice(0, -1);
      if (!line) {
        this.failed = true;
        throw new TypeError('Headless emitted an empty JSONL line');
      }
      lines.push(line);
    }
    if (Buffer.byteLength(this.pending, 'utf8') + 1 > this.maxBytes) {
      this.failed = true;
      throw new RangeError(`unterminated Headless JSONL response exceeds ${this.maxBytes} bytes`);
    }
    return lines;
  }

  finish() {
    if (this.pending.length !== 0) {
      this.failed = true;
      throw new TypeError('Headless closed stdout with an incomplete JSONL line');
    }
  }
}

module.exports = {
  MAX_JSONL_BYTES,
  MAX_ITEM_PAGE_BYTES,
  PROTOCOL,
  JsonlDecoder,
  decodeEnvelope,
  encodeEnvelope,
};
