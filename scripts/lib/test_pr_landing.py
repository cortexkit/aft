#!/usr/bin/env python3
"""Real scratch Git refs and a stateful fake gh exercise PR/release lifecycle."""

from __future__ import annotations

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest
from unittest import mock

import merge_pr_gates

ROOT = Path(__file__).resolve().parents[2]
OWNER = "94532+ualtinok@users.noreply.github.com"
COAUTHOR = "Co-authored-by: alfonso-aft <289616620+alfonso-aft@users.noreply.github.com>"
CARGO_RELEASE_FIXTURES = {"aft": "agent-file-tools", "aft-tokenizer": "aft-tokenizer"}

FAKE_GH = r'''
import datetime, io, json, os, pathlib, re, subprocess, sys, urllib.parse, zipfile
a = sys.argv[1:]
p = pathlib.Path(os.environ['PR_TEST_STATE'])
s = json.loads(p.read_text())
repo = s.get('repo', 'example/repo')
with p.with_suffix('.calls').open('a') as f:
    f.write(json.dumps({'args': a, 'bypass': os.environ.get('GH_SHIM_BYPASS', '')}) + '\n')
def persist(): p.write_text(json.dumps(s))
def g(*args): return subprocess.check_output(['git', *args], text=True).strip()
def head():
    r = subprocess.run(['git', '--git-dir', s['origin'], 'rev-parse', 'refs/heads/' + s['branch']], text=True, capture_output=True)
    return r.stdout.strip() if r.returncode == 0 else g('rev-parse', 'HEAD')
def answer(v, exit_code=0):
    data = json.dumps(v)
    if '--jq' in a:
        print(subprocess.check_output(['jq', '-r', a[a.index('--jq')+1]], input=data, text=True).strip())
    else: print(data)
    sys.exit(exit_code)
def now(): return datetime.datetime.now(datetime.timezone.utc).isoformat()
def commits():
    oids = g('rev-list', '--reverse', s.get('pr_base', 'main')+'..'+head()).splitlines()
    return [{'sha': oid, 'commit': {'message': g('show', '-s', '--format=%B', oid)}} for oid in oids]
def pr():
    return {'number': 7, 'state': 'closed' if s.get('merged') else 'open',
            'draft': s.get('draft', False),
            'merged_at': now() if s.get('merged') else None, 'merge_commit_sha': s.get('merge_oid'),
            'head': {'sha': head(), 'ref': s['branch'], 'label': s.get('head_label', 'example:'+s['branch']),
                     'repo': {'full_name': s.get('source_repo', repo)}},
            'base': {'ref': s.get('pr_base', 'main'), 'repo': {'full_name': repo}}}
if s.get('release_pr_unreadable'):
    raise SystemExit('HTTP 503: GitHub unavailable')
if a == ['--status']:
    image = s.get('status_image', str(pathlib.Path(sys.argv[0]).resolve()))
    if s.get('wrong_gh_image'): image = '/untrusted/gh'
    inputs = {'agent_credentials_present': 'env:GH_TOKEN' if s.get('ambient_credentials') else 'absent'}
    answer({'executing_image': image,
            'last_rung': {'rung': s.get('rung', 'R3'), 'determination_inputs': inputs}})
if a[:2] == ['repo', 'view']: answer({'nameWithOwner': 'example/repo'})
if a[:2] in (['pr', 'view'], ['pr', 'checks'], ['pr', 'merge']) and '--repo' in a:
    assert a[a.index('--repo')+1] == repo, a
if a[:2] == ['pr', 'view']: answer({'headRefOid': 'f'*40 if s.get('wrong_head') else head()})
if a[:3] == ['pr', 'checks', '7']:
    assert '--required' in a
    s['check_polls'] = s.get('check_polls', 0) + 1
    if s.get('checks_pending') and s.get('finish_after_polls') is not None and s['check_polls'] > s['finish_after_polls']:
        s['checks_pending'] = False
    persist()
    if s.get('failed_check'):
        answer([{'name': s['failed_check'], 'bucket': 'fail'}])
    if 'check_results' in s:
        answer(s['check_results'], s.get('checks_exit_code', 0))
    answer([{'name': 'Landing policy', 'bucket': 'pending' if s.get('checks_pending') else 'pass'}],
           8 if s.get('checks_pending') else 0)
if a[:2] == ['pr', 'create']:
    assert os.environ.get('GH_SHIM_BYPASS', '') == '', 'speech bypassed shim'
    assert '--base' in a and a[a.index('--base')+1] == 'main'
    assert '--label' not in a, 'the governed create route does not admit labels'
    s['created'] = s.get('created', 0) + 1; s['exists'] = True; persist()
    print('https://github.com/example/repo/pull/7'); sys.exit(0)
if a[:2] == ['pr', 'edit']:
    if '--add-label' in a:
        assert os.environ.get('GH_SHIM_BYPASS') == 'operator', 'label edit needs operator bypass'
        s.setdefault('labels', []).append(a[a.index('--add-label')+1]); persist()
    elif '--title' in a or '--body' in a:
        print('gh-shim: gh_shim_unclassified: verb "pr edit" has no bot-speech route in manifest 18; under GH_SHIM_BYPASS=operator gh pr edit admits only label changes', file=sys.stderr)
        sys.exit(86)
    else:
        assert os.environ.get('GH_SHIM_BYPASS', '') == '', 'PR text edit bypassed shim'
    sys.exit(0)
if a[:2] == ['pr', 'merge']:
    assert os.environ.get('GH_SHIM_BYPASS') == 'operator'
    assert '--match-head-commit' in a and a[a.index('--match-head-commit')+1] == head()
    assert '--admin' not in a
    if s.get('checks_pending') and not s.get('auto_merge'):
        raise SystemExit('GraphQL: Auto merge is not allowed for this repository (enablePullRequestAutoMerge)')
    s['merge_calls'] = s.get('merge_calls', 0) + 1
    if s.get('ghost_enqueue') or s['merge_calls'] <= s.get('ghost_merges', 0):
        # GitHub accepts the request and arms auto-merge, but never creates the
        # queue entry (no merge_group run follows).
        s['auto_merge_armed'] = True; s['ghost_armed'] = True; persist()
        print('! Pull request example/repo#7 will be added to the merge queue for main when ready', file=sys.stderr)
        sys.exit(0)
    if s.get('queue_on_merge'):
        s['queued'] = True; persist(); sys.exit(0)
    h = head(); base = g('--git-dir', s['origin'], 'rev-parse', 'main')
    tree = g('--git-dir', s['origin'], 'rev-parse', h+'^{tree}')
    oid = subprocess.check_output(['git', '--git-dir', s['origin'], 'commit-tree', tree,
                                  '-p', base, '-p', h, '-m', 'GitHub integration'], text=True,
                                  env={**os.environ, 'GIT_AUTHOR_NAME': 'GitHub', 'GIT_AUTHOR_EMAIL': 'noreply@github.com',
                                       'GIT_COMMITTER_NAME': 'GitHub', 'GIT_COMMITTER_EMAIL': 'noreply@github.com'}).strip()
    s['group'] = oid; s['polls'] = 0; s['admitted'] = True
    if s.get('auto_merge') and s.get('checks_pending'): s['auto_merge_armed'] = True
    if s.get('remove'): s['queued'] = True
    if not s.get('remove'):
        g('--git-dir', s['origin'], 'update-ref', 'refs/heads/main', oid)
        s['merged'] = True; s['merge_oid'] = oid
    persist(); sys.exit(0)
if a[:2] == ['run', 'list']:
    oid = g('rev-parse', 'HEAD') if s.get('retry_branch') else s.get('push_run_oid', s.get('merge_oid', '0'*40))
    runs = [{'databaseId': 99, 'headSha': oid, 'headBranch': s.get('retry_branch', 'main'), 'event': 'push',
              'status': s.get('push_status', 'completed'), 'conclusion': s.get('push_conclusion', 'success'), 'attempt': 1,
              'url': 'https://github.com/example/repo/actions/runs/99'}]
    if s.get('queue_run'):
        runs.append({'databaseId': 98, 'headSha': 'f'*40 if s.get('queue_wrong_sha') else oid,
                     'headBranch': 'gh-readonly-queue/main/pr-7-fixture', 'event': 'merge_group',
                     'status': 'completed', 'conclusion': 'success', 'attempt': 1,
                     'url': 'https://github.com/example/repo/actions/runs/98'})
    answer(runs)
if not a or a[0] != 'api': raise SystemExit('unhandled fake gh: '+str(a))
listed = re.search(r'/actions/runs/(98|99)/jobs[?]per_page=40$', ' '.join(a[:3]))
if listed:
    assert '--paginate' in a, a
    queue = listed[1] == '98'
    answer({'jobs': [] if queue and s.get('queue_missing') else [{'name': 'Landing policy', 'status': 'completed',
                      'conclusion': 'failure' if s.get('failed_required') or (queue and s.get('queue_red')) else 'success'}]})
if a[1].startswith('search/issues?'):
    params = urllib.parse.parse_qs(a[1].split('?', 1)[1])
    assert params == {'q': [f'{head()} repo:{repo} is:pr'], 'per_page': ['100']}, a
    assert '--paginate' in a and '--slurp' in a, a
    if s.get('commit_search_unavailable'): raise SystemExit('HTTP 503: PR search unavailable')
    search_pages = s.get('commit_search_pages', [[(7, 'open')]])
    total = sum(map(len, search_pages))
    answer([{'total_count': total, 'incomplete_results': s.get('commit_search_incomplete', False),
             'items': [{'number': number, 'state': state,
                        'pull_request': {'url': f'https://api.github.com/repos/{repo}/pulls/{number}'}}
                       for number, state in page]} for page in search_pages])
endpoint = next((x for x in a[1:] if x.startswith('repos/')), '')
if endpoint:
    assert endpoint == f'repos/{repo}' or endpoint.startswith(f'repos/{repo}/'), a
    endpoint = 'repos/example/repo' + endpoint[len(f'repos/{repo}'):]
if endpoint == 'repos/example/repo/releases?per_page=100':
    assert '--paginate' in a, a
    answer(s.get('published_releases', []))
if '/contents/.github/merge-pr.json' in endpoint:
    assert a[a.index('--method')+1] == 'GET'
    ref = a[a.index('-f')+1].removeprefix('ref=')
    if s.get('config_failure'): raise SystemExit('HTTP 503: config unavailable')
    configs = s.get('config_by_ref', {})
    if ref not in configs: raise SystemExit('HTTP 404: file not found')
    answer(configs[ref])
def findings_run():
    return {'id': 87, 'check_suite_id': 74, 'head_sha': s.get('findings_base', head()),
            'event': 'pull_request_target', 'run_attempt': 1,
            'pull_requests': [{'number': s.get('findings_pr_87', s.get('findings_pr', 7)), 'head': {'sha': head()}}],
            'status': 'completed', 'conclusion': 'failure'}
def findings_run_88():
    prs = [] if s.get('findings_empty_pr_88') else [
        {'number': s.get('findings_pr_88', s.get('findings_pr', 7)), 'head': {'sha': head()}}]
    return {'id': 88, 'check_suite_id': 75, 'head_sha': s.get('findings_base', head()),
            'event': 'pull_request_target', 'run_attempt': 1,
            'pull_requests': prs,
            'status': 'completed', 'conclusion': 'failure', **s.get('findings_run_88_fields', {})}
if '/actions/runs?check_suite_id=74' in endpoint:
    answer([{'workflow_runs': [findings_run()]}])
if '/actions/runs?check_suite_id=75' in endpoint:
    answer([{'workflow_runs': [findings_run_88()]}])
if endpoint.endswith('/actions/runs/87/rerun'):
    assert a[a.index('--method')+1] == 'POST'
    s['findings_reruns'] = s.get('findings_reruns', 0) + 1
    persist(); sys.exit(0)
if endpoint.endswith('/actions/runs/88/rerun'):
    assert a[a.index('--method')+1] == 'POST'
    s['findings_reruns'] = s.get('findings_reruns', 0) + 1
    s['findings_reruns_88'] = s.get('findings_reruns_88', 0) + 1
    persist(); sys.exit(0)
if endpoint.endswith('/actions/runs/87'):
    s['findings_polls'] = s.get('findings_polls', 0) + 1
    run = findings_run()
    if s['findings_polls'] > 1:
        run.update(run_attempt=2, status='in_progress', conclusion=None)
    if s['findings_polls'] > 2:
        run.update(status='completed', conclusion=s.get('rerun_conclusion', 'success'))
    persist(); answer(run)
if endpoint.endswith('/actions/runs/88'):
    s['findings_polls_88'] = s.get('findings_polls_88', 0) + 1
    run = findings_run_88()
    if s['findings_polls_88'] > 1:
        run.update(run_attempt=2, status='in_progress', conclusion=None)
    if s['findings_polls_88'] > 2:
        run.update(status='completed', conclusion=s.get('rerun_conclusion', 'success'))
    persist(); answer(run)
if '/actions/runs?' in endpoint and 'event=push' in endpoint:
    params = urllib.parse.parse_qs(endpoint.split('?')[1])
    branch = params['branch'][0]
    sha = g('--git-dir', s['origin'], 'rev-parse', 'refs/heads/'+branch)
    assert params['head_sha'] == [sha]
    s['trial_sha'] = sha
    s['trial_polls'] = s.get('trial_polls', 0) + 1
    if s.get('move_base'):
        g('--git-dir', s['origin'], 'update-ref', 'refs/heads/main', s['movement_oid'])
    if s.get('move_head'):
        g('--git-dir', s['origin'], 'update-ref', 'refs/heads/'+s['branch'], s['movement_oid'])
        g('--git-dir', s['origin'], 'update-ref', 'refs/pull/7/head', s['movement_oid'])
    persist()
    runs = [{'id': i, 'name': name, 'head_sha': sha, 'head_branch': branch, 'event': 'push',
             'status': 'completed', 'conclusion': s.get('trial_conclusion', 'success')}
            for i, name in enumerate(s.get('trial_workflows', ['Tests']), 1)]
    if s.get('trial_pending') and s['trial_polls'] == 1:
        runs[-1].update(status='in_progress', conclusion=None)
    answer([{'total_count': len(runs), 'workflow_runs': runs}])
if re.search(r'/actions/runs/\d+/jobs\?per_page=40&page=1$', endpoint):
    jobs = s.get('trial_jobs', {'Landing policy': 'success'})
    answer({'jobs': [{'name': name, 'conclusion': result} for name, result in jobs.items()]})
if '/actions/runs?' in endpoint:
    sha = head()
    assert endpoint == f'repos/example/repo/actions/runs?head_sha={sha}&per_page=100', a
    assert '--paginate' in a and '--slurp' in a, a
    pages = s.get('legacy_run_pages', [[{'id': 101, 'name': 'Tests', 'status': 'completed',
                                        'conclusion': 'success'}]])
    total = s.get('legacy_run_count', sum(map(len, pages)))
    answer([{'total_count': total, 'workflow_runs': [{'head_sha': sha, **run} for run in page]}
            for page in pages], s.get('legacy_listing_exit_code', 0))
if endpoint.endswith('/check-runs?per_page=100'):
    check_head = endpoint.split('/')[4]
    if '--slurp' in a:
        if 'findings_check_runs' in s:
            checks = [{'id': entry['id'], 'name': 'review-findings', 'app': {'slug': 'github-actions'},
                       'head_sha': check_head, 'status': entry.get('status', 'completed'),
                       'conclusion': entry.get('conclusion'), 'check_suite': {'id': entry['suite']}}
                      for entry in s['findings_check_runs']]
            if s.get('findings_polls', 0) > 2:
                for c in checks:
                    if c['check_suite']['id'] == 74:
                        c.update(status='completed', conclusion=s.get('rerun_conclusion', 'success'))
            if s.get('findings_polls_88', 0) > 2:
                for c in checks:
                    if c['check_suite']['id'] == 75:
                        c.update(status='completed', conclusion=s.get('rerun_conclusion', 'success'))
            answer([{'check_runs': checks}])
        status = 'completed'
        conclusion = s.get('findings_conclusion', 'failure')
        if s.get('findings_pending_polls') and (not s.get('findings_pending_after_trial') or s.get('trial_polls')):
            s['findings_check_polls'] = s.get('findings_check_polls', 0) + 1
            if s['findings_check_polls'] <= s['findings_pending_polls']:
                status = 'in_progress'
                conclusion = s.get('findings_pending_conclusion')
            else:
                conclusion = s.get('findings_finished_conclusion', conclusion)
            persist()
        if s.get('findings_polls', 0) > 2: conclusion = s.get('rerun_conclusion', 'success')
        answer([{'check_runs': [{'id': 10, 'name': 'review-findings', 'app': {'slug': 'github-actions'},
                                'head_sha': check_head, 'status': status, 'conclusion': conclusion,
                                'check_suite': {'id': 74}}]}])
    s['greptile_polls'] = s.get('greptile_polls', 0) + 1
    pending = s.get('greptile_never_completes', False) or s['greptile_polls'] <= s.get('greptile_pending_polls', 0)
    persist()
    answer({'check_runs': [{'name': 'Greptile Review', 'app': {'slug': 'greptile-apps'},
                             'head_sha': check_head, 'status': 'in_progress' if pending else 'completed',
                            'conclusion': None if pending else s.get('greptile_conclusion', 'success')}]})
# Fields this fake can answer, all real fields of GitHub's PullRequest type.
PULL_REQUEST_FIELDS = {'id', 'number', 'state', 'headRefOid', 'baseRefName', 'isMergeQueueEnabled',
                       'isInMergeQueue', 'mergeable', 'mergeCommit', 'autoMergeRequest',
                       'mergeQueueEntry', 'timelineItems', 'reviewThreads'}
def pull_request_fields(q):
    # Top-level field names of the pullRequest(...){...} selection set.
    depth, parens, fields = 0, 0, []
    for token in re.findall(r'[A-Za-z_]\w*|\S', q[q.index('{', q.index('pullRequest(')):]):
        if token == '{': depth += 1
        elif token == '}':
            depth -= 1
            if depth == 0: break
        elif token == '(': parens += 1
        elif token == ')': parens -= 1
        elif depth == 1 and parens == 0 and re.fullmatch(r'[A-Za-z_]\w*', token): fields.append(token)
    return fields
if 'graphql' in a:
    q = a[a.index('-f')+1]
    if 'branchProtectionRules' in q:
        answer({'data': {'repository': {'branchProtectionRules': {'pageInfo': {'hasNextPage': False},
                'nodes': s.get('classic_release_rules', [])}}}})
    if 'pullRequest(' in q:
        # GitHub rejects the whole query when a selected field does not exist
        # (for example the REST-only `mergeable_state`); answer the same way.
        for field in pull_request_fields(q):
            if field not in PULL_REQUEST_FIELDS:
                print(f"gh: Field '{field}' doesn't exist on type 'PullRequest'", file=sys.stderr)
                sys.exit(1)
        assert f'owner={repo.split("/")[0]}' in a and f'repo={repo.split("/")[1]}' in a, a
    if 'reviewThreads' in q:
        unresolved = s.get('unresolved', 0)
        if s.get('unresolved_after_admission') and s.get('admitted'): unresolved = 1
        # A reviewer opens a thread once the script has read mergeability (or
        # submitted) this many times, without moving the head.
        after_reads = s.get('unresolved_after_mergeable_reads')
        if after_reads is not None and s.get('mergeable_reads', 0) >= after_reads: unresolved = 1
        after_merges = s.get('unresolved_after_merge_calls')
        if after_merges is not None and s.get('merge_calls', 0) >= after_merges: unresolved = 1
        if s.get('thread_after_rerun') and s.get('findings_polls', 0) > 2: unresolved = 1
        if s.get('thread_after_trial') and s.get('trial_polls'): unresolved = 1
        after = next((a[i+1].split('=', 1)[1] for i, arg in enumerate(a[:-1])
                      if arg == '-F' and a[i+1].startswith('after=')), None)
        page = 1 if after == 'cursor-1' else 0
        if s.get('thread_page_two') or s.get('thread_page_two_after_admission'):
            page_two_unresolved = bool(s.get('thread_page_two') or
                                       (s.get('thread_page_two_after_admission') and s.get('admitted')))
            if page == 0:
                nodes = [{'isResolved': True}] * 100
            else:
                nodes = [{'isResolved': not page_two_unresolved}]
        else:
            nodes = [{'isResolved': False}] * unresolved
        has_next_page = page == 0 and bool(s.get('thread_page_two') or s.get('thread_page_two_after_admission'))
        answer({'data': {'repository': {'pullRequest': {'reviewThreads': {'nodes':
                nodes, 'pageInfo': {'hasNextPage': has_next_page,
                                    'endCursor': 'cursor-1' if has_next_page else None}}}}}})
    if 'dequeuePullRequest' in q:
        # GitHub's DequeuePullRequestInput takes `id`; reject anything else
        # the way the real API does instead of accepting any field name.
        if 'input:{id:' not in q.replace(' ', ''):
            print("gh: Argument 'id' on InputObject 'DequeuePullRequestInput' is required.", file=sys.stderr)
            sys.exit(1)
        s['dequeued'] = s.get('dequeued', 0) + 1
        s['queued'] = False; persist()
        answer({'data': {'dequeuePullRequest': {'clientMutationId': None}}})
    if 'disablePullRequestAutoMerge' in q:
        if 'input:{pullRequestId:' not in q.replace(' ', ''):
            print("gh: Argument 'pullRequestId' on InputObject 'DisablePullRequestAutoMergeInput' is required.", file=sys.stderr)
            sys.exit(1)
        s['auto_merge_armed'] = False; s['ghost_armed'] = False
        s['disabled_auto_merge'] = s.get('disabled_auto_merge', 0) + 1
        persist()
        answer({'data': {'disablePullRequestAutoMerge': {'clientMutationId': None}}})
    if 'mergeable' in q:
        s['mergeable_reads'] = s.get('mergeable_reads', 0) + 1
        if s.get('ghost_armed') and s.get('ghost_mergeable'): mergeable = s['ghost_mergeable']
        elif s['mergeable_reads'] <= s.get('mergeable_unknown_reads', 0): mergeable = 'UNKNOWN'
        else: mergeable = s.get('mergeable', 'MERGEABLE')
        persist()
        answer({'data': {'repository': {'pullRequest': {
                'state': 'MERGED' if s.get('merged') else 'OPEN', 'mergeable': mergeable,
                'isInMergeQueue': bool(s.get('queued')) and not s.get('merged'),
                'autoMergeRequest': {'enabledAt': now()} if s.get('auto_merge_armed') else None}}}})
    if 'isInMergeQueue' in q and 'autoMergeRequest' in q and 'mergeQueueEntry' not in q:
        answer({'data': {'repository': {'pullRequest': {
                'id': s.get('pull_id', 'PR_fixture'),
                'isInMergeQueue': s.get('queued', False),
                'autoMergeRequest': {'enabledAt': now()} if s.get('auto_merge_armed') else None}}}})
    if 'mergeQueueEntry' not in q:
        answer({'data': {'repository': {'pullRequest': {'baseRefName': s.get('pr_base', 'main'),
                'isMergeQueueEnabled': s.get('queue', True)}}}})
    if s.get('null_admission_then_merge'):
        s['queue_snapshot_polls'] = s.get('queue_snapshot_polls', 0) + 1
        persist()
        if s['queue_snapshot_polls'] == 1:
            answer({'data': {'repository': {'pullRequest': {
                    'state': 'OPEN', 'baseRefName': 'main', 'headRefOid': head(),
                    'isMergeQueueEnabled': True, 'isInMergeQueue': True,
                    'autoMergeRequest': None, 'mergeCommit': None,
                    'mergeQueueEntry': None, 'timelineItems': {'nodes': []}}}}})
        answer({'data': {'repository': {'pullRequest': {
                'state': 'MERGED', 'baseRefName': 'main', 'headRefOid': head(),
                'isMergeQueueEnabled': True, 'isInMergeQueue': False,
                'autoMergeRequest': None, 'mergeCommit': {'oid': 'a'*40},
                'mergeQueueEntry': None, 'timelineItems': {'nodes': []}}}}})
    if s.get('membership_only_then_removed') and s.get('admitted'):
        s['membership_snapshot_polls'] = s.get('membership_snapshot_polls', 0) + 1
        persist()
        answer({'data': {'repository': {'pullRequest': {
                'state': 'OPEN', 'baseRefName': 'main', 'headRefOid': head(),
                'isMergeQueueEnabled': True,
                'isInMergeQueue': s['membership_snapshot_polls'] == 1,
                'autoMergeRequest': None, 'mergeCommit': None,
                'mergeQueueEntry': None, 'timelineItems': {'nodes': []}}}}})
    removed = s.get('remove') and s.get('admitted') and s.get('polls', 0) > 0
    queued = s.get('remove') and s.get('admitted') and not removed
    value = {'state': 'MERGED' if s.get('merged') else 'OPEN', 'baseRefName': 'main',
             'headRefOid': 'f'*40 if s.get('wrong_head') else head(),
              'isMergeQueueEnabled': s.get('queue', True), 'isInMergeQueue': bool(queued or (s.get('queued') and not removed)),
              'autoMergeRequest': {'enabledAt': now()} if s.get('auto_merge_armed') else None,
              'mergeCommit': {'oid': s.get('merge_oid')} if s.get('merged') else None,
              'mergeQueueEntry': {'headCommit': {'oid': head() if s.get('raw_entry_head') else s['group']}, 'enqueuedAt': now(), 'state': 'AWAITING_CHECKS'} if queued else None,
             'timelineItems': {'nodes': [{'createdAt': now(), 'reason': 'required check failed',
                                         'beforeCommit': {'oid': head() if s.get('raw_entry_head') else s['group']}}] if removed else []}}
    if s.get('admitted'): s['polls'] = s.get('polls', 0)+1; persist()
    answer({'data': {'repository': {'pullRequest': value}}})
slurp = '--slurp' in a
if endpoint == 'repos/example/repo/pulls/7':
    answer({**pr(), 'user': s.get('author', {'login': 'aft-alfonso[bot]', 'type': 'Bot', 'id': 318960130}),
            'title': s.get('title', 'Fixture change'), 'body': s.get('body'),
            'changed_files': s.get('file_count', len(s.get('files', []))), 'commits': len(commits())})
if endpoint == 'repos/example/repo':
    answer({'allow_auto_merge': s.get('auto_merge', False), 'default_branch': s.get('default_branch', 'main')})
if endpoint.endswith('/pulls/7/files?per_page=100'):
    assert slurp and '--paginate' in a
    answer(s.get('file_pages', [s.get('files', [])]))
if endpoint.endswith('/pulls/7/commits?per_page=100'):
    assert slurp and '--paginate' in a
    answer([commits()])
if '/collaborators/' in endpoint and endpoint.endswith('/permission'):
    answer({'permission': s.get('author_permission', 'read')})
if '/protection/required_status_checks' in endpoint:
    if s.get('protection_not_found'): raise SystemExit('HTTP 404: branch protection not found')
    if s.get('protection_failure'): raise SystemExit('HTTP 403: protection unavailable')
    answer(s.get('required_status_checks', {'contexts': s.get('required_contexts', ['Landing policy'])}))
if endpoint.endswith('/rules/branches/'+urllib.parse.quote(s.get('pr_base', 'main'), safe='')):
    if s.get('rules_failure'): raise SystemExit('HTTP 403: rules unavailable')
    answer(s.get('branch_rules', []))
if '/rules/branches/release%2F' in endpoint:
    answer(s.get('release_rules', []))
if endpoint == 'repos/example/repo/pulls?state=open&per_page=100':
    assert slurp and '--paginate' in a, a
    if s.get('open_pulls_unavailable'): raise SystemExit('HTTP 503: open PRs unavailable')
    pages = [[pr()]]
    if s.get('other_open_pull_sha'):
        other = pr()
        other.update(number=42, head={'sha': s['other_open_pull_sha'], 'ref': 'other-branch',
                                      'repo': {'full_name': 'another-fork/repo'}})
        pages.append([other])
    answer(pages)
if '/pulls?' in endpoint:
    listed = [pr()] if s.get('exists') else []
    if s.get('abandoned') and 'state=all' in endpoint:
        listed = [{'number': 6, 'state': 'closed', 'merged_at': None,
                   'head': {'sha': '0' * 40, 'ref': s['branch'], 'repo': {'full_name': 'example/repo'}},
                   'base': {'ref': 'main', 'repo': {'full_name': 'example/repo'}}}] + listed
    answer([listed] if slurp else [pr()])
if endpoint.endswith('/comments'):
    if s.get('fail_comments'): raise SystemExit('HTTP 502')
    comments = [{'created_at': '2025-01-01T00:00:00Z'}] if s.get('findings') else []
    assert '--paginate' in a, a
    pages = s.get('review_comment_pages', [comments])
    answer(pages if '--slurp' in a else [item for page in pages for item in page])
if '/pulls/7/reviews' in endpoint:
    reviews = s.get('reviews', [])
    answer([reviews] if '--slurp' in a else reviews)
if '/commits/' in endpoint and '/git/commits/' not in endpoint:
    answer({'commit': {'committer': {'date': now() if s.get('recent') else '2000-01-01T00:00:00Z'}}})
if '/git/commits/' in endpoint:
    answer({'parents': [{'sha': x} for x in g('--git-dir', s['origin'], 'show', '-s', '--format=%P', endpoint.split('/')[-1]).split()]})
if '/actions/workflows/' in endpoint:
    run = {'id': 42, 'head_sha': s['group'], 'event': 'merge_group', 'conclusion': 'failure',
           'created_at': '2000-01-01T00:00:00Z' if s.get('stale_run') else now(),
           'html_url': 'https://github.com/example/repo/actions/runs/42'}
    answer([{'workflow_runs': [run]}])
if '/actions/runs/42/artifacts' in endpoint:
    answer([{'artifacts': [{'id': 123, 'name': 'queue-context-'+s['group'], 'expired': False}]}])
if '/actions/artifacts/123/zip' in endpoint:
    base = g('--git-dir', s['origin'], 'show', '-s', '--format=%P', s['group']).split()[0]
    record = {'base_sha': base, 'head_sha': 'f'*40 if s.get('wrong_context') else s['group'],
              'head_ref': 'refs/heads/gh-readonly-queue/main/pr-7-fixture'}
    stream = io.BytesIO()
    with zipfile.ZipFile(stream, 'w') as archive: archive.writestr('queue-context.json', json.dumps(record))
    sys.stdout.buffer.write(stream.getvalue()); sys.exit(0)
if '/actions/runs/42/jobs' in endpoint:
    # Real GitHub pages for this endpoint are objects, not arrays.
    answer([{'total_count': 1, 'jobs': [{'name': 'Unit / Unit tests (Linux)', 'conclusion': 'failure'}]}])
raise SystemExit('unhandled fake endpoint: '+endpoint)
'''


