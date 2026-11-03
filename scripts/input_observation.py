"""Read anonymous host observations; never infer semantic misses from tool use.

This module only handles fixed enums and hashed native IDs. It does not read chat
text, run models, or grant tool access. All public results are aggregate counts.
"""

from collections import Counter, defaultdict
from dataclasses import dataclass, field
import hashlib
import json


MAX_LINE_BYTES = 16384


def native_key(value):
    return hashlib.sha1(value.encode('utf-8')).hexdigest()


def digest(value):
    return isinstance(value, str) and len(value) == 40 and all(c in '0123456789abcdef' for c in value)


def natural(value):
    return isinstance(value, int) and not isinstance(value, bool) and value >= 0


@dataclass
class Observations:
    available: bool = False
    policies: dict = field(default_factory=dict)
    tools: dict = field(default_factory=dict)
    conflicts: set = field(default_factory=set)
    coverage: Counter = field(default_factory=Counter)

    def insert(self, event):
        if event['event'] == 'policy':
            key = ('policy', event['thread_key'], event['turn_key'], event['source'], event['revision'])
            target = self.policies
        else:
            key = ('document_tool', event['thread_key'], event['call_key'])
            target = self.tools
        previous = target.get(key)
        if previous is not None:
            # Transport copies may have a different envelope time. Keep earliest
            # time, but conflicting facts never win by file order.
            facts = {name: value for name, value in event.items() if name != 'at_ms'}
            old = {name: value for name, value in previous.items() if name != 'at_ms'}
            if facts != old:
                self.conflicts.add(key)
                self.coverage['conflicting_events'] += 1
            else:
                self.coverage['duplicate_events'] += 1
                previous['at_ms'] = min(previous['at_ms'], event['at_ms'])
        else:
            target[key] = event

    def associate(self, turns):
        known = {(native_key(thread), native_key(turn)) for thread, turn in turns}
        self.coverage['events_without_rollout_turn'] = sum(
            (event['thread_key'], event['turn_key']) not in known
            for target in (self.policies, self.tools) for key, event in target.items()
            if key not in self.conflicts)

    def measure(self, turns):
        identities = {(native_key(turn.identity[0]), native_key(turn.identity[1]))
                      for turn in turns if turn.identity is not None}
        policies, calls = defaultdict(list), defaultdict(list)
        for target, grouped in ((self.policies, policies), (self.tools, calls)):
            for key, event in target.items():
                identity = (event['thread_key'], event['turn_key'])
                if key not in self.conflicts and identity in identities:
                    grouped[identity].append(event)
        counts = Counter()
        conditional, absent, supplemented, candidates = set(), set(), set(), set()
        for identity in identities:
            rules = sorted(policies[identity], key=lambda event: (event['at_ms'], event['revision']))
            initial = next((event for event in rules if event['source'] == 'turn'), None)
            if initial is not None and initial['conditional'] and initial['documents_declared']:
                conditional.add(identity)
                if initial['instructions'] == 'absent':
                    absent.add(identity)
            statuses = sorted((event for event in calls[identity] if event['action'] == 'status'),
                              key=lambda event: (event['at_ms'], event['call_key']))
            counts['document_tool_calls'] += len(calls[identity])
            counts['status_calls'] += len(statuses)
            counts['turns_with_status'] += bool(statuses)
            counts['repeated_status_calls'] += max(0, len(statuses) - 1)
            first_supplement = False
            for event in statuses:
                counts['status_' + event['result']] += 1
                before = event['instructions_before']
                counts['status_instructions_' + before] += 1
                delivered = event['result'] == 'success' and event['instructions_returned']
                if before == 'absent' and delivered and not first_supplement:
                    first_supplement = True
                    supplemented.add(identity)
                    # A steer may be acknowledged while the tool is running.
                    # Use the revision captured BEFORE execution, never completion time.
                    applicable = [rule for rule in rules if rule['revision'] == event['policy_revision']]
                    rule = applicable[-1] if applicable else None
                    if (rule is not None and rule['conditional'] and rule['documents_declared']
                            and not rule['documents_relevant'] and event['documents_relevant'] is False):
                        candidates.add(identity)
                    elif rule is None or rule['documents_relevant'] != event['documents_relevant']:
                        counts['supplements_without_matching_policy'] += 1
                if event['instructions_returned']:
                    counts['status_returning_instructions'] += 1
        raw_status = sum(sum(tool == 'group_documents' and action == 'status'
                             for tool, action, _ in turn.tools.values())
                         for turn in turns if not turn.conflicted_tools)
        metrics = {name: counts[name] for name in (
            'document_tool_calls', 'status_calls', 'turns_with_status', 'repeated_status_calls',
            'status_success', 'status_failure', 'status_unknown', 'status_instructions_present',
            'status_instructions_absent', 'status_instructions_unknown', 'status_returning_instructions',
            'supplements_without_matching_policy')}
        metrics.update({
            'first_successful_supplement_turns': len(supplemented),
            'relevance_miss_candidate_turns': len(candidates),
            'conditional_document_declared_turns': len(conditional),
            'initial_instructions_absent_turns': len(absent),
            'initial_absent_turns_with_supplement': len(absent & supplemented),
            'initial_absent_supplement_turn_ratio': len(absent & supplemented) / len(absent) if absent else None,
        })
        if not self.available:
            metrics = dict.fromkeys(metrics)
        return {
            'available': self.available,
            'definition': 'First successful status returning full instructions while the host reports them absent, once per native turn. Relevance-miss candidates require the policy revision captured before tool execution to be conditional, document-enabled and relevance=false. Neither is a semantic false-negative rate. Repeated status counts overlap the instruction-state categories. Returned instructions prove provision, not model consumption.',
            'metrics': metrics,
            'semantic_review': {'status': 'not_performed', 'confirmed_misses': None,
                                'normal_status_queries': None, 'insufficient_evidence': None},
            'coverage': {
                'selected_turns': len(turns),
                'turns_with_policy': sum(bool(values) for values in policies.values()),
                'turns_without_policy': sum(not policies[identity] for identity in identities),
                'turns_with_document_observations': sum(bool(values) for values in calls.values()),
                'rollout_status_calls': raw_status,
                'status_calls_missing_observation_lower_bound': max(0, raw_status - counts['status_calls']),
                'note': 'Rollout and host calls are separate evidence, never summed. Without a shared call key their count difference is only a lower bound on missing observations. Missing policy and conflicting events do not imply absence of instructions.',
            },
        }


