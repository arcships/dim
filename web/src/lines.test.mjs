import assert from "node:assert/strict"
import { registerHooks } from "node:module"
import test from "node:test"

registerHooks({
  resolve(specifier, context, next) {
    try {
      return next(specifier, context)
    } catch (error) {
      if ((specifier.startsWith("./") || specifier.startsWith("../")) && !specifier.endsWith(".ts")) {
        return next(`${specifier}.ts`, context)
      }
      throw error
    }
  },
})

const { Lines } = await import("./lines.ts")

function event(sequence, content) {
  return { id: `e${sequence}`, sequence, createAt: 1_000 + sequence, content }
}

function create(sequence, branchId, at, prompt = branchId) {
  return event(sequence, {
    kind: "branch-create",
    branchId,
    at,
    prompt,
    source: { kind: "host", operationId: `op-${branchId}` },
  })
}

function user(sequence) {
  return event(sequence, { kind: "input", text: `message ${sequence}`, content: [{ type: "text", text: `message ${sequence}` }] })
}

test("lines use owner details for inherited message counts and keep tree order", () => {
  const lines = new Lines()
  lines.apply("main", user(2))
  lines.apply("main", create(3, "b-child", 4, "parser race\nmore"))
  lines.apply("main", user(5))
  lines.apply("b-child", user(6))
  lines.apply("b-child", create(7, "b-grandchild", 6, "the guard"))

  lines.detail({ branchId: "b-child", parentBranchId: "main", branchPoint: 4, state: "open", head: 7, purpose: "parser race\nmore", cutMessages: 1 })
  lines.detail({ branchId: "b-grandchild", parentBranchId: "b-child", branchPoint: 6, state: "open", head: 1, cutMessages: 2 })
  const views = lines.views()
  assert.deepEqual(views.map((line) => [line.id, line.depth]), [
    ["main", 0],
    ["b-child", 1],
    ["b-grandchild", 2],
  ])
  assert.equal(views[1].purpose, "parser race")
  assert.deepEqual(views[1].cut, { sequence: 4, messages: 1 })
  assert.deepEqual(views[2].cut, { sequence: 6, messages: 2 })
})

test("creation failures and every end source map to the line states", () => {
  const lines = new Lines()
  lines.apply("main", create(1, "b-tool", 1))
  lines.apply("main", create(2, "b-host", 1))
  lines.apply("main", create(3, "b-child", 1))
  lines.apply("main", create(4, "b-failed", 1))
  lines.apply("main", {
    id: "e5",
    sequence: 5,
    createAt: 1_005,
    content: { kind: "branch-create-failed", branchId: "b-failed", status: "failed", error: "boom" },
  })
  lines.apply("main", {
    id: "e6",
    sequence: 6,
    createAt: 1_006,
    content: { kind: "branch-ended", branchId: "b-tool", source: { kind: "tool", turnId: "t", requestId: "r", callId: "c" } },
  })
  lines.apply("main", {
    id: "e7",
    sequence: 7,
    createAt: 1_007,
    content: { kind: "branch-ended", branchId: "b-host", source: { kind: "host", operationId: "op" } },
  })
  lines.apply("main", {
    id: "e8",
    sequence: 8,
    createAt: 1_008,
    content: {
      kind: "branch-ended",
      branchId: "b-child",
      ancestor: "b-tool",
      source: { kind: "host", operationId: "op" },
    },
  })

  const states = Object.fromEntries(lines.views().map((line) => [line.id, line.state]))
  assert.deepEqual(states["b-tool"], { kind: "ended-itself" })
  assert.deepEqual(states["b-host"], { kind: "ended-by-operation" })
  assert.deepEqual(states["b-child"], { kind: "ended-with", ancestor: "b-tool" })
  assert.deepEqual(states["b-failed"], { kind: "creation-failed" })
})