class PRFixture(unittest.TestCase):
    def setUp(self) -> None:
        scratch = ROOT / "target/scratch"
        scratch.mkdir(parents=True, exist_ok=True)
        self.temp = tempfile.TemporaryDirectory(prefix="aft-pr-landing-", dir=scratch)
        self.addCleanup(self.temp.cleanup)
        root = Path(self.temp.name)
        self.repo = root / "repo"
        self.repo.mkdir()
        self.origin = root / "origin.git"
        self.state_path = root / "state.json"
        self.env = {key: value for key, value in os.environ.items()
                    if not key.startswith("GIT_CONFIG_") and not key.startswith("GIT_AUTHOR_")
                    and not key.startswith("GIT_COMMITTER_")}
        self.env.update(HOME=str(root / "home"), PR_TEST_STATE=str(self.state_path),
                        LAND_PR_POLL_SECONDS="0", LAND_PR_TIMEOUT_SECONDS="5",
                        AFT_MERGE_PR_GREPTILE_POLL_SECONDS="0.01",
                        AFT_MERGE_PR_GREPTILE_TIMEOUT_SECONDS="60",
                        AFT_MERGE_PR_MERGEABLE_POLL_SECONDS="0.01",
                        AFT_MERGE_PR_QUEUE_CONFIRM_POLL_SECONDS="0.01",
                        OPERATOR_GH_FALLBACK_PATHS="",
                        AFT_GIT_CO_AUTHOR="alfonso-aft <289616620+alfonso-aft@users.noreply.github.com>")
        Path(self.env["HOME"]).mkdir()
        for file in ("merge-pr.sh", "land-pr.sh", "landing-policy.py", "merge-queue-search.py",
                     "release.sh", "release-ci-gate.sh", "version-sync.mjs", "check-release-notes.mjs", "lib/land_pr.py", "lib/landing_policy.py",
                     "lib/release_queue.py", "lib/release_retry.py", "lib/operator-gh.sh",
                     "lib/legacy-ci-gate.py", "lib/train_result.py", "lib/merge_pr_gates.py", "lib/merge_pr_tree.py"):
            dest = self.repo / "scripts" / file
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / "scripts" / file, dest)
        for file in ("search_quality.py", "search_quality_lib.py"):
            dest = self.repo / "benchmarks/aft-search" / file
            dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / "benchmarks/aft-search" / file, dest)
        watch = self.repo / "scripts/watch-ci.sh"
        watch.write_text('#!/usr/bin/env bash\nset -euo pipefail\n[[ "$WATCH_CI_EVENT" == push ]]\nprintf "%s\\n" "$1" > "$(dirname "$PR_TEST_STATE")/watched-oid"\nif [[ "${PR_TEST_WATCH_BLOCK:-}" == 1 ]]; then sleep 30; fi\n')
        watch.chmod(0o755)
        tested = self.repo / "scripts/release-tested-run.py"
        tested.write_text(textwrap.dedent("""\
            import json, os, pathlib, sys
            state = pathlib.Path(os.environ["PR_TEST_STATE"])
            (state.parent / "tested-run-args").write_text(json.dumps(sys.argv[1:]))
            print("run_id=1")
            if json.loads(state.read_text()).get("no_tested_run"):
                sys.exit("release-tested-run: REFUSED: no manual run was made on this source")
            """))
        self.git("init", "-qb", "main")
        self.git("config", "user.name", "ualtinok")
        self.git("config", "user.email", OWNER)
        self.git("config", "commit.gpgsign", "false")
        self.git("config", "tag.gpgsign", "false")
        self.git("config", "core.hooksPath", "/dev/null")
        (self.repo / ".gitignore").write_text("__pycache__/\n*.pyc\ntarget/\n")
        (self.repo / "Cargo.toml").write_text("[workspace]\nmembers = " + json.dumps(
            [f"crates/{crate}" for crate in CARGO_RELEASE_FIXTURES]) + "\n")
        for crate, name in CARGO_RELEASE_FIXTURES.items():
            path = self.repo / "crates" / crate / "Cargo.toml"
            path.parent.mkdir(parents=True)
            path.write_text(f'[package]\nname = "{name}"\nversion = "1.0.0"\n')
        checks = self.repo / ".github/required-checks.txt"
        checks.parent.mkdir()
        checks.write_text("Landing policy\n")
        self.git("add", ".")
        self.git("commit", "-qm", "base")
        self.base = self.git("rev-parse", "HEAD")
        self.git("init", "--bare", "-q", str(self.origin))
        self.git("remote", "add", "origin", str(self.origin))
        self.git("push", "-q", "origin", "main")
        self.git("fetch", "-q", "origin")
        self.git("checkout", "-qb", "accepted")
        self.git("commit", "--allow-empty", "-qm", "accepted delivery\n\n" + COAUTHOR)
        self.git("push", "-q", "origin", "HEAD:refs/heads/land/delivery")
        self.state = {"origin": str(self.origin), "branch": "land/delivery", "queue": True,
                      "author": {"login": "aft-alfonso[bot]", "type": "Bot", "id": 318960130}}
        self.write_state()
        bin_dir = root / "bin"
        bin_dir.mkdir()
        executable = bin_dir / "gh"
        executable.write_text(f"#!{sys.executable}\n" + FAKE_GH)
        executable.chmod(0o755)
        node = bin_dir / "node"
        node.write_text(f"#!{sys.executable}\n" + r'''
import os, pathlib, re, sys
args = sys.argv[1:]
if args[0] == 'scripts/check-release-notes.mjs':
    sys.exit(0)
assert args[0] == 'scripts/version-sync.mjs', args
for path in pathlib.Path('crates').glob('*/Cargo.toml'):
    path.write_text(re.sub(r'(?m)^version = "[^"]*"', f'version = "{args[1]}"', path.read_text()))
if os.environ.get('PR_TEST_SYNC_EXTRA'):
    pathlib.Path('fix-one').write_text('changed by the version bump\n')
''')
        node.chmod(0o755)
        cargo = bin_dir / "cargo"
        cargo.write_text('#!/usr/bin/env bash\nexit "${PR_TEST_TOOL_EXIT:-0}"\n')
        cargo.chmod(0o755)
        self.env["PATH"] = str(bin_dir) + os.pathsep + self.env["PATH"]
        self.env["AFT_GH_SHIMS_DIR"] = str(bin_dir)

    def git(self, *args: str) -> str:
        return subprocess.check_output(["git", *args], cwd=self.repo, env=self.env,
                                       text=True, stderr=subprocess.DEVNULL).strip()

    def write_state(self, **values: object) -> None:
        self.state.update(values)
        self.state_path.write_text(json.dumps(self.state))

    def run_script(self, script: str, *args: str, env: dict | None = None) -> subprocess.CompletedProcess:
        return subprocess.run(["bash", str(self.repo / "scripts" / script), *args], cwd=self.repo,
                              env={**self.env, **(env or {})}, text=True, capture_output=True)

    def calls(self) -> list[dict]:
        return [json.loads(line) for line in self.state_path.with_suffix(".calls").read_text().splitlines()]

    def merges(self) -> list[dict]:
        return [call for call in self.calls() if call["args"][:2] == ["pr", "merge"]]

    def merge(self, *args: str, env: dict | None = None) -> subprocess.CompletedProcess:
        return self.run_script("merge-pr.sh", "7", *args, env=env)

    def prepare_existing_pr_head(self) -> str:
        descriptor = self.repo / "benchmarks/aft-search/slice-descriptors/land-delivery.json"
        descriptor.parent.mkdir(parents=True, exist_ok=True)
        descriptor.write_text(json.dumps({"slice_class": "non_ranking", "targeted_mechanism": "none",
                                          "kind": "harness", "fixtures": ["harness-goldens"]}, indent=2) + "\n")
        self.git("add", str(descriptor.relative_to(self.repo)))
        self.git("commit", "-qm", "add existing landing descriptor\n\n" + COAUTHOR)
        self.git("push", "-q", "origin", "HEAD:refs/heads/land/delivery")
        return self.git("rev-parse", "HEAD")


