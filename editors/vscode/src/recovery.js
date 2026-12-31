'use strict';

const { spawn } = require('node:child_process');
const { isAbsolute } = require('node:path');
const { redactStderr } = require('./owner');

const nonempty = value => typeof value === 'string' && value.trim() !== '' && !value.includes('\0');
const count = value => Number.isSafeInteger(value) && value >= 0;
const list = (values, valid) => Array.isArray(values) && values.every(valid);
const token = value => typeof value === 'string' && /^[a-f0-9]{64}$/.test(value);

function relativePath(value) {
  if (typeof value !== 'string' || /[\\\0]/.test(value)) return false;
  const parts = value.split('/');
  return !parts[0].endsWith(':') && parts.every(part => part && part !== '.' && part !== '..');
}

function validCheckpoint(result, workspaces) {
  return result.schema_version === 2 && nonempty(result.checkpoint_id)
    && [result.revision, result.cursor, result.context_epoch, result.ledger_entries, result.managed_mutations].every(count)
    && list(result.workspace_ids, nonempty) && result.workspace_ids.length > 0
    && new Set(result.workspace_ids).size === result.workspace_ids.length
    && (!workspaces || (result.workspace_ids.length === workspaces.size && result.workspace_ids.every(id => workspaces.has(id))));
}

function completedScopeMatches(plan, outcome) {
  const key = ({ workspace_id, path }) => JSON.stringify([workspace_id, path]);
  const expected = new Set(plan.completed_paths.map(key));
  for (const change of plan.changes) {
    expected.add(key(change));
    if (change.destination) expected.add(key({ workspace_id: change.workspace_id, path: change.destination }));
  }
  return outcome.unresolved_paths.length === 0 && outcome.completed_paths.length === expected.size
    && outcome.completed_paths.every(item => expected.delete(key(item)));
}

function validPlan(plan, workspaces, checkpointId) {
  const path = item => nonempty(item?.workspace_id) && (!workspaces || workspaces.has(item.workspace_id))
    && relativePath(item.path);
  const change = item => path(item) && typeof item.requires_reconciliation === 'boolean'
    && (item.operation === 'move' ? relativePath(item.destination) && item.destination !== item.path
      : ['create', 'replace', 'delete'].includes(item.operation) && item.destination === undefined);
  const blocker = item => path(item) && (item.kind === 'intervening_change'
    ? nonempty(item.previous_result) && nonempty(item.next_base) && (item.copy_before === null || token(item.copy_before))
    : ['workspace_drift', 'unsettled_managed_mutation', 'uncertain_creation', 'missing_managed_content'].includes(item.kind));
  const limitation = item => nonempty(item?.operation)
    && ['unmanaged_effect', 'external_effect', 'outcome_unknown'].includes(item.kind);
  // The CLI derives the child from this parent, checkpoint and parent revision.
  const child = id => {
    const prefix = `${plan.session_id}:rewind:${plan.checkpoint_id}:r`;
    return nonempty(id) && id.startsWith(prefix) && /^[0-9]+$/.test(id.slice(prefix.length));
  };
  const { existing_child_session_id: existing, outcome } = plan;
  return plan.schema_version === 4 && token(plan.preview_id)
    && nonempty(plan.checkpoint_id) && (!checkpointId || plan.checkpoint_id === checkpointId)
    && count(plan.checkpoint_revision) && count(plan.discarded_ledger_entries)
    && plan.unmanaged_workspace_coverage === 'not_enumerated'
    && list(plan.changes, change) && list(plan.blockers, blocker) && list(plan.limitations, limitation)
    && (plan.managed_coverage === 'blocked' || (!plan.blockers.length
      && plan.managed_coverage === (plan.limitations.length ? 'managed_only' : 'managed_full')))
    && list(plan.completed_paths, path) && (existing === null ? !plan.completed_paths.length : child(existing))
    && (outcome === null || (child(outcome?.child_session_id) && (!existing || existing === outcome.child_session_id)
      && ['completed', 'conflict', 'recovery_required'].includes(outcome.state)
      && list(outcome.completed_paths, path) && outcome.managed_paths === outcome.completed_paths.length
      && list(outcome.unresolved_paths, path)
      && (outcome.state !== 'completed' || completedScopeMatches(plan, outcome))));
}

