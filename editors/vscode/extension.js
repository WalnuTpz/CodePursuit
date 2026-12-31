'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { isUtf8 } = require('node:buffer');
const { spawn } = require('node:child_process');
const { createHash, randomUUID } = require('node:crypto');
const { OwnerClient, TERMINAL_STATES, committedItems, readCommittedItem, safeProblemMessage } = require('./src/owner');
const {
  appendInlineSnapshots,
  captureSavedLineAttachment,
  dirtySavedSource,
  dirtyTarget,
  formatEditorSnapshot,
  hasFilePath,
  readSavedSource,
  realTargetPath,
  sameSavedSource,
  savedTextMatches,
  wholeLineRange,
} = require('./src/context');
const { encodeEnvelope } = require('./src/protocol');
const { runRecovery } = require('./src/recovery');

const STATE_CONFIG = 'codepursuit.configPath';
const STATE_LAST_OBSERVATION = 'codepursuit.lastObservation';
const MANAGED_OPERATION = 'workspace.managed_mutation.v1';
const BUILTIN_TOOL_PRINCIPAL_ID = 'skein.builtin.coding-tools.v1';
const MAX_INLINE_CONTEXT_BYTES = 64 * 1024;
const PREVIEW_SCHEME = 'codepursuit-preview';

function shortPromptKey(owner) {
  return JSON.stringify([owner.workspaceRoot, owner.database, owner.databaseId, owner.sessionId]);
}

function sameDatabase(left, right) {
  return left.database === right.database && left.databaseId === right.databaseId;
}

function activeTasks(snapshot) {
  return snapshot.background_task_history?.active.length
    ?? snapshot.background_tasks?.filter(task => ['preparing', 'starting', 'running', 'stop_requested'].includes(task.state)).length ?? 0;
}

function headlessPath(workspaceRoot, value) {
  // Keep symlink/.. traversal intact, as in the Headless process.
  return path.isAbsolute(value) ? value : `${workspaceRoot}/${value}`;
}

function activate(context) {
  const vscode = require('vscode');
  const channel = vscode.window.createOutputChannel('CodePursuit');
  const previews = new Map();
  const previewProvider = {
    provideTextDocumentContent(uri) {
      const [opaqueId, side] = uri.path.split('/').filter(Boolean);
      const entry = previews.get(opaqueId);
      return entry && (side === 'before' || side === 'after' || side === 'detail') ? entry[side] || '' : '';
    },
  };
  const client = new ExtensionController({ vscode, context, channel, previews, spawnImpl: spawn });
  context.subscriptions.push(channel);
  context.subscriptions.push(vscode.workspace.registerTextDocumentContentProvider(PREVIEW_SCHEME, previewProvider));
  context.subscriptions.push(vscode.commands.registerCommand('codepursuit.askContinue', () => client.askContinue()));
  context.subscriptions.push(vscode.commands.registerCommand('codepursuit.interrupt', () => client.interrupt()));
  context.subscriptions.push(vscode.commands.registerCommand('codepursuit.release', () => client.release()));
  context.subscriptions.push(vscode.commands.registerCommand('codepursuit.switchWorkspace', () => client.switchWorkspace()));
  context.subscriptions.push(vscode.commands.registerCommand('codepursuit.checkpoint', () => client.checkpoint()));
  context.subscriptions.push(vscode.commands.registerCommand('codepursuit.rewind', () => client.rewind()));
  context.subscriptions.push({ dispose: () => { void client.deactivate(); } });
  return client;
}

async function deactivate() {
  if (activeController) await activeController.deactivate();
}

let activeController;

class ExtensionController {
  constructor({ vscode, context, channel, previews, spawnImpl }) {
    this.vscode = vscode;
    this.context = context;
    this.channel = channel;
    this.previews = previews;
    this.spawnImpl = spawnImpl;
    this.owner = null;
    this.shortPromptDrafts = new Map();
    this.watchingTurns = new WeakMap();
    this.readTurns = new WeakMap();
    this.readingTurn = null;
    this.action = null;
    this.lastRenderedState = null;
    this.idleWaiters = [];
    this.reconnectRequiresReview = false;
    this.persistChain = Promise.resolve();
    activeController = this;
  }

  async askContinue() {
    return this.runControllerAction('Ask / Continue', () => this._askContinue());
  }

  async _askContinue() {
    try {
      const owner = await this.ensureOwner();
      const snapshot = await owner.observe();
      this.renderSnapshot(snapshot, owner.snapshotCursor);
      if (this.reconnectRequiresReview) {
        const turn = snapshot.turn;
        const pending = owner.pendingStart;
        if (pending) {
          const status = ['sending', 'delivered'].includes(pending.state)
            ? 'no start found in the saved history' : pending.state;
          this.channel.appendLine(`[reconnected] Turn ${pending.turnId} · ${status}`);
          if (turn?.turn_id !== pending.turnId && TERMINAL_STATES.has(status)) {
            if (!await this.readCommittedItems(owner, pending.turnId)) {
              this.channel.appendLine('[reconnected] Use Ask / Continue to retry reading the original results.');
              return;
            }
            if (turn) this.channel.appendLine(`[current] Turn ${turn.turn_id} · ${turn.state}`);
          }
          if (owner.state !== 'running') return;
          if (turn?.turn_id !== pending.turnId) {
            owner.items = owner.items.filter(entry => entry.turnId !== pending.turnId || entry.item.kind === 'event');
            owner.pendingStart = null;
            await this.persistObservation(owner);
          }
        }
        if (turn && TERMINAL_STATES.has(turn.state) && !await this.readCommittedItems(owner, turn.turn_id)) {
          this.channel.appendLine('[reconnected] Use Ask / Continue to retry reading the current results.');
          return;
        }
        this.reconnectRequiresReview = false;
        await this.vscode.window.showWarningMessage('Reconnected to the existing Session and observed its current state. No command was replayed. Run Ask / Continue again to choose a new action.');
        return;
      }
      const credentialIssue = disclosedCredentialIssue(owner.disclosure);
      if (credentialIssue) {
        this.channel.appendLine(`[blocked] ${credentialIssue}`);
        await this.vscode.window.showWarningMessage(credentialIssue);
        return;
      }
      const turn = snapshot.turn;
      if (turn) {
        if (TERMINAL_STATES.has(turn.state)) await this.readCommittedItems(owner, turn.turn_id);
        else this.watchTurn(owner, turn.turn_id);
      }
      if (turn && turn.pending_approvals && turn.pending_approvals.length > 0) {
        await this.reviewApproval(owner, snapshot);
        return;
      }
      if (turn && turn.pending_interaction) {
        await this.answerQuestion(owner, snapshot);
        return;
      }
      if (turn && turn.state === 'recovery_required') {
        await this.vscode.window.showWarningMessage('This Session requires recovery. Inspect it with CodePursuit’s existing CLI recovery commands before sending another Turn.');
        return;
      }
      if (turn && !TERMINAL_STATES.has(turn.state)) {
        await this.vscode.window.showInformationMessage(
          `Turn ${turn.turn_id} is ${turn.state}. This first editor slice does not queue guidance; use CodePursuit: Interrupt or wait for the current state.`,
        );
        return;
      }
      await this.startTurn(owner, snapshot);
    } catch (error) {
      this.reportError(error);
    }
  }

  async interrupt() {
    return this.runControllerAction('Interrupt', () => this._interrupt());
  }

  async _interrupt() {
    try {
      const owner = this.owner;
      if (!owner || owner.state !== 'running') {
        await this.vscode.window.showInformationMessage('There is no connected CodePursuit owner to interrupt. Ask / Continue first to observe the Session.');
        return;
      }
      const snapshot = await owner.observe();
      const turn = snapshot.turn;
      if (!turn || TERMINAL_STATES.has(turn.state)) {
        this.renderSnapshot(snapshot, owner.snapshotCursor);
        await this.vscode.window.showInformationMessage('The current Turn is already settled.');
        return;
      }
      if (!this.workspaceStillMatches(owner, await this.preflightWorkspace())) {
        await this.vscode.window.showWarningMessage('The workspace changed. No interrupt was sent. Open the original folder to stop this Turn.');
        return;
      }
      await owner.sendControl('command.interrupt', {
        expected_revision: snapshot.revision,
      }, turn.turn_id);
      this.channel.appendLine(`[interrupt] Requested interruption of Turn ${turn.turn_id}.`);
      const settled = await owner.waitForTerminal(turn.turn_id);
      this.renderSnapshot(settled, owner.snapshotCursor);
    } catch (error) {
      this.reportError(error);
    }
  }

  async release() {
    return this.runControllerAction('Release', () => this._release());
  }

  async _release() {
    try {
      const owner = this.owner;
      if (!owner || owner.state !== 'running') {
        await this.vscode.window.showInformationMessage('There is no connected CodePursuit owner to release.');
        return;
      }
      const snapshot = await owner.observe();
      this.renderSnapshot(snapshot, owner.snapshotCursor);
      const taskCount = snapshot.background_task_history?.total ?? snapshot.background_tasks?.length ?? 0;
      const turn = snapshot.turn;
      const awaitingUser = turn && ((turn.pending_approvals && turn.pending_approvals.length > 0)
        || turn.pending_interaction);
      const warning = awaitingUser
        ? 'Closing stdin releases the editor controller and leaves the pending approval or question unanswered for a later explicit reconnect.'
        : turn && !TERMINAL_STATES.has(turn.state)
          ? 'Closing stdin releases the editor controller; an already accepted Turn may continue until it settles.'
          : 'Closing stdin releases the editor controller and waits for the owner to exit.';
      const active = activeTasks(snapshot);
      const impact = active
        ? ` ${active} background task${active === 1 ? ' is' : 's are'} active. The owner stops active tasks when it exits.`
        : '';
      const target = owner.workspaceRoot ? `Release ${owner.sessionId} in ${owner.workspaceRoot}? ` : '';
      const answer = await this.vscode.window.showWarningMessage(target + warning + impact, { modal: true }, 'Release and wait');
      if (answer !== 'Release and wait') return;
      if (this.workspaceChanged() || this.vscode.workspace?.isTrusted === false) {
        throw new Error('The workspace changed. Review the owner before releasing it.');
      }
      this.channel.appendLine(`[release] Waiting for Headless owner exit${taskCount ? ` (${taskCount} background task(s) observed)` : ''}.`);
      await owner.releaseInput();
      this.channel.appendLine('[released] Headless owner exited cleanly. No GUI or TUI was launched.');
      const command = `codepursuit resume --config ${shellQuote(owner.configPath)} ${shellQuote(owner.sessionId)}`;
      this.channel.appendLine(`[handoff] ${command}`);
      if (snapshot.background_task_history) {
        this.channel.appendLine(`[background] View all task results in the local session export with codepursuit export --config ${shellQuote(owner.configPath)} ${shellQuote(owner.sessionId)}`);
      }
      void this.vscode.window.showInformationMessage(`Owner released. To continue in the WSL terminal, run: ${command}`);
      owner.pendingStart = null;
      await this.persistObservation(owner);
      return true;
    } catch (error) {
      this.reportError(error);
    }
  }

  checkpoint() {
    return this.recover('checkpoint');
  }

  rewind() {
    return this.recover('preview');
  }

  async recoveryBinding(owner) {
    const preflight = await this.preflightWorkspace();
    const config = await readSelectedConfig(owner.configPath, owner.workspaceRoot);
    const executable = await resolveExecutable(this.vscode);
    const executableId = await executableIdentity(executable);
    if (this.owner !== owner || !this.workspaceStillMatches(owner, preflight)
        || !owner.databaseId || !sameDatabase(config, owner) || executable !== owner.executable
        || owner.executableId !== executableId
        || createHash('sha256').update(config.bytes).digest('hex') !== owner.configDigest) {
      throw new Error('The workspace, configuration, executable or database changed. Check the original Session before continuing.');
    }
    return { preflight, config, configPath: owner.configPath, executable, executableId };
  }

