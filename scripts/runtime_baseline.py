#!/usr/bin/env python3
"""Read-only, aggregate-only ClawMingle runtime measurements (no model calls).

Required inputs are explicit bot data and a timezone-aware [since, until) window.
No chat text, identifiers, filenames, paths, or arbitrary labels enter the report.
Token metrics use unique per-response usage, never cumulative token_count events.
"""

import argparse
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from datetime import datetime, timezone
import hashlib
import json
import math
import os
from pathlib import Path
import sqlite3
import statistics
import subprocess
import sys

import input_observation


STYLES = frozenset(('cute', 'goofy', 'meme', 'ordinary', 'animal', 'person', 'cartoon', 'text', 'teasing'))
EMOTIONS = frozenset(('happy', 'sad', 'speechless', 'amused', 'calm', 'angry', 'surprised',
                      'confused', 'affectionate', 'encouraging', 'tired', 'embarrassed', 'celebratory', 'neutral'))
TOOLS = frozenset(('workspace_exec', 'time_now', 'weather_current', 'public_web_read',
                   'message_lookup', 'messages_list', 'tasks_manage', 'qq_info', 'group_documents',
                   'memory_manage', 'task_update', 'public_browser', 'plugin_tools', 'plugin_call',
                   'sticker_lookup', 'sticker_manage', 'identity_manage', 'group_profile_manage'))
ACTIONS = ('search', 'preview', 'sample', 'send')
DOCUMENT_ACTIONS = ('retention', 'qq_list', 'qq_cleanup', 'checkpoint_status', 'resume',
                    'revisions', 'tasks', 'task_create', 'organize', 'draft', 'draft_export',
                    'status', 'operation', 'list', 'inspect', 'create', 'read', 'find', 'append',
                    'edit', 'rename', 'delete', 'tools', 'tool', 'invoke', 'import',
                    'import_progress', 'export', 'export_progress', 'register', 'registration')
TOKEN_FIELDS = ('input_tokens', 'cached_input_tokens', 'output_tokens')
MAX_LINE_BYTES = 8 * 1024 * 1024


class MeasurementError(Exception):
    """Only fixed codes, never an underlying exception or source material."""


def timestamp(value):
    if not isinstance(value, str):
        return None
    try:
        parsed = datetime.fromisoformat(value.replace('Z', '+00:00'))
        return parsed.timestamp() if parsed.utcoffset() is not None else None
    except (ValueError, OverflowError):
        return None


def integer(value):
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


def summary(values):
    values = sorted(values)
    return {'samples': len(values), 'sum': sum(values) if values else None,
            'mean': statistics.mean(values) if values else None,
            'median': statistics.median(values) if values else None,
            'p90': values[max(0, math.ceil(len(values) * 0.9) - 1)] if values else None,
            'min': values[0] if values else None, 'max': values[-1] if values else None}


def ratio(numerator, denominator):
    return numerator / denominator if denominator else None


def member_alias(author):
    return 'U' + hashlib.sha1(author.encode()).hexdigest()[:12]


def private_path(root, relative):
    path = root / relative
    # Refuse links rather than accidentally reading another account's profile.
    for part in (path, *path.parents):
        if part == root.parent:
            break
        if part.is_symlink():
            raise MeasurementError('symlink_input_rejected')
    if not path.resolve().is_relative_to(root):
        raise MeasurementError('input_outside_data_dir')
    return path


def readonly_database(path):
    connection = sqlite3.connect(path.as_uri() + '?mode=ro', uri=True)
    connection.execute('PRAGMA query_only=ON')
    return connection