test("directory does not invent a cut count from a partial transcript", () => {
  const lines = new Lines()
  lines.directory([{ branchId: "child", parentBranchId: "main", branchPoint: 1000, state: "open", head: 200 }])
  lines.apply("main", user(999))
  assert.deepEqual(lines.views()[1].cut, { sequence: 1000, messages: undefined })
  lines.detail({ branchId: "child", parentBranchId: "main", branchPoint: 1000, state: "open", head: 200, cutMessages: 40 })
  assert.equal(lines.views()[1].cut.messages, 40)
})

test("lines keep titles from directory, detail and creation events, and fall back to first line of purpose", async () => {
  const { lineDisplayName } = await import("./lines.ts")
  const lines = new Lines()
  lines.directory([
    { branchId: "b-dir", parentBranchId: "main", branchPoint: 2, state: "open", head: 4, title: "CI watch" },
    { branchId: "b-legacy", parentBranchId: "main", branchPoint: 3, state: "open", head: 5 },
  ])
  lines.apply("main", event(3, {
    kind: "branch-create",
    branchId: "b-legacy",
    at: 3,
    prompt: "inspect cold start\nsecond line",
    title: "Cold start",
    source: { kind: "user", operationId: "op-legacy" },
  }))
  lines.apply("main", event(6, {
    kind: "branch-create",
    branchId: "b-titled",
    at: 5,
    prompt: "check parser logs\nmore details",
    title: "Parser logs",
    source: { kind: "user", operationId: "op-titled" },
  }))
  lines.apply("main", event(7, {
    kind: "branch-create",
    branchId: "b-untitled",
    at: 6,
    prompt: "review docs\nsecond line",
    source: { kind: "user", operationId: "op-untitled" },
  }))
  lines.detail({ branchId: "b-titled", parentBranchId: "main", branchPoint: 5, state: "open", head: 8, purpose: "check parser logs\nmore details" })

  const byId = Object.fromEntries(lines.views().map((line) => [line.id, line]))
  assert.equal(byId["b-dir"].title, "CI watch")
  assert.equal(lineDisplayName(byId["b-dir"]), "CI watch")
  assert.equal(byId["b-legacy"].title, "Cold start")
  assert.equal(byId["b-legacy"].purpose, "inspect cold start")
  assert.equal(lineDisplayName(byId["b-legacy"]), "Cold start")
  assert.equal(byId["b-titled"].title, "Parser logs")
  assert.equal(byId["b-titled"].purpose, "check parser logs")
  assert.equal(lineDisplayName(byId["b-titled"]), "Parser logs")
  assert.equal(byId["b-untitled"].title, undefined)
  assert.equal(byId["b-untitled"].purpose, "review docs")
  assert.equal(lineDisplayName(byId["b-untitled"]), "review docs")
  assert.equal(lineDisplayName({ title: undefined, purpose: "first line\nsecond line" }), "first line")
  assert.equal(lineDisplayName({ title: "   ", purpose: "first line\nsecond line" }), "")
  assert.equal(lineDisplayName({ title: " ".repeat(120), purpose: "TAIL" }), "")
})

test("prepareBranchTitle enforces non-empty single-line titles up to 120 Unicode scalar values and rejects boundary separators", async () => {
  const { BRANCH_TITLE_LIMIT, prepareBranchTitle } = await import("./lines.ts")
  assert.equal(BRANCH_TITLE_LIMIT, 120)
  assert.deepEqual(prepareBranchTitle(undefined), {})
  assert.deepEqual(prepareBranchTitle(""), {})
  assert.deepEqual(prepareBranchTitle("   \t  "), {})
  assert.deepEqual(prepareBranchTitle("  CI watch  "), { title: "CI watch" })
  assert.deepEqual(prepareBranchTitle("a".repeat(120)), { title: "a".repeat(120) })
  assert.deepEqual(prepareBranchTitle("🎉".repeat(120)), { title: "🎉".repeat(120) })
  assert.deepEqual(prepareBranchTitle("a".repeat(121)), { problem: "too-long" })
  assert.deepEqual(prepareBranchTitle("🎉".repeat(121)), { problem: "too-long" })
  for (const raw of ["first\nsecond", "first\rsecond", "first\u0085second", "first\u2028second", "first\u2029second", "\u2028CI", "CI\u2029", "CI\u0085", "\n", "\u2028", "\rCI", "CI\n"]) {
    assert.deepEqual(prepareBranchTitle(raw), { problem: "line-break" })
  }
})

