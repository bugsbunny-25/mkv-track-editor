use crate::error::AppError;
use crate::jobs::JobEntry;
use crate::AppState;
use axum::extract::{Path, Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::Json;
use futures_util::stream::{self, Stream, StreamExt};
use mkv_core::{config_store, SourceFile};
use mkv_profiles::AppConfig;
use mkv_types::{
    archive_member_path, split_archive_path, ApiError, AttachmentInfo, DirEntry, DirListing, FileAnalysis, JobId, JobOutcome, JobPhase, JobProgress, MuxInput, MuxPlan,
    MuxTrack, RemuxPlan, RootInfo, TrackEdit,
};
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::future::Future;
use std::path::{Path as StdPath, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Archives checked at once while listing a folder.
const ARCHIVE_CHECKS: usize = 8;

/// An archive that takes longer to check is listed unchecked.
const ARCHIVE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn list_volumes(State(state): State<AppState>) -> Json<Vec<RootInfo>> {
    Json(state.volumes.list_roots())
}

#[derive(Deserialize)]
pub struct BrowseQuery {
    #[serde(default)]
    path: String,
}

/// Lists a folder, or the MKV files (at any depth) of an archive. In a
/// folder, archives without MKV files are left out.
pub async fn browse(
    State(state): State<AppState>,
    Path(root_id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> Result<Json<DirListing>, AppError> {
    let abs_path = resolve_path(&state, &root_id, &q.path).await?;
    let entries = if abs_path.is_file() {
        let members = state.archives.list_mkvs(&abs_path).await?;
        members
            .into_iter()
            .map(|member| DirEntry {
                path: archive_member_path(&q.path, &member),
                name: member,
                is_dir: false,
                is_archive: false,
                size: None,
            })
            .collect()
    } else {
        let volumes = state.volumes.clone();
        let root_id = root_id.clone();
        let path = q.path.clone();
        let entries = spawn_blocking_flatten(move || volumes.list_dir(&root_id, &path)).await?;
        without_archives_lacking_mkvs(&state, &abs_path, entries).await
    };
    Ok(Json(DirListing {
        root_id,
        path: q.path,
        entries,
    }))
}

/// Drops the archives known to hold no MKV file. One that can't be checked
/// (damaged, encrypted, no 7-Zip) stays, so opening it tells the user why.
async fn without_archives_lacking_mkvs(state: &AppState, dir: &StdPath, entries: Vec<DirEntry>) -> Vec<DirEntry> {
    stream::iter(entries)
        .map(|entry| async move {
            let keep = !entry.is_archive || {
                let archive = dir.join(&entry.name);
                let check = tokio::time::timeout(ARCHIVE_CHECK_TIMEOUT, state.archives.list_mkvs(&archive));
                !matches!(check.await, Ok(Ok(members)) if members.is_empty())
            };
            keep.then_some(entry)
        })
        .buffered(ARCHIVE_CHECKS)
        .filter_map(|entry| async move { entry })
        .collect()
        .await
}

/// Permanently deletes one Matroska file from a root. Only `.mkv` files can
/// be deleted, so a client can't remove anything else the roots contain.
pub async fn delete_file(
    State(state): State<AppState>,
    Path(root_id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> Result<(), AppError> {
    let file_name = q.path.rsplit('/').next().unwrap_or_default().to_string();
    if !file_name.to_ascii_lowercase().ends_with(".mkv") {
        return Err(AppError::bad_request("only .mkv files can be deleted"));
    }
    if split_archive_path(&q.path).is_some() {
        return Err(AppError::bad_request("files inside an archive can't be deleted"));
    }
    let volumes = state.volumes.clone();
    let path = q.path.clone();
    let result = tokio::task::spawn_blocking(move || volumes.remove_file(&root_id, &path))
        .await
        .map_err(|_| AppError::internal("background task panicked"))?;
    match result {
        Ok(removed) => {
            tracing::info!(path = %removed.display(), "file deleted");
            Ok(())
        }
        // Without the server-side path, which the client never sees.
        Err(mkv_volume::VolumeError::Io { source, .. }) => {
            let message = format!("could not delete {file_name}: {source}");
            Err(match source.kind() {
                std::io::ErrorKind::NotFound => AppError::not_found(message),
                _ => AppError::internal(message),
            })
        }
        Err(e) => Err(e.into()),
    }
}

#[derive(Deserialize)]
pub struct SourceRequest {
    root_id: String,
    path: String,
}

/// mkvmerge probe + MediaInfo analysis. MediaInfo's absolute "Complete name"
/// is replaced with the bare file name by `mkv_core::mediainfo`, so no
/// container filesystem layout reaches the client.
pub async fn analyze(
    State(state): State<AppState>,
    Json(req): Json<SourceRequest>,
) -> Result<Json<FileAnalysis>, AppError> {
    let source = resolve_source(&state, &req.root_id, &req.path).await?;
    let result = mkv_core::analyze(state.runner.as_ref(), source.path()).await?;
    Ok(Json(result))
}

/// Starts extracting a file of an archive, watched like any other job, so
/// that a long extraction shows progress and can be cancelled. The requests
/// that then use the file find it extracted.
pub async fn extract(
    State(state): State<AppState>,
    Json(req): Json<SourceRequest>,
) -> Result<Json<SubmitJobResponse>, AppError> {
    let (archive, member) = resolve_member(&state, &req.root_id, &req.path).await?;
    let job_id = JobId::new();
    let entry = state.jobs.create(job_id.clone());
    let sink = progress_sink(&entry);
    let archives = state.archives.clone();
    tokio::spawn(run_job(entry, async move {
        let on_progress = Box::new(move |percent| sink(running(percent)));
        archives.open(&archive, Some(&member), on_progress).await?;
        Ok(JobOutcome { output_path: String::new(), in_place: false })
    }));
    Ok(Json(SubmitJobResponse { job_id }))
}

/// Tells that a client no longer needs a file extracted from an archive.
pub async fn release_extracted(
    State(state): State<AppState>,
    Path(root_id): Path<String>,
    Query(q): Query<BrowseQuery>,
) -> Result<(), AppError> {
    let (archive, member) = resolve_member(&state, &root_id, &q.path).await?;
    state.archives.release(&archive, &member);
    Ok(())
}

pub async fn get_config(State(state): State<AppState>) -> Result<Json<AppConfig>, AppError> {
    let config = config_store::load_or_init(&state.config_path).await?;
    Ok(Json(config))
}

/// Validates before writing (see `config_store::save`), so a bad template or
/// regex is rejected with a 400 instead of corrupting the stored config.
pub async fn put_config(State(state): State<AppState>, Json(config): Json<AppConfig>) -> Result<(), AppError> {
    if let Err(e) = config.validate() {
        return Err(AppError::bad_request(e.to_string()));
    }
    config_store::save(&state.config_path, &config).await?;
    tracing::info!(path = %state.config_path.display(), "settings saved");
    Ok(())
}

#[derive(Deserialize)]
pub struct SubmitJobRequest {
    root_id: String,
    source_path: String,
    output_path: String,
    kept_track_order: Vec<u64>,
    edits: Vec<TrackEdit>,
    #[serde(default)]
    remove_attachments: Vec<AttachmentInfo>,
}

#[derive(Serialize)]
pub struct SubmitJobResponse {
    job_id: JobId,
}

pub async fn submit_job(
    State(state): State<AppState>,
    Json(req): Json<SubmitJobRequest>,
) -> Result<Json<SubmitJobResponse>, AppError> {
    let source = resolve_source(&state, &req.root_id, &req.source_path).await?;

    let volumes = state.volumes.clone();
    let output_rel = req.output_path.clone();
    let output_path = spawn_blocking_flatten(move || volumes.resolve_output(&output_rel)).await?;

    let plan = RemuxPlan {
        source_path: source.path().to_string_lossy().into_owned(),
        output_path: output_path.to_string_lossy().into_owned(),
        kept_track_order: req.kept_track_order,
        edits: req.edits,
        remove_attachments: req.remove_attachments,
    };
    mkv_core::plan::validate(&plan)?;

    let original = mkv_core::probe(state.runner.as_ref(), StdPath::new(&plan.source_path)).await?;

    let job_id = JobId::new();
    let entry = state.jobs.create(job_id.clone());
    let runner = state.runner.clone();
    let sink = progress_sink(&entry);
    tokio::spawn(run_job(entry, async move {
        // Keeps a file extracted from an archive until the job is done.
        let _source = source;
        mkv_core::execute_plan(runner.as_ref(), &original, &plan, sink).await
    }));

    Ok(Json(SubmitJobResponse { job_id }))
}

#[derive(Deserialize)]
pub struct MuxInputRequest {
    root_id: String,
    path: String,
    #[serde(default)]
    remove_attachments: Vec<AttachmentInfo>,
}

#[derive(Deserialize)]
pub struct SubmitMuxRequest {
    inputs: Vec<MuxInputRequest>,
    output_path: String,
    tracks: Vec<MuxTrack>,
}

/// Combines several library files into one new file in the output root.
/// Progress is watched like any other job.
pub async fn submit_mux(
    State(state): State<AppState>,
    Json(req): Json<SubmitMuxRequest>,
) -> Result<Json<SubmitJobResponse>, AppError> {
    let mut inputs = Vec::with_capacity(req.inputs.len());
    let mut originals = Vec::with_capacity(req.inputs.len());
    let mut sources = Vec::with_capacity(req.inputs.len());
    for input in req.inputs {
        let source = resolve_source(&state, &input.root_id, &input.path).await?;
        originals.push(mkv_core::probe(state.runner.as_ref(), source.path()).await?);
        inputs.push(MuxInput {
            source_path: source.path().to_string_lossy().into_owned(),
            remove_attachments: input.remove_attachments,
        });
        sources.push(source);
    }

    let volumes = state.volumes.clone();
    let output_rel = req.output_path.clone();
    let output_path = spawn_blocking_flatten(move || volumes.resolve_output(&output_rel)).await?;

    let plan = MuxPlan {
        inputs,
        output_path: output_path.to_string_lossy().into_owned(),
        tracks: req.tracks,
    };
    mkv_core::mux::validate(&originals, &plan)?;

    let job_id = JobId::new();
    let entry = state.jobs.create(job_id.clone());
    let runner = state.runner.clone();
    let sink = progress_sink(&entry);
    tokio::spawn(run_job(entry, async move {
        // Keeps files extracted from archives until the job is done.
        let _sources = sources;
        mkv_core::execute_mux(runner.as_ref(), &originals, &plan, sink).await
    }));

    Ok(Json(SubmitJobResponse { job_id }))
}

fn progress_sink(entry: &Arc<JobEntry>) -> Box<dyn Fn(JobProgress) + Send + Sync> {
    let entry = entry.clone();
    Box::new(move |p: JobProgress| entry.publish(p))
}

fn running(percent: u8) -> JobProgress {
    JobProgress { phase: JobPhase::Running, percent, message: None, output_path: None, in_place: false }
}

/// Runs a job's work, publishing its outcome; cancelling the job drops the
/// work, which kills the tool process.
async fn run_job(entry: Arc<JobEntry>, work: impl Future<Output = Result<JobOutcome, mkv_core::CoreError>>) {
    entry.publish(running(0));

    let outcome = tokio::select! {
        r = work => r.map_err(|e| ApiError::new("remux_failed", e.to_string())),
        _ = entry.cancel.cancelled() => Err(ApiError::new("cancelled", "job was cancelled")),
    };

    entry.finish(&outcome);
}

enum SseState {
    Initial(JobProgress, tokio::sync::broadcast::Receiver<JobProgress>),
    Live(tokio::sync::broadcast::Receiver<JobProgress>),
    Done,
}

fn is_terminal(p: &JobProgress) -> bool {
    matches!(p.phase, JobPhase::Succeeded | JobPhase::Failed | JobPhase::Cancelled)
}

pub async fn job_events(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, AppError> {
    let entry = state
        .jobs
        .get(&JobId(id))
        .ok_or_else(|| AppError::not_found("unknown job"))?;
    let (initial, rx) = entry.subscribe();

    // A single state machine handles both the initial snapshot (so a client
    // that subscribes after the job already progressed catches up
    // immediately) and the live broadcast feed, and stops the stream right
    // after the terminal (succeeded/failed/cancelled) event is emitted.
    let event_stream = stream::unfold(SseState::Initial(initial, rx), |state| async move {
        match state {
            SseState::Initial(p, rx) => {
                let next = if is_terminal(&p) { SseState::Done } else { SseState::Live(rx) };
                Some((p, next))
            }
            SseState::Live(mut rx) => loop {
                match rx.recv().await {
                    Ok(p) => {
                        let next = if is_terminal(&p) { SseState::Done } else { SseState::Live(rx) };
                        return Some((p, next));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                }
            },
            SseState::Done => None,
        }
    })
    .map(|p| Ok(Event::default().json_data(&p).expect("JobProgress always serializes")));

    Ok(Sse::new(event_stream).keep_alive(KeepAlive::default()))
}

pub async fn cancel_job(State(state): State<AppState>, Path(id): Path<String>) -> Result<(), AppError> {
    let entry = state
        .jobs
        .get(&JobId(id))
        .ok_or_else(|| AppError::not_found("unknown job"))?;
    entry.cancel.cancel();
    Ok(())
}

/// The file at a client's path, extracted first when it's in an archive.
async fn resolve_source(state: &AppState, root_id: &str, path: &str) -> Result<SourceFile, AppError> {
    if split_archive_path(path).is_none() {
        return Ok(resolve_path(state, root_id, path).await?.into());
    }
    let (archive, member) = resolve_member(state, root_id, path).await?;
    Ok(state.archives.open(&archive, Some(&member), Box::new(|_| {})).await?)
}

/// The archive (inside its root) and the member a client's path names. The
/// member is only ever looked up in the archive's listing.
async fn resolve_member(state: &AppState, root_id: &str, path: &str) -> Result<(PathBuf, String), AppError> {
    let (archive, member) =
        split_archive_path(path).ok_or_else(|| AppError::bad_request("not a file inside an archive"))?;
    Ok((resolve_path(state, root_id, archive).await?, member.to_string()))
}

async fn resolve_path(state: &AppState, root_id: &str, path: &str) -> Result<PathBuf, AppError> {
    let volumes = state.volumes.clone();
    let root_id = root_id.to_string();
    let path = path.to_string();
    spawn_blocking_flatten(move || volumes.resolve(&root_id, &path)).await
}

async fn spawn_blocking_flatten<T, E, F>(f: F) -> Result<T, AppError>
where
    F: FnOnce() -> Result<T, E> + Send + 'static,
    T: Send + 'static,
    E: Send + 'static,
    AppError: From<E>,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| AppError::internal("background task panicked"))?
        .map_err(AppError::from)
}
