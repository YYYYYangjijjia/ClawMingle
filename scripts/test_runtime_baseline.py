"""Synthetic-only offline tests for private aggregate runtime measurements."""

from contextlib import redirect_stderr, redirect_stdout
import io
import json
from pathlib import Path
import sqlite3
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import runtime_baseline as baseline
import input_observation as observation
import check_input_observation as checker


SINCE = '2026-10-30T00:00:00+00:00'
UNTIL = '2026-10-31T00:00:00+00:00'
AT = '2026-10-30T12:00:00+00:00'
SECRET = 'synthetic private chat never printed'


def record(kind, payload, when=AT):
    return {'type': kind, 'timestamp': when, 'payload': payload}


def event(kind, **values):
    return record('event_msg', {'type': kind, **values})


def prompt(seq=1, author='member', style='chat'):
    return {'current_request': {'id': 1, 'revision': 1, 'style': style,
                               'messages': [{'seq': seq, 'speaker': baseline.member_alias(author), 'text': SECRET}]},
            'group_context': []}


def usage(response='response-a', turn='turn-a', amount=100):
    return record('token_usage_record', {'turn_id': turn, 'response_id': response,
                  'usage': {'input_tokens': amount, 'cached_input_tokens': 80, 'output_tokens': 10},
                  'thread_token_usage': {'input_tokens': 999999}, 'turn_token_usage': {'input_tokens': 888888}})


def tool(action, ident=None, turn='turn-a', success=True):
    return event('item_completed', turn_id=turn, item={'id': ident or action, 'type': 'DynamicToolCall',
                 'tool': 'sticker_lookup', 'arguments': {'action': action, 'private_text': SECRET},
                 'status': 'completed' if success else 'failed', 'success': success})


def policy(turn='turn-a', revision=1, **values):
    return {'schema_version': 1, 'event': 'policy', 'at_ms': int(baseline.timestamp(AT) * 1000),
            'thread_key': observation.native_key('session-a'), 'turn_key': observation.native_key(turn),
            'source': 'turn', 'revision': revision, 'policy_version': 1, 'conditional': True,
            'documents_declared': True, 'documents_relevant': False, 'instructions': 'absent', **values}


def document_event(ident='status-a', turn='turn-a', **values):
    return {'schema_version': 1, 'event': 'document_tool', 'at_ms': int(baseline.timestamp(AT) * 1000) + 1,
            'thread_key': observation.native_key('session-a'), 'turn_key': observation.native_key(turn),
            'call_key': observation.native_key('session-a:' + ident), 'action': 'status',
            'policy_revision': 1, 'documents_relevant': False,
            'result': 'success', 'instructions_before': 'absent', 'instructions_returned': True, **values}


class RuntimeBaselineTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.data = self.root / 'bot-data'
        self.data.mkdir()
        self.sessions = self.data / 'runtime/codex/sessions'
        self.sessions.mkdir(parents=True)
        self.db = self.make_db(self.data / 'history/archive.sqlite')
        self.incoming(self.db)
        self.since, self.until = baseline.timestamp(SINCE), baseline.timestamp(UNTIL)

    def make_db(self, path):
        path.parent.mkdir(parents=True, exist_ok=True)
        db = sqlite3.connect(path)
        db.execute('CREATE TABLE incoming(scope TEXT,seq INTEGER,json TEXT,timestamp_ms INTEGER)')
        db.execute("CREATE TABLE bubbles(sent INTEGER,timestamp_ms INTEGER,json TEXT,scope TEXT DEFAULT 'group-a')")
        db.commit()
        db.close()
        return path

    def incoming(self, path, scope='group-a', seq=1, author='member', image=False, action='silent', when=AT):
        data = {'seq': seq, 'message': {'author_id': author, 'timestamp_ms': int(baseline.timestamp(when)*1000),
                'text': '' if image else SECRET, 'images': [{}] if image else [], 'quotes': [], 'voices': []},
                'decision': {'source': 'jev', 'action': action}}
        with sqlite3.connect(path) as db:
            db.execute('INSERT INTO incoming VALUES(?,?,?,?)', (scope, seq, json.dumps(data), data['message']['timestamp_ms']))

    def rollout(self, extras=(), name='rollout-a.jsonl', originator='clawmingle', style='chat'):
        records = [record('session_meta', {'id': 'session-a', 'originator': originator}),
                   event('task_started', turn_id='turn-a', root_turn_id='turn-a'),
                   record('response_item', {'type': 'message', 'role': 'user',
                           'content': [{'type': 'input_text', 'text': 'Host instruction\n'+json.dumps(prompt(style=style))}]}),
                   *extras, event('task_complete', turn_id='turn-a')]
        path = self.sessions / name
        path.write_text(''.join(json.dumps(value)+'\n' for value in records))
        return path

    def collect(self, private=False):
        return baseline.collect(self.data, self.since, self.until, private)

    def observations(self, events):
        path = self.data / 'runtime/input-observation.jsonl'
        path.write_text(''.join(json.dumps(event) + '\n' for event in events))
        return path

    def test_per_response_dedup_never_sums_cumulative_notifications(self):
        cumulative = event('token_count', info={'total_token_usage': {'input_tokens': 999999}})
        path = self.rollout([usage(), usage(), usage('response-b', amount=200), cumulative, cumulative])
        (self.sessions / 'rollout-copy.jsonl').write_bytes(path.read_bytes())
        report = self.collect()
        stats = report['casual_chat']
        self.assertEqual(stats['turns'], 1)
        self.assertEqual(stats['tokens_per_observed_turn']['input_tokens']['sum'], 300)
        self.assertEqual(stats['tokens_per_observed_turn']['cached_input_tokens']['sum'], 160)
        self.assertEqual(stats['model_roundtrips_per_observed_turn']['sum'], 2)
        self.assertGreater(report['coverage']['duplicate_response_records'], 0)
        self.assertNotIn(SECRET, json.dumps(report))
        self.assertNotIn('session-a', json.dumps(report))

    def test_response_and_first_recorded_response_are_not_turn_sums(self):
        earlier = usage('first', amount=100)
        earlier['timestamp'] = '2026-10-30T12:00:01Z'
        later = usage('second', amount=200)
        later['timestamp'] = '2026-10-30T12:00:02Z'
        # Out-of-order records still use the first recorded timestamp, not the
        # lowest usage value or cumulative counters.
        self.rollout([later, earlier, later])
        stats = self.collect()['casual_chat']
        self.assertEqual(stats['tokens_per_observed_turn']['input_tokens']['median'], 300)
        self.assertEqual(stats['tokens_per_recorded_response']['input_tokens']['median'], 150)
        self.assertEqual(stats['tokens_per_recorded_response']['input_tokens']['samples'], 2)
        self.assertEqual(stats['tokens_first_recorded_response_per_turn']['input_tokens']['median'], 100)
        self.assertEqual(stats['tokens_per_recorded_response']['cached_input_tokens']['sum'], 160)
        self.assertEqual(stats['tokens_per_recorded_response']['output_tokens']['sum'], 20)

    def test_successful_send_funnel_requires_success_and_order(self):
        for calls, expected in (([tool('send'), tool('search')], 0),
                                ([tool('search'), tool('send', success=False)], 0),
                                ([tool('search'), tool('send'), tool('send')], 1)):
            with self.subTest(expected=expected, success=calls[-1]['payload']['item']['success']):
                self.rollout(calls)
                stats = self.collect()['casual_chat']
                self.assertEqual(stats['search_to_send_observed_turn_ratio'], 1)
                self.assertEqual(stats['search_to_later_successful_send_turn_ratio'], expected)
                self.assertEqual(stats['search_turns_with_later_successful_send'], expected)
                self.assertEqual(self.collect()['sticker_delivery']['sent_in_window'], 0)

    def test_long_task_signal_is_top_level_and_missing_is_explicit(self):
        self.rollout([usage()])
        report = self.collect()
        self.assertEqual(report['casual_chat']['turns'], 1)
        self.assertEqual(report['coverage']['casual_turns_without_long_task_signal'], 1)
        for enabled in (True, False):
            content = prompt()
            content['task_interaction'] = {'long_task_selected': enabled}
            self.rollout([record('response_item', {'type': 'message', 'role': 'user',
                          'content': [{'text': json.dumps(content)}]}), usage()])
            report = self.collect()
            self.assertEqual(report['chat']['turns'], 1)
            self.assertEqual(report['casual_chat']['turns'], int(not enabled))
            self.assertNotIn('casual_turns_without_long_task_signal', report['coverage'])
            if enabled:
                self.assertEqual(report['coverage']['chat_style_long_task_turns_excluded'], 1)

    def test_missing_usage_and_denominators_are_unknown_not_zero(self):
        self.rollout([event('token_count', info={'total_token_usage': {'input_tokens': 50}})])
        stats = self.collect()['casual_chat']
        self.assertIsNone(stats['tokens_per_observed_turn']['input_tokens']['sum'])
        self.assertIsNone(stats['model_roundtrips_per_observed_turn']['median'])
        self.assertIsNone(stats['tokens_per_recorded_response']['input_tokens']['sum'])
        self.assertIsNone(stats['tokens_first_recorded_response_per_turn']['input_tokens']['median'])
        self.assertIsNone(stats['search_to_later_successful_send_turn_ratio'])
        self.assertIsNone(stats['search_to_send_observed_turn_ratio'])
        self.assertEqual(stats['usage_coverage']['turns_without_per_response_usage'], 1)

    def test_conflicting_response_usage_is_excluded(self):
        self.rollout([usage(), usage(amount=101)])
        stats = self.collect()['casual_chat']
        self.assertEqual(stats['usage_coverage']['turns_with_conflicting_usage_excluded'], 1)
        self.assertIsNone(stats['tokens_per_observed_turn']['input_tokens']['sum'])

    def test_ambiguous_scope_collision_is_not_assigned(self):
        self.incoming(self.db, scope='group-b')
        self.rollout([usage()])
        report = self.collect()
        self.assertEqual(report['chat']['turns'], 0)
        self.assertEqual(report['coverage']['scope_ambiguous_turns'], 1)
        self.assertIsNone(report['unmatched_bot_turns']['metrics'])

    def test_original_timestamp_resolves_same_author_seq_without_crossing_scope(self):
        self.incoming(self.db, scope='group-b', when='2026-10-30T13:00:00Z')
        content = prompt()
        content['current_request']['messages'][0]['metadata'] = {'timestamp': {'local': AT}}
        self.rollout([record('response_item', {'type': 'message', 'role': 'user',
                      'content': [{'text': json.dumps(content)}]}), usage()])
        self.assertEqual(self.collect()['chat']['turns'], 1)

    def test_private_identity_guard_and_opt_in(self):
        private = self.make_db(self.data / 'private/history/archive.sqlite')
        self.incoming(private)
        self.rollout([usage()])
        self.assertEqual(self.collect()['chat']['turns'], 0)
        with sqlite3.connect(self.db) as db:
            db.execute('DELETE FROM incoming')
        report = self.collect()
        self.assertEqual(report['coverage']['private_turns_excluded'], 1)
        self.assertEqual(report['history_coverage'].get('incoming_in_window', 0), 0)
        self.assertEqual(self.collect(private=True)['chat']['turns'], 1)

    def test_subagents_are_separate_and_non_bot_files_excluded(self):
        self.rollout([usage(), event('task_started', turn_id='turn-child', root_turn_id='turn-a'),
                      usage('response-child', turn='turn-child', amount=250),
                      event('task_complete', turn_id='turn-child')])
        self.rollout([usage('other-response')], name='rollout-other.jsonl', originator='other')
        report = self.collect()
        self.assertEqual(report['chat']['tokens_per_observed_turn']['input_tokens']['sum'], 100)
        self.assertEqual(report['subagents_of_selected_chat']['tokens_per_observed_turn']['input_tokens']['sum'], 250)
        self.assertEqual(report['coverage']['non_bot_rollout_files_excluded'], 1)

    def test_time_window_and_chat_proxy(self):
        self.rollout([usage()], style='answer')
        self.assertEqual(self.collect()['chat']['turns'], 1)
        self.assertEqual(self.collect()['casual_chat']['turns'], 0)
        report = baseline.collect(self.data, baseline.timestamp('2026-10-30T13:00:00Z'), self.until)
        self.assertEqual(report['chat']['turns'], 0)
        self.assertIsNone(baseline.timestamp('2026-10-30T12:00:00'))

    def test_tool_events_dedup_and_send_does_not_mean_delivery(self):
        self.rollout([usage(), tool('search'), tool('search'), tool('preview'), tool('sample'),
                      tool('send', success=False), record('response_item', {'type': 'custom_tool_call',
                      'name': 'exec', 'call_id': 'opaque', 'input': 'raise Exception("'+SECRET+'")'})])
        stats = self.collect()['casual_chat']
        self.assertEqual(stats['sticker_lookup_actions']['search'], 1)
        self.assertEqual(stats['sticker_lookup_actions']['send'], 1)
        self.assertEqual(stats['sticker_lookup_successful_actions']['send'], 0)
        self.assertEqual(stats['sticker_lookup_observed_turn_ratio'], 1)
        self.assertEqual(stats['search_to_send_observed_turn_ratio'], 1)
        self.assertEqual(self.collect()['sticker_delivery']['sent_in_window'], 0)

    def test_sent_unknown_delivery_and_image_silence_are_distinct(self):
        now = int(baseline.timestamp(AT)*1000)
        with sqlite3.connect(self.db) as db:
            for state, at in [('sent', now), ('unknown', now), ('unknown', None), ('sent', now-86400000)]:
                bubble = {'status': state, 'sent_at_ms': at if state == 'sent' else None,
                          'image': {'sticker': {'id': SECRET, 'attempted_at_ms': at}}}
                db.execute('INSERT INTO bubbles(sent,timestamp_ms,json) VALUES(?,?,?)', (int(state=='sent'), at, json.dumps(bubble)))
        self.incoming(self.db, seq=2, image=True)
        self.incoming(self.db, seq=3, image=True, action='new_request')
        report = self.collect()
        self.assertEqual(report['sticker_delivery']['sent_in_window'], 1)
        self.assertEqual(report['sticker_delivery']['unknown_in_window'], 1)
        self.assertEqual(report['sticker_delivery']['unknown_missing_timestamp'], 1)
        self.assertEqual(report['jev_image_only']['silent_ratio'], 0.5)

    def test_inventory_labels_are_whitelisted_and_current(self):
        path = self.data / 'stickers/catalogue.json'
        path.parent.mkdir()
        path.write_text(json.dumps({'catalogue': {'assets': [
            {'name': SECRET, 'enabled': True, 'metadata_status': 'ready',
             'styles': ['cute', SECRET, 'cute'], 'emotions': ['happy']},
            {'enabled': False, 'metadata_status': 'ready'}, {'enabled': True, 'metadata_status': 'pending'}]}}))
        inv = self.collect()['sticker_inventory']
        self.assertEqual(inv['assets'], 3)
        self.assertEqual(inv['ready_enabled'], 1)
        self.assertEqual(inv['styles']['cute'], 1)
        self.assertEqual(inv['styles']['other'], 1)
        self.assertNotIn(SECRET, json.dumps(inv))

    def test_errors_never_echo_raw_data_paths_or_arguments(self):
        self.rollout()
        (self.data / 'history/archive.sqlite').write_text(SECRET)
        err, out = io.StringIO(), io.StringIO()
        with redirect_stderr(err), redirect_stdout(out):
            code = baseline.main(['--data-dir', str(self.data), '--since', SINCE, '--until', UNTIL,
                                  '--output', str(self.root / '.local/report.json')])
        self.assertEqual(code, 2)
        self.assertNotIn(SECRET, err.getvalue())
        self.assertNotIn(str(self.root), err.getvalue())
        with redirect_stderr(err):
            self.assertEqual(baseline.main([SECRET]), 2)
        self.assertNotIn(SECRET, err.getvalue())

    def test_read_only_and_output_must_be_ignored_new_local_file(self):
        before = self.db.read_bytes()
        self.collect()
        self.assertEqual(self.db.read_bytes(), before)
        with baseline.readonly_database(self.db) as db:
            with self.assertRaises(sqlite3.OperationalError):
                db.execute('DELETE FROM incoming')
        repo = self.root / 'repo'
        repo.mkdir()
        subprocess.run(['git', 'init', '-q', str(repo)], check=True)
        (repo / '.gitignore').write_text('/.local/\n')
        output = repo / '.local/report.json'
        baseline.write_report(output, {'number': 1}, repo)
        self.assertEqual(stat.S_IMODE(output.stat().st_mode), 0o600)
        with self.assertRaises(FileExistsError):
            baseline.write_report(output, {}, repo)
        with self.assertRaises(baseline.MeasurementError):
            baseline.write_report(repo / 'report.json', {}, repo)
        with self.assertRaises(baseline.MeasurementError):
            baseline.collect(Path('.codex'), self.since, self.until)
        (repo / '.local/escape').symlink_to(self.root, target_is_directory=True)
        with self.assertRaises(baseline.MeasurementError):
            baseline.write_report(repo / '.local/escape/report.json', {}, repo)

    def test_untrusted_nested_prompt_and_malformed_rows_are_not_executed(self):
        self.rollout([record('response_item', {'type': 'message', 'role': 'assistant',
                      'content': [{'text': json.dumps(prompt(seq=999))}]})])
        with (self.sessions / 'rollout-a.jsonl').open('a') as handle:
            handle.write(SECRET+'\n')
        report = self.collect()
        self.assertEqual(report['chat']['turns'], 1)
        self.assertEqual(report['coverage']['invalid_rollout_records'], 1)
        self.assertEqual(list(baseline.projections_from_text(json.dumps({'text': json.dumps(prompt())}))), [])

    def test_document_actions_and_missing_observations_are_explicit(self):
        first = tool('status')
        first['payload']['item']['tool'] = 'group_documents'
        second = tool('read', success=False)
        second['payload']['item']['tool'] = 'group_documents'
        self.rollout([first, first, second])
        report = self.collect()
        self.assertEqual(report['chat']['group_documents_actions']['status'], 1)
        self.assertEqual(report['chat']['group_documents_successful_actions']['status'], 1)
        self.assertEqual(report['chat']['group_documents_successful_actions']['read'], 0)
        self.assertEqual(report['chat']['group_documents_failed_actions']['read'], 1)
        observed = report['input_observation']['chat']
        self.assertFalse(observed['available'])
        self.assertIsNone(observed['metrics']['first_successful_supplement_turns'])
        self.assertEqual(observed['coverage']['status_calls_missing_observation_lower_bound'], 1)

    def test_document_supplements_dedup_and_unknown_are_not_semantic_misses(self):
        self.rollout([usage()])
        base = int(baseline.timestamp(AT) * 1000)
        supplied = document_event('b', at_ms=base+2)
        self.observations([policy(), policy(),
                           document_event('a', at_ms=base+1, result='failure', instructions_returned=False),
                           supplied, supplied,
                           document_event('c', at_ms=base+3, instructions_before='present'),
                           document_event('d', at_ms=base+4, instructions_before='unknown')])
        report = self.collect()
        metrics = report['input_observation']['chat']['metrics']
        self.assertEqual(metrics['status_calls'], 4)
        self.assertEqual(metrics['status_failure'], 1)
        self.assertEqual(metrics['status_instructions_unknown'], 1)
        self.assertEqual(metrics['repeated_status_calls'], 3)
        self.assertEqual(metrics['first_successful_supplement_turns'], 1)
        self.assertEqual(metrics['relevance_miss_candidate_turns'], 1)
        self.assertEqual(metrics['initial_absent_supplement_turn_ratio'], 1)
        self.assertEqual(report['input_observation']['coverage']['duplicate_events'], 2)
        self.assertIsNone(report['input_observation']['chat']['semantic_review']['confirmed_misses'])
        for private in (SECRET, 'group-a', 'session-a', observation.native_key('session-a')):
            self.assertNotIn(private, json.dumps(report))

    def test_normal_status_retained_and_acknowledged_steer_are_not_supplements(self):
        self.rollout([usage()])
        self.observations([policy(instructions='retained', documents_relevant=True),
                           policy(revision=2, source='steer', instructions='new', documents_relevant=True),
                           document_event(instructions_before='present')])
        metrics = self.collect()['input_observation']['chat']['metrics']
        self.assertEqual(metrics['status_instructions_present'], 1)
        self.assertEqual(metrics['first_successful_supplement_turns'], 0)
        self.assertEqual(metrics['initial_instructions_absent_turns'], 0)

    def test_conflicting_events_and_unjoined_children_never_inherit_rules(self):
        self.rollout([usage(), event('task_started', turn_id='child', root_turn_id='turn-a'),
                      usage('child-response', turn='child')])
        self.observations([policy(), document_event(), document_event(action='read'),
                           document_event('child-call', turn='child', instructions_before='unknown'),
                           document_event('orphan', turn='missing')])
        report = self.collect()['input_observation']
        self.assertEqual(report['coverage']['conflicting_events'], 1)
        self.assertEqual(report['coverage']['events_without_rollout_turn'], 1)
        self.assertEqual(report['chat']['metrics']['status_calls'], 0)
        child = report['subagents_of_selected_chat']
        self.assertEqual(child['metrics']['status_calls'], 1)
        self.assertEqual(child['metrics']['status_instructions_unknown'], 1)
        self.assertEqual(child['metrics']['relevance_miss_candidate_turns'], 0)
        self.assertEqual(child['coverage']['turns_without_policy'], 1)

    def test_invalid_observer_records_are_bounded_and_never_exported(self):
        self.rollout()
        path = self.observations([policy(extra_private=SECRET), document_event(action=SECRET),
                                  policy(schema_version=100)])
        with path.open('a') as handle:
            handle.write('x' * (observation.MAX_LINE_BYTES + 5) + '\n' + SECRET + '\n')
        report = self.collect()
        self.assertEqual(report['input_observation']['coverage']['invalid_events'], 3)
        self.assertEqual(report['input_observation']['coverage']['oversized_events'], 1)
        self.assertNotIn(SECRET, json.dumps(report))

    def test_sanitized_other_document_action_is_counted_without_raw_action(self):
        self.rollout()
        self.observations([policy(), document_event(action='other', result='failure',
                           instructions_returned=False, raw_action=SECRET)])
        report = self.collect()
        self.assertNotIn('invalid_events', report['input_observation']['coverage'])
        metrics = report['input_observation']['chat']['metrics']
        self.assertEqual(metrics['document_tool_calls'], 1)
        self.assertEqual(metrics['status_calls'], 0)
        self.assertNotIn(SECRET, json.dumps(report))

    def test_observer_boolean_and_integer_fields_are_not_coerced(self):
        self.rollout()
        invalid = [policy(schema_version=True), policy(schema_version=1.0),
                   policy(policy_version=True), policy(policy_version=1.0),
                   policy(revision=True), policy(at_ms=True), policy(conditional=1),
                   policy(documents_declared=1), policy(documents_relevant=0),
                   document_event(policy_revision=True), document_event(documents_relevant=1),
                   document_event(instructions_returned=1)]
        self.observations(invalid)
        report = self.collect()['input_observation']
        self.assertEqual(report['coverage']['invalid_events'], len(invalid))
        self.assertEqual(report['chat']['coverage']['turns_with_policy'], 0)
        self.assertEqual(report['chat']['metrics']['document_tool_calls'], 0)

    def test_group_cohort_filters_metrics_without_weakening_identity_guard(self):
        self.incoming(self.db, scope='group-b', seq=2, author='other', image=True)
        self.rollout([usage()])
        path = self.sessions / 'rollout-other.jsonl'
        records = [record('session_meta', {'id': 'session-b', 'originator': 'clawmingle'}),
                   event('task_started', turn_id='turn-b'),
                   record('response_item', {'type': 'message', 'role': 'user',
                           'content': [{'text': json.dumps(prompt(2, 'other'))}]}),
                   usage('second', turn='turn-b')]
        path.write_text(''.join(json.dumps(value)+'\n' for value in records))
        now = int(baseline.timestamp(AT) * 1000)
        with sqlite3.connect(self.db) as db:
            for scope in ('group-a', 'group-b'):
                bubble = {'status': 'sent', 'sent_at_ms': now, 'image': {'sticker': {'id': SECRET}}}
                db.execute('INSERT INTO bubbles VALUES(?,?,?,?)', (1, now, json.dumps(bubble), scope))
        report = baseline.collect(self.data, self.since, self.until, group_scope='group-a')
        self.assertEqual(report['chat']['turns'], 1)
        self.assertEqual(report['coverage']['outside_group_cohort_turns'], 1)
        self.assertEqual(report['sticker_delivery']['sent_in_window'], 1)
        self.assertEqual(report['jev_image_only']['image_only_messages'], 0)
        self.assertNotIn('group-a', json.dumps(report))
        self.incoming(self.db, scope='group-b')
        report = baseline.collect(self.data, self.since, self.until, group_scope='group-a')
        self.assertEqual(report['chat']['turns'], 0)
        self.assertEqual(report['coverage']['scope_ambiguous_turns'], 1)

    def test_private_cohort_file_and_real_window_validation_exclusion(self):
        self.rollout([usage()])
        path = self.root / 'cohort'
        path.write_text('group-a\n')
        self.assertEqual(baseline.group_from_file(path), 'group-a')
        report = checker.evaluate(self.data, self.since - 3600, self.since,
                                  self.until, baseline.group_from_file(path))
        self.assertEqual(report['decision']['status'], 'waiting')
        self.assertEqual(report['observation']['chat']['turns'], 1)
        self.assertEqual(report['baseline']['chat']['turns'], 0)
        self.assertEqual(report['windows']['baseline_until_exclusive'], checker.iso(self.since - 3600))
        self.assertNotIn('group-a', json.dumps(report))
        path.write_text('group-a\ngroup-b')
        with self.assertRaises(baseline.MeasurementError):
            baseline.group_from_file(path)

    def test_tool_completion_after_steer_keeps_invocation_policy_revision(self):
        self.rollout()
        base = int(baseline.timestamp(AT) * 1000)
        self.observations([policy(), policy(revision=2, source='steer', at_ms=base+1,
                           documents_relevant=True, instructions='new'),
                           document_event(at_ms=base+2, policy_revision=1, documents_relevant=False)])
        metrics = self.collect()['input_observation']['chat']['metrics']
        self.assertEqual(metrics['relevance_miss_candidate_turns'], 1)

    def test_batch_is_separate_from_casual_threshold_and_has_no_document_denominator(self):
        self.incoming(self.db, seq=2)
        content = {'requests': [{'id': 1, 'revision': 1, 'source_seqs': [1]},
                                {'id': 2, 'revision': 1, 'source_seqs': [2]}],
                   'current_request': {'messages': [prompt(seq)['current_request']['messages'][0]
                                                    for seq in (1, 2)]}, 'group_context': []}
        records = [record('session_meta', {'id': 'session-a', 'originator': 'clawmingle'}),
                   event('task_started', turn_id='turn-a'),
                   record('response_item', {'type': 'message', 'role': 'user',
                           'content': [{'text': json.dumps(content)}]}), usage()]
        (self.sessions / 'rollout-a.jsonl').write_text(''.join(json.dumps(value)+'\n' for value in records))
        self.observations([policy(documents_declared=False, instructions='unknown')])
        report = baseline.collect(self.data, self.since, self.until, group_scope='group-a')
        self.assertEqual(report['batch_chat']['turns'], 1)
        self.assertEqual(report['casual_chat']['turns'], 0)
        self.assertEqual(report['chat']['turns'], 0)
        self.assertEqual(report['input_observation']['batch_chat']['metrics']['conditional_document_declared_turns'], 0)
        self.assertEqual(report['batch_chat']['tokens_per_observed_turn']['input_tokens']['sum'], 100)
        content['requests'][1]['source_seqs'] = [999]
        self.assertEqual(list(baseline.projections_from_text(json.dumps(content))), [])