test("updating a cached orphan branch invalidates the views snapshot and exposes its title", async () => {
  const { lineDisplayName } = await import("./lines.ts")
  const lines = new Lines()
  lines.directory([
    { branchId: "orphan", parentBranchId: "missing-parent", branchPoint: 1, state: "open", head: 3 },
  ])
  assert.equal(lineDisplayName(lines.views()[1]), "")
  const fact = event(2, {
    kind: "branch-create",
    branchId: "orphan",
    at: 1,
    prompt: "test\nbody",
    title: "Review",
    source: { kind: "user", operationId: "op-orphan" },
  })
  lines.apply("missing-parent", fact)
  const after = lines.views()[1]
  assert.equal(after.title, "Review")
  assert.equal(after.purpose, "test")
  assert.equal(lineDisplayName(after), "Review")
  lines.apply("missing-parent", fact)
  assert.equal(lineDisplayName(lines.views()[1]), "Review")
})

test("untitled purpose fallback slices the raw first line to 120 Unicode scalar values before trimming", async () => {
  const { lineDisplayName } = await import("./lines.ts")
  const prompt = `${"🎉".repeat(121)}\nbody`
  const expected = "🎉".repeat(120)
  const lines = new Lines()
  lines.apply("main", event(2, {
    kind: "branch-create",
    branchId: "b-live",
    at: 1,
    prompt,
    source: { kind: "user", operationId: "op-live" },
  }))
  assert.equal(lines.views()[1].purpose, expected)
  assert.equal([...lineDisplayName(lines.views()[1])].length, 120)

  const indented = `    ${"🎉".repeat(116)}TAIL\nbody`
  const serverTitle = `    ${"🎉".repeat(116)}`
  lines.apply("main", event(3, {
    kind: "branch-create",
    branchId: "b-indent",
    at: 2,
    prompt: indented,
    source: { kind: "user", operationId: "op-indent" },
  }))
  const liveName = lineDisplayName(lines.views().find((line) => line.id === "b-indent"))
  assert.equal(liveName, "🎉".repeat(116))
  assert.equal(liveName.endsWith("TAIL"), false)

  const titledDir = new Lines()
  titledDir.directory([{ branchId: "b-server", parentBranchId: "main", branchPoint: 2, state: "open", head: 3, title: serverTitle }])
  assert.equal(lineDisplayName(titledDir.views()[1]), "🎉".repeat(116))

  const legacyDir = new Lines()
  legacyDir.directory([
    { branchId: "b-legacy-long", parentBranchId: "main", branchPoint: 2, state: "open", head: 3, purpose: prompt },
    { branchId: "b-legacy-indent", parentBranchId: "main", branchPoint: 3, state: "open", head: 4, purpose: indented },
  ])
  const byId = Object.fromEntries(legacyDir.views().map((line) => [line.id, line]))
  assert.equal(byId["b-legacy-long"].title, undefined)
  assert.equal(byId["b-legacy-long"].purpose, expected)
  assert.equal([...lineDisplayName(byId["b-legacy-long"])].length, 120)
  assert.equal(byId["b-legacy-indent"].title, undefined)
  assert.equal(byId["b-legacy-indent"].purpose, "🎉".repeat(116))
  assert.equal(lineDisplayName(byId["b-legacy-indent"]), "🎉".repeat(116))
})

