import { ROOT_BRANCH_ID, type SessionEvent } from "./rpc/protocol"
import type { BranchEntry } from "./rpc/read"

export type LineState =
  | { kind: typeof ROOT_BRANCH_ID }
  | { kind: "working" }
  | { kind: "waiting" }
  | { kind: "ending" }
  | { kind: "ended" }
  | { kind: "ended-itself" }
  | { kind: "ended-by-operation" }
  | { kind: "ended-with"; ancestor: string }
  | { kind: "creation-failed" }

export const BRANCH_TITLE_LIMIT = 120
const BRANCH_TITLE_LINE_BREAK = /[\r\n\u0085\u2028\u2029]/

export type BranchTitleProblem = "line-break" | "too-long"

export function prepareBranchTitle(raw: string | undefined): { title?: string; problem?: BranchTitleProblem } {
  if (raw === undefined) return {}
  if (BRANCH_TITLE_LINE_BREAK.test(raw)) return { problem: "line-break" }
  const trimmed = raw.trim()
  if (trimmed === "") return {}
  if ([...trimmed].length > BRANCH_TITLE_LIMIT) return { problem: "too-long" }
  return { title: trimmed }
}

export function branchPurposeSummary(text: string): string {
  const first = text.split(/\r?\n/, 1)[0] ?? ""
  return [...first].slice(0, BRANCH_TITLE_LIMIT).join("").trim()
}

export type LineNameSource = {
  title?: string
  purpose?: string
  rawPurpose?: boolean
}

function knownLineName(line: LineNameSource): string | undefined {
  if (line.title !== undefined) return line.title.trim()
  const purpose = line.purpose ? branchPurposeSummary(line.purpose) : ""
  if (purpose !== "" || line.rawPurpose) return purpose
  return undefined
}

export function lineDisplayName(line: LineNameSource, fallback?: string | LineNameSource): string {
  const known = knownLineName(line)
  if (known !== undefined) return known
  if (fallback === undefined) return ""
  return typeof fallback === "string" ? fallback : lineDisplayName(fallback)
}

export function needsBranchName(line: LineView, fetched?: ReadonlyMap<string, string>): boolean {
  return line.id !== ROOT_BRANCH_ID && line.state.kind !== "creation-failed" && !fetched?.has(line.id) && knownLineName(line) === undefined
}

export type LineView = {
  id: string
  parentId: string | null
  title?: string
  /** The first line of the purpose the line opened with. */
  purpose: string
  rawPurpose: boolean
  state: LineState
  /** Where it was cut from its parent; `null` for main. */
  cut: { sequence: number; messages: number | undefined } | null
  depth: number
}

type LineNode = {
  id: string
  parentId: string
  title?: string
  purpose: string
  rawPurpose: boolean
  at: number
  order: number
  cutMessages?: number
  failed: boolean
  ended: LineState | undefined
}

const endsItself = { kind: "ended-itself" } as const
const endsByOperation = { kind: "ended-by-operation" } as const

export class Lines {
  private nodes = new Map<string, LineNode>()
  private running = new Set<string>()
  private snapshot: LineView[] | undefined

  /** Replaces the tree with the directory's own lines: what ran before says nothing about them. */
  directory(entries: readonly BranchEntry[]): void {
    const prior = new Map(this.nodes)
    this.nodes.clear()
    this.running.clear()
    this.snapshot = undefined
    for (const entry of entries) {
      this.detail(entry)
      const previous = prior.get(entry.branchId)
      const node = this.nodes.get(entry.branchId)
      if (previous === undefined || node === undefined) continue
      if (node.title === undefined && previous.title !== undefined) node.title = previous.title
      if (previous.rawPurpose) {
        node.purpose = previous.purpose
        node.rawPurpose = true
      } else if (!node.rawPurpose && node.purpose === "" && previous.purpose !== "") {
        node.purpose = previous.purpose
      }
    }
  }

  detail(entry: BranchEntry): void {
    if (entry.branchId === ROOT_BRANCH_ID) return
    this.snapshot = undefined
    const previous = this.nodes.get(entry.branchId)
    const entryTitle = nonEmptyTitle(entry.title)
    const blankTitle = entry.title !== undefined && entryTitle === undefined
    const title = entryTitle ?? previous?.title
    const rawPurpose = blankTitle || (previous?.rawPurpose ?? false)
    const purpose = blankTitle
      ? ""
      : previous?.rawPurpose
        ? previous.purpose
        : entry.purpose === undefined
          ? previous?.purpose ?? ""
          : branchPurposeSummary(entry.purpose)
    const previousTerminal = previous?.ended !== undefined && previous.ended.kind !== "ending" ? previous.ended : undefined
    const ended = entry.state === "ending"
      ? (previousTerminal ?? { kind: "ending" as const })
      : entry.end !== undefined
        ? endedState(entry.end.source, entry.end.ancestor)
        : entry.state === "ended"
          ? (previousTerminal ?? { kind: "ended" as const })
          : previous?.ended
    this.nodes.set(entry.branchId, {
      id: entry.branchId, parentId: entry.parentBranchId!, at: entry.branchPoint!,
      ...(title === undefined ? {} : { title }),
      purpose,
      rawPurpose,
      cutMessages: entry.cutMessages ?? previous?.cutMessages,
      order: previous?.order ?? this.nodes.size, failed: entry.state === "creation_failed",
      ended,
    })
  }