class ObservationWindowTests(unittest.TestCase):
    def check(self, days, turns):
        def collect(data, since, until, **kwargs):
            return {'casual_chat': {'turns': turns}, 'window': {'since': since, 'until': until}}
        with patch.object(baseline, 'collect', side_effect=collect) as call:
            result = checker.evaluate(Path('/synthetic-bot'), 1000, 2000, 2000 + days * checker.DAY, 'synthetic-group')
        return result, call

    def test_minimum_duration_and_sample_threshold(self):
        for days, turns, status in ((2, 100, 'waiting'), (3, 39, 'waiting'), (3, 40, 'ready'),
                                     (5, 40, 'ready'), (7, 39, 'deadline_insufficient'), (9, 39, 'deadline_insufficient')):
            with self.subTest(days=days, turns=turns):
                result, call = self.check(days, turns)
                self.assertEqual(result['decision']['status'], status)
                duration = min(days, 7) * checker.DAY
                self.assertEqual(call.call_args_list[0].args[1:], (2000, 2000 + duration))
                self.assertEqual(call.call_args_list[1].args[1:], (1000 - duration, 1000))
                self.assertEqual(result['decision']['final'], status != 'waiting')

    def test_invalid_window_and_private_arguments_are_redacted(self):
        with self.assertRaises(baseline.MeasurementError):
            checker.evaluate(Path('/synthetic'), 3000, 2000, 4000, 'synthetic')
        err, out = io.StringIO(), io.StringIO()
        with redirect_stderr(err), redirect_stdout(out):
            self.assertEqual(checker.main([SECRET]), 2)
        self.assertNotIn(SECRET, err.getvalue() + out.getvalue())


if __name__ == '__main__':
    unittest.main()
