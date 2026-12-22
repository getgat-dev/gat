# Contributing to gat

Thanks for contributing!

## Get started

Install [rustup](https://rustup.rs/) and [`task`](https://taskfile.dev), then:

```sh
git clone https://github.com/getgat-dev/gat
cd gat
task setup
task build
task test
```

`task setup` installs the pinned Rust toolchain and
[`cargo-nextest`](https://nexte.st). If `task` is unavailable, use
[Taskfile.yml](Taskfile.yml) as the command reference. Without `cargo-nextest`,
`task test` falls back to the slower `cargo test --all-features --locked` and
`task test:stress` cannot run.

Common commands:

```sh
task build          # debug build
task run -- status  # run gat with arguments
task fmt            # format
task lint           # clippy with warnings denied
task test           # test suite
task check          # every check a pull request must pass locally
task rust:msrv      # check and test with the minimum supported Rust
task clean          # remove build artifacts (target/ grows to tens of GB)
task docs:generate  # regenerate CLI and configuration docs
task docs:validate  # verify generated docs and the docs site
```

## Make a change

1. Fork the repository and create a branch from `main`.
2. Make a focused change and add tests for new or changed behavior.
3. Run the smallest relevant tests while developing; follow the [test guidelines](#tests).
4. Run the [checks for each change](#checks-for-each-change) before opening a pull request.
5. Explain what changed and why in the pull request.

### Checks for each change

`task check` is the complete local gate. It runs formatting, clippy, the
repository policy checker and its tests, the test suite, doctests, and the
installer and release fixture tests concurrently. Without `task`, run the
commands in [AGENTS.md](AGENTS.md) and, on Unix,
`bash tools/check/test-bump-version.sh`. In addition:

- After changing the CLI or persisted configuration, run `task docs:generate`
  and `task docs:validate`.
- After changing a workspace manifest, a dependency, or language features, run
  `task rust:msrv`.

Prefix commit messages and pull request titles with a
[gitmoji](https://gitmoji.dev/), for example:
`:sparkles: add remote pruning`. Pull requests are squash-merged, so the pull
request title becomes the commit message on `main`.

Pull requests targeting `main` use GitHub's merge queue. After the required
checks pass, add the pull request to the queue with `gh pr merge --auto` or
the GitHub merge button. The queue runs the required checks against the
latest `main` before squash-merging, so branches do not need rebasing just
to catch up with `main`. Dependabot updates, including major versions, enter the queue
automatically once required checks and approvals pass. Version updates have a
seven-day cooldown after upstream release; security updates bypass the cooldown.

### CI and runner allocation

The `main` ruleset requires one check named `ci` from GitHub Actions. Add
required jobs to [CI checks](.github/workflows/ci.yml). The
[CI result workflow](.github/workflows/ci-retry.yml) publishes `ci` on the
original commit and inspects every job, including each matrix entry. It
runs trusted code from the default branch and uses the built-in Actions
token. Never check out PR code or consume PR artifacts in this workflow.

When a hosted runner cannot be assigned, `ci` stays in progress while
GitHub reruns the affected jobs and their dependents. Each failed job
must have GitHub's allocation error, no runner and no executed steps.
A genuine failure or a manual cancellation ends recovery. A superseded
PR or deleted merge group cannot start another retry.

The original run and automatic retries share 60 minutes from run creation,
including queue time. Late results cannot pass. At the deadline the
publisher requests cancellation of its active retry and checks whether
GitHub stopped it before escalating. GitHub processes cancellation
asynchronously. The publisher needs an Ubuntu runner and access to the
GitHub API. A replacement job can resume from the attempt recorded on
the check. Run `node --test tools/check/ci-retry.test.mjs` to test this
behavior locally without contacting GitHub.

Only runs on `main` save build caches. Pull request and merge queue runs
restore them. Changes limited to `.md` files and the `docs/` site run only
path detection and documentation checks. Changes to `docs/install.sh` or
`docs/install.ps1` run full CI, including installer tests.

### Dependabot merge automation setup

The [Dependabot auto-merge workflow](.github/workflows/dependabot-auto-merge.yml)
uses a GitHub App installation token to enter the merge queue. GitHub's built-in
`GITHUB_TOKEN` can enable auto-merge but
[cannot add pull requests to a merge queue](https://docs.github.com/en/code-security/tutorials/secure-your-dependencies/automate-dependabot-with-actions#enabling-automerge-on-a-pull-request).

Before enabling this automation, configure the repository:

1. Register a GitHub App with **Contents: Read and write**, **Pull requests:
   Read and write**, **Merge queues: Read and write**, and **Workflows: Read and
   write** repository permissions.
   Workflows permission allows Dependabot updates to `.github/workflows` files.
   Install it on `getgat-dev/gat`; no organization permissions or ruleset bypass
   are needed.
2. Set the Actions repository variable `DEPENDABOT_MERGE_APP_CLIENT_ID` to the
   App's **Client ID**.
3. Generate an App private key and save its complete PEM contents as
   `DEPENDABOT_MERGE_APP_PRIVATE_KEY` in both the repository's **Dependabot
   secrets** and **Actions secrets**. Using the same name supports events
   initiated by Dependabot and by maintainers. See GitHub's
   [Dependabot secret guidance](https://docs.github.com/en/code-security/reference/supply-chain-security/troubleshoot-dependabot/dependabot-on-actions#accessing-secrets).

The workflow scopes each token to this repository and explicitly requests its
permissions. The token is revoked when the job finishes. Missing credentials
fail the token-creation step; the workflow does not fall back to `GITHUB_TOKEN`.
It runs on `pull_request`, because GitHub blocks `pull_request_target` on public
repositories by default. It handles only non-draft Dependabot PRs from this
repository, never checks out PR code, and matches the PR head commit when
requesting auto-merge. Required
checks and the merge queue continue to control when the PR merges.

Deploying this workflow does not retrigger existing PRs. After setup, a maintainer
can add an existing PR to the queue with `gh pr merge --auto`, authenticated as
an account with merge permission. New Dependabot PRs and the workflow's existing
reopen, synchronization, and ready-for-review events use the App token.

## Generated documentation

Do not edit `docs/commands/*.mdx` or
`docs/references/configuration.mdx` by hand.

When changing a public command:

1. Update its clap definition and document every user-facing argument.
2. Update its `CommandDoc`, parse-valid example, and source Markdown under
   `tools/docs/`.
3. Run `task docs:generate`, `task docs:validate`, and `task check`.

When changing persisted configuration, update the typed `Config` model,
semantic validation, `gat-core/src/config_keys.rs`, and the `gat config`
handler when the key is directly settable. Then run the same three tasks.

Command descriptions and examples live in
[command_docs.rs](tools/docs/src/command_docs.rs); authored explanations live in
[tools/docs/content](tools/docs/content). Start with [How Gat works](docs/concepts/how-gat-works.mdx)
for the user-facing model these pages explain.

Overviews and example explanations are Markdown, including strings in
`command_docs.rs`. Use `{{arg:selection add:path}}` for a checked option reference
(rendered as inline code), `{{command:selection add}}` for a command link, and
backticks for literal invocations such as `--path .`. Plain option text is not
automatically highlighted.

Checked command and argument references intentionally fail generation when a
referenced CLI surface changes. Update those references and lifecycle
metadata with the implementation.

## Architecture boundaries

The production dependency direction is:

```text
gat-core <- gat-io <- gat-engine <- gat-command <- gat
```

The root crate may also depend directly on `gat-core` and `gat-engine`.
Keep implementation modules private unless they form a deliberate semantic
namespace or opaque capability facade. Do not expose storage, repository, or
locking representations as convenience APIs.

When changing workspace manifests or cross-layer behavior, run:

```sh
task test:checks lint:architecture
```

The boundary policy also requires that engine code avoid buffered file I/O
and ambient environment lookup, remote clients be opened by the
operation-scoped session, and command code avoid physical filesystem work.
These boundaries also cover async filesystem APIs and process spawning.
Keep production output free of `dbg!` calls.

## Errors and user-visible output

Subsystems return typed errors with structured fields. Only
`src/error/map/**` converts them into fatal `Failure`/`Diagnostic` values or
non-fatal `UserProblem` values. Lower layers must not import or construct
those presentation types.

`gat-command` owns no user-facing wording. Error wording belongs in
`error::map`, while success, progress, partial-outcome, and lifecycle wording
belongs in `output`. Human-readable output must remain typed as
`presentation::UserLine` until rendering. Machine-readable output must come
from a specific validated or redacted domain representation.

Never create user-visible text by formatting an error, calling
`.to_string()` on it, or walking its source chain. Match the typed error
variant and build safe wording from its fields. Use the appropriate
`UserLine` constructor for dynamic paths, identifiers, keys, object IDs, and
URLs. Add an adversarial sentinel test whenever a new low-level error source
must be mapped.

### Terminal conventions

- Lead with the operation, outcome and units. State any limited selection
  before the rows. Use conditional wording for previews.
- Use ✓ for completion, → for a preview or change, ! for attention and ✗
  for failure. Reserve A, M and D for tracked changes. Leave inventory
  unmarked and name exceptions in words. Keep recovery guidance at normal
  contrast and show it once.
- Use `UserLine::secondary()` for supporting statistics and routine
  metadata. Keep actionable states, primary values, warnings and commands
  at full contrast. Apply terminal styles after measuring and wrapping.
- Write each error summary as a complete statement. The renderer appends the
  subject after a colon, as in ``Unknown remote: `origin` ``.
- Prioritize affected rows in compact reports. Preserve essential details
  at narrow widths and keep full reports complete. Check both sides of
  layout thresholds and the row limit, with color disabled as well.
- Use templates for user-supplied arguments. Preserve the relevant working
  directory and selection in advice. Test the scope, final state and exit
  status together.
- Write query results and reports from `status`, `diff`, `ls-files`, `add`,
  `rm` and `system` to stdout. Write errors, hints outside reports, notices,
  progress, confirmations and results from `init`, `mv`, `push`, `fetch`,
  `pull`, `sync` and `gc` to stderr.
- Exit with 0 on success, including inspections that report findings. Exit
  with 1 on failure, unresolved paths or incomplete publication, and with 2
  on invalid usage. Git hooks report unresolved paths without failing Git.

## Tests

- Put focused tests for private logic beside the code in an inline
  `#[cfg(test)] mod tests`.
- Put public API and cross-component workflow tests in the owning crate's
  `tests/` directory.
- Keep `tests/app_dispatch.rs` limited to dispatch and policy.
- Use spawned-binary tests only for real process, Git, environment, stream,
  exit-code, or OS boundaries.

Keep tests deterministic and isolated:

- Do not use arbitrary sleeps, wall-clock performance assertions, or retries
  to hide flakes.
- Do not mutate the process environment in parallel unit tests; inject values
  or set them only on a spawned child process.
- Pass explicit paths or use child-process `current_dir`; do not change the
  process-wide working directory.
- Use `file://` remotes instead of real network services. Bind local fixture
  servers to IPv4/IPv6 loopback port zero, rather than wildcard interfaces.
- Prefer fixture-owned or thread-local test state over mutable process
  globals.
- Keep shared integration fixtures in `tests/common`, `test-support-git`, or
  `test-support-gat` as appropriate.

`task lint:test-hygiene` checks direct isolation-sensitive operations across the
workspace. Pure URL/path test data needs no annotation. `task lint:architecture`
checks dependency and source ownership; `task test:checks` tests the checker.
See [the checker guide](tools/check/README.md) for coverage and limitations.

## Code and documentation

Follow existing Rust style and preserve cross-platform behavior and the
`Cargo.toml` MSRV. Every workspace package must inherit the shared lint
policy from the root `Cargo.toml` with `[lints] workspace = true` and inherit
the Rust edition and MSRV from `[workspace.package]`. Put shared dependency
versions and workspace paths in `[workspace.dependencies]`. Declare each
dependency in the member that uses it and enable features specific to that
member there. Commit `Cargo.lock` with dependency updates so CI and releases use
the same resolution.
`task lint` checks all workspace packages, including developer tools.
Comments should explain non-obvious intent or invariants,
not restate code. Rustdoc should document contracts and meaningful errors,
panics, safety requirements, ownership, or side effects. Keep TODOs actionable
and record historical rationale in an ADR rather than in code comments.

For performance investigations, use the [benchmarking guide](benches/README.md).

## Releases

Run `task release:bump` (requires Bash) for a patch release. For a minor or
major release, use `task release:bump -- minor` or `task release:bump -- major`.
Review and commit the changes to `Cargo.toml` and `Cargo.lock` together.

The [release workflow](.github/workflows/release.yml) defines validation,
packaging, and publishing. Push a `vX.Y.Z` tag matching the package version
in `Cargo.toml` to trigger a release. Leave the release-drafter draft unpublished;
the workflow publishes it only after validation and asset uploads succeed.

Local development, CI, and release builds use the exact stable Rust toolchain
in [`rust-toolchain.toml`](rust-toolchain.toml). The MSRV job checks and tests the
workspace on the minimum compiler declared in `Cargo.toml`. Linux packaging
tools are pinned in [the release requirements](.github/release-toolchain/requirements.txt).
Dependabot checks both pins weekly, and changes exercise the complete release
packaging and acceptance matrix. Include any formatting or lint fixes with the
toolchain bump. Preserve the runtime platform baselines when updating release tools.

## Issues

Use the repository's
[issue templates](https://github.com/getgat-dev/gat/issues/new/choose) to
report bugs or request features.
