# Contributing to Dim

Dim currently does not accept external pull requests. To share a patch, post the diff or a link to the source commit on the relevant [issue](https://github.com/arcships/dim/issues) along with your local verification results.

## Set up and build

Follow [build and verification rules](docs/rules/build-and-verification.md) for toolchain setup, isolated `DIMCODE_HOME` / `--home` usage, and secret boundaries. Build the native CLI from the repository root with `cargo build --locked -p dimcode`. For quick local setup and API-key runs, see [README.md](README.md).

## Run checks

Use `./dev check` for local Rust formatting and Clippy checks, and run the checks covering your change from [AGENTS.md](AGENTS.md#verification-commands).

## Open an issue

Search [open issues](https://github.com/arcships/dim/issues) and [pull requests](https://github.com/arcships/dim/pulls) first, and coordinate in any already-assigned issue. Use the [issue forms](https://github.com/arcships/dim/issues/new/choose) for bug reports and proposals.

## Integrate a third-party patch

Maintainers integrate accepted patches on a new branch in `arcships/dim` based on `main`. Never merge the source branch or import its commits. Leave previously merged history intact.

1. Review the patch and apply only the agreed changes, for example with `git apply --index`. Inspect `git diff --cached`. Both `git am` and `git cherry-pick` preserve the original author by default.
2. Verify the changes and create a fresh commit with the maintainer as both Author and Committer.
3. Name the patch provider and link the source in the internal PR description or as a plain reference in the commit body. Keep the provider out of Author, Committer and `Co-authored-by` fields.

## Open an internal pull request

Every pull request must link a primary accepted issue (`Fixes #N` or `Refs #N`) via the [PR template](.github/pull_request_template.md). Routine fixes also need a lightweight issue for `issue-gate`. Engineering rules live in [AGENTS.md](AGENTS.md), issue rules in [docs/rules/issue-maintenance.md](docs/rules/issue-maintenance.md), and technical review criteria in [REVIEW.md](REVIEW.md).
