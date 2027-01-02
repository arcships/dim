import assert from 'node:assert/strict';
import {spawnSync} from 'node:child_process';
import {mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {test} from 'node:test';

const root = path.resolve(import.meta.dirname, '..');
const workflowPath = path.join(root, '.github/workflows/image-publish.yml');
const image = 'ghcr.io/arcships/dim';
const skipped = process.platform === 'win32' ? 'image-publish workflow scripts require bash' : false;

const DIGEST_OLD = `sha256:${'1'.repeat(64)}`;
const DIGEST_NEW = `sha256:${'2'.repeat(64)}`;
const DIGEST_OTHER = `sha256:${'3'.repeat(64)}`;
const SOURCE_SHA = 'a'.repeat(40);

function readWorkflow() {
  return readFileSync(workflowPath, 'utf8');
}

function extractJob(workflow, jobName) {
  const marker = `\n  ${jobName}:\n`;
  const start = workflow.indexOf(marker);
  assert.notEqual(start, -1, `missing job ${jobName}`);
  const rest = workflow.slice(start + marker.length);
  const next = rest.search(/^  [A-Za-z0-9_-]+:\n/m);
  return next === -1 ? rest : rest.slice(0, next);
}

function extractStep(workflow, jobName, stepName) {
  const job = extractJob(workflow, jobName);
  const header = `      - name: ${stepName}\n`;
  const start = job.indexOf(header);
  assert.notEqual(start, -1, `missing step ${stepName} in job ${jobName}`);
  const rest = job.slice(start + header.length);
  const next = rest.search(/^      - /m);
  const block = next === -1 ? rest : rest.slice(0, next);
  const runMatch = /^        run: \|\n((?:(?: {10}[^\n]*|)\n)+)/m.exec(block);
  assert.ok(runMatch, `missing bash run block for step ${stepName}`);
  const ifMatch = /^        if: (.+)$/m.exec(block);
  const idMatch = /^        id: (.+)$/m.exec(block);
  return {
    ifExpr: ifMatch ? ifMatch[1].trim() : null,
    id: idMatch ? idMatch[1].trim() : null,
    offset: start,
    script: runMatch[1].replace(/^ {10}/gm, ''),
  };
}

function singlePlatformConfig(version) {
  return {
    config: {
      Labels: {
        'org.opencontainers.image.version': version,
      },
    },
  };
}

function multiPlatformConfig(version) {
  const entry = singlePlatformConfig(version);
  return {'linux/amd64': entry, 'linux/arm64': entry};
}

function parseGithubOutput(filePath) {
  const values = {};
  let content = '';
  try {
    content = readFileSync(filePath, 'utf8');
  } catch {
    return values;
  }
  for (const line of content.split('\n')) {
    if (!line) continue;
    const eq = line.indexOf('=');
    assert.notEqual(eq, -1, `malformed GITHUB_OUTPUT line: ${line}`);
    values[line.slice(0, eq)] = line.slice(eq + 1);
  }
  return values;
}

const fakeDockerSource = `
import {appendFileSync, readFileSync, writeFileSync} from 'node:fs';
import path from 'node:path';

const statePath = process.env.FAKE_DOCKER_STATE;
const logPath = process.env.FAKE_DOCKER_LOG;
const expectedImage = process.env.IMAGE;
const runnerTemp = process.env.RUNNER_TEMP;
const args = process.argv.slice(2);
const state = JSON.parse(readFileSync(statePath, 'utf8'));

const digestPattern = /^sha256:[a-f0-9]{64}$/;

function saveState() {
  writeFileSync(statePath, JSON.stringify(state, null, 2));
}

appendFileSync(logPath, JSON.stringify(args) + '\\n');

function failUnexpected() {
  process.stderr.write('unexpected docker args: ' + JSON.stringify(args) + '\\n');
  process.exit(99);
}

function isExpectedTagRef(ref) {
  return ref.startsWith(expectedImage + ':') && ref.length > expectedImage.length + 1 && !ref.includes('@');
}

function isExpectedDigestRef(ref) {
  if (!ref.startsWith(expectedImage + '@')) return false;
  return digestPattern.test(ref.slice(expectedImage.length + 1));
}

if (
  args.length === 6 &&
  args[0] === 'buildx' &&
  args[1] === 'imagetools' &&
  args[2] === 'inspect' &&
  args[4] === '--format' &&
  args[5] === '{{.Manifest.Digest}}'
) {
  const ref = args[3];
  if (!isExpectedTagRef(ref)) failUnexpected();
  state.inspectDigestCalls = (state.inspectDigestCalls ?? 0) + 1;
  const callIndex = state.inspectDigestCalls;

  if (state.mutateTagOnCall && state.mutateTagOnCall.call === callIndex) {
    state.tags[state.mutateTagOnCall.tag] = state.mutateTagOnCall.digest;
  }
  saveState();

  const callOverride = state.digestCallOverrides?.[String(callIndex)];
  if (callOverride) {
    if (callOverride.stderr) process.stderr.write(callOverride.stderr);
    if (callOverride.stdout) process.stdout.write(callOverride.stdout);
    process.exit(callOverride.status ?? 0);
  }

  const override = state.digestOverrides?.[ref];
  if (override) {
    if (override.stderr) process.stderr.write(override.stderr);
    if (override.stdout) process.stdout.write(override.stdout);
    process.exit(override.status ?? 0);
  }

  if (state.digestStderr) process.stderr.write(state.digestStderr);

  if (Object.prototype.hasOwnProperty.call(state.tags ?? {}, ref)) {
    process.stdout.write(state.tags[ref] + '\\n');
    process.exit(0);
  }

  process.stderr.write((state.notFoundMessage ?? ('ERROR: ' + ref + ': not found')) + '\\n');
  process.exit(1);
}

if (
  args.length === 6 &&
  args[0] === 'buildx' &&
  args[1] === 'imagetools' &&
  args[2] === 'inspect' &&
  args[4] === '--format' &&
  args[5] === '{{json .Image}}'
) {
  const ref = args[3];
  if (!isExpectedDigestRef(ref)) failUnexpected();
  const override = state.imageOverrides?.[ref];
  if (override) {
    if (override.stderr) process.stderr.write(override.stderr);
    if (override.stdout !== undefined) process.stdout.write(override.stdout);
    process.exit(override.status ?? 0);
  }

  if (state.imageStderr) process.stderr.write(state.imageStderr);

  if (Object.prototype.hasOwnProperty.call(state.images ?? {}, ref)) {
    process.stdout.write(JSON.stringify(state.images[ref], null, 2) + '\\n');
    process.exit(0);
  }

  process.stderr.write('ERROR: ' + ref + ': not found\\n');
  process.exit(1);
}

if (
  args.length === 4 &&
  args[0] === 'buildx' &&
  args[1] === 'imagetools' &&
  args[2] === 'inspect'
) {
  const ref = args[3];
  if (!isExpectedTagRef(ref) && !isExpectedDigestRef(ref)) failUnexpected();
  const override = state.rawInspectOverrides?.[ref];
  if (override) {
    if (override.stderr) process.stderr.write(override.stderr);
    if (override.stdout) process.stdout.write(override.stdout);
    process.exit(override.status ?? 0);
  }
  if (Object.prototype.hasOwnProperty.call(state.tags ?? {}, ref) || (state.knownDigests ?? []).includes(ref)) {
    process.stdout.write('Name: ' + ref + '\\n');
    process.exit(0);
  }
  process.stderr.write((state.notFoundMessage ?? ('ERROR: ' + ref + ': not found')) + '\\n');
  process.exit(1);
}

if (
  args.length === 6 &&
  args[0] === 'buildx' &&
  args[1] === 'imagetools' &&
  args[2] === 'create' &&
  args[3] === '-t'
) {
  const targetTag = args[4];
  const sourceRef = args[5];
  if (!isExpectedTagRef(targetTag) || !isExpectedDigestRef(sourceRef)) failUnexpected();
  const digest = sourceRef.slice(expectedImage.length + 1);
  state.tags = state.tags ?? {};
  state.tags[targetTag] = state.postCreateDigest ?? digest;
  saveState();
  process.exit(0);
}

if (args.length === 18 && args[0] === 'buildx' && args[1] === 'build') {
  const expectedFixed = [
    [2, '--platform'],
    [3, 'linux/amd64,linux/arm64'],
    [4, '--push'],
    [5, '--build-arg'],
    [7, '--build-arg'],
    [9, '--provenance=mode=max'],
    [10, '--sbom=true'],
    [11, '--metadata-file'],
    [13, '--tag'],
    [15, '-f'],
    [16, 'docker/Dockerfile'],
    [17, 'staging/image'],
  ];
  for (const [index, value] of expectedFixed) {
    if (args[index] !== value) failUnexpected();
  }
  if (!/^VERSION=.+$/.test(args[6])) failUnexpected();
  if (!/^SOURCE_SHA=[a-f0-9]{40}$/.test(args[8])) failUnexpected();
  const metadataFile = args[12];
  if (path.dirname(metadataFile) !== runnerTemp) failUnexpected();
  const tag = args[14];
  if (!isExpectedTagRef(tag)) failUnexpected();
  const builtDigest = state.builtDigest;
  if (!builtDigest || !digestPattern.test(builtDigest)) failUnexpected();
  writeFileSync(metadataFile, JSON.stringify({'containerimage.digest': builtDigest}) + '\\n');
  state.tags = state.tags ?? {};
  state.tags[tag] = builtDigest;
  state.knownDigests = [...(state.knownDigests ?? []), expectedImage + '@' + builtDigest];
  saveState();
  process.exit(0);
}

failUnexpected();
`;

function createHarness(t, initialState) {
  const tempDir = mkdtempSync(path.join(os.tmpdir(), 'dim-image-publish-test-'));
  t.after(() => rmSync(tempDir, {recursive: true, force: true}));

  const binDir = path.join(tempDir, 'bin');
  mkdirSync(binDir);
  const mockScript = path.join(tempDir, 'fake-docker.mjs');
  const statePath = path.join(tempDir, 'state.json');
  const logPath = path.join(tempDir, 'docker.log');
  const githubOutput = path.join(tempDir, 'github-output');
  const runnerTemp = path.join(tempDir, 'runner-temp');
  mkdirSync(runnerTemp);

  writeFileSync(mockScript, fakeDockerSource);
  writeFileSync(statePath, JSON.stringify(initialState, null, 2));
  writeFileSync(logPath, '');
  writeFileSync(
    path.join(binDir, 'docker'),
    `#!/bin/sh\nexec "${process.execPath}" "${mockScript}" "$@"\n`,
    {mode: 0o755},
  );

  const runScript = (script, extraEnv = {}) => spawnSync('bash', ['--noprofile', '--norc', '-c', script], {
    encoding: 'utf8',
    env: {
      ...process.env,
      PATH: `${binDir}:${process.env.PATH}`,
      IMAGE: image,
      RUNNER_TEMP: runnerTemp,
      GITHUB_OUTPUT: githubOutput,
      FAKE_DOCKER_STATE: statePath,
      FAKE_DOCKER_LOG: logPath,
      ...extraEnv,
    },
  });

  const readLog = () => readFileSync(logPath, 'utf8')
    .trim()
    .split('\n')
    .filter(Boolean)
    .map((line) => JSON.parse(line));

  const readState = () => JSON.parse(readFileSync(statePath, 'utf8'));

  return {runScript, readLog, readState, githubOutput};
}

test('workflow wires optional digest input, preserves default build/dry-run paths, and drops duplicate version logging', () => {
  const workflow = readWorkflow();
  assert.match(workflow, /^      digest:\n        description: .+\n        required: false\n        type: string$/m);

  const buildJob = extractJob(workflow, 'build');
  assert.match(buildJob, /digest: \$\{\{ inputs\.digest \|\| steps\.image\.outputs\.digest \}\}/);

  const verifyStep = extractStep(workflow, 'build', 'Verify the existing version tag digest');
  assert.equal(verifyStep.ifExpr, "${{ inputs.digest != '' }}");

  const refuseStep = extractStep(workflow, 'build', 'Refuse an existing version tag');
  assert.equal(refuseStep.ifExpr, "${{ inputs.publish && inputs.digest == '' }}");

  const localBuild = extractStep(workflow, 'build', 'Build the local image');
  assert.equal(localBuild.ifExpr, '${{ !inputs.publish }}');
  const localAccept = extractStep(workflow, 'build', 'Accept the local image');
  assert.equal(localAccept.ifExpr, '${{ !inputs.publish }}');

  const multiBuild = extractStep(workflow, 'build', 'Build and push the multi-platform image');
  assert.equal(multiBuild.ifExpr, "${{ inputs.publish && inputs.digest == '' }}");
  assert.equal(multiBuild.id, 'image');

  assert.ok(verifyStep.offset < refuseStep.offset, 'verify step must run before refuse step');
  assert.ok(verifyStep.offset < localBuild.offset, 'verify step must run before local build so digest + publish=false fails');
  assert.ok(verifyStep.offset < multiBuild.offset, 'verify step must run before multi-platform build');

  const promoteJob = extractJob(workflow, 'promote');
  assert.equal(promoteJob.includes('Log Docker and Buildx versions'), false);
});

test('promote creates channel tag when absent', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {tags: {}, images: {}});
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(harness.readState().tags[`${image}:alpha`], DIGEST_NEW);
  assert.ok(harness.readLog().some((args) => args[0] === 'buildx' && args[2] === 'create'));
});