  async recover(action) {
    const saving = action === 'checkpoint';
    const button = saving ? 'Create checkpoint' : 'Preview rewind';
    return this.runControllerAction(button, async () => {
      try {
        const owner = await this.ensureOwner();
        if (this.reconnectRequiresReview || owner.pendingStart) {
          throw new Error('Use Ask / Continue to check the previous Turn before working with checkpoints.');
        }
        const snapshot = await owner.observe();
        if (activeTasks(snapshot) || (snapshot.turn && !TERMINAL_STATES.has(snapshot.turn.state))) {
          throw new Error('Wait for the active Turn and background tasks to finish before working with checkpoints.');
        }
        const checkpointId = saving ? undefined : await this.vscode.window.showInputBox({
          prompt: 'Checkpoint ID (leave empty for the latest checkpoint)', ignoreFocusOut: true,
        });
        if (!saving && checkpointId === undefined) return;
        const approved = await this.vscode.window.showWarningMessage(
          `${button} for ${safeLabel(owner.sessionId)}?`, { modal: true, detail: [
            owner.workspaceRoot,
            saving ? 'Save a recovery point for managed edits.' : 'Preview only. Applying changes requires a second confirmation.',
            'CodePursuit will close the idle owner and reconnect after the operation. Configured services may restart.',
          ].join('\n') }, button,
        );
        if (approved !== button) return;
        await this.recoveryBinding(owner);
        await owner.releaseInput();
        await this.recoveryBinding(owner);
        let sessionId = owner.sessionId;
        try {
          const result = await runRecovery(owner, { action, checkpointId }, this.spawnImpl);
          if (saving) {
            this.channel.appendLine(`[checkpoint] Saved ${result.checkpoint_id} at revision ${result.revision}.`);
            void this.vscode.window.showInformationMessage(`Checkpoint saved: ${result.checkpoint_id}`);
          } else {
            sessionId = await this.reviewRewind(owner, result);
          }
        } catch (error) {
          if (error.result) this.describeRewind(error.result);
          if (error.name === 'OutcomeUnknown' || error.result?.outcome) throw error;
          this.reportError(error);
        }
        const binding = await this.recoveryBinding(owner);
        await this.connectOwner({ ...binding, sessionId, remembered: this.lastObservation });
        this.channel.appendLine(`[reconnected] Session ${sessionId}. No prompt was sent.`);
      } catch (error) { this.reportError(error); }
    });
  }

  describeRewind(plan) {
    const lines = [
      `Checkpoint ${plan.checkpoint_id} · revision ${plan.checkpoint_revision} · ${plan.managed_coverage}`,
      `The parent keeps its history. The child omits ${plan.discarded_ledger_entries} later ledger entries.`,
      'Check commands and external effects separately. Only the listed managed changes are covered.',
    ];
    if (plan.existing_child_session_id) lines.push(`Existing child: ${plan.existing_child_session_id}`);
    for (const change of plan.changes) {
      const destination = change.destination ? ` → ${JSON.stringify(change.destination)}` : '';
      lines.push(`${change.workspace_id} · ${change.operation} ${JSON.stringify(change.path)}${destination}${change.requires_reconciliation ? ' (requires reconciliation)' : ''}`);
    }
    for (const blocker of plan.blockers) lines.push(`Blocked: ${blocker.kind} · ${blocker.workspace_id} · ${JSON.stringify(blocker.path)}`);
    for (const item of plan.limitations) lines.push(`Limitation: ${item.kind} · ${item.operation}`);
    if (plan.outcome) {
      lines.push(`Child Session ${plan.outcome.child_session_id} · ${plan.outcome.state}`);
      for (const item of plan.outcome.unresolved_paths) lines.push(`Unresolved: ${item.workspace_id} · ${JSON.stringify(item.path)}`);
    }
    const detail = lines.join('\n');
    this.channel.appendLine(`[rewind] ${detail}`);
    this.channel.show(true);
    return detail;
  }

  async reviewRewind(owner, plan) {
    const detail = this.describeRewind(plan);
    if (plan.managed_coverage === 'blocked' || plan.blockers.length) {
      void this.vscode.window.showWarningMessage('Rewind is blocked. Check Output → CodePursuit for the affected paths.');
      return owner.sessionId;
    }
    const roots = new Map();
    for (const change of plan.changes) {
      if (!roots.has(change.workspace_id)) roots.set(change.workspace_id, await approvalWorkspaceRoot(owner, change.workspace_id));
    }
    const targets = plan.changes.flatMap(change => managedTargets(roots.get(change.workspace_id), change));
    const checkTargets = async () => {
      await this.recoveryBinding(owner);
      for (const [id, root] of roots) {
        if (root !== await approvalWorkspaceRoot(owner, id)) throw new Error('A linked workspace changed. Preview the rewind again.');
      }
      if (await dirtyTarget(this.vscode, targets)) throw new Error('A rewind target has unsaved edits. Resolve them and preview again.');
      if (!this.vscode.workspace.isTrusted || this.workspaceChanged()) throw new Error('Workspace changed. Preview the rewind again.');
    };
    await checkTargets();
    const scope = [...roots].map(([id, root]) => `${id} · ${root}`).join('\n');
    const choice = await this.vscode.window.showWarningMessage(`Rewind ${owner.sessionId} and open the recovered Session?`,
      { modal: true, detail: [scope, detail].filter(Boolean).join('\n') }, 'Apply rewind');
    if (choice !== 'Apply rewind') return owner.sessionId;
    await checkTargets();
    const result = await runRecovery(owner, {
      action: 'apply', checkpointId: plan.checkpoint_id, previewId: plan.preview_id,
    }, this.spawnImpl);
    const child = result.outcome.child_session_id;
    this.channel.appendLine(`[rewind] Completed · Child Session ${child} · ${result.outcome.managed_paths} managed paths.`);
    return child;
  }

  async deactivate() {
    const owner = this.owner;
    if (!owner || owner.state !== 'running' || this.action || this.readingTurn) return;
    // EOF is a release request, never a task cancellation. Do not kill or replay the child.
    try { await owner.releaseInput(); }
    catch { /* A window close cannot turn an unknown outcome into a success claim. */ }
  }

  async runControllerAction(name, action) {
    if (this.action || this.readingTurn) {
      await this.vscode.window.showInformationMessage(
        this.readingTurn
          ? `CodePursuit is reading committed output for ${this.readingTurn}; retry ${name} when it finishes.`
          : `${this.action} is still active; finish or cancel it before starting ${name}.`,
      );
      return;
    }
    this.action = name;
    this.actionFolders = this.folderList();
    // A remove/add cycle may restore the exact paths while a modal is open.
    const changes = this.vscode.workspace?.onDidChangeWorkspaceFolders?.(() => { this.actionFolders = null; });
    try { return await action(); }
    finally {
      changes?.dispose();
      this.actionFolders = undefined;
      this.action = null;
      this.notifyControllerIdle();
    }
  }

  async waitForControllerIdle() {
    if (!this.action && !this.readingTurn) return;
    return new Promise((resolve) => this.idleWaiters.push(resolve));
  }

  notifyControllerIdle() {
    if (this.action || this.readingTurn) return;
    for (const resolve of this.idleWaiters.splice(0)) resolve();
  }

  async ensureOwner() {
    const preflight = await this.preflightWorkspace({ pick: true });
    const original = this.owner;
    if (original?.workspaceRoot && (original.state === 'unknown' || this.reconnectRequiresReview)
        && preflight.workspaceRoot !== original.workspaceRoot) {
      throw new Error(`Open ${original.workspaceRoot} to check ${original.pendingStart?.turnId || 'the original Session'} before switching.`);
    }
    if (this.owner && this.owner.state === 'unknown') {
      if (!this.owner.exitResult) {
        throw new Error('The prior Headless connection has an unknown outcome and its process has not confirmed exit. No replacement owner or command was started.');
      }
      // This path runs only after the user explicitly invokes Ask / Continue. The new owner will observe first.
      this.owner = null;
      this.reconnectRequiresReview = true;
    }
    if (this.owner && this.owner.state === 'running') {
      if (!this.workspaceStillMatches(this.owner, preflight)) throw new Error('The workspace changed. Use Switch Workspace to choose the project again.');
      return this.owner;
    }
    this.owner = null;
    await this.persistChain;
    const remembered = this.lastObservation || this.context.workspaceState.get(STATE_LAST_OBSERVATION);
    const pending = remembered?.pendingStart;
    if (pending && pending.workspaceRoot !== preflight.workspaceRoot) {
      throw new Error(`Open ${pending.workspaceRoot} to check Turn ${pending.turnId} before sending another prompt.`);
    }
    const savedPath = this.context.workspaceState.get(preflight.configKey);
    let configPath = pending ? remembered.configPath : await this.chooseConfig(savedPath);
    if (!configPath) throw new Error('Configuration selection was cancelled.');
    // A missing database on reconnect needs recovery, never a replacement history.
    const allowNew = !pending && remembered?.configPath !== configPath
      && savedPath !== configPath && this.context.workspaceState.get(STATE_CONFIG) !== configPath
      && this.context.workspaceState.get(`${STATE_CONFIG}:${preflight.workspaceRoot}`) !== configPath;
    let config;
    try {
      config = await readSelectedConfig(configPath, preflight.workspaceRoot, allowNew);
      if (pending && !sameDatabase(pending, config)) throw new Error('The configured database changed.');
    } catch (error) {
      if (!pending) throw error;
      const choice = await this.vscode.window.showWarningMessage(
        `${error.message} To check Turn ${pending.turnId}, locate a configuration for the original database.`,
        { modal: true }, 'Locate configuration…',
      );
      if (!choice) throw error;
      configPath = await this.pickConfigFile();
      if (!configPath) throw new Error('Configuration selection was cancelled.');
      config = await readSelectedConfig(configPath, preflight.workspaceRoot);
      if (!pending.database || !sameDatabase(pending, config)) {
        throw new Error('Select a configuration that opens the original database before continuing.');
      }
    }
    if (preflight.multiple && !config.database) {
      throw new Error('Select a configuration with a database and Workspace root for this project.');
    }
    if (config.approvalPolicy === 'external') {
      throw new Error('This configuration uses external approvals. Open the Session with the external Headless controller to review pending requests.');
    }
    const sessionId = pending ? remembered.sessionId : await this.chooseSession(config, configPath);
    if (!sessionId) throw new Error('Session selection was cancelled.');
    const executable = await resolveExecutable(this.vscode, this.spawnImpl);
    return this.connectOwner({ preflight, config, configPath, sessionId, executable, remembered, pending });
  }

  async connectOwner({ preflight, config, configPath, sessionId, executable, executableId, remembered, pending }) {
    const selected = await readSelectedConfig(configPath, preflight.workspaceRoot, config.createFirst);
    if (!config.bytes.equals(selected.bytes) || !sameDatabase(selected, config)) {
      throw new Error('The selected configuration or database changed. Choose the configuration again.');
    }
    const currentId = await executableIdentity(executable);
    if (executableId && currentId !== executableId) throw new Error('The executable changed before reconnecting.');
    if (!this.workspaceStillMatches(preflight, await this.preflightWorkspace())) {
      throw new Error('The trusted workspace changed. Open the original folder and try again.');
    }
    const owner = OwnerClient.launch({
      spawnImpl: this.spawnImpl,
      executable,
      configPath,
      sessionId,
      createFirst: config.createFirst,
      workspaceRoot: preflight.workspaceRoot,
    });
    owner.database = config.database;
    owner.databaseId = config.databaseId;
    owner.folderPath = preflight.folderPath;
    owner.executableId = currentId;
    owner.configDigest = createHash('sha256').update(config.bytes).digest('hex');
    this.owner = owner;
    const bindObservation = this.observeClient(owner, { opening: true });
    if (pending) {
      owner.pendingStart = { ...pending };
      this.reconnectRequiresReview = true;
    }
    if (!config.createFirst && remembered?.sessionId === sessionId && sameDatabase(pending || remembered, config)
        && (config.database || remembered.configPath === configPath)
        && Number.isSafeInteger(remembered.consumedCursor) && remembered.consumedCursor >= 0
        && Array.isArray(remembered.items)) {
      owner.consumedCursor = remembered.consumedCursor;
      owner.hasEventSequence = remembered.hasEventSequence === true;
      owner.items = remembered.items.filter((entry) => entry && entry.turnId && entry.item);
    }
    try {
      const disclosure = await owner.waitForDisclosure();
      await this.verifyDisclosure(owner, disclosure, preflight.workspaceRoot);
      const credentialIssue = disclosedCredentialIssue(disclosure);
      if (credentialIssue) throw new Error(credentialIssue);
      const snapshot = await owner.observe();
      // Disclosure precedes database creation. Bind only after Headless has opened the Session.
      const opened = await readSelectedConfig(configPath, preflight.workspaceRoot);
      if (!config.bytes.equals(opened.bytes) || opened.database !== config.database
          || (!config.createFirst && opened.databaseId !== config.databaseId)) {
        throw new Error('The configuration or database changed during startup. Check the original Session before reconnecting.');
      }
      owner.databaseId = opened.databaseId;
      if (config.createFirst) this.shortPromptDrafts.delete(shortPromptKey(owner));
      bindObservation();
      const currentTurn = snapshot.turn && snapshot.turn.turn_id;
      owner.items = owner.items.filter((entry) => entry.turnId === currentTurn || entry.item.kind === 'event'
        || (entry.turnId === pending?.turnId && (entry.item.kind === 'assistant' || entry.outcomeSequence)));
      if (!this.workspaceStillMatches(owner, preflight)) throw new Error('The workspace changed while the Session opened.');
      await this.saveWorkspaceState(preflight.configKey, configPath);
      await this.persistObservation(owner);
      this.renderSnapshot(snapshot, owner.snapshotCursor);
      this.channel.show(true);
      return owner;
    } catch (error) {
      if (owner.state === 'running') {
        try { await owner.releaseInput(); } catch { /* Preserve the original startup failure. */ }
      }
      throw error;
    }
  }

