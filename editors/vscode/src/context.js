'use strict';

const { createHash } = require('node:crypto');
const fs = require('node:fs');
const path = require('node:path');
const { TextDecoder } = require('node:util');

const utf8 = new TextDecoder('utf-8', { fatal: true });
// The runtime reads at most 4 MiB before selecting lines or identifying the media type.
const MAX_SOURCE_BYTES = 4 * 1024 * 1024;

function sha256(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

function fileId(stat) {
  return `${stat.dev}:${stat.ino}`;
}

async function inlineSourceDigest(stream, filePath, documentText) {
  const hash = createHash('sha256');
  const expected = documentText === undefined ? undefined : normalizeNewlines(documentText);
  const decoder = new TextDecoder('utf-8', { fatal: true });
  const stale = () => new Error(`The editor text differs from ${filePath}. Review the saved version, then run Ask / Continue again.`);
  let offset = 0;
  let pending = '';
  for await (const chunk of stream) {
    hash.update(chunk);
    if (expected === undefined) continue;
    // Keep a trailing CR until we know whether the next chunk starts with LF.
    const decoded = pending + decoder.decode(chunk, { stream: true });
    const end = decoded.endsWith('\r') ? decoded.length - 1 : decoded.length;
    pending = decoded.slice(end);
    const text = normalizeNewlines(decoded.slice(0, end));
    if (!expected.startsWith(text, offset)) throw stale();
    offset += text.length;
  }
  if (expected !== undefined && expected.slice(offset) !== pending + decoder.decode()) throw stale();
  return hash.digest('hex');
}

async function readSavedSource(filePath, { inline = false, documentText } = {}) {
  const target = await fs.promises.realpath(filePath);
  const file = await fs.promises.open(target, fs.constants.O_RDONLY | fs.constants.O_NONBLOCK);
  try {
    const stat = await file.stat({ bigint: true });
    if (!stat.isFile()) throw new Error(`Select a regular file for context: ${filePath}`);
    if (inline) {
      // Only the editor selection travels inline. Stream the saved bytes for version checks.
      const stream = file.createReadStream({ autoClose: false, end: Number(stat.size) });
      const digest = await inlineSourceDigest(stream, filePath, documentText);
      return { version: { filePath, target, id: fileId(stat), digest, inline } };
    }
    const chunks = [];
    // The inclusive endpoint lets us detect oversized files even if they grow during the read.
    for await (const chunk of file.createReadStream({ autoClose: false, end: MAX_SOURCE_BYTES })) {
      chunks.push(chunk);
    }
    const source = Buffer.concat(chunks);
    if (source.length > MAX_SOURCE_BYTES) throw new Error(`${filePath} exceeds 4 MiB. Select a smaller file.`);
    return { source, version: { filePath, target, id: fileId(stat), digest: sha256(source) } };
  } finally {
    await file.close();
  }
}

async function sameSavedSource(version) {
  const { version: current } = await readSavedSource(version.filePath, { inline: version.inline });
  return current.target === version.target && current.id === version.id && current.digest === version.digest;
}

async function savedId(filePath) {
  try { return fileId(await fs.promises.stat(filePath, { bigint: true })); }
  catch (error) {
    if (error.code !== 'ENOENT' && error.code !== 'ENOTDIR') throw error;
  }
}

async function dirtySavedSource(dirtyFiles, versions) {
  const ids = new Set(versions.map((version) => version.id));
  for (const doc of dirtyFiles) {
    const id = await savedId(doc.uri.fsPath);
    if (id && ids.has(id)) return doc;
  }
}

async function targetId(filePath) {
  return await savedId(filePath) ?? missingTarget(filePath, targetId);
}

async function realTargetPath(filePath) {
  try { return await fs.promises.realpath(filePath); }
  catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }
  return missingTarget(filePath, realTargetPath);
}

// Follow dangling links before interpreting '..' and keep the missing suffix
// under the nearest existing parent's identity or real path.
async function missingTarget(filePath, resolve) {
  const parent = path.dirname(filePath);
  let link;
  try { link = await fs.promises.readlink(filePath); }
  catch (error) {
    if (error.code !== 'ENOENT' && error.code !== 'ENOTDIR') throw error;
  }
  if (link) return resolve(path.isAbsolute(link) ? link : `${parent}/${link}`);
  return path.join(await resolve(parent), path.basename(filePath));
}