test("late detail updates preserve terminal states and directory reloads retain learned names", () => {
  const lines = new Lines()
  lines.directory([{ branchId: "worker", parentBranchId: "main", branchPoint: 1, state: "ending", head: 2 }])
  lines.apply("main", event(3, {
    kind: "branch-ended",
    branchId: "worker",
    source: { kind: "host", operationId: "end" },
  }))
  assert.deepEqual(lines.views()[1].state, { kind: "ended-by-operation" })

  lines.detail({
    branchId: "worker",
    parentBranchId: "main",
    branchPoint: 1,
    state: "ending",
    head: 2,
    purpose: "Review docs\nmore",
    end: { source: { kind: "host", operationId: "end" } },
  })
  assert.equal(lines.views()[1].purpose, "Review docs")
  assert.deepEqual(lines.views()[1].state, { kind: "ended-by-operation" })

  lines.directory([{ branchId: "worker", parentBranchId: "main", branchPoint: 1, state: "ended", head: 2 }])
  assert.equal(lines.views()[1].purpose, "Review docs")
})

test("raw branch-create purpose beats trimmed detail purpose in either arrival order while explicit title still wins", async () => {
  const { lineDisplayName } = await import("./lines.ts")
  const expected = "🎉".repeat(116)
  const prompt = `    ${expected}TAIL\nbody`
  const trimmedDetail = `${expected}TAIL`

  const rawFirst = new Lines()
  rawFirst.directory([{ branchId: "b1", parentBranchId: "main", branchPoint: 1, state: "open", head: 2 }])
  rawFirst.apply("main", event(2, {
    kind: "branch-create",
    branchId: "b1",
    at: 1,
    prompt,
    source: { kind: "user", operationId: "op-1" },
  }))
  assert.equal(rawFirst.views()[1].purpose, expected)
  rawFirst.detail({ branchId: "b1", parentBranchId: "main", branchPoint: 1, state: "open", head: 2, purpose: trimmedDetail })
  assert.equal(rawFirst.views()[1].purpose, expected)
  assert.equal(lineDisplayName(rawFirst.views()[1]), expected)
  rawFirst.directory([{ branchId: "b1", parentBranchId: "main", branchPoint: 1, state: "open", head: 2 }])
  rawFirst.detail({ branchId: "b1", parentBranchId: "main", branchPoint: 1, state: "open", head: 2, purpose: trimmedDetail })
  assert.equal(rawFirst.views()[1].purpose, expected)
  rawFirst.detail({ branchId: "b1", parentBranchId: "main", branchPoint: 1, state: "open", head: 2, title: "Explicit title", purpose: trimmedDetail })
  assert.equal(lineDisplayName(rawFirst.views()[1]), "Explicit title")
  assert.equal(rawFirst.views()[1].purpose, expected)

  const detailFirst = new Lines()
  detailFirst.directory([{ branchId: "b2", parentBranchId: "main", branchPoint: 1, state: "open", head: 2 }])
  detailFirst.detail({ branchId: "b2", parentBranchId: "main", branchPoint: 1, state: "open", head: 2, purpose: trimmedDetail })
  assert.equal(detailFirst.views()[1].purpose, trimmedDetail)
  detailFirst.apply("main", event(3, {
    kind: "branch-create",
    branchId: "b2",
    at: 1,
    prompt,
    source: { kind: "user", operationId: "op-2" },
  }))
  assert.equal(detailFirst.views()[1].purpose, expected)
  assert.equal(lineDisplayName(detailFirst.views()[1]), expected)
})

test("ending detail with an end record stays ending until the line finishes ending", () => {
  const lines = new Lines()
  lines.directory([{ branchId: "worker", parentBranchId: "main", branchPoint: 1, state: "ending", head: 3, title: "Task" }])
  lines.detail({
    branchId: "worker",
    parentBranchId: "main",
    branchPoint: 1,
    state: "ending",
    head: 3,
    title: "Task",
    purpose: "Work",
    end: { source: { kind: "tool", turnId: "t", requestId: "r", callId: "c" } },
  })
  assert.deepEqual(lines.views()[1].state, { kind: "ending" })

  lines.detail({
    branchId: "worker",
    parentBranchId: "main",
    branchPoint: 1,
    state: "ended",
    head: 4,
    title: "Task",
    purpose: "Work",
    end: { source: { kind: "tool", turnId: "t", requestId: "r", callId: "c" } },
  })
  assert.deepEqual(lines.views()[1].state, { kind: "ended-itself" })
})

