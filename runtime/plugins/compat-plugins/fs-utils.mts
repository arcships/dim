import { spawn } from 'node:child_process'
import crypto from 'node:crypto'
import fs from 'node:fs/promises'
import path from 'node:path'
import { CompatError } from './types.mts'

const MAX_NAME_LEN = 128
const VALID_NAME_RE = /^[A-Za-z0-9._-]+$/
const DEFAULT_GIT_TIMEOUT_MS = 120_000
const MAX_GIT_OUTPUT_BYTES = 1024 * 1024

export function isRecord(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
}

export function validatePluginName(raw: unknown, field = 'name'): string {
  if (typeof raw !== 'string') {
    throw new CompatError('invalid_manifest', `${field} must be a non-empty string`)
  }
  const trimmed = raw.trim()
  if (
    trimmed.length === 0 ||
    trimmed.length > MAX_NAME_LEN ||
    trimmed === '.' ||
    trimmed === '..' ||
    !VALID_NAME_RE.test(trimmed)
  ) {
    throw new CompatError(
      'invalid_manifest',
      `${field} ${JSON.stringify(raw)} must match [A-Za-z0-9._-] and be 1..=${MAX_NAME_LEN} chars`,
    )
  }
  return trimmed
}

export function validateCatalogName(raw: unknown, field = 'name'): string {
  return validatePluginName(raw, field)
}

export async function pathExists(target: string): Promise<boolean> {
  try {
    await fs.lstat(target)
    return true
  } catch {
    return false
  }
}

export async function statKind(target: string): Promise<'file' | 'dir' | 'other' | 'missing'> {
  try {
    const stats = await fs.stat(target)
    if (stats.isDirectory()) return 'dir'
    if (stats.isFile()) return 'file'
    return 'other'
  } catch {
    return 'missing'
  }
}

export function isPathInside(rootReal: string, candidateReal: string): boolean {
  const rel = path.relative(rootReal, candidateReal)
  return rel === '' || (!rel.startsWith('..') && !path.isAbsolute(rel))
}

export async function resolveInsideRoot(
  rootReal: string,
  relativePath: string,
  field: string,
): Promise<string> {
  const trimmed = relativePath.trim()
  if (trimmed.length === 0 || path.isAbsolute(trimmed)) {
    throw new CompatError('invalid_path', `${field} must be a relative path inside the plugin root`)
  }
  const joined = path.resolve(rootReal, trimmed)
  if (!isPathInside(rootReal, joined)) {
    throw new CompatError('invalid_path', `${field} escapes the plugin root`)
  }
  let resolved: string
  try {
    resolved = await fs.realpath(joined)
  } catch {
    throw new CompatError('invalid_path', `${field} does not exist: ${relativePath}`)
  }
  if (!isPathInside(rootReal, resolved)) {
    throw new CompatError('invalid_path', `${field} symlink escapes the plugin root`)
  }
  return resolved
}

export async function assertTreeConfined(rootDir: string): Promise<void> {
  const rootReal = await fs.realpath(rootDir)
  const visited = new Set<string>([rootReal])
  const stack: string[] = [rootDir]
  while (stack.length > 0) {
    const current = stack.pop()!
    const entries = await fs.readdir(current, { withFileTypes: true })
    for (const entry of entries) {
      const full = path.join(current, entry.name)
      if (entry.isSymbolicLink()) {
        let resolved: string
        try {
          resolved = await fs.realpath(full)
        } catch {
          throw new CompatError('invalid_package', `broken symlink in package: ${path.relative(rootDir, full)}`)
        }
        if (!isPathInside(rootReal, resolved)) {
          throw new CompatError('invalid_package', `symlink escapes package root: ${path.relative(rootDir, full)}`)
        }
        const stats = await fs.stat(resolved)
        if (stats.isDirectory() && !visited.has(resolved)) {
          visited.add(resolved)
          stack.push(full)
        }
      } else if (entry.isDirectory()) {
        const real = await fs.realpath(full)
        if (!isPathInside(rootReal, real)) {
          throw new CompatError('invalid_package', `directory escapes package root: ${path.relative(rootDir, full)}`)
        }
        if (!visited.has(real)) {
          visited.add(real)
          stack.push(full)
        }
      }
    }
  }
}

export async function copyTreeSafe(srcDir: string, destDir: string, options?: { skipGit?: boolean }): Promise<void> {
  const srcReal = await fs.realpath(srcDir)
  await fs.mkdir(destDir, { recursive: true })
  const skipGit = options?.skipGit ?? true
  const walk = async (from: string, to: string, ancestors: Set<string>): Promise<void> => {
    const entries = await fs.readdir(from, { withFileTypes: true })
    for (const entry of entries) {
      if (skipGit && entry.name === '.git') continue
      const srcPath = path.join(from, entry.name)
      const dstPath = path.join(to, entry.name)
      if (entry.isSymbolicLink()) {
        let targetReal: string
        try {
          targetReal = await fs.realpath(srcPath)
        } catch {
          throw new CompatError('invalid_package', `broken symlink in source: ${path.relative(srcDir, srcPath)}`)
        }
        if (!isPathInside(srcReal, targetReal)) {
          throw new CompatError('invalid_package', `symlink escapes source root: ${path.relative(srcDir, srcPath)}`)
        }
        const targetStat = await fs.stat(targetReal)
        if (targetStat.isDirectory()) {
          if (ancestors.has(targetReal)) continue
          const nextAncestors = new Set(ancestors)
          nextAncestors.add(targetReal)
          await fs.mkdir(dstPath, { recursive: true })
          await walk(targetReal, dstPath, nextAncestors)
        } else if (targetStat.isFile()) {
          await fs.copyFile(targetReal, dstPath)
          if (process.platform !== 'win32') {
            await fs.chmod(dstPath, targetStat.mode & 0o777)
          }
        }
      } else if (entry.isDirectory()) {
        const real = await fs.realpath(srcPath)
        if (ancestors.has(real)) continue
        const nextAncestors = new Set(ancestors)
        nextAncestors.add(real)
        await fs.mkdir(dstPath, { recursive: true })
        await walk(srcPath, dstPath, nextAncestors)
      } else if (entry.isFile()) {
        await fs.copyFile(srcPath, dstPath)
        if (process.platform !== 'win32') {
          const stats = await fs.stat(srcPath)
          await fs.chmod(dstPath, stats.mode & 0o777)
        }
      }
    }
  }
  await walk(srcReal, destDir, new Set([srcReal]))
}

