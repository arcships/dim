import crypto from 'node:crypto'
import fs from 'node:fs/promises'
import path from 'node:path'
import {
  assertTreeConfined,
  atomicPlaceDir,
  copyTreeSafe,
  ensureExecutableBin,
  isPathInside,
  resolveInsideRoot,
  runGit,
  statKind,
  validatePluginName,
} from './fs-utils.mts'
import { inspectBundleDir, readManifest, writeProvenance } from './manifest.mts'
import {
  CompatError,
  type CompatProvenance,
  type DiscoveredBundle,
  type UpdateCheckResult,
} from './types.mts'

export type ParsedSource =
  | { kind: 'local'; path: string }
  | { kind: 'git'; url: string; ref?: string; sha?: string; subdir?: string; displaySource: string }

const GITHUB_SHORTHAND_RE = /^([A-Za-z0-9._-]+)\/([A-Za-z0-9._-]+)(?:\/([^@\s]+))?(?:@([^\s]+))?$/

export function isGitUrl(source: string): boolean {
  return (
    source.startsWith('https://') ||
    source.startsWith('ssh://') ||
    source.startsWith('file://') ||
    source.startsWith('git@') ||
    source.startsWith('http://127.0.0.1') ||
    source.startsWith('http://localhost')
  )
}

function validateSafeRef(ref: string): string {
  const trimmed = ref.trim()
  if (trimmed.length === 0 || trimmed.startsWith('-') || /\s/.test(trimmed)) {
    throw new CompatError('invalid_params', `invalid git ref: ${JSON.stringify(ref)}`)
  }
  return trimmed
}

function validateSafeSubdir(subdir: string): string {
  const trimmed = subdir.trim().replace(/^\/+|\/+$/g, '')
  if (trimmed.length === 0 || path.isAbsolute(trimmed)) {
    throw new CompatError('invalid_params', `invalid subdir: ${JSON.stringify(subdir)}`)
  }
  const parts = trimmed.split('/')
  if (parts.some(part => part === '' || part === '.' || part === '..' || part.includes('\\'))) {
    throw new CompatError('invalid_params', `invalid subdir path: ${JSON.stringify(subdir)}`)
  }
  return trimmed
}

export async function parseInstallSource(
  rawSource: string,
  options?: { ref?: string; sha?: string; subdir?: string },
): Promise<ParsedSource> {
  const source = rawSource.trim()
  if (source.length === 0) {
    throw new CompatError('invalid_params', 'install source must not be empty')
  }
  if (source.startsWith('-')) {
    throw new CompatError('invalid_params', `invalid source: ${JSON.stringify(source)}`)
  }

  if (isGitUrl(source)) {
    return {
      kind: 'git',
      url: source,
      ref: options?.ref ? validateSafeRef(options.ref) : undefined,
      sha: options?.sha ? validateSafeRef(options.sha) : undefined,
      subdir: options?.subdir ? validateSafeSubdir(options.subdir) : undefined,
      displaySource: source,
    }
  }

  if (source.includes('://')) {
    throw new CompatError(
      'invalid_source',
      `unsupported URL scheme in ${JSON.stringify(source)}; use https://, ssh://, git@, or a local path`,
    )
  }

  const looksLocal =
    path.isAbsolute(source) ||
    source.startsWith('./') ||
    source.startsWith('../') ||
    source === '.' ||
    source === '..' ||
    (await statKind(source)) === 'dir'

  if (looksLocal) {
    if (options?.ref || options?.sha) {
      throw new CompatError('invalid_params', '--ref applies only to a Git source')
    }
    const resolved = path.resolve(source)
    if ((await statKind(resolved)) !== 'dir') {
      throw new CompatError('source_not_found', `local plugin directory not found: ${resolved}`)
    }
    return { kind: 'local', path: resolved }
  }

  const gh = GITHUB_SHORTHAND_RE.exec(source)
  if (gh) {
    const [, owner, rawRepo, inlineSubdir, inlineRef] = gh
    const repo = rawRepo.endsWith('.git') ? rawRepo.slice(0, -4) : rawRepo
    const ref = options?.ref ?? inlineRef
    const subdir = options?.subdir ?? inlineSubdir
    return {
      kind: 'git',
      url: `https://github.com/${owner}/${repo}.git`,
      ref: ref ? validateSafeRef(ref) : undefined,
      sha: options?.sha ? validateSafeRef(options.sha) : undefined,
      subdir: subdir ? validateSafeSubdir(subdir) : undefined,
      displaySource: source,
    }
  }

  throw new CompatError(
    'source_not_found',
    `cannot resolve plugin source ${JSON.stringify(source)}: not an existing directory, Git URL, or owner/repo shorthand`,
  )
}