class HistoryIndex:
    def __init__(self):
        self.members = defaultdict(set)
        self.coverage = Counter()
        self.images = Counter()
        self.delivery = Counter()

    def remember(self, channel, scope, seq, author, at):
        alias = member_alias(author)
        self.members[(seq, alias)].add((channel, scope))
        if integer(at):
            self.members[(seq, alias, at)].add((channel, scope))

    def identities(self, path, channel):
        db = readonly_database(path)
        try:
            for scope, seq, author, at in db.execute(
                    "SELECT scope,seq,json_extract(json,'$.message.author_id'),timestamp_ms FROM incoming"):
                if isinstance(author, str) and integer(seq):
                    self.remember(channel, scope, seq, author, at)
        finally:
            db.close()

    def read(self, path, channel, since, until, group_scope=None):
        if not path.is_file():
            self.coverage['missing_databases'] += 1
            return
        db = readonly_database(path)
        try:
            self.coverage['databases_read'] += 1
            for scope, seq, raw in db.execute('SELECT scope,seq,json FROM incoming'):
                try:
                    record = json.loads(raw)
                    message = record['message']
                    author = message['author_id']
                    if not isinstance(author, str) or not integer(seq):
                        raise ValueError
                    at = message.get('timestamp_ms')
                    self.remember(channel, scope, seq, author, at)
                    if group_scope is not None and scope != group_scope:
                        continue
                    if not integer(at) or not since <= at / 1000 < until:
                        continue
                    self.coverage['incoming_in_window'] += 1
                    image_only = (bool(message.get('images')) and not str(message.get('text', '')).strip()
                                  and not message.get('quotes') and not message.get('voices'))
                    if image_only:
                        self.images['image_only_messages'] += 1
                        decision = record.get('decision') or {}
                        if decision.get('source') == 'jev':
                            self.images['jev_decided_image_only'] += 1
                            if decision.get('action') == 'silent':
                                self.images['jev_silent_image_only'] += 1
                except (ValueError, TypeError, KeyError, AttributeError):
                    self.coverage['invalid_history_rows'] += 1
            query = 'SELECT sent,timestamp_ms,json FROM bubbles'
            parameters = ()
            if group_scope is not None:
                query += ' WHERE scope=?'
                parameters = (group_scope,)
            for sent, at, raw in db.execute(query, parameters):
                try:
                    bubble = json.loads(raw)
                    image = bubble.get('image') or {}
                    if not isinstance(image.get('sticker'), dict):
                        continue
                    status = bubble.get('status')
                    if status == 'sent' and sent == 1:
                        when = bubble.get('sent_at_ms')
                        if not integer(when):
                            self.delivery['sent_missing_timestamp'] += 1
                        elif since <= when / 1000 < until:
                            self.delivery['sent_in_window'] += 1
                    elif status == 'unknown':
                        self.delivery['unknown_current_snapshot'] += 1
                        when = (bubble.get('delivery_issue') or {}).get('at_ms')
                        if not integer(when):
                            when = image['sticker'].get('attempted_at_ms')
                        if not integer(when):
                            when = at
                        if integer(when) and since <= when / 1000 < until:
                            self.delivery['unknown_in_window'] += 1
                        elif not integer(when):
                            self.delivery['unknown_missing_timestamp'] += 1
                    elif status == 'sent' or sent == 1:
                        self.delivery['inconsistent_sent_state'] += 1
                except (ValueError, TypeError, KeyError, AttributeError):
                    self.coverage['invalid_history_rows'] += 1
        finally:
            db.close()

    def match(self, projections):
        candidates = None
        for seq, speaker, at in projections:
            key = (seq, speaker) if at is None else (seq, speaker, at)
            matches = self.members.get(key, set())
            candidates = set(matches) if candidates is None else candidates & matches
        return candidates or set()