  folderList() {
    return JSON.stringify(this.vscode.workspace?.workspaceFolders?.map(({ uri }) => [uri.scheme, uri.fsPath]) || []);
  }

  workspaceChanged() {
    return this.actionFolders !== undefined && this.actionFolders !== this.folderList();
  }

  async switchWorkspace() {
    return this.runControllerAction('Switch Workspace', async () => {
      try {
        const chosen = await this.preflightWorkspace({ switching: true });
        if (!chosen) return;
        const owner = this.owner;
        const pending = (this.lastObservation || this.context.workspaceState.get(STATE_LAST_OBSERVATION))?.pendingStart;
        const returning = owner?.state === 'unknown' || this.reconnectRequiresReview || (!owner && pending);
        if (returning && (owner?.workspaceRoot || pending?.workspaceRoot) !== chosen.workspaceRoot) {
          throw new Error('Use Ask / Continue to check the original Session before switching.');
        }
        if (owner?.state === 'running' && (owner.workspaceRoot !== chosen.workspaceRoot
            || (owner.folderPath && owner.folderPath !== chosen.folderPath))) {
          if (!await this._release()) return;
        }
        if (this.workspaceChanged() || !this.vscode.workspace.isTrusted) {
          throw new Error('Workspace changed. Choose the project again.');
        }
        if (owner?.state === 'released') this.owner = null;
        this.selectedFolder = chosen.folderPath;
        this.channel.appendLine(`[workspace] Selected ${chosen.workspaceRoot}`);
        void this.vscode.window.showInformationMessage(`Selected ${chosen.workspaceRoot}. Use Ask / Continue to work here.`);
      } catch (error) { this.reportError(error); }
    });
  }

  async preflightWorkspace({ pick = false, switching = false } = {}) {
    const folders = this.vscode.workspace.workspaceFolders || [];
    if (!this.vscode.workspace.isTrusted) throw new Error('CodePursuit requires a trusted VS Code workspace. Trust the workspace explicitly, then retry.');
    if (!folders.length) throw new Error('Open a Linux workspace folder first.');
    if (process.platform !== 'linux') throw new Error('CodePursuit must run in the Linux workspace extension host. Open this folder through Remote WSL or another Linux workspace host.');
    const multiple = folders.length > 1;
    let folder = multiple ? folders.find(f => f.uri.fsPath === this.selectedFolder) : folders[0];
    if (switching || (!folder && pick && !this.owner?.pendingStart)) {
      const choice = await this.vscode.window.showQuickPick(folders.map(folder => ({
        label: folder.name || path.basename(folder.uri.fsPath), description: folder.uri.fsPath, folder,
      })), { placeHolder: 'Choose the project for CodePursuit' });
      if (!choice && switching) return;
      if (!choice) throw new Error('Workspace selection was cancelled.');
      folder = choice.folder;
    }
    if (!folder) throw new Error('Select exactly one workspace folder using CodePursuit: Switch Workspace.');
    if (folder.uri.scheme !== 'file') throw new Error('CodePursuit requires a local Linux file workspace in the workspace extension host.');
    const folderPath = folder.uri.fsPath;
    const workspaceRoot = await fs.promises.realpath(folderPath);
    if (pick && !this.workspaceChanged() && (!this.owner || this.owner.state === 'released'
        || (this.owner.workspaceRoot === workspaceRoot && (!this.owner.folderPath || this.owner.folderPath === folderPath)))) {
      this.selectedFolder = folderPath;
    }
    const configKey = multiple ? `${STATE_CONFIG}:${workspaceRoot}` : STATE_CONFIG;
    return { workspaceRoot, folderPath, configKey, multiple };
  }

  workspaceStillMatches(owner, { workspaceRoot, folderPath }) {
    // The workspace can change while preflight resolves the folder's real path.
    const { isTrusted, workspaceFolders } = this.vscode.workspace;
    return isTrusted && !this.workspaceChanged() && workspaceRoot === owner.workspaceRoot
      && (!owner.folderPath || owner.folderPath === folderPath)
      && workspaceFolders?.some(({ uri }) => uri.scheme === 'file' && uri.fsPath === folderPath)
      && (workspaceFolders.length === 1 || folderPath === this.selectedFolder);
  }

  async chooseConfig(saved) {
    if (typeof saved === 'string' && saved.length > 0) {
      const choice = await this.vscode.window.showQuickPick([
        { label: `Use saved configuration`, description: saved, value: 'saved' },
        { label: 'Choose another existing configuration…', value: 'choose' },
      ], { placeHolder: 'Choose the CodePursuit configuration for this Session' });
      if (!choice) return undefined;
      if (choice.value === 'saved') {
        try {
          await fs.promises.access(saved, fs.constants.R_OK);
          return saved;
        } catch {
          await this.vscode.window.showWarningMessage('The saved CodePursuit configuration no longer exists. Choose an existing configuration again.');
        }
      }
    }
    return this.pickConfigFile();
  }

  async pickConfigFile() {
    const selected = await this.vscode.window.showOpenDialog({
      canSelectFiles: true,
      canSelectFolders: false,
      canSelectMany: false,
      filters: { 'CodePursuit configuration': ['json'] },
      openLabel: 'Use configuration',
    });
    if (!selected || selected.length !== 1 || selected[0].scheme !== 'file') return undefined;
    return selected[0].fsPath;
  }

  async chooseSession(config, configPath) {
    const { sessionId: configuredSession, database, approvalPolicy } = config;
    if (config.createFirst) {
      if (!configuredSession?.trim() || !['interactive', 'ask', 'auto'].includes(approvalPolicy)) {
        throw new Error('A first Session needs a configured Session ID and Interactive, Ask or Auto approval policy.');
      }
      const answer = await this.vscode.window.showWarningMessage(
        `Create the first Session ${safeLabel(configuredSession)}?`, {
          modal: true,
          detail: [
            `Configuration: ${configPath}`, `Workspace: ${config.workspaceRoot}`, `Database: ${database}`,
            `Local approvals: ${approvalPolicy}. ${approvalPolicy === 'interactive'
              ? 'Review each managed edit.' : 'Managed edits may run automatically.'}`,
            'Create only for a new configuration. If you expected history, cancel and locate the original database.',
            'Opening may contact configured MCP servers. No prompt will be sent.',
          ].join('\n'),
        }, 'Create Session',
      );
      return answer === 'Create Session' ? configuredSession : undefined;
    }
    const remembered = this.context.workspaceState.get(STATE_LAST_OBSERVATION);
    const choices = [];
    if (typeof configuredSession === 'string' && configuredSession.trim()) {
      choices.push({ label: `Configured Session: ${configuredSession}`, detail: configPath, value: configuredSession });
    }
    if (remembered && remembered.configPath === configPath && sameDatabase(remembered, config)
        && remembered.sessionId && remembered.sessionId !== configuredSession) {
      choices.push({ label: `Previously selected Session: ${remembered.sessionId}`, value: remembered.sessionId });
    }
    choices.push({ label: 'Enter an existing Session ID…', value: 'manual' });
    const choice = await this.vscode.window.showQuickPick(choices, {
      placeHolder: 'Explicitly select an existing Session; CodePursuit will reject an unknown ID',
    });
    if (!choice) return undefined;
    if (choice.value !== 'manual') return choice.value;
    return this.vscode.window.showInputBox({
      prompt: 'Existing CodePursuit Session ID',
      placeHolder: 'Session ID',
      ignoreFocusOut: true,
      validateInput(value) { return value.trim() ? undefined : 'Enter an existing Session ID.'; },
    });
  }

  observeClient(owner, { opening = false } = {}) {
    this.lastRenderedState = null;
    // A failed initial observe must leave the previous owner's recovery record and draft intact.
    const save = () => { if (!opening) this.persistObservation(owner); };
    let acceptedDraft;
    const clearAcceptedDraft = (turnId) => {
      const key = shortPromptKey(owner);
      if (turnId && this.shortPromptDrafts.get(key)?.turnId === turnId) {
        if (opening) acceptedDraft = turnId;
        else this.shortPromptDrafts.delete(key);
      }
    };
    owner.on('startPending', save);
    owner.on('startDelivered', (turnId) => {
      this.channel.appendLine(`[delivered] Headless received Turn ${turnId}. Waiting for admission.`);
      save();
    });
    const recordEvent = (turnId, kind) => {
      if (kind === 'TurnStarted') clearAcceptedDraft(turnId);
      if (owner.pendingStart?.turnId !== turnId) return;
      const state = {
        TurnStarted: 'accepted', ModelAttemptStarted: 'running', TurnCommitted: 'committed',
        TurnFailed: 'failed', TurnInterrupted: 'interrupted', RecoveryRequired: 'recovery_required',
      }[kind];
      if (state) owner.pendingStart.state = state;
    };
    owner.on('disclosure', (disclosure) => this.renderDisclosure(disclosure));
    owner.on('snapshot', (snapshot) => {
      clearAcceptedDraft(snapshot.turn?.turn_id);
      if (snapshot.turn && owner.pendingStart?.turnId === snapshot.turn.turn_id) {
        owner.pendingStart.state = snapshot.turn.state;
      }
      if (!opening) this.renderSnapshot(snapshot, owner.snapshotCursor);
      save();
    });
    owner.on('durable', (event) => {
      const name = event.event && event.event.kind ? event.event.kind : 'unknown';
      recordEvent(event.turn_id, name);
      const sequence = event.sequence;
      const eventId = typeof event.event_id === 'string' ? event.event_id : 'unknown';
      this.channel.appendLine(`[event ${sequence}] ${eventId} ${name}`);
      save();
    });
    owner.on('durableReference', (frame) => {
      recordEvent(frame.turn_id, frame.payload.event_kind);
      this.channel.appendLine(`[event ${frame.sequence}] reference ${safeLabel(frame.payload.event_kind)}`);
      save();
    });
    owner.on('problem', (problem, itemKind) => {
      // Report a missing ToolView only if the outcome event cannot explain it.
      if (itemKind === 'tool' && problem.code === 'interface.item_not_found') return;
      this.channel.appendLine(`[problem] ${safeProblemMessage(problem)}`);
    });
    owner.on('unknown', (message) => {
      const pending = owner.pendingStart;
      if (pending) {
        const status = pending.state === 'sending' ? 'delivery unconfirmed'
          : pending.state === 'delivered' ? 'delivery confirmed, admission unknown' : pending.state;
        message += ` Turn ${pending.turnId} · ${status}. Use Ask / Continue to check the original Session.`;
      }
      this.channel.appendLine(`[unknown] ${message}`);
      void this.vscode.window.showErrorMessage(message);
    });
    return () => {
      opening = false;
      if (acceptedDraft) clearAcceptedDraft(acceptedDraft);
    };
  }

  async verifyDisclosure(owner, disclosure, expectedRoot) {
    const disclosedRoot = disclosure && disclosure.workspace && disclosure.workspace.root;
    if (typeof disclosedRoot !== 'string' || !disclosedRoot) throw new Error('CodePursuit did not disclose its Workspace root. The owner was closed before any command was sent.');
    let actualRoot;
    try { actualRoot = await fs.promises.realpath(headlessPath(expectedRoot, disclosedRoot)); }
    catch { throw new Error('The disclosed CodePursuit Workspace is unavailable. The owner was closed before any command was sent.'); }
    if (actualRoot !== expectedRoot) {
      throw new Error(`The selected CodePursuit configuration is bound to ${disclosedRoot}, not the open folder ${expectedRoot}. Choose the matching configuration.`);
    }
    if (disclosure.approval_authority !== 'local') {
      throw new Error('CodePursuit did not disclose the requested local interactive approval authority. The owner was closed before any command was sent.');
    }
    if (disclosure.approval_policy === 'external' || disclosure.approval_policy === 'full') {
      throw new Error('External and full approval policies cannot be used with local editor approvals. Choose Interactive, Ask, or Auto.');
    }
    if (!['interactive', 'ask', 'auto'].includes(disclosure.approval_policy)) {
      throw new Error('CodePursuit disclosed an unsupported approval policy for local editor control. Choose Interactive, Ask, or Auto.');
    }
    owner.workspaceRoot = expectedRoot;
  }

