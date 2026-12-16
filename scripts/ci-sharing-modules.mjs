import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { setTimeout } from 'node:timers/promises';

const cwd = path.resolve(import.meta.dirname, '../runtime/native-sharing');
const digest = file => createHash('sha256').update(readFileSync(path.join(cwd, file))).digest('hex');
const before = Object.fromEntries(['go.mod', 'go.sum'].map(file => [file, digest(file)]));
const options = { cwd, stdio: 'inherit' };
const env = { ...process.env, GOTOOLCHAIN: 'local' };
const download = () => execFileSync('go', ['mod', 'download'], { ...options, env });

try {
  download();
} catch (error) {
  if (!error.status) throw error;
  await setTimeout(3000);
  download();
}
execFileSync('go', ['mod', 'verify'], { ...options, env: { ...env, GOPROXY: 'off' } });
for (const [file, hash] of Object.entries(before)) {
  assert.equal(digest(file), hash, `go mod download drifted ${file}; commit the module file update`);
}