def projections_from_text(text):
    """Parse only whole host JSON lines, never nested chat text or executable code."""
    for line in text.splitlines():
        line = line.strip()
        if not line.startswith('{') or '"current_request"' not in line:
            continue
        try:
            outer = json.loads(line)
            if not isinstance(outer, dict) or not ('group_context' in outer or 'context_snapshot_at' in outer):
                continue
            request = outer['current_request']
            messages = request['messages']
            if not isinstance(messages, list):
                continue
            normal = integer(request.get('id')) and integer(request.get('revision'))
            members = outer.get('requests')
            batch = (not normal and isinstance(members, list) and 2 <= len(members) <= 8
                     and all(isinstance(member, dict) and integer(member.get('id'))
                             and integer(member.get('revision'))
                             and isinstance(member.get('source_seqs'), list)
                             and member['source_seqs'] and all(integer(seq) for seq in member['source_seqs'])
                             for member in members))
            if not normal and not batch:
                continue
            refs = []
            for message in messages:
                seq, speaker = message.get('seq'), message.get('speaker')
                if not integer(seq) or not isinstance(speaker, str) or not speaker.startswith('U'):
                    refs = []
                    break
                moment = (message.get('metadata') or {}).get('timestamp') or {}
                at = moment.get('unix_ms')
                if not integer(at):
                    local = timestamp(moment.get('local'))
                    at = round(local * 1000) if local is not None else None
                refs.append((seq, speaker, at))
            if refs:
                if batch and {seq for seq, _, _ in refs} != {seq for member in members for seq in member['source_seqs']}:
                    continue
                long_task = (outer.get('task_interaction') or {}).get('long_task_selected')
                yield tuple(refs), None if batch else request.get('style') == 'chat', long_task if isinstance(long_task, bool) else None
        except (ValueError, TypeError, KeyError, AttributeError):
            continue


@dataclass
class Turn:
    identity: tuple | None = None
    started: float | None = None
    completed: float | None = None
    root: str | None = None
    refs: set = field(default_factory=set)
    styles: set = field(default_factory=set)
    long_task: bool = False
    long_task_signal_seen: bool = False
    batch: bool = False
    usage: dict = field(default_factory=dict)
    usage_order: dict = field(default_factory=dict)
    tool_order: dict = field(default_factory=dict)
    tools: dict = field(default_factory=dict)
    cumulative: set = field(default_factory=set)
    opaque_calls: set = field(default_factory=set)
    conflicted_usage: bool = False
    conflicted_tools: bool = False


def json_records(path, coverage):
    with path.open('rb') as handle:
        while raw := handle.readline(MAX_LINE_BYTES + 1):
            if len(raw) > MAX_LINE_BYTES:
                coverage['oversized_records'] += 1
                while raw and not raw.endswith(b'\n'):
                    raw = handle.readline(MAX_LINE_BYTES + 1)
                continue
            try:
                record = json.loads(raw)
                if not isinstance(record, dict) or not isinstance(record.get('payload'), dict):
                    raise ValueError
                yield record
            except (ValueError, TypeError, UnicodeError):
                coverage['invalid_rollout_records'] += 1


