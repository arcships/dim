# Contributing to Dim

Anyone can [open an issue](https://github.com/arcships/dim/issues/new/choose) to report a bug or propose a change. Search [issues](https://github.com/arcships/dim/issues) and [pull requests](https://github.com/arcships/dim/pulls) first and coordinate with the assignee if work is already underway.

## Internal contributors

If you have permission to push branches to `arcships/dim`, submit your own commits through a pull request.

1. Assign yourself the [accepted issue](docs/rules/issue-maintenance.md). Routine fixes also need a lightweight issue for `issue-gate`.
2. Create a branch from `main`, commit your changes, [run checks](#run-checks) and push the branch to `arcships/dim`. The [PR workflow](.github/workflows/ci.yml) runs only on branches in this repository.
3. Open a PR against `main`. Use the [PR template](.github/pull_request_template.md) to link the primary issue (`Fixes #N` or `Refs #N`) and record verification results. Follow the [review guidance](REVIEW.md).

## External contributors

Dim currently does not accept external pull requests, including PRs from forks. Share a diff or a link to the source commit on the relevant issue, along with your local verification results. A maintainer [integrates accepted patches](#integrate-a-third-party-patch) and opens the internal PR.

## Integrate a third-party patch

Maintainers integrate accepted patches on a new branch in `arcships/dim` based on `main`. Never merge the source branch or import its commits. Leave previously merged history intact.

1. Review the patch and apply only the agreed changes, for example with `git apply --index`. Inspect `git diff --cached`. Both `git am` and `git cherry-pick` preserve the original author by default.
2. Verify the changes and create a fresh commit with the maintainer as both Author and Committer.
3. Name the patch provider and link the source in the internal PR description or as a plain reference in the commit body. Keep the provider out of Author, Committer and `Co-authored-by` fields.

## Set up and build

Follow [build and verification rules](docs/rules/build-and-verification.md) for toolchain setup, isolated `DIMCODE_HOME` / `--home` usage, and secret boundaries. Build the native CLI from the repository root with `cargo build --locked -p dimcode`. For quick local setup and API-key runs, see [README.md](README.md).

## Run checks

Use `./dev check` for local Rust formatting and Clippy checks, and run the checks covering your change from [AGENTS.md](AGENTS.md#verification-commands).

After confirming a transient failure in **PR check**, run `node scripts/ci-rerun.mjs RUN_ID` with an authenticated GitHub CLI. Use the ID after `/actions/runs/` in the run URL. This requests only failed jobs and their dependents. GitHub reuses the original snapshot, so a code fix needs a new run on the updated commit.