export async function cloneGitToDir(options: {
  url: string
  destDir: string
  ref?: string
  sha?: string
}): Promise<{ resolvedRevision: string }> {
  const { url, destDir, ref, sha } = options
  if (url.startsWith('-')) {
    throw new CompatError('invalid_source', `invalid git url: ${url}`)
  }
  await fs.mkdir(destDir, { recursive: true })

  if (sha) {
    await runGit(['init'], { cwd: destDir })
    await runGit(['remote', 'add', 'origin', '--', url], { cwd: destDir })
    try {
      await runGit(['fetch', '--depth', '1', 'origin', sha], { cwd: destDir })
    } catch {
      await runGit(['fetch', 'origin'], { cwd: destDir })
    }
    await runGit(['checkout', '--detach', sha], { cwd: destDir })
  } else if (ref) {
    try {
      await runGit(['clone', '--depth', '1', '--branch', ref, '--', url, destDir])
    } catch {
      await fs.rm(destDir, { recursive: true, force: true })
      await fs.mkdir(destDir, { recursive: true })
      await runGit(['init'], { cwd: destDir })
      await runGit(['remote', 'add', 'origin', '--', url], { cwd: destDir })
      await runGit(['fetch', '--depth', '1', 'origin', ref], { cwd: destDir })
      await runGit(['checkout', '--detach', 'FETCH_HEAD'], { cwd: destDir })
    }
  } else {
    await runGit(['clone', '--depth', '1', '--', url, destDir])
  }

  const head = await runGit(['rev-parse', 'HEAD'], { cwd: destDir })
  return { resolvedRevision: head.stdout.trim() }
}

export interface InstallBundleRequest {
  ownedDir: string
  source: string
  ref?: string
  sha?: string
  subdir?: string
  overwrite?: boolean
  provenanceOverride?: Partial<CompatProvenance>
}

export async function installBundle(request: InstallBundleRequest): Promise<DiscoveredBundle> {
  await fs.mkdir(request.ownedDir, { recursive: true })
  const parsed = await parseInstallSource(request.source, {
    ref: request.ref,
    sha: request.sha,
    subdir: request.subdir,
  })

  const token = crypto.randomBytes(6).toString('hex')
  const stagingRoot = path.join(request.ownedDir, `.installing-work-${token}`)
  const bundleStage = path.join(request.ownedDir, `.installing-bundle-${token}`)

  try {
    let sourceDir: string
    let resolvedRevision: string | undefined
    let sparsePaths: string[] | undefined

    if (parsed.kind === 'local') {
      sourceDir = parsed.path
      if (request.subdir) {
        const sub = validateSafeSubdir(request.subdir)
        sourceDir = await resolveInsideRoot(await fs.realpath(parsed.path), sub, 'subdir')
        sparsePaths = [sub]
      }
      await assertTreeConfined(sourceDir)
    } else {
      const cloned = await cloneGitToDir({
        url: parsed.url,
        destDir: stagingRoot,
        ref: parsed.ref,
        sha: parsed.sha,
      })
      resolvedRevision = cloned.resolvedRevision
      sourceDir = stagingRoot
      if (parsed.subdir) {
        const rootReal = await fs.realpath(stagingRoot)
        sourceDir = await resolveInsideRoot(rootReal, parsed.subdir, 'subdir')
        sparsePaths = [parsed.subdir]
      }
      await assertTreeConfined(sourceDir)
    }

    const manifest = await readManifest(sourceDir)
    const pluginName = validatePluginName(manifest.name)

    await copyTreeSafe(sourceDir, bundleStage, { skipGit: true })
    const binDir = path.join(bundleStage, 'bin')
    await ensureExecutableBin(binDir)

    const provenance: CompatProvenance = {
      source: request.provenanceOverride?.source ?? (parsed.kind === 'local' ? parsed.path : parsed.url),
      installedAt: new Date().toISOString(),
      ref: request.provenanceOverride?.ref ?? (parsed.kind === 'git' ? parsed.ref ?? parsed.sha : undefined),
      sparsePaths: request.provenanceOverride?.sparsePaths ?? sparsePaths,
      resolvedRevision: request.provenanceOverride?.resolvedRevision ?? resolvedRevision,
      marketplace: request.provenanceOverride?.marketplace,
      item: request.provenanceOverride?.item,
      generated: request.provenanceOverride?.generated,
    }
    await writeProvenance(bundleStage, provenance)

    const placedDir = await atomicPlaceDir(
      request.ownedDir,
      bundleStage,
      pluginName,
      Boolean(request.overwrite),
    )
    return await inspectBundleDir(placedDir, 'installed', false)
  } finally {
    await fs.rm(stagingRoot, { recursive: true, force: true }).catch(() => {})
    await fs.rm(bundleStage, { recursive: true, force: true }).catch(() => {})
  }
}

