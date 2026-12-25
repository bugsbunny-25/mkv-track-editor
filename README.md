# MKV Track Editor

Open MKV files (one tab each), inspect their full media info, and let
**profiles** decide which video/audio/subtitle tracks to keep, in what
order, with what names and Matroska flags — then save with a
**Radarr/Sonarr-compatible file name**. Nothing is ever re-encoded.

Ships as two products sharing one Slint UI and one core Rust crate:

- **Desktop app** — native Slint UI, native file dialogs, runs the tools locally.
- **Docker web app** — the same UI compiled to WebAssembly, served by a Rust
  HTTP server that browses a mounted volume and runs the tools in the container.

All container manipulation shells out to [MKVToolNix](https://mkvtoolnix.download/)
(`mkvmerge` for reorder/removal, `mkvpropedit` for a fast in-place path when
only names/languages/flags change). Analysis uses
[MediaInfo](https://mediaarea.net/MediaInfo) (Dolby Vision profile and
fallback, HDR10+, HLG, Atmos, DTS:X, channel layouts, subtitle event counts).

## Features

- **Tabs** — open many files; each tab shows a status dot (pending changes,
  saving %, saved, failed). "Apply to all" / "Save all" for batches.
- **Archives** — open MKV files inside zip, 7z, rar and tar archives, also
  split ones (`.part1.rar`, `.rar` + `.r00`, `.7z.001`). On the web an archive
  opens like a folder in the library, which only shows archives with MKV
  files inside. On desktop, opening an archive with one MKV file opens that
  file; with several, it lists them to open or mux the ones you tick. Files
  of an archive can be muxed with each other, with files of other archives
  and with ordinary files. The file is first extracted in full to a
  temporary folder (see `MKV_EXTRACT_DIR`) and deleted when its tab is
  closed. The archive itself is never changed or deleted.
  Password-protected archives aren't supported.
- **Refresh** — the button in the library lists the folder again; the one in
  a file's header reads the file from disk again. Your edits stay unless
  the file has changed.
- **Drag and drop** (desktop) — drop MKV files or archives onto the window to open them.
  The window shows whether a drag will be accepted; other files (MP4, MOV,
  images, …) are skipped with a message, since only Matroska can be edited.
- **Tracks** — keep/drop (dropped tracks stay visible, dimmed), reorder within
  a type, rename, language, and flag toggles: **D**efault, **F**orced,
  **O**riginal language, **HI** (hearing impaired), **AD** (audio
  description), **C**ommentary. A name the profile generated follows the
  flags and language (turning on HI renames "English" to "English SDH"); a
  name you typed is left alone.
- **Cover art** — images are never kept: cover art stored as a video track
  (e.g. ffmpeg's one-frame MJPEG) is proposed for removal, and image
  attachments (`cover.jpg`, …) are dropped on save. Font attachments, which
  styled subtitles need, are kept.
- **Mux** — combine tracks from several files into one, e.g. the video of one release
  with the audio of another ("Mux" in the app bar on desktop; tick files
  in the library on the web). The tracks of all files are listed together,
  each labelled with its file, and the profile picks the audio and subtitles
  as usual. The video comes from the file of the default audio track the
  profile picks; choose another file under **Video from** (or keep a video
  track by hand) to override that. Chapters and the title come from the
  video's file. The source files are deleted once the muxed file is saved
  (see **Delete the original** below); files none of whose tracks are kept
  are left alone.
- **Delete the original** — on by default: once the new file is saved,
  the file it was made from (for a mux, its source files) is deleted, so
  the library keeps only the edited copy. Turn it off per tab in the save
  bar. It never applies when saving over the original (an in-place edit),
  only after a successful save, and not while another tab is still saving
  the same file. A tab whose original was deleted can't be saved again;
  open the new file to keep editing. Files inside archives are kept.
- **Notices** — warnings about a file (a missing language, image
  attachments to be removed, …) can be dismissed one by one or all at
  once; several collapse to one with a "Show all" button, and all image
  attachments share a single notice.
- **Library (web)** — browse the mounted libraries, open a file in a tab,
  tick files to mux them, or delete files (after a confirmation).
- **Media Info** — MediaInfo's full report by section, with a filter that
  searches every section.
- **Naming** — title/year/TMDb ID/edition/source/group/season/episode,
  prefilled from the release name, with a live preview of the output name.
- **Settings** — edit profiles and naming formats with validation and a live
  preview against the open file; stored in `config.toml`.

## Profiles

A profile has video, audio and subtitle sections. Track names use the same
`{Token}` templates as file names. The defaults:

| | Name format | Example |
|---|---|---|
| Video | `{Resolution} {DynamicRange} {Codec}` | `2160p DV8 HDR10 HEVC`, `1080p SDR AVC` |
| Audio | `{Language} {Format} {Channels}{ Atmos}{ Commentary}{ Description}` | `English DD+ 5.1 Atmos`, `Tamil Dolby TrueHD 7.1 Atmos` |
| Subtitles | `{Language}{ Kind}` | `English`, `English SDH`, `English Forced` |

**Dynamic range** includes the Dolby Vision profile and its fallback layer:
`SDR`, `HDR10`, `HDR10+`, `HLG`, `DV5`, `DV7 HDR10`, `DV8 HDR10`,
`DV8 HDR10+`, `DV8 HLG`, `DV8 SDR`. **Audio formats**: `DD`, `DD+`,
`Dolby TrueHD`, `DTS`, `DTS-ES`, `DTS-HD HRA`, `DTS-HD MA`, `DTS:X`,
`DTS Express`, `AAC`, `FLAC`, `PCM`, `Opus`, `MP3`, `AC-4`, …; ` Atmos` is
appended for Dolby Atmos (TrueHD or DD+ JOC).

**Audio rules** pick languages by the file's original language (chosen per
tab, pre-guessed from the existing "original" flag or first audio track).
First matching rule wins; `{original}` is the picked language; `keep` is also
the output order:

```
en, hi, te => {original}              # English/Hindi/Telugu films: only that language
ta, ml, kn => te, {original}, hi      # Tamil/Malayalam/Kannada: Telugu (default), original, Hindi
*          => {original}, en          # everything else: original + English
```

The first kept main track is the default; tracks in the original language
get the Original flag. Commentary and audio-description tracks in kept
languages are kept, named and flagged (never default). If a rule would keep
no audio at all, every audio track is kept and a warning is shown.

**Subtitles** keep English only by default. Each track is classified as
Forced, Full, SDH, CC, Signs & Songs or Commentary — from its existing flags,
then its title, then (for forced subtitles) an event-count heuristic. SDH/CC
set the hearing-impaired flag, Forced sets forced. For foreign-language
films the English Forced track is also made default.

## File naming (Radarr/Sonarr compatible)

Defaults (both editable in Settings):

```
Movie:   {Movie CleanTitle} {(Release Year)} [tmdbid-{TmdbId}] - {Edition Tags }{[Custom Formats]}{[Quality Full]}{[MediaInfo 3D]}{[MediaInfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[Mediainfo VideoCodec]}[{MediaInfo VideoBitDepth}bit]{-Release Group}
Episode: {Series TitleYear} - S{season:00}E{episode:00} - {Episode CleanTitle} [{Custom Formats }{Quality Full}]{[MediaInfo VideoDynamicRangeType]}{[Mediainfo AudioCodec}{ Mediainfo AudioChannels]}{[MediaInfo VideoCodec]}[{MediaInfo VideoBitDepth}bit]{-Release Group}
```

→ `Vikram (2022) [tmdbid-689109] - [Remux-2160p][DV HDR10][TrueHD Atmos 7.1][x265][10bit]-GROUP.mkv`
→ `The Office US - S03E10 - The Convict [WEBDL-720p][EAC3 5.1][x264][8bit]-NTb.mkv`

Grammar follows Radarr's: `{prefix Token suffix}` only emits the prefix/suffix
when the token has a value; `.`/`_`/`-` between token words replace spaces in
the value (`{Movie.CleanTitle}`); ALL CAPS / lowercase token names change the
value's case; `:00` zero-pads. Additionally, a literal `[...]`/`(...)`/`{...}`
group whose tokens are **all empty** is dropped — so `[tmdbid-{TmdbId}]`
disappears when no TMDb ID is entered. Colons are replaced per the colon
setting and other illegal characters Radarr-style.

`{MediaInfo ...}` tokens use Radarr's exact vocabulary (`DV HDR10`,
`HDR10Plus`, `EAC3 Atmos`, `DTS-HD MA`, `x265`/`h265`, …) and reflect the
tracks you **keep** (the first kept audio track is the "primary" one), so
names stay parseable by Radarr/Sonarr. The bit depth is written as
`[10bit]`/`[8bit]` (dropped when unknown), so bit-depth custom formats score
the renamed file. Custom formats are `Name = regex` rules matched against the
source file name; they carry over what the tracks can't tell, and the
defaults are `IMAX Enhanced`, `Hybrid`, `DS4K` (also "4K Downscaled"),
`Upscaled`, `Regraded` and `HFR`:
`Movie.2023.1080p.AMZN.WEB-DL.DS4K…` → `Movie (2023) - [DS4K AMZN][WEBDL-1080p]…[h265][8bit]`.
A saved config whose formats or custom formats are still an older version's
defaults is moved to the current defaults when loaded; edited ones are kept.