for (const [channel, oldVersion, newVersion] of [
  ['alpha', '0.1.0-alpha.45', '0.1.0-alpha.46'],
  ['beta', '0.6.0-beta.1', '0.6.0-beta.2'],
  ['stable', '0.6.0', '0.6.1'],
]) {
  test(`promote advances ${channel} channel from older multi-platform index`, {skip: skipped}, (t) => {
    const workflow = readWorkflow();
    const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
    const harness = createHarness(t, {
      tags: {[`${image}:${channel}`]: DIGEST_OLD},
      images: {[`${image}@${DIGEST_OLD}`]: multiPlatformConfig(oldVersion)},
    });
    const result = harness.runScript(promote.script, {
      CHANNEL: channel,
      RELEASE_TAG: `v${newVersion}`,
      DIGEST: DIGEST_NEW,
    });
    assert.equal(result.status, 0, result.stderr);
    assert.equal(harness.readState().tags[`${image}:${channel}`], DIGEST_NEW);
  });
}

test('promote advances channel from older single-platform image', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {[`${image}:alpha`]: DIGEST_OLD},
    images: {[`${image}@${DIGEST_OLD}`]: singlePlatformConfig('0.1.0-alpha.45')},
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(harness.readState().tags[`${image}:alpha`], DIGEST_NEW);
});

