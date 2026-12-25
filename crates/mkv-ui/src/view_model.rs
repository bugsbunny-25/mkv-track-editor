//! Wires the shared `.slint` UI (via the `Bridge` global) to the pure
//! document/settings logic and to a [`Backend`]. Identical for desktop and
//! wasm; the only platform difference is which `Backend` is passed in and
//! the `native_file_dialog` capability it reports.
//!
//! Locking rule: never hold the state lock while calling into the backend —
//! desktop dialogs invoke their callback synchronously, and that callback
//! locks the state again.

use crate::backend::{Backend, ProgressCallback, SourceRef, UiCallback, UiError};
use crate::document::{Document, FactKind, Flag, JobState};
use crate::settings::{self, NamingForm, ProfileForm, COLON_OPTIONS};
use crate::file_types::{self, FileKind};
use crate::mux::Mux;
use crate::{AppWindow, BadgeData, Bridge, DirRow, DocTabData, DropState, InfoRowData, RootRow, Tone, TrackKind, TrackRowData};
use mkv_profiles::labels::{audio_attrs, video_attrs};
use mkv_profiles::{lang, AppConfig, MediaKind, QualitySource, Revision};
use mkv_types::{AttachmentInfo, FileAnalysis, JobId, JobOutcome, JobProgress, MuxTrack, TrackEdit, TrackType};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

const REVISIONS: [Revision; 3] = [Revision::None, Revision::Proper, Revision::Repack];

struct SettingsState {
    draft: AppConfig,
    profile_index: usize,
    dirty: bool,
    errors: String,
}

struct State {
    native: bool,
    config: AppConfig,
    docs: Vec<Document>,
    active: Option<usize>,
    next_id: u64,
    show_settings: bool,
    show_browser: bool,
    /// Analyses in flight.
    loading: usize,
    browse_root: String,
    browse_path: String,
    /// Library files ticked in the browser (web), across folders.
    browse_selected: Vec<SourceRef>,
    /// Files being extracted from archives, to be analyzed next.
    extractions: Vec<Extraction>,
    /// Files waiting for the user to confirm their deletion.
    pending_delete: Vec<SourceRef>,
    /// Codes behind the language ComboBox as last shown ("" = not set).
    language_codes: Vec<String>,
    /// Codes behind the track language pickers of the active document.
    track_language_codes: Vec<String>,
    settings: SettingsState,
    /// "Save all": (doc id, output) waiting to run, one job at a time.
    save_queue: VecDeque<(u64, SourceRef)>,
    error: String,
    /// Files currently dragged over the window.
    drag: DragState,
}

struct Extraction {
    id: u64,
    percent: u8,
    /// Unknown until the backend has accepted the job.
    job: Option<JobId>,
    cancelled: bool,
}

/// The OS reports a drag one file at a time (hover events), then delivers
/// the drop one file at a time too; this accumulates both.
#[derive(Default)]
struct DragState {
    openable: usize,
    rejected: usize,
    /// Dropped files, opened (or reported, when turned away) together once
    /// the whole drop has been delivered.
    dropped: Vec<SourceRef>,
    dropped_rejects: Vec<(String, FileKind)>,
    flush_scheduled: bool,
}

impl State {
    fn active_doc(&self) -> Option<&Document> {
        self.active.and_then(|i| self.docs.get(i))
    }

    fn doc_index(&self, id: u64) -> Option<usize> {
        self.docs.iter().position(|d| d.id == id)
    }

    /// The file at `path` in the library browser. On desktop, which only
    /// browses archives, that's a full local path.
    fn browse_source(&self, root_id: &str, path: &str) -> SourceRef {
        if self.native {
            SourceRef::LocalPath(path.to_string())
        } else {
            SourceRef::ServerPath { root_id: root_id.to_string(), path: path.to_string() }
        }
    }

    /// Closes tab `i`, keeping a sensible tab active. Returns the closed
    /// document's files, for [`release_unused`].
    #[must_use]
    fn remove_doc(&mut self, i: usize) -> Vec<SourceRef> {
        let doc = self.docs.remove(i);
        self.save_queue.retain(|(id, _)| *id != doc.id);
        self.active = match self.active {
            _ if self.docs.is_empty() => None,
            Some(a) if a > i => Some(a - 1),
            Some(a) => Some(a.min(self.docs.len() - 1)),
            None => None,
        };
        if self.docs.is_empty() && !self.native {
            self.show_browser = true;
        }
        doc.sources().into_iter().cloned().collect()
    }

    /// A file that's being saved (or queued to be) by a tab other than `except`.
    fn busy_reading(&self, source: &SourceRef, except: Option<u64>) -> bool {
        self.docs
            .iter()
            .any(|d| Some(d.id) != except && d.job.is_busy() && d.sources().contains(&source))
    }
}

#[derive(Clone)]
struct Ctx {
    window: slint::Weak<AppWindow>,
    backend: Arc<dyn Backend>,
    state: Arc<Mutex<State>>,
}

impl Ctx {
    /// Runs `f` with the Bridge and the locked state, if the window is alive.
    fn with<R>(&self, f: impl FnOnce(&Bridge, &mut State) -> R) -> Option<R> {
        let window = self.window.upgrade()?;
        let bridge = window.global::<Bridge>();
        let mut state = self.state.lock().unwrap();
        Some(f(&bridge, &mut state))
    }

    /// Like `with`, but for the active document (together with the config).
    fn with_doc<R>(&self, f: impl FnOnce(&mut Document, &AppConfig) -> R) -> Option<R> {
        let mut st = self.state.lock().unwrap();
        let State { docs, config, active, .. } = &mut *st;
        let doc = docs.get_mut((*active)?)?;
        Some(f(doc, config))
    }
}

fn strings(items: impl IntoIterator<Item = String>) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.into_iter().map(SharedString::from).collect::<Vec<_>>()))
}

/// Shows `rows`, updating the current model in place where possible. A new
/// model makes Slint recreate every row's elements, so doing that while the
/// user interacts with them (the tab strip updates with every progress tick)
/// loses their hover, focus and any click in progress.
fn set_rows<T: Clone + PartialEq + 'static>(current: ModelRc<T>, rows: Vec<T>, replace: impl FnOnce(ModelRc<T>)) {
    let Some(model) = current.as_any().downcast_ref::<VecModel<T>>() else {
        return replace(ModelRc::new(VecModel::from(rows)));
    };
    while model.row_count() > rows.len() {
        model.remove(model.row_count() - 1);
    }
    for (i, row) in rows.into_iter().enumerate() {
        if i == model.row_count() {
            model.push(row);
        } else if model.row_data(i).as_ref() != Some(&row) {
            model.set_row_data(i, row);
        }
    }
}

/// Wires the shared `.slint` UI to `backend` and runs the Slint event loop.
pub fn launch(backend: impl Backend) -> Result<(), slint::PlatformError> {
    App::new(backend)?.run()
}

/// The wired-up application before its event loop runs. Platforms that need
/// to hook into the window (e.g. desktop drag and drop) do so between
/// [`App::new`] and [`App::run`].
pub struct App {
    window: AppWindow,
    ctx: Ctx,
}

/// A cheap, cloneable handle for feeding platform events into the UI. Use
/// it only on the UI thread.
#[derive(Clone)]
pub struct AppHandle {
    ctx: Ctx,
}

impl App {
    pub fn new(backend: impl Backend) -> Result<Self, slint::PlatformError> {
        new_app(Arc::new(backend))
    }

    pub fn window(&self) -> &AppWindow {
        &self.window
    }

    pub fn handle(&self) -> AppHandle {
        AppHandle { ctx: self.ctx.clone() }
    }

    pub fn run(self) -> Result<(), slint::PlatformError> {
        self.window.run()
    }
}

impl AppHandle {
    /// A file is being dragged over the window (called once per file).
    pub fn drag_entered(&self, path: &str) {
        self.ctx.with(|b, st| {
            if file_types::classify(path).is_supported() {
                st.drag.openable += 1;
            } else {
                st.drag.rejected += 1;
            }
            sync_drop(b, st);
        });
    }

    /// The drag left the window or was cancelled.
    pub fn drag_left(&self) {
        self.ctx.with(|b, st| {
            st.drag.openable = 0;
            st.drag.rejected = 0;
            sync_drop(b, st);
        });
    }

    /// A file was dropped (called once per file). MKV files open in new
    /// tabs, archives show what's inside; anything else is reported.
    pub fn file_dropped(&self, path: String) {
        let kind = file_types::classify(&path);
        let schedule_flush = self
            .ctx
            .with(|b, st| {
                st.drag.openable = 0;
                st.drag.rejected = 0;
                sync_drop(b, st);
                let source = SourceRef::LocalPath(path);
                if kind.is_supported() {
                    st.drag.dropped.push(source);
                } else {
                    st.drag.dropped_rejects.push((source.file_name().to_string(), kind));
                }
                !std::mem::replace(&mut st.drag.flush_scheduled, true)
            })
            .unwrap_or(false);

        if schedule_flush {
            // The remaining files of this drop arrive as separate events in
            // the same event-loop turn; handle them all together.
            let ctx = self.ctx.clone();
            slint::Timer::single_shot(std::time::Duration::ZERO, move || {
                let dropped = ctx.with(|b, st| {
                    let rejected = std::mem::take(&mut st.drag.dropped_rejects);
                    st.drag.flush_scheduled = false;
                    if let Some(message) = file_types::rejection_message(&rejected) {
                        st.error = message;
                        sync_nav(b, st);
                    }
                    std::mem::take(&mut st.drag.dropped)
                });
                open_picked(&ctx, dropped.unwrap_or_default(), false);
            });
        }
    }
}

