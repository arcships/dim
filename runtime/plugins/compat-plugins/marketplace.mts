import crypto from 'node:crypto'
import fs from 'node:fs/promises'
import path from 'node:path'
import {
  assertTreeConfined,
  atomicPlaceDir,
  copyTreeSafe,
  isPathInside,
  isRecord,
  resolveInsideRoot,
  runGit,
  statKind,
  validateCatalogName,
  validatePluginName,
} from './fs-utils.mts'
import { cloneGitToDir, installBundle, isGitUrl, parseInstallSource } from './installer.mts'
import { detectManifest } from './manifest.mts'
import {
  CompatError,
  type DiscoveredBundle,
  type MarketplaceFormat,
  type MarketplaceItem,
  type MarketplaceItemSource,
  type MarketplaceRecord,
  type MarketplaceRegistryState,
} from './types.mts'

const CATALOG_CANDIDATES: ReadonlyArray<{ format: MarketplaceFormat; relative: string }> = [
  { format: 'codex', relative: path.join('.agents', 'plugins', 'marketplace.json') },
  { format: 'claude', relative: path.join('.claude-plugin', 'marketplace.json') },
]

export interface ParsedCatalog {
  format: MarketplaceFormat
  name?: string
  description?: string
  pluginRoot?: string
  items: MarketplaceItem[]
}

export interface MarketplaceStore {
  read(): Promise<MarketplaceRegistryState>
  update<T>(
    change: (state: MarketplaceRegistryState) => Promise<{ state: MarketplaceRegistryState; value: T }> | { state: MarketplaceRegistryState; value: T },
  ): Promise<T>
}

function optionalStr(record: Record<string, unknown>, key: string): string | undefined {
  const val = record[key]
  if (typeof val !== 'string') return undefined
  const trimmed = val.trim()
  return trimmed.length > 0 ? trimmed : undefined
}

function normalizeRelative(rawPath: string, pluginRoot?: string): string {
  const cleaned = rawPath.trim()
  if (!pluginRoot || cleaned.startsWith('./') || cleaned.startsWith('../')) {
    return cleaned
  }
  return path.posix.join(pluginRoot, cleaned)
}

function parseItemSource(
  raw: unknown,
  pluginRoot?: string,
): { source?: MarketplaceItemSource; installable: boolean; reason?: string } {
  if (raw === undefined || raw === null) {
    return { installable: false, reason: 'item has no source declaration' }
  }
  if (typeof raw === 'string') {
    const trimmed = raw.trim()
    if (trimmed.length === 0) {
      return { installable: false, reason: 'empty source path' }
    }
    if (isGitUrl(trimmed)) {
      return { source: { kind: 'url', url: trimmed }, installable: true }
    }
    return {
      source: { kind: 'local', path: normalizeRelative(trimmed, pluginRoot) },
      installable: true,
    }
  }
  if (!isRecord(raw)) {
    return { installable: false, reason: 'source must be a string or object' }
  }
  const kind = optionalStr(raw, 'source') ?? optionalStr(raw, 'type')
  if (kind === 'local') {
    const rel = optionalStr(raw, 'path')
    if (!rel) return { installable: false, reason: 'local source missing path' }
    return {
      source: { kind: 'local', path: normalizeRelative(rel, pluginRoot) },
      installable: true,
    }
  }
  if (kind === 'url') {
    const url = optionalStr(raw, 'url')
    if (!url) return { installable: false, reason: 'url source missing url' }
    return {
      source: {
        kind: 'url',
        url,
        ref: optionalStr(raw, 'ref'),
        sha: optionalStr(raw, 'sha') ?? optionalStr(raw, 'commit'),
      },
      installable: true,
    }
  }
  if (kind === 'github') {
    const repo = optionalStr(raw, 'repo')
    if (!repo) return { installable: false, reason: 'github source missing repo' }
    return {
      source: {
        kind: 'github',
        repo,
        ref: optionalStr(raw, 'ref'),
        sha: optionalStr(raw, 'sha') ?? optionalStr(raw, 'commit'),
      },
      installable: true,
    }
  }
  if (kind === 'git-subdir') {
    const url = optionalStr(raw, 'url')
    const sub = optionalStr(raw, 'path')
    if (!url || !sub) return { installable: false, reason: 'git-subdir source missing url or path' }
    return {
      source: {
        kind: 'git-subdir',
        url,
        path: sub,
        ref: optionalStr(raw, 'ref'),
        sha: optionalStr(raw, 'sha') ?? optionalStr(raw, 'commit'),
      },
      installable: true,
    }
  }
  if (kind === 'npm') {
    const pkg = optionalStr(raw, 'package') ?? optionalStr(raw, 'name') ?? ''
    return {
      source: {
        kind: 'npm',
        package: pkg,
        version: optionalStr(raw, 'version'),
        registry: optionalStr(raw, 'registry'),
      },
      installable: false,
      reason: 'npm marketplace sources are browse-only and not supported for install',
    }
  }
  return { installable: false, reason: `unsupported marketplace source kind ${JSON.stringify(kind)}` }
}