test('promote keeps channel untouched when already at a newer version', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {[`${image}:alpha`]: DIGEST_OLD},
    images: {[`${image}@${DIGEST_OLD}`]: multiPlatformConfig('0.1.0-alpha.47')},
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /Keeping .* at 0\.1\.0-alpha\.47/);
  assert.equal(harness.readState().tags[`${image}:alpha`], DIGEST_OLD);
  assert.equal(harness.readLog().some((args) => args[2] === 'create'), false);
});

test('promote is a no-op when channel already points to target digest', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {[`${image}:alpha`]: DIGEST_NEW},
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(harness.readLog().length, 1);
});

test('promote fails when channel already points to a different digest for the same version', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {[`${image}:alpha`]: DIGEST_OLD},
    images: {[`${image}@${DIGEST_OLD}`]: multiPlatformConfig('0.1.0-alpha.46')},
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /already points to a different digest for 0\.1\.0-alpha\.46/);
  assert.equal(harness.readLog().some((args) => args[2] === 'create'), false);
});

test('promote reports true non-zero jq exit codes on missing label, null json, and malformed json', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const expectedBadJsonExit = spawnSync('jq', ['-er', '.'], {input: '{not-json', encoding: 'utf8'}).status;
  assert.ok(expectedBadJsonExit && expectedBadJsonExit !== 0, 'jq must exit non-zero on malformed json');

  for (const {label, state, expectedExit} of [
    {
      label: 'missing version label',
      state: {
        tags: {[`${image}:alpha`]: DIGEST_OLD},
        images: {[`${image}@${DIGEST_OLD}`]: {'linux/amd64': {config: {Labels: {}}}}},
      },
      expectedExit: 1,
    },
    {
      label: 'null image json',
      state: {
        tags: {[`${image}:alpha`]: DIGEST_OLD},
        images: {[`${image}@${DIGEST_OLD}`]: null},
      },
      expectedExit: 1,
    },
    {
      label: 'malformed image json',
      state: {
        tags: {[`${image}:alpha`]: DIGEST_OLD},
        imageOverrides: {
          [`${image}@${DIGEST_OLD}`]: {status: 0, stdout: '{not-json\n'},
        },
      },
      expectedExit: expectedBadJsonExit,
    },
  ]) {
    const harness = createHarness(t, state);
    const result = harness.runScript(promote.script, {
      CHANNEL: 'alpha',
      RELEASE_TAG: 'v0.1.0-alpha.46',
      DIGEST: DIGEST_NEW,
    });
    assert.notEqual(result.status, 0, label);
    assert.ok(result.stderr.includes(`${image}@${DIGEST_OLD}`), `${label}: stderr should name the ref`);
    assert.match(result.stderr, /org\.opencontainers\.image\.version/, label);
    assert.ok(result.stderr.includes(`(jq exit ${expectedExit})`), `${label}: expected jq exit ${expectedExit}, got:\n${result.stderr}`);
    assert.equal(harness.readLog().some((args) => args[2] === 'create'), false, label);
  }
});