fn new_app(backend: Arc<dyn Backend>) -> Result<App, slint::PlatformError> {
    let window = AppWindow::new()?;
    let native = backend.capabilities().native_file_dialog;
    let config = AppConfig::default();

    let state = State {
        native,
        settings: SettingsState {
            draft: config.clone(),
            profile_index: 0,
            dirty: false,
            errors: String::new(),
        },
        config,
        docs: Vec::new(),
        active: None,
        next_id: 1,
        show_settings: false,
        // Web: the in-app browser *is* the "open" screen.
        show_browser: !native,
        loading: 0,
        browse_root: String::new(),
        browse_path: String::new(),
        browse_selected: Vec::new(),
        extractions: Vec::new(),
        pending_delete: Vec::new(),
        language_codes: Vec::new(),
        track_language_codes: Vec::new(),
        save_queue: VecDeque::new(),
        error: String::new(),
        drag: DragState::default(),
    };
    let ctx = Ctx {
        window: window.as_weak(),
        backend,
        state: Arc::new(Mutex::new(state)),
    };

    {
        let b = window.global::<Bridge>();
        b.set_native_dialogs(native);
        b.set_source_names(strings(QualitySource::ALL.iter().map(|s| s.label().to_string())));
        b.set_revision_names(strings(["None", "Proper", "Repack"].map(String::from)));
        b.set_s_colon_names(strings(COLON_OPTIONS.iter().map(|(_, l)| l.to_string())));
    }

    wire_navigation(&window, &ctx);
    wire_browser(&window, &ctx);
    wire_document(&window, &ctx);
    wire_tracks(&window, &ctx);
    wire_naming(&window, &ctx);
    wire_jobs(&window, &ctx);
    wire_settings(&window, &ctx);

    ctx.with(sync_all);
    load_config(&ctx);
    if !native {
        load_roots(&ctx);
    }

    Ok(App { window, ctx })
}

// ---------------------------------------------------------------------------
// Sync: state → Bridge
// ---------------------------------------------------------------------------

fn sync_all(b: &Bridge, st: &mut State) {
    sync_nav(b, st);
    sync_doc(b, st);
    sync_settings_form(b, st);
    sync_settings_status(b, st);
}

fn sync_nav(b: &Bridge, st: &State) {
    let tabs: Vec<DocTabData> = st
        .docs
        .iter()
        .map(|d| {
            let (busy, progress) = match d.job {
                JobState::Running { percent, .. } => (true, percent as i32),
                JobState::Queued => (true, 0),
                _ => (false, 0),
            };
            DocTabData {
                title: d.title().into(),
                changed: d.has_changes(),
                busy,
                progress,
                failed: matches!(d.job, JobState::Failed { .. }),
                done: matches!(d.job, JobState::Done { .. }),
                closable: !matches!(d.job, JobState::Running { .. }),
            }
        })
        .collect();
    set_rows(b.get_tabs(), tabs, |m| b.set_tabs(m));
    b.set_active_tab(st.active.map(|i| i as i32).unwrap_or(-1));
    b.set_show_settings(st.show_settings);
    b.set_show_browser(st.show_browser);
    b.set_loading(st.loading > 0);
    b.set_extracting(!st.extractions.is_empty());
    b.set_loading_text(loading_text(&st.extractions).into());
    b.set_error_message(st.error.clone().into());
    b.set_doc_count(st.docs.len() as i32);
    b.set_any_busy(st.docs.iter().any(|d| d.job.is_busy()));
    if let Some(doc) = st.active_doc() {
        sync_header(b, doc);
    }
}

fn loading_text(extractions: &[Extraction]) -> String {
    if extractions.is_empty() {
        return "Analyzing…".into();
    }
    let percent = extractions.iter().map(|e| e.percent as usize).sum::<usize>() / extractions.len();
    format!("Extracting… {percent}%")
}

fn sync_drop(b: &Bridge, st: &State) {
    let DragState { openable, rejected, .. } = st.drag;
    b.set_drop_state(match (openable, rejected) {
        (0, 0) => DropState::None,
        (0, _) => DropState::Reject,
        _ => DropState::Accept,
    });
    b.set_drop_count(openable as i32);
}

/// Title, file name, media facts and change count. Cheap, so it runs with
/// every nav sync — the facts follow which tracks are kept.
fn sync_header(b: &Bridge, doc: &Document) {
    b.set_doc_title(doc.display_title().into());
    let subtitle = match &doc.mux {
        Some(m) => format!("Muxing {} files into one", m.sources.len()),
        None => doc.source.display(),
    };
    b.set_doc_subtitle(subtitle.into());
    let badges: Vec<BadgeData> = doc
        .header_facts()
        .into_iter()
        .map(|fact| BadgeData { text: fact.text.into(), tone: fact_tone(fact.kind) })
        .collect();
    set_rows(b.get_doc_badges(), badges, |m| b.set_doc_badges(m));
    b.set_change_count(doc.change_count() as i32);
}

fn fact_tone(kind: FactKind) -> Tone {
    match kind {
        FactKind::Video => Tone::Video,
        FactKind::HighDynamicRange => Tone::Warning,
        FactKind::Audio => Tone::Audio,
        FactKind::Subtitle => Tone::Subtitle,
        FactKind::Detail => Tone::Neutral,
    }
}

/// Everything for the active document, including the text fields (only
/// called on tab switches / structural changes, never while the user types
/// into those fields).
fn sync_doc(b: &Bridge, st: &mut State) {
    let Some(doc) = st.active_doc().cloned() else {
        b.set_tracks(ModelRc::default());
        b.set_warnings(ModelRc::default());
        b.set_doc_mux(false);
        return;
    };

    let profile_names: Vec<String> = st.config.profiles.iter().map(|p| p.name.clone()).collect();
    b.set_profile_index(profile_names.iter().position(|n| *n == doc.profile).unwrap_or(0) as i32);
    b.set_profile_names(strings(profile_names));

    let mut codes = doc.language_options();
    let mut labels: Vec<String> = codes
        .iter()
        .map(|c| format!("{} ({c})", lang::display_name(c)))
        .collect();
    if doc.original_language.is_none() {
        codes.insert(0, String::new());
        labels.insert(0, "Not set".into());
    }
    let index = doc
        .original_language
        .as_ref()
        .and_then(|o| codes.iter().position(|c| c == o))
        .unwrap_or(0);
    b.set_language_labels(strings(labels));
    b.set_language_index(index as i32);
    st.language_codes = codes;

    let track_codes = doc.track_language_options();
    b.set_track_language_labels(strings(track_codes.iter().map(|c| format!("{} ({c})", lang::display_name(c)))));
    st.track_language_codes = track_codes;

    sync_tracks(b, &doc, true);
    sync_warnings(b, &doc);

    b.set_info_sections(strings(doc.analysis.sections.iter().map(|s| s.title.clone())));
    b.set_info_filter(doc.info_filter.clone().into());
    sync_info(b, &doc);

    sync_naming_form(b, &doc);
    sync_output(b, &doc, &st.config, true);
    sync_job(b, &doc);
    sync_mux(b, &doc);
}

/// The mux panel: the files, where the video comes from, and whether the
/// sources are deleted after saving.
fn sync_mux(b: &Bridge, doc: &Document) {
    let Some(mux) = &doc.mux else {
        b.set_doc_mux(false);
        return;
    };
    let names: Vec<String> = mux
        .sources
        .iter()
        .enumerate()
        .map(|(i, s)| format!("{} · {}", Mux::label(i), s.file_name()))
        .collect();
    let auto = match (mux.video_from, doc.video_input()) {
        (None, Some(input)) => format!("Auto: follows the default audio ({})", Mux::label(input)),
        _ => "Auto: follows the default audio".to_string(),
    };
    b.set_doc_mux(true);
    b.set_mux_video_options(strings(std::iter::once(auto).chain(names.iter().cloned())));
    b.set_mux_video_index(mux.video_from.map(|i| i as i32 + 1).unwrap_or(0));
    b.set_mux_sources(strings(names));
}

fn sync_warnings(b: &Bridge, doc: &Document) {
    b.set_warnings(strings(doc.visible_warnings()));
}

