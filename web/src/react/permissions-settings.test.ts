import { describe, expect, it } from "vitest"
import { buildIsolationDocument, readExecutionSettings } from "../rpc/general-settings"

describe("permissions settings isolation", () => {
  it("preserves execution.env across save and reset", () => {
    const execution = readExecutionSettings({
      revision: "r1",
      document: {
        sandbox: false,
        network: false,
        env: ["DIM_OPTIN_VAR", "SECOND_OPTIN_VAR"],
      },
    })
    expect(execution.env).toEqual(["DIM_OPTIN_VAR", "SECOND_OPTIN_VAR"])

    expect(
      buildIsolationDocument(execution, { sandbox: true, network: false }, false),
    ).toEqual({
      sandbox: true,
      network: false,
      env: ["DIM_OPTIN_VAR", "SECOND_OPTIN_VAR"],
    })

    expect(
      buildIsolationDocument(execution, { sandbox: true, network: true }, true),
    ).toEqual({
      sandbox: false,
      network: false,
      env: ["DIM_OPTIN_VAR", "SECOND_OPTIN_VAR"],
    })
  })

  it("omits env when none is configured", () => {
    const execution = readExecutionSettings({
      revision: "r1",
      document: { sandbox: false, network: false },
    })
    expect(execution.env).toBeUndefined()
    expect(
      buildIsolationDocument(execution, { sandbox: true, network: false }, false),
    ).toEqual({ sandbox: true, network: false })
  })
})