  renderDisclosure(disclosure) {
    const provider = disclosure.provider || {};
    const workspace = disclosure.workspace || {};
    const credential = disclosure.credential || {};
    let credentialLabel = 'unknown';
    switch (credential.presence) {
      case 'not_required': credentialLabel = 'not required'; break;
      case 'invalid': credentialLabel = 'invalid format'; break;
      case 'present':
      case 'missing': credentialLabel = credential.presence; break;
    }
    this.channel.appendLine(`[disclosure] provider=${safeLabel(provider.kind)} model=${safeLabel(provider.model)} approval=${safeLabel(disclosure.approval_policy)} authority=${safeLabel(disclosure.approval_authority)} credential=${credentialLabel} workspace=${safeLabel(workspace.root)}`);
    if (provider.service_tier) this.channel.appendLine(`[provider] requested service tier=${safeLabel(provider.service_tier)}`);
    if (provider.api_surface) {
      const transport = provider.transport === 'loopback_http'
        ? 'loopback HTTP (no TLS, no authentication)'
        : safeLabel(provider.transport || 'unknown');
      // Older binaries can send a configured URL in destination_fingerprint.
      const endpoint = provider.base_path === '<redacted>' && /^endpoint-[0-9a-f]{16}$/.test(provider.destination_fingerprint)
        ? `${safeLabel(provider.origin)} (${provider.destination_fingerprint})`
        : safeLabel(provider.origin);
      this.channel.appendLine(`[provider] endpoint=${endpoint} surface=${safeLabel(provider.api_surface)} transport=${transport} egress=${safeLabel(disclosure.provider_egress && disclosure.provider_egress.status)}`);
    }
    if (disclosure.approval_policy === 'interactive') {
      this.channel.appendLine('[approval] Interactive pauses for each managed edit so you can review a native preview and Allow once or Deny.');
    } else if (disclosure.approval_policy === 'ask' || disclosure.approval_policy === 'auto') {
      this.channel.appendLine('[approval] The configured policy is preserved; workspace managed edits may run automatically without an editor Allow/Deny prompt. Choose Interactive for per-edit native review.');
    }
  }

  renderSnapshot(snapshot, cursor) {
    const turn = snapshot.turn;
    const observation = snapshot.current_attempt_observation;
    const providerObservation = snapshot.current_provider_observation;
    const providerObservationOmitted = snapshot.current_provider_observation_omitted === true;
    const retry = snapshot.current_provider_retry;
    const history = snapshot.background_task_history;
    const tasks = history?.active ?? snapshot.background_tasks ?? [];
    const renderedState = JSON.stringify([
      snapshot.revision,
      cursor,
      turn ? [turn.turn_id, turn.state, (turn.pending_approvals || []).length, turn.pending_interaction ? turn.pending_interaction.question : null] : null,
      observation || null,
      providerObservation || null,
      providerObservationOmitted,
      retry || null,
      history?.total,
      tasks.map((task) => [task.task_id, task.kind, task.state, task.objective ? safeLabel(task.objective) : null]),
    ]);
    if (renderedState === this.lastRenderedState) return;
    this.lastRenderedState = renderedState;
    this.channel.appendLine(`[state] revision=${snapshot.revision} cursor=${cursor} turn=${turn ? `${turn.turn_id} ${turn.state}` : 'idle'}`);
    if (observation) {
      if (observation.dispatch_not_started) {
        const fact = observation.dispatch_not_started;
        const reason = fact.reason ? `: ${redactSensitiveText(fact.reason).replace(/[\r\n\u0000-\u001f]/g, ' ')}` : '';
        const truncation = fact.truncated ? ' (reason truncated)' : '';
        this.channel.appendLine(`[request] ${safeLabel(observation.attempt_id)} Not sent${reason}${truncation}. Correct the cause, then send a new message.`);
      } else {
        const rejection = observation.response_rejection;
        const state = observation.outcome || (turn && ['active', 'interrupting', 'committing'].includes(turn.state) ? 'active' : 'unavailable');
        this.channel.appendLine(`[request] ${safeLabel(observation.attempt_id)} outcome=${state}`);
        if (rejection.kind === 'tool_arguments_capacity_exceeded') {
          this.channel.appendLine(`[local rejection] The arguments for one tool call used ${rejection.actual_bytes} bytes of UTF-8 JSON, exceeding the local limit of ${rejection.limit_bytes} bytes. Tool calls from this response were not executed. Ask for smaller arguments or separate tool calls.`);
        } else {
          const assistantText = rejection.kind === 'assistant_text_capacity_exceeded';
          const capacity = assistantText ? 'Assistant text capacity exceeded' : 'Response replay capacity exceeded';
          const measurement = assistantText
            ? 'one assistant text item, counted as UTF-8'
            : 'public response text plus native carrier, counted as UTF-8';
          this.channel.appendLine(`[local rejection] ${capacity}: ${rejection.actual_bytes} bytes (limit ${rejection.limit_bytes} bytes; ${measurement}). Ask for a shorter response or split the task, then send a new message.`);
        }
      }
    }
    if (providerObservation) {
      for (const item of providerObservation.items) {
        const truncation = item.truncated ? ' (truncated)' : '';
        this.channel.appendLine(`[unfinished source] turn=${safeLabel(providerObservation.turn_id)} attempt=${safeLabel(providerObservation.attempt_id)} item=${safeLabel(item.assistant_item_id)} · retained ${item.retained_bytes}/${item.observed_bytes} bytes${truncation}`);
      }
      if (providerObservation.omitted_items) {
        this.channel.appendLine(`[unfinished source] ${providerObservation.omitted_items} item(s), ${providerObservation.omitted_bytes} bytes omitted.`);
      }
    }
    if (providerObservationOmitted) {
      this.channel.appendLine('[unfinished source] Provider source metadata was omitted from this snapshot because the snapshot exceeded the size limit. Inspect the Session for source IDs.');
    }
    if (retry) {
      const cause = retry.terminal_cause;
      const remainingSeconds = Math.ceil(Math.max(0, retry.retry_at_unix_ms - Date.now()) / 100) / 10;
      this.channel.appendLine(`[request] ${safeLabel(retry.attempt_id)} failed: ${safeLabel(cause.class)} ${safeLabel(cause.code)}: ${redactSensitiveText(cause.message).replace(/[\r\n\u0000-\u001f]/g, ' ')}`);
      this.channel.appendLine(`[retry] 1/1 no earlier than ${remainingSeconds.toFixed(1)}s from now (Unix ${retry.retry_at_unix_ms} ms); use CodePursuit: Interrupt to stop waiting.`);
    }
    if (turn && turn.pending_approvals && turn.pending_approvals.length) {
      this.channel.appendLine(`[approval] ${turn.pending_approvals.length} approval decision(s) pending`);
    }
    if (turn && turn.pending_interaction) this.channel.appendLine(`[question] ${turn.pending_interaction.question}`);
    if (history) {
      this.channel.appendLine(`[background] ${history.total} task${history.total === 1 ? '' : 's'} in history, ${tasks.length} active.`);
    }
    for (const task of tasks) {
      this.channel.appendLine(`[background] ${safeLabel(task.kind)} ${safeLabel(task.state)}${task.objective ? ` — ${safeLabel(task.objective)}` : ''}`);
    }
    if (turn && turn.state === 'recovery_required') this.channel.appendLine('[recovery] This Turn requires explicit recovery; no new request will be sent.');
  }

  async startTurn(owner, snapshot) {
    const draftKey = shortPromptKey(owner);
    const draft = this.shortPromptDrafts.get(draftKey)?.text;
    const promptChoice = await this.vscode.window.showQuickPick([
      { label: draft ? 'Edit your short prompt draft…' : 'Enter a short prompt…', value: 'short' },
      { label: 'Use the selected editor text as a multiline prompt', value: 'selection' },
    ], { placeHolder: 'Choose the prompt source' });
    if (!promptChoice) return;
    const prompt = await this.capturePrompt(promptChoice.value, draft);
    if (!prompt) return;
    const turnId = `vscode-turn-${randomUUID()}`;
    if (promptChoice.value === 'short') this.shortPromptDrafts.set(draftKey, { text: prompt.text, turnId });
    const selectionVersion = prompt.version;
    const contextResult = await this.collectContext(owner.workspaceRoot);
    if (!contextResult) return;
    const versions = [...contextResult.documents.map((entry) => entry.versionCapture), ...(prompt.document ? [{ document: prompt.document, version: selectionVersion, label: 'prompt selection' }] : [])];
    if (versions.some(({ document }) => document.uri.scheme === PREVIEW_SCHEME)) {
      throw new Error('CodePursuit previews are for review only. Select text in the project editor instead.');
    }
    if (this.vscode.workspace?.workspaceFolders?.length > 1
        && versions.some(({ document }) => document.uri.scheme !== 'file' && !document.isUntitled)) {
      throw new Error('Cannot identify the project of a virtual editor. Select a local file or use CodePursuit: Switch Workspace.');
    }
    const attachmentIds = new Set();
    const attachments = contextResult.attachments.filter((attachment) => {
      const key = JSON.stringify(attachment.wire);
      if (attachmentIds.has(key)) return false;
      attachmentIds.add(key);
      return true;
    });
    const input = appendInlineSnapshots(prompt.text, contextResult.inline);
    const sources = new Set([
      ...versions.filter(({ document }) => hasFilePath(document)).map(({ document }) => document.uri.fsPath),
      ...attachments.map(({ wire }) => wire.path),
    ]);
    await this.checkProjectFiles(owner, sources);
    const confirmation = `Project: ${owner.workspaceRoot}\n${this.contextSummary(prompt, contextResult, attachments)}`;
    const diagnostics = contextResult.documents.map((entry) => entry.diagnostic).filter(Boolean);
    const confirmed = await this.vscode.window.showInformationMessage(confirmation, { modal: true },
      'Send to CodePursuit', ...(diagnostics.length ? ['Open diagnostic…'] : []));
    if (confirmed === 'Open diagnostic…') {
      const item = diagnostics.length === 1 ? diagnostics[0] : await this.vscode.window.showQuickPick(diagnostics, {
        placeHolder: 'Choose a diagnostic to open without sending',
      });
      if (item) await this.openDiagnostic(owner, item);
      return;
    }
    if (confirmed !== 'Send to CodePursuit') return;
    await this.checkProjectFiles(owner, sources);
    const savedVersions = [...attachments, ...contextResult.inline].map((entry) => entry.savedVersion).filter(Boolean);
    for (const savedVersion of savedVersions) {
      try {
        if (await sameSavedSource(savedVersion)) continue;
      } catch (error) {
        await this.vscode.window.showWarningMessage(`Could not recheck ${savedVersion.filePath}. ${error.message} Run Ask / Continue again to review it.`);
        return;
      }
      await this.vscode.window.showWarningMessage(`${savedVersion.filePath} changed during review. Run Ask / Continue again to review the current file.`);
      return;
    }
    const workspace = await this.preflightWorkspace();
    if (savedVersions.length) {
      const dirtyFiles = () => this.vscode.workspace.textDocuments.filter((doc) => doc.isDirty && hasFilePath(doc));
      const checked = new Set(dirtyFiles());
      const dirty = await dirtySavedSource(checked, savedVersions);
      if (dirty) {
        await this.vscode.window.showWarningMessage(`${documentLabel(dirty)} has unsaved changes. Run Ask / Continue again and choose its editor text, or resolve the changes before attaching the saved file.`);
        return;
      }
      // An editor can become dirty while we resolve another file's identity.
      if (dirtyFiles().some((doc) => !checked.has(doc))) {
        await this.vscode.window.showWarningMessage('A buffer became dirty during the file check. Run Ask / Continue again to review the saved files.');
        return;
      }
    }
    if (!this.workspaceStillMatches(owner, workspace)) {
      await this.vscode.window.showWarningMessage('The workspace changed during review. No prompt was sent. Reopen the original folder to continue.');
      return;
    }
    // File reads yield to editor events. Check the selected buffers last, just before encoding.
    for (const capture of versions) {
      if (capture.document.isClosed || capture.document.version !== capture.version) {
        await this.vscode.window.showWarningMessage(`The ${capture.label} changed while you were reviewing it. Run Ask / Continue again to select the current text.`);
        return;
      }
    }
    if (diagnostics.some((item) => !this.isCurrentDiagnostic(item))) {
      await this.vscode.window.showWarningMessage('A selected diagnostic changed. Run Ask / Continue again to review the current diagnostics.');
      return;
    }
    // Validate the exact encoded request size before sending; never truncate prompt/context.
    encodeEnvelope({
      kind: 'command.start_turn',
      sessionId: owner.sessionId,
      turnId,
      cursor: owner.consumedCursor,
      payload: {
        command_id: `vscode-${randomUUID()}`,
        expected_revision: snapshot.revision,
        turn_id: turnId,
        input,
        ...(attachments.length ? { attachments: attachments.map((entry) => entry.wire) } : {}),
      },
    });
    try {
      await owner.sendControl('command.start_turn', {
        expected_revision: snapshot.revision,
        turn_id: turnId,
        input,
        ...(attachments.length ? { attachments: attachments.map((entry) => entry.wire) } : {}),
      }, turnId);
    } catch (error) {
      if (error.name === 'HeadlessProblem' && ['sending', 'delivered'].includes(owner.pendingStart?.state)
          && ['session.skill_rejected', 'session.attachment_rejected', 'session.compaction_failed',
            'session.instructions_rejected', 'interface.revision_conflict'].includes(error.code)) {
        owner.pendingStart = null;
        this.channel.appendLine(`[rejected] Turn ${turnId} did not start. Review your prompt and context before sending again.`);
        await this.persistObservation(owner);
      } else if (owner.pendingStart && owner.state === 'running') {
        this.reconnectRequiresReview = true;
      }
      throw error;
    }
    this.channel.appendLine(`[accepted] Turn ${turnId} started.`);
    this.watchTurn(owner, turnId);
  }