fn track_row(doc: &Document, i: usize, language_options: &[String]) -> TrackRowData {
    let row = &doc.rows[i];
    let analysis: &FileAnalysis = &doc.analysis;
    let media = analysis.media.track(row.edit.uid);
    let mkv_codec = analysis
        .probe
        .tracks
        .iter()
        .find(|t| t.uid == row.edit.uid)
        .map(|t| t.codec.clone())
        .unwrap_or_default();
    let (kind, codec, detail) = match row.edit.track_type {
        TrackType::Video => {
            let v = video_attrs(media, &mkv_codec);
            let mut parts = Vec::new();
            if let Some(m) = media {
                if let (Some(w), Some(h)) = (m.width, m.height) {
                    parts.push(format!("{w}×{h}"));
                }
            }
            parts.push(v.dynamic_range.label());
            if let Some(bits) = v.bit_depth {
                parts.push(format!("{bits}-bit"));
            }
            (TrackKind::Video, v.codec, parts.join(" · "))
        }
        TrackType::Audio => {
            let a = audio_attrs(media, &mkv_codec);
            let mut parts = Vec::new();
            if let Some(ch) = &a.channels {
                parts.push(ch.clone());
            }
            if a.atmos {
                parts.push("Atmos".into());
            }
            if let Some(rate) = media.and_then(|m| m.sampling_rate) {
                parts.push(format!("{:.1} kHz", rate as f64 / 1000.0));
            }
            (TrackKind::Audio, a.format, parts.join(" · "))
        }
        TrackType::Subtitles => {
            let detail = media
                .and_then(|m| m.element_count)
                .map(|n| format!("{n} events"))
                .unwrap_or_default();
            (TrackKind::Subtitle, mkv_codec.clone(), detail)
        }
    };
    let ordinal = doc.rows[..=i].iter().filter(|r| r.edit.track_type == row.edit.track_type).count();
    let language_name = row
        .edit
        .language
        .as_deref()
        .filter(|l| !lang::is_undetermined(l))
        .map(lang::display_name)
        .unwrap_or_default();
    let f = row.edit.flags;
    TrackRowData {
        keep: row.keep,
        kind,
        source: doc.input_of(i).map(Mux::label).unwrap_or_default().into(),
        ordinal: ordinal as i32,
        language_name: language_name.into(),
        codec: codec.into(),
        detail: detail.into(),
        name: row.edit.name.clone().unwrap_or_default().into(),
        language_index: doc.track_language_index(i, language_options) as i32,
        is_default: f.default,
        is_forced: f.forced,
        is_original: f.original,
        is_hi: f.hearing_impaired,
        is_vi: f.visual_impaired,
        is_commentary: f.commentary,
        can_up: i > 0 && doc.can_move(i, i - 1),
        can_down: doc.can_move(i, i + 1),
    }
}

/// `rebuild` replaces the model (tab switch, reorder, profile apply).
/// Otherwise rows are updated in place so the list doesn't lose its scroll
/// position or the focused editor.
fn sync_tracks(b: &Bridge, doc: &Document, rebuild: bool) {
    let language_options = doc.track_language_options();
    let rows: Vec<TrackRowData> = (0..doc.rows.len()).map(|i| track_row(doc, i, &language_options)).collect();
    if rebuild {
        b.set_tracks(ModelRc::new(VecModel::from(rows)));
    } else {
        set_rows(b.get_tracks(), rows, |m| b.set_tracks(m));
    }
}

fn sync_info(b: &Bridge, doc: &Document) {
    b.set_info_section_index(doc.info_section as i32);
    let rows: Vec<InfoRowData> = doc
        .info_rows()
        .into_iter()
        .map(|(key, value)| InfoRowData { key: key.into(), value: value.into() })
        .collect();
    b.set_info_rows(ModelRc::new(VecModel::from(rows)));
}

fn episodes_to_text(episodes: &[u32]) -> String {
    let consecutive = episodes.windows(2).all(|w| w[1] == w[0] + 1);
    match episodes {
        [] => String::new(),
        [one] => one.to_string(),
        [first, .., last] if consecutive => format!("{first}-{last}"),
        many => many.iter().map(u32::to_string).collect::<Vec<_>>().join(","),
    }
}

fn episodes_from_text(text: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().trim_start_matches(['E', 'e']).parse::<u32>()) {
                    if a <= b && b - a < 100 {
                        out.extend(a..=b);
                    }
                }
            }
            None => out.extend(part.parse::<u32>().ok()),
        }
    }
    out
}

fn sync_naming_form(b: &Bridge, doc: &Document) {
    let m = &doc.metadata;
    b.set_kind_index(if m.kind == MediaKind::Episode { 1 } else { 0 });
    b.set_meta_title(m.title.clone().into());
    b.set_meta_year(m.year.map(|y| y.to_string()).unwrap_or_default().into());
    b.set_meta_tmdb(m.tmdb_id.clone().into());
    b.set_meta_imdb(m.imdb_id.clone().into());
    b.set_meta_tvdb(m.tvdb_id.clone().into());
    b.set_meta_edition(m.edition.clone().into());
    b.set_meta_custom_formats(m.custom_formats.clone().into());
    b.set_meta_group(m.release_group.clone().into());
    b.set_meta_season(m.season.map(|s| s.to_string()).unwrap_or_default().into());
    b.set_meta_episodes(episodes_to_text(&m.episodes).into());
    b.set_meta_episode_title(m.episode_title.clone().into());
    b.set_source_index(QualitySource::ALL.iter().position(|s| *s == m.source).unwrap_or(0) as i32);
    b.set_revision_index(REVISIONS.iter().position(|r| *r == m.revision).unwrap_or(0) as i32);
}

fn read_naming_form(b: &Bridge, doc: &mut Document) {
    let m = &mut doc.metadata;
    m.kind = if b.get_kind_index() == 1 { MediaKind::Episode } else { MediaKind::Movie };
    m.title = b.get_meta_title().trim().to_string();
    m.year = b.get_meta_year().trim().parse().ok();
    m.tmdb_id = b.get_meta_tmdb().trim().to_string();
    m.imdb_id = b.get_meta_imdb().trim().to_string();
    m.tvdb_id = b.get_meta_tvdb().trim().to_string();
    m.edition = b.get_meta_edition().trim().to_string();
    m.custom_formats = b.get_meta_custom_formats().trim().to_string();
    m.release_group = b.get_meta_group().trim().to_string();
    m.season = b.get_meta_season().trim().parse().ok();
    m.episodes = episodes_from_text(&b.get_meta_episodes());
    m.episode_title = b.get_meta_episode_title().trim().to_string();
    m.source = QualitySource::ALL
        .get(b.get_source_index().max(0) as usize)
        .copied()
        .unwrap_or_default();
    m.revision = REVISIONS.get(b.get_revision_index().max(0) as usize).copied().unwrap_or_default();
}

/// `set_text` is false while the user is typing in the output field.
fn sync_output(b: &Bridge, doc: &Document, config: &AppConfig, set_text: bool) {
    let (auto, unknown) = doc.auto_output_name(config);
    b.set_preview_name(auto.into());
    b.set_preview_problem(if unknown.is_empty() {
        SharedString::default()
    } else {
        format!("Unknown tokens in the naming format: {}", unknown.join(", ")).into()
    });
    if set_text {
        b.set_output_name(doc.output_name.clone().into());
    }
    b.set_output_auto(!doc.output_overridden);
}

fn sync_job(b: &Bridge, doc: &Document) {
    let (busy, progress, status) = match &doc.job {
        JobState::Idle => (false, 0, String::new()),
        JobState::Queued => (true, 0, "Queued…".to_string()),
        JobState::Running { percent, .. } => (true, *percent as i32, format!("Saving… {percent}%")),
        JobState::Done { output, note } if note.is_empty() => (false, 100, format!("Saved to {output}")),
        // The note first: a long output path is elided.
        JobState::Done { output, note } => (false, 100, format!("{note} · saved to {output}")),
        JobState::Failed { message } => (false, 0, format!("Save failed: {message}")),
    };
    b.set_busy(busy);
    b.set_progress(progress);
    b.set_status_message(status.into());
    b.set_delete_sources(doc.delete_sources);
    b.set_sources_archived(doc.sources_archived());
    b.set_sources_deleted(doc.sources_deleted);
}

/// After any edit: a finished/failed job no longer describes the document.
fn touch(doc: &mut Document) {
    if matches!(doc.job, JobState::Done { .. } | JobState::Failed { .. }) {
        doc.job = JobState::Idle;
    }
}

// ---------------------------------------------------------------------------
// Navigation, opening and closing files
// ---------------------------------------------------------------------------

fn load_config(ctx: &Ctx) {
    let ctx2 = ctx.clone();
    ctx.backend.load_config(Box::new(move |result| {
        ctx2.with(|b, st| {
            match result {
                Ok(config) => {
                    st.settings.draft = config.clone();
                    st.settings.profile_index = 0;
                    st.settings.dirty = false;
                    for doc in &mut st.docs {
                        doc.refresh_output_name(&config);
                    }
                    st.config = config;
                }
                Err(e) => st.error = format!("Could not load settings (using defaults): {}", e.message),
            }
            sync_all(b, st);
        });
    }));
}

fn show_error(ctx: &Ctx, message: String) {
    ctx.with(|b, st| {
        st.error = message;
        sync_nav(b, st);
    });
}

fn open_source(ctx: &Ctx, source: SourceRef) {
    let already_open = ctx.with(|b, st| {
        if let Some(i) = st.docs.iter().position(|d| d.mux.is_none() && d.source == source) {
            st.active = Some(i);
            st.show_browser = false;
            st.show_settings = false;
            sync_all(b, st);
            return true;
        }
        false
    });
    if already_open != Some(false) {
        return;
    }

    analyze_all(ctx, vec![source.clone()], Box::new(move |ctx, result| {
        add_doc(ctx, vec![source.clone()], result, |id, mut analyses, config| {
            Document::open(id, source, analyses.remove(0), config)
        });
    }));
}