function invoke(spawnImpl, executable, args, cwd) {
  return new Promise((resolve, reject) => {
    const child = spawnImpl(executable, args, { cwd, shell: false, stdio: ['ignore', 'pipe', 'pipe'] });
    const chunks = [];
    let bytes = 0;
    let stderr = '';
    let failure;
    child.on('error', error => {
      if (!child.pid) reject(new Error(`Could not start CodePursuit (${error.code || 'spawn failed'}).`));
      else failure = 'CodePursuit reported a process error.';
    });
    // Drain both streams until close. A write may already have happened even if its output is lost.
    child.stdout.on('data', chunk => {
      bytes += chunk.length;
      if (bytes > 8 * 1024 * 1024) failure = 'The recovery result exceeds 8 MiB.';
      else chunks.push(chunk);
    });
    child.stderr.on('data', chunk => { stderr = (stderr + chunk).slice(-4096); });
    child.stdout.on('error', () => { failure = 'Could not read the recovery result.'; });
    child.stderr.on('error', () => { failure = 'Could not read the recovery diagnostics.'; });
    child.once('close', (code, signal) => resolve({ code, signal, failure, stderr, chunks }));
  });
}

async function runRecovery(owner, { action, checkpointId, previewId }, spawnImpl = spawn) {
  const { executable, configPath, workspaceRoot, sessionId, disclosure } = owner;
  if (![executable, configPath, workspaceRoot].every(value => nonempty(value) && isAbsolute(value))
      || !nonempty(sessionId) || sessionId.startsWith('-')) {
    throw new Error('Recovery requires the selected executable, configuration, Workspace and Session.');
  }
  const workspace = disclosure?.workspace;
  const workspaces = workspace && new Set([workspace.workspace_id, ...(workspace.linked_workspaces || []).map(w => w.workspace_id)]);
  const checkpoint = action === 'checkpoint';
  const apply = action === 'apply';
  if (!checkpoint && !apply && action !== 'preview') throw new Error('Unknown recovery action.');
  const args = [checkpoint ? 'checkpoint' : 'rewind', '--config', configPath, '--json'];
  if (!checkpoint && (apply || (checkpointId != null && checkpointId !== ''))) {
    if (!nonempty(checkpointId)) throw new Error('Choose a checkpoint before applying a rewind.');
    args.push('--to', checkpointId);
  }
  if (apply) {
    if (!token(previewId)) throw new Error('Review the rewind preview before confirming.');
    args.push('--apply', '--confirm-scope', previewId);
  }
  args.push(sessionId);
  const { code, signal, failure, stderr, chunks } = await invoke(spawnImpl, executable, args, workspaceRoot);
  function unconfirmed(message, name = 'Error') {
    if (checkpoint || apply) {
      name = 'OutcomeUnknown';
      message += ' The outcome is unknown. Check the Session and files before trying again.';
    }
    throw Object.assign(new Error(message), { name });
  }
  if (signal || code === 130) unconfirmed(`Recovery was interrupted (${signal || code}).`, 'AbortError');
  if (failure) unconfirmed(failure);
  if (code === 4 && action === 'preview' && !chunks.length && stderr.includes('rewind.action_required')) {
    throw new Error('This Session has no checkpoint. Create one before previewing a rewind.');
  }
  if (code !== 0 && (code !== 4 || checkpoint)) {
    const detail = redactStderr(stderr) || `CodePursuit recovery failed (exit ${code}).`;
    if (code === 2) throw new Error(detail);
    unconfirmed(detail);
  }
  let result;
  try { result = JSON.parse(new TextDecoder('utf-8', { fatal: true }).decode(Buffer.concat(chunks))); }
  catch { unconfirmed('CodePursuit returned invalid recovery JSON.'); }
  if (result?.session_id !== sessionId || !(checkpoint
    ? validCheckpoint(result, workspaces) : validPlan(result, workspaces, checkpointId))) {
    unconfirmed('The recovery result is incomplete or does not match the selected Session and checkpoint.');
  }
  if (checkpoint) return result;

  const blocked = result.managed_coverage === 'blocked' || result.blockers.length > 0;
  const state = result.outcome?.state;
  if (apply) {
    // Exit 4 can carry a previously completed child together with a new, unconfirmed preview.
    if (code === 4) {
      const message = state && state !== 'completed' ? `Rewind reported ${state}. Check the child Session and unresolved paths.`
        : blocked ? 'Rewind is blocked. Check the reported conflicts.' : 'The rewind preview changed. Review it again.';
      throw Object.assign(new Error(message), { result });
    }
    if (blocked || state !== 'completed' || result.preview_id !== previewId) {
      unconfirmed('CodePursuit did not confirm the reviewed rewind.');
    }
  } else if (blocked !== (code === 4) || (state && (!result.existing_child_session_id || (!blocked && state !== 'completed')))) {
    throw new Error('CodePursuit returned an inconsistent rewind preview.');
  }
  return result;
}

module.exports = { runRecovery };