def read_rollouts(directory, until):
    turns, coverage = {}, Counter()
    responses = {}
    position = 0
    if not directory.is_dir():
        coverage['missing_rollout_directory'] += 1
        return turns, coverage
    for base, dirs, files in os.walk(directory, followlinks=False):
        dirs.sort()
        for name in list(dirs):
            if (Path(base) / name).is_symlink():
                dirs.remove(name)
                coverage['symlink_entries_excluded'] += 1
        for name in sorted(files):
            if not (name.startswith('rollout-') and name.endswith('.jsonl')):
                continue
            path = Path(base) / name
            if path.is_symlink():
                coverage['symlink_entries_excluded'] += 1
                continue
            coverage['rollout_files_seen'] += 1
            session, active, accepted = None, None, False
            for record in json_records(path, coverage):
                position += 1
                payload, kind = record['payload'], record.get('type')
                if kind == 'session_meta':
                    accepted = payload.get('originator') == 'clawmingle'
                    session = payload.get('id') or payload.get('session_id')
                    if not accepted or not isinstance(session, str):
                        coverage['non_bot_rollout_files_excluded'] += 1
                        break
                    coverage['bot_rollout_files_read'] += 1
                    continue
                if not accepted:
                    continue
                at = timestamp(record.get('timestamp'))
                if at is None or at >= until:
                    if at is None:
                        coverage['records_without_timestamp'] += 1
                    continue
                event = payload.get('type') if kind == 'event_msg' else None
                turn_id = payload.get('turn_id')
                if event == 'task_started' or kind == 'turn_context':
                    if isinstance(turn_id, str):
                        active = turn_id
                turn_id = turn_id if isinstance(turn_id, str) else active
                if turn_id is None:
                    continue
                key = (session, turn_id)
                turn = turns.setdefault(key, Turn(identity=key))
                if event == 'task_started':
                    turn.started = timestamp(payload.get('started_at')) or at
                elif kind == 'turn_context' and turn.started is None:
                    turn.started = at
                    coverage['turn_start_from_context'] += 1
                root = payload.get('root_turn_id')
                if isinstance(root, str):
                    turn.root = root
                if event == 'task_complete':
                    turn.completed = timestamp(payload.get('completed_at')) or at
                elif kind == 'response_item' and payload.get('type') == 'message' and payload.get('role') == 'user':
                    for content in payload.get('content', []):
                        if isinstance(content, dict) and isinstance(content.get('text'), str):
                            for refs, casual, long_task in projections_from_text(content['text']):
                                turn.refs.update(refs)
                                if casual is None:
                                    turn.batch = True
                                else:
                                    turn.styles.add(casual)
                                turn.long_task |= long_task is True
                                turn.long_task_signal_seen |= long_task is not None
                elif kind == 'token_usage_record':
                    response_id, usage = payload.get('response_id'), payload.get('usage')
                    if not isinstance(response_id, str) or not response_id or not isinstance(usage, dict):
                        coverage['usage_without_response_or_fields'] += 1
                        continue
                    values = tuple(usage.get(field) for field in TOKEN_FIELDS)
                    if not all(integer(value) for value in values) or values[1] > values[0]:
                        coverage['invalid_usage_records'] += 1
                        continue
                    observation = (key, values)
                    previous = responses.get(response_id)
                    if previous is not None:
                        if previous != observation:
                            coverage['conflicting_response_records'] += 1
                            turn.conflicted_usage = True
                            turns[previous[0]].conflicted_usage = True
                        else:
                            coverage['duplicate_response_records'] += 1
                            turn.usage_order[response_id] = min(turn.usage_order[response_id], (at, position))
                        continue
                    responses[response_id] = observation
                    turn.usage[response_id] = values
                    turn.usage_order[response_id] = (at, position)
                elif event == 'token_count':
                    # Values can include cumulative session/turn totals and retries.
                    # Keep only a digest to count ignored duplicates, never sum them.
                    turn.cumulative.add(hashlib.sha256(json.dumps(payload, sort_keys=True).encode()).digest())
                elif event == 'item_completed':
                    item = payload.get('item') or {}
                    if item.get('type') != 'DynamicToolCall':
                        continue
                    item_id = item.get('id')
                    if not isinstance(item_id, str) or not item_id:
                        coverage['tool_records_missing_id'] += 1
                        continue
                    tool = item.get('tool')
                    tool = tool if tool in TOOLS else 'other'
                    arguments = item.get('arguments')
                    if isinstance(arguments, str):
                        try:
                            arguments = json.loads(arguments)
                        except ValueError:
                            arguments = None
                    action = arguments.get('action') if isinstance(arguments, dict) else None
                    allowed_actions = ACTIONS if tool == 'sticker_lookup' else DOCUMENT_ACTIONS if tool == 'group_documents' else ()
                    action = action if action in allowed_actions else 'other'
                    success = item.get('success') if isinstance(item.get('success'), bool) else None
                    observation = (tool, action, success)
                    if item_id in turn.tools:
                        if turn.tools[item_id] != observation:
                            turn.conflicted_tools = True
                            coverage['conflicting_tool_records'] += 1
                        else:
                            coverage['duplicate_tool_records'] += 1
                            turn.tool_order[item_id] = min(turn.tool_order[item_id], (at, position))
                    else:
                        turn.tools[item_id] = observation
                        turn.tool_order[item_id] = (at, position)
                elif kind == 'response_item' and payload.get('type') == 'custom_tool_call' and payload.get('name') == 'exec':
                    call_id = payload.get('call_id')
                    if isinstance(call_id, str):
                        turn.opaque_calls.add(call_id)
    return turns, coverage