export async function readMarketplaceCatalog(
  marketplaceDir: string,
  marketplaceName: string,
): Promise<ParsedCatalog> {
  const realRoot = await fs.realpath(marketplaceDir)
  let detected: { format: MarketplaceFormat; filePath: string } | null = null
  for (const candidate of CATALOG_CANDIDATES) {
    const full = path.join(realRoot, candidate.relative)
    if ((await statKind(full)) === 'file') {
      const resolved = await resolveInsideRoot(realRoot, candidate.relative, 'marketplace catalog')
      detected = { format: candidate.format, filePath: resolved }
      break
    }
  }
  if (!detected) {
    throw new CompatError(
      'invalid_marketplace',
      `no .agents/plugins/marketplace.json or .claude-plugin/marketplace.json in ${marketplaceDir}`,
    )
  }

  let raw: unknown
  try {
    raw = JSON.parse(await fs.readFile(detected.filePath, 'utf8'))
  } catch (error) {
    throw new CompatError(
      'invalid_marketplace',
      `${detected.filePath}: ${error instanceof Error ? error.message : String(error)}`,
    )
  }
  if (!isRecord(raw)) {
    throw new CompatError('invalid_marketplace', `${detected.filePath} must be a JSON object`)
  }

  const metadata = isRecord(raw.metadata) ? raw.metadata : undefined
  const pluginRoot = metadata ? optionalStr(metadata, 'pluginRoot') : undefined
  const description =
    optionalStr(raw, 'description') ??
    (metadata ? optionalStr(metadata, 'description') : undefined)
  const name = optionalStr(raw, 'name')
  const rawList = Array.isArray(raw.plugins)
    ? raw.plugins
    : Array.isArray(raw.items)
      ? raw.items
      : null
  if (!rawList) {
    throw new CompatError('invalid_marketplace', `${detected.filePath} must contain a plugins array`)
  }

  const items: MarketplaceItem[] = []
  for (const entry of rawList) {
    if (!isRecord(entry)) continue
    let itemName: string
    try {
      itemName = validateCatalogName(entry.name, 'item.name')
    } catch {
      continue
    }
    const strict = typeof entry.strict === 'boolean' ? entry.strict : true
    const skills = Array.isArray(entry.skills)
      ? entry.skills.filter((s): s is string => typeof s === 'string' && s.trim().length > 0)
      : []
    const parsedSource = parseItemSource(entry.source, pluginRoot)
    const canSynthesizeLooseSkills = !strict && skills.length > 0
    const installable = parsedSource.installable || canSynthesizeLooseSkills
    const iface = isRecord(entry.interface) ? entry.interface : undefined
    items.push({
      marketplace: marketplaceName,
      name: itemName,
      description:
        optionalStr(entry, 'description') ??
        (iface ? optionalStr(iface, 'shortDescription') : undefined),
      version: optionalStr(entry, 'version'),
      category: optionalStr(entry, 'category'),
      strict,
      skills,
      source: parsedSource.source,
      installable,
      uninstallableReason: installable ? undefined : parsedSource.reason,
    })
  }

  return {
    format: detected.format,
    name,
    description,
    pluginRoot,
    items,
  }
}