test('promote truncates oversized image config json to 2000 characters in error logs', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const filler = 'x'.repeat(50_000);
  const harness = createHarness(t, {
    tags: {[`${image}:alpha`]: DIGEST_OLD},
    images: {[`${image}@${DIGEST_OLD}`]: {'linux/amd64': {config: {Labels: {padding: filler}}}}},
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /\(jq exit 1\)/);
  assert.match(result.stderr, /truncated from \d+ chars/);
  assert.ok(result.stderr.length < 2600, `expected truncated stderr, got ${result.stderr.length} chars`);
});

test('promote succeeds when docker emits an extra warning line to stderr', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {[`${image}:alpha`]: DIGEST_OLD},
    images: {[`${image}@${DIGEST_OLD}`]: multiPlatformConfig('0.1.0-alpha.45')},
    digestStderr: 'WARNING: experimental buildx notice\n',
    imageStderr: 'WARNING: extra image inspect notice\n',
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.equal(result.status, 0, result.stderr);
  assert.equal(harness.readState().tags[`${image}:alpha`], DIGEST_NEW);
});

for (const [label, stderr, expectedSnippet] of [
  [
    'sub-manifest or config descriptor 404',
    `ERROR: could not fetch content descriptor ${DIGEST_OLD} (application/vnd.oci.image.config.v1+json) from remote: not found\n`,
    'could not fetch content descriptor',
  ],
  [
    'host not found',
    'ERROR: dial tcp: lookup ghcr.io: host not found\n',
    'host not found',
  ],
  [
    'warning containing not found combined with 401',
    'WARNING: credential helper not found\nERROR: failed to authorize: failed to fetch anonymous token: 401 Unauthorized\n',
    '401 Unauthorized',
  ],
  [
    '403 forbidden',
    'ERROR: failed to authorize: 403 Forbidden\n',
    '403 Forbidden',
  ],
]) {
  test(`promote fails closed without writing any tag on ${label}`, {skip: skipped}, (t) => {
    const workflow = readWorkflow();
    const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
    const harness = createHarness(t, {
      digestOverrides: {
        [`${image}:alpha`]: {status: 1, stderr},
      },
    });
    const result = harness.runScript(promote.script, {
      CHANNEL: 'alpha',
      RELEASE_TAG: 'v0.1.0-alpha.46',
      DIGEST: DIGEST_NEW,
    });
    assert.notEqual(result.status, 0, label);
    assert.ok(result.stderr.includes(`${image}:alpha`), label);
    assert.ok(result.stderr.includes(expectedSnippet), `${label}: missing original error:\n${result.stderr}`);
    assert.equal(harness.readLog().some((args) => args[2] === 'create'), false, label);
    assert.equal(harness.readState().tags, undefined, label);
  });
}

