"""Read-only Headless consumer for a text turn with a workspace read."""

import json
import re


def require(condition, reason):
    if not condition:
        raise ValueError(reason)


def fields(obj, required, optional=""):
    require(isinstance(obj, dict), "expected an object")
    keys = set(required.split())
    require(keys <= obj.keys() <= keys.union(optional.split()), f"invalid fields for {required}")


def text(value):
    return isinstance(value, str) and value.strip()


def disclosure(data):
    fields(data, "schema_version provider credential workspace approval_policy collaboration_mode "
           "sandbox provider_egress", "approval_authority")
    version = data["schema_version"]
    require(type(version) is int and version in (4, 5), "unsupported disclosure")
    options = "reasoning_effort anthropic_speed anthropic_thinking gemini_thinking"
    provider = data["provider"]
    fields(provider, "kind origin transport base_path destination_fingerprint api_surface api_revision "
           "model data_scope capability_evidence live_verification",
           options + (" service_tier" if version == 5 else ""))
    require(all(text(v) for v in provider.values()), "invalid provider field")
    if "service_tier" in provider:
        require(re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", provider["service_tier"]), "invalid service tier")
    fields(data["credential"], "source environment_variable presence last_validation")
    fields(data["workspace"], "workspace_id root read_scope managed_mutation_scope process_mutation_scope "
           "instruction_policy instruction_trust linked_instructions", "linked_workspaces reference_directories")
    fields(data["sandbox"], "required_for_process_tools selected_policy observed", "read_only_toolchain_roots")
    fields(data["provider_egress"], "origin destination_fingerprint scope expires_at_unix_ms status")


CALL = "attempt_id tool_call_id"
EVENT_FIELDS = {
    "TurnStarted": "", "TurnCommitStarted": "", "TurnCommitted": "",
    "ModelAttemptStarted": "attempt_id",
    "AssistantItemCommitted": "attempt_id assistant_item_id",
    "ToolProposalRecorded": CALL,
    "ApprovalRequested": CALL + " approval_id",
    "ApprovalResolved": CALL + " approval_id decision rejection_note",
    "EffectPrepared": CALL + " effect_id",
    "EffectExecutionStarted": CALL + " effect_id",
}
OUTCOMES = {"EffectOutcomeRecorded", "ToolOutcomeCommitted"}
TRACKED = {"event.durable", "event.durable_reference", "snapshot"}
PREVIOUS = "previous_event_sequence"


def durable(data, session, turn, seq):
    fields(data, "schema_version event_id session_id turn_id sequence timestamp canonical_digest_input_version event")
    version = data["schema_version"]
    fields(version, "major minor")
    require(type(version["major"]) is int and version["major"] == 1
            and type(version["minor"]) is int and version["minor"] >= 0, "unsupported event schema")
    require(text(data["event_id"]) and data["session_id"] == session and data["turn_id"] == turn
            and type(data["sequence"]) is int and data["sequence"] == seq, "invalid event identity")
    timestamp = data["timestamp"]
    fields(timestamp, "unix_milliseconds source")
    require(type(timestamp["unix_milliseconds"]) is int and text(timestamp["source"]), "invalid timestamp")
    digest = data["canonical_digest_input_version"]
    require(type(digest) is int and digest == 1, "unsupported digest input version")
    event = data["event"]
    fields(event, "kind payload")
    name, body = event["kind"], event["payload"]
    require(text(name) and name in EVENT_FIELDS, f"unsupported event {name}")
    fields(body, EVENT_FIELDS[name])
    require(all(text(v) for k, v in body.items() if k.endswith("_id")), "invalid event id")
    if name == "ApprovalResolved":
        require(body["decision"] in ("AllowOnce", "Deny", "StandingGrant"), "unknown decision")
        require(body["rejection_note"] is None or text(body["rejection_note"]), "invalid rejection note")
    return name, body


class TextConsumer:
    def __init__(self, session, *, cursor=0, marked=False, answers=(), references=()):
        self.session = session
        self.cursor = cursor
        self.marked = marked
        self.answers = list(answers)
        self.references = list(references)
        self.committed = False

    def checkpoint(self):
        return dict(cursor=self.cursor, marked=self.marked, answers=self.answers, references=self.references)

    def observe(self, command_id):
        return (json.dumps({
            "protocol": "skein.interface.v1", "kind": "command.observe", "required": True,
            "session_id": self.session, "sequence": None, "turn_id": None, "cursor": self.cursor,
            "payload": {"command_id": command_id},
        }) + "\n").encode()

    def accept(self, line):
        """On error stop reading this stream. Resume from the last saved checkpoint."""
        require(line.endswith(b"\n") and len(line) <= 128 * 1024, "invalid JSONL frame")
        frame = json.loads(line.decode("utf-8"))
        fields(frame, "protocol kind required session_id turn_id sequence cursor payload", PREVIOUS)
        require(frame["protocol"] == "skein.interface.v1", "unsupported protocol")
        require(frame["session_id"] == self.session, "different session")
        kind, data = frame["kind"], frame["payload"]
        seq, cursor = frame["sequence"], frame["cursor"]
        require(text(kind) and type(cursor) is int and cursor >= 0, "invalid kind or cursor")
        if kind not in TRACKED:
            require(seq is None and PREVIOUS not in frame, "unexpected event position")
            if kind != "invocation.disclosure" and not kind.startswith("command."):
                require(frame["required"] is False, f"unsupported response {kind}")
                return
        require(frame["required"] is True, "invalid required flag")
        if kind == "invocation.disclosure":
            disclosure(data)
            return
        if kind == "command.ack":
            fields(data, "command_id accepted_revision")
            return
        require(kind in TRACKED, f"unsupported command {kind}")

        # A duplicate points to its own predecessor, even after the saved cursor advances.
        duplicate = kind != "snapshot" and cursor <= self.cursor
        if PREVIOUS in frame or self.marked:
            previous = frame.get(PREVIOUS)
            require(type(previous) is int and previous >= 0, f"invalid {PREVIOUS}")
            require(previous < cursor if duplicate else previous == self.cursor,
                    f"public history mismatch, resume from {self.cursor}")
            self.marked = True
        if kind == "snapshot":
            require(seq is None and cursor >= self.cursor, "stale snapshot")
            fields(data, "revision context_epoch turn", "current_turn_failure_reason current_attempt_observation "
                   "current_provider_observation current_provider_observation_omitted current_provider_retry "
                   "background_tasks background_task_history")
            if data["turn"] is not None:
                fields(data["turn"], "turn_id state pending_approvals pending_interaction")
            self.committed = (data["turn"] or {}).get("state") == "committed"
            return

        turn = frame["turn_id"]
        require(text(turn) and type(seq) is int and seq > 0 and seq == cursor, "invalid event identity")
        if kind == "event.durable_reference":
            fields(data, "event_kind item")
            name = data["event_kind"]
            require(text(name) and name in OUTCOMES and data["item"] == {"kind": "event", "sequence": seq},
                    "unsupported event reference")
        else:
            name, body = durable(data, self.session, turn, seq)
        if duplicate:
            return
        if kind == "event.durable_reference":
            self.references.append([turn, name, seq])
        elif name == "TurnStarted":
            self.answers.clear()
            self.committed = False
        elif name == "AssistantItemCommitted":
            self.answers.append(body["assistant_item_id"])
        self.cursor = seq
        return seq