/// Opens `sources` as one mux tab once all are analyzed. If any can't be,
/// nothing opens.
fn open_mux(ctx: &Ctx, sources: Vec<SourceRef>) {
    analyze_all(ctx, sources.clone(), Box::new(move |ctx, result| {
        add_doc(ctx, sources.clone(), result, |id, analyses, config| {
            Document::open_mux(id, sources, analyses, config)
        });
    }));
}

/// The analyses, or an error message; `Err(None)` if the user cancelled.
type Analyses = Result<Vec<FileAnalysis>, Option<String>>;
type AnalysesDone = Box<dyn FnOnce(&Ctx, Analyses) + Send>;

/// Opens an analyzed document in a new, active tab, or reports the error.
fn add_doc(
    ctx: &Ctx,
    sources: Vec<SourceRef>,
    result: Analyses,
    open: impl FnOnce(u64, Vec<FileAnalysis>, &AppConfig) -> Document,
) {
    ctx.with(|b, st| {
        match result {
            Ok(analyses) => {
                let id = st.next_id;
                st.next_id += 1;
                st.docs.push(open(id, analyses, &st.config));
                st.active = Some(st.docs.len() - 1);
                st.show_browser = false;
                st.show_settings = false;
            }
            Err(Some(message)) => st.error = format!("Could not open {message}"),
            Err(None) => {}
        }
        sync_all(b, st);
    });
    // After a failure, what was extracted for it is of no use.
    release_unused(ctx, sources);
}

/// Analyzes `sources`, extracting the ones inside archives first, then calls
/// `done` with all analyses or the first failure.
fn analyze_all(ctx: &Ctx, sources: Vec<SourceRef>, done: AnalysesDone) {
    let n = sources.len();
    ctx.with(|b, st| {
        st.loading += n;
        sync_nav(b, st);
    });
    type Results = Vec<Option<Result<FileAnalysis, Option<String>>>>;
    let pending: Arc<Mutex<(Results, Option<AnalysesDone>)>> = Arc::new(Mutex::new((vec![None; n], Some(done))));
    for (i, source) in sources.into_iter().enumerate() {
        let c = ctx.clone();
        let pending = pending.clone();
        extract_and_analyze(ctx, source, Box::new(move |result| {
            c.with(|b, st| {
                st.loading = st.loading.saturating_sub(1);
                sync_nav(b, st);
            });
            let finished = {
                let mut pending = pending.lock().unwrap();
                pending.0[i] = Some(result);
                let complete = pending.0.iter().all(Option::is_some);
                complete.then(|| (std::mem::take(&mut pending.0), pending.1.take()))
            };
            if let Some((results, Some(done))) = finished {
                done(&c, results.into_iter().flatten().collect());
            }
        }));
    }
}

/// Analyzes one file. A file in an archive is extracted first, showing
/// progress and a way to cancel (`Err(None)`).
fn extract_and_analyze(
    ctx: &Ctx,
    source: SourceRef,
    done: Box<dyn FnOnce(Result<FileAnalysis, Option<String>>) + Send>,
) {
    let name = source.file_name().to_string();
    let analyze = {
        let source = source.clone();
        let name = name.clone();
        move |ctx: &Ctx, done: Box<dyn FnOnce(Result<FileAnalysis, Option<String>>) + Send>| {
            let done = move |r: Result<_, UiError>| done(r.map_err(|e| Some(format!("{name}: {}", e.message))));
            ctx.backend.analyze(source, Box::new(done));
        }
    };
    if !source.in_archive() {
        return analyze(ctx, done);
    }

    let id = ctx.with(|b, st| {
        let id = st.next_id;
        st.next_id += 1;
        st.extractions.push(Extraction { id, percent: 0, job: None, cancelled: false });
        sync_nav(b, st);
        id
    });
    let Some(id) = id else { return };
    // Takes the extraction off the list; true if the user cancelled it.
    let finish = move |ctx: &Ctx| {
        ctx.with(|b, st| {
            let cancelled = st.extractions.iter().any(|e| e.id == id && e.cancelled);
            st.extractions.retain(|e| e.id != id);
            sync_nav(b, st);
            cancelled
        })
        .unwrap_or(true)
    };
    let c = ctx.clone();
    ctx.backend.submit_extract(source, Box::new(move |result| {
        let job = match result {
            Ok(job) => job,
            Err(e) => {
                let cancelled = finish(&c);
                return done(Err((!cancelled).then(|| format!("{name}: {}", e.message))));
            }
        };
        let already_cancelled = c.with(|_, st| {
            let extraction = st.extractions.iter_mut().find(|e| e.id == id);
            extraction.is_some_and(|e| {
                e.job = Some(job.clone());
                e.cancelled
            })
        });
        let c_progress = c.clone();
        let on_progress: ProgressCallback = Box::new(move |p: JobProgress| {
            c_progress.with(|b, st| {
                if let Some(e) = st.extractions.iter_mut().find(|e| e.id == id) {
                    e.percent = p.percent;
                }
                sync_nav(b, st);
            });
        });
        let c_done = c.clone();
        c.backend.watch_job(job.clone(), on_progress, Box::new(move |result| {
            let cancelled = finish(&c_done);
            match result {
                _ if cancelled => done(Err(None)),
                Ok(_) => analyze(&c_done, done),
                Err(e) => done(Err(Some(format!("{name}: {}", e.message)))),
            }
        }));
        if already_cancelled == Some(true) {
            c.backend.cancel_job(job);
        }
    }));
}

/// Lets go of the extracted copies of `sources` that no open tab reads.
fn release_unused(ctx: &Ctx, sources: Vec<SourceRef>) {
    let unused: Vec<SourceRef> = ctx
        .with(|_, st| {
            let in_use = |s: &SourceRef| st.docs.iter().any(|d| d.sources().contains(&s));
            sources.into_iter().filter(|s| s.in_archive() && !in_use(s)).collect()
        })
        .unwrap_or_default();
    for source in unused {
        ctx.backend.release(source);
    }
}

/// Desktop: opens picked or dropped files, each in a tab or all as one mux.
/// An archive with a single MKV file stands for that file; for archives with
/// several, the browser opens to choose from them.
fn open_picked(ctx: &Ctx, sources: Vec<SourceRef>, mux: bool) {
    if !sources.is_empty() {
        expand_archives(ctx, sources.into(), Picked { mux, ..Picked::default() });
    }
}

#[derive(Default)]
struct Picked {
    mux: bool,
    files: Vec<SourceRef>,
    /// Archives (path, name) with several MKV files.
    packs: Vec<(String, String)>,
    problems: Vec<String>,
}

fn expand_archives(ctx: &Ctx, mut queue: VecDeque<SourceRef>, mut picked: Picked) {
    let Some(source) = queue.pop_front() else {
        return open_expanded(ctx, picked);
    };
    let path = match &source {
        SourceRef::LocalPath(path) if source.is_archive() => path.clone(),
        _ => {
            picked.files.push(source);
            return expand_archives(ctx, queue, picked);
        }
    };
    ctx.with(|b, st| {
        st.loading += 1;
        sync_nav(b, st);
    });
    let c = ctx.clone();
    ctx.backend.list_dir(path.clone(), String::new(), Box::new(move |result| {
        c.with(|b, st| {
            st.loading = st.loading.saturating_sub(1);
            sync_nav(b, st);
        });
        let name = source.file_name().to_string();
        match result {
            Ok(listing) => match listing.entries.as_slice() {
                [] => picked.problems.push(format!("There are no MKV files in “{name}”.")),
                [only] => picked.files.push(SourceRef::LocalPath(only.path.clone())),
                _ => picked.packs.push((path, name)),
            },
            Err(e) => picked.problems.push(format!("Could not open {name}: {}", e.message)),
        }
        expand_archives(&c, queue, picked);
    }));
}

fn open_expanded(ctx: &Ctx, picked: Picked) {
    let Picked { mux, files, packs, mut problems } = picked;
    if packs.is_empty() && mux && files.len() < 2 {
        problems.push("Choose two or more files to mux.".into());
    }
    if !problems.is_empty() {
        show_error(ctx, problems.join(" "));
    }
    if let Some((first, _)) = packs.first().cloned() {
        ctx.with(|b, st| {
            // Files picked along with the archives start out ticked.
            st.browse_selected = files;
            st.browse_root = first.clone();
            st.browse_path.clear();
            st.show_browser = true;
            st.show_settings = false;
            let roots: Vec<RootRow> =
                packs.into_iter().map(|(id, label)| RootRow { id: id.into(), label: label.into() }).collect();
            b.set_volume_roots(ModelRc::new(VecModel::from(roots)));
            b.set_browse_root(first.into());
            b.set_browse_entries(ModelRc::default());
            sync_all(b, st);
            sync_browse(b, st);
        });
        list_dir(ctx);
    } else if !mux {
        for source in files {
            open_source(ctx, source);
        }
    } else if files.len() >= 2 {
        open_mux(ctx, files);
    }
}

/// Reads the active document's files from disk again.
fn refresh_doc(ctx: &Ctx) {
    let doc = ctx.with(|_, st| {
        let doc = st.active_doc().filter(|d| !d.job.is_busy())?;
        Some((doc.id, doc.sources().into_iter().cloned().collect::<Vec<_>>()))
    });
    let Some(Some((id, sources))) = doc else { return };
    analyze_all(ctx, sources.clone(), Box::new(move |ctx, result| {
        ctx.with(|b, st| {
            let State { docs, config, error, .. } = &mut *st;
            match result {
                Ok(analyses) => {
                    // Unless it was closed, or a save started, meanwhile.
                    if let Some(doc) = docs.iter_mut().find(|d| d.id == id && !d.job.is_busy()) {
                        doc.refresh(analyses, config);
                    }
                }
                Err(Some(message)) => *error = format!("Could not refresh {message}"),
                Err(None) => {}
            }
            sync_all(b, st);
        });
        // The tab may have been closed meanwhile.
        release_unused(ctx, sources);
    }));
}