test('promote fails and names stdout/stderr when channel digest output is malformed', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    digestOverrides: {
      [`${image}:alpha`]: {
        status: 0,
        stdout: 'Name: ghcr.io/arcships/dim:alpha\n',
        stderr: 'WARNING: unexpected format fallback\n',
      },
    },
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.notEqual(result.status, 0);
  assert.ok(result.stderr.includes(`${image}:alpha`));
  assert.match(result.stderr, /Name: ghcr\.io\/arcships\/dim:alpha/);
  assert.match(result.stderr, /unexpected format fallback/);
});

test('promote fails when channel changes concurrently before create', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {[`${image}:alpha`]: DIGEST_OLD},
    images: {[`${image}@${DIGEST_OLD}`]: multiPlatformConfig('0.1.0-alpha.45')},
    mutateTagOnCall: {call: 2, tag: `${image}:alpha`, digest: DIGEST_OTHER},
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /changed during promotion/);
  assert.equal(harness.readLog().some((args) => args[2] === 'create'), false);
});

test('promote post-check fails clearly when promoted digest does not match', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {},
    postCreateDigest: DIGEST_OTHER,
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.notEqual(result.status, 0);
  assert.ok(result.stderr.includes(DIGEST_NEW));
  assert.ok(result.stderr.includes(DIGEST_OTHER));
});