def measure_turns(turns):
    usage_turns = [turn for turn in turns if turn.usage and not turn.conflicted_usage]
    totals = [tuple(sum(row[i] for row in turn.usage.values()) for i in range(3)) for turn in usage_turns]
    responses = [row for turn in usage_turns for row in turn.usage.values()]
    first_responses = [turn.usage[min(turn.usage, key=turn.usage_order.__getitem__)] for turn in usage_turns]
    by_ordinal = defaultdict(list)
    for turn in usage_turns:
        for ordinal, ident in enumerate(sorted(turn.usage, key=turn.usage_order.__getitem__), 1):
            by_ordinal[ordinal].append(turn.usage[ident])
    calls, actions, successes = Counter(), Counter(), Counter()
    document_actions, document_successes, document_unknown = Counter(), Counter(), Counter()
    lookup, searches, searches_to_send, searches_to_successful_send = 0, 0, 0, 0
    for turn in turns:
        if turn.conflicted_tools:
            continue
        actions_this_turn = set()
        successful_send_after_search = False
        for item_id in sorted(turn.tools, key=turn.tool_order.__getitem__):
            tool, action, success = turn.tools[item_id]
            calls[tool] += 1
            if tool == 'group_documents':
                document_actions[action] += 1
                document_successes[action] += int(success is True)
                document_unknown[action] += int(success is None)
            if tool == 'sticker_lookup':
                actions[action] += 1
                successful_send_after_search |= action == 'send' and success is True and 'search' in actions_this_turn
                actions_this_turn.add(action)
                if success:
                    successes[action] += 1
        lookup += int(any(tool == 'sticker_lookup' for tool, _, _ in turn.tools.values()))
        searches += int('search' in actions_this_turn)
        searches_to_send += int('search' in actions_this_turn and 'send' in actions_this_turn)
        searches_to_successful_send += int(successful_send_after_search)
    return {
        'turns': len(turns), 'completed_turns': sum(turn.completed is not None for turn in turns),
        'usage_coverage': {'turns_with_per_response_usage': len(usage_turns),
                           'turns_without_per_response_usage': sum(not turn.usage for turn in turns),
                           'turns_with_conflicting_usage_excluded': sum(turn.conflicted_usage for turn in turns),
                           'cumulative_notifications_ignored': sum(len(turn.cumulative) for turn in turns)},
        'tokens_per_observed_turn': {field: summary([row[i] for row in totals]) for i, field in enumerate(TOKEN_FIELDS)},
        'tokens_per_recorded_response': {field: summary([row[i] for row in responses]) for i, field in enumerate(TOKEN_FIELDS)},
        'tokens_first_recorded_response_per_turn': {field: summary([row[i] for row in first_responses]) for i, field in enumerate(TOKEN_FIELDS)},
        'tokens_by_recorded_response_ordinal': {
            str(ordinal): {field: summary([row[i] for row in rows]) for i, field in enumerate(TOKEN_FIELDS)}
            for ordinal, rows in sorted(by_ordinal.items())},
        'model_roundtrips_per_observed_turn': summary([len(turn.usage) for turn in usage_turns]),
        'tool_completed_events': dict(sorted(calls.items())),
        'group_documents_actions': {action: document_actions[action] for action in (*DOCUMENT_ACTIONS, 'other')},
        'group_documents_successful_actions': {action: document_successes[action] for action in (*DOCUMENT_ACTIONS, 'other')},
        'group_documents_failed_actions': {
            action: document_actions[action] - document_successes[action] - document_unknown[action]
            for action in (*DOCUMENT_ACTIONS, 'other')},
        'group_documents_unknown_outcome_actions': {action: document_unknown[action] for action in (*DOCUMENT_ACTIONS, 'other')},
        'completed_turn_duration_ms': summary([round((turn.completed - turn.started) * 1000)
            for turn in turns if turn.started is not None and turn.completed is not None and turn.completed >= turn.started]),
        'sticker_lookup_actions': {action: actions[action] for action in (*ACTIONS, 'other')},
        'sticker_lookup_successful_actions': {action: successes[action] for action in (*ACTIONS, 'other')},
        'turns_with_sticker_lookup': lookup, 'sticker_lookup_observed_turn_ratio': ratio(lookup, len(turns)),
        'turns_with_search': searches, 'search_turns_also_calling_send': searches_to_send,
        'search_to_send_observed_turn_ratio': ratio(searches_to_send, searches),
        'search_turns_with_later_successful_send': searches_to_successful_send,
        'search_to_later_successful_send_turn_ratio': ratio(searches_to_successful_send, searches),
        'tool_coverage': {'turns_with_structured_tool_events': sum(bool(turn.tools) for turn in turns),
                          'opaque_exec_calls_not_interpreted': sum(len(turn.opaque_calls) for turn in turns),
                          'turns_with_conflicting_tools_excluded': sum(turn.conflicted_tools for turn in turns)},
    }