  async checkProjectFiles(owner, sources) {
    const folders = this.vscode.workspace?.workspaceFolders || [];
    if (folders.length < 2 || !sources.size || !this.selectedFolder) return;
    const roots = await Promise.all(folders.filter(f => f.uri.scheme === 'file').map(async ({ uri }) => ({
      folder: uri.fsPath, real: await fs.promises.realpath(uri.fsPath),
    })));
    // A nested project owns its files even when its parent is also open.
    const project = (file, key) => roots
      .filter(root => !path.isAbsolute(workspaceRelativePath(file, root[key])))
      .sort((a, b) => b[key].length - a[key].length)[0];
    for (const file of sources) {
      const actual = await realTargetPath(file);
      if (project(file, 'folder')?.folder !== this.selectedFolder
          || project(actual, 'real')?.real !== owner.workspaceRoot) {
        throw new Error(`Choose files in ${owner.workspaceRoot} or use CodePursuit: Switch Workspace before selecting context.`);
      }
    }
  }

  async capturePrompt(source, draft) {
    if (source === 'short') {
      const text = await this.vscode.window.showInputBox({
        prompt: 'Ask CodePursuit a short question or give a short instruction',
        placeHolder: 'Prompt',
        value: draft,
        ignoreFocusOut: true,
        validateInput(value) { return value.trim() ? undefined : 'Enter a prompt.'; },
      });
      return text ? { text, document: null, description: 'short InputBox prompt' } : undefined;
    }
    const editor = this.vscode.window.activeTextEditor;
    if (!editor || editor.selection.isEmpty) {
      await this.vscode.window.showWarningMessage('Select multiline editor text first, then run Ask / Continue again.');
      return undefined;
    }
    const text = editor.document.getText(editor.selection);
    if (Buffer.byteLength(text, 'utf8') > MAX_INLINE_CONTEXT_BYTES) {
      await this.vscode.window.showWarningMessage('The selected multiline prompt exceeds 64 KiB. Narrow the selection or split the prompt.');
      return undefined;
    }
    if (!text.trim()) {
      await this.vscode.window.showWarningMessage('The selected prompt is empty.');
      return undefined;
    }
    const selection = editor.selection;
    const version = editor.document.version;
    const location = editorLocation(editor.document, selection);
    const sourceLabel = editor.document.isUntitled ? 'untitled buffer'
      : editor.document.isDirty ? 'unsaved buffer' : 'saved editor buffer snapshot';
    const sourcePath = documentLabel(editor.document);
    const labeled = formatEditorSnapshot({
      label: 'multiline prompt',
      source: `${sourceLabel} ${sourcePath}`,
      location,
      dirty: editor.document.isDirty || editor.document.isUntitled,
      text,
    });
    const description = `literal text from ${sourceLabel} ${sourcePath}, ${location}`;
    return { text: labeled, document: editor.document, version, description };
  }

  async collectContext(workspaceRoot) {
    const vscode = this.vscode;
    const editor = vscode.window.activeTextEditor;
    const items = [
      { label: 'No editor context', description: 'Send only the prompt', contextKind: 'none' },
      { label: 'Choose file(s)…', description: 'Explicitly attach selected saved files', contextKind: 'files' },
    ];
    if (editor) {
      const doc = editor.document;
      const savedSelection = editor.selection;
      const versionAtMenu = doc.version;
      if (!editor.selection.isEmpty) {
        items.push({
          label: 'Current selection',
          description: `${documentLabel(doc)} · ${editorLocation(doc, savedSelection)} · ${doc.isDirty || doc.isUntitled ? 'unsaved snapshot' : 'editor snapshot'}`,
          detail: `${Buffer.byteLength(doc.getText(editor.selection), 'utf8')} UTF-8 bytes`,
          contextKind: 'selection',
          document: doc,
          selection: savedSelection,
          versionAtMenu,
        });
      }
      if (doc.uri.scheme === 'file' || doc.isUntitled) {
        items.push({
          label: 'Active file',
          description: `${documentLabel(doc)} · ${doc.isDirty || doc.isUntitled ? 'unsaved snapshot' : 'saved file attachment'}`,
          contextKind: 'active-file',
          document: doc,
          versionAtMenu,
          detail: `${Buffer.byteLength(doc.getText(), 'utf8')} UTF-8 bytes`,
        });
      }
      for (const [index, diagnostic] of vscode.languages.getDiagnostics(doc.uri).entries()) {
        items.push(diagnosticPickerItem(doc, diagnostic, index, versionAtMenu, vscode));
      }
    }
    const picked = await vscode.window.showQuickPick(items, {
      canPickMany: true,
      ignoreFocusOut: true,
      placeHolder: 'Select only the files, ranges, or diagnostics to send',
    });
    if (!picked) return undefined;
    const selected = picked.filter((entry) => entry.contextKind !== 'none');
    const selectedDiagnosticKeys = new Set(selected
      .filter((entry) => entry.contextKind === 'diagnostic')
      .map((entry) => diagnosticContextKey(entry.document, entry.diagnostic, entry.diagnosticIndex)));
    const result = { attachments: [], inline: [], documents: [], labels: [] };
    for (const item of selected) {
      if (item.contextKind === 'files') {
        const files = await vscode.window.showOpenDialog({
          canSelectFiles: true,
          canSelectFolders: false,
          canSelectMany: true,
          openLabel: 'Attach selected files',
        });
        if (!files) return undefined;
        const documents = [];
        for (const uri of files) {
          if (uri.scheme !== 'file') throw new Error('Only Linux workspace-host files can be attached.');
          const entry = await this.captureSavedFile(uri, workspaceRoot);
          result.attachments.push(entry.value);
          result.labels.push(entry.summaryLabel);
          if (entry.versionCapture) {
            result.documents.push({ versionCapture: entry.versionCapture });
            documents.push(entry.versionCapture.document);
          }
        }
        const diagnosticItems = this.selectedFileDiagnosticItems(documents, selectedDiagnosticKeys);
        if (diagnosticItems.length > 0) {
          const chosenDiagnostics = await vscode.window.showQuickPick(diagnosticItems, {
            canPickMany: true,
            ignoreFocusOut: true,
            placeHolder: 'Select existing VS Code diagnostics from the files you just chose',
          });
          if (!chosenDiagnostics) return undefined;
          for (const diagnosticItem of chosenDiagnostics) {
            this.addDiagnosticContext(result, diagnosticItem, workspaceRoot);
            selectedDiagnosticKeys.add(diagnosticContextKey(
              diagnosticItem.document,
              diagnosticItem.diagnostic,
              diagnosticItem.diagnosticIndex,
            ));
          }
        }
      } else if (item.contextKind === 'active-file') {
        if (item.document.version !== item.versionAtMenu) throw new Error('The active file changed while the context picker was open. Run Ask / Continue again to capture it.');
        const entry = await this.captureDocumentFile(item.document, workspaceRoot);
        if (!entry) return undefined;
        result[entry.kind === 'attachment' ? 'attachments' : 'inline'].push(entry.value);
        result.labels.push(entry.summaryLabel);
        if (entry.versionCapture) result.documents.push({ versionCapture: entry.versionCapture });
      } else if (item.contextKind === 'selection') {
        if (item.document.version !== item.versionAtMenu) throw new Error('The editor selection changed while the context picker was open. Run Ask / Continue again to capture it.');
        const entry = await this.captureSelection(item.document, item.selection, workspaceRoot);
        if (!entry) return undefined;
        result[entry.kind === 'attachment' ? 'attachments' : 'inline'].push(entry.value);
        result.labels.push(entry.summaryLabel);
        if (entry.versionCapture) result.documents.push({ versionCapture: entry.versionCapture });
      } else if (item.contextKind === 'diagnostic') {
        this.addDiagnosticContext(result, item, workspaceRoot);
      }
    }
    result.inline = result.inline.map((entry) => typeof entry === 'string' ? { promptText: entry } : entry);
    return result;
  }

  selectedFileDiagnosticItems(documents, excludedKeys) {
    const items = [];
    for (const documentValue of documents) {
      const diagnostics = this.vscode.languages.getDiagnostics(documentValue.uri);
      for (const [index, diagnostic] of diagnostics.entries()) {
        const key = diagnosticContextKey(documentValue, diagnostic, index);
        if (!excludedKeys.has(key)) {
          items.push(diagnosticPickerItem(documentValue, diagnostic, index, documentValue.version, this.vscode));
        }
      }
    }
    return items;
  }

  isCurrentDiagnostic({ document, diagnosticIndex, key }) {
    const current = this.vscode.languages.getDiagnostics(document.uri)[diagnosticIndex];
    return current && diagnosticContextKey(document, current, diagnosticIndex) === key;
  }

  async openDiagnostic(owner, item) {
    if (!this.workspaceStillMatches(owner, await this.preflightWorkspace())) {
      await this.vscode.window.showWarningMessage('The workspace changed. Reopen the original folder to review its diagnostics.');
      return;
    }
    const { document, versionAtMenu } = item;
    if (document.isClosed || document.version !== versionAtMenu || !this.isCurrentDiagnostic(item)) {
      await this.vscode.window.showWarningMessage('The diagnostic or its source changed. Run Ask / Continue again to choose the current location.');
      return;
    }
    await this.vscode.window.showTextDocument(document, { selection: item.diagnostic.range, preview: true });
  }

  addDiagnosticContext(result, item, workspaceRoot) {
    const doc = item.document;
    if (doc.version !== item.versionAtMenu) throw new Error('The diagnostic source changed while the context picker was open. Run Ask / Continue again to capture it.');
    const diagnostic = item.diagnostic;
    const line = diagnostic.range.start.line + 1;
    const col = diagnostic.range.start.character + 1;
    const source = diagnostic.source ? `source=${diagnostic.source}` : 'source=unknown';
    const value = diagnosticCode(diagnostic);
    const code = value === undefined ? '' : ` code=${value}`;
    const promptText = `[VS Code diagnostic snapshot: ${documentLabel(doc)}:${line}:${col}; ${source}${code}; ${doc.isDirty || doc.isUntitled ? 'diagnostics may refer to an unsaved buffer' : 'saved buffer'}]\nseverity=${diagnostic.severity}; message=${diagnostic.message}`;
    if (Buffer.byteLength(promptText, 'utf8') > MAX_INLINE_CONTEXT_BYTES) throw new Error('A selected diagnostic context exceeds 64 KiB. Narrow the selection and try again.');
    const versionCapture = { document: doc, version: item.versionAtMenu, label: 'selected diagnostic context' };
    result.inline.push({ promptText, versionCapture });
    result.documents.push({ versionCapture, diagnostic: item });
    result.labels.push(`diagnostic at ${workspaceRelativePath(documentLabel(doc), workspaceRoot)}:${line}:${col}`);
  }

  async captureSavedFile(uri, workspaceRoot, document) {
    document ??= this.vscode.workspace.textDocuments.find((doc) =>
      doc.uri.scheme === 'file' && doc.uri.fsPath === uri.fsPath);
    const editorVersion = document?.version;
    const { source, version } = await readSavedSource(uri.fsPath);
    if (!document && !source.includes(0) && isUtf8(source)) {
      document = await this.vscode.workspace.openTextDocument(uri);
    }
    const label = `saved file ${uri.fsPath} (${source.length} bytes)`;
    if (document && !document.isDirty && !savedTextMatches(source, document.getText())) {
      throw new Error(`The editor text differs from ${label}. Review the saved version, then run Ask / Continue again.`);
    }
    const summaryLabel = `saved file ${savedSourceLabel(version, workspaceRoot)} (${source.length} bytes)`;
    return {
      kind: 'attachment',
      value: {
        wire: { path: uri.fsPath, expected_sha256: version.digest },
        label,
        summaryLabel,
        savedVersion: version,
      },
      summaryLabel,
      versionCapture: document && { document, version: editorVersion ?? document.version, label },
    };
  }

  async captureDocumentFile(document, workspaceRoot) {
    if (document.uri.scheme !== 'file' && !document.isUntitled) throw new Error('Only local Linux files and untitled editor buffers can be attached.');
    const location = `whole file (${document.lineCount} line(s))`;
    if (!document.isDirty && !document.isUntitled) {
      return this.captureSavedFile(document.uri, workspaceRoot, document);
    }
    const text = document.getText();
    const label = `${document.isUntitled ? 'untitled' : 'unsaved'} file ${documentLabel(document)}`;
    const summaryLabel = `${document.isUntitled ? 'untitled' : 'unsaved'} file ${workspaceRelativePath(documentLabel(document), workspaceRoot)}`;
    const promptText = formatEditorSnapshot({ label: 'selected file context', source: label, location, dirty: true, text });
    assertInlineSize(promptText, label);
    const versionCapture = { document, version: document.version, label };
    return {
      kind: 'inline',
      value: { promptText, versionCapture },
      label,
      summaryLabel,
      versionCapture,
    };
  }