fn wire_navigation(window: &AppWindow, ctx: &Ctx) {
    let b = window.global::<Bridge>();

    let c = ctx.clone();
    b.on_select_tab(move |i| {
        c.with(|b, st| {
            if (i as usize) < st.docs.len() {
                st.active = Some(i as usize);
                st.show_settings = false;
                st.show_browser = false;
                sync_all(b, st);
            }
        });
    });

    let c = ctx.clone();
    b.on_close_tab(move |i| {
        let closed = c.with(|b, st| {
            let i = i as usize;
            // A tab waiting its turn in "Save all" can close; it leaves the
            // queue.
            if st.docs.get(i).is_none_or(|d| matches!(d.job, JobState::Running { .. })) {
                return Vec::new();
            }
            let sources = st.remove_doc(i);
            sync_all(b, st);
            sources
        });
        release_unused(&c, closed.unwrap_or_default());
    });

    let c = ctx.clone();
    b.on_open_requested(move || {
        if c.backend.capabilities().native_file_dialog {
            let c2 = c.clone();
            c.backend.pick_open_paths(Box::new(move |result| match result {
                Ok(sources) => open_picked(&c2, sources, false),
                Err(e) => show_error(&c2, e.message),
            }));
        } else {
            open_browser(&c);
        }
    });

    // Desktop: pick the files to mux. Web: files are ticked in the library.
    let c = ctx.clone();
    b.on_mux_requested(move || {
        if c.backend.capabilities().native_file_dialog {
            let c2 = c.clone();
            c.backend.pick_open_paths(Box::new(move |result| match result {
                Ok(sources) => open_picked(&c2, sources, true),
                Err(e) => show_error(&c2, e.message),
            }));
        } else {
            open_browser(&c);
        }
    });

    let c = ctx.clone();
    b.on_toggle_settings(move || {
        c.with(|b, st| {
            st.show_settings = !st.show_settings;
            if st.show_settings && !st.settings.dirty {
                st.settings.draft = st.config.clone();
                st.settings.profile_index = 0;
            }
            sync_all(b, st);
        });
    });

    let c = ctx.clone();
    b.on_cancel_extraction(move || {
        let jobs: Vec<JobId> = c
            .with(|_, st| {
                st.extractions
                    .iter_mut()
                    .filter_map(|e| {
                        e.cancelled = true;
                        e.job.clone()
                    })
                    .collect()
            })
            .unwrap_or_default();
        for job in jobs {
            c.backend.cancel_job(job);
        }
    });

    let c = ctx.clone();
    b.on_refresh_file(move || refresh_doc(&c));

    let c = ctx.clone();
    b.on_dismiss_error(move || {
        c.with(|b, st| {
            st.error.clear();
            sync_nav(b, st);
        });
    });
}

// ---------------------------------------------------------------------------
// Volume browser: the libraries on the web, picked archives on desktop
// ---------------------------------------------------------------------------

/// Shows the library browser with a fresh listing.
fn open_browser(ctx: &Ctx) {
    let needs_listing = ctx.with(|b, st| {
        st.show_browser = true;
        st.show_settings = false;
        sync_all(b, st);
        !st.browse_root.is_empty()
    });
    if needs_listing == Some(true) {
        list_dir(ctx);
    }
}

/// Ticks in the listed rows, the selection count and the delete prompt.
fn sync_browse(b: &Bridge, st: &State) {
    let root_id = b.get_browse_root().to_string();
    let model = b.get_browse_entries();
    for i in 0..model.row_count() {
        let Some(mut row) = model.row_data(i) else { continue };
        let source = st.browse_source(&root_id, &row.path);
        let selected = !row.is_dir && st.browse_selected.contains(&source);
        if row.selected != selected {
            row.selected = selected;
            model.set_row_data(i, row);
        }
    }
    b.set_browse_selected_count(st.browse_selected.len() as i32);
    let prompt = match st.pending_delete.as_slice() {
        [] => String::new(),
        [one] => format!("Delete \u{201c}{}\u{201d} permanently? This can't be undone.", one.file_name()),
        many => format!("Delete {} files permanently? This can't be undone.", many.len()),
    };
    b.set_delete_prompt(prompt.into());
}

type DeleteDone = Box<dyn FnOnce(&Ctx, usize, Vec<String>) + Send>;

/// Deletes `queue` one file at a time, then calls `done` with how many were
/// deleted and the failures. A deleted file leaves the browser selection and
/// closes the idle tabs that read it, except tab `keep`.
fn delete_files(ctx: &Ctx, mut queue: VecDeque<SourceRef>, keep: Option<u64>, deleted: usize, failures: Vec<String>, done: DeleteDone) {
    let Some(source) = queue.pop_front() else {
        if ctx.with(|_, st| !st.native) == Some(true) {
            list_dir(ctx);
        }
        return done(ctx, deleted, failures);
    };
    let c = ctx.clone();
    ctx.backend.delete_file(source.clone(), Box::new(move |result| {
        let mut failures = failures;
        let deleted = match result {
            Ok(()) => {
                let closed = c.with(|b, st| {
                    st.browse_selected.retain(|s| *s != source);
                    let mut closed = Vec::new();
                    while let Some(i) = st
                        .docs
                        .iter()
                        .position(|d| Some(d.id) != keep && !d.job.is_busy() && d.sources().contains(&&source))
                    {
                        closed.extend(st.remove_doc(i));
                    }
                    sync_all(b, st);
                    sync_browse(b, st);
                    closed
                });
                release_unused(&c, closed.unwrap_or_default());
                deleted + 1
            }
            Err(e) => {
                failures.push(format!("{}: {}", source.file_name(), e.message));
                deleted
            }
        };
        delete_files(&c, queue, keep, deleted, failures, done);
    }));
}

fn load_roots(ctx: &Ctx) {
    let c = ctx.clone();
    ctx.backend.list_roots(Box::new(move |result| {
        let first = c.with(|b, st| match result {
            Ok(roots) => {
                let rows: Vec<RootRow> =
                    roots.iter().map(|r| RootRow { id: r.id.clone().into(), label: r.label.clone().into() }).collect();
                b.set_volume_roots(ModelRc::new(VecModel::from(rows)));
                let first = roots.first().map(|r| r.id.clone());
                if let Some(first) = &first {
                    st.browse_root = first.clone();
                    st.browse_path.clear();
                    b.set_browse_root(first.clone().into());
                }
                first
            }
            Err(e) => {
                st.error = format!("Could not list libraries: {}", e.message);
                sync_nav(b, st);
                None
            }
        });
        if first.flatten().is_some() {
            list_dir(&c);
        }
    }));
}

fn list_dir(ctx: &Ctx) {
    let Some((root, path)) = ctx.with(|_, st| (st.browse_root.clone(), st.browse_path.clone())) else {
        return;
    };
    if root.is_empty() {
        return;
    }
    let c = ctx.clone();
    ctx.backend.list_dir(root.clone(), path.clone(), Box::new(move |result| {
        c.with(|b, st| match result {
            Ok(listing) => {
                let rows: Vec<DirRow> = listing
                    .entries
                    .iter()
                    .filter(|e| e.is_dir || e.is_archive || e.name.to_ascii_lowercase().ends_with(".mkv"))
                    .map(|e| DirRow {
                        name: e.name.clone().into(),
                        path: e.path.clone().into(),
                        is_dir: e.is_dir || e.is_archive,
                        is_archive: e.is_archive,
                        deletable: !e.is_dir && !e.is_archive && !st.browse_source(&root, &e.path).in_archive(),
                        selected: false,
                    })
                    .collect();
                b.set_browse_entries(ModelRc::new(VecModel::from(rows)));
                b.set_browse_root(root.into());
                b.set_browse_path(path.into());
                sync_browse(b, st);
            }
            Err(e) => {
                st.error = format!("Could not list folder: {}", e.message);
                sync_nav(b, st);
            }
        });
    }));
}

