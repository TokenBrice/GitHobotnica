## Contributing

### Contribution license

GitHobotnica uses an inbound-equals-outbound policy. By submitting a
contribution, you license it under [AGPL-3.0-only](LICENSE-AGPL-3.0), the
same license under which the fork distributes it. You retain copyright
and need no separate agreement. Obtain permission before contributing
employer-owned or other third-party material. Identify its source,
license, and affected files in the pull request and preserve attribution.

Send fork work to the `githobotnica` branch. For fixes or features that
apply to GitComet generally, contribute to [upstream GitComet](https://github.com/Auto-Explore/GitComet)
under its contribution process. If you change a shared `crates/gitcomet-*`
crate here, date and record the change in [NOTICE](NOTICE).

### AI tools

You may use AI tools for your contribution. The [AI policy](AI_POLICY.md) sets what that requires, starting with your own review of every line before you submit it.

### Workspace layout

See [Architecture](docs/architecture.md) for dependency boundaries, state flow,
repository lifetimes, and document ownership. The
[fork architecture](docs/githobotnica-architecture.md) describes the GitHub
extension and launcher.

- `crates/githobotnica`: fork product identity, branding, executable, and extension registration.
- `crates/githobotnica-github`: GitHub pull requests, reviews, checks, issues, and History annotations through the public extension API.

- `crates/gitcomet-base`: product identity (`identity`), per-user directories (`platform::dirs`), platform detection, file utilities, panic containment (`panic`), operation traces and work counters. No Git domain types; core re-exports these modules at their `gitcomet_core::` paths.
- `crates/gitcomet-text`: text foundations without GPUI itself: rope and text model, tab expansion, instrumented LRU caches, syntax token kinds, date and time formatting, and cached path display. The UI kit re-exports `rope` and `text_model`.
- `crates/gitcomet-syntax`: tree-sitter syntax highlighting without GPUI: language detection, the bundled grammars and queries, prepared documents parsed off the UI thread, live documents for editors, injections, occurrences and pairs. Renderers style its token kinds through a `SyntaxPalette`.
- `crates/gitcomet-conflict-resolver`: the conflict resolver's model without GPUI: marker parsing, two- and three-way row projections, navigation, provenance, resolution and autosolve summaries, and word highlights. Rendering and styled-text caches stay in the UI host.
- `crates/gitcomet-markdown`: the markdown preview model without GPUI: parsing, HTML and table flattening, inline spans, heading anchors, code-fence languages, row wrapping and scrollbar marker buckets. Rendering and row styling stay in the UI host.
- `crates/gitcomet-core`: domain types, Git service contracts, merge algorithm, conflict session, text utils.
- `crates/gitcomet-git-gix`: `gix`/gitoxide backend implementation.
- `crates/gitcomet-state`: MVU state store, reducers, effects, conflict session management.
- `crates/gitcomet-fs-watch`: native macOS filesystem watcher support used by the state store, plus Windows test support.
- `crates/gitcomet-diagrams`: offline Mermaid recognition and rendering, independent of GPUI.
- `crates/gitcomet-fonts`: bundled font assets shared by diagram rendering and the UI kit.
- `crates/gitcomet-tree-sitter-alloc`: installs the allocator hooks used by tree-sitter.
- `crates/gitcomet-perf`: performance measurement records (sidecars) written by benchmarks and probes, and the `perf_budget_report` binary that checks them against budgets.
- `crates/gitcomet-ui-kit`: GPUI foundations reusable without the app: runtime policy (`ui_runtime`, installed live by the app at launch, deterministic otherwise), appearance, UI scale, themes, fonts, interaction primitives, keyboard focus order (`focus_order`), text inputs, tooltips, icons, client-side window chrome (frame, title-bar geometry and drag, resize edges, window controls), and components (buttons, pickers, menus, settings rows, navigation tabs, interstitials). Builds on `gitcomet-base`, with no dependency on core, state, the application, or the UI host.
- `crates/gitcomet-ui-terminal`: the embedded terminal widget: an alacritty backend on a PTY and the GPUI viewport that paints it, selects text and forwards input. Terminal tabs, sessions, shutdown prompts and preferences stay in the UI host.
- `crates/gitcomet-ui-media`: image and diagram previews: device-pixel image inspection with tiled resampling, SVG rasterization with the bundled fonts, asynchronous diagram surfaces and the shared source/rendered toggle. The host supplies inputs, opens the menus the toolbars request and saves sampling preferences.
- `crates/gitcomet-extension-api`: the contract for compiled-in extensions: contributions (repository views, status items, settings pages, commands, key bindings, menu entries, assets, entry gates, close guards), weak window and repository handles, and per-extension session/workspace storage. Depends on core, state, and the UI kit, never on the UI host.
- `crates/gitcomet-ui-gpui`: the GitComet window: views, panes, panels (focused diff/merge windows, conflict resolver, word diff); `UiLaunch` opens the browser window and hosts extensions (`view/extension_host.rs`). With none registered it installs nothing.
- `crates/gitcomet-app`: process launch (`AppLaunch`): identity install, crash reporting, CLI (clap), browser-instance broker, difftool/mergetool/setup/uninstall modes. GUI dependencies are optional (`ui-gpui` feature).
- `crates/gitcomet`: the executable: allocator, platform resources, packaging, and instrumentation binaries.
- `crates/gitcomet-extension-example` and `crates/gitcomet-extension-example-app`: a neutral example product built only on public upstream interfaces, with an extension registering most kinds of contribution; the UI host's tests run it (`view/tests/extensions.rs`), and CI builds the product in its own context.

Product names, identifiers, and links come from `gitcomet_core::identity`, never
from string literals: `scripts/ci/identity_literals.py` fails on new ones.

Declare dependencies for workspace members in the root `[workspace.dependencies]`
table and inherit them with `workspace = true`, including build, development and
target-specific dependencies. Keep optional flags and features needed by a
particular member in that member's manifest.

### Getting started

Linux prerequisites:

- On Arch Linux and EndeavourOS, install the following packages:

  ```bash
  sudo pacman -S --needed base-devel clang mold pkgconf git jq \
    fontconfig freetype2 libxcb libxkbcommon libxkbcommon-x11 wayland \
    libglvnd vulkan-icd-loader
  ```

- Install the C toolchain, Clang, `pkg-config`, and the UI development libraries. On Ubuntu (tested on 26.04):

  ```bash
  sudo apt install build-essential clang pkg-config \
    libfontconfig1-dev libfreetype6-dev libxkbcommon-dev libxkbcommon-x11-dev
  ```

  The `-dev` packages pull in their runtime libraries (`libfontconfig1`, `libxkbcommon0`, `libxkbcommon-x11-0`) and `libxcb1-dev`. On other distributions, install the equivalent packages (for example `sudo dnf install clang` on Fedora or `sudo pacman -S clang` on Arch).
- Install mold 3.0.0 and its `ld.mold` alias on your `PATH`. The repository installer downloads checksum-pinned upstream binaries for x86_64 and ARM64 Linux:

  ```bash
  python3 scripts/install-mold.py --bin-dir "$HOME/.local/bin"
  export PATH="$HOME/.local/bin:$PATH"
  mold --version
  ```

Cargo uses `scripts/linux/mold-linker.sh` to select mold through Clang for all Linux build profiles, including tests, coverage, and profiling. CI and Linux releases use the same pinned installer. See the [mold 3.0.0 release](https://github.com/rui314/mold/releases/tag/v3.0.0) for upstream binaries and source installation on other architectures.

To verify the linker after building, run `readelf -p .comment target/debug/githobotnica`
and look for the mold version. To temporarily use the system linker on x86_64
Linux, run `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=cc cargo build --locked -p githobotnica`
(use `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER` on ARM64).

Windows prerequisites (Windows 10/11):

- Install Visual Studio 2022 (Community or Build Tools).
- Install the `Desktop development with C++` workload.
- Ensure both MSVC tools and Windows 10/11 SDK components are installed.
- This repo configures Cargo to use `scripts/windows/windows-lld-linker.cmd` for x64 and ARM64 Windows builds. The wrapper uses the active Rust toolchain's bundled `rust-lld` linker and discovers the MSVC and Windows SDK libraries, so `cargo build` works from a regular PowerShell/CMD shell. No separate LLVM installation is needed; the Visual Studio components above are still required.

Build and run GitHobotnica with the pinned Rust toolchain:

```bash
cargo build --locked -p githobotnica
cargo run --locked -p githobotnica -- /path/to/repository
```

To build the upstream command-line app without GPUI for shared-code work:

```bash
cargo build --locked -p gitcomet --no-default-features --features gix
```

### Testing

For fork changes, run the commands used by [GitHobotnica CI](.github/workflows/githobotnica-ci.yml):

```bash
cargo test --locked -p githobotnica -p githobotnica-github
cargo clippy --locked -p githobotnica -p githobotnica-github --all-targets -- -D warnings
python3 scripts/dev/preflight.py
```

Preflight checks formatting, source layout, identity literals, documentation
links, the license list, and crate boundaries.

The [CI runner](scripts/ci/run.py) separates package feature contexts and runs
GPUI suites in their libtest process. Use the Python and `cargo-nextest` versions
in [CI setup](.github/actions/ci-setup/action.yml); its nextest installer is
[install-nextest.py](scripts/ci/install-nextest.py).
Install Git LFS and initialize the syntax fixture submodule before running tests:

```bash
git lfs version
git submodule update --init fixtures/syntax_test
```

The [native CI workflow](.github/workflows/cross-platform-tests.yml) lists
platform prerequisites and the separate git-annex test lane.
Compile and run the workspace tests, including the UI, with:

```bash
python3 scripts/ci/run.py compile --context workspace
python3 scripts/ci/run.py test --context workspace
python3 scripts/ci/run.py doc --context workspace
```

Use `--context core`, `diagrams`, `state`, `backend`, `app`, `app-gui`, or `ui` for a focused
run. The `app` context disables GUI features; `app-gui` covers browser startup,
terminal detachment, and the browser-instance broker in the application crates.
Run the same commands with
`--context example` to check the downstream extension product in its separate
feature context. Use `--context githobotnica` for the fork's two
packages. Recompile a context after changing its code.

Large unit-test suites use private child modules. Tests move with the code they
test, including into a new crate: use [inventory.py](scripts/ci/inventory.py) to
snapshot the compiled harnesses before and after the change, then compare names
and ignore flags modulo the documented module-prefix mapping. Record intentional
additions or replacements separately from mechanical moves; retain the existing
GPUI process isolation.

The backend's `test-support` feature exposes test Git environments and mergetool
consent overrides. In-tree tests enable it through dev dependencies; external test
harnesses must opt in. Normal app builds leave it disabled. See the
[profiling guide](scripts/profiling/README.md#backend-measurements) for probe builds.

Formatting, Clippy, dependency boundaries, grammar symbols and the licence list (matching CI's package contexts):

```bash
cargo fmt --all --check
cargo clippy --locked -p gitcomet-core -p gitcomet-diagrams -p gitcomet-state -p gitcomet-git-gix -p gitcomet-tree-sitter-alloc -p difftastic -- -D warnings
cargo clippy --locked -p gitcomet -p gitcomet-app --no-default-features --features gix -- -D warnings
cargo clippy --locked -p gitcomet-ui-kit -p gitcomet-extension-api -p gitcomet-extension-example -p gitcomet-ui-gpui -p gitcomet-app -- -D warnings
python3 scripts/ci/boundaries.py
python3 scripts/ci/grammar_symbols.py
bash scripts/generate-open-source-licenses.sh --check
```

After a dependency change, run `scripts/generate-open-source-licenses.sh` to refresh the open-source licence list the app shows.

### Measuring test coverage

Run coverage from the checkout with the native test prerequisites above, the
repository's pinned nextest, and the `genhtml` command from the LCOV package.

```bash
rustup component add llvm-tools-preview
cargo install --locked cargo-llvm-cov
python3 scripts/ci/install-nextest.py --bin-dir "${CARGO_HOME:-$HOME/.cargo}/bin"
bash scripts/coverage.sh
```

The terminal and `target/llvm-cov/summary.md` show covered lines, measurable
lines and their percentage, overall and by crate. Open
`target/llvm-cov/html/index.html` to inspect individual missed lines.
`target/llvm-cov/lcov.info` records one for a line reached by any test and zero
for a missed line. All three reports use the same counts. Coverage builds use
checkout-relative source paths even when your Rust flags remap the checkout or
an individual crate. Cargo keeps the instrumented builds in
`target/source-coverage-build/` and reuses them when the available CPU count changes.

The denominator is the union of LLVM-mapped Rust source lines under
`crates/*/src` in the GUI and headless `gitcomet` binaries, built for the host
with the `ci-test` profile and without the Rust test harness.
The numerator comes from the `workspace`, `app-gui` and `example` unit and
integration test contexts, with the same nextest and GPUI harnesses as native
CI. A line present in several configurations counts once. This excludes
test-only modules (including inline tests), vendored dependencies, examples,
and code available only on other platforms or through optional features outside
those two builds. Doctests run separately in native CI.

See [Code Coverage Formats, Viewers, and Rust Tooling](docs/code-coverage.md)
for the comparison of tools and formats.

### Upstream release packaging

Upstream's Linux, macOS, and Windows packaging applies to GitComet. See the
[upstream repository](https://github.com/Auto-Explore/GitComet) for its release
process. The [GitHobotnica build guide](README.md#build-on-arch-linux-or-endeavouros)
covers building and installing the fork from source.
