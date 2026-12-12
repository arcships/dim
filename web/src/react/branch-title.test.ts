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

async function flush() {
  for (let i = 0; i < 6; i++) {
    await act(async () => {
      await new Promise((resolve) => setTimeout(resolve, 10))
    })
  }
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
      "schedule.list",
    ])
    vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(() => ({
      x: 0, y: 0, width: 800, height: 600, top: 0, right: 800, bottom: 600, left: 0, toJSON() { return {} },
    }))
    vi.spyOn(HTMLElement.prototype, "offsetHeight", "get").mockReturnValue(600)
    vi.spyOn(HTMLElement.prototype, "clientHeight", "get").mockReturnValue(600)
  })

  afterEach(async () => {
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
    vi.spyOn(connection.client, "call").mockImplementation(async (method: string, params: Record<string, unknown>, read?: (value: unknown) => unknown) => {
      rpcCalls.push({ method, params })
      if (method === "session.branch_create") {
        const reply = { branch: { branchId: `b-${rpcCalls.length}`, parentBranchId: params.parentBranchId, branchPoint: params.at, ...(params.title === undefined ? {} : { title: params.title }) } }
        return read ? read(reply) : reply
      }
      if (method === "schedule.list") return []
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

    const titleInput = document.body.querySelector<HTMLInputElement>('input[type="text"]')!
    expect(titleInput).not.toBeNull()
    expect(document.body.querySelector("label")?.textContent).toBe("Title (optional)")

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

    await act(async () => {
      setInputValue(titleInput, "  CI watch  ")
    })
    await act(async () => {
      document.body.querySelector<HTMLFormElement>(".rw-conversation-action form")!.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true }))
    })
    const branchCalls = rpcCalls.filter((call) => call.method === "session.branch_create")
    expect(branchCalls).toHaveLength(1)
    expect(branchCalls[0]!.params).toEqual({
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
    expect(afterBlank).toHaveLength(2)
    expect("title" in afterBlank[1]!.params).toBe(false)
    expect(afterBlank[1]!.params.prompt).toBe(rawPrompt)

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
    expect(afterDowngrade).toHaveLength(3)
    expect("title" in afterDowngrade[2]!.params).toBe(false)
    expect(afterDowngrade[2]!.params.prompt).toBe(rawPrompt)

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

  it("loads sidebar branch details through WorkspaceApp for legacy rows, skips titled rows, and handles failures", async () => {
    const branchGetCalls: string[] = []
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
        branchGetCalls.push(String(params.branchId))
        if (params.branchId === "b-legacy-fail") throw new Error("detail unavailable")
        const reply = {
          branchId: params.branchId,
          parentBranchId: ROOT_BRANCH_ID,
          branchPoint: 2,
          state: "open",
          head: 3,
          purpose: `${"🎉".repeat(121)}\nsecond line`,
        }
        return read ? read(reply) : reply
      }
      if (method === "ui.extensions.list") return { revision: 1, extensions: [], errors: [] }
      if (method === "provider.models.query") return { models: [], next: null }
      if (method === "session.model.preview") return { model: { providerId: "p", modelId: "m" } }
      return {}
    })

    await render(createElement(WorkspaceApp))
    await flush()

    const branchButtons = [...container.querySelectorAll<HTMLButtonElement>(".rw-directory-member")]
    expect(branchButtons.map((button) => button.textContent?.trim())).toEqual([
      "CI watch",
      "🎉".repeat(120),
      "Untitled branch",
    ])
    expect(branchButtons[0]!.getAttribute("aria-label")).toBe("CI watch")
    expect(container.querySelector('[aria-label="Actions for CI watch"]')).not.toBeNull()
    expect(branchGetCalls.sort()).toEqual(["b-legacy-fail", "b-legacy-ok"])

    const searchInput = container.querySelector<HTMLInputElement>('.rw-directory-search input[type="search"]')!
    await act(async () => {
      setInputValue(searchInput, "CI watch")
    })
    const filteredButtons = [...container.querySelectorAll<HTMLButtonElement>(".rw-directory-member")]
    expect(filteredButtons.map((button) => button.textContent?.trim())).toEqual(["CI watch"])
  })

  it("shows line titles across timeline cross-line notices, overview, header, scheduled reminders, and delegations", async () => {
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
        { kind: "line", key: "line-1", branchId: "b-titled", title: "CI watch", purpose: "Check cold start" },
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

    vi.spyOn(connection.client, "call").mockImplementation(async (method: string, params: Record<string, unknown>, read?: (value: unknown) => unknown) => {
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
              name: "Fallback check",
              enabled: true,
              schedule: { every_minutes: 60 },
              target: { kind: "session", session_id: "s-1", branch_id: "b-purpose", input_mode: "queue" },
              prompt: "check",
              revision: 1,
              created_by: "user",
            },
          ],
        }
        return read ? read(reply) : reply
      }
      if (method === "session.branches") {
        const reply = {
          branches: [
            { branchId: ROOT_BRANCH_ID, state: "open", head: 1 },
            { branchId: "b-titled", parentBranchId: ROOT_BRANCH_ID, branchPoint: 1, state: "open", head: 2, title: "CI watch" },
            { branchId: "b-purpose", parentBranchId: ROOT_BRANCH_ID, branchPoint: 2, state: "open", head: 3 },
            { branchId: "b-legacy-detail", parentBranchId: ROOT_BRANCH_ID, branchPoint: 3, state: "open", head: 4 },
          ],
          defaultBranchId: ROOT_BRANCH_ID,
        }
        return read ? read(reply) : reply
      }
      if (method === "session.branch.get") {
        const reply = {
          branchId: params.branchId,
          parentBranchId: ROOT_BRANCH_ID,
          branchPoint: 3,
          state: "open",
          head: 4,
          purpose: "Hydrated delegation line\nmore",
        }
        return read ? read(reply) : reply
      }
      if (method === "session.collaboration.pending") {
        const reply = {
          through: 1,
          next: null,
          requests: params.branchId === ROOT_BRANCH_ID ? [] : [{
            eventId: `t-${params.branchId}`,
            startedAt: 1,
            request: { title: "Task", prompt: "Do work" },
            delivery: { status: "ok", agent_id: "a:1" },
          }],
        }
        return read ? read(reply) : reply
      }
      if (method === "session.collaboration.finished") {
        const reply = { requests: [] }
        return read ? read(reply) : reply
      }
      if (method === "ui.extensions.list") return { revision: 1, extensions: [], errors: [] }
      throw new Error(`Unexpected call: ${method}`)
    })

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
    await flush()

    expect(container.querySelector(".rw-centered-line span")?.textContent).toBe("CI watch")
    expect(container.querySelector(".rw-centered-line")?.getAttribute("aria-label")).toContain("CI watch")
    const shortcuts = [...container.querySelectorAll<HTMLButtonElement>(".rw-branch-shortcut")]
    expect(shortcuts.map((button) => [button.title, button.querySelector("span")?.textContent])).toEqual([
      ["Root branch", "Root branch"],
      ["CI watch", "CI watch"],
      ["Fallback task", "Fallback task"],
    ])

    const remindersTrigger = [...container.querySelectorAll<HTMLButtonElement>(".rw-dock-chip")]
      .find((button) => button.textContent?.includes("Scheduled reminders"))!
    expect(remindersTrigger).not.toBeNull()
    await act(async () => {
      remindersTrigger.click()
    })
    const reminderRows = [...document.body.querySelectorAll<HTMLButtonElement>(".rw-delegation-row")]
      .map((button) => button.textContent ?? "")
    expect(reminderRows.some((text) => text.includes("Nightly check") && text.includes("CI watch"))).toBe(true)
    expect(reminderRows.some((text) => text.includes("Fallback check") && text.includes("Fallback task"))).toBe(true)

    const inventory = await readDelegationInventory("s-1", () => false)
    expect(inventory.tasks.map((task) => [task.branchId, task.line])).toEqual([
      ["b-titled", "CI watch"],
      ["b-purpose", "Fallback task"],
      ["b-legacy-detail", "Hydrated delegation line"],
    ])
  })
})
