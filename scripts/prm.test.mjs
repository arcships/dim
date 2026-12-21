import assert from 'node:assert/strict';
import test from 'node:test';
import {
  computePriority,
  detectSiblingOverlaps,
  evaluateTriggers,
  extractAuthorActivity,
  renderBrief,
  validatePublish,
} from './prm.mjs';

const HEAD_A = 'a'.repeat(40);
const HEAD_B = 'b'.repeat(40);
const HEAD_C = 'c'.repeat(40);

function basePr(overrides = {}) {
  return {
    number: 100,
    isDraft: false,
    author: { __typename: 'User', login: 'alice' },
    headRefOid: HEAD_A,
    baseRefName: 'main',
    comments: { nodes: [] },
    reviewThreads: { nodes: [] },
    reviews: { nodes: [] },
    timelineItems: { nodes: [] },
    ...overrides,
  };
}

function baseRecord(overrides = {}) {
  return {
    number: 100,
    author: 'alice',
    own: false,
    status: 'covered',
    lastVerified: { head: HEAD_A, at: '2026-12-20T00:00:00Z', snapshotAt: '2026-12-20T00:00:00Z' },
    observed: { baseRef: 'main', draft: false, myStanding: null },
    rcHeads: [],
    ciSeen: {},
    ...overrides,
  };
}

test('peer comments and CI failures do not retrigger review on another author PR', () => {
  const pr = basePr({
    comments: {
      nodes: [
        { author: { __typename: 'User', login: 'peer-reviewer' }, createdAt: '2026-12-20T01:00:00Z', url: 'u1', bodyText: 'confirmed blocker' },
      ],
    },
  });
  const record = baseRecord();
  const authorActs = extractAuthorActivity(pr, 'reviewer-a', '2026-12-20T00:00:00Z');
  const res = evaluateTriggers({
    record,
    pr,
    actor: 'reviewer-a',
    nowIso: '2026-12-20T02:00:00Z',
    ci: { commit: HEAD_A, failing: [{ name: 'linux' }], pending: 0 },
    authorActs,
    otherActs: [{ kind: 'comment', who: 'peer-reviewer', at: '2026-12-20T01:00:00Z', url: 'u1', text: 'confirmed' }],
  });
  assert.deepEqual(res.triggers, []);
  assert.equal(res.needsHumanReason, null);
});

test('author reply triggers review on existing head', () => {
  const pr = basePr({
    comments: {
      nodes: [
        { author: { __typename: 'User', login: 'alice' }, createdAt: '2026-12-20T01:00:00Z', url: 'u2', bodyText: 'Can you clarify option A?' },
      ],
    },
  });
  const authorActs = extractAuthorActivity(pr, 'reviewer-a', '2026-12-20T00:00:00Z');
  const res = evaluateTriggers({
    record: baseRecord(),
    pr,
    actor: 'reviewer-a',
    nowIso: '2026-12-20T02:00:00Z',
    ci: { commit: HEAD_A, failing: [], pending: 0 },
    authorActs,
    otherActs: authorActs,
  });
  assert.deepEqual(res.triggers, ['author_reply x1']);
  assert.equal(res.needsHumanReason, null);
});

test('two-round convergence stop escalates PR to needs_human instead of queuing round 3', () => {
  const pr = basePr({ headRefOid: HEAD_C });
  const record = baseRecord({
    lastVerified: { head: HEAD_B, at: '2026-12-20T01:00:00Z', snapshotAt: '2026-12-20T01:00:00Z' },
    rcHeads: [HEAD_A, HEAD_B],
  });
  const res = evaluateTriggers({
    record,
    pr,
    actor: 'reviewer-a',
    nowIso: '2026-12-20T02:00:00Z',
    ci: { commit: HEAD_C, failing: [], pending: 0 },
    authorActs: [],
    otherActs: [],
    maxRcRounds: 2,
  });
  assert.match(res.needsHumanReason || '', /2-round convergence limit/);
});

test('needs_human decision PR stays paused until a non-author maintainer replies', () => {
  const record = baseRecord({
    status: 'needs_human',
    decisionPending: true,
    needsHumanReason: 'awaiting API shape decision',
    needsHumanSince: '2026-12-20T01:00:00Z',
  });
  const paused = evaluateTriggers({
    record,
    pr: basePr(),
    actor: 'reviewer-a',
    nowIso: '2026-12-20T02:00:00Z',
    ci: { commit: HEAD_A, failing: [], pending: 0 },
    authorActs: [{ kind: 'comment', who: 'alice', at: '2026-12-20T01:30:00Z', url: 'u', text: 'bump' }],
    otherActs: [{ kind: 'comment', who: 'alice', at: '2026-12-20T01:30:00Z', url: 'u', text: 'bump' }],
  });
  assert.deepEqual(paused.triggers, []);
  assert.equal(paused.needsHumanReason, 'awaiting API shape decision');

  const resumed = evaluateTriggers({
    record,
    pr: basePr(),
    actor: 'reviewer-a',
    nowIso: '2026-12-20T03:00:00Z',
    ci: { commit: HEAD_A, failing: [], pending: 0 },
    authorActs: [],
    otherActs: [{ kind: 'comment', who: 'maintainer', at: '2026-12-20T02:30:00Z', url: 'u', text: 'Option A looks good' }],
  });
  assert.deepEqual(resumed.triggers, ['maintainer_decision_reply']);
  assert.equal(resumed.needsHumanReason, null);
  assert.equal(computePriority({ ...record, triggers: resumed.triggers }), 0);
});