def inventory(path):
    if not path.is_file():
        return {'available': False, 'assets': None, 'ready_enabled': None, 'styles': None, 'emotions': None}
    raw = json.loads(path.read_text())
    catalogue = raw.get('catalogue', raw)
    assets = catalogue.get('assets')
    if not isinstance(assets, list):
        raise MeasurementError('catalogue_schema_invalid')
    ready = [asset for asset in assets if asset.get('metadata_status') == 'ready' and asset.get('enabled') is True]
    result = {'available': True, 'assets': len(assets),
              'ready': sum(asset.get('metadata_status') == 'ready' for asset in assets),
              'enabled': sum(asset.get('enabled') is True for asset in assets), 'ready_enabled': len(ready)}
    for field, allowed in (('styles', STYLES), ('emotions', EMOTIONS)):
        counts = Counter()
        for asset in ready:
            labels = asset.get(field, [])
            if not isinstance(labels, list):
                raise MeasurementError('catalogue_schema_invalid')
            counts.update(set(label if isinstance(label, str) and label in allowed else 'other' for label in labels))
        result[field] = {label: counts[label] for label in (*sorted(allowed), 'other')}
        result[field + '_unlabelled'] = sum(not asset.get(field) for asset in ready)
    return result


def collect(data_dir, since, until, include_private=False, group_scope=None):
    if group_scope is not None and (include_private or not isinstance(group_scope, str) or not group_scope):
        raise MeasurementError('group_cohort_requires_group_only')
    if not data_dir.is_absolute() or data_dir.is_symlink() or '.codex' in data_dir.resolve().parts:
        raise MeasurementError('explicit_bot_data_dir_required')
    root = data_dir.resolve()
    if not root.is_dir() or not (since < until):
        raise MeasurementError('invalid_data_dir_or_window')
    index = HistoryIndex()
    # Read both identity indices even in group-only mode: a shared source seq and
    # author in two scopes must be rejected, not accidentally assigned to a group.
    index.read(private_path(root, 'history/archive.sqlite'), 'group', since, until, group_scope)
    private_index = HistoryIndex()
    private_db = private_path(root, 'private/history/archive.sqlite')
    if private_db.is_file():
        if include_private:
            private_index.read(private_db, 'private', since, until)
        else:
            private_index.identities(private_db, 'private')
        for key, scopes in private_index.members.items():
            index.members[key].update(scopes)
    if include_private:
        index.coverage.update(private_index.coverage)
        index.images.update(private_index.images)
        index.delivery.update(private_index.delivery)
    turns, coverage = read_rollouts(private_path(root, 'runtime/codex/sessions'), until)
    selected, casual, children, unknown, batches = [], [], [], [], []
    matched_roots = {}
    for key, turn in turns.items():
        if turn.started is None or not since <= turn.started < until:
            continue
        if turn.root is not None and turn.root != key[1]:
            children.append((key, turn))
            continue
        matches = index.match(turn.refs)
        if len(matches) != 1:
            unknown.append(turn)
            coverage['scope_ambiguous_turns' if len(matches) > 1 else 'scope_unmatched_turns'] += 1
            continue
        channel, scope = next(iter(matches))
        if channel == 'private' and not include_private:
            coverage['private_turns_excluded'] += 1
            continue
        if group_scope is not None and (channel != 'group' or scope != group_scope):
            coverage['outside_group_cohort_turns'] += 1
            continue
        matched_roots.setdefault(key[1], []).append((channel, scope))
        if turn.batch:
            batches.append(turn)
            continue
        selected.append(turn)
        if turn.styles == {True}:
            if turn.long_task:
                coverage['chat_style_long_task_turns_excluded'] += 1
            else:
                casual.append(turn)
                if not turn.long_task_signal_seen:
                    coverage['casual_turns_without_long_task_signal'] += 1
        elif len(turn.styles) > 1:
            coverage['mixed_style_turns_not_casual'] += 1
    selected_children = []
    for _, turn in children:
        if len(matched_roots.get(turn.root, [])) == 1:
            selected_children.append(turn)
        else:
            coverage['subagent_parent_unmatched_turns'] += 1
    image = index.images
    observation = input_observation.read(private_path(root, 'runtime/input-observation.jsonl'), until,
                                         DOCUMENT_ACTIONS)
    observation.associate(turns)
    return {
        'schema_version': 3,
        'window': {'since': datetime.fromtimestamp(since, timezone.utc).isoformat(),
                   'until_exclusive': datetime.fromtimestamp(until, timezone.utc).isoformat(),
                   'scope': 'group_and_private' if include_private else 'group',
                   'group_cohort_selected': group_scope is not None,
                   'turn_basis': 'turn_started_at; only records before until are included',
                   'private_identity_index_only': not include_private and private_db.is_file()},
        'definitions': {
            'scope_matching': 'Source seq, speaker alias and original timestamp when available; require a unique conversation. Private identity/timestamp index prevents cross-scope collisions even for group-only reports.',
            'casual': 'Proxy: host current_request.style equals chat, excluding observed task_interaction.long_task_selected=true. Missing flags and tasks becoming long only after this input may remain; not a pure casual/quality label or routing change.',
            'tokens': 'Unique response_id usage only. Input includes cached input; do not add cached again. Missing usage is unknown, not zero.',
            'response_tokens': 'Per-response usage distributions, unlike summed per-turn input. The first response is the earliest timestamped usage record retained in this log, with file order breaking ties; truncated logs may omit the actual first request.',
            'roundtrips': 'Count of recorded unique model responses; excludes invisible failed attempts and transport retries.',
            'tool_calls': 'Deduplicated DynamicToolCall item_completed events; failed attempts included. Exec code is never parsed or executed. Observed ratios may undercount uninstrumented calls.',
            'search_to_send': 'Same native turn contains search and send tool calls, including failures; not delivery conversion.',
            'search_to_successful_send': 'A search completion precedes a send completion with success=true in the same native turn, ordered by record timestamp then file order. Successful send is tool-side queueing, not confirmed QQ delivery.',
            'inventory': 'Current shared catalogue snapshot, not historical inventory during the selected window; labels are multi-valued.',
            'image_only': 'Image attachments with empty text, no quotes and no voice; includes non-sticker images. Silence rate is not a missed-reply rate.',
            'unknown_delivery': 'Current unknown states; window uses delivery issue time, sticker attempt time, else archived bubble timestamp. Undated unknown states reported separately.',
        },
        'coverage': dict(sorted(coverage.items())), 'history_coverage': dict(sorted(index.coverage.items())),
        'chat': measure_turns(selected), 'casual_chat': measure_turns(casual),
        'batch_chat': measure_turns(batches),
        'subagents_of_selected_chat': measure_turns(selected_children),
        'input_observation': {
            'coverage': observation.coverage,
            'chat': observation.measure(selected),
            'casual_chat': observation.measure(casual),
            'batch_chat': observation.measure(batches),
            'subagents_of_selected_chat': observation.measure(selected_children),
        },
        'unmatched_bot_turns': {'turns': len(unknown), 'metrics': None},
        'sticker_delivery': {key: index.delivery[key] for key in ('sent_in_window', 'sent_missing_timestamp',
                             'unknown_in_window', 'unknown_current_snapshot', 'unknown_missing_timestamp', 'inconsistent_sent_state')},
        'sticker_inventory': inventory(private_path(root, 'stickers/catalogue.json')),
        'jev_image_only': {**{key: image[key] for key in ('image_only_messages', 'jev_decided_image_only', 'jev_silent_image_only')},
                           'silent_ratio': ratio(image['jev_silent_image_only'], image['jev_decided_image_only'])},
    }


