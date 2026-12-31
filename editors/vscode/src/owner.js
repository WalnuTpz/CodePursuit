'use strict';

const { EventEmitter } = require('node:events');
const { randomUUID } = require('node:crypto');
const {
  JsonlDecoder,
  MAX_ITEM_PAGE_BYTES,
  decodeEnvelope,
  encodeEnvelope,
} = require('./protocol');

const TERMINAL_STATES = new Set(['committed', 'interrupted', 'failed', 'recovery_required']);
const TERMINAL_OR_SETTLED_STATES = new Set([...TERMINAL_STATES, 'idle']);
const STDIN_FAILURE_MESSAGE = 'The Headless owner stdin failed; no request was replayed.';
const ATTEMPT_OUTCOMES = new Set(['completed', 'incomplete', 'refused', 'failed', 'cancelled', 'outcome_unknown']);
const MAX_DISPATCH_NOT_STARTED_REASON_BYTES = 1024;
const MAX_PROVIDER_OBSERVED_ITEM_BYTES = 64 * 1024;
const MAX_PROVIDER_RETAINED_BYTES = 256 * 1024;
const FAILURE_CLASSES = new Set([
  'transport', 'authentication', 'rate_limit', 'quota_or_billing', 'overload',
  'invalid_request', 'content_or_safety_filter', 'unsupported_capability', 'provider_error',
]);
const PROVIDER_TEXT_WHITESPACE = /^[\u0009-\u000d\u0020\u0085\u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000]*$/u;

function nonemptyProviderText(value) {
  return typeof value === 'string' && !PROVIDER_TEXT_WHITESPACE.test(value)
    && !/[\ud800-\udfff]/u.test(value);
}

function hasFields(value, required, optional = []) {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    && required.every(key => Object.hasOwn(value, key))
    && Object.keys(value).every(key => required.includes(key) || optional.includes(key));
}

function validDisclosure(data) {
  if (![4, 5].includes(data.schema_version)
      || !hasFields(data, ['schema_version', 'provider', 'workspace', 'credential', 'approval_policy',
        'collaboration_mode', 'sandbox', 'provider_egress'], ['approval_authority'])) return false;
  const provider = data.provider;
  const optional = ['reasoning_effort', 'anthropic_speed', 'anthropic_thinking', 'gemini_thinking'];
  if (data.schema_version === 5) optional.push('service_tier');
  return hasFields(provider, ['kind', 'origin', 'transport', 'base_path', 'destination_fingerprint',
    'api_surface', 'api_revision', 'model', 'data_scope', 'capability_evidence', 'live_verification'], optional)
    && hasFields(data.credential, ['source', 'environment_variable', 'presence', 'last_validation'])
    && hasFields(data.workspace, ['workspace_id', 'root', 'read_scope', 'managed_mutation_scope', 'process_mutation_scope',
      'instruction_policy', 'instruction_trust', 'linked_instructions'], ['linked_workspaces', 'reference_directories'])
    && hasFields(data.sandbox, ['required_for_process_tools', 'selected_policy', 'observed'], ['read_only_toolchain_roots'])
    && hasFields(data.provider_egress, ['origin', 'destination_fingerprint', 'scope', 'expires_at_unix_ms', 'status'])
    && Object.values(provider).every(value => typeof value === 'string')
    && nonemptyProviderText(provider.model)
    && (provider.service_tier === undefined || /^[A-Za-z0-9_-]{1,64}$/.test(provider.service_tier));
}

const CALL_FIELDS = ['attempt_id', 'tool_call_id'];
const DURABLE_FIELDS = {
  TurnStarted: [], TurnCommitStarted: [], TurnCommitted: [], TurnInterrupted: [], TurnFailed: [], RecoveryRequired: [],
  ModelAttemptStarted: ['attempt_id'],
  AssistantItemCommitted: ['attempt_id', 'assistant_item_id'],
  ToolProposalRecorded: CALL_FIELDS,
  ApprovalRequested: [...CALL_FIELDS, 'approval_id'],
  ApprovalResolved: [...CALL_FIELDS, 'approval_id', 'decision', 'rejection_note'],
  EffectPrepared: [...CALL_FIELDS, 'effect_id'],
  EffectExecutionStarted: [...CALL_FIELDS, 'effect_id'],
  EffectOutcomeRecorded: [...CALL_FIELDS, 'effect_id', 'outcome', 'result'],
  WorkspaceMutationPrepared: ['mutation_id', 'effect_id'],
  WorkspaceMutationApplied: ['mutation_id'],
  WorkspaceMutationFinalized: ['mutation_id'],
  ToolOutcomeCommitted: [...CALL_FIELDS, 'outcome'],
  ContextCompacted: ['context_epoch'],
  ReviewStarted: ['turn_id', 'workspace_id', 'target', 'task', 'scope', 'resolved_base',
    'selected_paths', 'child_session_id', 'provider', 'model'],
  ReviewOutcomeCommitted: ['turn_id', 'outcome', 'result'],
  LocalShellStarted: ['turn_id', 'command', 'scope'],
  LocalShellOutcomeCommitted: ['turn_id', 'outcome', 'result'],
};