test('validatePublish blocks repeat same-head formal verdicts and allows needs_decision COMMENT', () => {
  const record = baseRecord();
  const existing = [{ id: 1, user: { login: 'reviewer-a' }, commit_id: HEAD_A, state: 'CHANGES_REQUESTED', html_url: 'https://example/1' }];

  const dupRc = validatePublish({
    record,
    actor: 'reviewer-a',
    event: 'REQUEST_CHANGES',
    head: HEAD_A,
    existingReviews: existing,
  });
  assert.equal(dupRc.ok, false);
  assert.match(dupRc.error, /one-review-per-head/);

  const override = validatePublish({
    record,
    actor: 'reviewer-a',
    event: 'REQUEST_CHANGES',
    head: HEAD_A,
    existingReviews: existing,
    allowSameHead: true,
  });
  assert.equal(override.ok, true);

  const flipToApprove = validatePublish({
    record,
    actor: 'reviewer-a',
    event: 'APPROVE',
    head: HEAD_A,
    existingReviews: existing,
  });
  assert.equal(flipToApprove.ok, true);

  const needsDecision = validatePublish({
    record,
    actor: 'reviewer-a',
    event: 'COMMENT',
    outcome: 'needs_decision',
    head: HEAD_A,
    existingReviews: [],
  });
  assert.equal(needsDecision.ok, true);
  assert.equal(needsDecision.outcome, 'needs_decision');

  const dupDecision = validatePublish({
    record: baseRecord({ decisionPending: true, lastReviewed: { head: HEAD_A } }),
    actor: 'reviewer-a',
    event: 'COMMENT',
    outcome: 'needs_decision',
    head: HEAD_A,
    existingReviews: [],
  });
  assert.equal(dupDecision.ok, false);
  assert.match(dupDecision.error, /needs_decision/);

  const selfApprove = validatePublish({
    record: baseRecord({ author: 'reviewer-a' }),
    actor: 'reviewer-a',
    event: 'APPROVE',
    head: HEAD_A,
    existingReviews: [],
  });
  assert.equal(selfApprove.ok, false);
});

test('detectSiblingOverlaps ranks overlapping open PRs by shared file count', () => {
  const map = new Map([
    ['100', ['a.rs', 'b.rs', 'c.rs']],
    ['101', ['x.rs']],
    ['102', ['b.rs']],
    ['103', ['a.rs', 'c.rs', 'z.rs']],
  ]);
  const overlaps = detectSiblingOverlaps(100, map);
  assert.deepEqual(overlaps, [
    { pr: 103, sharedCount: 2, sample: ['a.rs', 'c.rs'] },
    { pr: 102, sharedCount: 1, sample: ['b.rs'] },
  ]);
});

test('renderBrief stays concise and surfaces pure rebase and sibling overlaps', () => {
  const text = renderBrief({
    prNumber: 42,
    title: 'fix(cli): clarify error',
    url: 'https://github.com/arcships/dim/pull/42',
    author: 'alice',
    own: false,
    cross: false,
    headRepo: 'arcships/dim',
    headRef: 'fix/error',
    head: HEAD_B,
    baseRef: 'main',
    base: HEAD_A,
    mergeBase: HEAD_A,
    commitCount: '1',
    diffstat: '1 file changed, 5 insertions(+)',
    round: 2,
    lastReviewed: { decision: 'APPROVED', head: HEAD_A, url: 'https://example/r1' },
    rcRounds: 0,
    maxRcRounds: 2,
    patchEquivalent: true,
    incrementStat: 'no content change',
    triggers: ['new_head aaaaaaa->bbbbbbb'],
    authorActivity: [],
    localMergeProbe: 'clean (tree 1234567)',
    siblingOverlaps: [{ pr: 45, sharedCount: 1, sample: ['crates/dim-cli/src/lib.rs'] }],
    ciSummary: 'passing',
    worktree: '/tmp/wt/pr-42',
    runDir: '/tmp/runs/pr-42',
    actor: 'reviewer-a',
    generatedAt: '2026-12-21T00:00:00Z',
  });
  assert.match(text, /PURE_REBASE_EQUIVALENT/);
  assert.match(text, /#45 \(1 files: crates\/dim-cli\/src\/lib\.rs\)/);
  assert.match(text, /AI review on behalf of @reviewer-a/);
  assert.ok(text.split('\n').length < 40);
});