  /** Folds one event of `branchId` into the tree. Repeated facts are idempotent. */
  apply(branchId: string, event: SessionEvent): void {
    const content = event.content
    switch (content.kind) {
      case "branch-create": {
        const title = nonEmptyTitle(content.title)
        const purpose = branchPurposeSummary(content.prompt)
        const existing = this.nodes.get(content.branchId)
        if (existing !== undefined) {
          let updated = false
          if (existing.title === undefined && title !== undefined) {
            existing.title = title
            updated = true
          }
          if (!existing.rawPurpose || existing.purpose !== purpose) {
            existing.purpose = purpose
            existing.rawPurpose = true
            updated = true
          }
          if (updated) this.snapshot = undefined
          return
        }
        this.snapshot = undefined
        this.nodes.set(content.branchId, {
          id: content.branchId,
          parentId: branchId,
          ...(title === undefined ? {} : { title }),
          purpose,
          rawPurpose: true,
          at: content.at ?? event.sequence,
          order: this.nodes.size,
          failed: false,
          ended: undefined,
        })
        break
      }
      case "branch-create-failed": {
        this.snapshot = undefined
        const node = this.nodes.get(content.branchId) ?? {
          id: content.branchId,
          parentId: branchId,
          purpose: "",
          rawPurpose: false,
          at: event.sequence,
          order: this.nodes.size,
          failed: false,
          ended: undefined,
        }
        node.failed = true
        this.nodes.set(node.id, node)
        break
      }
      case "branch-end": {
        const node = this.nodes.get(branchId)
        if (node !== undefined) {
          node.ended = { kind: "ending" }
          this.snapshot = undefined
        }
        break
      }
      case "branch-ended": {
        const node = this.nodes.get(content.branchId)
        if (node !== undefined) {
          node.ended = endedState(content.source, content.ancestor)
          this.snapshot = undefined
        }
        break
      }
      default:
        break
    }
  }

  setRunning(branchId: string, running: boolean): void {
    if (branchId !== ROOT_BRANCH_ID && this.running.has(branchId) !== running) this.snapshot = undefined
    if (running) this.running.add(branchId)
    else this.running.delete(branchId)
  }

  has(branchId: string): boolean {
    return this.nodes.has(branchId)
  }

  /** Every line in tree order: main first, then children by cut and opening order. */
  views(): LineView[] {
    if (this.snapshot) return this.snapshot
    const out: LineView[] = [
      { id: ROOT_BRANCH_ID, parentId: null, purpose: "", rawPurpose: false, state: { kind: ROOT_BRANCH_ID }, cut: null, depth: 0 },
    ]
    const children = new Map<string, LineNode[]>()
    for (const node of this.nodes.values()) {
      const siblings = children.get(node.parentId) ?? []
      siblings.push(node)
      children.set(node.parentId, siblings)
    }
    for (const siblings of children.values()) {
      siblings.sort((left, right) => left.at - right.at || left.order - right.order)
    }
    const push = (node: LineNode, depth: number): void => {
      out.push({
        id: node.id,
        parentId: node.parentId,
        ...(node.title === undefined ? {} : { title: node.title }),
        purpose: node.purpose,
        rawPurpose: node.rawPurpose,
        state: this.stateOf(node),
        cut: { sequence: node.at, messages: node.cutMessages },
        depth,
      })
    }
    const seen = new Set<string>()
    const walk = (parent: string, depth: number): void => {
      for (const node of children.get(parent) ?? []) {
        if (seen.has(node.id)) continue
        seen.add(node.id)
        push(node, depth)
        walk(node.id, depth + 1)
      }
    }
    walk(ROOT_BRANCH_ID, 1)
    for (const node of this.nodes.values()) {
      if (seen.has(node.id)) continue
      seen.add(node.id)
      push(node, 1)
      walk(node.id, 2)
    }
    this.snapshot = out
    return out
  }

  private stateOf(node: LineNode): LineState {
    if (node.failed) return { kind: "creation-failed" }
    if (node.ended !== undefined) return node.ended
    return this.running.has(node.id) ? { kind: "working" } : { kind: "waiting" }
  }

}
function nonEmptyTitle(title: string | undefined): string | undefined {
  const trimmed = title?.trim()
  return trimmed ? trimmed : undefined
}

function endedState(source: { kind: string }, ancestor: string | undefined): LineState {
  if (ancestor !== undefined) return { kind: "ended-with", ancestor }
  return source.kind === "tool" ? endsItself : endsByOperation
}