function hasFilePath(doc) {
  return doc.uri.scheme === 'file'
    || (doc.uri.scheme === 'untitled' && path.isAbsolute(doc.uri.fsPath));
}

async function dirtyTarget(vscode, absolutePaths) {
  const targets = new Set(absolutePaths);
  const dirtyFiles = () => vscode.workspace.textDocuments.filter((doc) => doc.isDirty && hasFilePath(doc));
  const checked = new Set(dirtyFiles());
  if (!targets.size || !checked.size) return false;
  const ids = new Set();
  for (const doc of checked) {
    if (targets.has(doc.uri.fsPath)) return true;
    ids.add(await targetId(doc.uri.fsPath));
  }
  for (const target of targets) {
    if (ids.has(await targetId(target))) return true;
  }
  // A buffer that became dirty during metadata lookup has not been checked.
  return dirtyFiles().some((doc) => !checked.has(doc));
}

function savedTextMatches(source, documentText) {
  let rawText;
  try { rawText = utf8.decode(source); }
  catch { return false; }
  return normalizeNewlines(rawText) === normalizeNewlines(documentText);
}

function wholeLineRange(selection, document) {
  const { start, end } = selection;
  if (start.character !== 0) return null;
  const endLength = document.lineAt(end.line).text.length;
  if (end.character !== 0 && end.character !== endLength) return null;
  const lineStart = start.line + 1;
  const lineEnd = end.line > start.line && end.character === 0
    ? end.line
    : end.line + 1;
  return lineEnd >= lineStart ? { lineStart, lineEnd } : null;
}

function selectRawLines(source, lineStart, lineEnd) {
  if (lineStart < 1 || lineEnd < lineStart) throw new RangeError('invalid 1-based line range');
  let lineCount = 0;
  for (const byte of source) if (byte === 0x0a) lineCount += 1;
  lineCount += 1;
  if (lineEnd > lineCount) throw new RangeError('line range is outside the saved file');

  const startOffset = lineStart === 1 ? 0 : findLineStart(source, lineStart);
  let endOffset;
  const nextLineStart = lineEnd + 1;
  try { endOffset = findLineStart(source, nextLineStart); }
  catch { endOffset = source.length; }
  return source.subarray(startOffset, endOffset);
}

function findLineStart(source, lineNumber) {
  if (lineNumber === 1) return 0;
  let current = 1;
  for (let offset = 0; offset < source.length; offset += 1) {
    if (source[offset] === 0x0a) {
      current += 1;
      if (current === lineNumber) return offset + 1;
    }
  }
  throw new RangeError('line range is outside the saved file');
}

function captureSavedLineAttachment({ source, documentText, selection, document }) {
  const range = wholeLineRange(selection, document);
  if (!range) return null;
  if (!savedTextMatches(source, documentText)) return null;
  let bytes;
  try { bytes = selectRawLines(source, range.lineStart, range.lineEnd); }
  catch { return null; }
  let text;
  try { text = utf8.decode(bytes); }
  catch { return null; }
  return {
    ...range,
    expected_sha256: sha256(bytes),
    size_bytes: bytes.length,
    text,
  };
}

function normalizeNewlines(text) {
  return text.replace(/\r\n/g, '\n');
}

function formatEditorSnapshot({ label, source, location, dirty, text }) {
  const state = dirty ? 'unsaved editor buffer' : 'explicit editor text snapshot';
  return `[VS Code ${state}: ${label}; ${source}; ${location}]\n${text}\n[End VS Code editor snapshot]`;
}

function appendInlineSnapshots(input, snapshots) {
  if (snapshots.length === 0) return input;
  return `${input}\n\n${snapshots.map((entry) => entry.promptText).join('\n\n')}`;
}

module.exports = {
  appendInlineSnapshots,
  captureSavedLineAttachment,
  dirtySavedSource,
  dirtyTarget,
  formatEditorSnapshot,
  hasFilePath,
  normalizeNewlines,
  readSavedSource,
  realTargetPath,
  sameSavedSource,
  savedTextMatches,
  selectRawLines,
  wholeLineRange,
};