fn wire_browser(window: &AppWindow, ctx: &Ctx) {
    let b = window.global::<Bridge>();

    let c = ctx.clone();
    b.on_browse_root_selected(move |root| {
        c.with(|_, st| {
            st.browse_root = root.to_string();
            st.browse_path.clear();
        });
        list_dir(&c);
    });

    let c = ctx.clone();
    b.on_browse_entry_activated(move |path, is_dir| {
        if is_dir {
            c.with(|_, st| st.browse_path = path.to_string());
            list_dir(&c);
        } else if let Some(source) = c.with(|_, st| st.browse_source(&st.browse_root, &path)) {
            open_source(&c, source);
        }
    });

    let c = ctx.clone();
    b.on_browse_refresh(move || {
        // No library yet: listing them failed, so try that again.
        if c.with(|_, st| st.browse_root.is_empty()) == Some(true) {
            load_roots(&c);
        } else {
            list_dir(&c);
        }
    });

    let c = ctx.clone();
    b.on_browse_up(move || {
        c.with(|_, st| match st.browse_path.rfind('/') {
            Some(pos) => st.browse_path.truncate(pos),
            None => st.browse_path.clear(),
        });
        list_dir(&c);
    });

    let c = ctx.clone();
    b.on_browse_select(move |path, selected| {
        c.with(|b, st| {
            let source = st.browse_source(&b.get_browse_root(), &path);
            st.browse_selected.retain(|s| *s != source);
            if selected {
                st.browse_selected.push(source);
            }
            sync_browse(b, st);
        });
    });

    let c = ctx.clone();
    b.on_browse_clear_selection(move || {
        c.with(|b, st| {
            st.browse_selected.clear();
            sync_browse(b, st);
        });
    });

    let c = ctx.clone();
    b.on_browse_open_selected(move || {
        let sources = c.with(|b, st| {
            let sources = std::mem::take(&mut st.browse_selected);
            sync_browse(b, st);
            sources
        });
        for source in sources.unwrap_or_default() {
            open_source(&c, source);
        }
    });

    let c = ctx.clone();
    b.on_browse_mux_selected(move || {
        let sources = c.with(|b, st| {
            if st.browse_selected.len() < 2 {
                return None;
            }
            let sources = std::mem::take(&mut st.browse_selected);
            sync_browse(b, st);
            Some(sources)
        });
        if let Some(Some(sources)) = sources {
            open_mux(&c, sources);
        }
    });

    let c = ctx.clone();
    b.on_browse_delete(move |path| {
        c.with(|b, st| {
            st.pending_delete = vec![st.browse_source(&b.get_browse_root(), &path)];
            sync_browse(b, st);
        });
    });

    let c = ctx.clone();
    b.on_browse_delete_selected(move || {
        c.with(|b, st| {
            if st.browse_selected.iter().any(SourceRef::in_archive) {
                st.error = "Files inside an archive can't be deleted; untick them first.".into();
                return sync_nav(b, st);
            }
            st.pending_delete = st.browse_selected.clone();
            sync_browse(b, st);
        });
    });

    let c = ctx.clone();
    b.on_delete_cancelled(move || {
        c.with(|b, st| {
            st.pending_delete.clear();
            sync_browse(b, st);
        });
    });

    let c = ctx.clone();
    b.on_delete_confirmed(move || {
        let queue = c.with(|b, st| {
            let pending = std::mem::take(&mut st.pending_delete);
            sync_browse(b, st);
            if let Some(busy) = pending.iter().find(|s| st.busy_reading(s, None)) {
                st.error = format!("{} is being saved; delete it once that's done.", busy.file_name());
                sync_nav(b, st);
                return VecDeque::new();
            }
            pending.into()
        });
        let Some(queue) = queue.filter(|q| !q.is_empty()) else { return };
        delete_files(&c, queue, None, 0, Vec::new(), Box::new(|c, _, failures| {
            if !failures.is_empty() {
                show_error(c, format!("Could not delete {}", failures.join("; ")));
            }
        }));
    });

    let c = ctx.clone();
    b.on_browse_close(move || {
        c.with(|b, st| {
            if st.native || !st.docs.is_empty() {
                st.show_browser = false;
                sync_all(b, st);
            }
        });
    });
}

// ---------------------------------------------------------------------------
// Active document: profile, language, media info
// ---------------------------------------------------------------------------

/// Mutates the active document and re-syncs the parts that depend on it.
fn edit_doc(ctx: &Ctx, rebuild_tracks: bool, f: impl FnOnce(&mut Document, &AppConfig)) {
    ctx.with(|b, st| {
        let State { docs, config, active, .. } = &mut *st;
        let Some(doc) = active.and_then(|i| docs.get_mut(i)) else { return };
        f(doc, config);
        touch(doc);
        let doc = doc.clone();
        sync_tracks(b, &doc, rebuild_tracks);
        sync_warnings(b, &doc);
        sync_output(b, &doc, &st.config, true);
        sync_job(b, &doc);
        sync_mux(b, &doc);
        sync_nav(b, st);
        sync_settings_status(b, st);
    });
}

fn wire_document(window: &AppWindow, ctx: &Ctx) {
    let b = window.global::<Bridge>();

    let c = ctx.clone();
    b.on_profile_selected(move |i| {
        let name = c.with(|_, st| st.config.profiles.get(i as usize).map(|p| p.name.clone())).flatten();
        if let Some(name) = name {
            edit_doc(&c, true, |doc, config| {
                doc.profile = name;
                doc.apply_profile(config);
            });
        }
    });

    let c = ctx.clone();
    b.on_language_selected(move |i| {
        let code = c.with(|_, st| st.language_codes.get(i as usize).cloned()).flatten();
        if let Some(code) = code {
            edit_doc(&c, true, |doc, config| {
                doc.original_language = (!code.is_empty()).then_some(code);
                doc.apply_profile(config);
            });
            // The "Not set" entry disappears once a language is picked.
            c.with(sync_doc);
        }
    });

    let c = ctx.clone();
    b.on_apply_profile(move || edit_doc(&c, true, |doc, config| doc.apply_profile(config)));

    let c = ctx.clone();
    b.on_reset_tracks(move || edit_doc(&c, true, |doc, config| doc.reset(config)));

    let c = ctx.clone();
    b.on_apply_all(move || {
        c.with(|b, st| {
            let State { docs, config, .. } = &mut *st;
            for doc in docs.iter_mut().filter(|d| !d.job.is_busy()) {
                doc.apply_profile(config);
                touch(doc);
            }
            sync_all(b, st);
        });
    });

    let c = ctx.clone();
    b.on_mux_video_selected(move |i| {
        let input = (i > 0).then(|| i as usize - 1);
        edit_doc(&c, false, |doc, config| doc.set_video_from(input, config));
    });

    let c = ctx.clone();
    b.on_dismiss_warning(move |i| {
        c.with(|b, st| {
            if let Some(doc) = st.active.and_then(|a| st.docs.get_mut(a)) {
                doc.dismiss_warning(usize::try_from(i).ok());
                let doc = doc.clone();
                sync_warnings(b, &doc);
            }
        });
    });

    let c = ctx.clone();
    b.on_delete_sources_toggled(move |delete| {
        c.with(|b, st| {
            if let Some(doc) = st.active.and_then(|i| st.docs.get_mut(i)) {
                doc.delete_sources = delete;
            }
            if let Some(doc) = st.active_doc() {
                sync_job(b, doc);
            }
        });
    });

    let c = ctx.clone();
    b.on_info_section_selected(move |i| {
        c.with(|b, st| {
            if let Some(doc) = st.active.and_then(|a| st.docs.get_mut(a)) {
                doc.info_section = i.max(0) as usize;
                doc.info_filter.clear();
                let doc = doc.clone();
                b.set_info_filter(SharedString::default());
                sync_info(b, &doc);
            }
        });
    });

    let c = ctx.clone();
    b.on_info_filter_edited(move |text| {
        c.with(|b, st| {
            if let Some(doc) = st.active.and_then(|a| st.docs.get_mut(a)) {
                doc.info_filter = text.to_string();
                let doc = doc.clone();
                sync_info(b, &doc);
            }
        });
    });
}

fn wire_tracks(window: &AppWindow, ctx: &Ctx) {
    let b = window.global::<Bridge>();

    let c = ctx.clone();
    b.on_move_track(move |from, to| {
        edit_doc(&c, true, |doc, config| doc.move_row(from as usize, to as usize, config));
    });

    let c = ctx.clone();
    b.on_set_keep(move |row, keep| {
        edit_doc(&c, false, |doc, config| doc.set_keep(row as usize, keep, config));
    });

    // Text edits: update state and the dependent bits (tab dot, output
    // name) but never rebuild the row being typed into.
    let c = ctx.clone();
    b.on_rename_track(move |row, text| {
        c.with_doc(|doc, _| {
            doc.set_name(row as usize, &text);
            touch(doc);
        });
        c.with(|b, st| sync_nav(b, st));
    });

    let c = ctx.clone();
    b.on_set_language(move |row, index| {
        let Some(Some(code)) = c.with(|_, st| st.track_language_codes.get(index.max(0) as usize).cloned()) else {
            return;
        };
        c.with_doc(|doc, config| {
            doc.set_language(row as usize, &code, config);
            touch(doc);
        });
        c.with(|b, st| {
            if let Some(doc) = st.active_doc().cloned() {
                // An auto-generated name may follow the language. Rows are
                // updated in place, so the list keeps its scroll position.
                sync_tracks(b, &doc, false);
                sync_output(b, &doc, &st.config, true);
            }
            sync_nav(b, st);
        });
    });

    let c = ctx.clone();
    b.on_set_flag(move |row, flag, value| {
        let flag = match flag.as_str() {
            "default" => Flag::Default,
            "forced" => Flag::Forced,
            "original" => Flag::Original,
            "hi" => Flag::HearingImpaired,
            "vi" => Flag::VisualImpaired,
            "commentary" => Flag::Commentary,
            _ => return,
        };
        edit_doc(&c, false, |doc, config| doc.set_flag(row as usize, flag, value, config));
    });
}

