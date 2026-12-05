# Development

`flake.nix` defines the dev shell with the Rust toolchain and every repository
tool; `scripts/session-start` builds it and installs the pre-commit hook.
Run `scripts/quality` before committing; Lefthook and GitHub Actions run the same
command. Use native Git and GitHub CLI for branches and pull requests.

`CONTEXT.md` defines the project's vocabulary, and `docs/` holds the design
documents and ADRs. Add release notes to the `Unreleased` section of
`CHANGELOG.md`.

Keep changes in isolated checkouts. Open draft pull requests with a short
`## Context` section describing the change and its verification. A human
approves merges into `main` unless they explicitly authorize the operation.

Review behavioral defects: wrong results, lost errors, unsafe file or process
handling, races, and violations of documented behavior. Formatting belongs to the
configured linters.