test('promote post-check preserves original stderr even when tag returns not found after create', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {},
    digestCallOverrides: {
      3: {
        status: 1,
        stderr: `ERROR: ${image}:alpha: not found\n`,
      },
    },
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.notEqual(result.status, 0);
  assert.ok(result.stderr.includes(`ERROR: ${image}:alpha: not found`), result.stderr);
  assert.match(result.stderr, /Failed to inspect .* \(exit 1\)/);
});

test('promote fails with ref and docker stderr when inspecting current image config fails', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const promote = extractStep(workflow, 'promote', 'Move the accepted index to the channel tag');
  const harness = createHarness(t, {
    tags: {[`${image}:alpha`]: DIGEST_OLD},
    imageOverrides: {
      [`${image}@${DIGEST_OLD}`]: {
        status: 1,
        stderr: 'ERROR: unexpected status from GET request: 503 Service Unavailable\n',
      },
    },
  });
  const result = harness.runScript(promote.script, {
    CHANNEL: 'alpha',
    RELEASE_TAG: 'v0.1.0-alpha.46',
    DIGEST: DIGEST_NEW,
  });
  assert.notEqual(result.status, 0);
  assert.ok(result.stderr.includes(`${image}@${DIGEST_OLD}`));
  assert.match(result.stderr, /503 Service Unavailable/);
  assert.equal(harness.readLog().some((args) => args[2] === 'create'), false);
});

test('default build path refuses an existing version tag without building', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const refuse = extractStep(workflow, 'build', 'Refuse an existing version tag');
  const harness = createHarness(t, {
    tags: {[`${image}:0.1.0-alpha.46`]: DIGEST_NEW},
  });
  const result = harness.runScript(refuse.script, {
    VERSION: '0.1.0-alpha.46',
    SOURCE_SHA,
  });
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /already exists/);
  assert.equal(harness.readLog().some((args) => args[1] === 'build'), false);
});

test('default build path builds and pushes when version tag is absent', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const refuse = extractStep(workflow, 'build', 'Refuse an existing version tag');
  const buildAndPush = extractStep(workflow, 'build', 'Build and push the multi-platform image');
  const harness = createHarness(t, {
    tags: {},
    builtDigest: DIGEST_NEW,
  });

  const refuseResult = harness.runScript(refuse.script, {
    VERSION: '0.1.0-alpha.46',
    SOURCE_SHA,
  });
  assert.equal(refuseResult.status, 0, refuseResult.stderr);

  const buildResult = harness.runScript(buildAndPush.script, {
    VERSION: '0.1.0-alpha.46',
    SOURCE_SHA,
  });
  assert.equal(buildResult.status, 0, buildResult.stderr);
  const outputs = parseGithubOutput(harness.githubOutput);
  assert.equal(outputs.digest, DIGEST_NEW);
  assert.equal(harness.readState().tags[`${image}:0.1.0-alpha.46`], DIGEST_NEW);
  assert.ok(harness.readLog().some((args) => args[0] === 'buildx' && args[1] === 'build'));
});

