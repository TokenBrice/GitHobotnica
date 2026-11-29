# GitHobotnica architecture

GitHobotnica is a product built on GitComet's application launcher and
compiled-in extension API. The [upstream architecture](architecture.md)
describes the Git service, state store, and GPUI host.

## Launcher and extension

[`crates/githobotnica`](../crates/githobotnica) installs the product name,
executable and directory identifiers, links, icons, and backdrops through
`ProductIdentity`. It registers the GitHub extension with `AppLaunch`.
The shared launcher handles window startup, CLI modes, and crash reporting.

[`crates/githobotnica-github`](../crates/githobotnica-github) registers
repository views for Pull requests and Issues, a branch status item, the GitHub
settings page, commands, ref menu items, a close guard, and a History annotator.
The `secondary-alt-p` and `secondary-alt-i` bindings open Pull requests and
Issues, respectively. The `open-ref-on-github` and `copy-permalink` entries
offer **Open on GitHub** and **Copy GitHub Permalink** on branch and commit
menus. A permalink pins the resolved commit ID. The `unsent-review` close
guard asks for confirmation when closing a repository or window with
unsubmitted review comments in scope.

The extension's direct workspace library dependencies are `gitcomet-extension-api`,
`gitcomet-core`, `gitcomet-state`, and `gitcomet-ui-kit`. Calls into the
window, repository, and shared document surfaces go through the public
extension API. The dependency check forbids reaching `gitcomet-ui-gpui` or
the app crates from the extension.

## Authentication and repository selection

For `github.com`, the extension tries `GH_TOKEN`, `GITHUB_TOKEN`, the stored
GitHub CLI credential from `gh auth token --hostname github.com`, and finally the
password field produced by `git credential fill` for HTTPS on
`github.com`. GitHub CLI users set up that credential with
`gh auth login --hostname github.com`. When `GH_HOST` selects an enterprise
host, the extension tries `GH_ENTERPRISE_TOKEN`, `GITHUB_ENTERPRISE_TOKEN`,
and the GitHub CLI credential for that host. The app shares the
verified client and credential-source label across windows in memory.
**Settings → GitHub** can rerun discovery. If GitHub rejects the selected
credential, the settings page shows the error for that source.

Remotes come from the host's repository state. The extension recognizes
HTTPS and SSH remotes for GitHub.com, `*.ghe.com` tenants, and the host set
in `GH_HOST`, including scp-style SSH URLs. It resolves SSH aliases through
`Host` and `HostName` entries in `~/.ssh/config`. Remotes are ordered by
the names `upstream`, `github`, `origin`, then the others alphabetically.
Pull request and issue lists let the user choose the remote.

## API requests and caching

The blocking HTTP client shares a connection pool across its clones. GitHub
GraphQL supplies searches, metadata, and detail connections. REST and GraphQL
handle writes according to the operation. `IoPool::Api` and `IoPool::Git`
run blocking work on dedicated, bounded worker pools. Credential discovery
uses the Git pool, then the API pool verifies the GraphQL viewer. Results
update the requesting view on the UI thread if it is still alive. List
requests track their generation so an old response cannot replace a newer
filter or remote selection.

Lists keep fetched pages in view state and append pages on **Load more**.
Detail loaders follow pagination for their connections. Refresh and successful
writes reload the data relevant to the view. Branch status rechecks the
active branch and remote and periodically polls for changed check results.

Pull request diffs reuse available local commit objects or fetch the pull
head and base. They compare the merge base and head through GitComet's diff
surface. Comparison refs live under `refs/pull/` so ordinary History can
hide them. Local Git actions use noninteractive subprocesses.

## History annotator

The host calls each registered
[`HistoryAnnotator`](../crates/gitcomet-extension-api/src/annotations.rs)
with the repository view context and commit. The callback returns
`HistoryRowAnnotation` synchronously. It can provide an avatar, commit
detail text, and trailing pull request and CI marks. The pull request mark
shows the number and state, and the CI mark shows a passed or failed result
when available. History owns row rendering and can render immediately while
the annotation is empty or partially available.

The GitHub annotator keeps bounded in-memory caches for commit details
by worktree and full commit ID, and for avatar results by author email.
A row asks for missing details. A worker batches local Git reads and
GitHub lookups, including pull requests and checks associated with visible
commits. It can derive an avatar for a GitHub noreply address
locally. Other avatar lookups use the commit IDs in batched GraphQL queries
against the worktree's GitHub remotes. Missing avatars expire and transient
failures can retry. When data arrives, the annotator bumps its `SlotSignal`
and notifies the host's `Slot::History` so rows can redraw.
**Settings → GitHub → Always show History avatars on every row** shows an
avatar on each commit row when available, including consecutive commits by
the same author. The setting is off by default.

## Hyprland and Linux desktop

GPUI uses the active Wayland session. The inherited Linux launcher checks
the compositor and can fall back to X11 when available. GitHobotnica's
main window uses the product app ID `githobotnica`, which also names the
desktop entry. Focused diff, merge, and settings windows use
`githobotnica-diff`, `githobotnica-mergetool`, and `githobotnica-settings`.

The app can install a desktop entry and branded icon under `$XDG_DATA_HOME`
or `~/.local/share`. The entry uses the absolute path of the running
binary. See the [Hyprland installation guide](../README.md#install-for-your-user-on-hyprland).
Product state lives under `$XDG_STATE_HOME/githobotnica` or
`~/.local/state/githobotnica`, with crash reports in `crashes/`.