function validDurableEvent(frame) {
  const { schema_version: version, event, session_id, turn_id, sequence, timestamp } = frame.payload;
  if (!hasFields(frame.payload, ['schema_version', 'event_id', 'session_id', 'turn_id', 'sequence',
    'timestamp', 'canonical_digest_input_version', 'event'])
      || !hasFields(version, ['major', 'minor']) || version.major !== 1
      || !Number.isSafeInteger(version.minor) || version.minor < 0
      || !hasFields(timestamp, ['unix_milliseconds', 'source'])
      || !Number.isSafeInteger(timestamp.unix_milliseconds) || typeof timestamp.source !== 'string'
      || frame.payload.canonical_digest_input_version !== 1 || !nonemptyProviderText(frame.payload.event_id)
      || session_id !== frame.session_id || !nonemptyProviderText(turn_id) || turn_id !== frame.turn_id
      || !Number.isSafeInteger(sequence) || sequence <= 0 || sequence !== frame.sequence || sequence !== frame.cursor
      || !hasFields(event, ['kind', 'payload']) || typeof event.kind !== 'string'
      || !Object.hasOwn(DURABLE_FIELDS, event.kind)) return false;
  const { kind, payload } = event;
  const optional = kind === 'TurnFailed' ? ['reason'] : kind === 'ReviewStarted' ? ['resolved_head', 'branch'] : [];
  if (!hasFields(payload, DURABLE_FIELDS[kind], optional)
      || !Object.keys(payload).every(key => !key.endsWith('_id') || nonemptyProviderText(payload[key]))
      || (payload.turn_id !== undefined && payload.turn_id !== turn_id)) return false;
  if (kind === 'ApprovalResolved') {
    return ['AllowOnce', 'Deny', 'StandingGrant'].includes(payload.decision)
      && (payload.rejection_note === null || typeof payload.rejection_note === 'string');
  }
  if (kind === 'LocalShellStarted') return ['workspace', 'host'].includes(payload.scope);
  if (Object.hasOwn(payload, 'result')) {
    return ['Applied', 'Cancelled', 'TimedOut', 'Failed', 'OutcomeUnknown'].includes(payload.outcome);
  }
  return true;
}

function validProviderText(value) {
  return nonemptyProviderText(value) && Buffer.byteLength(value, 'utf8') <= 1024;
}

function validProviderObservation(observation) {
  if (observation == null) return true;
  if (typeof observation !== 'object' || Array.isArray(observation)
      || Object.keys(observation).length !== 5
      || !Object.keys(observation).every((key) => ['turn_id', 'attempt_id', 'items', 'omitted_items', 'omitted_bytes'].includes(key))
      || !nonemptyProviderText(observation.turn_id) || !nonemptyProviderText(observation.attempt_id)
      || !Array.isArray(observation.items)
      || !Number.isSafeInteger(observation.omitted_items) || observation.omitted_items < 0
      || !Number.isSafeInteger(observation.omitted_bytes) || observation.omitted_bytes < observation.omitted_items
      || (observation.omitted_items === 0 && observation.omitted_bytes !== 0)
      || (observation.items.length === 0 && observation.omitted_items === 0)) return false;

  const ids = new Set();
  let retainedTotal = 0;
  for (const item of observation.items) {
    if (!item || typeof item !== 'object' || Array.isArray(item)
        || Object.keys(item).length !== 4
        || !Object.keys(item).every((key) => ['assistant_item_id', 'observed_bytes', 'retained_bytes', 'truncated'].includes(key))
        || !nonemptyProviderText(item.assistant_item_id)
        || !Number.isSafeInteger(item.observed_bytes) || !Number.isSafeInteger(item.retained_bytes)
        || item.retained_bytes <= 0 || item.retained_bytes > item.observed_bytes
        || item.observed_bytes > MAX_PROVIDER_OBSERVED_ITEM_BYTES
        || typeof item.truncated !== 'boolean' || item.truncated !== (item.retained_bytes < item.observed_bytes)
        || ids.has(item.assistant_item_id)) return false;
    ids.add(item.assistant_item_id);
    retainedTotal += item.retained_bytes;
    if (retainedTotal > MAX_PROVIDER_RETAINED_BYTES) return false;
  }
  return true;
}

function validCurrentProviderRetry(retry) {
  if (retry == null) return true;
  if (typeof retry !== 'object' || Array.isArray(retry)
      || Object.keys(retry).length !== 3
      || !Object.keys(retry).every((key) => ['attempt_id', 'retry_at_unix_ms', 'terminal_cause'].includes(key))
      || !nonemptyProviderText(retry.attempt_id)
      || !Number.isSafeInteger(retry.retry_at_unix_ms) || retry.retry_at_unix_ms < 0) return false;
  const cause = retry.terminal_cause;
  return !!cause && typeof cause === 'object' && !Array.isArray(cause)
    && Object.keys(cause).length === 4
    && Object.keys(cause).every((key) => ['kind', 'class', 'code', 'message'].includes(key))
    && cause.kind === 'failure' && FAILURE_CLASSES.has(cause.class)
    && validProviderText(cause.code) && validProviderText(cause.message);
}

