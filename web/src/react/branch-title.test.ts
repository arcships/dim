import { effect, stop } from "@vue/reactivity"
import { act, createElement } from "react"
import { createRoot, type Root } from "react-dom/client"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

vi.hoisted(() => {
  if (typeof window !== "undefined" && typeof window.matchMedia !== "function") {
    Object.defineProperty(window, "matchMedia", {
      writable: true,
      value: (query: string) => ({
        matches: false,
        media: query,
        onchange: null,
        addEventListener() {},
        removeEventListener() {},
        addListener() {},
        removeListener() {},
        dispatchEvent: () => false,
      }),
    })
  }
  if (typeof globalThis.CSS === "undefined") {
    Object.defineProperty(globalThis, "CSS", {
      writable: true,
      value: { escape: (value: string) => value },
    })
  }
  if (typeof globalThis.ResizeObserver === "undefined") {
    globalThis.ResizeObserver = class ResizeObserver {
      constructor(private readonly callback: ResizeObserverCallback) {}
      observe(target: Element) {
        this.callback([{
          target,
          contentRect: { x: 0, y: 0, width: 800, height: 600, top: 0, right: 800, bottom: 600, left: 0, toJSON() { return {} } },
          borderBoxSize: [{ inlineSize: 800, blockSize: 600 }],
          contentBoxSize: [{ inlineSize: 800, blockSize: 600 }],
          devicePixelContentBoxSize: [{ inlineSize: 800, blockSize: 600 }],
        }], this)
      }
      unobserve() {}
      disconnect() {}
    }
  }
  if (typeof globalThis.IntersectionObserver === "undefined") {
    globalThis.IntersectionObserver = class IntersectionObserver {
      readonly root = null
      readonly rootMargin = ""
      readonly thresholds = []
      observe() {}
      unobserve() {}
      disconnect() {}
      takeRecords() { return [] }
    }
  }
})

import type { LineView } from "../lines"
import { BRANCH_CREATE_TITLE_FEATURE, ROOT_BRANCH_ID, type SessionSummary } from "../rpc/protocol"
import type { SessionView } from "../stores/chat"
import { readDelegationInventory } from "./delegations"
import { chat, connection, sessions } from "./stores"
import { Timeline } from "./timeline"
import { SessionPane, WorkspaceApp } from "./workspace"