export function parseMarketplaceTarget(target: string): { item: string; marketplace: string } {
  const trimmed = target.trim()
  const at = trimmed.lastIndexOf('@')
  if (at <= 0 || at === trimmed.length - 1) {
    throw new CompatError(
      'invalid_params',
      `expected <item>@<marketplace> target, got ${JSON.stringify(target)}`,
    )
  }
  const item = validateCatalogName(trimmed.slice(0, at), 'item')
  const marketplace = validateCatalogName(trimmed.slice(at + 1), 'marketplace')
  return { item, marketplace }
}

function deriveMarketplaceName(source: string, catalogName?: string): string {
  if (catalogName) {
    try {
      return validateCatalogName(catalogName)
    } catch {
      return validateCatalogName(
        path.basename(source.replace(/\/+$/, '').replace(/\.git$/, '')).replace(/[^A-Za-z0-9._-]+/g, '-'),
      )
    }
  }
  const cleaned = source.replace(/\/+$/, '').replace(/\.git$/, '')
  const base = path.basename(cleaned)
  return validateCatalogName(base.replace(/[^A-Za-z0-9._-]+/g, '-'))
}

async function synthesizeLooseSkillBundle(options: {
  marketplaceDir: string
  item: MarketplaceItem
  baseDir?: string
}): Promise<string> {
  const { marketplaceDir, item, baseDir } = options
  const rootReal = await fs.realpath(marketplaceDir)
  const searchBase = baseDir ? await fs.realpath(baseDir) : rootReal
  if (!isPathInside(rootReal, searchBase)) {
    throw new CompatError('invalid_path', 'item base directory escapes marketplace root')
  }
  const itemsRoot = path.join(rootReal, '.items')
  await fs.mkdir(itemsRoot, { recursive: true })
  const outDir = path.join(itemsRoot, validatePluginName(item.name))
  await fs.rm(outDir, { recursive: true, force: true })
  const skillsDest = path.join(outDir, 'skills')
  await fs.mkdir(skillsDest, { recursive: true })

  let copied = 0
  for (const relSkill of item.skills) {
    const candidate = await resolveInsideRoot(searchBase, relSkill, `skills[${copied}]`)
    if (!isPathInside(rootReal, candidate)) {
      throw new CompatError('invalid_path', `skill path escapes marketplace root: ${relSkill}`)
    }
    const kind = await statKind(candidate)
    if (kind === 'dir') {
      const skillFolder = validatePluginName(path.basename(candidate), 'skill directory')
      await copyTreeSafe(candidate, path.join(skillsDest, skillFolder), { skipGit: true })
      copied += 1
    } else if (kind === 'file' && path.basename(candidate) === 'SKILL.md') {
      const parentDir = path.dirname(candidate)
      if (!isPathInside(rootReal, parentDir)) {
        throw new CompatError('invalid_path', `skill file parent escapes marketplace root: ${relSkill}`)
      }
      const skillFolder = validatePluginName(path.basename(parentDir), 'skill directory')
      await copyTreeSafe(parentDir, path.join(skillsDest, skillFolder), { skipGit: true })
      copied += 1
    }
  }
  if (copied === 0) {
    throw new CompatError(
      'invalid_marketplace',
      `loose-skill item ${JSON.stringify(item.name)} resolved zero valid skills`,
    )
  }

  const manifestDir = path.join(outDir, '.codex-plugin')
  await fs.mkdir(manifestDir, { recursive: true })
  const manifest = {
    name: item.name,
    ...(item.version ? { version: item.version } : {}),
    ...(item.description ? { description: item.description } : {}),
    skills: './skills',
  }
  await fs.writeFile(
    path.join(manifestDir, 'plugin.json'),
    `${JSON.stringify(manifest, null, 2)}\n`,
    'utf8',
  )
  return outDir
}

async function normalizeLocalMarketplaceSource(rawSource: string): Promise<string> {
  const trimmed = rawSource.trim()
  if (trimmed.length === 0 || isGitUrl(trimmed) || trimmed.includes('://')) {
    return rawSource
  }
  const resolved = path.resolve(trimmed)
  if ((await statKind(resolved)) !== 'file') {
    return rawSource
  }
  const normalized = resolved.split(path.sep).join('/')
  if (normalized.endsWith('/.agents/plugins/marketplace.json')) {
    return path.dirname(path.dirname(path.dirname(resolved)))
  }
  if (normalized.endsWith('/.claude-plugin/marketplace.json')) {
    return path.dirname(path.dirname(resolved))
  }
  return rawSource
}