function validCurrentAttemptObservation(observation) {
  if (observation == null) return true;
  if (typeof observation !== 'object' || Array.isArray(observation)
      || Object.keys(observation).some((key) => !['attempt_id', 'outcome', 'response_rejection', 'dispatch_not_started'].includes(key))
      || typeof observation.attempt_id !== 'string' || !observation.attempt_id
      || (observation.outcome != null && !ATTEMPT_OUTCOMES.has(observation.outcome))) return false;
  const hasRejection = Object.hasOwn(observation, 'response_rejection');
  const hasNotSent = Object.hasOwn(observation, 'dispatch_not_started');
  if (hasRejection === hasNotSent) return false;
  if (hasNotSent) {
    const fact = observation.dispatch_not_started;
    return observation.outcome == null && !!fact && typeof fact === 'object' && !Array.isArray(fact)
      && Object.keys(fact).length === 2
      && typeof fact.reason === 'string' && typeof fact.truncated === 'boolean'
      && Buffer.byteLength(fact.reason, 'utf8') <= MAX_DISPATCH_NOT_STARTED_REASON_BYTES;
  }
  const rejection = observation.response_rejection;
  return !!rejection && typeof rejection === 'object' && !Array.isArray(rejection)
    && Object.keys(rejection).every((key) => ['kind', 'actual_bytes', 'limit_bytes'].includes(key))
    && ['replay_capacity_exceeded', 'assistant_text_capacity_exceeded', 'tool_arguments_capacity_exceeded'].includes(rejection.kind)
    && Number.isSafeInteger(rejection.actual_bytes) && rejection.actual_bytes >= 0
    && Number.isSafeInteger(rejection.limit_bytes) && rejection.limit_bytes >= 0;
}

class OwnerClient extends EventEmitter {
  constructor({ child, sessionId, executable, configPath, workspaceRoot }) {
    super();
    this.child = child;
    this.sessionId = sessionId;
    this.executable = executable;
    this.configPath = configPath;
    this.workspaceRoot = workspaceRoot;
    this.state = 'starting';
    this.disclosure = null;
    this.initialObservationConfirmed = false;
    this.snapshot = null;
    this.pendingStart = null;
    this.revision = null;
    this.consumedCursor = 0;
    this.hasEventSequence = false;
    this.snapshotCursor = 0;
    this.snapshotGeneration = 0;
    this.items = [];
    this.inflight = null;
    this.decoder = new JsonlDecoder();
    this.releasing = false;
    this.exitResult = null;
    this.stderrCapture = '';
    if (child.stderr) {
      child.stderr.setEncoding('utf8');
      child.stderr.on('data', (chunk) => this._captureStderr(chunk));
    }
    child.stdin.on('error', () => this._markUnknown(STDIN_FAILURE_MESSAGE));
    this._closed = new Promise((resolve) => { this._resolveClosed = resolve; });
    this._disclosed = new Promise((resolve, reject) => {
      this._resolveDisclosure = resolve;
      this._rejectDisclosure = reject;
    });
    child.stdout.setEncoding('utf8');
    child.stdout.on('data', (chunk) => this._onStdout(chunk));
    child.stdout.on('error', () => this._markUnknown('Headless stdout failed. No request was replayed.'));
    child.stdout.on('end', () => {
      try { this.decoder.finish(); }
      catch { this._markUnknown('Headless closed stdout with an incomplete response.'); }
      if (!this.releasing && this.state === 'running') {
        this._markUnknown('Headless closed stdout unexpectedly. No request was replayed.');
      }
    });
    child.on('error', (error) => {
      const detail = error && error.code ? ` (${error.code})` : '';
      const base = `Could not run the selected CodePursuit executable${detail}.`;
      this._markUnknown(this.initialObservationConfirmed ? base : this._startupMessage(base));
    });
    child.on('exit', (code, signal) => {
      if (!this.releasing) {
        const suffix = signal ? ` after signal ${signal}` : ` with exit code ${code}`;
        const base = `The Headless owner disconnected unexpectedly${suffix}; no request was replayed.`;
        this._markUnknown(this.initialObservationConfirmed ? base : this._startupMessage(base));
      }
    });
    child.on('close', (code, signal) => {
      this.exitResult = { code, signal };
      if (this.releasing && code === 0) {
        this.state = 'released';
        this._rejectPending(new Error('The Headless owner released before the outstanding request settled.'));
        this.emit('released');
      } else if (this.state !== 'unknown') {
        this._markUnknown('The Headless owner closed before a confirmed release.');
      }
      this._resolveClosed(this.exitResult);
    });
  }