test('explicit digest path verifies matching existing version tag without building', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const verify = extractStep(workflow, 'build', 'Verify the existing version tag digest');
  const harness = createHarness(t, {
    tags: {[`${image}:0.1.0-alpha.46`]: DIGEST_NEW},
    digestStderr: 'WARNING: buildx registry notice\n',
  });
  const result = harness.runScript(verify.script, {
    PUBLISH: 'true',
    EXISTING_DIGEST: DIGEST_NEW,
    VERSION: '0.1.0-alpha.46',
    SOURCE_SHA,
  });
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /Verified existing/);
  assert.equal(harness.readLog().some((args) => args[1] === 'build'), false);
  assert.equal(harness.readLog().some((args) => args[2] === 'create'), false);
});

test('explicit digest path fails when digest mismatches, tag is missing, format is invalid, or publish is false', {skip: skipped}, (t) => {
  const workflow = readWorkflow();
  const verify = extractStep(workflow, 'build', 'Verify the existing version tag digest');

  const noPublish = createHarness(t, {tags: {[`${image}:0.1.0-alpha.46`]: DIGEST_NEW}});
  const noPublishRes = noPublish.runScript(verify.script, {
    PUBLISH: 'false',
    EXISTING_DIGEST: DIGEST_NEW,
    VERSION: '0.1.0-alpha.46',
  });
  assert.notEqual(noPublishRes.status, 0);
  assert.match(noPublishRes.stderr, /requires publish=true/);
  assert.equal(noPublish.readLog().length, 0);

  const badFormat = createHarness(t, {tags: {[`${image}:0.1.0-alpha.46`]: DIGEST_NEW}});
  const badFormatRes = badFormat.runScript(verify.script, {
    PUBLISH: 'true',
    EXISTING_DIGEST: 'sha256:not-valid',
    VERSION: '0.1.0-alpha.46',
  });
  assert.notEqual(badFormatRes.status, 0);
  assert.match(badFormatRes.stderr, /Invalid digest input/);
  assert.equal(badFormat.readLog().length, 0);

  const mismatch = createHarness(t, {tags: {[`${image}:0.1.0-alpha.46`]: DIGEST_OTHER}});
  const mismatchRes = mismatch.runScript(verify.script, {
    PUBLISH: 'true',
    EXISTING_DIGEST: DIGEST_NEW,
    VERSION: '0.1.0-alpha.46',
  });
  assert.notEqual(mismatchRes.status, 0);
  assert.ok(mismatchRes.stderr.includes(DIGEST_OTHER));
  assert.ok(mismatchRes.stderr.includes(DIGEST_NEW));

  const missing = createHarness(t, {tags: {}});
  const missingRes = missing.runScript(verify.script, {
    PUBLISH: 'true',
    EXISTING_DIGEST: DIGEST_NEW,
    VERSION: '0.1.0-alpha.46',
  });
  assert.notEqual(missingRes.status, 0);
  assert.match(missingRes.stderr, /Failed to inspect .* \(exit 1\)/);
  assert.ok(missingRes.stderr.includes(`${image}:0.1.0-alpha.46: not found`));
});

test('fake docker strictly rejects extra build args, wrong create source repo, and unknown flags', {skip: skipped}, (t) => {
  const harness = createHarness(t, {builtDigest: DIGEST_NEW});

  const unknownInspect = harness.runScript(`docker buildx imagetools inspect --unknown-flag ${image}:alpha`);
  assert.equal(unknownInspect.status, 99);
  assert.match(unknownInspect.stderr, /unexpected docker args/);

  const wrongSourceRepo = harness.runScript(
    `docker buildx imagetools create -t ${image}:alpha ghcr.io/other/repo@${DIGEST_NEW}`,
  );
  assert.equal(wrongSourceRepo.status, 99);
  assert.match(wrongSourceRepo.stderr, /unexpected docker args/);

  const bogusBuildFlag = harness.runScript(
    `docker buildx build --platform linux/amd64,linux/arm64 --push --build-arg VERSION=0.1.0-alpha.46 --build-arg SOURCE_SHA=${SOURCE_SHA} --provenance=mode=max --sbom=true --metadata-file "$RUNNER_TEMP/image-metadata.json" --tag ${image}:0.1.0-alpha.46 -f docker/Dockerfile staging/image --bogus`,
  );
  assert.equal(bogusBuildFlag.status, 99);
  assert.match(bogusBuildFlag.stderr, /unexpected docker args/);
});