  async captureSelection(document, selection, workspaceRoot) {
    const text = document.getText(selection);
    const location = editorLocation(document, selection);
    const versionCapture = { document, version: document.version, label: 'selected text context' };
    let savedVersion;
    const saved = document.uri.scheme === 'file' && !document.isDirty && !document.isUntitled && !selection.isEmpty;
    if (saved && wholeLineRange(selection, document)) {
      const { source, version } = await readSavedSource(document.uri.fsPath);
      savedVersion = version;
      const documentText = document.getText();
      const captured = captureSavedLineAttachment({ source, documentText, selection, document });
      if (captured) {
        const wire = {
          path: document.uri.fsPath,
          line_start: captured.lineStart,
          line_end: captured.lineEnd,
          expected_sha256: captured.expected_sha256,
        };
        const label = `saved lines ${captured.lineStart}-${captured.lineEnd} in ${documentLabel(document)}`;
        const summaryLabel = `saved lines ${captured.lineStart}-${captured.lineEnd} in ${savedSourceLabel(version, workspaceRoot)}`;
        return {
          kind: 'attachment',
          value: { wire, label, summaryLabel, savedVersion },
          label,
          summaryLabel,
          versionCapture,
        };
      }
      if (!savedTextMatches(source, documentText)) {
        throw new Error(`The editor text differs from ${documentLabel(document)}. Review the saved version, then run Ask / Continue again.`);
      }
    }
    const dirty = document.isDirty || document.isUntitled;
    const source = document.isUntitled ? 'untitled buffer'
      : dirty ? 'unsaved buffer'
        : document.uri.scheme === 'file' ? 'saved editor selection not represented as a disk line range'
          : `${document.uri.scheme} editor buffer snapshot`;
    const promptText = formatEditorSnapshot({
      label: 'selected text context',
      source: `${source} ${documentLabel(document)}`,
      location,
      dirty,
      text,
    });
    assertInlineSize(promptText, 'selected text context');
    if (saved && !savedVersion) {
      const { version } = await readSavedSource(document.uri.fsPath, { inline: true, documentText: document.getText() });
      savedVersion = version;
    }
    const fileLabel = savedVersion ? savedSourceLabel(savedVersion, workspaceRoot) : workspaceRelativePath(documentLabel(document), workspaceRoot);
    const summaryLabel = `inline ${source} ${fileLabel} ${location}`;
    return {
      kind: 'inline',
      value: { promptText, versionCapture, savedVersion },
      label: `inline ${source} ${documentLabel(document)} ${location}`,
      summaryLabel,
      versionCapture,
    };
  }

  contextSummary(prompt, context, attachments) {
    const parts = [
      `Prompt: ${prompt.description} (${Buffer.byteLength(prompt.text, 'utf8')} UTF-8 bytes)`,
      ...context.labels.map((label) => `Context: ${label}`),
      ...attachments.map((entry) => `Attachment: ${entry.summaryLabel || entry.label}`),
    ];
    const inlineBytes = context.inline.reduce((sum, entry) => sum + Buffer.byteLength(entry.promptText, 'utf8'), 0);
    if (inlineBytes) parts.push(`Unsaved/editor snapshot text included inline: ${inlineBytes} UTF-8 bytes`);
    parts.push('CodePursuit will send this selected text and the listed file snapshots to the Provider configured for this Session. No editor buffer will be saved.');
    return parts.join('\n');
  }

  async answerQuestion(owner, snapshot) {
    const turn = snapshot.turn;
    const interaction = turn && turn.pending_interaction;
    if (!turn || !interaction) return;
    let answer;
    if (interaction.choices && interaction.choices.length) {
      const choice = await this.vscode.window.showQuickPick(interaction.choices, {
        ignoreFocusOut: true,
        placeHolder: interaction.question,
      });
      if (choice === undefined) return;
      answer = choice;
    } else {
      answer = await this.vscode.window.showInputBox({
        prompt: interaction.question,
        ignoreFocusOut: true,
      });
      if (answer === undefined) return;
    }
    const current = await owner.observe();
    if (!current.turn || current.turn.turn_id !== turn.turn_id
        || !current.turn.pending_interaction
        || current.turn.pending_interaction.tool_call_id !== interaction.tool_call_id
        || current.turn.pending_interaction.intent_digest !== interaction.intent_digest
        || current.revision !== snapshot.revision) {
      await this.vscode.window.showWarningMessage('The pending question changed while its answer was open. No answer was sent; review the current Session state.');
      return;
    }
    if (!this.workspaceStillMatches(owner, await this.preflightWorkspace())) {
      await this.vscode.window.showWarningMessage('The workspace changed. No answer was sent. Reopen the original folder to review the question.');
      return;
    }
    await owner.sendControl('command.user_response', {
      expected_revision: current.revision,
      tool_call_id: interaction.tool_call_id,
      intent_digest: interaction.intent_digest,
      answer,
    }, turn.turn_id);
    this.channel.appendLine(`[answer] Submitted an answer for Turn ${turn.turn_id}.`);
    this.watchTurn(owner, turn.turn_id);
  }

  async reviewApproval(owner, snapshot) {
    const turn = snapshot.turn;
    const pending = turn && turn.pending_approvals || [];
    if (!turn || pending.length === 0) return;
    const selected = pending.length === 1 ? pending[0] : await this.vscode.window.showQuickPick(
      pending.map((approval) => ({
        label: `Approval ${approval.approval_id}`,
        description: `tool ${approval.tool_call_id}`,
        detail: `intent ${approval.intent_digest}`,
        approval,
      })),
      { placeHolder: 'Choose the exact pending approval to review' },
    ).then((item) => item && item.approval);
    if (!selected) return;
    const previewReply = await owner.query('command.preview_approval', {
      expected_revision: snapshot.revision,
      approval_id: selected.approval_id,
      intent_digest: selected.intent_digest,
    }, turn.turn_id);
    const preview = previewReply.payload;
    if (preview.revision !== snapshot.revision || preview.approval_id !== selected.approval_id
        || preview.intent_digest !== selected.intent_digest) {
      await this.vscode.window.showWarningMessage('The approval preview did not match the selected pending intent. No decision was sent.');
      return;
    }
    const tool = preview.tool;
    const managed = preview.managed_preview;
    const managedTool = isManagedTool(tool) || !!managed;
    if (!tool || tool.tool_call_id !== selected.tool_call_id || tool.intent_digest !== selected.intent_digest) {
      await this.vscode.window.showWarningMessage('The ToolView no longer matches this pending approval. No decision was sent.');
      return;
    }
    const completeManagedPreview = validManagedPreview(managed);
    let managedRoot;
    let managedProblem;
    if (managedTool) {
      if (!completeManagedPreview) {
        managedProblem = 'The managed preview is missing or incomplete. A Workspace ID and complete text/move content are required to locate and review the target. Allow is disabled; you may deny or leave the approval pending.';
      } else {
        try { managedRoot = await approvalWorkspaceRoot(owner, managed.workspace_id); }
        catch (error) {
          managedProblem = `Cannot locate this managed approval's Workspace: ${safeLabel(error.message)}. Allow is disabled; you may deny or leave the approval pending.`;
        }
      }
    }
    if (!owner.snapshot || owner.snapshot.revision !== preview.revision) {
      await this.vscode.window.showWarningMessage('The Session changed while the preview was being loaded. No decision was sent; run Ask / Continue to review again.');
      return;
    }
    const summary = safeToolSummary(tool);
    this.renderToolSummary(summary, managed, managedRoot);
    if (managedProblem) {
      this.channel.appendLine(`[preview] ${managedProblem}`);
      await this.vscode.window.showWarningMessage(managedProblem);
    }
    if (completeManagedPreview && managed.status === 'text') await this.openManagedDiff(managed);
    let argumentsReviewable = true;
    if (!managedTool) argumentsReviewable = await this.openToolDetails(tool, summary);
    const targets = managedRoot ? managedTargets(managedRoot, managed) : [];
    let dirty = false;
    let checkFailed = false;
    try { dirty = managedRoot && await dirtyTarget(this.vscode, targets); }
    catch (error) {
      checkFailed = true;
      await this.vscode.window.showWarningMessage(`Cannot check unsaved editors. Allow is disabled. ${error.message}`);
    }
    if (dirty) {
      this.channel.appendLine('[preview] A target path has an unsaved VS Code buffer. Allow is disabled until the buffer is resolved and the approval is re-previewed.');
      await this.vscode.window.showWarningMessage('A managed approval targets a dirty editor buffer. Save or otherwise resolve it yourself, then request a fresh preview.');
    }
    const allowEnabled = managedTool
      ? !!managedRoot && !dirty && !checkFailed
      : argumentsReviewable;
    const options = [];
    if (allowEnabled) options.push({ label: 'Allow once', value: 'allow', detail: summary.processScope });
    options.push({ label: 'Deny', value: 'deny' });
    const choice = await this.vscode.window.showQuickPick(options, {
      placeHolder: approvalQuickPickSummary(summary, managed, managedRoot),
      ignoreFocusOut: true,
    });
    if (!choice) return;
    let rejectionNote;
    if (choice.value === 'deny') {
      rejectionNote = await this.vscode.window.showInputBox({
        prompt: 'Optional denial note. Leave blank for no note; Escape keeps the approval pending.',
        ignoreFocusOut: true,
      });
      if (rejectionNote === undefined) return;
      if (!rejectionNote.trim()) rejectionNote = undefined;
    }
    const current = await owner.observe();
    const currentPending = current.turn && current.turn.pending_approvals
      && current.turn.pending_approvals.find((entry) => entry.approval_id === selected.approval_id);
    if (!current.turn || current.turn.turn_id !== turn.turn_id
        || !currentPending || currentPending.intent_digest !== selected.intent_digest
        || currentPending.tool_call_id !== selected.tool_call_id
        || current.revision !== preview.revision) {
      await this.vscode.window.showWarningMessage('This approval changed while the preview was open. No decision was sent; run Ask / Continue to review the latest intent.');
      return;
    }
    const workspace = await this.preflightWorkspace();
    if (choice.value === 'allow' && !allowEnabled) return;
    if (choice.value === 'allow' && managedTool && (managedRoot !== await approvalWorkspaceRoot(owner, managed.workspace_id)
        || await dirtyTarget(this.vscode, targets) || isDirtyTarget(this.vscode, managedRoot, managed))) {
      await this.vscode.window.showWarningMessage('A managed target became dirty or changed during review. Allow was not sent.');
      return;
    }
    if (!this.workspaceStillMatches(owner, workspace) || (owner.snapshot && owner.snapshot.revision !== current.revision)) {
      await this.vscode.window.showWarningMessage('The workspace changed during approval. No decision was sent. Reopen the original folder to review this request.');
      return;
    }
    await owner.sendControl('command.approval', {
      expected_revision: current.revision,
      approval_id: selected.approval_id,
      intent_digest: selected.intent_digest,
      decision: choice.value === 'allow' ? 'AllowOnce' : 'Deny',
      ...(rejectionNote ? { rejection_note: rejectionNote } : {}),
    }, turn.turn_id);
    this.channel.appendLine(`[approval] Submitted ${choice.value === 'allow' ? 'Allow once' : 'Deny'} for approval ${selected.approval_id}.`);
    this.watchTurn(owner, turn.turn_id);
  }

  async openManagedDiff(managed) {
    const id = randomUUID();
    this.previews.set(id, { before: managed.before_text, after: managed.after_text });
    const before = this.vscode.Uri.parse(`${PREVIEW_SCHEME}:/${id}/before`);
    const after = this.vscode.Uri.parse(`${PREVIEW_SCHEME}:/${id}/after`);
    const title = `${safeLabel(managed.operation)}: ${safeLabel(managed.path)}`;
    const beforeDoc = await this.vscode.workspace.openTextDocument(before);
    const afterDoc = await this.vscode.workspace.openTextDocument(after);
    await this.vscode.commands.executeCommand('vscode.diff', beforeDoc.uri, afterDoc.uri, title, { preview: true });
    this.channel.appendLine(`[diff] Read-only preview opened for ${managed.operation} ${managed.path}.`);
  }