**Streaming services** (Settings → File naming) are `TAG = regex` rules, one
per line, matched case-insensitively against the source file name as Radarr
does. Look-around (`(?=…)`, `(?<!…)`) works, so regexes from the
[TRaSH Guides](https://trash-guides.info/Radarr/Radarr-collection-of-custom-formats/#streaming-services-general)
can be pasted as they are, and several lines may share a tag (a custom
format's alternative conditions). The first matching line adds its tag to
`{Custom Formats}`, as Radarr does with streaming-service custom formats:
`Movie.2023.2160p.AMZN.WEB-DL…` → `Movie (2023) - [AMZN][WEBDL-2160p]…`.

The defaults are TRaSH's "Streaming Services General" formats (AMZN, ATV,
ATVP, BCORE, CRiT, DSNP, PLAY, HBO, HMAX, Hulu, IMF, iT, MAX, MA, NF, PMTP,
PCOK, ROKU, STAN) and "UK Streaming Services" formats (IP, ITVX, MY5, NOW)
with their regexes unchanged (their WEB-DL/WEBRip source conditions are not
checked), followed by CRAV, HTSR (Hotstar and JioHotstar/JHS), JC, ZEE5, SONYLIV
(SLIV), SUNNXT (SNXT) and AHA.

## Workspace layout

```
crates/
  mkv-types/     shared data model — no I/O, compiles to wasm too
  mkv-profiles/  labels, profile rules, release-name parser, naming templates — pure, compiles to wasm
  mkv-core/      mkvmerge/mkvpropedit/mediainfo/7-Zip execution, command construction, config file store — native
  mkv-volume/    path-traversal-safe volume browsing — server only
  mkv-ui/        shared .slint UI + Backend trait + view-model — native and wasm
  mkv-desktop/   native binary (rfd dialogs + mkv-core in-process)
  mkv-server/    axum binary (JSON/SSE API + serves the wasm bundle)
  mkv-web/       wasm binary (talks to mkv-server over HTTP/SSE)
docker/
  Dockerfile (Alpine, multi-arch), docker-compose.yml
packaging/
  package-desktop.sh           release archives (macOS .app bundle, Linux binary)
  homebrew/render-cask.sh      the Homebrew tap cask (macOS), rendered by CI
  homebrew/render-formula.sh   the Homebrew tap formula (Linux), rendered by CI
  icon/                        the macOS app icon (SVG sources + rendered PNGs)
.github/workflows/ci.yml       tests, builds, images, releases
```

### UI design system

The UI uses a **Playful Geometric** design language: clean content on warm
paper, chunky 2px ink outlines, hard offset "sticker" shadows, pill
controls, a dot-grid canvas, and violet / pink / yellow / mint confetti
accents, with bouncy motion. Headings use Outfit and body text uses
Plus Jakarta Sans. Both fonts are bundled.

`crates/mkv-ui/ui/` is layered so styling lives in one place:

```
theme/swatches.slint   primitive colour palette (the only raw colour values)
theme/theme.slint      semantic tokens: surfaces, ink, hard shadows, text,
                       accent, confetti, tones, spacing, radius, type scale,
                       breakpoints, sizes, motion — light ("paper") and dark
                       ("night")
theme/viewport.slint   responsive state: the window width and the sm / md /
                       lg / xl breakpoint flags
theme/icons.slint      icon registry (outline SVGs in icons/, tinted at
                       runtime) and tileable patterns (patterns/)
fonts/                 Outfit and Plus Jakarta Sans (variable, SIL OFL)
components/            Button, Badge, Toggle, SegmentedControl, TextField,
                       TextArea, Select, Card, Banner, AccentMark, FormField,
                       NavItem, NavHighlight, EmptyState, DotGrid, Confetti,
                       typography — import via components/index.slint
views/                 screens (app bar, document, tracks + inspector, media
                       info, naming, settings, library browser)
bridge.slint           the Rust ↔ UI contract
```

**Responsive.** Slint has no media queries, so the UI follows Slint's
documented approach: the window writes its width to the `Viewport` global,
and layouts switch arrangement with plain `if`s on its min-width flags. The
breakpoints are the standard scale (`sm` 640, `md` 768, `lg` 1024, `xl`
1280, defined once in `Theme`). From `lg` up, the document fills the window
with side-by-side panels. Below `lg` it becomes one scrolling page with
stacked panels, and headers, toolbars and forms restack below `md` / `sm`.
Tab strips, fact badges and library roots scroll sideways instead of
widening the window, so nothing overflows horizontally down to the 320px
minimum width. Every screen (document, library, settings, empty state)
scrolls vertically when it doesn't fit, at any height: on a short desktop
window or a phone in landscape the panels keep a usable minimum height and
the page scrolls instead of squeezing them. In the browser the canvas
fills the *visible* viewport (`100dvh`, inside the safe-area insets), and
touch drags go to the UI's own scroll views (`touch-action: none`), so
lists scroll by touch and the save bar is never hidden behind the address
bar.

**Accessible (WCAG 2.1 AA).** Text colours meet 4.5:1 and control outlines
meet 3:1 in both schemes. Every button, tab, toggle, list row and option
has a hit area of at least 44 × 44 (`Theme.touch-target`), even when the
visible pill is smaller. Everything is keyboard-operable with a visible
focus ring: Tab to move, Enter/Space to activate, ←/→ in the page
switcher, and ↑/↓ plus Space in the track list. Icon-only buttons carry
accessible names.

Views only use `Theme` tokens and `Tone` for colour (`Tone.video`,
`Tone.warning`, …), never raw colours. The colour scheme follows the system
and can be toggled from the app bar. Text inputs and pickers are our own
components rather than Slint's std-widgets, because the stock widgets draw
frames that can't follow the design.

## Prerequisites

- **Rust** (stable) via [rustup](https://rustup.rs).
- **MKVToolNix** (`mkvmerge`, `mkvpropedit`) and **MediaInfo CLI**
  (`mediainfo`, 23.04 or newer for HDR10+ detection) on `PATH`. Both apps
  check for them at startup and fail fast with a clear message.
  - macOS: `brew install mkvtoolnix media-info`
  - Debian/Ubuntu: `apt install mkvtoolnix mediainfo`
- **7-Zip** (`7zz` or `7z`), optional: only needed to open archives.
  - macOS: `brew install sevenzip`
  - Debian/Ubuntu: `apt install 7zip 7zip-rar`
- For the web build without Docker: `rustup target add wasm32-unknown-unknown` and
  `cargo install wasm-pack --locked`.
- **Docker** (with Compose) to build/run the container.
- Linux desktop builds: `apt install pkg-config libfontconfig1-dev libxkbcommon-dev`.

## Desktop app

### Install with Homebrew

macOS (Apple silicon):

```bash
brew install --cask bugsbunny-25/tap/mkv-track-editor
```

Linux (x86_64, arm64):

```bash
brew install bugsbunny-25/tap/mkv-track-editor
```

Both also install MKVToolNix, MediaInfo and 7-Zip, and put `mkv-track-editor` on
your `PATH`. On macOS the cask installs `MKV Track Editor.app` into
`/Applications`, and `brew upgrade` / `brew uninstall --cask` keep it
there or remove it. The app isn't notarized by Apple, so macOS blocks its
first launch after each install or upgrade: open it once, then choose
**Open Anyway** in System Settings → Privacy & Security.

On Linux the app uses Homebrew's X11/Wayland/Mesa libraries, which come
with MKVToolNix anyway, and file dialogs go through the desktop's
xdg-desktop-portal.

Upgrading from 0.1.0 on macOS, which installed a formula and asked you to
link the app into `/Applications` by hand: remove the link and the
formula, then install the cask.

```bash
rm "/Applications/MKV Track Editor.app" && brew uninstall mkv-track-editor
```

### From source

```bash
cargo run -p mkv-desktop
```

"+ Open" takes several files at once. "Save As…" suggests the generated name
next to the source; "Save all" asks for one output folder. Settings live in
`~/Library/Application Support/mkv-track-editor/config.toml` (macOS) or
`~/.config/mkv-track-editor/config.toml` (Linux); override the directory with
`MKV_CONFIG_DIR`.

## Web app

### Without Docker

```bash
cd crates/mkv-web && wasm-pack build --release --target web && cd ../..
mkdir -p /tmp/mkv-static && cp crates/mkv-web/index.html /tmp/mkv-static/ && cp -r crates/mkv-web/pkg /tmp/mkv-static/

MKV_LIBRARY_ROOTS=movies=/path/to/library \
MKV_STATIC_DIR=/tmp/mkv-static \
  cargo run -p mkv-server
```

Open `http://localhost:8080`.

### Prebuilt image

CI publishes a multi-arch (`linux/amd64`, `linux/arm64`) Alpine image to
`ghcr.io/bugsbunny-25/mkv-track-editor`:

- `:main` — the latest build of `main` (plus `:sha-<commit>` per commit).
- `:latest` — the newest release: the highest `vX.Y.Z`.
- `:X.Y.Z` per release, and `:X.Y` for the newest patch of that minor
  version.

The package is
private like this repository, so `docker login ghcr.io` first. To use it with
Compose, replace the `build:` block in `docker-compose.yml` with
`image: ghcr.io/bugsbunny-25/mkv-track-editor:latest`.

### With Docker Compose

```bash
cd docker
mkdir -p library output config   # put source .mkv files in ./library
docker compose up --build
```

Open `http://localhost:8080`. Edited files go to `docker/output/`; settings
to `docker/config/config.toml`. The library is mounted writable so files can
be deleted from the web UI; mount it with `:ro` to rule that out (deleting
then fails with an error). The container runs as an unprivileged user —
if it can't write to `output/` or `config/`, uncomment `user: "UID:GID"` in
`docker-compose.yml` with your own IDs. Build context is the repository root
(`docker build -f docker/Dockerfile .`); Compose handles that.

### With Apple `container` (macOS)

Its BuildKit builder is a VM with 2 CPUs and 2 GB of RAM by default, less
than rustc needs for the Slint UI crate (~2 GB on its own, next to the
server build): the builder swaps nonstop (fans, heat) until rustc is
killed. Give it more, and pass the size on every build — `container build`
without `-c`/`-m` recreates the builder at the default size, and with them
only sizes a builder it starts itself:

```bash
container builder stop; container builder delete   # only if one is running at another size
container build -c 8 -m 8g -f docker/Dockerfile -t mkv-track-editor .
```

Build only your Mac's architecture: the builder has no Rosetta, so
`--arch amd64` would compile everything under emulation. CI builds each
architecture natively.

## Environment variables

| Variable | Default | Meaning |
|---|---|---|
| `MKV_LIBRARY_ROOTS` | *(required, server)* | Comma-separated `name=path` pairs, e.g. `movies=/data/movies,shows=/data/shows`. |
| `MKV_OUTPUT_ROOT` | `<first root>/_output` | Where the server writes edited files. |
| `MKV_CONFIG_DIR` | server: `config`; desktop: OS config dir | Directory holding `config.toml` (profiles + naming). Created with defaults if missing. |
| `MKV_STATIC_DIR` | `static` | Directory with `index.html` and the wasm `pkg/`. |
| `PORT` | `8080` | HTTP port. |
| `MKV_MKVMERGE_BIN` / `MKV_MKVPROPEDIT_BIN` / `MKV_MEDIAINFO_BIN` | `mkvmerge` / `mkvpropedit` / `mediainfo` | Override tool paths. |
| `MKV_7Z_BIN` | first of `7zz`, `7z`, `7za` on `PATH` | 7-Zip, for opening archives. |
| `MKV_EXTRACT_DIR` | server: `mkv-track-editor` in the temporary directory; desktop: OS cache dir | Where MKV files inside archives are extracted while in use. Needs room for the whole files. |
| `RUST_LOG` | *(unset)* | Log filter, e.g. `info`, `mkv_server=debug`. |

## HTTP API (server)

| Method | Path | |
|---|---|---|
| GET | `/api/volumes` | Configured library roots |
| GET | `/api/browse/{root}?path=` | Directory listing, or the MKV files of an archive |
| POST | `/api/analyze` | `{root_id, path}` → mkvmerge probe + MediaInfo analysis + report sections |
| POST | `/api/extract` | `{root_id, path}` of a file in an archive → job that extracts it (optional; the other calls extract it if needed) |
| DELETE | `/api/extracted/{root}?path=` | The extracted copy is no longer needed (else deleted after 6 idle hours) |
| DELETE | `/api/files/{root}?path=` | Permanently delete one `.mkv` file |
| GET / PUT | `/api/config` | Profiles + naming (validated before saving) |
| POST | `/api/jobs` | Submit a remux/edit; output name is resolved inside the output root |
| POST | `/api/mux` | Submit a mux of several files (`inputs`, `tracks`, `output_path`) into the output root |
| GET | `/api/jobs/{id}/events` | SSE progress stream |
| POST | `/api/jobs/{id}/cancel` | Cancel (kills the tool process) |

A file inside an archive has the path `<archive>!/<path in the archive>`,
e.g. `packs/season.zip!/ep1.mkv`.

Every client path is resolved by `mkv-volume`, which rejects absolute paths,
`..` traversal and symlink escapes; MediaInfo's absolute file path is replaced
with the bare file name before analysis results leave the server.

## Testing

```bash
# Unit tests — no external tools needed (process execution is mocked)
cargo test --workspace

# Real-binary integration tests (need mkvmerge, mkvpropedit, mediainfo, 7-Zip
# and ffmpeg for fixtures; skipped automatically when missing)
cargo test -p mkv-core --test real_binaries
```

`mkv-profiles` covers the dynamic-range matrix (SDR … DV8 HLG), the audio
format/channel matrix, all three audio language rules, subtitle
classification/flags, ~20 real-world release names, and the Radarr/Sonarr
templates (including the missing-TMDb-ID case).

## CI/CD

`.github/workflows/ci.yml` runs on pull requests and pushes to `main`.
Releases come from `.github/workflows/release.yml`, which promotes a green
`main` build instead of building again.

| | Pull request | `main` | Release `X.Y.Z` |
|---|---|---|---|
| `cargo test --workspace` (with real mkvmerge/mediainfo/ffmpeg) | ✓ | ✓ | (`main`'s run) |
| Web build (wasm UI + server) | ✓ | ✓ | (`main`'s run) |
| Desktop build: macOS arm64, Linux x86_64, Linux arm64 | ✓ | ✓ | `main`'s binaries, repackaged as `X.Y.Z` |
| Desktop archives kept as workflow artifacts | | ✓ | ✓ |
| Alpine image for amd64 + arm64 pushed to GHCR | | `:main`, `:sha-…` | `main`'s image tagged `:X.Y.Z`, `:X.Y`, `:latest` |
| GitHub release in this repository with the desktop archives, which creates the `vX.Y.Z` tag | | | ✓ |
| GitHub release + cask (macOS) and formula (Linux) in the Homebrew tap, then install-tested with `brew` on macOS and Linux | | | ✓ |

**Cutting a release:** run the **Release** workflow by hand (Actions →
Release → Run workflow, or `gh workflow run release.yml -f version=X.Y.Z`)
with the version to release. It:

1. Checks that `main` is green: its latest CI run succeeded (tests, builds
   and both images), and only `[skip ci]` version bumps came after it. That
   run's desktop archives and `:sha-<commit>` image must still exist;
   archives expire after 90 days, and re-running `main`'s CI rebuilds them.
2. Checks that `X.Y.Z` is the next patch, minor or major version after the
   highest `vX.Y.Z` tag.
3. If `Cargo.toml` isn't on `X.Y.Z` yet, bumps it on `main` in a
   `Bump version to X.Y.Z [skip ci]` commit, so `main`'s CI doesn't run
   again.
4. Promotes `main`'s build: the image gets the `:X.Y.Z`, `:X.Y` and
   `:latest` tags, and the desktop binaries are repackaged (no compiling) as
   `X.Y.Z` archives; the macOS app is re-signed for its new `Info.plist`.
5. Creates the GitHub release as a draft, uploads the archives and
   publishes it, which creates the `vX.Y.Z` tag. Then publishes the tap
   release, cask and formula and install-tests them.

A release takes a few minutes, and ships the binaries `main`'s CI tested.
If a run fails partway, re-run its failed jobs from its page: it releases
the same version from the same build, reusing the draft or release and
replacing its archives.

Linux desktop binaries are built on Ubuntu 22.04, so they need glibc 2.35+,
the same minimum as Homebrew on Linux. Each architecture's image is built on
a native runner, and the two are then merged into one multi-arch tag.

**One-time setup:**

- The public tap repository
  [`bugsbunny-25/homebrew-tap`](https://github.com/bugsbunny-25/homebrew-tap)
  hosts the cask, the formula *and* the release archives, since Homebrew
  can't download from this private repository.
- Repository secret `HOMEBREW_TAP_TOKEN`: a fine-grained personal access
  token limited to `bugsbunny-25/homebrew-tap` with **Contents: Read and
  write**.
- Repository secret `RELEASE_TOKEN`: a fine-grained personal access token
  of a repository admin, limited to this repository, with **Contents: Read
  and write**. The release workflow pushes the version bump to `main` with
  it: `main`'s branch protection requires CI checks that a `[skip ci]`
  commit never gets, and only admins may push past them.
- Images, the `vX.Y.Z` tag and this repository's release use the
  workflow's own `GITHUB_TOKEN`.
