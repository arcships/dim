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
import { SessionDirectory, type BranchDirectory } from "./sidebar"
import { chat, connection, sessions } from "./stores"
import { Timeline } from "./timeline"
import { ConversationActionDialog, SessionPane } from "./workspace"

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

describe("branch title UI", () => {
  let container: HTMLDivElement
  let root: Root

  beforeEach(() => {
    container = document.createElement("div")
    document.body.appendChild(container)
    root = createRoot(container)
    connection.hello = makeHello(["session.branch_create", BRANCH_CREATE_TITLE_FEATURE])
  })

  afterEach(async () => {
    await act(async () => {
      root.unmount()
    })
    container.remove()
    connection.hello = undefined
    delete chat.views["s-1"]
    sessions.summaries = []
    sessions.byId.clear()
    vi.restoreAllMocks()
  })

  async function render(node: React.ReactNode) {
    await act(async () => {
      root.render(node)
    })
  }

  it("shows optional title input only when session.branch_create.title is advertised and validates submission", async () => {
    const runs: Array<{ prompt: string; title: string | undefined }> = []
    const run = vi.fn(async (_action, prompt: string, title: string | undefined) => {
      runs.push({ prompt, title })
    })

    await render(createElement(ConversationActionDialog, {
      action: { kind: "branch", cut: 4, text: "Check cold start\nsecond line" },
      close: () => {},
      run,
    }))

    const titleInput = document.body.querySelector<HTMLInputElement>('input[type="text"]')
    expect(titleInput).not.toBeNull()
    expect(document.body.querySelector("label")?.textContent).toBe("Title (optional)")

    await act(async () => {
      setInputValue(titleInput!, "  CI watch  ")
    })

    const form = document.body.querySelector<HTMLFormElement>("form")!
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    expect(runs).toEqual([{ prompt: "Check cold start\nsecond line", title: "CI watch" }])

    await act(async () => {
      setInputValue(titleInput!, "   ")
    })
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    expect(runs[1]).toEqual({ prompt: "Check cold start\nsecond line", title: undefined })

    await act(async () => {
      setInputValue(titleInput!, "🎉".repeat(120))
    })
    expect(titleInput!.getAttribute("aria-invalid")).toBeNull()
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    expect(runs[2]).toEqual({ prompt: "Check cold start\nsecond line", title: "🎉".repeat(120) })

    await act(async () => {
      setInputValue(titleInput!, "🎉".repeat(121))
    })
    expect(titleInput!.getAttribute("aria-invalid")).toBe("true")
    expect(document.body.querySelector('[role="alert"]')?.textContent).toContain("120")
    const submitButton = document.body.querySelector<HTMLButtonElement>('button[type="submit"]')!
    expect(submitButton.disabled).toBe(true)
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    expect(runs).toHaveLength(3)

    await act(async () => {
      setInputValue(titleInput!, "first\u2028second")
    })
    expect(titleInput!.getAttribute("aria-invalid")).toBe("true")
    expect(submitButton.disabled).toBe(true)
    await act(async () => {
      form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    expect(runs).toHaveLength(3)

    await render(null)
    await render(createElement(ConversationActionDialog, {
      action: { kind: "branch", cut: 5, text: "Next task" },
      close: () => {},
      run,
    }))
    const reopenedInput = document.body.querySelector<HTMLInputElement>('input[type="text"]')
    expect(reopenedInput?.value).toBe("")

    await act(async () => {
      connection.hello = makeHello(["session.branch_create"])
      await Promise.resolve()
    })
    expect(document.body.querySelector('input[type="text"]')).toBeNull()
    const downgradedForm = document.body.querySelector<HTMLFormElement>("form")!
    await act(async () => {
      downgradedForm.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    expect(runs[3]).toEqual({ prompt: "Next task", title: undefined })

    await act(async () => {
      connection.hello = makeHello(["session.branch_create", BRANCH_CREATE_TITLE_FEATURE])
      await Promise.resolve()
    })
    const failingRun = vi.fn(async () => {
      throw new Error("Branch title rejected by daemon")
    })
    await render(createElement(ConversationActionDialog, {
      action: { kind: "branch", cut: 6, text: "Check logs" },
      close: () => {},
      run: failingRun,
    }))
    const errorForm = document.body.querySelector<HTMLFormElement>("form")!
    await act(async () => {
      errorForm.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    expect(document.body.querySelector('[role="alert"]')?.textContent).toBe("Branch title rejected by daemon")

    await render(createElement(ConversationActionDialog, {
      action: { kind: "fork", cut: 6, scope: "after-turn" },
      close: () => {},
      run,
    }))
    expect(document.body.querySelector('input[type="text"]')).toBeNull()
  })

  it("displays line titles in sidebar, falls back to purpose, searches titles, and skips branch.get when titled", async () => {
    const loadBranchName = vi.fn()
    const archived: Array<{ sessionId: string; branchId: string; title: string }> = []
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
    const lines: LineView[] = [
      { id: ROOT_BRANCH_ID, parentId: null, purpose: "", state: { kind: ROOT_BRANCH_ID }, cut: null, depth: 0 },
      { id: "b-titled", parentId: ROOT_BRANCH_ID, title: "CI watch", purpose: "", state: { kind: "waiting" }, cut: { sequence: 1, messages: undefined }, depth: 1 },
      { id: "b-untitled", parentId: ROOT_BRANCH_ID, purpose: "Fallback purpose", state: { kind: "waiting" }, cut: { sequence: 2, messages: undefined }, depth: 1 },
      { id: "b-legacy", parentId: ROOT_BRANCH_ID, purpose: "", state: { kind: "waiting" }, cut: { sequence: 3, messages: undefined }, depth: 1 },
    ]
    const directory: BranchDirectory = { lines, defaultBranchId: ROOT_BRANCH_ID }
    const baseProps = {
      workspaces: [{ cwd: "/repo/dim", name: "dim", sessions: [summary], updatedAt: 2 }],
      active: "s-1",
      activeBranch: undefined,
      phase: "connected" as const,
      loaded: true,
      error: "",
      query: "",
      setQuery: () => {},
      runningOnly: false,
      setRunningOnly: () => {},
      select: () => {},
      newSession: () => {},
      archiveSession: () => {},
      openArchive: () => {},
      openSettings: () => {},
      settingsLabel: "Settings",
      branchDirectories: new Map([["s-1", directory]]),
      branchErrors: new Map<string, string>(),
      branchNames: new Map<string, ReadonlyMap<string, string>>(),
      forkedSessions: new Set<string>(),
      collapsedSessions: new Set<string>(),
      toggleSession: () => {},
      loadBranches: () => {},
      loadForkMarker: () => {},
      loadBranchName,
      openBranch: () => {},
      archiveBranch: (sessionId: string, branchId: string, title: string) => { archived.push({ sessionId, branchId, title }) },
    }

    await render(createElement(SessionDirectory, baseProps))

    const branchButtons = [...container.querySelectorAll<HTMLButtonElement>(".rw-directory-member")]
    expect(branchButtons.map((button) => button.textContent?.trim())).toEqual([
      "CI watch",
      "Fallback purpose",
      "Untitled branch",
    ])
    expect(branchButtons[0]!.getAttribute("aria-label")).toBe("CI watch")
    expect(branchButtons[1]!.getAttribute("aria-label")).toBe("Fallback purpose")
    expect(container.querySelector('[aria-label="Actions for CI watch"]')).not.toBeNull()
    expect(loadBranchName).toHaveBeenCalledTimes(1)
    expect(loadBranchName).toHaveBeenCalledWith("s-1", "b-legacy")

    await render(createElement(SessionDirectory, {
      ...baseProps,
      branchNames: new Map([["s-1", new Map([["b-legacy", "Fetched legacy name"]])]]),
    }))
    const hydratedButtons = [...container.querySelectorAll<HTMLButtonElement>(".rw-directory-member")]
    expect(hydratedButtons.map((button) => button.textContent?.trim())).toEqual([
      "CI watch",
      "Fallback purpose",
      "Fetched legacy name",
    ])
    expect(loadBranchName).toHaveBeenCalledTimes(1)

    await render(createElement(SessionDirectory, {
      ...baseProps,
      query: "CI watch",
    }))
    const filteredButtons = [...container.querySelectorAll<HTMLButtonElement>(".rw-directory-member")]
    expect(filteredButtons.map((button) => button.textContent?.trim())).toEqual(["CI watch"])
    expect(archived).toEqual([])
  })

  it("shows line title in timeline notices, session pane overview/header, and delegation inventory", async () => {
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(() => ({
      x: 0, y: 0, width: 800, height: 600, top: 0, right: 800, bottom: 600, left: 0, toJSON() { return {} },
    }))
    vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(600)
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(600)
    const opened: string[] = []
    await render(createElement(Timeline, {
      sessionId: "s-1",
      rows: [
        { kind: "line", key: "line-1", branchId: "b-titled", title: "CI watch", purpose: "Check cold start" },
        { kind: "line", key: "line-2", branchId: "b-untitled", purpose: "Fallback task" },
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

    const lines: LineView[] = [
      { id: ROOT_BRANCH_ID, parentId: null, purpose: "", state: { kind: ROOT_BRANCH_ID }, cut: null, depth: 0 },
      { id: "b-titled", parentId: ROOT_BRANCH_ID, title: "CI watch", purpose: "Check cold start", state: { kind: "waiting" }, cut: { sequence: 1, messages: undefined }, depth: 1 },
      { id: "b-untitled", parentId: ROOT_BRANCH_ID, purpose: "Fallback task", state: { kind: "waiting" }, cut: { sequence: 2, messages: undefined }, depth: 1 },
    ]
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
      lastTurnEnd: undefined,
      historyError: undefined,
      rows: [],
      queued: [],
      earlier: false,
      loadingEarlier: false,
      lines,
      branches: {
        "b-titled": {
          status: "ready",
          error: "",
          model: undefined,
          retry: undefined,
          lastTurnEnd: undefined,
          historyError: undefined,
          rows: [],
          queued: [],
          earlier: false,
          loadingEarlier: false,
          running: false,
          stopping: false,
        },
      },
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

    expect(container.querySelector(".rw-centered-line span")?.textContent).toBe("CI watch")
    expect(container.querySelector(".rw-centered-line")?.getAttribute("aria-label")).toContain("CI watch")
    const shortcuts = [...container.querySelectorAll<HTMLButtonElement>(".rw-branch-shortcut")]
    expect(shortcuts.map((button) => [button.title, button.querySelector("span")?.textContent])).toEqual([
      ["Root branch", "Root branch"],
      ["CI watch", "CI watch"],
      ["Fallback task", "Fallback task"],
    ])

    const callSpy = vi.spyOn(connection.client, "call").mockImplementation(async (method: string, params: Record<string, unknown>) => {
      if (method === "session.branches") {
        return {
          branches: [
            { branchId: ROOT_BRANCH_ID, state: "open", head: 1 },
            { branchId: "b-titled", parentBranchId: ROOT_BRANCH_ID, branchPoint: 1, state: "open", head: 2, title: "CI watch" },
            { branchId: "b-untitled", parentBranchId: ROOT_BRANCH_ID, branchPoint: 2, state: "open", head: 3, purpose: "Fallback task\nmore" },
          ],
          defaultBranchId: ROOT_BRANCH_ID,
        }
      }
      if (method === "session.collaboration.pending") {
        return {
          through: 1,
          next: null,
          tasks: params.branchId === ROOT_BRANCH_ID ? [] : [{
            id: `t-${params.branchId}`,
            title: "Task",
            prompt: "Do work",
            at: 1,
            state: "running",
          }],
        }
      }
      if (method === "session.collaboration.finished") return []
      throw new Error(`Unexpected call: ${method}`)
    })
    const inventory = await readDelegationInventory("s-1", () => false)
    expect(inventory.tasks.map((task) => [task.branchId, task.line])).toEqual([
      ["b-titled", "CI watch"],
      ["b-untitled", "Fallback task"],
    ])
    expect(callSpy).toHaveBeenCalled()
  })
})
