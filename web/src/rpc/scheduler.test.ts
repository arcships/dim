import { describe, expect, it } from "vitest"
import { readScheduledHistory, readScheduledJobs, readScheduledRun } from "./scheduler"

describe("scheduler RPC readers", () => {
  it("reads legacy runs without outcome", () => {
    const [job] = readScheduledJobs({
      jobs: [
        {
          id: "job-1",
          name: "Nightly",
          prompt: "Check logs",
          schedule: { every_minutes: 60 },
          target: { kind: "launch", cwd: "/tmp/work", max_run_minutes: 30 },
          enabled: true,
          revision: 1,
          created_by: "user",
          last_run: {
            run_id: "run-1",
            job_id: "job-1",
            state: "delivered",
            created_at: "2026-01-01T00:00:00.000Z",
            ended_at: "2026-01-01T00:00:01.000Z",
            detail: "",
          },
        },
      ],
    })
    expect(job?.last_run?.state).toBe("delivered")
    expect(job?.last_run?.outcome).toBeUndefined()
  })

  it("reads delivered run outcomes including reason codes", () => {
    const runs = readScheduledHistory({
      runs: [
        {
          run_id: "run-pending",
          job_id: "job-1",
          state: "delivered",
          created_at: "2026-01-01T00:00:00.000Z",
          ended_at: "2026-01-01T00:00:01.000Z",
          detail: "",
          outcome: { status: "pending" },
        },
        {
          run_id: "run-failed",
          job_id: "job-1",
          state: "delivered",
          created_at: "2026-01-01T00:00:00.000Z",
          ended_at: "2026-01-01T00:00:01.000Z",
          detail: "",
          outcome: {
            status: "failed",
            turn_id: "turn-1",
            finished_at: "2026-01-01T00:00:05.000Z",
            reason_code: "quota_exhausted",
          },
        },
        {
          run_id: "run-limit",
          job_id: "job-1",
          state: "delivered",
          created_at: "2026-01-01T00:00:00.000Z",
          ended_at: "2026-01-01T00:00:01.000Z",
          detail: "",
          outcome: {
            status: "time_limit",
            turn_id: "turn-2",
            finished_at: "2026-01-01T00:05:00.000Z",
          },
        },
        {
          run_id: "run-interrupted",
          job_id: "job-1",
          state: "delivered",
          created_at: "2026-01-01T00:00:00.000Z",
          ended_at: "2026-01-01T00:00:01.000Z",
          detail: "",
          outcome: {
            status: "interrupted",
            turn_id: "turn-3",
            finished_at: "2026-01-01T00:06:00.000Z",
          },
        },
      ],
    })
    expect(runs[0]?.outcome).toEqual({
      status: "pending",
      turn_id: undefined,
      finished_at: undefined,
      reason_code: undefined,
    })
    expect(runs[1]?.outcome).toEqual({
      status: "failed",
      turn_id: "turn-1",
      finished_at: "2026-01-01T00:00:05.000Z",
      reason_code: "quota_exhausted",
    })
    expect(runs[2]?.outcome?.status).toBe("time_limit")
    expect(runs[3]?.outcome?.status).toBe("interrupted")
  })

  it("rejects unknown outcome statuses", () => {
    expect(() =>
      readScheduledRun({
        run_id: "run-bad",
        job_id: "job-1",
        state: "delivered",
        created_at: "2026-01-01T00:00:00.000Z",
        detail: "",
        outcome: { status: "mystery" },
      }),
    ).toThrow(/Invalid Scheduler run outcome status/)
  })
})