class BrokenConnectionTests(unittest.TestCase):
    RESET = "read tcp 10.0.0.1:1->20.0.0.1:443: read: connection reset by peer"

    def gh(self, args, *results):
        answers = [subprocess.CompletedProcess([], code, out, err) for code, out, err in results]
        with mock.patch.dict(os.environ, OPERATOR_GH="gh"), \
                mock.patch.object(merge_pr_gates.subprocess, "run", side_effect=answers) as run, \
                mock.patch.object(merge_pr_gates, "READ_RETRY_SECONDS", (0, 0)):
            try:
                return merge_pr_gates.gh(*args), run.call_count
            except ValueError as error:
                return str(error), run.call_count

    def test_a_read_is_repeated_until_its_connection_holds(self):
        broken, good = (1, "", self.RESET), (0, "[1]\n", "")
        self.assertEqual(self.gh(["api", "runs"], broken, broken, good), ("[1]", 3))
        self.assertEqual(self.gh(["api", "runs", "--method", "GET"], broken, good), ("[1]", 2))
        self.assertEqual(self.gh(["api", "runs"], broken, broken, broken, good),
                         (f"GitHub request failed: {self.RESET}", 3))

    def test_a_change_and_an_answered_error_are_asked_for_once(self):
        good = (0, "", "")
        self.assertEqual(self.gh(["api", "rerun", "--method", "POST"], (1, "", self.RESET), good),
                         (f"GitHub request failed: {self.RESET}", 1))
        self.assertEqual(self.gh(["api", "runs"], (1, "", "HTTP 503: try later"), good),
                         ("GitHub request failed: HTTP 503: try later", 1))