def write_report(output, report, repo):
    if not output.is_absolute():
        raise MeasurementError('output_must_be_ignored_local_file')
    local = repo / '.local'
    if not output.resolve().is_relative_to(local.resolve()) or output.is_symlink() or local.is_symlink():
        raise MeasurementError('output_must_be_ignored_local_file')
    for path in output.parents:
        if path == repo:
            break
        if path.is_symlink():
            raise MeasurementError('output_must_be_ignored_local_file')
    relative = str(output.relative_to(repo))
    ignored = subprocess.run(['git', 'check-ignore', '-q', '--', relative], cwd=repo,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
    tracked = subprocess.run(['git', 'ls-files', '--error-unmatch', '--', relative], cwd=repo,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode == 0
    if not ignored or tracked:
        raise MeasurementError('output_must_be_ignored_local_file')
    output.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    # Never overwrite a previous measurement or accidentally follow a symlink.
    fd = os.open(output, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w') as handle:
        json.dump(report, handle, ensure_ascii=True, indent=2, sort_keys=True)
        handle.write('\n')


class Parser(argparse.ArgumentParser):
    def error(self, message):
        raise MeasurementError('invalid_arguments')


def group_from_file(path):
    """Keep the local cohort identity out of command lines and report metadata."""
    if path is None:
        return None
    if not path.is_absolute() or path.is_symlink() or not path.is_file():
        raise MeasurementError('invalid_group_cohort_file')
    with path.open('rb') as handle:
        raw = handle.read(1025)
    if not raw or len(raw) > 1024:
        raise MeasurementError('invalid_group_cohort_file')
    value = raw.decode('utf-8').strip()
    if not value or any(char.isspace() for char in value):
        raise MeasurementError('invalid_group_cohort_file')
    return value


def main(argv=None):
    try:
        parser = Parser(description=__doc__)
        parser.add_argument('--data-dir', required=True, type=Path)
        parser.add_argument('--since', required=True)
        parser.add_argument('--until', required=True)
        parser.add_argument('--output', required=True, type=Path)
        parser.add_argument('--include-private', action='store_true')
        parser.add_argument('--group-id-file', type=Path)
        args = parser.parse_args(argv)
        since, until = timestamp(args.since), timestamp(args.until)
        if since is None or until is None:
            raise MeasurementError('timezone_aware_window_required')
        report = collect(args.data_dir, since, until, args.include_private, group_from_file(args.group_id_file))
        write_report(args.output, report, Path(__file__).resolve().parent.parent)
        print('{"ok":true}')
        return 0
    except MeasurementError as error:
        print(json.dumps({'ok': False, 'error': str(error)}), file=sys.stderr)
    except (OSError, ValueError, TypeError, KeyError, AttributeError, sqlite3.Error):
        print('{"ok":false,"error":"baseline_input_or_output_failed"}', file=sys.stderr)
    return 2


if __name__ == '__main__':
    sys.exit(main())