  static launch({ spawnImpl, executable, configPath, sessionId, workspaceRoot, createFirst = false }) {
    const args = ['headless', configPath];
    if (!createFirst) args.push('--session', sessionId);
    args.push('--local-approvals');
    const child = spawnImpl(executable, args, {
      cwd: workspaceRoot,
      shell: false,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    return new OwnerClient({ child, sessionId, executable, configPath, workspaceRoot });
  }

  async waitForDisclosure(timeoutMs = 15000) {
    if (this.disclosure) return this.disclosure;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        const message = this._startupMessage('CodePursuit did not provide its startup disclosure.');
        this._markUnknown(message);
      }, timeoutMs);
      this._disclosed.then((value) => {
        clearTimeout(timer);
        resolve(value);
      }, (error) => {
        clearTimeout(timer);
        reject(error);
      });
    });
  }

  async observe() {
    const commandId = `vscode-${randomUUID()}`;
    return this._request({
      kind: 'command.observe',
      commandId,
      turnId: null,
      payload: { command_id: commandId },
      mode: 'observe',
    });
  }

  async sendControl(kind, payload, turnId) {
    const commandId = `vscode-${randomUUID()}`;
    return this._request({
      kind,
      commandId,
      turnId,
      payload: { ...payload, command_id: commandId },
      mode: 'control',
    });
  }

  async query(kind, payload, turnId) {
    const commandId = `vscode-${randomUUID()}`;
    const replyKind = kind === 'command.preview_approval'
      ? 'approval.preview'
      : kind === 'command.read_item' ? 'item.read' : null;
    if (!replyKind) throw new TypeError(`unsupported Headless query: ${kind}`);
    return this._request({
      kind,
      commandId,
      turnId,
      payload: { ...payload, command_id: commandId },
      mode: 'query',
      replyKind,
    });
  }

  async readItem(item, turnId) {
    let offset = 0;
    let json = '';
    for (;;) {
      const reply = await this.query('command.read_item', {
        item,
        offset,
        limit: MAX_ITEM_PAGE_BYTES,
      }, turnId);
      const page = reply.payload;
      if (page.offset !== offset || typeof page.content !== 'string'
          || !Number.isSafeInteger(page.next_offset) || page.next_offset < offset
          || typeof page.done !== 'boolean') {
        throw new Error('CodePursuit returned an invalid item page.');
      }
      const size = Buffer.byteLength(page.content, 'utf8');
      if (size > MAX_ITEM_PAGE_BYTES || page.next_offset !== offset + size
          || (!page.done && size === 0)) {
        throw new Error('CodePursuit returned an invalid item page length.');
      }
      json += page.content;
      offset = page.next_offset;
      if (page.done) break;
    }
    try { return JSON.parse(json); }
    catch { throw new Error('CodePursuit returned incomplete item JSON.'); }
  }

  async waitForSnapshot(predicate, { afterGeneration = this.snapshotGeneration } = {}) {
    if (this.snapshot && this.snapshotGeneration > afterGeneration && predicate(this.snapshot)) {
      return this.snapshot;
    }
    if (this.state === 'unknown' || this.state === 'released') {
      throw new Error('The Headless owner is no longer available.');
    }
    return new Promise((resolve, reject) => {
      const onSnapshot = (snapshot, generation) => {
        if (generation > afterGeneration && predicate(snapshot)) {
          cleanup();
          resolve(snapshot);
        }
      };
      const onUnknown = (message) => {
        cleanup();
        reject(new Error(message));
      };
      const onReleased = () => {
        cleanup();
        reject(new Error('The Headless owner was released before the requested snapshot arrived.'));
      };
      const cleanup = () => {
        this.off('snapshot', onSnapshot);
        this.off('unknown', onUnknown);
        this.off('released', onReleased);
      };
      this.on('snapshot', onSnapshot);
      this.on('unknown', onUnknown);
      this.on('released', onReleased);
    });
  }

  async waitForIdle() {
    if (!this.inflight) return;
    if (this.state === 'unknown' || this.state === 'released') {
      throw new Error('The Headless owner is no longer available.');
    }
    return new Promise((resolve, reject) => {
      const onIdle = () => { cleanup(); resolve(); };
      const onUnknown = (message) => { cleanup(); reject(new Error(message)); };
      const onReleased = () => { cleanup(); reject(new Error('The Headless owner was released before its request settled.')); };
      const cleanup = () => {
        this.off('idle', onIdle);
        this.off('unknown', onUnknown);
        this.off('released', onReleased);
      };
      this.on('idle', onIdle);
      this.on('unknown', onUnknown);
      this.on('released', onReleased);
    });
  }

  async waitForTerminal(turnId) {
    if (this.snapshot && this.snapshot.turn && this.snapshot.turn.turn_id === turnId
        && TERMINAL_STATES.has(this.snapshot.turn.state)) return this.snapshot;
    return this._waitForAnySnapshot((snapshot) => snapshot.turn
      && snapshot.turn.turn_id === turnId && TERMINAL_STATES.has(snapshot.turn.state));
  }

  async waitForSettled() {
    if (this.snapshot && (!this.snapshot.turn || TERMINAL_OR_SETTLED_STATES.has(this.snapshot.turn.state))) {
      return this.snapshot;
    }
    return this._waitForAnySnapshot((snapshot) => !snapshot.turn
      || TERMINAL_OR_SETTLED_STATES.has(snapshot.turn.state));
  }

  async releaseInput() {
    if (this.state === 'released') return this.exitResult;
    if (this.state === 'unknown') throw new Error('The Headless owner has an unknown outcome; it cannot be released safely.');
    this.releasing = true;
    this.state = 'releasing';
    this.child.stdin.end();
    const result = await this._closed;
    if (result.code !== 0 || result.signal) {
      this.state = 'unknown';
      throw new Error('The Headless owner did not confirm a clean release; do not assume handoff succeeded.');
    }
    return result;
  }

  _request({ kind, commandId, turnId, payload, mode, replyKind }) {
    if (this.state === 'unknown' || this.state === 'released' || this.state === 'releasing') {
      return Promise.reject(new Error('The Headless owner is not available for requests.'));
    }
    if (this.inflight) {
      return Promise.reject(new Error('A CodePursuit control or query request is already outstanding.'));
    }
    const cursor = mode === 'query' ? this.snapshotCursor : this.consumedCursor;
    const line = encodeEnvelope({ kind, sessionId: this.sessionId, turnId, cursor, payload });
    return new Promise((resolve, reject) => {
      const pending = { commandId, kind, mode, replyKind, turnId, resolve, reject, acknowledged: false };
      if (kind === 'command.read_item') pending.itemKind = payload.item.kind;
      if (kind === 'command.start_turn') {
        pending.previousTurnId = this.snapshot?.turn?.turn_id;
      }
      // A decision can belong to a Turn that was opened in another client.
      // Preserve its identity before writing, without saving or replaying the decision.
      if (kind === 'command.start_turn' || (mode === 'control' && !this.pendingStart
          && turnId && this.snapshot?.turn?.turn_id === turnId)) {
        this.pendingStart = {
          turnId, workspaceRoot: this.workspaceRoot, database: this.database, databaseId: this.databaseId,
          state: kind === 'command.start_turn' ? 'sending' : this.snapshot.turn.state,
        };
        this.emit('startPending');
      }
      this.inflight = pending;
      try {
        this.child.stdin.write(line, (error) => {
          if (error) this._markUnknown(STDIN_FAILURE_MESSAGE);
        });
      } catch {
        this._markUnknown(STDIN_FAILURE_MESSAGE);
      }
    });
  }

  _onStdout(chunk) {
    try {
      for (const line of this.decoder.push(chunk)) {
        if (this.state === 'unknown' || this.state === 'released') break;
        this._onFrame(decodeEnvelope(line));
      }
    } catch {
      this._markUnknown('The Headless owner sent an invalid or oversized JSONL response. No request was replayed.');
    }
  }

  _onFrame(frame) {
    if (frame.session_id !== this.sessionId) {
      this._markUnknown('The Headless owner reported a different Session.');
      return;
    }
    const snapshot = frame.kind === 'snapshot';
    const durable = frame.kind === 'event.durable' || frame.kind === 'event.durable_reference';
    if (!hasFields(frame, ['protocol', 'kind', 'required', 'session_id', 'turn_id', 'sequence', 'cursor', 'payload'],
      snapshot || durable ? ['previous_event_sequence'] : [])) {
      this._markUnknown('Headless sent an invalid response envelope.');
      return;
    }
    if (!durable && frame.sequence !== null) {
      this._markUnknown(`The Headless owner sent an unsupported required response or event sequence (${frame.kind}).`);
      return;
    }
    if (snapshot || durable) {
      const previous = frame.previous_event_sequence;
      const duplicate = durable && frame.sequence <= this.consumedCursor;
      if (frame.required !== true || (snapshot && (frame.cursor < this.consumedCursor || frame.cursor < this.snapshotCursor
          || frame.payload.revision < this.revision || frame.payload.revision < this.inflight?.acceptedRevision))) {
        this._markUnknown('Headless sent a stale snapshot or an invalid history frame. Check the Session before retrying.');
        return;
      }
      // Private records leave gaps. Only a replay can name an earlier public predecessor.
      if (previous !== undefined || this.hasEventSequence) {
        if (!Number.isSafeInteger(previous) || previous < 0
            || (duplicate ? previous >= frame.sequence : previous !== this.consumedCursor)) {
          this._markUnknown('Headless event history is incomplete. Reconnect from the last saved event.');
          return;
        }
        this.hasEventSequence = true;
      }
    }
    if (frame.kind === 'invocation.disclosure') {
      if (frame.required !== true || !validDisclosure(frame.payload)) {
        this._markUnknown('Invalid or unsupported Headless disclosure. This editor supports versions 4 and 5.');
        return;
      }
      this.disclosure = frame.payload;
      this.state = 'running';
      this._resolveDisclosure(frame.payload);
      this.emit('disclosure', frame.payload);
    } else if (frame.kind === 'snapshot') {
      if (!Number.isSafeInteger(frame.payload.revision) || frame.payload.revision < 0) {
        this._markUnknown('The Headless owner sent a snapshot without a valid revision.');
        return;
      }
      if (!validCurrentAttemptObservation(frame.payload.current_attempt_observation)) {
        this._markUnknown('The Headless owner sent an invalid current attempt observation.');
        return;
      }
      if (!validCurrentProviderRetry(frame.payload.current_provider_retry)) {
        this._markUnknown('The Headless owner sent an invalid Provider retry observation.');
        return;
      }
      const providerObservation = frame.payload.current_provider_observation;
      if (Object.hasOwn(frame.payload, 'current_provider_observation_omitted')
          && (typeof frame.payload.current_provider_observation_omitted !== 'boolean' || providerObservation != null)) {
        this._markUnknown('The Headless owner sent an invalid Provider output observation omission marker.');
        return;
      }
      if (!validProviderObservation(providerObservation)
          || (providerObservation != null && (!frame.payload.turn || frame.payload.turn.turn_id !== providerObservation.turn_id))) {
        this._markUnknown('The Headless owner sent an invalid Provider output observation.');
        return;
      }
      if (providerObservation) {
        for (const item of providerObservation.items) {
          this._rememberItem(providerObservation.turn_id, {
            kind: 'provider_observation',
            attempt_id: providerObservation.attempt_id,
            assistant_item_id: item.assistant_item_id,
          });
        }
      }
      this.snapshot = frame.payload;
      this.revision = frame.payload.revision;
      this.snapshotCursor = frame.cursor;
      this.snapshotGeneration += 1;
      this.emit('snapshot', this.snapshot, this.snapshotGeneration);
      const pending = this.inflight;
      // Automatic compaction publishes the previous settled Turn before starting the new one.
      const preparingStart = pending?.previousTurnId && this.snapshot.turn?.turn_id === pending.previousTurnId
        && TERMINAL_STATES.has(this.snapshot.turn.state);
      if (pending?.acknowledged && !preparingStart) {
        if (pending.mode === 'control' && this.snapshot.turn?.turn_id !== pending.turnId) {
          this._rejectPending(new Error(`Headless did not confirm ${pending.kind} for Turn ${pending.turnId}. Check the Session before retrying.`));
        } else {
          if (pending.mode === 'observe') this.initialObservationConfirmed = true;
          this._resolvePending(this.snapshot);
        }
      }
    } else if (frame.kind === 'event.durable') {
      const sequence = frame.sequence;
      if (!validDurableEvent(frame)) {
        this._markUnknown('The Headless owner sent an unsupported or incomplete durable event.');
        return;
      }
      if (sequence <= this.consumedCursor) return;
      this._recordDurable(frame);
      this.consumedCursor = sequence;
      this.emit('durable', frame.payload);
    } else if (frame.kind === 'event.durable_reference') {
      const sequence = frame.sequence;
      const { event_kind: eventKind, item } = frame.payload;
      if (!Number.isSafeInteger(sequence) || sequence <= 0 || frame.cursor !== sequence
          || !nonemptyProviderText(frame.turn_id) || !hasFields(frame.payload, ['event_kind', 'item'])
          || typeof eventKind !== 'string' || !Object.hasOwn(DURABLE_FIELDS, eventKind)
          || !hasFields(item, ['kind', 'sequence']) || item.kind !== 'event'
          || item.sequence !== sequence) {
        this._markUnknown('The Headless owner sent an invalid durable event reference.');
        return;
      }
      if (sequence <= this.consumedCursor) return;
      if (eventKind === 'TurnStarted') this._retainReplayItems();
      this._rememberItem(frame.turn_id, { kind: 'event', sequence }, eventKind);
      this.consumedCursor = sequence;
      this.emit('durableReference', frame);
    } else if (frame.kind === 'problem') {
      const message = safeProblemMessage(frame.payload);
      const error = new Error(this.initialObservationConfirmed ? message : this._startupMessage(message));
      error.name = 'HeadlessProblem';
      error.code = frame.payload.code;
      // Startup warnings can arrive after disclosure while the first observe is in flight.
      const startupWarning = !this.initialObservationConfirmed && frame.payload.cause_class === 'recovery'
        && (error.code === 'mcp.server_unavailable' || error.code === 'lsp.server_unavailable');
      const itemKind = this.inflight?.itemKind;
      if (this.inflight && !startupWarning) this._rejectPending(error);
      this.emit('problem', frame.payload, itemKind);
    } else if (frame.kind === 'command.ack') {
      this._handleAck(frame);
    } else if (frame.kind === 'approval.preview' || frame.kind === 'item.read') {
      this._handleQueryReply(frame);
    } else if (frame.required !== false || frame.kind.startsWith('command.')) {
      this._markUnknown(`The Headless owner sent an unsupported required response (${frame.kind}).`);
    }
    this.emit('frame', frame);
  }

  _retainReplayItems() {
    // A later terminal Turn can follow the editor's answers and tool results in the same replay.
    this.items = this.items.filter(entry => entry.item.kind === 'event'
      || (entry.turnId === this.pendingStart?.turnId && (entry.item.kind === 'assistant' || entry.outcomeSequence)));
  }

  _recordDurable(frame) {
    const { turn_id: turnId, event: { kind: eventKind, payload: eventPayload } } = frame.payload;
    if (eventKind === 'TurnStarted') this._retainReplayItems();
    if (eventKind === 'AssistantItemCommitted') {
      this._rememberItem(turnId, { kind: 'assistant', assistant_item_id: eventPayload.assistant_item_id });
    } else if (eventKind === 'ToolProposalRecorded' || eventKind === 'ToolOutcomeCommitted') {
      this._rememberItem(turnId, {
        kind: 'tool',
        attempt_id: eventPayload.attempt_id,
        tool_call_id: eventPayload.tool_call_id,
      }, eventKind === 'ToolOutcomeCommitted' ? eventKind : undefined, frame.sequence);
    }
  }

  _rememberItem(turnId, item, eventKind, sequence) {
    const identity = item.kind === 'event' ? item.sequence
      : item.kind === 'provider_observation' ? JSON.stringify([item.attempt_id, item.assistant_item_id])
        : item.assistant_item_id || `${item.attempt_id}:${item.tool_call_id}`;
    const key = `${turnId}:${item.kind}:${identity}`;
    const index = this.items.findIndex((entry) => entry.key === key);
    if (index !== -1 && eventKind !== 'ToolOutcomeCommitted') return;
    const entry = { key, turnId, item };
    if (eventKind !== undefined) entry.eventKind = eventKind;
    if (item.kind === 'tool' && eventKind === 'ToolOutcomeCommitted') entry.outcomeSequence = sequence;
    if (index === -1) this.items.push(entry);
    else this.items[index] = entry;
  }

  _handleAck(frame) {
    const pending = this.inflight;
    if (!pending) return;
    if (pending.mode === 'query' || !frame.payload || frame.payload.command_id !== pending.commandId) {
      this._markUnknown('A Headless acknowledgement did not match the outstanding request.');
      return;
    }
    // ACK precedes dispatch. A control request still needs its Turn snapshot or a problem.
    if (pending.kind === 'command.start_turn' && !pending.acknowledged) {
      this.pendingStart.state = 'delivered';
      this.emit('startDelivered', pending.turnId);
    }
    pending.acknowledged = true;
    pending.acceptedRevision = frame.payload.accepted_revision;
  }

  _handleQueryReply(frame) {
    const pending = this.inflight;
    if (!pending || pending.mode !== 'query') {
      this._markUnknown('The Headless owner returned an unsolicited query response.');
      return;
    }
    if (frame.kind !== pending.replyKind || frame.payload.command_id !== pending.commandId
        || frame.turn_id !== pending.turnId) {
      this._markUnknown('A Headless query response did not match the outstanding request.');
      return;
    }
    this._resolvePending(frame);
  }

  _resolvePending(value) {
    const pending = this.inflight;
    if (!pending) return;
    this.inflight = null;
    pending.resolve(value);
    this.emit('idle');
  }

  _rejectPending(error) {
    const pending = this.inflight;
    if (!pending) return;
    this.inflight = null;
    pending.reject(error);
    this.emit('idle');
  }

  _captureStderr(chunk) {
    // Retain only a small startup diagnostic tail. Product redaction remains the source of truth.
    const next = `${this.stderrCapture}${String(chunk)}`;
    this.stderrCapture = Buffer.byteLength(next, 'utf8') <= 4096
      ? next
      : Buffer.from(next, 'utf8').subarray(-4096).toString('utf8');
  }

  _startupMessage(message) {
    const detail = redactStderr(this.stderrCapture);
    return detail ? `${message}\n${detail}` : message;
  }

  _markUnknown(message) {
    if (this.state === 'released' || this.state === 'unknown') return;
    this.state = 'unknown';
    const error = new Error(message);
    error.name = 'HeadlessDisconnected';
    this._rejectPending(error);
    this._rejectDisclosure(error);
    // EOF is the only recovery action: it asks the owner to release, never kills it.
    try {
      if (this.child.stdin && !this.child.stdin.destroyed) this.child.stdin.end();
    } catch { /* Preserve the unknown outcome until the actual process close arrives. */ }
    this.emit('unknown', message);
  }

  _waitForAnySnapshot(predicate) {
    if (this.snapshot && predicate(this.snapshot)) return Promise.resolve(this.snapshot);
    if (this.state === 'unknown' || this.state === 'released') {
      return Promise.reject(new Error('The Headless owner is no longer available.'));
    }
    return new Promise((resolve, reject) => {
      const onSnapshot = (snapshot) => {
        if (predicate(snapshot)) {
          cleanup();
          resolve(snapshot);
        }
      };
      const onUnknown = (message) => {
        cleanup();
        reject(new Error(message));
      };
      const onReleased = () => {
        cleanup();
        reject(new Error('The Headless owner was released before the Turn settled.'));
      };
      const cleanup = () => {
        this.off('snapshot', onSnapshot);
        this.off('unknown', onUnknown);
        this.off('released', onReleased);
      };
      this.on('snapshot', onSnapshot);
      this.on('unknown', onUnknown);
      this.on('released', onReleased);
    });
  }
}