;(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true

function setInputValue(element: HTMLInputElement | HTMLTextAreaElement, value: string) {
  const proto = element instanceof HTMLTextAreaElement ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype
  const setter = Object.getOwnPropertyDescriptor(proto, "value")?.set
  setter?.call(element, value)
  element.dispatchEvent(new Event("input", { bubbles: true }))
  element.dispatchEvent(new Event("change", { bubbles: true }))
}

function makeHello(features: string[]) {
  return {
    instanceId: "test-daemon",
    serverVersion: "0.0.0-test",
    protocolVersion: 4,
    features,
  }
}

function deferred<T = void>() {
  let resolve!: (value: T) => void
  let reject!: (reason?: unknown) => void
  const promise = new Promise<T>((yes, no) => {
    resolve = yes
    reject = no
  })
  return { promise, resolve, reject }
}

function waitForState(check: () => boolean): Promise<void> {
  if (check()) return Promise.resolve()
  return new Promise((resolve) => {
    const runner = effect(() => {
      if (!check()) return
      stop(runner)
      resolve()
    })
  })
}

async function waitForDom(rootNode: Node, check: () => boolean): Promise<void> {
  await act(async () => {})
  if (check()) return
  await new Promise<void>((resolve) => {
    const observer = new MutationObserver(() => {
      if (!check()) return
      observer.disconnect()
      resolve()
    })
    observer.observe(rootNode, { childList: true, subtree: true, characterData: true, attributes: true })
    if (check()) {
      observer.disconnect()
      resolve()
    }
  })
  await act(async () => {})
}

describe("branch title UI", () => {
  let container: HTMLDivElement
  let root: Root

  beforeEach(() => {
    container = document.createElement("div")
    document.body.appendChild(container)
    root = createRoot(container)
    window.history.replaceState(null, "", "/")
    connection.phase = "connected"
    connection.hello = makeHello([
      "session.branch_create",
      BRANCH_CREATE_TITLE_FEATURE,
      "session.fork",
      "session.branches",
      "session.branch.get",
      "session.history.latestTurn",
      "session.methods",
      "schedule.list",
    ])
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(() => ({
      x: 0, y: 0, width: 800, height: 600, top: 0, right: 800, bottom: 600, left: 0, toJSON() { return {} },
    }))
    vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(600)
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(600)
  })

  afterEach(async () => {
    vi.useRealTimers()
    await act(async () => {
      root.unmount()
    })
    container.remove()
    connection.hello = undefined
    connection.phase = "connecting"
    chat.forget("s-1")
    sessions.summaries = []
    sessions.byId.clear()
    sessions.loaded = false
    sessions.error = ""
    vi.restoreAllMocks()
  })

  async function render(node: React.ReactNode) {
    await act(async () => {
      root.render(node)
    })
  }

  it("wires the real new-line modal through BranchConversation to session.branch_create with verbatim prompt and optional title", async () => {
    const rpcCalls: Array<{ method: string; params: Record<string, unknown> }> = []
    const openedBranches: string[] = []
    let failNextCreate = false
    vi.spyOn(connection.client, "call").mockImplementation(async (method: string, params: Record<string, unknown>, read?: (value: unknown) => unknown) => {
      rpcCalls.push({ method, params })
      if (method === "session.branch_create") {
        if (failNextCreate) {
          failNextCreate = false
          throw new Error("Branch title rejected by daemon")
        }
        const reply = { branch: { branchId: `b-${rpcCalls.length}`, parentBranchId: params.parentBranchId, branchPoint: params.at, ...(params.title === undefined ? {} : { title: params.title }) } }
        return read ? read(reply) : reply
      }
      if (method === "schedule.list") return read ? read({ jobs: [] }) : { jobs: [] }
      if (method === "ui.extensions.list") return { revision: 1, extensions: [], errors: [] }
      throw new Error(`Unexpected RPC: ${method}`)
    })

    const rawPrompt = "    const x = 1\n    return x\n"
    const view: SessionView = {
      sessionId: "s-1",
      status: "ready",
      error: "",
      defaultBranchId: ROOT_BRANCH_ID,
      running: false,
      stopping: false,
      sessionRunning: false,
      model: undefined,
      permission: undefined,
      permissionVersion: undefined,
      toolMode: undefined,
      goal: undefined,
      retry: undefined,
      lastTurnEnd: 2,
      historyError: undefined,
      rows: [
        {
          kind: "user",
          key: "user-1",
          text: rawPrompt,
          at: 1000,
          sequence: 1,
          cut: 0,
          inputId: "in-1",
          settled: true,
        },
      ],
      queued: [],
      earlier: false,
      loadingEarlier: false,
      lines: [
        { id: ROOT_BRANCH_ID, parentId: null, purpose: "", state: { kind: ROOT_BRANCH_ID }, cut: null, depth: 0 },
      ],
      branches: {},
      approvals: [],
      questions: [],
      methods: [],
      delegationRevision: 0,
    }
    chat.views["s-1"] = view
    vi.spyOn(chat, "ensureLine").mockImplementation(() => {})

    await render(createElement(SessionPane, {
      id: "s-1",
      active: true,
      readOnly: false,
      sessionDirectoryError: "",
      connected: true,
      openSession: () => {},
      openMember: () => {},
      openBranch: (branchId: string) => { openedBranches.push(branchId) },
      newSession: () => {},
      scheduled: () => {},
      openSettings: () => {},
    }))

    const branchTrigger = container.querySelector<HTMLButtonElement>('button[aria-label="Start a line from this message"]')!
    expect(branchTrigger).not.toBeNull()
    await act(async () => {
      branchTrigger.click()
    })

    const titleInput = document.body.querySelector<HTMLInputElement>('.rw-conversation-action input[type="text"]')!
    expect(titleInput).not.toBeNull()
    expect(document.body.querySelector(".rw-conversation-action label")?.textContent).toBe("Title (optional)")

    for (const invalid of ["\u2028CI", "CI\u2029", "CI\u0085", "CI\u2028tags", "🎉".repeat(121)]) {
      await act(async () => {
        setInputValue(titleInput, invalid)
      })
      expect(titleInput.getAttribute("aria-invalid")).toBe("true")
      const submitBtn = document.body.querySelector<HTMLButtonElement>('.rw-conversation-action button[type="submit"]')!
      expect(submitBtn.disabled).toBe(true)
      const form = document.body.querySelector<HTMLFormElement>(".rw-conversation-action form")!
      await act(async () => {
        form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
      })
    }
    expect(rpcCalls.filter((call) => call.method === "session.branch_create")).toHaveLength(0)

    failNextCreate = true
    await act(async () => {
      setInputValue(titleInput, "🎉".repeat(120))
    })
    expect(titleInput.getAttribute("aria-invalid")).toBeNull()
    await act(async () => {
      document.body.querySelector<HTMLFormElement>(".rw-conversation-action form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    expect(document.body.querySelector('.rw-conversation-action [role="alert"]')?.textContent).toBe("Branch title rejected by daemon")
    expect(rpcCalls.filter((call) => call.method === "session.branch_create")[0]!.params.title).toBe("🎉".repeat(120))

    await act(async () => {
      setInputValue(titleInput, "  CI watch  ")
    })
    await act(async () => {
      document.body.querySelector<HTMLFormElement>(".rw-conversation-action form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    const branchCalls = rpcCalls.filter((call) => call.method === "session.branch_create")
    expect(branchCalls).toHaveLength(2)
    expect(branchCalls[1]!.params).toEqual({
      sessionId: "s-1",
      parentBranchId: ROOT_BRANCH_ID,
      at: 0,
      prompt: rawPrompt,
      title: "CI watch",
    })
    expect(openedBranches).toHaveLength(1)

    await act(async () => {
      branchTrigger.click()
    })
    const reopenedTitle = document.body.querySelector<HTMLInputElement>('.rw-conversation-action input[type="text"]')!
    expect(reopenedTitle.value).toBe("")
    await act(async () => {
      setInputValue(reopenedTitle, "   ")
    })
    await act(async () => {
      document.body.querySelector<HTMLFormElement>(".rw-conversation-action form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    const afterBlank = rpcCalls.filter((call) => call.method === "session.branch_create")
    expect(afterBlank).toHaveLength(3)
    expect("title" in afterBlank[2]!.params).toBe(false)
    expect(afterBlank[2]!.params.prompt).toBe(rawPrompt)

    await act(async () => {
      connection.hello = makeHello(["session.branch_create", "session.fork", "session.branches", "session.branch.get"])
      await Promise.resolve()
    })
    await act(async () => {
      branchTrigger.click()
    })
    expect(document.body.querySelector('.rw-conversation-action input[type="text"]')).toBeNull()
    await act(async () => {
      document.body.querySelector<HTMLFormElement>(".rw-conversation-action form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    const afterDowngrade = rpcCalls.filter((call) => call.method === "session.branch_create")
    expect(afterDowngrade).toHaveLength(4)
    expect("title" in afterDowngrade[3]!.params).toBe(false)
    expect(afterDowngrade[3]!.params.prompt).toBe(rawPrompt)

    await act(async () => {
      connection.hello = makeHello(["session.branch_create", BRANCH_CREATE_TITLE_FEATURE, "session.fork", "session.branches", "session.branch.get"])
      await Promise.resolve()
    })
    const forkTrigger = container.querySelector<HTMLButtonElement>('button[aria-label="Fork before this message"]')!
    expect(forkTrigger).not.toBeNull()
    await act(async () => {
      forkTrigger.click()
    })
    expect(document.body.querySelector('.rw-conversation-action input[type="text"]')).toBeNull()
    expect(document.body.querySelector(".rw-conversation-action")?.textContent).toContain("Fork session")
  })

  it("loads sidebar branch details through WorkspaceApp, shares them when opening the session, and handles failures", async () => {
    const branchGetCalls: string[] = []
    const okReadDone = deferred()
    const failReadDone = deferred()
    const summary: SessionSummary = {
      sessionId: "s-1",
      cwd: "/repo/dim",
      model: { providerId: "p", modelId: "m" },
      createdAt: 1,
      updatedAt: 2,
      running: false,
      sequence: 5,
      title: "Session one",
      titleSource: "manual",
      titleRevision: 1,
    }
    sessions.summaries = [summary]
    sessions.byId.set("s-1", summary)
    sessions.loaded = true
    window.history.replaceState(null, "", "/chat/new")

    vi.spyOn(connection.client, "call").mockImplementation(async (method: string, params: Record<string, unknown>, read?: (value: unknown) => unknown) => {
      if (method === "session.branches") {
        const reply = {
          branches: [
            { branchId: ROOT_BRANCH_ID, state: "open", head: 1 },
            { branchId: "b-titled", parentBranchId: ROOT_BRANCH_ID, branchPoint: 1, state: "open", head: 2, title: "CI watch" },
            { branchId: "b-legacy-ok", parentBranchId: ROOT_BRANCH_ID, branchPoint: 2, state: "open", head: 3 },
            { branchId: "b-legacy-fail", parentBranchId: ROOT_BRANCH_ID, branchPoint: 3, state: "open", head: 4 },
          ],
          defaultBranchId: ROOT_BRANCH_ID,
        }
        return read ? read(reply) : reply
      }
      if (method === "session.branch.get") {
        const id = String(params.branchId)
        branchGetCalls.push(id)
        if (id === "b-legacy-fail") {
          failReadDone.resolve()
          throw new Error("detail unavailable")
        }
        const reply = {
          branchId: id,
          parentBranchId: ROOT_BRANCH_ID,
          branchPoint: 2,
          state: "open",
          head: 3,
          purpose: `    ${"🎉".repeat(116)}TAIL\nsecond line`,
        }
        okReadDone.resolve()
        return read ? read(reply) : reply
      }
      if (method === "session.attach") return read ? read({ model: { providerId: "p", modelId: "m" } }) : { model: { providerId: "p", modelId: "m" } }
      if (method === "session.methods") {
        const reply = { methods: [{ name: "session.input.pending" }, { name: "session.question.pending" }, { name: "session.turn.get" }] }
        return read ? read(reply) : reply
      }
      if (method === "session.history") return read ? read({ events: [], through: 1, nextAfter: 1, done: true }) : { events: [], through: 1, nextAfter: 1, done: true }
      if (method === "session.input.pending") return read ? read({ branchId: params.branchId, through: params.through ?? 1, inputs: [], next: null }) : { branchId: params.branchId, through: params.through ?? 1, inputs: [], next: null }
      if (method === "session.question.pending") return read ? read({ branchId: params.branchId, through: params.through ?? 1, batches: [], next: null }) : { branchId: params.branchId, through: params.through ?? 1, batches: [], next: null }
      if (method === "session.turn.get") return read ? read({ branchId: params.branchId, through: params.through ?? 1, turn: null, output: null }) : { branchId: params.branchId, through: params.through ?? 1, turn: null, output: null }
      if (method === "schedule.list") return read ? read({ jobs: [] }) : { jobs: [] }
      if (method === "ui.extensions.list") return { revision: 1, extensions: [], errors: [] }
      if (method === "provider.models.query") return { models: [], next: null }
      if (method === "session.model.preview") return { model: { providerId: "p", modelId: "m" } }
      return {}
    })

    await render(createElement(WorkspaceApp))
    await act(async () => {
      await Promise.all([okReadDone.promise, failReadDone.promise])
    })
    await waitForDom(container, () =>
      [...container.querySelectorAll<HTMLButtonElement>(".rw-directory-member")].some(
        (button) => button.textContent?.trim() === "🎉".repeat(116),
      ),
    )

    const branchButtons = [...container.querySelectorAll<HTMLButtonElement>(".rw-directory-member")]
    expect(branchButtons.map((button) => button.textContent?.trim())).toEqual([
      "CI watch",
      "🎉".repeat(116),
      "Untitled branch",
    ])
    expect(branchButtons[0]!.getAttribute("aria-label")).toBe("CI watch")
    expect(container.querySelector('[aria-label="Actions for CI watch"]')).not.toBeNull()
    expect(branchGetCalls.sort()).toEqual(["b-legacy-fail", "b-legacy-ok"])

    const sessionRow = container.querySelector<HTMLButtonElement>('.rw-directory-session[aria-label="Session one"]')!
    await act(async () => {
      sessionRow.click()
    })
    await waitForState(() => chat.views["s-1"] !== undefined && chat.views["s-1"].status !== "loading")
    expect(chat.views["s-1"]?.error).toBe("")
    expect(chat.views["s-1"]?.status).toBe("ready")
    await waitForDom(container, () => container.querySelectorAll(".rw-branch-shortcut").length === 4)
    const overviewShortcuts = [...container.querySelectorAll<HTMLButtonElement>(".rw-branch-shortcut")]
      .map((button) => button.querySelector("span")?.textContent)
    expect(overviewShortcuts).toEqual(["Root branch", "CI watch", "🎉".repeat(116), "Untitled branch"])
    expect(branchGetCalls.filter((id) => id === "b-legacy-ok")).toHaveLength(1)

    const searchInput = container.querySelector<HTMLInputElement>('.rw-directory-search input[type="search"]')!
    await act(async () => {
      setInputValue(searchInput, "CI watch")
    })
    const filteredButtons = [...container.querySelectorAll<HTMLButtonElement>(".rw-directory-member")]
    expect(filteredButtons.map((button) => button.textContent?.trim())).toEqual(["CI watch"])
  })

  it("shows line titles across timeline cross-line notices, overview, header, scheduled reminders, and real delegation panels", async () => {
    const lines: LineView[] = [
      { id: ROOT_BRANCH_ID, parentId: null, purpose: "", state: { kind: ROOT_BRANCH_ID }, cut: null, depth: 0 },
      { id: "b-titled", parentId: ROOT_BRANCH_ID, title: "CI watch", purpose: "Check cold start", state: { kind: "waiting" }, cut: { sequence: 1, messages: undefined }, depth: 1 },
      { id: "b-purpose", parentId: ROOT_BRANCH_ID, purpose: "Fallback task", state: { kind: "waiting" }, cut: { sequence: 2, messages: undefined }, depth: 1 },
    ]
    const opened: string[] = []
    await render(createElement(Timeline, {
      sessionId: "s-1",
      lines,
      rows: [
        { kind: "line", key: "line-1", branchId: "b-titled", purpose: "Check cold start" },
        { kind: "line", key: "line-2", branchId: "b-purpose", purpose: "Fallback task" },
        { kind: "source-message", key: "notice-3", from: "b-titled", steer: false, final: false, body: "keep body b-titled verbatim" },
        { kind: "source-idle", key: "notice-4", branch: "b-purpose", status: "idle" },
        { kind: "source-ended", key: "notice-5", branch: "b-titled" },
        { kind: "source-ended", key: "notice-6", branch: "b-unknown" },
      ],
      queued: [],
      active: true,
      working: false,
      earlier: false,
      loadingEarlier: false,
      connected: true,
      loadEarlier: async () => {},
      actions: { openLine: (id) => opened.push(id) },
      children: null,
    }))

    const links = [...container.querySelectorAll<HTMLButtonElement>(".rw-line-link")]
    expect(links.map((button) => button.textContent?.trim())).toEqual(["CI watch", "Fallback task"])
    await act(async () => {
      links[0]!.click()
    })
    expect(opened).toEqual(["b-titled"])

    const sourceArticle = container.querySelector("article")!
    expect(sourceArticle.querySelector("small")?.textContent).toBe("CI watch")
    expect(sourceArticle.textContent).toContain("keep body b-titled verbatim")
    const notices = [...container.querySelectorAll<HTMLParagraphElement>("p.rw-notice")].map((el) => el.textContent?.trim())
    expect(notices).toContain("Fallback task · idle")
    expect(notices).toContain("CI watch ended")
    expect(notices).toContain("b-unknown ended")

    const branchGetCalls: string[] = []
    let failLegacyOnce = true
    const legacyDetail = deferred<{ branchId: string; parentBranchId: string; branchPoint: number; state: "open"; head: number; purpose: string }>()
    const legacyRequested = deferred()
    const scheduleLoaded = deferred()
    const collabDone = deferred()
    const execDone = deferred()
    vi.spyOn(connection.client, "call").mockImplementation(async (method: string, params: Record<string, unknown>, read?: (value: unknown) => unknown) => {
      if (method === "session.attach") return read ? read({ model: { providerId: "p", modelId: "m" } }) : { model: { providerId: "p", modelId: "m" } }
      if (method === "session.methods") {
        const reply = {
          methods: [
            { name: "session.input.pending" },
            { name: "session.question.pending" },
            { name: "session.turn.get" },
            { name: "session.collaboration.pending" },
            { name: "session.collaboration.finished" },
            { name: "session.exec.pending" },
            { name: "session.exec.finished" },
          ],
        }
        return read ? read(reply) : reply
      }
      if (method === "session.history") return read ? read({ events: [], through: 1, nextAfter: 1, done: true }) : { events: [], through: 1, nextAfter: 1, done: true }
      if (method === "session.input.pending") return read ? read({ branchId: params.branchId, through: params.through ?? 1, inputs: [], next: null }) : { branchId: params.branchId, through: params.through ?? 1, inputs: [], next: null }
      if (method === "session.question.pending") return read ? read({ branchId: params.branchId, through: params.through ?? 1, batches: [], next: null }) : { branchId: params.branchId, through: params.through ?? 1, batches: [], next: null }
      if (method === "session.turn.get") return read ? read({ branchId: params.branchId, through: params.through ?? 1, turn: null, output: null }) : { branchId: params.branchId, through: params.through ?? 1, turn: null, output: null }
      if (method === "session.branches") {
        const reply = {
          branches: [
            { branchId: ROOT_BRANCH_ID, state: "open", head: 1 },
            { branchId: "b-titled", parentBranchId: ROOT_BRANCH_ID, branchPoint: 1, state: "open", head: 2, title: "CI watch" },
            { branchId: "b-legacy-detail", parentBranchId: ROOT_BRANCH_ID, branchPoint: 3, state: "open", head: 4 },
          ],
          defaultBranchId: ROOT_BRANCH_ID,
        }
        return read ? read(reply) : reply
      }
      if (method === "session.branch.get") {
        const id = String(params.branchId)
        branchGetCalls.push(id)
        if (id === "b-titled") {
          const reply = { branchId: id, parentBranchId: ROOT_BRANCH_ID, branchPoint: 1, state: "open", head: 2, title: "CI watch" }
          return read ? read(reply) : reply
        }
        if (id === "b-legacy-detail") {
          if (failLegacyOnce) {
            failLegacyOnce = false
            throw new Error("initial detail unavailable")
          }
          legacyRequested.resolve()
          const reply = await legacyDetail.promise
          return read ? read(reply) : reply
        }
        throw new Error(`Unexpected branch.get: ${id}`)
      }
      if (method === "schedule.list") {
        const reply = {
          jobs: [
            {
              id: "job-1",
              name: "Nightly check",
              enabled: true,
              schedule: { every_minutes: 60 },
              target: { kind: "session", session_id: "s-1", branch_id: "b-titled", input_mode: "queue" },
              prompt: "check",
              revision: 1,
              created_by: "user",
            },
            {
              id: "job-2",
              name: "Legacy check",
              enabled: true,
              schedule: { every_minutes: 60 },
              target: { kind: "session", session_id: "s-1", branch_id: "b-legacy-detail", input_mode: "queue" },
              prompt: "check",
              revision: 1,
              created_by: "user",
            },
          ],
        }
        scheduleLoaded.resolve()
        return read ? read(reply) : reply
      }
      if (method === "session.collaboration.pending") {
        if (params.branchId === "b-legacy-detail" && params.after === undefined) {
          const reply = {
            through: 1,
            next: "page-2",
            requests: [{
              eventId: "t-collab-1",
              startedAt: 1,
              request: { title: "Subagent work", prompt: "Inspect trace" },
              delivery: { status: "ok", agent_id: "a:1" },
            }],
          }
          return read ? read(reply) : reply
        }
        if (params.branchId === "b-legacy-detail" && params.after === "page-2") {
          const reply = {
            through: 1,
            next: null,
            requests: [{
              eventId: "t-collab-2",
              startedAt: 2,
              request: { title: "Subagent follow-up", prompt: "Inspect logs" },
              delivery: { status: "ok", agent_id: "a:2" },
            }],
          }
          return read ? read(reply) : reply
        }
        return read ? read({ through: 1, next: null, requests: [] }) : { through: 1, next: null, requests: [] }
      }
      if (method === "session.collaboration.finished") {
        if (params.branchId === "b-legacy-detail") collabDone.resolve()
        return read ? read({ requests: [] }) : { requests: [] }
      }
      if (method === "session.exec.pending") {
        const reply = {
          through: 1,
          next: null,
          tasks: params.branchId === "b-legacy-detail" ? [{
            taskId: "cmd-1",
            startedAt: 1,
            title: "Run check",
            description: "Run check",
          }] : [],
        }
        return read ? read(reply) : reply
      }
      if (method === "session.exec.finished") {
        if (params.branchId === "b-legacy-detail") execDone.resolve()
        return read ? read({ tasks: [] }) : { tasks: [] }
      }
      if (method === "ui.extensions.list") return { revision: 1, extensions: [], errors: [] }
      throw new Error(`Unexpected call: ${method}`)
    })

    chat.open("s-1")
    await waitForState(() => chat.views["s-1"] !== undefined && chat.views["s-1"].status !== "loading")
    expect(chat.views["s-1"]?.error).toBe("")
    expect(chat.views["s-1"]?.status).toBe("ready")
    expect(chat.views["s-1"]?.lines.find((line) => line.id === "b-legacy-detail")?.purpose).toBe("")

    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] })
    await render(createElement(SessionPane, {
      id: "s-1",
      active: true,
      branch: "b-titled",
      readOnly: true,
      sessionDirectoryError: "",
      connected: true,
      openSession: () => {},
      openMember: () => {},
      openBranch: () => {},
      newSession: () => {},
      scheduled: () => {},
      openSettings: () => {},
    }))
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100)
      await Promise.all([scheduleLoaded.promise, collabDone.promise, execDone.promise, legacyRequested.promise])
    })
    await act(async () => {
      legacyDetail.resolve({
        branchId: "b-legacy-detail",
        parentBranchId: ROOT_BRANCH_ID,
        branchPoint: 3,
        state: "open",
        head: 4,
        purpose: "Hydrated delegation line\nmore",
      })
      await waitForState(() => chat.views["s-1"]?.lines.find((line) => line.id === "b-legacy-detail")?.purpose === "Hydrated delegation line")
    })
    await waitForDom(container, () =>
      [...container.querySelectorAll<HTMLButtonElement>(".rw-dock-chip")].some((button) => button.textContent?.includes("Subagents"))
      && [...container.querySelectorAll<HTMLButtonElement>(".rw-dock-chip")].some((button) => button.textContent?.includes("Background Tasks")),
    )

    expect(container.querySelector(".rw-centered-line span")?.textContent).toBe("CI watch")
    expect(container.querySelector(".rw-centered-line")?.getAttribute("aria-label")).toContain("CI watch")
    const shortcuts = [...container.querySelectorAll<HTMLButtonElement>(".rw-branch-shortcut")]
    expect(shortcuts.map((button) => [button.title, button.querySelector("span")?.textContent])).toEqual([
      ["Root branch", "Root branch"],
      ["CI watch", "CI watch"],
      ["Hydrated delegation line", "Hydrated delegation line"],
    ])
    expect(branchGetCalls.filter((id) => id === "b-legacy-detail")).toHaveLength(2)

    const remindersTrigger = [...container.querySelectorAll<HTMLButtonElement>(".rw-dock-chip")]
      .find((button) => button.textContent?.includes("Scheduled reminders"))!
    expect(remindersTrigger).not.toBeNull()
    await act(async () => {
      remindersTrigger.click()
    })
    const reminderRows = [...document.body.querySelectorAll<HTMLButtonElement>(".rw-delegation-row")]
      .map((button) => button.textContent ?? "")
    expect(reminderRows.some((text) => text.includes("Nightly check") && text.includes("CI watch"))).toBe(true)
    expect(reminderRows.some((text) => text.includes("Legacy check") && text.includes("Hydrated delegation line"))).toBe(true)

    const subagentsTrigger = [...container.querySelectorAll<HTMLButtonElement>(".rw-dock-chip")]
      .find((button) => button.textContent?.includes("Subagents"))!
    expect(subagentsTrigger).not.toBeNull()
    await act(async () => {
      subagentsTrigger.click()
    })
    const subagentRows = [...document.body.querySelectorAll<HTMLButtonElement>(".rw-delegation-row")]
    expect(subagentRows.map((button) => button.textContent ?? "").filter((text) => text.includes("Hydrated delegation line"))).toHaveLength(2)
    const taskRow = subagentRows.find((button) => button.textContent?.includes("Subagent work"))!
    await act(async () => {
      taskRow.click()
    })
    expect(document.body.querySelector(".rw-delegation-list .rw-muted")?.textContent).toContain("Hydrated delegation line")

    const backgroundTrigger = [...container.querySelectorAll<HTMLButtonElement>(".rw-dock-chip")]
      .find((button) => button.textContent?.includes("Background Tasks"))!
    expect(backgroundTrigger).not.toBeNull()
    await act(async () => {
      backgroundTrigger.click()
    })
    const backgroundRow = [...document.body.querySelectorAll<HTMLButtonElement>(".rw-delegation-row")]
      .find((button) => button.textContent?.includes("Run check"))!
    expect(backgroundRow.textContent).toContain("Hydrated delegation line")
    await act(async () => {
      backgroundRow.click()
    })
    expect(document.body.querySelector(".rw-delegation-list .rw-muted")?.textContent).toContain("Hydrated delegation line")

    let cancelMidRead = false
    const midReadHeld = deferred<{ branchId: string; parentBranchId: string; branchPoint: number; state: "open"; head: number; purpose: string }>()
    const midReadStarted = deferred()
    vi.spyOn(connection.client, "call").mockImplementation(async (method: string, params: Record<string, unknown>, read?: (value: unknown) => unknown) => {
      if (method === "session.branches") {
        const reply = {
          branches: [
            { branchId: "b-err", parentBranchId: ROOT_BRANCH_ID, branchPoint: 1, state: "open", head: 2 },
            { branchId: "b-cancel", parentBranchId: ROOT_BRANCH_ID, branchPoint: 2, state: "open", head: 3 },
          ],
          defaultBranchId: ROOT_BRANCH_ID,
        }
        return read ? read(reply) : reply
      }
      if (method === "session.collaboration.pending") {
        if (params.branchId === "b-err") throw new Error("pending failed")
        const reply = {
          through: 1,
          next: null,
          requests: [{
            eventId: "t-cancel",
            startedAt: 1,
            request: { title: "Cancelled task", prompt: "Stop" },
            delivery: { status: "ok", agent_id: "a:3" },
          }],
        }
        return read ? read(reply) : reply
      }
      if (method === "session.collaboration.finished") return read ? read({ requests: [] }) : { requests: [] }
      if (method === "session.branch.get") {
        if (params.branchId === "b-err") {
          const reply = { branchId: "b-err", parentBranchId: ROOT_BRANCH_ID, branchPoint: 1, state: "open", head: 2, purpose: "Error line" }
          return read ? read(reply) : reply
        }
        midReadStarted.resolve()
        const reply = await midReadHeld.promise
        return read ? read(reply) : reply
      }
      throw new Error(`Unexpected call: ${method}`)
    })
    const inventoryPromise = readDelegationInventory("s-1", () => cancelMidRead)
    await midReadStarted.promise
    cancelMidRead = true
    midReadHeld.resolve({ branchId: "b-cancel", parentBranchId: ROOT_BRANCH_ID, branchPoint: 2, state: "open", head: 3, purpose: "Cancel line" })
    const inventory = await inventoryPromise
    expect(inventory.errors).toEqual(["Error line · pending failed"])
    expect(inventory.tasks).toEqual([])
  })
})