export async function ensureExecutableBin(binDir: string): Promise<void> {
  if (process.platform === 'win32') return
  if ((await statKind(binDir)) !== 'dir') return
  const entries = await fs.readdir(binDir, { withFileTypes: true })
  for (const entry of entries) {
    if (!entry.isFile()) continue
    const full = path.join(binDir, entry.name)
    try {
      const stats = await fs.stat(full)
      const nextMode = stats.mode | 0o111
      if (nextMode !== stats.mode) {
        await fs.chmod(full, nextMode & 0o777)
      }
    } catch {
      continue
    }
  }
}

export async function atomicPlaceDir(
  parentDir: string,
  stagedDir: string,
  targetName: string,
  overwrite: boolean,
): Promise<string> {
  const targetDir = path.join(parentDir, targetName)
  const exists = await pathExists(targetDir)
  if (exists && !overwrite) {
    throw new CompatError('already_installed', `compat plugin ${JSON.stringify(targetName)} is already installed; pass overwrite to replace`)
  }
  const token = crypto.randomBytes(6).toString('hex')
  const backupDir = path.join(parentDir, `.backup-${targetName}-${token}`)
  let movedOld = false
  try {
    if (exists) {
      await fs.rename(targetDir, backupDir)
      movedOld = true
    }
    await fs.rename(stagedDir, targetDir)
    if (movedOld) {
      await fs.rm(backupDir, { recursive: true, force: true }).catch(() => {})
    }
    return targetDir
  } catch (error) {
    if (movedOld && !(await pathExists(targetDir)) && (await pathExists(backupDir))) {
      await fs.rename(backupDir, targetDir).catch(() => {})
    }
    throw error
  }
}

export function isStagingName(name: string): boolean {
  return (
    name.startsWith('.installing-') ||
    name.startsWith('.backup-') ||
    name.startsWith('.tmp-') ||
    name === '.git'
  )
}

export async function runGit(
  args: string[],
  options?: { cwd?: string; timeoutMs?: number },
): Promise<{ stdout: string; stderr: string }> {
  const timeoutMs = options?.timeoutMs ?? DEFAULT_GIT_TIMEOUT_MS
  const safeArgs = ['-c', 'core.hooksPath=/dev/null', '-c', 'submodule.recurse=false', ...args]
  return await new Promise((resolve, reject) => {
    const child = spawn('git', safeArgs, {
      cwd: options?.cwd,
      shell: false,
      stdio: ['ignore', 'pipe', 'pipe'],
      env: {
        ...process.env,
        GIT_TERMINAL_PROMPT: '0',
        GIT_ASKPASS: 'echo',
      },
    })
    const stdoutChunks: Buffer[] = []
    const stderrChunks: Buffer[] = []
    let stdoutBytes = 0
    let stderrBytes = 0
    let settled = false

    const finish = (err: Error | null) => {
      if (settled) return
      settled = true
      clearTimeout(timer)
      if (err) {
        reject(err)
      } else {
        resolve({
          stdout: Buffer.concat(stdoutChunks).toString('utf8'),
          stderr: Buffer.concat(stderrChunks).toString('utf8'),
        })
      }
    }

    const timer = setTimeout(() => {
      child.kill('SIGTERM')
      setTimeout(() => child.kill('SIGKILL'), 2000).unref()
      finish(new CompatError('git_timeout', `git ${args[0] ?? ''} timed out after ${timeoutMs}ms`))
    }, timeoutMs)

    child.stdout?.on('data', (chunk: Buffer) => {
      if (stdoutBytes < MAX_GIT_OUTPUT_BYTES) {
        stdoutChunks.push(chunk.subarray(0, MAX_GIT_OUTPUT_BYTES - stdoutBytes))
        stdoutBytes += chunk.length
      }
    })
    child.stderr?.on('data', (chunk: Buffer) => {
      if (stderrBytes < MAX_GIT_OUTPUT_BYTES) {
        stderrChunks.push(chunk.subarray(0, MAX_GIT_OUTPUT_BYTES - stderrBytes))
        stderrBytes += chunk.length
      }
    })
    child.on('error', error => {
      finish(new CompatError('git_failed', `failed to run git: ${error.message}`))
    })
    child.on('close', code => {
      if (code === 0) {
        finish(null)
      } else {
        const stderr = Buffer.concat(stderrChunks).toString('utf8').trim()
        finish(
          new CompatError(
            'git_failed',
            `git ${args[0] ?? ''} exited with status ${code ?? 'unknown'}${stderr ? `: ${stderr}` : ''}`,
          ),
        )
      }
    })
  })
}