async function readToolOutcome(owner, entry) {
  // Tool selectors read only the current Turn. Events remain addressable by Turn and sequence.
  const sequence = entry.outcomeSequence ?? entry.item.sequence;
  const payload = await owner.readItem({ kind: 'event', sequence }, entry.turnId);
  const frame = { payload, session_id: owner.sessionId, turn_id: entry.turnId, sequence, cursor: sequence };
  if (!payload || !validDurableEvent(frame) || payload.event.kind !== 'ToolOutcomeCommitted') {
    throw new Error('The committed tool event does not match its saved reference.');
  }
  const call = payload.event.payload;
  if (entry.item.kind === 'tool' && (entry.item.attempt_id !== call.attempt_id || entry.item.tool_call_id !== call.tool_call_id)) {
    throw new Error('The committed tool event does not match its saved call.');
  }
  return call;
}

function rejectedProposal(call) {
  const outcome = call.outcome;
  return outcome?.kind === 'NotExecuted' && typeof outcome.payload?.reason?.ProposalRejected?.message === 'string';
}

async function readCommittedItem(owner, entry) {
  if (entry.outcomeCall) return { call: entry.outcomeCall };
  if (entry.eventKind === 'ToolOutcomeCommitted' && owner.snapshot?.turn?.turn_id !== entry.turnId) {
    return { call: await readToolOutcome(owner, entry) };
  }
  // A rule change after approval also produces ProposalRejected but keeps the ToolView.
  try {
    return { content: await owner.readItem(entry.item, entry.turnId) };
  } catch (error) {
    if (entry.item.kind !== 'tool' || error.code !== 'interface.item_not_found') throw error;
    // Reuse any references already resolved while selecting the items for this Turn.
    if (entry.rejectedCall) return { call: entry.rejectedCall };
    if (entry.rejectedCall === null) throw error;
    const candidates = entry.outcomeSequence ? [entry] : owner.items.filter(ref =>
      ref.turnId === entry.turnId && ref.item.kind === 'event' && ref.eventKind === 'ToolOutcomeCommitted');
    for (const candidate of candidates) {
      const call = await readToolOutcome(owner, candidate);
      if (call.attempt_id !== entry.item.attempt_id || call.tool_call_id !== entry.item.tool_call_id) continue;
      if (rejectedProposal(call)) return { call };
      break;
    }
    throw error;
  }
}

