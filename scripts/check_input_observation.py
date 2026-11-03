#!/usr/bin/env python3
"""One-shot observation-window check; no timer, model, config, or service changes."""

from datetime import datetime, timezone
from pathlib import Path
import json
import sqlite3
import sys

import runtime_baseline as baseline


DAY = 86400
MIN_DAYS = 3
MAX_DAYS = 7
MIN_CASUAL_TURNS = 40


def iso(value):
    return datetime.fromtimestamp(value, timezone.utc).isoformat()


def evaluate(data_dir, cutover, observation_start, now, group_scope):
    if not cutover <= observation_start < now or not group_scope:
        raise baseline.MeasurementError('invalid_observation_window_or_cohort')
    end = min(now, observation_start + MAX_DAYS * DAY)
    duration = end - observation_start
    after = baseline.collect(data_dir, observation_start, end, group_scope=group_scope)
    before = baseline.collect(data_dir, cutover - duration, cutover, group_scope=group_scope)
    count = after['casual_chat']['turns']
    elapsed = duration >= MIN_DAYS * DAY
    enough = count >= MIN_CASUAL_TURNS
    final = elapsed and enough or duration >= MAX_DAYS * DAY
    status = ('ready' if enough else 'deadline_insufficient') if final else 'waiting'
    return {
        'schema_version': 1,
        'decision': {
            'status': status, 'final': final,
            'minimum_days': MIN_DAYS, 'maximum_days': MAX_DAYS,
            'minimum_casual_proxy_turns': MIN_CASUAL_TURNS,
            'observed_casual_proxy_turns': count,
            'elapsed_days': duration / DAY, 'minimum_duration_reached': elapsed,
            'sample_threshold_reached': enough,
            'next_check_not_before': None if final else iso(min(
                observation_start + MAX_DAYS * DAY,
                max(observation_start + MIN_DAYS * DAY, end + DAY))),
            'note': 'ready means only the declared duration/sample threshold passed, not improved quality, adequate document samples, or complete telemetry. Stop scheduling checks after a final decision; preserve this exact report/window.',
        },
        'windows': {
            'cutover': iso(cutover), 'observation_start': iso(observation_start),
            'until_exclusive': iso(end), 'baseline_since': iso(cutover - duration),
            'baseline_until_exclusive': iso(cutover),
            'validation_excluded': {'since': iso(cutover), 'until_exclusive': iso(observation_start)},
            'group_cohort_selected': True,
        },
        'conditions': {
            'post_start_testing': 'not_verified; no intentional scenario tests after observation_start',
            'library_and_configuration': 'not_verified; keep model, tools, sticker library, persona and participation settings fixed and retain a private deployment manifest',
            'comparability': 'Same duration and local group, same collector and native-turn-start definition. Different task mixes are not a randomized A/B. Boundary turns may have partial records; coverage and completion counts remain visible.',
            'semantic_review': 'not_performed; relevance-miss candidates require separate authorized local review, never automatically relabel them as confirmed misses',
        },
        'baseline': before,
        'observation': after,
    }


def main(argv=None):
    try:
        parser = baseline.Parser(description=__doc__)
        parser.add_argument('--data-dir', required=True, type=Path)
        parser.add_argument('--group-id-file', required=True, type=Path)
        parser.add_argument('--cutover', required=True)
        parser.add_argument('--observation-start', required=True)
        parser.add_argument('--now', required=True)
        parser.add_argument('--output', required=True, type=Path)
        args = parser.parse_args(argv)
        moments = [baseline.timestamp(value) for value in (args.cutover, args.observation_start, args.now)]
        if any(value is None for value in moments):
            raise baseline.MeasurementError('timezone_aware_window_required')
        report = evaluate(args.data_dir, *moments, baseline.group_from_file(args.group_id_file))
        baseline.write_report(args.output, report, Path(__file__).resolve().parent.parent)
        print(json.dumps({'ok': True, 'status': report['decision']['status'],
                          'final': report['decision']['final']}))
        return 0
    except baseline.MeasurementError as error:
        print(json.dumps({'ok': False, 'error': str(error)}), file=sys.stderr)
    except (OSError, ValueError, TypeError, KeyError, AttributeError, sqlite3.Error):
        print('{"ok":false,"error":"observation_input_or_output_failed"}', file=sys.stderr)
    return 2


if __name__ == '__main__':
    sys.exit(main())