fn wire_naming(window: &AppWindow, ctx: &Ctx) {
    let b = window.global::<Bridge>();

    let c = ctx.clone();
    b.on_naming_edited(move || {
        c.with(|b, st| {
            let State { docs, config, active, .. } = &mut *st;
            let Some(doc) = active.and_then(|i| docs.get_mut(i)) else { return };
            read_naming_form(b, doc);
            doc.refresh_output_name(config);
            touch(doc);
            let doc = doc.clone();
            sync_output(b, &doc, &st.config, true);
            sync_nav(b, st);
            sync_settings_status(b, st);
        });
    });

    let c = ctx.clone();
    b.on_output_edited(move |text| {
        c.with(|b, st| {
            let State { docs, config, active, .. } = &mut *st;
            let Some(doc) = active.and_then(|i| docs.get_mut(i)) else { return };
            doc.output_name = text.to_string();
            doc.output_overridden = true;
            let doc = doc.clone();
            sync_output(b, &doc, config, false);
        });
    });

    let c = ctx.clone();
    b.on_output_reset(move || {
        c.with(|b, st| {
            let State { docs, config, active, .. } = &mut *st;
            let Some(doc) = active.and_then(|i| docs.get_mut(i)) else { return };
            doc.output_overridden = false;
            doc.refresh_output_name(config);
            let doc = doc.clone();
            sync_output(b, &doc, config, true);
        });
    });
}

// ---------------------------------------------------------------------------
// Saving (single + "Save all" queue)
// ---------------------------------------------------------------------------

/// Updates one document (by id) and re-syncs the tab strip, plus the job
/// panel if it's the active one.
fn update_doc(ctx: &Ctx, id: u64, f: impl FnOnce(&mut Document)) {
    ctx.with(|b, st| {
        let Some(i) = st.doc_index(id) else { return };
        f(&mut st.docs[i]);
        if st.active == Some(i) {
            let doc = st.docs[i].clone();
            sync_job(b, &doc);
        }
        sync_nav(b, st);
    });
}

/// What a save submits: one file's edit or a mux.
enum JobInput {
    Edit { source: SourceRef, order: Vec<u64>, edits: Vec<TrackEdit>, remove_attachments: Vec<AttachmentInfo> },
    Mux { inputs: Vec<(SourceRef, Vec<AttachmentInfo>)>, tracks: Vec<MuxTrack> },
}

fn start_job(ctx: &Ctx, id: u64, output: SourceRef) {
    let job_input = ctx.with(|b, st| {
        let i = st.doc_index(id)?;
        let doc = &mut st.docs[i];
        let input = match &doc.mux {
            Some(_) => {
                let Some((inputs, tracks)) = doc.mux_job() else {
                    doc.job = JobState::Failed { message: "Keep at least one track.".into() };
                    return None;
                };
                JobInput::Mux { inputs, tracks }
            }
            None => {
                let kept = doc.kept();
                JobInput::Edit {
                    source: doc.source.clone(),
                    order: kept.iter().map(|e| e.id).collect(),
                    edits: kept,
                    remove_attachments: doc.removed_attachments(),
                }
            }
        };
        let is_mux = doc.mux.is_some();
        let delete_after = doc.sources_to_delete(&output);
        doc.job = JobState::Running { job: None, percent: 0 };
        if st.active == Some(i) {
            let doc = doc.clone();
            sync_job(b, &doc);
        }
        sync_nav(b, st);
        Some((input, delete_after, is_mux))
    });
    let Some(Some((input, delete_after, is_mux))) = job_input else {
        update_doc(ctx, id, |_| {});
        run_next_in_queue(ctx);
        return;
    };

    let c = ctx.clone();
    let output_label = match &output {
        SourceRef::LocalPath(p) => p.clone(),
        SourceRef::ServerPath { path, .. } => format!("output:/{path}"),
    };
    let on_submitted: UiCallback<JobId> = Box::new(move |result| match result {
        Ok(job_id) => {
            update_doc(&c, id, |doc| doc.job = JobState::Running { job: Some(job_id.clone()), percent: 0 });

            let c_progress = c.clone();
            let on_progress: ProgressCallback = Box::new(move |p: JobProgress| {
                update_doc(&c_progress, id, |doc| {
                    if let JobState::Running { percent, .. } = &mut doc.job {
                        *percent = p.percent;
                    }
                });
            });
            let c_done = c.clone();
            let on_done: UiCallback<JobOutcome> = Box::new(move |result| {
                // An in-place edit's output is its source: deleting the
                // source would delete the result.
                let delete = matches!(&result, Ok(outcome) if !outcome.in_place) && !delete_after.is_empty();
                update_doc(&c_done, id, |doc| {
                    doc.job = match result {
                        Ok(_) => JobState::Done { output: output_label, note: String::new() },
                        Err(e) => JobState::Failed { message: e.message },
                    };
                });
                if delete {
                    delete_saved_sources(&c_done, id, delete_after, is_mux);
                }
                run_next_in_queue(&c_done);
            });
            c.backend.watch_job(job_id, on_progress, on_done);
        }
        Err(e) => {
            update_doc(&c, id, |doc| doc.job = JobState::Failed { message: e.message });
            run_next_in_queue(&c);
        }
    });
    match input {
        JobInput::Edit { source, order, edits, remove_attachments } => {
            ctx.backend.submit_job(source, output, order, edits, remove_attachments, on_submitted)
        }
        JobInput::Mux { inputs, tracks, .. } => ctx.backend.submit_mux(inputs, output, tracks, on_submitted),
    }
}

/// After a save: deletes the file(s) the output was made from, except any
/// another tab is still saving, and notes the result on the tab, which can't
/// be saved again once its sources are gone.
fn delete_saved_sources(ctx: &Ctx, id: u64, sources: Vec<SourceRef>, is_mux: bool) {
    let total = sources.len();
    let queue: VecDeque<SourceRef> = ctx
        .with(|_, st| sources.into_iter().filter(|s| !st.busy_reading(s, Some(id))).collect())
        .unwrap_or_default();
    let skipped = total - queue.len();
    delete_files(ctx, queue, Some(id), 0, Vec::new(), Box::new(move |c, deleted, failures| {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let note = if !is_mux {
            if deleted > 0 { "Deleted the original".to_string() } else { "Kept the original".to_string() }
        } else {
            let mut note = format!("Deleted {deleted} source file{}", plural(deleted));
            let kept = skipped + failures.len();
            if kept > 0 {
                note.push_str(&format!(", kept {kept}"));
            }
            note
        };
        update_doc(c, id, |doc| {
            if deleted > 0 {
                doc.sources_deleted = true;
            }
            if let JobState::Done { note: n, .. } = &mut doc.job {
                *n = note;
            }
        });
        if skipped > 0 {
            show_error(c, format!("Kept {skipped} source file{} that another tab is saving.", plural(skipped)));
        }
        if !failures.is_empty() {
            show_error(c, format!("Could not delete {}", failures.join("; ")));
        }
    }));
}

fn run_next_in_queue(ctx: &Ctx) {
    let next = ctx.with(|_, st| {
        // Only one queued job at a time; skip if one is still running.
        let running = st.docs.iter().any(|d| matches!(d.job, JobState::Running { .. }));
        if running {
            None
        } else {
            st.save_queue.pop_front()
        }
    });
    if let Some(Some((id, output))) = next {
        start_job(ctx, id, output);
    }
}

fn wire_jobs(window: &AppWindow, ctx: &Ctx) {
    let b = window.global::<Bridge>();

    let c = ctx.clone();
    b.on_save(move || {
        let prepared = c.with(|b, st| {
            let doc = st.active_doc()?.clone();
            if let Err(message) = doc.validate_for_save() {
                st.error = message;
                sync_nav(b, st);
                return None;
            }
            Some(doc)
        });
        let Some(Some(doc)) = prepared else { return };

        if c.backend.capabilities().native_file_dialog {
            let c2 = c.clone();
            let id = doc.id;
            c.backend.pick_save_path(&doc.source, doc.output_name.clone(), Box::new(move |result| match result {
                Ok(Some(output)) => start_job(&c2, id, output),
                Ok(None) => {}
                Err(e) => show_error(&c2, e.message),
            }));
        } else {
            let output = c.backend.output_in(None, &doc.output_name);
            start_job(&c, doc.id, output);
        }
    });

    let c = ctx.clone();
    b.on_save_all(move || {
        let enqueue = move |c: &Ctx, dir: Option<String>| {
            c.with(|b, st| {
                let mut problems = Vec::new();
                for doc in &mut st.docs {
                    if doc.job.is_busy() {
                        continue;
                    }
                    match doc.validate_for_save() {
                        Ok(()) => {
                            let output = c.backend.output_in(dir.as_deref(), &doc.output_name);
                            doc.job = JobState::Queued;
                            st.save_queue.push_back((doc.id, output));
                        }
                        Err(e) => problems.push(format!("{}: {e}", doc.title())),
                    }
                }
                if !problems.is_empty() {
                    st.error = format!("Skipped: {}", problems.join("; "));
                }
                sync_all(b, st);
            });
            run_next_in_queue(c);
        };

        if c.backend.capabilities().native_file_dialog {
            let c2 = c.clone();
            c.backend.pick_output_dir(Box::new(move |result| match result {
                Ok(Some(dir)) => enqueue(&c2, Some(dir)),
                Ok(None) => {}
                Err(e) => show_error(&c2, e.message),
            }));
        } else {
            enqueue(&c, None);
        }
    });

    let c = ctx.clone();
    b.on_cancel(move || {
        let job = c.with(|b, st| {
            let i = st.active?;
            let id = st.docs[i].id;
            match &st.docs[i].job {
                JobState::Running { job, .. } => job.clone(),
                JobState::Queued => {
                    st.save_queue.retain(|(qid, _)| *qid != id);
                    st.docs[i].job = JobState::Idle;
                    let doc = st.docs[i].clone();
                    sync_job(b, &doc);
                    sync_nav(b, st);
                    None
                }
                _ => None,
            }
        });
        if let Some(Some(job)) = job {
            c.backend.cancel_job(job);
        }
    });
}