  async openToolDetails(tool, summary = safeToolSummary(tool)) {
    const reviewed = reviewedToolArguments(tool);
    if (!reviewed.reviewable) {
      this.channel.appendLine('[tool detail] Canonical arguments were unavailable or invalid; Allow is disabled.');
      await this.vscode.window.showWarningMessage('The current ToolView has no readable canonical argument JSON. Allow is disabled; deny or leave this approval pending.');
      return false;
    }
    const sections = [
      'CodePursuit non-managed approval review',
      `operation: ${summary.operation}`,
      summary.processScope ?? `egress: ${summary.egress.join(', ') || 'none'}`,
      `principal: ${summary.principal}`,
      `state: ${summary.state}`,
      'canonical arguments (sensitive values redacted):',
      reviewed.text,
      `resources: ${summary.resources.join(', ') || 'none'}`,
      `effects: ${summary.effects.join(', ') || 'none'}`,
    ];
    const id = randomUUID();
    this.previews.set(id, { detail: sections.join('\n') });
    const uri = this.vscode.Uri.parse(`${PREVIEW_SCHEME}:/${id}/detail`);
    const document = await this.vscode.workspace.openTextDocument(uri);
    await this.vscode.window.showTextDocument(document, { preview: true, preserveFocus: true });
    this.channel.appendLine(`[tool detail] Full canonical arguments opened in a read-only document for ${summary.operation}.`);
    return true;
  }

  renderToolSummary(summary, managed, workspaceRoot) {
    this.channel.appendLine(`[tool] ${summary.operation} · principal=${summary.principal} · state=${summary.state}`);
    if (summary.processScope) this.channel.appendLine(`[approval] ${summary.processScope}`);
    for (const resource of summary.resources) this.channel.appendLine(`[resource] ${resource}`);
    for (const destination of summary.egress) this.channel.appendLine(`[egress] ${destination}`);
    for (const effect of summary.effects) this.channel.appendLine(`[effect] ${effect}`);
    if (!managed) {
      this.channel.appendLine(summary.processScope
        ? '[approval] File changes made by the command are unmanaged.'
        : '[approval] This tool has no managed file preview; review the declared resources, egress and effects above.');
      return;
    }
    this.channel.appendLine(`[workspace] id=${safeLabel(managed.workspace_id)} root=${workspaceRoot ? safeLabel(workspaceRoot) : 'unavailable'}`);
    if (managed.status === 'move') {
      this.channel.appendLine(`[move] No-overwrite rename ${safeLabel(managed.path)} → ${safeLabel(managed.destination)}; base ${formatMetadata(managed.base)}; proposed ${formatMetadata(managed.proposed)}.`);
    } else if (managed.status === 'text') {
      this.channel.appendLine(`[managed] ${safeLabel(managed.operation)} ${safeLabel(managed.path)}; base ${formatMetadata(managed.base)}; proposed ${formatMetadata(managed.proposed)}.`);
    } else {
      this.channel.appendLine(`[managed] Preview unavailable for ${safeLabel(managed.operation)} ${safeLabel(managed.path)}: ${safeLabel(managed.reason)}.`);
    }
  }

  watchTurn(owner, turnId) {
    if (typeof turnId !== 'string' || !turnId) return;
    const watching = ownerTurnSet(this.watchingTurns, owner);
    if (watching.has(turnId)) return;
    watching.add(turnId);
    void owner.waitForTerminal(turnId).then(async () => {
      await owner.waitForIdle();
      while (this.action || this.readingTurn) await this.waitForControllerIdle();
      if (owner.state !== 'running' || (this.owner && this.owner !== owner)) return;
      this.readingTurn = turnId;
      try { await this.readCommittedItems(owner, turnId); }
      finally {
        this.readingTurn = null;
        this.notifyControllerIdle();
      }
    }).catch((error) => {
      this.channel.appendLine(`[turn] Could not confirm a settled Turn: ${error.message}`);
    }).finally(() => watching.delete(turnId));
  }

  async readCommittedItems(owner, turnId) {
    const read = ownerTurnSet(this.readTurns, owner);
    if (read.has(turnId)) return true;
    await owner.waitForIdle();
    const items = await committedItems(owner, turnId);
    // A reconnect retries a whole Turn. Publish that Turn only once all reads succeed.
    const pendingLines = this.reconnectRequiresReview ? [] : null;
    const appendLine = line => pendingLines ? pendingLines.push(line) : this.channel.appendLine(line);
    let complete = true;
    for (const entry of items) {
      try {
        const { content, call } = await readCommittedItem(owner, entry);
        if (call) {
          const outcome = call.outcome;
          const state = outcome.kind === 'Effect' ? outcome.payload.outcome : outcome.kind;
          appendLine(`[committed tool item] call=${safeLabel(call.tool_call_id)} · outcome=${safeLabel(state)}`);
          if (outcome.kind === 'Effect' && outcome.payload.effect_id === `builtin-effect:${call.tool_call_id}`) {
            const check = verificationResult(outcome, true);
            if (check) appendLine(`[verification] ${check}`);
          }
          continue;
        }
        if (entry.item.kind === 'provider_observation') {
          if (typeof content.text === 'string') {
            const truncation = content.truncated ? ' (truncated)' : '';
            appendLine(`[unfinished output] source session=${safeLabel(content.source_session_id)} turn=${safeLabel(content.turn_id)} attempt=${safeLabel(content.attempt_id)} item=${safeLabel(content.assistant_item_id)} · outcome=${safeLabel(content.outcome)} · retained ${content.retained_bytes}/${content.observed_bytes} bytes${truncation}`);
            if (content.text.length > 0) appendLine(labeledText('unfinished text', content.text));
          }
        } else if (content.kind === 'assistant' && content.value && typeof content.value.text === 'string' && content.value.text.length > 0) {
          appendLine(labeledText('committed answer', content.value.text));
        } else if (content.kind === 'tool' && content.value) {
          const summary = safeToolSummary(content.value);
          appendLine(`[committed tool item] ${summary.operation} · state=${summary.state} · resources=${summary.resources.join(', ') || 'none'}`);
          const check = recordedVerification(content.value);
          if (check) appendLine(`[verification] ${check}`);
        }
      } catch (error) {
        const label = entry.item.kind === 'provider_observation' ? 'An unfinished output' : 'A committed item';
        this.channel.appendLine(`[item] ${label} could not be read: ${error.message}`);
        if (pendingLines) return false;
        complete = false;
      }
    }
    if (complete) {
      if (pendingLines) for (const line of pendingLines) this.channel.appendLine(line);
      read.add(turnId);
      if (owner.pendingStart?.turnId === turnId) {
        owner.pendingStart = null;
        await this.persistObservation(owner);
      }
    }
    return complete;
  }

  persistObservation(owner) {
    const value = {
      configPath: owner.configPath,
      sessionId: owner.sessionId,
      ...(owner.databaseId && { database: owner.database, databaseId: owner.databaseId }),
      consumedCursor: owner.consumedCursor,
      ...(owner.pendingStart && { pendingStart: { ...owner.pendingStart } }),
      ...(owner.hasEventSequence && { hasEventSequence: true }),
      items: [...owner.items],
    };
    this.lastObservation = value;
    return this.saveWorkspaceState(STATE_LAST_OBSERVATION, value);
  }

  saveWorkspaceState(key, value) {
    this.persistChain = this.persistChain.then(async () => {
      try {
        await this.context.workspaceState.update(key, value);
        this.storageWarning = false;
      } catch (error) {
        if (!this.storageWarning) {
          this.channel.appendLine(`[storage] Could not save the reconnect position. Keep this window open and check the Session before closing it. ${error.message}`);
          this.storageWarning = true;
        }
      }
    });
    return this.persistChain;
  }

  reportError(error) {
    if (error?.name === 'HeadlessDisconnected') return; // The owner's unknown event already notified the user.
    const message = error && error.message ? error.message : 'CodePursuit command failed.';
    if (error?.name !== 'HeadlessProblem') this.channel.appendLine(`[error] ${message}`);
    void this.vscode.window.showErrorMessage(message);
  }
}

async function readSelectedConfig(configPath, workspaceRoot, allowNew = false) {
  const bytes = await fs.promises.readFile(configPath);
  if (bytes.length > 128 * 1024) throw new Error('The selected configuration exceeds the supported local config size.');
  let config;
  try { config = JSON.parse(bytes.toString('utf8')); }
  catch { throw new Error('The selected file is not valid CodePursuit JSON configuration.'); }
  if (!config || typeof config !== 'object' || Array.isArray(config)) throw new Error('The selected file is not a CodePursuit configuration object.');
  const selected = { bytes, workspaceRoot, approvalPolicy: config.approval_policy,
    sessionId: typeof config.session_id === 'string' ? config.session_id : undefined };
  if (typeof config.database_path !== 'string') return selected;
  if (typeof config.workspace_root !== 'string' || !config.workspace_root
      || await fs.promises.realpath(headlessPath(workspaceRoot, config.workspace_root)) !== workspaceRoot) {
    throw new Error('The selected configuration must match the open Workspace before starting a Session.');
  }
  const target = headlessPath(workspaceRoot, config.database_path);
  // Check the entry first so a dangling link cannot authorize a new database.
  try { await fs.promises.lstat(target); }
  catch (error) {
    if (error.code !== 'ENOENT') throw error;
    if (!allowNew) throw new Error(`Session database missing at ${target}. Locate the original database to reconnect.`);
    const database = path.join(await fs.promises.realpath(path.dirname(target)), path.basename(target));
    return { ...selected, database, createFirst: true };
  }
  const database = await fs.promises.realpath(target);
  const stat = await fs.promises.stat(database, { bigint: true });
  return { ...selected, database, databaseId: `${stat.dev}:${stat.ino}` };
}

async function executableIdentity(executable) {
  const stat = await fs.promises.stat(executable, { bigint: true });
  return `${stat.dev}:${stat.ino}:${stat.ctimeNs}`;
}

async function resolveExecutable(vscode) {
  const configured = vscode.workspace.getConfiguration('codepursuit').get('executable', '').trim();
  if (configured) {
    if (!path.isAbsolute(configured)) throw new Error('codepursuit.executable must be an absolute Linux path in the workspace extension host.');
    try { await fs.promises.access(configured, fs.constants.X_OK); }
    catch { throw new Error('The configured CodePursuit executable does not exist or is not executable in the workspace extension host.'); }
    return configured;
  }
  const pathValue = process.env.PATH || '';
  for (const directory of pathValue.split(path.delimiter)) {
    if (!directory) continue;
    const candidate = path.join(directory, 'codepursuit');
    try {
      await fs.promises.access(candidate, fs.constants.X_OK);
      return candidate;
    } catch { /* Search the extension host PATH only. */ }
  }
  throw new Error('CodePursuit was not found on the VS Code workspace extension host PATH. Set the user/machine codepursuit.executable setting to an existing Linux executable.');
}

function editorLocation(document, selection) {
  const start = `${selection.start.line + 1}:${selection.start.character + 1}`;
  const end = `${selection.end.line + 1}:${selection.end.character + 1}`;
  return `range ${start}-${end}`;
}

function diagnosticCode(diagnostic) {
  return typeof diagnostic.code === 'object' ? diagnostic.code?.value : diagnostic.code;
}

function diagnosticPickerItem(document, diagnostic, diagnosticIndex, versionAtMenu, vscode) {
  const severity = diagnostic.severity === vscode.DiagnosticSeverity.Error ? 'Error'
    : diagnostic.severity === vscode.DiagnosticSeverity.Warning ? 'Warning'
      : diagnostic.severity === vscode.DiagnosticSeverity.Information ? 'Info' : 'Hint';
  return {
    label: `${severity}: ${diagnostic.message}`,
    description: `${documentLabel(document)}:${diagnostic.range.start.line + 1}:${diagnostic.range.start.character + 1}`,
    detail: `${Buffer.byteLength(diagnostic.message, 'utf8')} UTF-8 bytes · ${[diagnostic.source, diagnosticCode(diagnostic)?.toString()].filter(Boolean).join(' · ')}`,
    contextKind: 'diagnostic',
    key: diagnosticContextKey(document, diagnostic, diagnosticIndex),
    diagnostic,
    diagnosticIndex,
    document,
    versionAtMenu,
  };
}

function diagnosticContextKey(document, diagnostic, diagnosticIndex) {
  const uri = document.uri;
  const documentKey = uri.fsPath || `${uri.scheme}:${uri.path || ''}`;
  const start = diagnostic.range.start;
  const end = diagnostic.range.end;
  return JSON.stringify([
    documentKey,
    diagnosticIndex,
    diagnostic.severity,
    diagnostic.message,
    diagnostic.source || '',
    diagnosticCode(diagnostic),
    diagnostic.code?.target?.toString(),
    start.line,
    start.character,
    end.line,
    end.character,
  ]);
}

function displayPath(value) {
  return typeof value === 'string' && value ? value : '(untitled)';
}

function documentLabel(document) {
  if (document.isUntitled) return '(untitled buffer)';
  if (document.uri.scheme === 'file') return displayPath(document.uri.fsPath);
  return `${document.uri.scheme} editor buffer`;
}