async function committedItems(owner, turnId) {
  const entries = owner.items.filter((entry) => entry.turnId === turnId);
  const items = entries.filter((entry) => entry.item.kind !== 'event');
  const turn = owner.snapshot?.turn;
  if (turn && turn.turn_id !== turnId) {
    return entries.filter(entry => entry.item.kind === 'assistant' || entry.eventKind === 'ToolOutcomeCommitted');
  }
  // An oversized proposal has no indexed tool selector. Its outcome may also be a reference.
  const hasProposalRef = entries.some(entry => entry.eventKind === 'ToolProposalRecorded');
  if (turn?.turn_id !== turnId || (turn.state === 'committed' && !hasProposalRef)) return items;

  const referenced = new Map();
  const identity = (call) => JSON.stringify([call.attempt_id, call.tool_call_id]);
  const indexed = hasProposalRef && new Set(items.filter(e => e.item.kind === 'tool').map(e => identity(e.item)));
  const eventOnly = new Map();
  for (const entry of entries) {
    if (entry.item.kind !== 'event' || entry.eventKind !== 'ToolOutcomeCommitted') continue;
    const call = await readToolOutcome(owner, entry);
    const key = identity(call);
    if (indexed && !indexed.has(key)) eventOnly.set(entry, call);
    else referenced.set(key, rejectedProposal(call) ? call : null);
  }
  return entries.flatMap(entry => {
    if (entry.item.kind === 'event') {
      return eventOnly.has(entry) ? { ...entry, outcomeCall: eventOnly.get(entry) } : [];
    }
    if (entry.item.kind !== 'tool' || entry.eventKind === 'ToolOutcomeCommitted') return entry;
    const rejectedCall = referenced.get(identity(entry.item));
    if (rejectedCall !== undefined) return { ...entry, rejectedCall };
    return turn.state === 'committed' ? entry : [];
  });
}