async function readMarketplaceHead(record: MarketplaceRecord): Promise<string | undefined> {
  if (record.kind !== 'git') return undefined
  try {
    const { stdout } = await runGit(['rev-parse', 'HEAD'], { cwd: record.dir })
    const rev = stdout.trim()
    return /^[0-9a-f]{40}$/i.test(rev) ? rev : undefined
  } catch {
    return undefined
  }
}

export class MarketplaceRegistry {
  private readonly store: MarketplaceStore
  private readonly marketplacesDir: string
  private readonly ownedBundlesDir: string

  constructor(options: {
    store: MarketplaceStore
    marketplacesDir: string
    ownedBundlesDir: string
  }) {
    this.store = options.store
    this.marketplacesDir = options.marketplacesDir
    this.ownedBundlesDir = options.ownedBundlesDir
  }

  async add(request: { source: string; name?: string; ref?: string }): Promise<{
    marketplace: MarketplaceRecord
    itemCount: number
  }> {
    await fs.mkdir(this.marketplacesDir, { recursive: true })
    const normalizedSource = await normalizeLocalMarketplaceSource(request.source)
    const parsed = await parseInstallSource(normalizedSource, { ref: request.ref })
    const token = crypto.randomBytes(6).toString('hex')
    const stagingDir = path.join(this.marketplacesDir, `.installing-mkt-${token}`)

    try {
      let inspectDir: string
      if (parsed.kind === 'local') {
        inspectDir = parsed.path
      } else {
        await cloneGitToDir({ url: parsed.url, destDir: stagingDir, ref: parsed.ref })
        await assertTreeConfined(stagingDir)
        inspectDir = stagingDir
      }

      const preliminary = await readMarketplaceCatalog(inspectDir, 'pending')
      const name = request.name
        ? validateCatalogName(request.name, 'name')
        : deriveMarketplaceName(request.source, preliminary.name)

      const existing = await this.store.read()
      if (existing.marketplaces[name]) {
        throw new CompatError(
          'marketplace_exists',
          `marketplace ${JSON.stringify(name)} is already registered`,
        )
      }

      let finalDir: string
      if (parsed.kind === 'local') {
        finalDir = parsed.path
      } else {
        finalDir = await atomicPlaceDir(this.marketplacesDir, stagingDir, name, false)
      }

      const now = new Date().toISOString()
      const record: MarketplaceRecord = {
        name,
        source: parsed.kind === 'local' ? parsed.path : parsed.url,
        kind: parsed.kind,
        ref: parsed.kind === 'git' ? parsed.ref : undefined,
        dir: finalDir,
        addedAt: now,
        updatedAt: now,
        format: preliminary.format,
        description: preliminary.description,
      }

      await this.store.update(state => {
        if (state.marketplaces[name]) {
          throw new CompatError(
            'marketplace_exists',
            `marketplace ${JSON.stringify(name)} is already registered`,
          )
        }
        return {
          state: {
            version: 1,
            marketplaces: { ...state.marketplaces, [name]: record },
          },
          value: undefined,
        }
      })

      return { marketplace: record, itemCount: preliminary.items.length }
    } finally {
      await fs.rm(stagingDir, { recursive: true, force: true }).catch(() => {})
    }
  }

  async list(): Promise<Array<MarketplaceRecord & { itemCount: number; error?: string }>> {
    const state = await this.store.read()
    const results: Array<MarketplaceRecord & { itemCount: number; error?: string }> = []
    for (const name of Object.keys(state.marketplaces).sort()) {
      const record = state.marketplaces[name]
      try {
        const catalog = await readMarketplaceCatalog(record.dir, record.name)
        results.push({
          ...record,
          format: catalog.format,
          description: catalog.description ?? record.description,
          itemCount: catalog.items.length,
        })
      } catch (error) {
        results.push({
          ...record,
          itemCount: 0,
          error: error instanceof Error ? error.message : String(error),
        })
      }
    }
    return results
  }

