# Working on GitHobotnica

GitHobotnica is a GitComet-based desktop client with a compiled-in GitHub.com
extension. See the [fork architecture](docs/githobotnica-architecture.md) for
extension and desktop behavior, and the [contributor guide](CONTRIBUTING.md)
for workspace conventions.

## Branches and upstream sync

- `githobotnica` is the active fork branch and the target for fork pull requests.
- `dev` is the untouched local mirror of `upstream/dev`. Keep fork commits off
  `dev` and keep the upstream remote read-only.
- Sync from the fork branch after setting up the `upstream` remote:

  ```bash
  git switch githobotnica
  git fetch upstream && git merge upstream/dev
  ```

- Resolve `README.md` conflicts by keeping the fork's standalone front page.
  Integrate upstream changes that apply to the fork's usage and local docs.
- Review the public extension API and identity hooks after a sync. Verify the
  fork and the headless workspace contexts independently.

## Fork boundary

- `crates/githobotnica` is the launcher. It supplies the product identity and
  assets and registers the GitHub extension through `gitcomet_app::AppLaunch`.
- `crates/githobotnica-github` owns GitHub behavior. Its only direct workspace
  library dependencies are `gitcomet-extension-api`, `gitcomet-core`,
  `gitcomet-state`, and `gitcomet-ui-kit`. Keep `gitcomet-ui-gpui` and
  `gitcomet-app` out of its dependency graph.
- Register views, commands, settings, and History annotations through the
  public extension API. Access host state and UI through the provided handles.
- Put generic GitComet fixes upstream when possible. Keep unavoidable changes
  to the shared host small and independent of GitHub.
- Under the fork's AGPL-3.0 §5(a) change-notice rule, date and list every edit
  to `crates/gitcomet-*` in [NOTICE](NOTICE). Preserve inherited notices.
- After any `Cargo.lock` change, run
  `bash scripts/generate-open-source-licenses.sh` and review the resulting
  license list. Keep vendor provenance and licenses with vendored code.

## Build, run, and test

Use the toolchain in `rust-toolchain.toml` and the system packages in the
[build guide](README.md#build-on-arch-linux-or-endeavouros).

```bash
cargo build --locked -p githobotnica
cargo run --locked -p githobotnica -- /path/to/repository
cargo build --locked --profile release-local -p githobotnica
cargo test --locked -p githobotnica -p githobotnica-github
cargo clippy --locked -p githobotnica -p githobotnica-github --all-targets -- -D warnings
python3 scripts/dev/preflight.py
```

The release-local executable is `target/release-local/githobotnica` on Linux
and macOS. The preflight checks workspace formatting, source layout, identity
literals, documentation links, the license list, and crate boundaries.

Use the separate fork context when working with the CI test runner:

```bash
python3 scripts/ci/run.py compile --context githobotnica
python3 scripts/ci/run.py test --context githobotnica
```

The `workspace` context excludes both fork packages so the launcher's
`gitcomet-app/ui-gpui` feature cannot propagate into the headless app.

[GitHobotnica CI](.github/workflows/githobotnica-ci.yml) runs the preflight
checks and builds, lints, and tests the fork packages on Linux. Use the
upstream test contexts when touching shared crates. In particular, use
`--context app` for changes that could affect headless CLI use.

## Workspace constraints

- Rust **1.100**, Edition **2024**, and workspace `unsafe_code = "forbid"`.
  Match the surrounding lint and dependency conventions.
- Linux links with **Clang and mold** through `.cargo/config.toml` and
  `scripts/linux/mold-linker.sh`. Follow the native prerequisites in the
  contributor guide when building on other platforms.
- Get product names, paths, and links from `gitcomet_core::identity::current()`.
  Define fork literals at its identity source. The
  `scripts/ci/identity_literals.py` check guards the shared crates.
- Keep the root `[workspace.package]` metadata, including `AutoExplore Oy`,
  intact. `gitcomet-base` tests rely on GitComet's upstream identity
  metadata. The fork crates declare their own product metadata.
- Run `bash scripts/check-rust-source-size.sh` when moving or growing Rust
  modules. Put tests beside the behavior they exercise.
- Keep build logs, job transcripts, profiling output, and scratch files out
  of tracked changes. Run `git diff --check` before handing off a change.
- Debug and GPUI test builds (`target/debug`, especially `incremental` and
  `build`, plus `target/tmp`, `target/ci-reports`, and `/tmp/gitcomet*`) can
  grow past 100 GB over multi-step sessions. After work is verified, pushed, or
  released, check `du -sh target/*` and proactively offer to clean
  `target/debug`, `target/tmp`, `target/ci-reports`, and `/tmp/gitcomet*`
  (keeping `target/release-local` warm unless the user asks for a full
  `cargo clean`).

## GitHub extension module map

Paths are relative to [`crates/githobotnica-github/src`](crates/githobotnica-github/src).

| Module | Responsibility |
| --- | --- |
| `lib.rs` | Extension registration and contributed assets |
| `auth.rs`, `github.rs`, `settings.rs` | Credential lookup, shared account state, dedicated API and Git `IoPool` workers, and the GitHub settings page |
| `api.rs` | GitHub.com GraphQL and REST requests and response types |
| `remotes.rs`, `git.rs` | Remote selection and Git subprocesses |
| `pulls.rs`, `pull_detail.rs` | Pull request list, conversation, and checks |
| `files.rs`, `review_drafts.rs` | Diff display, inline threads, and account-scoped pending review persistence |
| `issues.rs`, `dialogs.rs` | Issue list and detail, plus creation, review, and merge dialogs |
| `search_list.rs` | Shared pull request and issue list controls, saved searches, and keyboard navigation |
| `router.rs`, `status.rs` | View navigation and branch pull request status |
| `commit_details.rs` | History message details, author avatars, and pull request and CI marks |
| `ui.rs`, `util.rs` | Shared extension UI and formatting helpers |

Credential, subprocess, and URL changes cross trust boundaries. See
[SECURITY.md](SECURITY.md) for private reporting and redaction guidance.