// ---------------------------------------------------------------------------
// Settings tab
// ---------------------------------------------------------------------------

fn sync_settings_form(b: &Bridge, st: &State) {
    let s = &st.settings;
    b.set_s_profile_names(strings(s.draft.profiles.iter().map(|p| p.name.clone())));
    b.set_s_profile_index(s.profile_index as i32);
    if let Some(profile) = s.draft.profiles.get(s.profile_index) {
        let f = settings::profile_to_form(profile);
        b.set_s_name(f.name.into());
        b.set_s_video_format(f.video_format.into());
        b.set_s_audio_format(f.audio_format.into());
        b.set_s_audio_rules(f.audio_rules.into());
        b.set_s_keep_commentary(f.keep_commentary);
        b.set_s_keep_descriptions(f.keep_descriptions);
        b.set_s_sub_languages(f.subtitle_languages.into());
        b.set_s_sub_format(f.subtitle_format.into());
        b.set_s_sub_order(f.subtitle_order.into());
        b.set_s_default_forced(f.default_forced_when_foreign);
        b.set_s_detect_forced(f.detect_forced_by_element_count);
    }
    let n = settings::naming_to_form(&s.draft.naming);
    b.set_s_movie_format(n.movie_format.into());
    b.set_s_episode_format(n.episode_format.into());
    b.set_s_colon_index(n.colon_index as i32);
    b.set_s_custom_formats(n.custom_formats.into());
    b.set_s_streaming_services(n.streaming_services.into());
}

fn sync_settings_status(b: &Bridge, st: &State) {
    let s = &st.settings;
    b.set_s_errors(s.errors.clone().into());
    b.set_s_dirty(s.dirty);
    let preview = st
        .active_doc()
        .map(|doc| settings::preview(doc, &s.draft, s.profile_index))
        .unwrap_or_default();
    b.set_s_preview(preview.into());
}

/// Reads the Settings form into the draft config. Parse errors keep the
/// previous draft values and are reported instead.
fn read_settings_form(b: &Bridge, st: &mut State) {
    let s = &mut st.settings;
    let mut problems = Vec::new();

    let form = ProfileForm {
        name: b.get_s_name().to_string(),
        video_format: b.get_s_video_format().to_string(),
        audio_format: b.get_s_audio_format().to_string(),
        audio_rules: b.get_s_audio_rules().to_string(),
        keep_commentary: b.get_s_keep_commentary(),
        keep_descriptions: b.get_s_keep_descriptions(),
        subtitle_languages: b.get_s_sub_languages().to_string(),
        subtitle_format: b.get_s_sub_format().to_string(),
        subtitle_order: b.get_s_sub_order().to_string(),
        default_forced_when_foreign: b.get_s_default_forced(),
        detect_forced_by_element_count: b.get_s_detect_forced(),
    };
    if let Some(base) = s.draft.profiles.get(s.profile_index).cloned() {
        match settings::form_to_profile(&form, &base) {
            Ok(p) => s.draft.profiles[s.profile_index] = p,
            Err(e) => problems.push(e),
        }
    }
    let naming = NamingForm {
        movie_format: b.get_s_movie_format().to_string(),
        episode_format: b.get_s_episode_format().to_string(),
        colon_index: b.get_s_colon_index().max(0) as usize,
        custom_formats: b.get_s_custom_formats().to_string(),
        streaming_services: b.get_s_streaming_services().to_string(),
    };
    match settings::form_to_naming(&naming) {
        Ok(n) => s.draft.naming = n,
        Err(e) => problems.push(e),
    }
    if problems.is_empty() {
        if let Err(e) = s.draft.validate() {
            problems.push(e.to_string());
        }
    }
    s.errors = problems.join("\n");
}

fn wire_settings(window: &AppWindow, ctx: &Ctx) {
    let b = window.global::<Bridge>();

    let c = ctx.clone();
    b.on_s_edited(move || {
        c.with(|b, st| {
            read_settings_form(b, st);
            st.settings.dirty = true;
            // The profile name may have changed.
            b.set_s_profile_names(strings(st.settings.draft.profiles.iter().map(|p| p.name.clone())));
            b.set_s_profile_index(st.settings.profile_index as i32);
            sync_settings_status(b, st);
        });
    });

    let c = ctx.clone();
    b.on_s_profile_selected(move |i| {
        c.with(|b, st| {
            read_settings_form(b, st);
            st.settings.profile_index = (i.max(0) as usize).min(st.settings.draft.profiles.len().saturating_sub(1));
            sync_settings_form(b, st);
            sync_settings_status(b, st);
        });
    });

    let c = ctx.clone();
    b.on_s_add_profile(move || {
        c.with(|b, st| {
            read_settings_form(b, st);
            let s = &mut st.settings;
            if let Some(base) = s.draft.profiles.get(s.profile_index).cloned() {
                let mut copy = base.clone();
                let mut n = 2;
                copy.name = format!("{} copy", base.name);
                while s.draft.profiles.iter().any(|p| p.name == copy.name) {
                    copy.name = format!("{} copy {n}", base.name);
                    n += 1;
                }
                s.draft.profiles.push(copy);
                s.profile_index = s.draft.profiles.len() - 1;
                s.dirty = true;
            }
            sync_settings_form(b, st);
            sync_settings_status(b, st);
        });
    });

    let c = ctx.clone();
    b.on_s_delete_profile(move || {
        c.with(|b, st| {
            let s = &mut st.settings;
            if s.draft.profiles.len() > 1 {
                s.draft.profiles.remove(s.profile_index);
                s.profile_index = 0;
                s.dirty = true;
                s.errors = s.draft.validate().err().map(|e| e.to_string()).unwrap_or_default();
            }
            sync_settings_form(b, st);
            sync_settings_status(b, st);
        });
    });

    let c = ctx.clone();
    b.on_s_revert(move || {
        c.with(|b, st| {
            st.settings.draft = st.config.clone();
            st.settings.profile_index = 0;
            st.settings.dirty = false;
            st.settings.errors.clear();
            sync_settings_form(b, st);
            sync_settings_status(b, st);
        });
    });

    let c = ctx.clone();
    b.on_s_reset_defaults(move || {
        c.with(|b, st| {
            st.settings.draft = AppConfig::default();
            st.settings.profile_index = 0;
            st.settings.dirty = true;
            st.settings.errors.clear();
            sync_settings_form(b, st);
            sync_settings_status(b, st);
        });
    });

    let c = ctx.clone();
    b.on_s_save(move || {
        let draft = c.with(|b, st| {
            read_settings_form(b, st);
            sync_settings_status(b, st);
            st.settings.errors.is_empty().then(|| st.settings.draft.clone())
        });
        let Some(Some(draft)) = draft else { return };

        let c2 = c.clone();
        let saved = draft.clone();
        c.backend.save_config(draft, Box::new(move |result| {
            c2.with(|b, st| {
                match result {
                    Ok(()) => {
                        st.config = saved;
                        st.settings.dirty = false;
                        let State { docs, config, .. } = &mut *st;
                        for doc in docs.iter_mut() {
                            if config.profile(&doc.profile).is_none() {
                                doc.profile = config.profiles.first().map(|p| p.name.clone()).unwrap_or_default();
                            }
                            doc.refresh_output_name(config);
                        }
                    }
                    Err(e) => st.settings.errors = format!("Could not save settings: {}", e.message),
                }
                sync_all(b, st);
            });
        }));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_text_round_trips() {
        assert_eq!(episodes_from_text("2"), [2]);
        assert_eq!(episodes_from_text("2-4"), [2, 3, 4]);
        assert_eq!(episodes_from_text("2-E3"), [2, 3]);
        assert_eq!(episodes_from_text("1, 5"), [1, 5]);
        assert_eq!(episodes_from_text("x"), Vec::<u32>::new());
        assert_eq!(episodes_to_text(&[2, 3, 4]), "2-4");
        assert_eq!(episodes_to_text(&[1, 5]), "1,5");
    }

    #[test]
    fn rows_update_without_replacing_the_model() {
        let model = ModelRc::new(VecModel::from(vec![1, 2, 3]));
        let replaced = |_| panic!("a new model would drop clicks in progress");
        set_rows(model.clone(), vec![1, 5], replaced);
        assert_eq!(model.iter().collect::<Vec<_>>(), [1, 5]);
        set_rows(model.clone(), vec![1, 5, 6], replaced);
        assert_eq!(model.iter().collect::<Vec<_>>(), [1, 5, 6]);

        // The initial, empty property value isn't a VecModel.
        let mut new = None;
        set_rows(ModelRc::<i32>::default(), vec![7], |m| new = Some(m));
        assert_eq!(new.unwrap().iter().collect::<Vec<_>>(), [7]);
    }
}
