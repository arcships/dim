import { execFileSync } from 'node:child_process';

const repository = 'arcships/dim';

function github(...args) {
  return execFileSync('gh', args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] });
}

export function rerunFailed(args, gh = github) {
  const [id] = args;
  if (args.length !== 1 || !/^[1-9]\d*$/.test(id)) {
    throw new Error('Usage: node scripts/ci-rerun.mjs RUN_ID (the number after /actions/runs/ in the URL)');
  }
  const get = path => JSON.parse(gh('api', `repos/${repository}/${path}`));
  const runPath = `actions/runs/${id}`;
  const run = get(runPath);
  if (run.path !== '.github/workflows/ci.yml' || run.status !== 'completed' || run.conclusion !== 'failure') {
    throw new Error('Choose a completed PR check run with a failure.');
  }

  const tip = branch => get(`branches/${encodeURIComponent(branch)}`).commit.sha;
  if (run.event === 'pull_request') {
    const { jobs } = get(`${runPath}/attempts/1/jobs`);
    const changes = jobs.find(job => job.name === 'changes');
    const snapshot = changes?.steps.map(step => /^Select check groups for (\d+) at ([0-9a-f]{40})$/.exec(step.name)).find(Boolean);
    if (!snapshot) {
      throw new Error('The original PR base is unknown. Push a fresh commit to trigger a new PR check.');
    }
    const [, number, base] = snapshot;
    const pr = get(`pulls/${number}`);
    if (pr.state !== 'open' || pr.head.repo?.full_name !== repository || pr.head.sha !== run.head_sha) {
      throw new Error(`PR #${number} closed or changed head. Check the latest run for the current commit.`);
    }
    if (tip(pr.base.ref) !== base) {
      throw new Error(`PR #${number} ran against ${base}. Update the PR branch to include the latest base and push it. A rerun would reuse the old snapshot.`);
    }
  } else {
    if (run.head_branch !== 'main' || !['push', 'schedule', 'workflow_dispatch'].includes(run.event)) {
      throw new Error('Choose a PR check run for a pull request or main.');
    }
    if (tip('main') !== run.head_sha) {
      throw new Error(`Main moved since ${run.head_sha}. Check the latest run or use gh workflow run ci.yml --ref main.`);
    }
  }
  gh('run', 'rerun', id, '--failed', '--repo', repository);
  return `Requested failed jobs and their dependents on ${run.head_sha}: https://github.com/${repository}/actions/runs/${id}`;
}

if (import.meta.main) {
  try {
    console.log(rerunFailed(process.argv.slice(2)));
  } catch (error) {
    console.error(error.message);
    process.exitCode = 1;
  }
}