export async function checkBundleUpdate(bundle: DiscoveredBundle): Promise<UpdateCheckResult> {
  const provenance = bundle.provenance
  if (!provenance) {
    return {
      name: bundle.name,
      status: 'unknown',
      reason: 'no installation provenance recorded',
    }
  }
  if (!isGitUrl(provenance.source)) {
    return {
      name: bundle.name,
      status: 'unknown',
      source: provenance.source,
      currentRevision: provenance.resolvedRevision,
      reason: 'source is not a Git repository',
    }
  }
  const ref = provenance.ref ?? 'HEAD'
  if (
    /^[0-9a-f]{40}$/i.test(ref) &&
    provenance.resolvedRevision &&
    provenance.resolvedRevision.toLowerCase() === ref.toLowerCase()
  ) {
    return {
      name: bundle.name,
      status: 'current',
      source: provenance.source,
      ref: provenance.ref,
      currentRevision: provenance.resolvedRevision,
      latestRevision: provenance.resolvedRevision,
      reason: 'pinned to commit SHA',
    }
  }
  try {
    const { stdout } = await runGit(['ls-remote', '--', provenance.source, ref], {
      timeoutMs: 30_000,
    })
    const firstLine = stdout
      .split(/\r?\n/)
      .map(line => line.trim())
      .find(line => line.length > 0)
    const latest = firstLine?.split(/\s+/)[0]
    if (!latest || !/^[0-9a-f]{40}$/i.test(latest)) {
      return {
        name: bundle.name,
        status: 'unknown',
        source: provenance.source,
        ref: provenance.ref,
        currentRevision: provenance.resolvedRevision,
        reason: `could not resolve remote revision for ${ref}`,
      }
    }
    const status =
      provenance.resolvedRevision &&
      provenance.resolvedRevision.toLowerCase() === latest.toLowerCase()
        ? 'current'
        : 'outdated'
    return {
      name: bundle.name,
      status,
      source: provenance.source,
      ref: provenance.ref,
      currentRevision: provenance.resolvedRevision,
      latestRevision: latest,
    }
  } catch (error) {
    return {
      name: bundle.name,
      status: 'unknown',
      source: provenance.source,
      ref: provenance.ref,
      currentRevision: provenance.resolvedRevision,
      reason: error instanceof Error ? error.message : String(error),
    }
  }
}

export async function removeOwnedBundle(ownedDir: string, bundle: DiscoveredBundle): Promise<void> {
  if (bundle.readOnly || bundle.origin !== 'installed') {
    throw new CompatError(
      'read_only_plugin',
      `plugin ${JSON.stringify(bundle.name)} is discovered read-only from ${bundle.root}; disable it instead of removing`,
    )
  }
  const ownedReal = await fs.realpath(ownedDir)
  const targetReal = await fs.realpath(bundle.root)
  if (!isPathInside(ownedReal, targetReal) || targetReal === ownedReal) {
    throw new CompatError('invalid_path', `refusing to delete path outside managed root: ${bundle.root}`)
  }
  await fs.rm(bundle.root, { recursive: true, force: true })
}
