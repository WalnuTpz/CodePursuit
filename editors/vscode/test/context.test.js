'use strict';

const assert = require('node:assert/strict');
const { createHash } = require('node:crypto');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const {
  appendInlineSnapshots,
  captureSavedLineAttachment,
  dirtyTarget,
  formatEditorSnapshot,
  hasFilePath,
  realTargetPath,
  selectRawLines,
  wholeLineRange,
} = require('../src/context');

async function dirtyFixture(t) {
  const root = await fs.mkdtemp(path.join(os.tmpdir(), 'codepursuit-dirty-'));
  t.after(() => fs.rm(root, { recursive: true, force: true }));
  const documents = [];
  const vscode = { workspace: { textDocuments: documents } };
  function open(fsPath, isDirty = true, scheme = 'file') {
    const doc = { isDirty, uri: { scheme, fsPath } };
    documents.push(doc);
    return doc;
  }
  return { root, open, check: (...targets) => dirtyTarget(vscode, targets) };
}

test('dirty targets include hard links and symlinks on either side of a move without reading file contents', async (t) => {
  const { root, open, check } = await dirtyFixture(t);
  const target = path.join(root, 'saved');
  const hard = path.join(root, 'hard');
  const link = path.join(root, 'link');
  await fs.writeFile(target, 'saved');
  await fs.link(target, hard);
  await fs.symlink(target, link);
  t.mock.method(fs, 'open', () => assert.fail('opened a target'));
  t.mock.method(fs, 'readFile', () => assert.fail('read a target'));
  open(target, false);
  const draft = open(target, true, 'untitled');
  assert.equal(await check(hard), true);
  draft.isDirty = false;
  open(path.join(root, 'elsewhere', 'saved'));
  assert.equal(await check(target), false);
  const alias = open(hard);
  assert.equal(await check(target, path.join(root, 'other')), true);
  alias.isDirty = false;
  open(link);
  assert.equal(await check(path.join(root, 'other'), target), true);
});

test('an untitled buffer protects its absolute save path before the file exists', async (t) => {
  const { root, open, check } = await dirtyFixture(t);
  const target = path.join(root, 'new.ts');
  const draft = open(target, true, 'untitled');
  assert.equal(await check(target), true);
  assert.equal(await check(path.join(root, 'other.ts')), false);
  assert.equal(hasFilePath(draft), true);
  assert.equal(hasFilePath(open('', true, 'untitled')), false);
  assert.equal(hasFilePath(open('Untitled-1', true, 'untitled')), false);
  assert.equal(hasFilePath(open(target, true, 'git')), false);
  draft.isDirty = false;
  assert.equal(await check(target), false);
});

test('unsaved targets resolve the existing parent before .. and keep the missing suffix', async (t) => {
  const { root, open, check } = await dirtyFixture(t);
  const folder = path.join(root, 'actual');
  const alias = path.join(root, 'alias');
  await fs.mkdir(path.join(folder, 'child'), { recursive: true });
  await fs.symlink(path.join(folder, 'child'), alias);
  const draft = `${alias}/../new/file.txt`;
  open(draft);
  assert.equal(await check(draft), true);
  assert.equal(await check(path.join(root, 'new/file.txt')), false);
  assert.equal(await check(path.join(folder, 'different/file.txt')), false);
  assert.equal(await check(path.join(folder, 'new/file.txt')), true);
  assert.equal(await realTargetPath(draft), path.join(folder, 'new/file.txt'));
});

test('an unsaved buffer opened through a dangling symlink protects its future destination', async (t) => {
  const { root, open, check } = await dirtyFixture(t);
  const link = path.join(root, 'link');
  await fs.symlink('new/./file.txt', link);
  open(link);
  assert.equal(await check(path.join(root, 'new/file.txt')), true);
});