function workspaceRelativePath(value, workspaceRoot) {
  const absolutePath = displayPath(value);
  if (!workspaceRoot || !path.isAbsolute(absolutePath)) return absolutePath;
  const root = path.resolve(workspaceRoot);
  const relative = path.relative(root, path.resolve(absolutePath));
  const parentPrefix = '..' + path.sep;
  if (relative === '..' || relative.startsWith(parentPrefix) || path.isAbsolute(relative)) return absolutePath;
  return relative ? relative.split(path.sep).join('/') : '.';
}

function savedSourceLabel({ filePath, target }, workspaceRoot) {
  if (filePath !== target) return `${filePath} → ${target}`;
  return workspaceRelativePath(filePath, workspaceRoot);
}

function ownerTurnSet(map, owner) {
  let turns = map.get(owner);
  if (!turns) {
    turns = new Set();
    map.set(owner, turns);
  }
  return turns;
}

function disclosedCredentialIssue(disclosure) {
  const credential = disclosure && disclosure.credential;
  if (!credential) return 'CodePursuit omitted the Provider credential disclosure. The owner was closed before any command was sent.';
  const provider = disclosure.provider || {};
  if (credential.presence === 'not_required') {
    if (credential.source === 'none'
        && credential.environment_variable === null
        && provider.kind === 'custom'
        && provider.api_surface === 'chat_completions'
        && provider.transport === 'loopback_http') return null;
    return 'CodePursuit disclosed an invalid no-credential Provider target. The owner was closed before any command was sent.';
  }
  if (credential.source !== 'environment'
      || (provider.transport && provider.transport !== 'https_tls')
      || typeof credential.environment_variable !== 'string'
      || credential.environment_variable.length === 0) {
    return 'CodePursuit disclosed an invalid Provider credential state. The owner was closed before any command was sent.';
  }
  if (credential.presence === 'present') return null;
  if (credential.presence === 'invalid') {
    return 'The configured Provider credential has an invalid format. Correct its environment variable in WSL, then reload VS Code before sending a prompt.';
  }
  if (credential.presence === 'missing') {
    return 'The configured Provider credential is missing in the VS Code workspace extension host. Configure it in WSL, then reload VS Code before sending a prompt.';
  }
  return 'CodePursuit disclosed an invalid Provider credential state. The owner was closed before any command was sent.';
}

function labeledText(source, text) {
  // Keep model output distinct from local status and verification lines.
  const prefix = `[${source}] `;
  return prefix + text.replace(/\r\n?|\n|\u2028|\u2029/g, '\n' + prefix);
}

function safeLabel(value) {
  if (typeof value !== 'string' || !value) return 'unknown';
  return redactSensitiveText(value)
    .replace(/[\r\n\u0000-\u001f]/g, ' ')
    .slice(0, 300);
}

function redactSensitiveText(value) {
  return String(value)
    .replace(/(authorization\s*[:=]\s*bearer\s+)[^\s,;]+/gi, '$1[redacted]')
    .replace(/\bsk-[A-Za-z0-9_-]{8,}\b/g, '[redacted]')
    .replace(/((?:api[_-]?key|access[_-]?token|refresh[_-]?token|token|credential|secret|password)\s*[:=]\s*)(?:\"[^\"]*\"|'[^']*'|[^\s,;]+)/gi, '$1[redacted]')
    .replace(/([?&](?:token|key|secret|password|credential|api[_-]?key)=)[^&#\s]+/gi, '$1[redacted]')
    .replace(/(--?(?:api[_-]?key|access[_-]?token|refresh[_-]?token|token|credential|secret|password|authorization)\s+)(?:\"[^\"]*\"|'[^']*'|[^\s,;]+)/gi, '$1[redacted]')
    .replace(/(https?:\/\/)[^/@\s]+@/gi, '$1[redacted]@');
}

function reviewedToolArguments(tool) {
  if (!tool || typeof tool.arguments !== 'string') return { reviewable: false, text: '' };
  try {
    const parsed = JSON.parse(tool.arguments);
    return { reviewable: true, text: JSON.stringify(redactArgumentTree(parsed), null, 2) };
  } catch {
    return { reviewable: false, text: '' };
  }
}

function redactArgumentTree(value, parentKey = '') {
  if (Array.isArray(value)) {
    if (/^env(?:ironment)?$/i.test(parentKey)) {
      return value.map((entry) => {
        if (typeof entry !== 'string') return '[redacted]';
        const equals = entry.indexOf('=');
        return equals < 0 ? redactSensitiveText(entry) : `${entry.slice(0, equals)}=[redacted]`;
      });
    }
    if (!/^(?:argv|command|args)$/i.test(parentKey)) return value.map((entry) => redactArgumentTree(entry));
    let redactNext = false;
    return value.map((entry) => {
      if (redactNext) {
        redactNext = false;
        return '[redacted]';
      }
      if (typeof entry === 'string' && /^--?[^=]*(?:api[_-]?key|token|secret|password|credential|authorization)(?:$|=)/i.test(entry)) {
        if (!entry.includes('=')) redactNext = true;
        return redactSensitiveText(entry);
      }
      return redactArgumentTree(entry);
    });
  }
  if (value && typeof value === 'object') {
    const result = {};
    for (const [key, entry] of Object.entries(value)) {
      if (/authorization|api.?key|access.?token|refresh.?token|token|secret|password|credential|cookie/i.test(key)) {
        result[key] = '[redacted]';
      } else if (/^env(?:ironment)?$/i.test(key) && entry && typeof entry === 'object') {
        result[key] = Object.fromEntries(Object.keys(entry).map((name) => [name, '[redacted]']));
      } else {
        result[key] = redactArgumentTree(entry, key);
      }
    }
    return result;
  }
  return typeof value === 'string' ? redactSensitiveText(value) : value;
}

function isManagedTool(tool) {
  return !!tool && tool.operation === MANAGED_OPERATION;
}

function validManagedPreview(managed) {
  if (!managed || typeof managed.workspace_id !== 'string' || !managed.workspace_id
      || typeof managed.path !== 'string' || !managed.path || typeof managed.operation !== 'string') return false;
  if (managed.status === 'move') {
    return managed.operation === 'move' && typeof managed.destination === 'string' && !!managed.destination;
  }
  if (managed.status === 'text') {
    return ['create', 'replace', 'patch', 'delete'].includes(managed.operation)
      && typeof managed.before_text === 'string' && typeof managed.after_text === 'string';
  }
  return false;
}

async function approvalWorkspaceRoot(owner, workspaceId) {
  const workspace = owner.disclosure && owner.disclosure.workspace;
  if (!workspace) throw new Error('The owner has no current Workspace disclosure');
  if (workspace.workspace_id === workspaceId) return owner.workspaceRoot;
  const linked = (workspace.linked_workspaces || []).find((entry) => entry.workspace_id === workspaceId);
  if (!linked) throw new Error(`Workspace ${safeLabel(workspaceId)} is absent from the current owner disclosure`);
  if (typeof linked.root !== 'string' || !path.isAbsolute(linked.root)) {
    throw new Error('The disclosed linked Workspace root is not an absolute path');
  }
  // Resolve the original spelling so symlink ancestors followed by '..' retain their filesystem meaning.
  return await fs.promises.realpath(linked.root);
}

function formatMetadata(metadata) {
  if (!metadata || typeof metadata !== 'object') return 'unavailable';
  const fields = [`exists=${metadata.exists === true ? 'yes' : metadata.exists === false ? 'no' : 'unknown'}`];
  if (Number.isSafeInteger(metadata.size_bytes)) fields.push(`size=${metadata.size_bytes}B`);
  if (Number.isSafeInteger(metadata.permissions)) fields.push(`mode=0o${metadata.permissions.toString(8).padStart(3, '0')}`);
  if (typeof metadata.media_type === 'string') fields.push(`type=${safeLabel(metadata.media_type)}`);
  if (typeof metadata.sensitivity === 'string') fields.push(`sensitivity=${safeLabel(metadata.sensitivity)}`);
  return fields.join(', ');
}

function managedTargets(workspaceRoot, managed) {
  return [managed.path, managed.destination].filter(Boolean).map(value => path.resolve(workspaceRoot, value));
}

function isDirtyTarget(vscode, workspaceRoot, managed) {
  if (!managed) return false;
  const normalized = new Set(managedTargets(workspaceRoot, managed));
  return vscode.workspace.textDocuments.some((document) => document.isDirty
    && hasFilePath(document)
    && normalized.has(path.resolve(document.uri.fsPath)));
}

function processScopeLabel(tool) {
  if (tool.principal_kind !== 'builtin' || tool.principal_id !== BUILTIN_TOOL_PRINCIPAL_ID
      || (tool.operation !== 'process.run' && tool.operation !== 'verification.run')) return undefined;
  // Headless records Host as a paired scope. The default Strong scope can be implicit.
  return tool.resources.includes('process_scope:filesystem=host:network=host')
    ? 'Effective · Guarded Host · Files: host · Network: host'
    : 'Effective · Strong · Files: workspace · Network: denied';
}

function recordedVerification(tool) {
  if (tool.operation !== 'verification.run' || tool.principal_kind !== 'builtin'
      || tool.principal_id !== BUILTIN_TOOL_PRINCIPAL_ID) return;
  return verificationResult(tool.outcome);
}

function verificationResult(outcome, historical = false) {
  const payload = outcome?.kind === 'Effect' && outcome.payload;
  const result = payload?.result;
  const unavailable = historical ? undefined : 'No confirmed exit status for this check.';
  if (!['Public', 'Workspace'].includes(result?.sensitivity) || result.content?.kind !== 'Json') return unavailable;
  let check;
  try { check = JSON.parse(result.content.value); }
  catch { return unavailable; }
  if (check?.schema_version !== 1 || check.operation !== 'verification.run'
      || !['guarded', 'strong'].includes(check.sandbox) || !['denied', 'host'].includes(check.network)) return unavailable;
  const scope = `sandbox=${check.sandbox} · network=${check.network}`;
  if (check.basis === 'preflight' && check.termination === 'not_started'
      && check.exit_code === null && check.conclusion === null && ['Failed', 'Cancelled'].includes(payload.outcome)) {
    return `Check did not start · no conclusion · ${scope}`;
  }
  if (check.basis !== 'exit_status') return unavailable;
  if (check.termination === 'timed_out' || check.termination === 'cancelled') {
    return `Recorded ${check.termination} · no conclusion · ${scope}`;
  }
  const code = check.exit_code;
  if (check.termination !== 'exited' || !(Number.isInteger(code) || code === null)
      || payload.outcome !== (code === 0 ? 'Applied' : 'Failed')
      || check.conclusion !== (code === 0 ? 'passed' : 'failed')) return unavailable;
  return `Recorded ${check.conclusion} · exit=${code ?? 'unavailable'} · ${scope}`;
}

function safeToolSummary(tool) {
  const effects = Array.isArray(tool.effects) ? tool.effects.map((effect) => {
    const recovery = effect && effect.recovery ? effect.recovery : 'unknown';
    return `${safeLabel(effect && effect.effect_id)} (${safeLabel(recovery)})`;
  }) : [];
  return {
    operation: safeLabel(tool.operation),
    processScope: processScopeLabel(tool),
    principal: `${safeLabel(tool.principal_kind)}:${safeLabel(tool.principal_id)}`,
    state: safeLabel(tool.state),
    resources: Array.isArray(tool.resources) ? tool.resources.map(safeLabel) : [],
    egress: Array.isArray(tool.egress_destinations) ? tool.egress_destinations.map(safeLabel) : [],
    effects,
  };
}

function approvalQuickPickSummary(summary, managed, workspaceRoot) {
  const parts = [summary.operation];
  if (summary.processScope) parts.push(summary.processScope);
  parts.push(`principal=${summary.principal}`);
  if (managed) {
    parts.push(`workspace=${safeLabel(managed.workspace_id)} root=${workspaceRoot ? safeLabel(workspaceRoot) : 'unavailable'}`);
    parts.push(managed.status === 'move'
      ? `no-overwrite rename ${safeLabel(managed.path)} → ${safeLabel(managed.destination)}`
      : `${safeLabel(managed.operation)} ${safeLabel(managed.path)} (${safeLabel(managed.status)})`);
  }
  if (summary.resources.length) parts.push(`resources: ${summary.resources.join(', ')}`);
  if (summary.egress.length) parts.push(`egress: ${summary.egress.join(', ')}`);
  if (summary.effects.length) parts.push(`effects: ${summary.effects.join(', ')}`);
  return parts.join(' · ');
}

function assertInlineSize(text, label) {
  const size = Buffer.byteLength(text, 'utf8');
  if (size > MAX_INLINE_CONTEXT_BYTES) throw new Error(`${label} exceeds 64 KiB (${size} bytes). Narrow it or choose a saved file attachment; the text was not truncated.`);
}

function shellQuote(value) {
  return `'${String(value).replace(/'/g, `'\\''`)}'`;
}

module.exports = {
  ExtensionController,
  activate,
  deactivate,
  formatMetadata,
  isDirtyTarget,
  isManagedTool,
  documentLabel,
  reviewedToolArguments,
  safeToolSummary,
  validManagedPreview,
};