  async upgrade(request?: { name?: string }): Promise<Array<{ name: string; itemCount: number; updatedAt: string }>> {
    const state = await this.store.read()
    const targets = request?.name
      ? (() => {
          const rec = state.marketplaces[request.name]
          if (!rec) {
            throw new CompatError('marketplace_not_found', `unknown marketplace ${JSON.stringify(request.name)}`)
          }
          return [rec]
        })()
      : Object.values(state.marketplaces).sort((a, b) => a.name.localeCompare(b.name))

    const upgraded: Array<{ name: string; itemCount: number; updatedAt: string }> = []
    for (const record of targets) {
      if (record.kind === 'git') {
        if (record.ref) {
          await runGit(['fetch', '--depth', '1', 'origin', record.ref], { cwd: record.dir })
          await runGit(['reset', '--hard', 'FETCH_HEAD'], { cwd: record.dir })
        } else {
          await runGit(['fetch', '--depth', '1', 'origin'], { cwd: record.dir })
          await runGit(['reset', '--hard', 'FETCH_HEAD'], { cwd: record.dir })
        }
        await assertTreeConfined(record.dir)
      }
      const catalog = await readMarketplaceCatalog(record.dir, record.name)
      const updatedAt = new Date().toISOString()
      await this.store.update(current => {
        const existing = current.marketplaces[record.name]
        if (!existing) return { state: current, value: undefined }
        return {
          state: {
            version: 1,
            marketplaces: {
              ...current.marketplaces,
              [record.name]: {
                ...existing,
                updatedAt,
                format: catalog.format,
                description: catalog.description ?? existing.description,
              },
            },
          },
          value: undefined,
        }
      })
      upgraded.push({ name: record.name, itemCount: catalog.items.length, updatedAt })
    }
    return upgraded
  }

  async remove(name: string): Promise<{ removed: string }> {
    const valid = validateCatalogName(name, 'name')
    const removed = await this.store.update(state => {
      const existing = state.marketplaces[valid]
      if (!existing) {
        throw new CompatError('marketplace_not_found', `unknown marketplace ${JSON.stringify(valid)}`)
      }
      const next = { ...state.marketplaces }
      delete next[valid]
      return {
        state: { version: 1, marketplaces: next },
        value: existing,
      }
    })
    if (removed.kind === 'git') {
      const mktRootReal = await fs.realpath(this.marketplacesDir).catch(() => null)
      const targetReal = await fs.realpath(removed.dir).catch(() => null)
      if (mktRootReal && targetReal && isPathInside(mktRootReal, targetReal) && targetReal !== mktRootReal) {
        await fs.rm(removed.dir, { recursive: true, force: true }).catch(() => {})
      }
    }
    return { removed: valid }
  }

  async items(filter?: {
    marketplace?: string
    query?: string
    category?: string
  }): Promise<MarketplaceItem[]> {
    const state = await this.store.read()
    const names = filter?.marketplace
      ? (() => {
          if (!state.marketplaces[filter.marketplace]) {
            throw new CompatError(
              'marketplace_not_found',
              `unknown marketplace ${JSON.stringify(filter.marketplace)}`,
            )
          }
          return [filter.marketplace]
        })()
      : Object.keys(state.marketplaces).sort()

    const needle = filter?.query?.trim().toLowerCase()
    const category = filter?.category?.trim().toLowerCase()
    const collected: MarketplaceItem[] = []

    for (const name of names) {
      const record = state.marketplaces[name]
      const catalog = await readMarketplaceCatalog(record.dir, record.name)
      for (const item of catalog.items) {
        if (category && item.category?.toLowerCase() !== category) continue
        if (
          needle &&
          !item.name.toLowerCase().includes(needle) &&
          !(item.description?.toLowerCase().includes(needle) ?? false) &&
          !(item.category?.toLowerCase().includes(needle) ?? false)
        ) {
          continue
        }
        collected.push(item)
      }
    }
    return collected
  }