test('a draft follows a dangling link across roots and propagates path errors', async (t) => {
  const { root } = await dirtyFixture(t);
  const alpha = path.join(root, 'alpha');
  const beta = path.join(root, 'beta');
  await fs.mkdir(alpha);
  await fs.mkdir(beta);
  const link = path.join(alpha, 'redirect');
  await fs.symlink('../beta/new', link);
  const draft = path.join(link, 'new.ts');
  assert.equal(await realTargetPath(draft), path.join(beta, 'new/new.ts'));
  await fs.writeFile(path.join(beta, 'new'), 'saved');
  assert.equal(await realTargetPath(link), path.join(beta, 'new'));
  await assert.rejects(realTargetPath(draft), { code: 'ENOTDIR' });
  const loop = path.join(alpha, 'loop');
  await fs.symlink('loop', loop);
  await assert.rejects(realTargetPath(loop), { code: 'ELOOP' });
});

test('a new dirty file during the identity check stops approval or rewind', async (t) => {
  const { root, open, check } = await dirtyFixture(t);
  const target = path.join(root, 'target');
  const other = path.join(root, 'other');
  await fs.writeFile(other, 'saved');
  open(other);
  const pending = check(target);
  open(path.join(root, 'new-draft'));
  assert.equal(await pending, true);
});

function documentFor(lines) {
  return { lineAt(line) { return { text: lines[line] }; } };
}

test('whole-line capture hashes original CRLF bytes and excludes a next-line column-zero endpoint', () => {
  const source = Buffer.from('alpha\r\nbeta\r\n', 'utf8');
  const selection = {
    start: { line: 0, character: 0 },
    end: { line: 1, character: 0 },
  };
  const captured = captureSavedLineAttachment({
    source,
    documentText: 'alpha\nbeta\n',
    selection,
    document: documentFor(['alpha', 'beta', '']),
  });
  const selectedBytes = Buffer.from('alpha\r\n', 'utf8');
  assert.deepEqual({ lineStart: captured.lineStart, lineEnd: captured.lineEnd }, { lineStart: 1, lineEnd: 1 });
  assert.equal(captured.size_bytes, selectedBytes.length);
  assert.equal(captured.text, 'alpha\r\n');
  assert.equal(captured.expected_sha256, createHash('sha256').update(selectedBytes).digest('hex'));
});

test('raw line slicing supports final empty lines, unterminated files, and rejects stale editor text', () => {
  assert.equal(selectRawLines(Buffer.from('one\ntwo\n'), 3, 3).length, 0);
  assert.equal(selectRawLines(Buffer.from('one\ntwo'), 2, 2).toString(), 'two');
  assert.equal(selectRawLines(Buffer.alloc(0), 1, 1).length, 0);
  assert.throws(() => selectRawLines(Buffer.from('one\n'), 2, 3), RangeError);

  const mismatch = captureSavedLineAttachment({
    source: Buffer.from('different\n'),
    documentText: 'editor text\n',
    selection: { start: { line: 0, character: 0 }, end: { line: 0, character: 11 } },
    document: documentFor(['editor text']),
  });
  assert.equal(mismatch, null);

  const crOnly = captureSavedLineAttachment({
    source: Buffer.from('first\rsecond\r'),
    documentText: 'first\nsecond\n',
    selection: { start: { line: 0, character: 0 }, end: { line: 1, character: 0 } },
    document: documentFor(['first', 'second', '']),
  });
  assert.equal(crOnly, null, 'CR-only editor lines cannot be represented as an LF-based disk range');
});

test('inline snapshots state whether content is unsaved and compose without rewriting it', () => {
  const snapshot = formatEditorSnapshot({
    label: 'selected text',
    source: 'untitled buffer',
    location: 'range 1:1-2:1',
    dirty: true,
    text: 'do not save me',
  });
  assert.match(snapshot, /unsaved editor buffer/);
  assert.match(appendInlineSnapshots('question', [{ promptText: snapshot }]), /question\n\n\[VS Code/);
  assert.match(snapshot, /do not save me/);
});