function redactStderr(value) {
  const lines = String(value || '').split(/\r?\n/).map((line) => redactText(line)
    .replace(/[\u0000-\u001f\u007f]/g, ' ').trim())
    .filter((line) => line && /error|failed|failure|invalid|config|startup|could not|unavailable|permission|credential|not found|mcp/i.test(line))
    .filter((line) => !/provider|response body|raw response|completion|prompt body|request body/i.test(line)
      || /provider credential is missing\b/i.test(line))
    .slice(-3)
    .map((line) => line.slice(0, 240));
  return lines.join('\n');
}

function safeProblemMessage(problem) {
  const code = typeof problem.code === 'string' ? problem.code : 'headless.problem';
  const message = typeof problem.message === 'string' ? redactText(problem.message).slice(0, 500) : 'CodePursuit rejected the request.';
  const remediation = typeof problem.remediation === 'string' ? redactText(problem.remediation).slice(0, 300) : '';
  return [code, message, remediation].filter(Boolean).join(': ');
}

function redactText(value) {
  return String(value || '')
    .replace(/(authorization\s*[:=]\s*bearer\s+)[^\s,;]+/gi, '$1[redacted]')
    .replace(/\bsk-[A-Za-z0-9_-]{8,}\b/g, '[redacted]')
    .replace(/((?:api[_-]?key|access[_-]?token|refresh[_-]?token|token|credential|secret|password)\s*[:=]\s*)(?:\"[^\"]*\"|'[^']*'|[^\s,;]+)/gi, '$1[redacted]')
    .replace(/([?&](?:token|key|secret|password|credential|api[_-]?key)=)[^&#\s]+/gi, '$1[redacted]')
    .replace(/(https?:\/\/)[^/@\s]+@/gi, '$1[redacted]@');
}

module.exports = { OwnerClient, TERMINAL_STATES, committedItems, readCommittedItem, redactStderr, safeProblemMessage };
