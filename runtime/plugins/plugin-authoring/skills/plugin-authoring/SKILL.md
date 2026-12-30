---
name: plugin-authoring
description: Author, validate, install, reload, and debug Dim plugins—declarative skills/hooks/MCP packs, Claude Code/Codex compatibility packs, TypeScript tools/settings/callbacks, Web UI panels, and built-in slot replacements—using only an installed Dim runtime without Dim's source repository.
---

# Dim Plugin Authoring

Read the guide that matches the task:

| Task | Reference |
| --- | --- |
| Core plugin rules (reload lifetime, 3 scopes, `pluginFiles`, `ToolResult.content`, project enablement) | [references/plugin-rules.md](references/plugin-rules.md) |
| Declarative skills, `hooks/hooks.json`, MCP config, or porting `.claude-plugin` / `.codex-plugin` packs | [references/declarative-and-compat.md](references/declarative-and-compat.md) |
| TypeScript plugins (tools, settings, `pluginFiles`, `hooksService` callbacks, methods) & Web UI panels | [references/runtime-plugins-and-ui.md](references/runtime-plugins-and-ui.md) |
| Replacing a built-in non-locked runtime slot (advanced) | [references/slot-replacement.md](references/slot-replacement.md) |
| Evaluating and porting third-party external plugin repos (non-invasive layout, license gate, upstream PR) | [../plugin-porting/SKILL.md](../plugin-porting/SKILL.md) |

## Self-Contained Dev & Debug Loop (No Source Repo Needed)

Use this workflow whether you are Dim running in a release session or a third-party coding agent working on a machine with only an installed `dimcode` CLI. Always isolate state with `DIMCODE_HOME` so `~/.dimcode` stays untouched.

```sh
export DIMCODE_HOME=/tmp/dim-dev-home
dimcode runtime install node                      # enables Node runtime (persists auto=on)
dimcode plugin init ./my-plugin --template tool   # templates: tool | ui | pack | slot
cd ./my-plugin && npm install
npx tsc --noEmit && dimcode plugin check . --json # offline type, manifest, scope, hook & UI checks
dimcode plugin install "$PWD"
dimcode plugin list
```

`dimcode plugin init` bundles version-matched contracts into `.dimcode/sdk/` (`types/*.d.ts`, `schemas/*.json`, `SKILL.md`, `references/*.md`), wires `tsconfig.json` `paths` for `dimcode/*`, points `$schema` locally, and generates an `AGENTS.md` for third-party agents. Refresh contracts after upgrading Dim with `dimcode plugin sdk --out .dimcode/sdk --force`.

### Inspecting Exact Interfaces & Debugging at Runtime

- **Release-bundled contracts (no `npm install dimcode` needed):**
  - Export or inspect offline from any installed `dimcode` binary: `dimcode plugin sdk --json` or `dimcode plugin sdk --out <dir>`.
  - Inside a release-bundled `plugin-authoring` skill, matching `.d.ts` and JSON Schemas also ship beside this file under `contracts/types/*.d.ts` and `contracts/schemas/*.json`.
  - Key type files: `plugin.d.ts` (`ProcessContext`, `SessionContext`, `BranchContext`, plugin specs, `CancelSignal`, `RemoteTargetServices`), `branch-services.d.ts` (`ProcessServices`, `SessionServices`, `BranchServices` and thrown error unions), `ui.d.ts` (`PanelModule`, `PanelContext`, `PanelCapability`).
- **Live runtime introspection:**
  - Host CLI: `dimcode plugin services --json`, `dimcode plugin slots --json`, `dimcode plugin list`, `dimcode plugin inspect <path|id> --json`.
  - In-session `plugin` tool: `services`, `slots`, `list`, `config <name>`.
- **Hot reload, smoke test & logs:** edit `index.ts` or `ui/panel.js`, run `dimcode plugin reload <name>`, test one turn via `dimcode --home /tmp/dim-dev-home --model-config /abs/path/model.json --prompt "..."`, and inspect plugin `console.warn` / `console.error` output in **`$DIMCODE_HOME/rust/daemon.log`**.

## Package Pinning (`package.json`)

Pin `@arcships/rutis` to the exact version Dim runs (`0.26.0`, no `^` or `~`). `dimcode plugin init` also adds `typescript` to `devDependencies` so `npm install && npx tsc --noEmit` works out of the box using `.dimcode/sdk/types/`:

```json
{
  "name": "my-plugin",
  "version": "0.1.0",
  "private": true,
  "type": "module",
  "dependencies": {
    "@arcships/rutis": "0.26.0"
  },
  "devDependencies": {
    "typescript": "^5.9.3"
  }
}
```

## Host Shell CLI vs In-Session `plugin` Tool

| Surface | Where it runs | Commands |
| --- | --- | --- |
| **Host shell CLI** | Terminal (`dimcode ...`) | `dimcode plugin sdk [--out DIR] [--force] [--json]`, `dimcode plugin services [--json]`, `dimcode plugin slots [--json]`, `dimcode plugin init <dir>`, `dimcode plugin check [dir] [--json]`, `dimcode plugin inspect <path\|id> [--json]`, `dimcode plugin install <path> [--replace <SLOT>] [--format native\|compat]`, `dimcode plugin enable <name> [--use <id\|builtin\|default>]`, `dimcode plugin reload <name>`, `dimcode plugin list`, `dimcode plugin remove <id\|name>` |
| **In-session `plugin` tool** | Agent chat turn (`help <command>`) | `services`, `slots`, `list`, `install <path>`, `reload <name>`, `config <name>`, `config <name> set <key> <value>`, `disable <name>`, `remove <id>` |