test("blank authoritative directory or detail titles set rawPurpose and do not fall back to trimmed purpose", async () => {
  const { lineDisplayName } = await import("./lines.ts")
  const blankTitle = " ".repeat(120)

  const fromDir = new Lines()
  fromDir.directory([
    { branchId: "b-blank", parentBranchId: "main", branchPoint: 0, state: "open", head: 3, title: blankTitle },
    { branchId: "b-legacy", parentBranchId: "main", branchPoint: 0, state: "open", head: 3 },
  ])
  const dirById = Object.fromEntries(fromDir.views().map((line) => [line.id, line]))
  assert.equal(dirById["b-blank"].title, undefined)
  assert.equal(dirById["b-blank"].purpose, "")
  assert.equal(dirById["b-blank"].rawPurpose, true)
  assert.equal(lineDisplayName(dirById["b-blank"]), "")
  assert.equal(dirById["b-legacy"].rawPurpose, false)

  fromDir.detail({ branchId: "b-blank", parentBranchId: "main", branchPoint: 0, state: "open", head: 3, title: blankTitle, purpose: "TAIL" })
  assert.equal(fromDir.views().find((line) => line.id === "b-blank")?.purpose, "")
  assert.equal(fromDir.views().find((line) => line.id === "b-blank")?.rawPurpose, true)

  fromDir.directory([{ branchId: "b-blank", parentBranchId: "main", branchPoint: 0, state: "open", head: 4 }])
  fromDir.detail({ branchId: "b-blank", parentBranchId: "main", branchPoint: 0, state: "open", head: 4, purpose: "TAIL" })
  assert.equal(fromDir.views()[1].purpose, "")
  assert.equal(fromDir.views()[1].rawPurpose, true)

  const upgradedByDetail = new Lines()
  upgradedByDetail.directory([{ branchId: "b1", parentBranchId: "main", branchPoint: 0, state: "open", head: 2 }])
  upgradedByDetail.detail({ branchId: "b1", parentBranchId: "main", branchPoint: 0, state: "open", head: 2, purpose: "TAIL" })
  assert.equal(upgradedByDetail.views()[1].purpose, "TAIL")
  assert.equal(upgradedByDetail.views()[1].rawPurpose, false)
  upgradedByDetail.detail({ branchId: "b1", parentBranchId: "main", branchPoint: 0, state: "open", head: 2, title: blankTitle, purpose: "TAIL" })
  assert.equal(upgradedByDetail.views()[1].purpose, "")
  assert.equal(upgradedByDetail.views()[1].rawPurpose, true)

  const upgradedByReload = new Lines()
  upgradedByReload.directory([{ branchId: "b2", parentBranchId: "main", branchPoint: 0, state: "open", head: 2 }])
  upgradedByReload.detail({ branchId: "b2", parentBranchId: "main", branchPoint: 0, state: "open", head: 2, purpose: "TAIL" })
  upgradedByReload.directory([{ branchId: "b2", parentBranchId: "main", branchPoint: 0, state: "open", head: 3, title: blankTitle }])
  assert.equal(upgradedByReload.views()[1].purpose, "")
  assert.equal(upgradedByReload.views()[1].rawPurpose, true)
})