class FleetMergeTests(PRFixture):
    def policy(self, **fields):
        self.write_state(config_by_ref={"refs/heads/main": fields})

    def test_help_prints_usage_without_contacting_github(self):
        result = self.run_script("merge-pr.sh", "--help")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Usage: scripts/merge-pr.sh [-R owner/repo] <pr-number>", result.stdout)
        self.assertNotIn("set -euo pipefail", result.stdout)
        self.assertFalse(self.state_path.with_suffix(".calls").exists())

    def test_explicit_repository_and_default_branch_policy_ignore_head(self):
        self.git("branch", "stable/v1", "main")
        self.write_state(repo="fleet/reviewed", default_branch="trunk", pr_base="stable/v1",
                         queue_on_merge=True, recent=True,
                         config_by_ref={"refs/heads/trunk": {"base": "stable/v1", "review_bots": ["other[bot]"],
                                                            "review_absent_grace_seconds": 0, "settle_minutes": 0},
                                        "refs/heads/land/delivery": {"base": "main", "settle_minutes": 100}},
                         reviews=[{"id": 88, "commit_id": self.git("rev-parse", "HEAD"),
                                   "user": {"login": "other[bot]"}, "state": "APPROVED",
                                   "submitted_at": "2025-01-01T00:00:00Z"}])
        result = self.run_script("merge-pr.sh", "-R", "fleet/reviewed", "7", "--review-wait-seconds", "0")
        self.assertEqual(result.returncode, 0, result.stderr)
        args = [call["args"] for call in self.calls()]
        self.assertFalse(any(call[:2] == ["repo", "view"] for call in args))
        self.assertEqual([call for call in args if any("/contents/" in part for part in call)], [[
            "api", "repos/fleet/reviewed/contents/.github/merge-pr.json", "--method", "GET",
            "-f", "ref=refs/heads/trunk", "-H", "Accept: application/vnd.github.raw+json"]])
        self.assertIn("--repo", self.merges()[0]["args"])
        self.assertIn("fleet/reviewed", self.merges()[0]["args"])
        self.assertTrue(any("other[bot]" in part for call in args for part in call))
        self.assertFalse(any("/check-runs?" in part for call in args for part in call))

    def test_unavailable_policy_is_not_treated_as_missing(self):
        self.write_state(config_failure=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("REFUSED - GitHub request failed: HTTP 503", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_ack_findings_flag_takes_precedence_over_the_old_environment_variable(self):
        self.write_state(findings=True)
        result = self.merge("--ack-findings", "resolved in review", env={"AFT_MERGE_PR_ACK_FINDINGS": "old reason"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("acknowledged by maintainer: resolved in review", result.stdout)
        self.assertNotIn("old reason", result.stdout)

    def test_outside_workflow_rename_requires_named_acknowledgement(self):
        self.write_state(source_repo="fork/repo", author_permission="admin", file_count=2, file_pages=[
            [{"filename": "src/main.rs"}], [{"filename": "ci.yml", "previous_filename": ".github/workflows/ci.yml"}]])
        result = self.merge("--ack-github-changes", "no reviewer named", "--force-reason", "other gates only")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("REFUSED - outside PR #7 changes .github/", result.stderr)
        self.assertEqual(self.merges(), [])
        result = self.merge("--ack-github-changes", "Pat: checked the workflow rename")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("reviewed by Pat: checked the workflow rename", result.stdout)

    def test_same_repo_without_write_is_outside(self):
        self.write_state(files=[{"filename": ".github/merge-pr.json"}], author_permission="triage")
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("REFUSED - outside PR #7 changes .github/", result.stderr)
        self.assertEqual(self.merges(), [])
        self.write_state(author_permission="write")
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)

    def set_findings(self, **state):
        self.policy(findings_check="review-findings")
        self.write_state(findings_base=self.base, **state)

    def set_fork_findings(self, conclusion, **run_fields):
        source_repo = "contributor/repo"
        self.set_findings(source_repo=source_repo, findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "failure" if conclusion == "success" else "success"},
            {"id": 12, "suite": 75, "conclusion": conclusion}],
            findings_run_88_fields={"pull_requests": [], "head_sha": self.git("rev-parse", "HEAD"),
                                    "head_repository": {"full_name": source_repo},
                                    "head_branch": self.state["branch"], "conclusion": conclusion, **run_fields})

    def set_base_repo_fork_review(self, **state):
        self.set_fork_findings("success", event="pull_request_review",
                               head_repository={"full_name": "example/repo"})
        self.write_state(**state)

    def test_findings_already_green_does_not_rerun(self):
        self.set_findings(findings_conclusion="success")
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_newer_green_fork_run_without_links_merges(self):
        self.set_fork_findings("success")
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_newer_red_fork_run_without_links_reruns(self):
        self.set_fork_findings("failure")
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        reruns = [call["args"][1] for call in self.calls() if "/rerun" in " ".join(call["args"])]
        self.assertEqual(reruns, ["repos/example/repo/actions/runs/88/rerun"])
        self.assertEqual(len(self.merges()), 1)

    def test_findings_fork_run_without_links_refuses_mismatched_head(self):
        for field, value in (("head_repository", {"full_name": "other/repo"}),
                             ("head_branch", "other-branch"), ("head_sha", "f" * 40)):
            with self.subTest(field=field):
                self.set_fork_findings("failure", **{field: value})
                result = self.merge()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("cannot prove 'review-findings' run 88 belongs to PR #7", result.stderr)
                self.assertEqual(self.merges(), [])
                self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_run_for_another_pr_refuses_with_run_id(self):
        self.set_findings(findings_pr=42)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot prove 'review-findings' run 87 belongs to PR #7", result.stderr)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))
        self.assertEqual(self.merges(), [])

    def test_findings_reruns_own_suite_and_waits_for_new_attempt(self):
        self.set_findings()
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        args = [call["args"] for call in self.calls()]
        self.assertEqual(sum(call[:2] == ["api", "repos/example/repo/actions/runs/87/rerun"] for call in args), 1)
        self.assertEqual(sum(call[:2] == ["api", "repos/example/repo/actions/runs/87"] for call in args), 3)
        last_poll = max(i for i, call in enumerate(args) if call[1:2] == ["repos/example/repo/actions/runs/87"])
        self.assertTrue(any("reviewThreads" in " ".join(call) for call in args[last_poll+1:]))
        self.assertGreater(args.index(self.merges()[0]["args"]), last_poll)

    def test_failing_findings_rerun_refuses(self):
        self.set_findings(rerun_conclusion="failure")
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("'review-findings' run 87 rerun concluded 'failure'", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_duplicate_findings_checks_both_green_merge(self):
        self.set_findings(findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "success"},
            {"id": 12, "suite": 75, "conclusion": "success"}])
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_duplicate_findings_checks_newer_green_merges(self):
        self.set_findings(findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "failure"},
            {"id": 12, "suite": 75, "conclusion": "success"}])
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_duplicate_findings_checks_newer_red_reruns_newer_suite(self):
        self.set_findings(findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "success"},
            {"id": 12, "suite": 75, "conclusion": "failure"}])
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        args = [call["args"] for call in self.calls()]
        self.assertEqual(sum(call[:2] == ["api", "repos/example/repo/actions/runs/88/rerun"] for call in args), 1)
        self.assertFalse(any(call[:2] == ["api", "repos/example/repo/actions/runs/87/rerun"] for call in args))
        self.assertEqual(sum(call[:2] == ["api", "repos/example/repo/actions/runs/88"] for call in args), 3)

    def test_duplicate_findings_checks_unresolvable_newer_run_refuses(self):
        self.set_findings(findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "success"},
            {"id": 12, "suite": "bad", "conclusion": "success"}])
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not identify the check suite for 'review-findings' on PR #7", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_duplicate_findings_checks_newer_empty_links_refuses(self):
        self.set_findings(findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "success"},
            {"id": 12, "suite": 75, "conclusion": "success"}],
            findings_empty_pr_88=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot prove 'review-findings' run 88 belongs to PR #7", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_findings_run_linked_to_current_pr_at_another_head_refuses(self):
        self.set_fork_findings("failure", pull_requests=[{"number": 7, "head": {"sha": "f" * 40}}])
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot prove 'review-findings' run 88 belongs to PR #7", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_findings_review_event_same_repo_merges(self):
        head = self.git("rev-parse", "HEAD")
        self.set_findings(findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "failure"},
            {"id": 12, "suite": 75, "conclusion": "success"}],
            findings_run_88_fields={
                "event": "pull_request_review",
                "pull_requests": [{"number": 7, "head": {"sha": head}}],
                "head_sha": head,
                "head_repository": {"full_name": "example/repo"},
                "head_branch": self.state["branch"]})
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_review_event_fork_provable_merges(self):
        self.set_fork_findings("success", event="pull_request_review")
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_review_event_fork_base_repo_unique_sha_merges(self):
        self.set_base_repo_fork_review(other_open_pull_sha="f" * 40)
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_review_event_fork_base_repo_closed_pr_sharing_sha_refuses(self):
        self.set_base_repo_fork_review(commit_search_pages=[[(7, "open")], [(42, "closed")]])
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pull_request_review run (id 88) that can't be tied to PR #7", result.stderr)
        self.assertIn("pull_request_target run (id 87)", result.stderr)
        self.assertEqual(self.merges(), [])
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_review_event_fork_base_repo_empty_search_refuses_with_retry(self):
        self.set_base_repo_fork_review(commit_search_pages=[[]])
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("search returned no pull requests; retry in a few minutes", result.stderr)
        self.assertEqual(self.merges(), [])
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_review_event_fork_base_repo_search_error_refuses_with_retry(self):
        for unavailable in (True, False):
            with self.subTest(unavailable=unavailable):
                self.set_base_repo_fork_review(commit_search_unavailable=unavailable,
                                               commit_search_incomplete=not unavailable)
                result = self.merge()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("GitHub pull request search for commit", result.stderr)
                self.assertIn("retry in a few minutes", result.stderr)
                self.assertEqual(self.merges(), [])
                self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_review_event_fork_base_repo_shared_sha_refuses(self):
        self.set_base_repo_fork_review(other_open_pull_sha=self.git("rev-parse", "HEAD"))
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pull_request_review run (id 88) that can't be tied to PR #7", result.stderr)
        self.assertIn("pull_request_target run (id 87)", result.stderr)
        self.assertEqual(self.merges(), [])
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_review_event_fork_base_repo_lookup_error_refuses(self):
        self.set_base_repo_fork_review(open_pulls_unavailable=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pull_request_review run (id 88) that can't be tied to PR #7", result.stderr)
        self.assertIn("pull_request_target run (id 87)", result.stderr)
        self.assertEqual(self.merges(), [])
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_findings_review_event_fork_unproven_refuses_with_rerun_hint(self):
        self.set_fork_findings("failure", event="pull_request_review",
                               head_repository={"full_name": "other/repo"})
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("pull_request_review run (id 88)", result.stderr)
        self.assertIn("PR #7", result.stderr)
        self.assertIn("pull_request_target run (id 87)", result.stderr)
        self.assertEqual(self.merges(), [])
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_duplicate_findings_checks_other_pr_newer_red_ignored(self):
        self.set_findings(findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "success"},
            {"id": 12, "suite": 75, "conclusion": "failure"}],
            findings_pr_88=42)
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any("/rerun" in " ".join(call["args"]) for call in self.calls()))

    def test_duplicate_findings_checks_other_pr_newer_green_does_not_hide_red(self):
        self.set_findings(findings_check_runs=[
            {"id": 11, "suite": 74, "conclusion": "failure"},
            {"id": 12, "suite": 75, "conclusion": "success"}],
            findings_pr_88=42)
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        args = [call["args"] for call in self.calls()]
        self.assertEqual(sum(call[:2] == ["api", "repos/example/repo/actions/runs/87/rerun"] for call in args), 1)
        self.assertFalse(any(call[:2] == ["api", "repos/example/repo/actions/runs/88/rerun"] for call in args))
        self.assertEqual(sum(call[:2] == ["api", "repos/example/repo/actions/runs/87"] for call in args), 3)

    def test_new_thread_during_findings_wait_refuses(self):
        self.set_findings(thread_after_rerun=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("1 unresolved review thread(s)", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_configured_legacy_workflow_and_squash(self):
        self.policy(merge_method="squash", required_workflows=["Fleet QA"])
        self.write_state(queue=False)
        result = self.merge("--legacy-merge")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no 'Fleet QA' workflow run found", result.stderr)
        self.assertEqual(self.merges(), [])
        self.write_state(legacy_run_pages=[[{"id": 22, "name": "Fleet QA", "status": "completed",
                                            "conclusion": "success"}]])
        result = self.merge("--legacy-merge")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.merges()[0]["args"][-1], "--squash")


class ClosingKeywordTests(PRFixture):
    def test_keyword_spellings_and_reference_forms(self):
        from merge_pr_gates import check_message

        for text in ("fix #1", "FIXES: #2", "fixed owner/repo#3", "close #4", "closes #5", "closed #6",
                     "resolve owner/repo#7", "resolves https://github.com/owner/repo/issues/8", "resolved #9"):
            with self.subTest(text=text), self.assertRaisesRegex(ValueError, "closing keyword in fixture"):
                check_message(text, "fixture")
        for text in ("prefix #1", "Fixes an issue (#2)", "Resolve https://github.com/owner/repo/pull/3", "(#4)"):
            check_message(text, "fixture")

    def test_refusal_names_title_description_and_combined_merge_message(self):
        for title, body, location in (("Fixes: #1", "", "title"), ("Update the tool", "closes owner/repo#2", "description"),
                                      ("Resolved", "#3", "merge message")):
            with self.subTest(location=location):
                self.write_state(title=title, body=body)
                result = self.merge()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"REFUSED - closing keyword in PR #7 {location}", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_repository_can_explicitly_allow_closing_keywords(self):
        self.write_state(title="Fixes #6", config_by_ref={"refs/heads/main": {"refuse_closing_keywords": False}})
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_generated_merge_subject_is_checked_with_pr_text(self):
        self.write_state(head_label="example:fixes", title="#6")
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("REFUSED - closing keyword in PR #7 merge message", result.stderr)
        self.assertEqual(self.merges(), [])


class MergedTreeTests(PRFixture):
    def setUp(self):
        super().setUp()
        root = self.repo.parent
        self.env.update(TMPDIR=str(root), GIT_CONFIG_GLOBAL=str(root / "gitconfig"), GIT_CONFIG_NOSYSTEM="1",
                        GIT_ALLOW_PROTOCOL="file")
        self.git("config", "--global", "user.name", "Trial author")
        self.git("config", "--global", "user.email", "trial@example.test")
        self.git("config", "--global", f"url.{self.origin.as_uri()}.insteadOf", "https://github.com/example/repo.git")
        self.git("push", "-q", "origin", "HEAD:refs/pull/7/head")
        self.head = self.git("rev-parse", "HEAD")
        self.write_state(queue=False, config_by_ref={"refs/heads/main": {"ci_gate": "merged-tree"}})

    def remote_ref(self, ref):
        return self.git("--git-dir", str(self.origin), "for-each-ref", "--format=%(objectname)", ref)

    def assert_cleaned(self, prefix="train/check-pr-"):
        self.assertEqual(self.remote_ref(f"refs/heads/{prefix}7"), "")
        self.assertFalse(list(self.repo.parent.glob("merge-pr.*")))
        self.assertEqual(self.merges(), [])

    def trial_candidate(self, *, tree=None, parents=None, message="Merge pull request #7", identity=()):
        tree = tree or self.git("merge-tree", "--write-tree", self.base, self.head)
        parents = (self.base, self.head) if parents is None else parents
        return self.git(*identity, "commit-tree", tree, "-m", message,
                        *(arg for parent in parents for arg in ("-p", parent)))

    def maintainer_commit(self, parent, *, message="Regenerate checked-in list", identity=()):
        self.git("read-tree", parent)
        self.repo.joinpath("generated-list").write_text(parent + "\n")
        self.git("add", "generated-list")
        sha = self.git(*identity, "commit-tree", self.git("write-tree"), "-p", parent, "-m", message)
        self.git("push", "-q", "origin", f"{sha}:refs/heads/maintainer-update/{sha}")
        return sha

    def assert_maintainer_refused(self, *commits, reason, check_tip=""):
        result = self.merge(*(arg for sha in commits for arg in ("--with-commit", sha)))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(reason, result.stderr)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assertEqual(self.remote_ref("refs/heads/train/check-pr-7"), check_tip)
        self.assertFalse(json.loads(self.state_path.read_text()).get("trial_polls"))
        self.assertFalse(list(self.repo.parent.glob("merge-pr.*")))

    def assert_landed_maintainer_chain(self, *commits):
        result = self.merge(*(arg for sha in commits for arg in ("--with-commit", sha)))
        self.assertEqual(result.returncode, 0, result.stderr)
        tip = self.remote_ref("refs/heads/main")
        self.assertEqual(tip, commits[-1])
        self.assertEqual(json.loads(self.state_path.read_text())["trial_sha"], tip)
        self.assertEqual(self.git("merge-base", tip, self.head), self.head)
        self.assertIn(f"maintainer commits: {', '.join(commits)}", result.stdout)
        self.assert_cleaned()

    def diverge(self, *, conflict=False):
        for parent, branch in ((self.base, "main"), (self.head, "head")):
            path = "conflict" if conflict else f"from-{branch}"
            self.git("read-tree", parent)
            self.repo.joinpath(path).write_text(branch + "\n")
            self.git("add", path)
            sha = self.git("commit-tree", self.git("write-tree"), "-p", parent, "-m", f"Change {branch}")
            if branch == "main":
                self.base = sha
                self.git("push", "-q", "origin", f"{sha}:refs/heads/main")
            else:
                self.head = sha
                self.git("push", "-q", "origin", f"{sha}:refs/pull/7/head", f"{sha}:refs/heads/land/delivery")

    def test_prepare_only_then_lands_one_maintainer_commit(self):
        self.diverge()
        result = self.merge("--prepare-only", env={"GIT_AUTHOR_EMAIL": "ambient@example.test",
                                                    "GIT_COMMITTER_EMAIL": "ambient@example.test"})
        self.assertEqual(result.returncode, 0, result.stderr)
        trial = self.remote_ref("refs/heads/train/check-pr-7")
        self.assertIn(f"pushed trial merge {trial}", result.stdout)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assertFalse(json.loads(self.state_path.read_text()).get("trial_polls"))
        self.assertFalse(list(self.repo.parent.glob("merge-pr.*")))
        self.git("fetch", "-q", "origin", trial)
        update = self.maintainer_commit(trial)
        self.assert_landed_maintainer_chain(update)
        self.assertEqual(self.git("show", f"{update}:from-main"), "main")
        self.assertEqual(self.git("show", f"{update}:from-head"), "head")
        self.assertEqual(self.git("show", f"{update}:generated-list"), trial)

    def test_lands_two_maintainer_commits_with_no_prepared_branch(self):
        first = self.maintainer_commit(self.trial_candidate())
        self.assert_landed_maintainer_chain(first, self.maintainer_commit(first))

    def test_check_branch_can_point_at_a_different_verified_trial(self):
        prepared = self.trial_candidate(identity=("-c", "user.name=Different display name"))
        self.git("push", "-q", "origin", f"{prepared}:refs/heads/train/check-pr-7")
        self.assert_landed_maintainer_chain(self.maintainer_commit(self.trial_candidate()))

    def test_check_branch_at_an_unverified_commit_is_not_overwritten(self):
        self.git("push", "-q", "origin", f"{self.head}:refs/heads/train/check-pr-7")
        sha = self.maintainer_commit(self.trial_candidate())
        self.assert_maintainer_refused(sha, reason="check branch train/check-pr-7", check_tip=self.head)

    def test_wrong_parent_for_later_commit_refuses_with_exact_expected_parent(self):
        trial = self.trial_candidate()
        first = self.maintainer_commit(trial)
        sibling = self.git("commit-tree", self.git("write-tree"), "-p", trial, "-m", "Sibling update")
        self.git("push", "-q", "origin", f"{sibling}:refs/heads/sibling-update")
        self.assert_maintainer_refused(first, sibling, reason=f"expected single parent {first}")

    def test_wrong_maintainer_author_or_committer_refuses(self):
        trial = self.trial_candidate()
        for role in ("author", "committer"):
            with self.subTest(role=role):
                sha = self.maintainer_commit(trial, identity=("-c", f"{role}.email=other@example.test"))
                self.assert_maintainer_refused(sha, reason=f"maintainer commit {sha} {role} email")

    def test_closing_keyword_in_maintainer_commit_refuses(self):
        sha = self.maintainer_commit(self.trial_candidate(), message="Regenerate list\n\nCloses #42")
        self.assert_maintainer_refused(sha, reason=f"closing keyword in maintainer commit {sha}")

    def test_maintainer_commit_and_prepare_only_refuse_head_gate(self):
        self.write_state(config_by_ref={})
        for options in (("--with-commit", self.head, "--legacy-merge"), ("--prepare-only",)):
            with self.subTest(options=options):
                result = self.merge(*options)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{options[0]} requires ci_gate 'merged-tree'", result.stderr)
                self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
                self.assert_cleaned()

    def test_with_commit_refuses_partial_or_invalid_sha(self):
        for sha in (self.head[:12], "g" * 40, ""):
            with self.subTest(sha=sha):
                result = self.merge("--with-commit", sha)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("--with-commit requires a full 40-hex SHA", result.stderr)

    def test_maintainer_commit_must_be_fetchable_from_the_remote(self):
        sha = self.git("commit-tree", self.git("write-tree"), "-p", self.trial_candidate(), "-m", "Local update")
        self.assert_maintainer_refused(sha, reason=f"could not fetch maintainer commit {sha}")

    def test_base_moving_during_maintainer_ci_refuses_without_overwriting_new_base(self):
        sha = self.maintainer_commit(self.trial_candidate())
        new_base = self.git("commit-tree", "main^{tree}", "-p", "main", "-m", "Move base during CI")
        self.git("push", "-q", "origin", f"{new_base}:refs/heads/movement")
        self.write_state(move_base=True, movement_oid=new_base)
        result = self.merge("--with-commit", sha)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("base branch 'main' moved", result.stderr)
        self.assertEqual(json.loads(self.state_path.read_text())["trial_sha"], sha)
        self.assertEqual(self.remote_ref("refs/heads/main"), new_base)
        self.assert_cleaned()

    def test_candidate_trial_refuses_wrong_parent_order(self):
        trial = self.trial_candidate(parents=(self.head, self.base))
        self.assert_maintainer_refused(self.maintainer_commit(trial), reason=f"expected parents {self.base} {self.head}")

    def test_candidate_trial_refuses_wrong_tree(self):
        self.repo.joinpath("unexpected").write_text("not in the merge\n")
        self.git("add", "unexpected")
        trial = self.trial_candidate(tree=self.git("write-tree"))
        self.assert_maintainer_refused(self.maintainer_commit(trial), reason=f"trial merge {trial} tree")

    def test_candidate_trial_refuses_wrong_message(self):
        trial = self.trial_candidate(message="Different message")
        self.assert_maintainer_refused(self.maintainer_commit(trial), reason=f"trial merge {trial} message")

    def test_candidate_trial_refuses_wrong_identity(self):
        trial = self.trial_candidate(identity=("-c", "committer.email=other@example.test"))
        self.assert_maintainer_refused(self.maintainer_commit(trial), reason=f"trial merge {trial} committer email")

    def test_candidate_trial_cannot_hide_a_conflict(self):
        self.diverge(conflict=True)
        trial = self.trial_candidate(tree=self.git("write-tree"))
        self.assert_maintainer_refused(self.maintainer_commit(trial), reason="could not verify a clean merged tree")

    def test_lands_exact_trial_after_all_workflows_and_rechecks_reviews(self):
        self.write_state(config_by_ref={"refs/heads/main": {"ci_gate": "merged-tree", "check_branch_prefix": "trials/pr-",
                                                           "required_workflows": ["Tests", "Integration"]}},
                         trial_workflows=["Tests", "Integration"], trial_pending=True)
        sleep = Path(self.env["AFT_GH_SHIMS_DIR"]) / "sleep"
        sleep.write_text(f"#!{sys.executable}\n" + r'''
import json, os, pathlib, sys
with pathlib.Path(os.environ['PR_TEST_STATE']).with_suffix('.calls').open('a') as log:
    log.write(json.dumps({'args': ['sleep', sys.argv[1]]}) + '\n')
''')
        sleep.chmod(0o755)
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        state = json.loads(self.state_path.read_text())
        self.assertEqual(state["trial_polls"], 2)
        self.assertEqual(self.remote_ref("refs/heads/main"), state["trial_sha"])
        self.assertEqual(self.git("--git-dir", str(self.origin), "show", "-s", "--format=%P", state["trial_sha"]),
                         f"{self.base} {self.head}")
        args = [call["args"] for call in self.calls()]
        self.assertEqual([call for call in args if call[0] == "sleep"], [["sleep", "300"]])
        ci_poll = max(i for i, call in enumerate(args) if "event=push" in " ".join(call))
        self.assertTrue(any("reviewThreads" in " ".join(call) for call in args[ci_poll+1:]))
        self.assert_cleaned("trials/pr-")

    def test_moved_pr_head_refuses_and_cleans_up(self):
        self.git("commit", "--allow-empty", "-qm", "Move head during CI")
        self.git("push", "-q", "origin", "HEAD:refs/heads/movement")
        self.write_state(move_head=True, movement_oid=self.git("rev-parse", "HEAD"))
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("PR head changed", result.stderr)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assert_cleaned()

    def test_moved_base_refuses_and_does_not_overwrite_new_tip(self):
        new_base = self.git("commit-tree", "main^{tree}", "-p", "main", "-m", "Move base during CI")
        self.git("push", "-q", "origin", f"{new_base}:refs/heads/movement")
        self.write_state(move_base=True, movement_oid=new_base)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("base branch 'main' moved", result.stderr)
        self.assertEqual(self.remote_ref("refs/heads/main"), new_base)
        self.assert_cleaned()

    def test_red_trial_ci_refuses_and_cleans_up(self):
        self.write_state(trial_conclusion="failure")
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("trial merge workflow 'Tests' run 1 concluded 'failure'", result.stderr)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assert_cleaned()

    def test_trial_refuses_green_workflow_with_missing_or_unsuccessful_required_job(self):
        for result in (None, "skipped", "failure"):
            with self.subTest(result=result):
                self.write_state(trial_jobs={} if result is None else {"Landing policy": result})
                merge = self.merge()
                self.assertNotEqual(merge.returncode, 0)
                self.assertIn("trial merge Tests run 1: required job 'Landing policy' did not succeed", merge.stderr)
                self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
                self.assert_cleaned()

    def test_trial_required_check_list_changes_need_maintainer_acknowledgement(self):
        checks = ".github/required-checks.txt"
        (self.repo / checks).write_text("Unit / Unit tests (Linux)\n")
        self.git("add", checks)
        self.git("commit", "-qm", "Change required checks\n\n" + COAUTHOR)
        self.git("push", "-q", "origin", "HEAD:refs/pull/7/head", "HEAD:refs/heads/land/delivery")
        self.write_state(files=[{"filename": checks}], source_repo="fork/repo",
                         trial_jobs={"Unit / Unit tests (Linux)": "success"})
        merge = self.merge()
        self.assertNotEqual(merge.returncode, 0)
        self.assertIn("--ack-github-changes", merge.stderr)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assert_cleaned()

        merge = self.merge("--ack-github-changes", "Pat: checked the required names")
        self.assertEqual(merge.returncode, 0, merge.stderr)
        self.assertEqual(self.remote_ref("refs/heads/main"), json.loads(self.state_path.read_text())["trial_sha"])
        self.assert_cleaned()

    def test_running_findings_check_times_out_before_trial_push(self):
        self.write_state(
            config_by_ref={"refs/heads/main": {"ci_gate": "merged-tree", "findings_check": "review-findings"}},
            findings_pending_polls=2, findings_pending_conclusion="skipped", findings_conclusion="skipped")
        result = self.merge("--review-wait-seconds", "0")
        self.assertIn("timed out waiting for 'review-findings' check on PR #7", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("pushed trial merge", result.stdout)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assert_cleaned()

    def test_findings_running_after_trial_ci_are_waited_for_and_rechecked(self):
        self.write_state(
            config_by_ref={"refs/heads/main": {"ci_gate": "merged-tree", "findings_check": "review-findings"}},
            findings_base=self.base, findings_conclusion="success", findings_pending_after_trial=True,
            findings_pending_polls=1, findings_finished_conclusion="failure", rerun_conclusion="failure")
        result = self.merge()
        self.assertIn("'review-findings' run 87 rerun concluded 'failure'", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        calls = [" ".join(call["args"]) for call in self.calls()]
        ci_poll = next(i for i, call in enumerate(calls) if "event=push" in call)
        pending, failed = [i for i, call in enumerate(calls) if i > ci_poll and "/check-runs?" in call and "--slurp" in call]
        self.assertTrue(any("reviewThreads" in call for call in calls[pending + 1:failed]))
        self.assert_cleaned()

    def test_trial_uses_checkout_local_identity_without_global_identity(self):
        self.git("config", "--global", "--unset", "user.name")
        self.git("config", "--global", "--unset", "user.email")
        self.git("config", "--local", "user.name", "Fleet Operator")
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        landed = self.remote_ref("refs/heads/main")
        self.assertEqual(self.git("--git-dir", str(self.origin), "show", "-s", "--format=%an <%ae>%n%cn <%ce>", landed),
                         f"Fleet Operator <{OWNER}>\nFleet Operator <{OWNER}>")
        self.assert_cleaned()

    def test_trial_refuses_missing_checkout_identity_before_push(self):
        for scope in ("--local", "--global"):
            for key in ("user.name", "user.email"):
                self.git("config", scope, "--unset", key)
        result = self.merge()
        self.assertIn("set user.name and user.email in the operator checkout", result.stderr)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("pushed trial merge", result.stdout)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assert_cleaned()

    def test_new_thread_during_trial_ci_refuses_and_cleans_up(self):
        self.write_state(thread_after_trial=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("1 unresolved review thread(s)", result.stderr)
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assert_cleaned()

    def test_keyword_in_a_non_head_commit_refuses_before_push(self):
        self.git("commit", "--allow-empty", "-qm", "Implement change", "-m", "Closes example/repo#42")
        offending = self.git("rev-parse", "HEAD")
        self.git("commit", "--allow-empty", "-qm", "Adjust tests")
        self.git("push", "-q", "origin", "HEAD:refs/pull/7/head", "HEAD:refs/heads/land/delivery")
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"closing keyword in commit {offending} on PR #7", result.stderr)
        self.assertFalse(any("event=push" in " ".join(call["args"]) for call in self.calls()))
        self.assertEqual(self.remote_ref("refs/heads/main"), self.base)
        self.assert_cleaned()

    def test_squash_cannot_be_combined_with_trial_ci(self):
        self.write_state(config_by_ref={"refs/heads/main": {"ci_gate": "merged-tree", "merge_method": "squash"}})
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("merged-tree CI cannot be combined with merge_method 'squash'", result.stderr)
        self.assert_cleaned()

    def test_trial_ci_cannot_bypass_enabled_queue(self):
        self.write_state(queue=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("merged-tree CI cannot bypass enabled queue protection", result.stderr)
        self.assert_cleaned()

    def test_draft_refuses_before_creating_trial_branch(self):
        self.write_state(draft=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("PR #7 is a draft", result.stderr)
        self.assertNotIn("pushed trial merge", result.stdout)
        self.assertFalse(any("event=push" in " ".join(call["args"]) for call in self.calls()))
        self.assert_cleaned()


class MergeAdmissionTests(PRFixture):
    def test_queue_admission_preserves_head_pin_and_operator_boundary(self) -> None:
        head = self.git("rev-parse", "HEAD")
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.merges()[0]["args"], ["pr", "merge", "7", "--repo", "example/repo",
                                                  "--match-head-commit", head])
        self.assertEqual(self.merges()[0]["bypass"], "operator")
        self.assertFalse(any("/actions/runs?" in " ".join(call["args"]) for call in self.calls()))

    def test_classic_protection_404_uses_readable_ruleset_checks(self) -> None:
        self.write_state(
            protection_not_found=True,
            branch_rules=[{"type": "required_status_checks", "parameters": {
                "required_status_checks": [{"context": "Ruleset policy"}]}}],
            check_results=[],
            checks_exit_code=8,
            auto_merge=True,
            queue_on_merge=True,
        )
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)
        self.assertIn("required checks still running for #7", result.stderr)
        api_paths = [arg for call in self.calls() for arg in call["args"]
                     if arg.startswith("repos/")]
        self.assertIn("repos/example/repo/rules/branches/main", api_paths)

    def test_classic_404_and_unreadable_rulesets_refuse(self) -> None:
        self.write_state(protection_not_found=True, rules_failure=True, auto_merge=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not read effective ruleset checks", result.stderr)
        self.assertIn("classic branch protection returned 404", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_malformed_classic_required_checks_refuse(self) -> None:
        self.write_state(required_status_checks={"contexts": [""]}, auto_merge=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("malformed branch-protection required checks", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_malformed_ruleset_required_checks_refuse(self) -> None:
        self.write_state(
            branch_rules=[{"type": "required_status_checks", "parameters": {
                "required_status_checks": [{"context": ""}]}}],
            auto_merge=True,
        )
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("malformed effective ruleset checks", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_pending_required_checks_without_auto_merge_refuse_without_waiting(self) -> None:
        self.write_state(checks_pending=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("required checks still running", result.stderr)
        self.assertIn("auto-merge is off", result.stderr)
        self.assertEqual(json.loads(self.state_path.read_text())["check_polls"], 1)
        self.assertEqual(self.merges(), [])

    def test_partial_required_results_leave_missing_contexts_pending(self) -> None:
        self.write_state(
            required_status_checks={"checks": [{"context": "Landing policy"}, {"context": "Tests / Unit"}]},
            branch_rules=[{"type": "required_status_checks", "parameters": {
                "required_status_checks": [{"context": "Tests / Integration"}]}}],
            check_results=[{"name": "Landing policy", "bucket": "skipping"}],
        )
        result = self.merge()
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn("required checks still running", result.stderr)
        self.assertIn("Tests / Unit", result.stderr)
        self.assertIn("Tests / Integration", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_no_reported_required_checks_are_pending_by_name(self) -> None:
        self.write_state(
            required_contexts=["Unit tests", "Integration tests"],
            check_results=[],
            auto_merge=True,
            ghost_enqueue=True,
        )
        result = self.merge(env={"AFT_MERGE_PR_QUEUE_CONFIRM_TIMEOUT_SECONDS": "0"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("required checks still running for #7", result.stderr)
        self.assertIn("confirmed #7 with GitHub", result.stderr)
        state = json.loads(self.state_path.read_text())
        self.assertEqual(state["check_polls"], 2)
        self.assertTrue(state["auto_merge_armed"])
        self.assertEqual(len(self.merges()), 1)

    def test_required_check_protection_read_failure_refuses(self) -> None:
        self.write_state(protection_failure=True, auto_merge=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("could not read branch-protection required checks", result.stderr)
        self.assertIn("base branch 'main'", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_red_required_check_refuses_by_name(self) -> None:
        self.write_state(failed_check="Design gate")
        result = self.merge("--force-reason", "required checks cannot be waived")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Design gate", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_auto_merge_submits_pending_checks_without_waiting(self) -> None:
        self.write_state(checks_pending=True, auto_merge=True)
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(self.state_path.read_text())["check_polls"], 1)
        self.assertIn("--match-head-commit", self.merges()[0]["args"])

    def test_auto_merge_still_refuses_a_red_check_by_name(self) -> None:
        self.write_state(failed_check="Design gate", auto_merge=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Design gate", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_unresolved_threads_refuse_admission(self) -> None:
        self.write_state(unresolved=1, auto_merge_armed=True, queued=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.merges(), [])
        calls = [call["args"] for call in self.calls()]
        self.assertTrue(any("disablePullRequestAutoMerge" in " ".join(args) for args in calls))
        self.assertTrue(any("dequeuePullRequest" in " ".join(args) for args in calls))

    def test_merge_waits_until_greptile_review_of_exact_head_completes(self) -> None:
        self.write_state(greptile_pending_polls=2)
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        state = json.loads(self.state_path.read_text())
        self.assertEqual(state.get("greptile_polls", 0), 3)
        calls = self.calls()
        review_calls = [call for call in calls if "/check-runs?per_page=100" in " ".join(call["args"])]
        self.assertTrue(review_calls)
        self.assertTrue(all(f"/commits/{self.git('rev-parse', 'HEAD')}/check-runs?" in " ".join(call["args"])
                            for call in review_calls))
        merge_index = next(i for i, call in enumerate(calls) if call["args"][:2] == ["pr", "merge"])
        last_review_index = max(i for i, call in enumerate(calls) if "/check-runs?per_page=100" in " ".join(call["args"]))
        self.assertLess(last_review_index, merge_index)

    def test_greptile_review_timeout_refuses_without_submitting(self) -> None:
        self.write_state(greptile_never_completes=True)
        result = self.merge(env={"AFT_MERGE_PR_GREPTILE_TIMEOUT_SECONDS": "0"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Greptile Review did not complete", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_cancelled_or_skipped_greptile_review_refuses(self) -> None:
        for conclusion in ("cancelled", "skipped"):
            with self.subTest(conclusion=conclusion):
                self.write_state(greptile_conclusion=conclusion, greptile_polls=0)
                result = self.merge()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(conclusion, result.stderr)
                self.assertEqual(self.merges(), [])

    def test_neutral_greptile_review_is_accepted(self) -> None:
        self.write_state(greptile_conclusion="neutral")
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)

    def test_armed_pr_is_disarmed_before_greptile_review_wait(self) -> None:
        self.write_state(auto_merge_armed=True, queued=True, greptile_pending_polls=1)
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [call["args"] for call in self.calls()]
        review_index = next(i for i, args in enumerate(calls) if "/check-runs?per_page=100" in " ".join(args))
        dequeue_index = next(i for i, args in enumerate(calls) if "dequeuePullRequest" in " ".join(args))
        disable_index = next(i for i, args in enumerate(calls) if "disablePullRequestAutoMerge" in " ".join(args))
        self.assertLess(dequeue_index, review_index)
        self.assertLess(disable_index, review_index)

    def test_greptile_review_timeout_disarms_armed_pr(self) -> None:
        self.write_state(auto_merge_armed=True, queued=True, greptile_never_completes=True)
        result = self.merge(env={"AFT_MERGE_PR_GREPTILE_TIMEOUT_SECONDS": "0"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Greptile Review did not complete", result.stderr)
        self.assertEqual(self.merges(), [])
        state = json.loads(self.state_path.read_text())
        self.assertEqual(state.get("disabled_auto_merge"), 1)
        self.assertEqual(state.get("dequeued"), 1)
        self.assertFalse(state["auto_merge_armed"])
        self.assertFalse(state["queued"])

    def test_unresolved_thread_on_second_graphql_page_refuses_admission(self) -> None:
        self.write_state(thread_page_two=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unresolved review thread", result.stderr)
        self.assertEqual(self.merges(), [])
        self.assertTrue(any("after=cursor-1" in " ".join(call["args"]) for call in self.calls()))

    def test_post_head_findings_require_acknowledgment(self) -> None:
        self.write_state(findings=True)
        self.assertNotEqual(self.merge().returncode, 0)
        self.assertEqual(self.merges(), [])

    def post_head_reply_and_review(self, author):
        after_head = "2025-01-01T00:00:00Z"
        return ({"id": 12, "pull_request_review_id": 34, "in_reply_to_id": 11,
                 "user": author, "created_at": after_head},
                {"id": 34, "user": author, "state": "COMMENTED", "body": "", "submitted_at": after_head})

    def test_repository_bot_reply_and_wrapper_after_head_do_not_count(self) -> None:
        reply, review = self.post_head_reply_and_review(self.state["author"])
        self.write_state(repo="cortexkit/aft", author={"login": "pr-author"},
                         review_comment_pages=[[reply]], reviews=[review])
        result = self.merge("-R", "cortexkit/aft")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)

    def test_repository_bot_top_level_review_after_head_counts(self) -> None:
        reply, review = self.post_head_reply_and_review(self.state["author"])
        for body, comments in (("One more issue to address", [reply]), ("", [])):
            with self.subTest(body=body):
                self.write_state(repo="cortexkit/aft", author={"login": "pr-author"}, review_comment_pages=[comments],
                                 reviews=[{**review, "body": body}])
                result = self.merge("-R", "cortexkit/aft")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("1 review comment(s)/review(s) are newer", result.stderr)
                self.assertEqual(self.merges(), [])

    def test_top_level_comment_prevents_repository_bot_wrapper_exception(self) -> None:
        reply, review = self.post_head_reply_and_review(self.state["author"])
        for timestamp, count in (("1999-01-01T00:00:00Z", 1), (reply["created_at"], 2)):
            with self.subTest(timestamp=timestamp):
                top_level = {**reply, "id": 10, "in_reply_to_id": None, "created_at": timestamp}
                self.write_state(repo="cortexkit/aft", author={"login": "pr-author"},
                                 review_comment_pages=[[top_level], [reply]], reviews=[review])
                result = self.merge("-R", "cortexkit/aft")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{count} review comment(s)/review(s) are newer", result.stderr)
                self.assertEqual(self.merges(), [])

    def test_other_accounts_reply_after_head_counts(self) -> None:
        for repo, author in (("cortexkit/aft", {"login": "reviewer", "type": "User", "id": 1}),
                             ("cortexkit/aft", {"login": "review-bot[bot]", "type": "Bot", "id": 2}),
                             ("example/repo", self.state["author"])):
            with self.subTest(repo=repo, author=author["login"]):
                reply, review = self.post_head_reply_and_review(author)
                self.write_state(repo=repo, author={"login": "pr-author"},
                                 review_comment_pages=[[reply]], reviews=[review])
                result = self.merge("-R", repo)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("2 review comment(s)/review(s) are newer", result.stderr)
                self.assertEqual(self.merges(), [])

    def test_pr_author_comments_and_reviews_after_head_do_not_count(self) -> None:
        author = {"login": "Pr-Author", "type": "User"}
        reply, review = self.post_head_reply_and_review({"login": "pr-author"})
        top_level = {**reply, "id": 13, "in_reply_to_id": None}
        self.write_state(author=author, review_comment_pages=[[reply, top_level]],
                         reviews=[{**review, "body": "Fixed in the latest push"}])
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)

    def test_another_reviewers_comment_after_head_still_refuses(self) -> None:
        comment, _ = self.post_head_reply_and_review({"login": "reviewer"})
        self.write_state(author={"login": "pr-author"}, review_comment_pages=[[comment]])
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("1 review comment(s)/review(s) are newer", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_unidentifiable_pr_author_refuses_admission(self) -> None:
        for author, reason in ((None, "NoneType"), ({}, "login"),
                               ({"login": "invalid login"}, "could not identify the author")):
            with self.subTest(author=author):
                self.write_state(author=author)
                result = self.merge()
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("REFUSED", result.stderr)
                self.assertIn(reason, result.stderr)
                self.assertEqual(self.merges(), [])

    def test_explicit_findings_acknowledgment_still_works(self) -> None:
        self.write_state(findings=True)
        result = self.merge(env={"AFT_MERGE_PR_ACK_FINDINGS": "resolved and reviewed"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("ACK", result.stdout)

    def test_five_minute_settle_window_is_retained(self) -> None:
        self.write_state(recent=True)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("settle window", result.stderr)

    def test_force_reason_remains_deliberate_admission_override(self) -> None:
        self.write_state(unresolved=1, recent=True, findings=True)
        result = self.merge("--force-reason", "operator reviewed all findings")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("proceeding anyway", result.stdout + result.stderr)

    def test_legacy_requires_explicit_disabled_queue_policy(self) -> None:
        self.write_state(queue=False)
        self.assertNotEqual(self.merge().returncode, 0)
        result = self.merge("--legacy-merge")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--merge", self.merges()[0]["args"])

    def test_force_reason_cannot_bypass_enabled_queue_with_legacy(self) -> None:
        result = self.merge("--legacy-merge", "--force-reason", "not an admin bypass")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.merges(), [])

    def test_unknown_queue_policy_fails_closed(self) -> None:
        self.write_state(queue=None)
        self.assertNotEqual(self.merge("--legacy-merge").returncode, 0)
        self.assertEqual(self.merges(), [])

    def test_accepted_head_change_is_not_force_overridable(self) -> None:
        result = self.merge("--expected-head", "f" * 40, "--force-reason", "cannot waive SHA")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.merges(), [])

    def test_failed_comments_query_is_not_hidden_by_pipeline(self) -> None:
        self.write_state(fail_comments=True)
        self.assertNotEqual(self.merge().returncode, 0)
        self.assertEqual(self.merges(), [])

    def queue_state_reads(self) -> list[int]:
        """Indexes of calls reading mergeability/queue membership."""
        return [i for i, call in enumerate(self.calls()) if "mergeable" in " ".join(call["args"])]

    def merge_indexes(self) -> list[int]:
        return [i for i, call in enumerate(self.calls()) if call["args"][:2] == ["pr", "merge"]]

    def test_fake_gh_rejects_unknown_pull_request_field_like_github(self) -> None:
        query = ("query($owner:String!,$repo:String!,$pr:Int!){repository(owner:$owner,name:$repo){"
                 "pullRequest(number:$pr){state mergeable_state}}}")
        result = subprocess.run(["gh", "api", "graphql", "-f", f"query={query}", "-F", "pr=7"],
                                cwd=self.repo, env=self.env, text=True, capture_output=True)
        self.assertEqual(result.returncode, 1)
        self.assertIn("Field 'mergeable_state' doesn't exist on type 'PullRequest'", result.stderr)

    def test_enqueue_accepted_but_never_in_queue_refuses_and_disarms(self) -> None:
        self.write_state(ghost_enqueue=True)
        # Whole-second deadline arithmetic: 2s guarantees at least two reads.
        result = self.merge(env={"AFT_MERGE_PR_QUEUE_CONFIRM_TIMEOUT_SECONDS": "2",
                                 "AFT_MERGE_PR_QUEUE_CONFIRM_POLL_SECONDS": "0.5"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("PR #7 was submitted but GitHub never listed it in the merge queue", result.stderr)
        self.assertIn("mergeable MERGEABLE", result.stderr)
        self.assertIn("will be added to the merge queue for main when ready", result.stderr)
        self.assertNotIn("resubmitting", result.stderr)
        # A computed mergeability does not explain the missing entry: no retry.
        self.assertEqual(len(self.merges()), 1)
        self.assertGreater(len([i for i in self.queue_state_reads() if i > self.merge_indexes()[0]]), 1)
        state = json.loads(self.state_path.read_text())
        self.assertFalse(state["auto_merge_armed"])
        self.assertEqual(state.get("disabled_auto_merge"), 1)

    def test_unknown_mergeability_after_missing_entry_resubmits_once_then_refuses(self) -> None:
        self.write_state(ghost_enqueue=True, ghost_mergeable="UNKNOWN")
        result = self.merge(env={"AFT_MERGE_PR_QUEUE_CONFIRM_TIMEOUT_SECONDS": "0"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("resubmitting once", result.stderr)
        self.assertIn("PR #7 was submitted but GitHub never listed it in the merge queue", result.stderr)
        self.assertIn("mergeable UNKNOWN", result.stderr)
        self.assertIn("resubmission response:", result.stderr)
        self.assertEqual(len(self.merges()), 2)
        state = json.loads(self.state_path.read_text())
        self.assertFalse(state["auto_merge_armed"])

    def test_resubmission_after_unknown_mergeability_can_enter_queue(self) -> None:
        self.write_state(ghost_merges=1, ghost_mergeable="UNKNOWN", queue_on_merge=True)
        result = self.merge(env={"AFT_MERGE_PR_QUEUE_CONFIRM_TIMEOUT_SECONDS": "0"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("after resubmission", result.stderr)
        self.assertEqual(len(self.merges()), 2)

    def test_unknown_then_mergeable_waits_before_enqueueing(self) -> None:
        self.write_state(mergeable_unknown_reads=2, queue_on_merge=True)
        result = self.merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("waiting for it to be computed", result.stderr)
        merge_index = self.merge_indexes()
        self.assertEqual(len(merge_index), 1)
        self.assertEqual(len([i for i in self.queue_state_reads() if i < merge_index[0]]), 3)

    def test_mergeability_that_stays_unknown_refuses_without_submitting(self) -> None:
        self.write_state(mergeable="UNKNOWN")
        result = self.merge(env={"AFT_MERGE_PR_MERGEABLE_TIMEOUT_SECONDS": "0"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("has not computed mergeability for PR #7", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_queue_entry_on_first_check_needs_no_extra_polling(self) -> None:
        self.write_state(queue_on_merge=True)
        # An extra poll would sleep 30s; the read count below catches it either way.
        result = self.merge(env={"AFT_MERGE_PR_QUEUE_CONFIRM_POLL_SECONDS": "30",
                                 "AFT_MERGE_PR_MERGEABLE_POLL_SECONDS": "30"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("confirmed #7 with GitHub", result.stderr)
        merge_index = self.merge_indexes()
        self.assertEqual(len(merge_index), 1)
        reads = self.queue_state_reads()
        self.assertEqual(len([i for i in reads if i < merge_index[0]]), 1)
        self.assertEqual(len([i for i in reads if i > merge_index[0]]), 1)

    def test_pending_checks_accept_armed_auto_merge_before_queue_entry(self) -> None:
        # With checks still running GitHub only arms auto-merge; the queue entry
        # follows once they pass, so the armed request is the confirmation.
        self.write_state(checks_pending=True, auto_merge=True, ghost_enqueue=True)
        result = self.merge(env={"AFT_MERGE_PR_QUEUE_CONFIRM_TIMEOUT_SECONDS": "0"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("confirmed #7 with GitHub", result.stderr)
        self.assertEqual(len(self.merges()), 1)
        state = json.loads(self.state_path.read_text())
        self.assertTrue(state["auto_merge_armed"])
        # One read at admission and a fresh one at confirmation time.
        self.assertEqual(state["check_polls"], 2)

    def test_checks_finished_before_confirmation_require_a_real_queue_entry(self) -> None:
        # Checks are pending at admission but pass before confirmation; the armed
        # request then has nothing left to wait on, so only a queue entry counts.
        self.write_state(checks_pending=True, auto_merge=True, ghost_enqueue=True, finish_after_polls=1)
        # Whole-second deadline arithmetic: 2s guarantees at least two reads.
        result = self.merge(env={"AFT_MERGE_PR_QUEUE_CONFIRM_TIMEOUT_SECONDS": "2",
                                 "AFT_MERGE_PR_QUEUE_CONFIRM_POLL_SECONDS": "0.5"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("required checks still running for #7", result.stderr)
        self.assertIn("PR #7 was submitted but GitHub never listed it in the merge queue", result.stderr)
        self.assertEqual(len(self.merges()), 1)
        self.assertGreater(len([i for i in self.queue_state_reads() if i > self.merge_indexes()[0]]), 1)
        state = json.loads(self.state_path.read_text())
        self.assertFalse(state["auto_merge_armed"])
        self.assertEqual(state.get("disabled_auto_merge"), 1)

    def thread_reads(self) -> list[int]:
        return [i for i, call in enumerate(self.calls()) if "reviewThreads" in " ".join(call["args"])]

    def test_thread_opened_during_mergeability_wait_refuses_before_submission(self) -> None:
        # The first mergeability read is UNKNOWN; while the script waits for it,
        # a reviewer opens a thread on the same head.
        self.write_state(mergeable_unknown_reads=1, unresolved_after_mergeable_reads=1)
        result = self.merge()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("waiting for it to be computed", result.stderr)
        self.assertIn("1 unresolved review thread(s)", result.stderr)
        self.assertEqual(self.merges(), [])
        first_mergeable_read = self.queue_state_reads()[0]
        self.assertTrue(any(i > first_mergeable_read for i in self.thread_reads()))

    def test_thread_opened_before_resubmission_refuses_without_resubmitting(self) -> None:
        # The first submission never enters the queue with mergeability UNKNOWN,
        # which normally earns one resubmission; a thread opened after the first
        # submission must stop it.
        self.write_state(ghost_enqueue=True, ghost_mergeable="UNKNOWN", unresolved_after_merge_calls=1)
        result = self.merge(env={"AFT_MERGE_PR_QUEUE_CONFIRM_TIMEOUT_SECONDS": "0"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("resubmitting once", result.stderr)
        self.assertIn("1 unresolved review thread(s)", result.stderr)
        self.assertEqual(len(self.merges()), 1)
        self.assertTrue(any(i > self.merge_indexes()[0] for i in self.thread_reads()))
        state = json.loads(self.state_path.read_text())
        self.assertFalse(state["auto_merge_armed"])


class LegacyMergeCITests(PRFixture):
    def setUp(self) -> None:
        super().setUp()
        self.write_state(queue=False)
        self.head = self.git("rev-parse", "HEAD")

    @staticmethod
    def run_result(run_id: int, name: str = "Rust PR advisory", conclusion: str | None = "success",
                   status: str = "completed") -> dict:
        return {"id": run_id, "name": name, "conclusion": conclusion, "status": status}

    def legacy_merge(self, *args: str) -> subprocess.CompletedProcess:
        return self.merge("--legacy-merge", "--expected-head", self.head, *args)

    def assert_refuses(self, diagnostic: str, *args: str) -> None:
        result = self.legacy_merge(*args)
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"merge-pr: REFUSED - {diagnostic}", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_green_workflows_allow_legacy_merge(self) -> None:
        self.write_state(legacy_run_pages=[[
            self.run_result(101, "Tests"), self.run_result(102),
            self.run_result(103, "Optional workflow", "skipped"),
        ]])
        result = self.legacy_merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.merges()[0]["args"], ["pr", "merge", "7", "--repo", "example/repo",
                                                  "--match-head-commit", self.head, "--merge"])

    def test_red_advisory_on_later_page_refuses_even_with_a_successful_run_and_force_reason(self) -> None:
        self.write_state(legacy_run_pages=[
            [self.run_result(101, "Tests"), self.run_result(102)],
            [self.run_result(103, conclusion="failure")],
        ])
        self.assert_refuses("workflow 'Rust PR advisory' run 103: status='completed', conclusion='failure'",
                            "--force-reason", "cannot waive red CI")

    def test_cancelled_duplicate_is_waived_by_success_on_a_later_page(self) -> None:
        self.write_state(legacy_run_pages=[
            [self.run_result(101, "Tests"), self.run_result(102, conclusion="cancelled")],
            [self.run_result(103)],
        ])
        result = self.legacy_merge()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(self.merges()), 1)

    def test_cancelled_only_is_not_waived_by_another_workflow(self) -> None:
        self.write_state(legacy_run_pages=[[
            self.run_result(101, "Tests"), self.run_result(102, conclusion="cancelled"),
        ]])
        self.assert_refuses("workflow 'Rust PR advisory' run 102: status='completed', conclusion='cancelled'")

    def test_queued_in_progress_and_waiting_refuse(self) -> None:
        for status in ("queued", "in_progress", "waiting"):
            with self.subTest(status=status):
                self.write_state(legacy_run_pages=[[
                    self.run_result(101, "Tests"), self.run_result(102, conclusion=None, status=status),
                ]])
                self.assert_refuses(f"workflow 'Rust PR advisory' run 102: status={status!r}, conclusion=None")

    def test_action_required_refuses_as_status_or_conclusion(self) -> None:
        for status, conclusion in (("action_required", None), ("completed", "action_required")):
            with self.subTest(status=status, conclusion=conclusion):
                self.write_state(legacy_run_pages=[[
                    self.run_result(101, "Tests"), self.run_result(102, conclusion=conclusion, status=status),
                ]])
                self.assert_refuses(f"workflow 'Rust PR advisory' run 102: status={status!r}, conclusion={conclusion!r}")

    def test_no_tests_run_refuses(self) -> None:
        self.write_state(legacy_run_pages=[[self.run_result(102)]])
        self.assert_refuses(f"no 'Tests' workflow run found for head {self.head}")

    def test_listing_failure_refuses_even_with_green_output(self) -> None:
        self.write_state(legacy_listing_exit_code=1)
        self.assert_refuses(f"could not list all workflow runs for PR #7 at {self.head}")

    def test_partial_listing_refuses_even_with_green_output(self) -> None:
        self.write_state(legacy_run_count=2)
        self.assert_refuses(f"could not verify all workflow runs for head {self.head}: partial workflow-run listing (1 of 2)")

    def test_land_pr_waits_for_pending_workflows_on_the_pinned_head(self) -> None:
        sleep = Path(self.env["AFT_GH_SHIMS_DIR"]) / "sleep"
        sleep.write_text(f"#!{sys.executable}\n" + r'''
import json, os, pathlib, sys
assert sys.argv[1:] == ['300'], sys.argv
path = pathlib.Path(os.environ['PR_TEST_STATE'])
state = json.loads(path.read_text())
state['legacy_run_pages'] = state.pop('legacy_run_pages_after_wait')
path.write_text(json.dumps(state))
with path.with_suffix('.calls').open('a') as log:
    log.write(json.dumps({'args': ['sleep', '300']}) + '\n')
''')
        sleep.chmod(0o755)
        running = self.run_result(101, "Tests", None, "in_progress")
        for timeout, runs, diagnostic in (
            ("600", [running, self.run_result(102, conclusion="failure")], "conclusion='failure'"),
            ("0", [running], "timed out waiting for legacy CI"),
        ):
            with self.subTest(diagnostic=diagnostic):
                self.write_state(legacy_run_pages=[runs])
                refused = self.run_script("land-pr.sh", "delivery", "--legacy-merge",
                                          env={"LAND_PR_TIMEOUT_SECONDS": timeout})
                self.assertEqual(refused.returncode, 1, refused.stdout + refused.stderr)
                self.assertIn(diagnostic, refused.stderr)
                self.assertEqual(self.merges(), [])
                self.assertFalse(any(call["args"][0] == "sleep" for call in self.calls()))
                self.state = json.loads(self.state_path.read_text())
                self.state_path.with_suffix(".calls").unlink()

        self.write_state(legacy_run_pages=[[running]],
                         legacy_run_pages_after_wait=[[self.run_result(101, "Tests")]])

        result = self.run_script("land-pr.sh", "delivery", "--legacy-merge",
                                 env={"LAND_PR_TIMEOUT_SECONDS": "600"})

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        head = self.git("rev-parse", "HEAD")
        calls = [call["args"] for call in self.calls()]
        listing = ["api", f"repos/example/repo/actions/runs?head_sha={head}&per_page=100", "--paginate", "--slurp"]
        merge = ["pr", "merge", "7", "--repo", "example/repo", "--match-head-commit", head, "--merge"]
        self.assertEqual([args for args in calls if args in (listing, ["sleep", "300"], merge)],
                         [listing, ["sleep", "300"], listing, merge])
        first, second = [i for i, args in enumerate(calls) if args == listing]
        self.assertTrue(any("reviewThreads(first:100" in arg for args in calls[first:second] for arg in args))

    def test_land_pr_rechecks_workflows_after_a_final_short_wait(self) -> None:
        # With under five minutes left, the only wait is shorter than the usual
        # five minutes, and checks that pass during it must still be seen.
        sleep = Path(self.env["AFT_GH_SHIMS_DIR"]) / "sleep"
        sleep.write_text(f"#!{sys.executable}\n" + r'''
import json, os, pathlib, sys
assert len(sys.argv) == 2 and 0 < int(sys.argv[1]) <= 120, sys.argv
path = pathlib.Path(os.environ['PR_TEST_STATE'])
state = json.loads(path.read_text())
state['legacy_run_pages'] = state.pop('legacy_run_pages_after_wait')
path.write_text(json.dumps(state))
with path.with_suffix('.calls').open('a') as log:
    log.write(json.dumps({'args': ['sleep', sys.argv[1]]}) + '\n')
''')
        sleep.chmod(0o755)
        self.write_state(legacy_run_pages=[[self.run_result(101, "Tests", None, "in_progress")]],
                         legacy_run_pages_after_wait=[[self.run_result(101, "Tests")]])

        result = self.run_script("land-pr.sh", "delivery", "--legacy-merge",
                                 env={"LAND_PR_TIMEOUT_SECONDS": "120"})

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        head = self.git("rev-parse", "HEAD")
        calls = [call["args"] for call in self.calls()]
        listing = ["api", f"repos/example/repo/actions/runs?head_sha={head}&per_page=100", "--paginate", "--slurp"]
        merge = ["pr", "merge", "7", "--repo", "example/repo", "--match-head-commit", head, "--merge"]
        kept = [args for args in calls if args in (listing, merge) or args[0] == "sleep"]
        self.assertEqual([args[0] for args in kept], ["api", "sleep", "api", "pr"])
        self.assertEqual(kept[-1], merge)


class DeliveryTests(PRFixture):
    def test_fake_gh_refuses_pr_text_edits_with_manifest_error(self) -> None:
        expected = ('gh-shim: gh_shim_unclassified: verb "pr edit" has no bot-speech route in manifest 18; '
                    'under GH_SHIM_BYPASS=operator gh pr edit admits only label changes')
        for flag in ("--title", "--body"):
            with self.subTest(flag=flag):
                result = subprocess.run(["gh", "pr", "edit", "7", flag, "not allowed"],
                                        cwd=self.repo, env=self.env, text=True, capture_output=True)
                self.assertEqual(result.returncode, 86)
                self.assertEqual(result.stderr.strip(), expected)

    def assert_status_refused(self, values: dict, refusal: str, env: dict | None = None) -> None:
        state = {"rung": "R3", "ambient_credentials": False, "wrong_gh_image": False}
        state.update(values)
        self.write_state(**state)
        result = self.run_script("land-pr.sh", "delivery", env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(refusal, result.stderr)
        self.assertFalse(any(call["args"][:2] == ["pr", "create"] for call in self.calls()))

    def test_governed_gh_status_requires_r3(self) -> None:
        self.assert_status_refused({"rung": "R2"}, "last_rung R3")

    def test_governed_gh_status_rejects_ambient_credentials(self) -> None:
        self.assert_status_refused({"ambient_credentials": True}, "ambient credentials")

    def test_governed_gh_status_must_match_executing_shim(self) -> None:
        self.assert_status_refused({"wrong_gh_image": True}, "does not resolve to the governed gh shim")

    def test_path_must_resolve_to_the_managed_shim_directory(self) -> None:
        other_dir = Path(self.temp.name) / "other-shims"
        other_dir.mkdir()
        image = other_dir / "gh"
        image.write_text("not executed")
        self.assert_status_refused(
            {"status_image": str(image)},
            "does not resolve to the governed gh shim",
            env={"AFT_GH_SHIMS_DIR": str(other_dir)},
        )

    def test_agent_environment_coauthor_allows_landing(self) -> None:
        result = self.run_script("land-pr.sh", "delivery")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn(["--co-author-line"], [call["args"] for call in self.calls()])

    def test_missing_or_foreign_coauthor_refuses_landing(self) -> None:
        for coauthor in ("", "someone <1+someone@users.noreply.github.com>"):
            with self.subTest(coauthor=coauthor):
                result = self.run_script("land-pr.sh", "delivery", env={"AFT_GIT_CO_AUTHOR": coauthor})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("AFT_GIT_CO_AUTHOR must name the alfonso-aft co-author", result.stderr)

    def test_delivery_is_idempotent_and_reports_final_merge_oid(self) -> None:
        result = self.run_script("land-pr.sh", "delivery", env={"GH_SHIM_BYPASS": "operator"})
        self.assertEqual(result.returncode, 0, result.stderr)
        final = result.stdout.strip()
        self.assertEqual(len(final), 40)
        self.assertNotEqual(final, self.git("rev-parse", "HEAD"))
        again = self.run_script("land-pr.sh", "delivery")
        self.assertEqual(again.returncode, 0, again.stderr)
        self.assertEqual(again.stdout.strip(), final)
        created = [call for call in self.calls() if call["args"][:2] == ["pr", "create"]]
        self.assertEqual(len(created), 1)
        self.assertEqual(created[0]["bypass"], "")
        # The design gate exempts the AFT bot by identity, so landing never
        # labels its own PR as an exception to design approval.
        self.assertEqual(json.loads(self.state_path.read_text()).get("labels", []), [])
        self.assertFalse([call for call in self.calls() if call["args"][:2] == ["pr", "edit"]])
        call_args = [call["args"] for call in self.calls()]
        create_index = next(i for i, args in enumerate(call_args) if args[:2] == ["pr", "create"])
        merge_index = next(i for i, args in enumerate(call_args) if args[:2] == ["pr", "merge"])
        self.assertLess(create_index, merge_index)
        self.assertTrue((self.repo / "benchmarks/aft-search/slice-descriptors/land-delivery.json").exists())

    def test_new_thread_after_auto_merge_arming_disables_and_dequeues(self) -> None:
        head = self.prepare_existing_pr_head()
        self.write_state(exists=True, admitted=True, remove=True, queued=True,
                         auto_merge_armed=True, raw_entry_head=True, unresolved_after_admission=True)
        result = self.run_script("land-pr.sh", "delivery")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unresolved review threads", result.stderr)
        self.assertNotIn("merge-pr: REFUSED", result.stderr)
        state = json.loads(self.state_path.read_text())
        self.assertEqual(state.get("disabled_auto_merge"), 1)
        self.assertEqual(state.get("dequeued"), 1)
        self.assertFalse(state["auto_merge_armed"])
        self.assertFalse(state["queued"])
        self.assertEqual(head, self.git("rev-parse", "HEAD"))

    def test_queued_null_admission_fields_do_not_refuse(self) -> None:
        self.prepare_existing_pr_head()
        self.write_state(exists=True, null_admission_then_merge=True)
        result = self.run_script("land-pr.sh", "delivery")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "a" * 40)
        self.assertNotIn("REFUSED", result.stderr)

    def test_landing_helper_finds_unresolved_thread_on_second_graphql_page(self) -> None:
        self.write_state(thread_page_two=True)
        script = ("import sys; sys.path.insert(0, 'scripts/lib'); import land_pr; "
                  "print(land_pr.unresolved_review_threads('example/repo', 7))")
        result = subprocess.run([sys.executable, "-c", script], cwd=self.repo, env=self.env,
                                text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "1")
        self.assertTrue(any("after=cursor-1" in " ".join(call["args"]) for call in self.calls()))

    def test_queue_removal_is_detected_from_membership_without_entry_or_timestamp(self) -> None:
        self.write_state(group="a" * 40)
        script = r'''import sys, time
from pathlib import Path
sys.path.insert(0, 'scripts/lib')
import land_pr
head = 'a' * 40
base = {'state': 'OPEN', 'headRefOid': head, 'baseRefName': 'main',
        'autoMergeRequest': None, 'mergeQueueEntry': None, 'mergeCommit': None,
        'timelineItems': {'nodes': []}}
snapshots = [{**base, 'isInMergeQueue': True}, {**base, 'isInMergeQueue': False}]
def next_snapshot(repo, number):
    return snapshots.pop(0) if snapshots else {**base, 'isInMergeQueue': False}
land_pr.snapshot = next_snapshot
state = {'pr': 7, 'head': head, 'groups': [], 'seen_queued': False, 'removed': False}
try:
    land_pr.wait_merged('example/repo', state, Path('land-state.json'), time.monotonic() + 1, 0)
except ValueError as error:
    print(error)
    sys.exit(0 if str(error).startswith('PR #7 removed from queue:') else 1)
sys.exit(2)
'''
        result = subprocess.run([sys.executable, "-c", script], cwd=self.repo, env=self.env,
                                text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.assertIn("removed from queue", result.stdout)
        self.assertIn("exact failing group/run could not be established", result.stderr)

    def test_merge_found_after_the_deadline_still_reports_its_commit(self) -> None:
        # The last CI wait can use the whole budget before the merge command
        # runs; the merged PR must still be read once and its commit saved.
        script = r'''import json, sys, time
from pathlib import Path
sys.path.insert(0, 'scripts/lib')
import land_pr
head = 'a' * 40
merged = {'state': 'MERGED', 'headRefOid': head, 'baseRefName': 'main',
          'isInMergeQueue': False, 'autoMergeRequest': None, 'mergeQueueEntry': None,
          'mergeCommit': {'oid': 'b' * 40}, 'timelineItems': {'nodes': []}}
land_pr.snapshot = lambda repo, number: merged
state = {'pr': 7, 'head': head}
print(land_pr.wait_merged('example/repo', state, Path('land-state.json'), time.monotonic() - 1, 0))
print(json.loads(Path('land-state.json').read_text())['merge_oid'])
'''
        result = subprocess.run([sys.executable, "-c", script], cwd=self.repo, env=self.env,
                                text=True, capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.assertEqual(result.stdout.split(), ["b" * 40, "b" * 40])

    def test_landing_refuses_when_submission_never_enters_queue(self) -> None:
        self.write_state(ghost_enqueue=True)
        result = self.run_script("land-pr.sh", "delivery",
                                 env={"AFT_MERGE_PR_QUEUE_CONFIRM_TIMEOUT_SECONDS": "0"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("GitHub never listed it in the merge queue", result.stderr)
        self.assertIn("land-pr: REFUSED", result.stderr)
        self.assertNotIn("timed out waiting", result.stderr)

    def test_existing_open_pr_is_reused_and_text_stays_unchanged(self) -> None:
        self.write_state(exists=True)
        result = self.run_script("land-pr.sh", "delivery", "--title", "accepted revision")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(any(call["args"][:2] == ["pr", "create"] for call in self.calls()))
        self.assertFalse(any(call["args"][:2] == ["pr", "edit"] and
                             ("--title" in call["args"] or "--body" in call["args"])
                             for call in self.calls()))
        self.assertIn("leaving its current title and body unchanged", result.stderr)

    def test_new_head_push_disarms_armed_auto_merge_and_dequeues(self) -> None:
        self.write_state(exists=True, auto_merge_armed=True, queued=True)
        result = self.run_script("land-pr.sh", "delivery")
        self.assertEqual(result.returncode, 0, result.stderr)
        state = json.loads(self.state_path.read_text())
        self.assertEqual(state["disabled_auto_merge"], 1)
        self.assertEqual(state["dequeued"], 1)
        self.assertFalse(state["auto_merge_armed"])
        self.assertFalse(state["queued"])
        calls = [call["args"] for call in self.calls()]
        disable_index = next(i for i, args in enumerate(calls) if "disablePullRequestAutoMerge" in " ".join(args))
        merge_index = next(i for i, args in enumerate(calls) if args[:2] == ["pr", "merge"])
        self.assertLess(disable_index, merge_index)

    def test_pr_closed_unmerged_at_another_head_is_superseded_by_a_new_pr(self) -> None:
        self.write_state(abandoned=True)
        result = self.run_script("land-pr.sh", "delivery", "--title", "second attempt")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("already closed or merged", result.stderr)
        self.assertTrue(any(call["args"][:2] == ["pr", "create"] for call in self.calls()))

    def test_new_pr_receives_title_and_body_at_creation(self) -> None:
        body_file = Path(self.temp.name) / "body.md"
        body_file.write_text("first body")
        result = self.run_script("land-pr.sh", "delivery", "--title", "first title",
                                 "--body-file", str(body_file))
        self.assertEqual(result.returncode, 0, result.stderr)
        create = next(call for call in self.calls() if call["args"][:2] == ["pr", "create"])
        self.assertEqual(create["args"][create["args"].index("--title") + 1], "first title")
        self.assertEqual(create["args"][create["args"].index("--body") + 1], "first body")
        self.assertFalse(any(call["args"][:2] == ["pr", "edit"] and
                             ("--title" in call["args"] or "--body" in call["args"])
                             for call in self.calls()))

    def test_delivery_remote_head_change_refuses_stale_admission(self) -> None:
        self.write_state(wrong_head=True)
        result = self.run_script("land-pr.sh", "delivery")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("remote PR head does not match", result.stderr)
        self.assertEqual(self.merges(), [])

    def test_pr_with_non_app_author_is_refused_before_label_or_queue_admission(self) -> None:
        self.write_state(author={"login": "operator", "type": "User", "id": 1})
        result = self.run_script("land-pr.sh", "delivery")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("author is not the aft-alfonso app", result.stderr)
        self.assertFalse(any(call["args"][:2] == ["pr", "edit"] for call in self.calls()))
        self.assertEqual(self.merges(), [])

    def test_unattributed_delivery_is_refused_before_push_or_pr_creation(self) -> None:
        self.git("commit", "--allow-empty", "-qm", "manual without attribution")
        result = self.run_script("land-pr.sh", "delivery")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("missing alfonso-aft", result.stderr)
        self.assertFalse(any(call["args"][:2] == ["pr", "create"] for call in self.calls()))

    def test_queue_removal_reports_exact_run_and_failing_job(self) -> None:
        self.write_state(remove=True)
        result = self.run_script("land-pr.sh", "delivery")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("actions/runs/42", result.stderr)
        self.assertIn("Unit / Unit tests (Linux): failure", result.stderr)

    def test_removal_finds_group_from_artifact_when_entry_head_is_original(self) -> None:
        self.write_state(remove=True, raw_entry_head=True)
        result = self.run_script("land-pr.sh", "delivery")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("actions/runs/42", result.stderr)
        self.assertIn("Unit / Unit tests (Linux): failure", result.stderr)

    def test_wrong_group_context_is_not_attributed_to_removed_pr(self) -> None:
        self.write_state(remove=True, raw_entry_head=True, wrong_context=True)
        result = self.run_script("land-pr.sh", "delivery")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("actions/runs/42", result.stderr)
        self.assertIn("exact failing group/run could not be established", result.stderr)

    def test_stale_failed_group_is_not_attributed_to_new_admission(self) -> None:
        self.write_state(remove=True, stale_run=True)
        result = self.run_script("land-pr.sh", "delivery")
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("actions/runs/42", result.stderr)
        self.assertIn("no stale run attributed", result.stderr)


class ReleaseQueueTests(PRFixture):
    def prepare(self) -> None:
        self.git("checkout", "-q", "main")
        self.write_state(branch="land/release-1.0.1")
        helper = self.repo / "scripts/lib/release_queue.py"
        subprocess.run([sys.executable, str(helper), "start", "1.0.1"], cwd=self.repo,
                       env=self.env, check=True, capture_output=True)
        for crate, name in CARGO_RELEASE_FIXTURES.items():
            path = self.repo / "crates" / crate / "Cargo.toml"
            path.write_text(f'[package]\nname = "{name}"\nversion = "1.0.1"\n')
        self.git("add", "crates")
        self.git("commit", "-qm", "release: v1.0.1\n\n" + COAUTHOR)
        subprocess.run([sys.executable, str(helper), "checkpoint", "1.0.1"], cwd=self.repo,
                       env=self.env, check=True, capture_output=True)
        self.release_head = self.git("rev-parse", "HEAD")
        self.git("checkout", "-q", "main")

    def queue_release(self, *, number: bool = True) -> Path:
        self.prepare()
        branch = "land/release-1.0.1"
        self.git("push", "-q", str(self.origin), branch)
        path = self.repo / ".git/aft-land/release-1.0.1.json"
        path.parent.mkdir()
        delivery = {"repo": "example/repo", "branch": branch, "head": self.release_head,
                    "seen_queued": True}
        if number:
            delivery["pr"] = 7
        path.write_text(json.dumps(delivery))
        self.write_state(exists=True, queued=True)
        return path

    def merge_queued_release(self, *, stale_crate: str | None = None) -> str:
        if stale_crate:
            self.git("merge", "--no-ff", "--no-commit", "land/release-1.0.1")
            self.git("restore", "--source", "HEAD", "--staged", "--worktree", f"crates/{stale_crate}/Cargo.toml")
            self.git("commit", "-qm", "GitHub integration")
        else:
            self.git("merge", "--no-ff", "-qm", "GitHub integration", "land/release-1.0.1")
        oid = self.git("rev-parse", "HEAD")
        self.advance_origin_main()
        self.write_state(merged=True, queued=False, merge_oid=oid)
        return oid

    def advance_origin_main(self) -> None:
        # Move main from the bare repo, leaving the fixture's origin/main stale.
        # Pushing to the fixture origin's path can update origin/main on Git 2.56 and later.
        self.git("--git-dir", str(self.origin), "fetch", "-q", "--no-tags", str(self.repo),
                 "refs/heads/main:refs/heads/main")

    def publish_fixture_tag(self, tag: str, oid: str) -> None:
        self.git("tag", "-a", tag, "-m", tag, oid)
        self.git("push", "-q", "origin", f"refs/tags/{tag}")
        self.git("tag", "-d", tag)

    def test_release_refuses_to_tag_without_previous_published_commits(self) -> None:
        self.queue_release()
        oid = self.merge_queued_release()
        self.git("checkout", "-qb", "earlier-release", self.base)
        for index in range(11):
            self.git("commit", "--allow-empty", "-qm", f"previous release change {index:02}")
        missing = self.git("rev-parse", "HEAD")
        self.publish_fixture_tag("v1.0.0", missing)
        self.git("checkout", "-q", "main")
        self.write_state(published_releases=[{"tag_name": "v1.0.0", "draft": False}])

        result = self.run_script("release.sh", "1.0.1")

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"release commit {oid} does not include published release v1.0.0", result.stderr)
        self.assertIn("previous release change 10", result.stderr)
        self.assertIn("previous release change 01", result.stderr)
        self.assertNotIn("previous release change 00", result.stderr)
        self.assertEqual(self.git("ls-remote", "--tags", "origin", "refs/tags/v1.0.1"), "")

    def test_release_checks_highest_lower_published_version_not_newer_or_draft(self) -> None:
        self.queue_release()
        oid = self.merge_queued_release()
        self.publish_fixture_tag("v1.0.0", self.base)
        self.git("checkout", "-qb", "other-line", self.base)
        self.git("commit", "--allow-empty", "-qm", "not part of this release")
        other = self.git("rev-parse", "HEAD")
        for tag in ("v0.10.0", "v1.0.1-rc.2", "v1.10.0"):
            self.publish_fixture_tag(tag, other)
        self.git("checkout", "-q", "main")
        self.write_state(published_releases=[
            {"tag_name": "v1.10.0", "draft": False},
            {"tag_name": "v1.0.0", "draft": False},
            {"tag_name": "v0.10.0", "draft": False},
            {"tag_name": "v1.0.1-rc.2", "draft": True},
        ])

        result = self.run_script("release.sh", "1.0.1")

        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.git("rev-list", "-n", "1", "v1.0.1"), oid)

    def test_release_recovers_merge_after_landing_was_interrupted_in_queue(self) -> None:
        path = self.queue_release()
        oid = self.merge_queued_release()
        self.assertEqual(self.git("rev-parse", "refs/remotes/origin/main"), self.base)

        # Refuse the tag until a tested run exists, but keep the recovered merge.
        self.write_state(no_tested_run=True)
        result = self.run_script("release.sh", "1.0.1")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("no manual run was made on this source", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v1.0.1"), "")
        self.assertEqual(json.loads(path.read_text())["merge_oid"], oid)
        self.assertEqual(self.calls()[0]["args"][:2], ["api", "graphql"])

        self.write_state(no_tested_run=False)
        result = self.run_script("release.sh", "1.0.1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.git("rev-list", "-n", "1", "v1.0.1"), oid)
        self.assertEqual(self.git("branch", "--show-current"), "main")
        self.assertFalse(any(call["args"][0] == "pr" for call in self.calls()))

    def test_release_recovers_merge_with_only_the_pr_branch_saved(self) -> None:
        path = self.queue_release(number=False)
        oid = self.merge_queued_release()

        self.write_state(no_tested_run=True)
        result = self.run_script("release.sh", "1.0.1")

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("no manual run was made on this source", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v1.0.1"), "")
        self.assertEqual(json.loads(path.read_text())["merge_oid"], oid)
        self.assertEqual(sum(call["args"][:2] == ["api", "graphql"] for call in self.calls()), 1)

    def test_release_refuses_stale_saved_base_when_queued_pr_is_unmerged(self) -> None:
        path = self.queue_release()
        self.git("commit", "--allow-empty", "-qm", "advance main")
        current_main = self.git("rev-parse", "HEAD")
        self.advance_origin_main()

        result = self.run_script("release.sh", "1.0.1", env={"PR_TEST_TOOL_EXIT": "42"})

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"saved release base {self.base} does not match origin/main {current_main}", result.stderr)
        self.assertNotIn("merge_oid", json.loads(path.read_text()))
        self.assertEqual([call["args"][:2] for call in self.calls()], [["api", "graphql"]])

    def test_release_refuses_to_call_checkpoint_stale_when_github_is_unreadable(self) -> None:
        path = self.queue_release()
        self.merge_queued_release()
        self.write_state(release_pr_unreadable=True)

        result = self.run_script("release.sh", "1.0.1", env={"PR_TEST_TOOL_EXIT": "42"})

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("could not read the saved release PR from GitHub", result.stderr)
        self.assertNotIn("stale", result.stderr)
        self.assertNotIn("merge_oid", json.loads(path.read_text()))

    def test_release_does_not_save_recovered_oid_without_both_ancestry_checks(self) -> None:
        path = self.queue_release()
        self.git("commit", "--allow-empty", "-qm", "advance main")
        current_main = self.git("rev-parse", "HEAD")
        self.advance_origin_main()
        self.git("merge", "--no-ff", "-qm", "unpublished merge", "land/release-1.0.1")
        unpublished_merge = self.git("rev-parse", "HEAD")

        for oid in (current_main, unpublished_merge):
            with self.subTest(oid=oid):
                self.write_state(merged=True, queued=False, merge_oid=oid)
                result = self.run_script("release.sh", "1.0.1", env={"PR_TEST_TOOL_EXIT": "42"})
                self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
                self.assertIn(f"merge {oid} does not prove this release landed", result.stderr)
                self.assertNotIn("merge_oid", json.loads(path.read_text()))

    def test_release_refuses_stale_saved_base_before_setup(self) -> None:
        self.prepare()
        self.git("commit", "--allow-empty", "-qm", "advance main")
        current_main = self.git("rev-parse", "HEAD")
        self.advance_origin_main()
        self.assertEqual(self.git("rev-parse", "refs/remotes/origin/main"), self.base)

        result = self.run_script("release.sh", "1.0.1", env={"PR_TEST_TOOL_EXIT": "42"})

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"saved release base {self.base} does not match origin/main {current_main}", result.stderr)
        self.assertIn("scripts/release.sh 1.0.1", result.stderr)
        self.assertFalse(self.state_path.with_suffix(".calls").exists())
        self.assertEqual(self.git("rev-parse", "land/release-1.0.1"), self.release_head)

    def test_release_dry_run_checks_both_landing_preconditions(self) -> None:
        self.prepare()
        coauthor = self.env.pop("AFT_GIT_CO_AUTHOR")
        self.write_state(rung="R2")

        result = self.run_script("release.sh", "1.0.1", "--dry")

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("AFT_GIT_CO_AUTHOR", result.stderr)
        self.assertIn("last_rung R3", result.stderr)
        self.assertNotIn("[DRY RUN]", result.stdout)

        self.write_state(rung="R3")
        result = self.run_script("release.sh", "1.0.1", "--dry", env={"AFT_GIT_CO_AUTHOR": coauthor})
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("[DRY RUN]", result.stdout)
        self.assertEqual([call["args"] for call in self.calls()], [["--status"], ["--status"]])

    def test_new_prerelease_dry_run_uses_only_node_and_cargo_manifests(self) -> None:
        self.git("checkout", "-q", "main")
        self.write_state(branch="main", rung="R3")
        version = "1.0.0-rc.1"
        notes = self.repo / f".alfonso/release-notes/v{version}.md"
        notes.parent.mkdir(parents=True)
        notes.write_text("# AFT 1.0.0-rc.1\n\nRelease candidate.\n")
        self.git("add", ".alfonso")
        self.git("commit", "-qm", "Draft release notes")
        self.advance_origin_main()
        head = self.git("rev-parse", "HEAD")
        bin_dir = self.repo.parent / "bin"
        (bin_dir / "node").unlink()
        for tool in ("bun", "npm"):
            program = bin_dir / tool
            program.write_text('#!/bin/sh\necho "Unexpected package manager: $0" >&2\nexit 99\n')
            program.chmod(0o755)
        result = self.run_script("release.sh", version, "--dry")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"version: 1.0.0 → {version}", result.stdout)
        self.assertIn("Would open the release PR", result.stdout)
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.assertEqual(self.git("tag", "--list", f"v{version}"), "")

    def test_release_tags_final_merge_oid_and_resumes_same_pr(self) -> None:
        self.prepare()
        source = self.release_head
        result = self.run_script("release.sh", "1.0.1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        final = self.git("rev-list", "-n", "1", "v1.0.1")
        self.assertNotEqual(final, source)
        self.assertEqual(final, self.git("rev-parse", "origin/main"))
        self.assertEqual(self.git("branch", "--show-current"), "main")
        self.assertEqual(self.git("status", "--porcelain"), "")
        tested = json.loads((self.state_path.parent / "tested-run-args").read_text())
        self.assertEqual(tested[tested.index("--commit") + 1], final)
        again = self.run_script("release.sh", "1.0.1")
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertEqual(len([call for call in self.calls() if call["args"][:2] == ["pr", "create"]]), 1)

    def test_release_refuses_required_job_failure_before_tagging(self) -> None:
        self.prepare()
        self.write_state(failed_required=True)
        result = self.run_script("release.sh", "1.0.1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Landing policy", result.stderr)
        exists = subprocess.run(["git", "show-ref", "--verify", "--quiet", "refs/tags/v1.0.1"], cwd=self.repo)
        self.assertNotEqual(exists.returncode, 0)
        self.assertEqual(self.git("branch", "--show-current"), "main")
        self.assertEqual(self.git("status", "--porcelain"), "")

    def assert_release_refuses_stale_cargo_version(self, crate: str) -> None:
        self.queue_release()
        oid = self.merge_queued_release(stale_crate=crate)

        result = self.run_script("release.sh", "1.0.1")

        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(f"{oid}: crates/{crate}/Cargo.toml version '1.0.0' does not match release 1.0.1", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v1.0.1"), "")
        self.assertEqual(self.git("ls-remote", "--tags", "origin", "refs/tags/v1.0.1"), "")

    def test_release_refuses_stale_facade_version_at_the_landed_commit(self) -> None:
        self.assert_release_refuses_stale_cargo_version("aft")

    def test_release_refuses_stale_tokenizer_version_at_the_landed_commit(self) -> None:
        self.assert_release_refuses_stale_cargo_version("aft-tokenizer")

    def test_release_refuses_to_tag_a_source_without_a_tested_build_and_resumes_with_one(self) -> None:
        self.prepare()
        self.write_state(no_tested_run=True)
        result = self.run_script("release.sh", "1.0.1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("REFUSED: no manual run was made on this source", result.stderr)
        self.assertIn("v1.0.1 is not tagged: no single tested build of", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v1.0.1"), "")
        self.assertEqual(self.git("ls-remote", "--tags", "origin", "refs/tags/v1.0.1"), "")
        merge = self.git("rev-parse", "origin/main")
        asked = json.loads((self.state_path.parent / "tested-run-args").read_text())
        self.assertEqual(asked[0], "--repo")
        self.assertEqual(asked[2:], ["--commit", merge, "--tag", "v1.0.1"])
        # Keep what the fake GitHub recorded: the release PR is merged by now.
        self.state = json.loads(self.state_path.read_text())
        self.write_state(no_tested_run=False)
        again = self.run_script("release.sh", "1.0.1")
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertEqual(self.git("rev-list", "-n", "1", "v1.0.1"), merge)

    def test_matching_queue_run_tags_without_watching_main_push(self) -> None:
        self.prepare()
        self.write_state(queue_run=True, push_status="in_progress", push_conclusion="")
        result = self.run_script("release.sh", "1.0.1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse((self.state_path.parent / "watched-oid").exists())
        self.assertEqual(self.git("rev-list", "-n", "1", "v1.0.1"), self.git("rev-parse", "origin/main"))
        self.assertEqual(self.git("branch", "--show-current"), "main")

    def test_terminated_release_restores_caller_and_stops_before_tagging(self) -> None:
        self.prepare()
        head = self.git("rev-parse", "HEAD")
        process = subprocess.Popen(["bash", str(self.repo / "scripts/release.sh"), "1.0.1"],
                                   cwd=self.repo, env={**self.env, "PR_TEST_WATCH_BLOCK": "1"},
                                   text=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            deadline = time.monotonic() + 10
            watched = self.state_path.parent / "watched-oid"
            while not watched.exists() and process.poll() is None and time.monotonic() < deadline:
                time.sleep(0.01)
            self.assertTrue(watched.exists(), "release did not reach the injected CI wait")
            process.terminate()
            stdout, stderr = process.communicate(timeout=10)
            self.assertEqual(process.returncode, 130, stdout + stderr)
        finally:
            if process.poll() is None:
                process.kill()
                process.communicate()
        self.assertEqual(self.git("branch", "--show-current"), "main")
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.assertEqual(self.git("worktree", "list", "--porcelain").count("worktree "), 1)
        self.assertEqual(self.git("tag", "--list", "v1.0.1"), "")

    def assert_queue_falls_back(self, condition: str) -> None:
        self.prepare()
        self.write_state(queue_run=True, **{condition: True})
        result = self.run_script("release.sh", "1.0.1")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        watched = self.state_path.parent / "watched-oid"
        self.assertEqual(watched.read_text().strip(), self.git("rev-parse", "origin/main"))

    def test_wrong_queue_sha_waits_for_main_push(self) -> None:
        self.assert_queue_falls_back("queue_wrong_sha")

    def test_missing_queue_context_waits_for_main_push(self) -> None:
        self.assert_queue_falls_back("queue_missing")

    def test_red_queue_context_waits_for_main_push(self) -> None:
        self.assert_queue_falls_back("queue_red")


class ReleaseTagCommitTests(PRFixture):
    """A landed release whose merge run failed in a test can tag a later fix."""

    prepare = ReleaseQueueTests.prepare

    def land_red_release(self, pins: dict | None = None) -> str:
        if pins is not None:
            # The pin file must already exist at the release merge.
            self.git("checkout", "-q", "main")
            (self.repo / "scripts/file-size-pins.json").write_text(json.dumps(pins))
            self.git("add", "scripts/file-size-pins.json")
            self.git("commit", "-qm", "pins\n\n" + COAUTHOR)
            self.git("push", "-q", "origin", "main")
        self.prepare()
        self.write_state(push_conclusion="failure")
        result = self.run_script("release.sh", "1.0.1")
        self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertFalse(self.tagged())
        self.update_state(push_conclusion="success")
        return self.git("rev-parse", "origin/main")

    def update_state(self, **values: object) -> None:
        # Keep what the fake GitHub recorded, such as the merged release PR.
        self.state = json.loads(self.state_path.read_text())
        self.write_state(**values)

    def follow_up(self, files: dict[str, str]) -> str:
        self.git("fetch", "-q", "origin")
        self.git("checkout", "-q", "-B", "follow-up", "origin/main")
        for name, text in files.items():
            path = self.repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
            self.git("add", name)
        self.git("commit", "-qm", "follow-up\n\n" + COAUTHOR)
        self.git("push", "-q", "origin", "HEAD:main")
        sha = self.git("rev-parse", "HEAD")
        self.git("checkout", "-q", "main")
        return sha

    def tagged(self) -> bool:
        exists = subprocess.run(["git", "show-ref", "--verify", "--quiet", "refs/tags/v1.0.1"], cwd=self.repo)
        return exists.returncode == 0

    def test_tags_later_test_only_commit_and_checks_its_own_sha(self) -> None:
        merge = self.land_red_release()
        fix = self.follow_up({"crates/aft/src/subc/consent_tests.rs": "// fixed\n",
                              "crates/aft/tests/integration/search_test.rs": "// fixed\n",
                              "benchmarks/aft-search/slice-descriptors/fix.json": "{}\n"})
        self.update_state(push_run_oid=fix)
        result = self.run_script("release.sh", "1.0.1", "--tag-commit", fix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.git("rev-list", "-n", "1", "v1.0.1"), fix)
        self.assertNotEqual(fix, merge)
        self.assertEqual((self.state_path.parent / "watched-oid").read_text().strip(), fix)
        tested = json.loads((self.state_path.parent / "tested-run-args").read_text())
        self.assertEqual(tested[tested.index("--commit") + 1], fix)

    def test_refuses_follow_up_that_changes_shipped_code(self) -> None:
        self.land_red_release()
        fix = self.follow_up({"crates/aft/src/subc/consent_tests.rs": "// fixed\n",
                              "crates/aft/src/subc/consent.rs": "// changed\n"})
        result = self.run_script("release.sh", "1.0.1", "--tag-commit", fix)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("crates/aft/src/subc/consent.rs", result.stderr)
        self.assertNotIn("consent_tests.rs", result.stderr)
        self.assertFalse(self.tagged())

    def test_size_pins_may_only_shrink(self) -> None:
        self.land_red_release(pins={"a.rs": {"lines": 5100}})
        lowered = self.follow_up({"scripts/file-size-pins.json": json.dumps({"a.rs": {"lines": 5050}})})
        raised = self.follow_up({"scripts/file-size-pins.json": json.dumps({"a.rs": {"lines": 5200}})})
        result = self.run_script("release.sh", "1.0.1", "--tag-commit", raised)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("scripts/file-size-pins.json", result.stderr)
        self.assertFalse(self.tagged())
        self.update_state(push_run_oid=lowered)
        result = self.run_script("release.sh", "1.0.1", "--tag-commit", lowered)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.git("rev-list", "-n", "1", "v1.0.1"), lowered)

    def test_resume_runs_the_helper_of_the_checkout_running_the_release(self) -> None:
        # The release branch carries an older helper than the checkout that
        # resumes it, as when a release-tooling fix lands after the release PR.
        self.prepare()
        self.git("checkout", "-q", "land/release-1.0.1")
        (self.repo / "scripts/lib/release_queue.py").write_text("import sys\nsys.exit('release branch helper ran')\n")
        self.git("add", "scripts/lib/release_queue.py")
        self.git("commit", "-qm", "older helper\n\n" + COAUTHOR)
        checkpoint = self.repo / ".git/aft-release/v1.0.1.json"
        saved = json.loads(checkpoint.read_text())
        saved["release_head"] = self.git("rev-parse", "HEAD")
        checkpoint.write_text(json.dumps(saved))
        self.git("checkout", "-q", "main")
        self.write_state(push_conclusion="failure")
        red = self.run_script("release.sh", "1.0.1")
        self.assertNotIn("release branch helper ran", red.stdout + red.stderr)
        self.assertIn("release-ci-gate: REFUSED", red.stderr)
        fix = self.follow_up({"crates/aft/tests/fix_test.rs": "// fixed\n"})
        self.update_state(push_conclusion="success", push_run_oid=fix)
        result = self.run_script("release.sh", "1.0.1", "--tag-commit", fix)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.git("rev-list", "-n", "1", "v1.0.1"), fix)

    def test_tag_commit_refuses_a_prepared_release_that_has_not_landed(self) -> None:
        self.prepare()
        result = self.run_script("release.sh", "1.0.1", "--tag-commit", self.base)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("needs a release whose PR already landed", result.stderr)
        self.assertFalse(self.state_path.with_suffix(".calls").exists()
                         and any(call["args"][:2] == ["pr", "create"] for call in self.calls()))
        self.assertFalse(self.tagged())

    def test_tag_commit_refuses_a_release_that_has_not_started(self) -> None:
        self.git("checkout", "-q", "main")
        result = self.run_script("release.sh", "1.0.1", "--tag-commit", self.base)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("only resumes a release whose PR already landed", result.stdout + result.stderr)


class ReleaseRetryTests(PRFixture):
    def prepare_retry(self, extra_files: dict[str, str] | None = None) -> list[str]:
        self.git("checkout", "-q", "main")
        notes = self.repo / ".alfonso/release-notes/v1.0.0.md"
        notes.parent.mkdir(parents=True)
        notes.write_text("# v1.0.0\n\nOriginal approved notes for 1.0.0.\n")
        for name, text in (extra_files or {}).items():
            path = self.repo / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        workflows = self.repo / ".github/workflows"
        workflows.mkdir()
        (workflows / "tests.yml").write_text('on:\n  push:\n    branches:\n      - main\n      - "release/**"\n')
        (workflows / "release.yml").write_text("# Fixture fetch: +refs/heads/release/*:refs/remotes/origin/release/*\n"
                                                 "# Fixture tested build: scripts/release-tested-run.py\n")
        self.git("add", ".")
        self.git("commit", "-qm", "approved release inputs")
        self.git("tag", "-a", "v1.0.0", "-m", "failed release")
        self.failed = self.git("rev-parse", "HEAD")
        self.git("push", "-q", "origin", "main", "v1.0.0")
        fixes = []
        for name in ("fix-one", "unrelated-main", "fix-two"):
            (self.repo / name).write_text(name + "\n")
            self.git("add", name)
            self.git("commit", "-qm", name)
            if name != "unrelated-main":
                fixes.append(self.git("rev-parse", "HEAD"))
        self.git("push", "-q", "origin", "main")
        self.write_state(retry_branch="release/1.0")
        return fixes

    def retry(self, fixes: list[str], *extra: str) -> subprocess.CompletedProcess:
        args = ["--retry-from", "v1.0.0", "1.0.1"]
        for fix in fixes:
            args.extend(("--fix", fix))
        return self.run_script("release.sh", *args, *extra)

    def assert_caller_unchanged(self, head: str) -> None:
        self.assertEqual(self.git("branch", "--show-current"), "main")
        self.assertEqual(self.git("rev-parse", "HEAD"), head)
        self.assertEqual(self.git("status", "--porcelain"), "")
        self.assertEqual(self.git("worktree", "list", "--porcelain").count("worktree "), 1)

    def test_retry_picks_only_named_main_fixes_and_reuses_notes(self) -> None:
        fixes = self.prepare_retry()
        head = self.git("rev-parse", "HEAD")
        result = self.retry(fixes)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        released = self.git("rev-list", "-n", "1", "v1.0.1")
        self.assertEqual(released, self.git("rev-parse", "origin/release/1.0"))
        self.assertEqual(len(self.git("rev-list", f"{self.failed}..{released}").splitlines()), 3)
        files = self.git("ls-tree", "--name-only", released).splitlines()
        self.assertIn("fix-one", files)
        self.assertIn("fix-two", files)
        self.assertNotIn("unrelated-main", files)
        for pick, original in zip(self.git("rev-list", "--reverse", f"{self.failed}..{released}").splitlines(), fixes):
            self.assertIn(f"(cherry picked from commit {original})", self.git("show", "-s", "--format=%B", pick))
        self.assertEqual(self.git("show", f"{released}:.alfonso/release-notes/v1.0.1.md"),
                         "# v1.0.1\n\nOriginal approved notes for 1.0.1.\n\n" +
                         "\n".join(f"- {name} ({fix[:12]})" for name, fix in zip(("fix-one", "fix-two"), fixes)))
        self.assert_caller_unchanged(head)
        again = self.retry(fixes)
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertEqual(self.git("rev-parse", "release/1.0"), released)
        self.assert_caller_unchanged(head)

    def test_retry_accepts_a_commit_hook_trailer_on_the_bump(self) -> None:
        # The fixture disables hooks, but a real checkout's prepare-commit-msg
        # hook adds a Co-authored-by trailer to every commit, including the
        # retry's own version bump. The lineage check must still accept it.
        fixes = self.prepare_retry()
        hooks = Path(self.temp.name) / "hooks"
        hooks.mkdir()
        hook = hooks / "prepare-commit-msg"
        hook.write_text('#!/bin/sh\ngit interpret-trailers --in-place --if-exists doNothing '
                        '--trailer "Co-authored-by: alfonso-aft <bot@example.invalid>" "$1"\n')
        hook.chmod(0o755)
        self.git("config", "core.hooksPath", str(hooks))
        result = self.retry(fixes)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        bump = self.git("show", "-s", "--format=%B", "v1.0.1^{commit}")
        self.assertIn("Release-retry-from: v1.0.0", bump)
        self.assertIn("Co-authored-by: alfonso-aft <bot@example.invalid>", bump)

    def test_retry_accepts_a_version_bump_in_a_newly_added_crate(self) -> None:
        # The bump rewrites the version in every crate manifest, including
        # crates added after the retry check was written.
        fixes = self.prepare_retry(
            {"crates/aft-newcrate/Cargo.toml": '[package]\nname = "aft-newcrate"\nversion = "1.0.0"\n'})
        result = self.retry(fixes)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn('version = "1.0.1"', self.git("show", "v1.0.1:crates/aft-newcrate/Cargo.toml"))

    def test_retry_refuses_a_bump_that_changes_a_non_version_file(self) -> None:
        fixes = self.prepare_retry()
        self.env["PR_TEST_SYNC_EXTRA"] = "1"
        result = self.retry(fixes)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("retry bump changes files other than versions and notes", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v1.0.1"), "")

    def test_retry_refuses_fix_not_on_main(self) -> None:
        self.prepare_retry()
        self.git("checkout", "-qb", "unlanded")
        self.git("commit", "--allow-empty", "-qm", "not on main")
        fix = self.git("rev-parse", "HEAD")
        self.git("checkout", "-q", "main")
        head = self.git("rev-parse", "HEAD")
        result = self.retry([fix])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("not already on origin/main", result.stderr)
        self.assert_caller_unchanged(head)

    def test_retry_refuses_dirty_caller(self) -> None:
        fixes = self.prepare_retry()
        (self.repo / "unrelated-main").write_text("uncommitted\n")
        result = self.retry(fixes)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("working tree is not clean", result.stderr)
        self.assertEqual(self.git("branch", "--show-current"), "main")
        self.assertEqual((self.repo / "unrelated-main").read_text(), "uncommitted\n")

    def test_retry_ci_failure_restores_caller_without_tag(self) -> None:
        fixes = self.prepare_retry()
        self.write_state(failed_required=True)
        head = self.git("rev-parse", "HEAD")
        result = self.retry(fixes)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Landing policy", result.stderr)
        self.assert_caller_unchanged(head)
        self.assertEqual(self.git("tag", "--list", "v1.0.1"), "")

    def test_retry_needs_a_tested_build_of_its_own_source(self) -> None:
        fixes = self.prepare_retry()
        self.write_state(no_tested_run=True)
        head = self.git("rev-parse", "HEAD")
        result = self.retry(fixes)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("v1.0.1 is not tagged: no single tested build of", result.stderr)
        self.assertEqual(self.git("tag", "--list", "v1.0.1"), "")
        self.assert_caller_unchanged(head)
        # The release branch is on GitHub by now, so a build can start from it.
        released = self.git("rev-parse", "origin/release/1.0")
        asked = json.loads((self.state_path.parent / "tested-run-args").read_text())
        self.assertEqual(asked[2:], ["--commit", released, "--tag", "v1.0.1"])
        self.write_state(no_tested_run=False)
        again = self.retry(fixes)
        self.assertEqual(again.returncode, 0, again.stdout + again.stderr)
        self.assertEqual(self.git("rev-list", "-n", "1", "v1.0.1"), released)

    def test_retry_refuses_a_release_line_whose_tag_still_builds(self) -> None:
        fixes = self.prepare_retry()
        workflow = self.repo / ".github/workflows/release.yml"
        workflow.write_text("# Fixture fetch: +refs/heads/release/*:refs/remotes/origin/release/*\n")
        self.git("add", str(workflow))
        self.git("commit", "-qm", "a workflow that builds on the tag")
        fixes.append(self.git("rev-parse", "HEAD"))
        self.git("push", "-q", "origin", "main")
        head = self.git("rev-parse", "HEAD")
        result = self.retry(fixes)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("release.yml of this release line still builds on a tag", result.stderr)
        self.assert_caller_unchanged(head)

    def test_retry_refuses_protection_without_changing_settings(self) -> None:
        fixes = self.prepare_retry()
        self.write_state(release_rules=[{"type": "merge_queue"}])
        head = self.git("rev-parse", "HEAD")
        result = self.retry(fixes)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("merge_queue", result.stderr)
        self.assert_caller_unchanged(head)
        self.assertFalse(any(call["args"][:2] == ["pr", "merge"] for call in self.calls()))

    def test_retry_stops_when_release_push_ci_is_not_enabled(self) -> None:
        fixes = self.prepare_retry()
        workflow = self.repo / ".github/workflows/tests.yml"
        workflow.write_text("on:\n  push:\n    branches:\n      - main\n")
        self.git("add", str(workflow))
        self.git("commit", "-qm", "disable release push CI")
        fixes.append(self.git("rev-parse", "HEAD"))
        self.git("push", "-q", "origin", "main")
        head = self.git("rev-parse", "HEAD")
        result = self.retry(fixes)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("tests.yml must enable release/**", result.stderr)
        self.assert_caller_unchanged(head)

    def gate(self, oid: str) -> subprocess.CompletedProcess:
        return self.run_script("release-ci-gate.sh", oid, env={"GITHUB_REPOSITORY": "example/repo"})

    def test_retry_gate_refuses_code_hidden_in_version_bump(self) -> None:
        fixes = self.prepare_retry()
        result = self.retry(fixes)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.git("checkout", "-q", "release/1.0")
        (self.repo / "hidden-code").write_text("not a version change\n")
        self.git("add", "hidden-code")
        self.git("commit", "--amend", "--no-edit", "-q")
        bad = self.git("rev-parse", "HEAD")
        self.git("update-ref", "refs/remotes/origin/release/1.0", bad)
        self.git("checkout", "-q", "main")
        rejected = self.gate(bad)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("files other than versions and notes", rejected.stderr)

    def test_retry_gate_refuses_forged_cherry_pick_trailer(self) -> None:
        fixes = self.prepare_retry()
        result = self.retry(fixes)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        commits = self.git("rev-list", "--reverse", f"{self.failed}..release/1.0").splitlines()
        self.git("checkout", "--detach", "-q", commits[0])
        (self.repo / "fix-one").write_text("forged implementation\n")
        self.git("add", "fix-one")
        self.git("commit", "--amend", "--no-edit", "-q")
        self.git("cherry-pick", commits[1], commits[2])
        bad = self.git("rev-parse", "HEAD")
        self.git("update-ref", "refs/remotes/origin/release/1.0", bad)
        self.git("checkout", "-q", "main")
        rejected = self.gate(bad)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("not an unchanged cherry-pick", rejected.stderr)

    def test_retry_gate_refuses_base_tag_that_differs_from_origin(self) -> None:
        fixes = self.prepare_retry()
        result = self.retry(fixes)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        released = self.git("rev-parse", "release/1.0")
        self.git("tag", "-f", "v1.0.0", "main")
        rejected = self.gate(released)
        self.assertNotEqual(rejected.returncode, 0)
        self.assertIn("differs from its remote peeled SHA", rejected.stderr)

    def test_retry_notes_file_replaces_the_renamed_notes(self) -> None:
        fixes = self.prepare_retry()
        head = self.git("rev-parse", "HEAD")
        notes = Path(self.temp.name) / "patch-notes.md"
        notes.write_text("# v1.0.1\n\nFixes two regressions in 1.0.0.\n")
        result = self.retry(fixes, "--notes-file", str(notes))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        released = self.git("rev-list", "-n", "1", "v1.0.1")
        self.assertEqual(self.git("show", f"{released}:.alfonso/release-notes/v1.0.1.md"),
                         "# v1.0.1\n\nFixes two regressions in 1.0.0.")
        self.assert_caller_unchanged(head)

    def test_retry_refuses_an_empty_notes_file(self) -> None:
        fixes = self.prepare_retry()
        notes = Path(self.temp.name) / "empty-notes.md"
        notes.write_text("\n")
        result = self.retry(fixes, "--notes-file", str(notes))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("--notes-file is empty", result.stderr)
        self.assertNotIn("v1.0.1", self.git("tag", "--list"))

    def test_retry_can_continue_from_a_failed_retry_tag(self) -> None:
        fixes = self.prepare_retry()
        result = self.retry(fixes)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        prior = self.git("rev-parse", "release/1.0")
        (self.repo / "third-fix").write_text("fix for the next attempt\n")
        self.git("add", "third-fix")
        self.git("commit", "-qm", "third fix")
        fix = self.git("rev-parse", "HEAD")
        self.git("push", "-q", "origin", "main")
        next_attempt = self.run_script("release.sh", "--retry-from", "v1.0.1", "1.0.2", "--fix", fix)
        self.assertEqual(next_attempt.returncode, 0, next_attempt.stdout + next_attempt.stderr)
        released = self.git("rev-list", "-n", "1", "v1.0.2")
        self.assertEqual(len(self.git("rev-list", f"{prior}..{released}").splitlines()), 2)
        self.assertIn("- third fix", self.git("show", f"{released}:.alfonso/release-notes/v1.0.2.md"))
        self.assert_caller_unchanged(fix)


class LargePullRequestCommitsTest(unittest.TestCase):
    """GitHub's list of a pull request's commits ends after 250."""

    def check(self, messages):
        commits = [{"sha": f"{n:040x}", "commit": {"message": text}} for n, text in enumerate(messages)]
        head = commits[-1]["sha"]
        info = {"title": "Batch", "body": "", "commits": len(commits),
                "head": {"sha": head}, "base": {"sha": "b" * 40}}

        def api(endpoint, *args):
            if endpoint == "repos/example/repo/pulls/7":
                return info
            if endpoint == "repos/example/repo/pulls/7/commits?per_page=100":
                return [commits[:250]]
            self.assertEqual(endpoint, f"repos/example/repo/compare/{'b' * 40}...{head}?per_page=100")
            self.assertEqual(args, ("--paginate", "--slurp"))
            return [{"commits": commits[at:at + 100]} for at in range(0, len(commits), 100)]

        with mock.patch.object(merge_pr_gates, "api", api):
            merge_pr_gates.check_pr_messages("example/repo", 7, head, "head", "merge")

    def test_every_message_is_read(self):
        self.check(["Step"] * 325)
        with self.assertRaisesRegex(ValueError, "closing keyword in commit"):
            self.check(["Step"] * 300 + ["Fixes #6"] + ["Step"] * 24)


if __name__ == "__main__":
    unittest.main()
