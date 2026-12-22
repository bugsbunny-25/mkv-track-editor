# Agent instructions

Rust workspace: a Slint UI (`crates/mkv-ui`) shared by a desktop app
(`mkv-desktop`) and a wasm web app (`mkv-web`, served by `mkv-server`).
See README.md for layout, the UI design system and usage. These notes cover
what is easy to get wrong here, mostly build cost.

## Checking your work

- Test the crates you changed, once: `cargo test -p <crate>`. Pull request CI
  runs `cargo test --workspace` and the web and desktop builds, so run those
  locally only when a change spans several crates, and then once, at the end.
- Don't benchmark, compare old and new, or re-run passing tests unless asked.
- Do what was asked. List other work worth doing at the end and leave it alone.
- Check as much as you need to for hard-to-reproduce bugs and for risky
  changes: anything that deletes or overwrites the user's media files, the
  Dockerfile, and the release workflow. No pull request CI covers the last two.

## Builds

- `slint-build` compiles `crates/mkv-ui/ui/**/*.slint` into one generated
  Rust file (~10 MB). rustc needs ~2 GB of RAM for `mkv-ui` alone; it is the
  slowest crate in every build.
- Build only what you need: `cargo check -p <crate>`, `cargo build -p
  mkv-desktop`. Avoid full-workspace release builds. Web build without
  Docker: `cd crates/mkv-web && wasm-pack build --release --target web`.
- Slint can inline a component at every use site, which multiplies the
  generated code (it once reached 23 MB and 4.2 GB of rustc RAM). Known
  triggers: `opacity` on a component's root, and layout properties such as
  `padding` set where a layout component is used. Put those on an inner
  wrapper element. After UI changes, check that
  `target/*/build/mkv-ui-*/out/app_window.rs` did not jump in size.
- Slint features are trimmed per crate on purpose (see each `Cargo.toml`);
  don't turn Slint's default features back on.
- `target/` reaching 40–60 GB is expected: each Slint feature set and command
  keeps its own `mkv-ui`. `cargo clean` fixes it; only run it when the user
  agrees.

## Local container builds (Apple `container` CLI, no Docker on this Mac)

- Always pass `-c`/`-m`; the default 2 GB builder swaps until rustc is killed:
  `container build -c 8 -m 8g -f docker/Dockerfile -t mkv-track-editor .`
- `-c`/`-m` only size a builder that the build starts itself. If `container
  builder status` shows another size, run `container builder stop; container
  builder delete` first.
- Build only arm64. Never pass `--arch amd64` or `--platform linux/amd64`:
  the builder has no Rosetta, so everything compiles under QEMU.
- Run `container builder stop` when done; it holds its RAM while running.
  Don't delete images or containers you did not create unless asked.

## Dockerfile (`docker/Dockerfile`)

Pull request CI does not build the image, so build it locally before merging
Dockerfile changes. Its comments, and those in `.dockerignore`, give the
reasons for these rules:

- Keep the wasm stage on `--platform=$BUILDPLATFORM`.
- Don't `cargo install` tools in the image. The wasm-bindgen CLI is the
  prebuilt release whose version is read from `Cargo.lock`; don't pin it.
- Give each stage and platform its own cargo registry cache `id=`; never
  share one between stages that build in parallel.
- Keep `target/` and anything no stage reads in `.dockerignore`.
- CI replaces the `wasm-dist` stage with the Web build job's bundle. Keep the
  stage's layout (`/index.html`, `/pkg/`) in step with that job's "Collect
  wasm bundle" step, and keep the Dockerfile's own wasm stage working: local
  builds always use it.

## Releases and Homebrew

README "CI/CD" and the header of `release.yml` describe the process.

- Release only when the user asks: `gh workflow run release.yml -f
  version=X.Y.Z`, the next patch, minor or major after the highest tag, with
  `main`'s CI green. The workflow bumps `Cargo.toml` itself; don't bump by hand.
- If a release fails, re-run its failed jobs rather than starting a new one.
- Keep `release.yml`'s platform list in step with `ci.yml`'s desktop matrix.
- macOS ships as a cask (`render-cask.sh`), Linux as a formula
  (`render-formula.sh`).
- `package-desktop.sh` must sign the whole macOS bundle, after everything in
  it is in place. It's ad hoc, not notarized: users click "Open Anyway" once
  per install. Don't strip the quarantine flag in the cask.
- Keep `brew update` first in the install check: older Homebrew's patchelf.rb
  (1.6.2) crashes on the x86_64 Linux binary.