test("a live branch-create event without a prior directory entry retains its raw summary after a trimmed detail", async () => {
  const { lineDisplayName } = await import("./lines.ts")
  const expected = "🎉".repeat(116)
  const prompt = `    ${expected}TAIL\nbody`
  const lines = new Lines()
  lines.apply("main", event(2, {
    kind: "branch-create",
    branchId: "live-new",
    at: 0,
    prompt,
    source: { kind: "user", operationId: "op-live-new" },
  }))
  assert.equal(lines.views()[1].purpose, expected)
  lines.detail({
    branchId: "live-new",
    parentBranchId: "main",
    branchPoint: 0,
    state: "open",
    head: 1,
    purpose: `${expected}TAIL`,
  })
  assert.equal(lines.views()[1].purpose, expected)
  assert.equal(lineDisplayName(lines.views()[1]), expected)
  assert.equal(lines.views()[1].rawPurpose, true)
})

test("directory reloads preserve previously learned titles when later entries omit title", async () => {
  const { lineDisplayName } = await import("./lines.ts")
  const lines = new Lines()
  lines.directory([
    { branchId: "worker", parentBranchId: "main", branchPoint: 1, state: "open", head: 2, title: "CI watch" },
  ])
  assert.equal(lines.views()[1].title, "CI watch")
  lines.directory([
    { branchId: "worker", parentBranchId: "main", branchPoint: 1, state: "open", head: 3 },
  ])
  assert.equal(lines.views()[1].title, "CI watch")
  assert.equal(lineDisplayName(lines.views()[1]), "CI watch")
})

test("lineDisplayName and needsBranchName share one known-name decision across raw summaries, blank titles, and fallbacks", async () => {
  const { lineDisplayName, needsBranchName } = await import("./lines.ts")
  const lines = new Lines()
  lines.directory([
    { branchId: "b-legacy-blank", parentBranchId: "main", branchPoint: 0, state: "open", head: 2 },
    { branchId: "b-legacy-boundary", parentBranchId: "main", branchPoint: 0, state: "open", head: 2 },
    { branchId: "b-legacy-unknown", parentBranchId: "main", branchPoint: 0, state: "open", head: 2 },
    { branchId: "b-blank-title", parentBranchId: "main", branchPoint: 0, state: "open", head: 2, title: " ".repeat(120), purpose: "TAIL" },
    { branchId: "b-failed", parentBranchId: "main", branchPoint: 0, state: "creation_failed", head: 2 },
  ])
  lines.apply("main", event(1, {
    kind: "branch-create",
    branchId: "b-legacy-blank",
    at: 0,
    prompt: `${" ".repeat(120)}TAIL`,
    source: { kind: "user", operationId: "op-1" },
  }))
  lines.apply("main", event(2, {
    kind: "branch-create",
    branchId: "b-legacy-boundary",
    at: 0,
    prompt: `${" ".repeat(119)}TAIL`,
    source: { kind: "user", operationId: "op-2" },
  }))

  const byId = Object.fromEntries(lines.views().map((line) => [line.id, line]))
  assert.equal(lineDisplayName(byId["b-legacy-blank"], "TAIL"), "")
  assert.equal(lineDisplayName(byId["b-legacy-blank"], { purpose: "TAIL" }), "")
  assert.equal(lineDisplayName(byId["b-legacy-boundary"], "TAIL"), "T")
  assert.equal(lineDisplayName(byId["b-legacy-boundary"], { purpose: "TAIL" }), "T")
  assert.equal(lineDisplayName(byId["b-blank-title"], "TAIL"), "")
  assert.equal(lineDisplayName(byId["b-legacy-unknown"], "TAIL"), "TAIL")
  assert.equal(lineDisplayName(byId["b-legacy-unknown"], { purpose: "TAIL" }), "TAIL")

  assert.equal(needsBranchName(byId.main), false)
  assert.equal(needsBranchName(byId["b-legacy-blank"]), false)
  assert.equal(needsBranchName(byId["b-legacy-boundary"]), false)
  assert.equal(needsBranchName(byId["b-blank-title"]), false)
  assert.equal(needsBranchName(byId["b-failed"]), false)
  assert.equal(needsBranchName(byId["b-legacy-unknown"]), true)
  assert.equal(needsBranchName(byId["b-legacy-unknown"], new Map([["b-legacy-unknown", ""]])), false)
})