  async info(target: string): Promise<MarketplaceItem> {
    const { item: itemName, marketplace } = parseMarketplaceTarget(target)
    const state = await this.store.read()
    const record = state.marketplaces[marketplace]
    if (!record) {
      throw new CompatError('marketplace_not_found', `unknown marketplace ${JSON.stringify(marketplace)}`)
    }
    const catalog = await readMarketplaceCatalog(record.dir, record.name)
    const found = catalog.items.find(candidate => candidate.name === itemName)
    if (!found) {
      throw new CompatError(
        'marketplace_item_not_found',
        `item ${JSON.stringify(itemName)} not found in marketplace ${JSON.stringify(marketplace)}`,
      )
    }
    return found
  }

  async install(request: {
    target: string
    overwrite?: boolean
  }): Promise<DiscoveredBundle> {
    const { item: itemName, marketplace } = parseMarketplaceTarget(request.target)
    const state = await this.store.read()
    const record = state.marketplaces[marketplace]
    if (!record) {
      throw new CompatError('marketplace_not_found', `unknown marketplace ${JSON.stringify(marketplace)}`)
    }
    const catalog = await readMarketplaceCatalog(record.dir, record.name)
    const item = catalog.items.find(candidate => candidate.name === itemName)
    if (!item) {
      throw new CompatError(
        'marketplace_item_not_found',
        `item ${JSON.stringify(itemName)} not found in marketplace ${JSON.stringify(marketplace)}`,
      )
    }
    if (!item.installable) {
      throw new CompatError(
        'unsupported_source',
        item.uninstallableReason ?? `item ${JSON.stringify(request.target)} is not installable`,
      )
    }

    const source = item.source
    if (!source) {
      const marketplaceRev = await readMarketplaceHead(record)
      const synthesized = await synthesizeLooseSkillBundle({
        marketplaceDir: record.dir,
        item,
      })
      return await installBundle({
        ownedDir: this.ownedBundlesDir,
        source: synthesized,
        overwrite: request.overwrite,
        provenanceOverride: {
          source: record.source,
          ref: record.ref,
          resolvedRevision: marketplaceRev,
          marketplace: record.name,
          item: item.name,
          generated: true,
        },
      })
    }

    if (source.kind === 'npm') {
      throw new CompatError(
        'unsupported_source',
        'npm marketplace sources are browse-only and not supported for install',
      )
    }

    if (source.kind === 'local') {
      const marketplaceRev = await readMarketplaceHead(record)
      const rootReal = await fs.realpath(record.dir)
      const localDir = await resolveInsideRoot(rootReal, source.path, 'item.source')
      const hasManifest = (await detectManifest(localDir)) !== null
      if (!hasManifest && !item.strict && item.skills.length > 0) {
        const synthesized = await synthesizeLooseSkillBundle({
          marketplaceDir: record.dir,
          item,
          baseDir: localDir,
        })
        return await installBundle({
          ownedDir: this.ownedBundlesDir,
          source: synthesized,
          overwrite: request.overwrite,
          provenanceOverride: {
            source: record.source,
            ref: record.ref,
            resolvedRevision: marketplaceRev,
            marketplace: record.name,
            item: item.name,
            generated: true,
          },
        })
      }
      return await installBundle({
        ownedDir: this.ownedBundlesDir,
        source: localDir,
        overwrite: request.overwrite,
        provenanceOverride: {
          source: record.source,
          ref: record.ref,
          sparsePaths: [source.path],
          resolvedRevision: marketplaceRev,
          marketplace: record.name,
          item: item.name,
        },
      })
    }

    if (source.kind === 'url') {
      return await installBundle({
        ownedDir: this.ownedBundlesDir,
        source: source.url,
        ref: source.ref,
        sha: source.sha,
        overwrite: request.overwrite,
        provenanceOverride: {
          marketplace: record.name,
          item: item.name,
        },
      })
    }

    if (source.kind === 'github') {
      return await installBundle({
        ownedDir: this.ownedBundlesDir,
        source: source.repo,
        ref: source.ref,
        sha: source.sha,
        overwrite: request.overwrite,
        provenanceOverride: {
          marketplace: record.name,
          item: item.name,
        },
      })
    }

    return await installBundle({
      ownedDir: this.ownedBundlesDir,
      source: source.url,
      ref: source.ref,
      sha: source.sha,
      subdir: source.path,
      overwrite: request.overwrite,
      provenanceOverride: {
        marketplace: record.name,
        item: item.name,
      },
    })
  }
}