def read(path, until, document_actions):
    result = Observations(available=path.is_file())
    if not result.available:
        result.coverage['missing_observation_file'] += 1
        return result
    with path.open('rb') as handle:
        while raw := handle.readline(MAX_LINE_BYTES + 1):
            if len(raw) > MAX_LINE_BYTES:
                result.coverage['oversized_events'] += 1
                while raw and not raw.endswith(b'\n'):
                    raw = handle.readline(MAX_LINE_BYTES + 1)
                continue
            try:
                value = json.loads(raw)
                if (not isinstance(value, dict) or not natural(value.get('schema_version'))
                        or value['schema_version'] != 1):
                    raise ValueError
                if not natural(value.get('at_ms')) or not all(digest(value.get(key)) for key in ('thread_key', 'turn_key')):
                    raise ValueError
                if value['at_ms'] / 1000 >= until:
                    continue
                common = ('schema_version', 'event', 'at_ms', 'thread_key', 'turn_key')
                if value.get('event') == 'policy':
                    extra = ('source', 'revision', 'policy_version', 'conditional', 'documents_declared',
                             'documents_relevant', 'instructions')
                    if (value.get('source') not in ('turn', 'steer') or not natural(value.get('revision'))
                            or not natural(value.get('policy_version')) or value['policy_version'] != 1
                            or value.get('instructions') not in ('new', 'retained', 'absent', 'unknown')
                            or not all(isinstance(value.get(key), bool) for key in
                                       ('conditional', 'documents_declared', 'documents_relevant'))):
                        raise ValueError
                elif value.get('event') == 'document_tool':
                    extra = ('call_key', 'action', 'result', 'instructions_before', 'instructions_returned',
                             'policy_revision', 'documents_relevant')
                    if (not digest(value.get('call_key')) or value.get('action') not in (*document_actions, 'other')
                            or value.get('result') not in ('success', 'failure', 'unknown')
                            or value.get('instructions_before') not in ('present', 'absent', 'unknown')
                            or not isinstance(value.get('instructions_returned'), bool)
                            or not (value.get('policy_revision') is None or natural(value['policy_revision']))
                            or not (value.get('documents_relevant') is None or isinstance(value['documents_relevant'], bool))):
                        raise ValueError
                else:
                    raise ValueError
                # No unexpected fields (even malicious text) survive the reader.
                result.insert({key: value[key] for key in (*common, *extra)})
                result.coverage['valid_events_read'] += 1
            except (ValueError, TypeError, KeyError, UnicodeError):
                result.coverage['invalid_events'] += 1
    return result
