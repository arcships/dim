import assert from 'node:assert/strict';
import { test } from 'node:test';
import { rerunFailed } from './ci-rerun.mjs';

const head = 'a'.repeat(40);
const base = 'b'.repeat(40);
const newer = 'c'.repeat(40);
const run = {
  path: '.github/workflows/ci.yml', status: 'completed', conclusion: 'failure', event: 'pull_request',
  head_sha: head, pull_requests: [{ number: 42, base: { sha: newer } }],
};
const pr = { state: 'open', head: { sha: head, repo: { full_name: 'arcships/dim' } }, base: { ref: 'main', sha: base } };
const failedOnly = ['run', 'rerun', '123', '--failed', '--repo', 'arcships/dim'];

function check({ workflow = run, pull = pr, tip = base, step = `Select check groups for 42 at ${base}`, args = ['123'] }, error) {
  const responses = {
    'repos/arcships/dim/actions/runs/123': workflow,
    'repos/arcships/dim/actions/runs/123/attempts/1/jobs': { jobs: [{ name: 'changes', steps: [{ name: step }] }] },
    'repos/arcships/dim/pulls/42': pull,
    'repos/arcships/dim/branches/main': { commit: { sha: tip } },
  };
  const requests = [];
  const gh = (...command) => {
    if (command[0] === 'api' && command.length === 2) return JSON.stringify(responses[command[1]]);
    requests.push(command);
  };
  if (error) {
    assert.throws(() => rerunFailed(args, gh), error);
    assert.deepEqual(requests, []);
  } else {
    assert.match(rerunFailed(args, gh), /actions\/runs\/123/);
    assert.deepEqual(requests, [failedOnly]);
  }
}

test('PR retries use the original event base and the current branch tip even when PR metadata drifts', () => {
  check({});
  check({ tip: newer }, /old snapshot/);
  check({ step: 'Select check groups' }, /original PR base is unknown/);
  check({ pull: { ...pr, head: { ...pr.head, sha: newer } } }, /changed head/);
  check({ pull: { ...pr, state: 'closed' } }, /closed/);
  check({ pull: { ...pr, head: { ...pr.head, repo: { full_name: 'fork/dim' } } } }, /changed head/);
});

test('only failed PR check runs on the current main commit can be retried for main', () => {
  for (const event of ['push', 'schedule', 'workflow_dispatch']) {
    const workflow = { ...run, event, head_branch: 'main' };
    check({ workflow, tip: head });
    check({ workflow, tip: newer }, /Main moved/);
    check({ workflow: { ...workflow, head_branch: 'other' } }, /pull request or main/);
  }
  for (const change of [{ path: '.github/workflows/release.yml' }, { status: 'queued' }, { conclusion: 'success' }, { conclusion: 'cancelled' }]) {
    check({ workflow: { ...run, ...change } }, /completed PR check/);
  }
  for (const args of [[], ['--failed'], ['123', '456']]) check({ args }, /Usage/);
});
