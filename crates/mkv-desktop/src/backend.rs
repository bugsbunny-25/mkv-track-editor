//! [`mkv_ui::Backend`] implementation for the native desktop app: native
//! file dialogs via `rfd` for trusted absolute paths, and `mkv-core` called
//! in-process (spawned onto a background tokio runtime, never blocking the
//! Slint UI thread) for analysis and remuxing.

use mkv_core::{
    analyze, config_store, execute_mux, execute_plan, probe, Archives, CoreError, SourceFile, TokioProcessRunner,
    ToolPaths,
};
use mkv_profiles::AppConfig;
use mkv_types::{
    archive_member_path, split_archive_path, AttachmentInfo, DirEntry, DirListing, FileAnalysis, JobId, JobOutcome, JobPhase, JobProgress,
    MuxInput, MuxPlan, MuxTrack, ProbeResult, RemuxPlan, RootInfo, TrackEdit,
};
use mkv_ui::{Backend, BackendCapabilities, ProgressCallback, SourceRef, UiCallback, UiError};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

/// A submitted job with the source probe results it's checked against,
/// waiting for `watch_job` to start it. Holding its `SourceFile`s keeps files
/// extracted from archives until the job is done.
enum PendingJob {
    Edit { _source: SourceFile, original: ProbeResult, plan: RemuxPlan },
    Mux { _sources: Vec<SourceFile>, originals: Vec<ProbeResult>, plan: MuxPlan },
    Extract { path: String },
}

pub struct DesktopBackend {
    rt: Handle,
    runner: Arc<TokioProcessRunner>,
    archives: Arc<Archives>,
    config_path: PathBuf,
    pending: Arc<Mutex<HashMap<JobId, PendingJob>>>,
    running: Arc<Mutex<HashMap<JobId, CancellationToken>>>,
}

impl DesktopBackend {
    pub fn new(rt: Handle, tools: ToolPaths, archives: Arc<Archives>, config_path: PathBuf) -> Self {
        Self {
            rt,
            runner: Arc::new(TokioProcessRunner::new(tools)),
            archives,
            config_path,
            pending: Arc::new(Mutex::new(HashMap::new())),
            running: Arc::new(Mutex::new(HashMap::new())),
        }
    }
}

/// Delivers a callback result on the Slint UI thread from whatever
/// background thread/task we're currently on.
fn deliver<T: Send + 'static>(cb: UiCallback<T>, result: Result<T, UiError>) {
    let _ = slint::invoke_from_event_loop(move || cb(result));
}

fn local(source: SourceRef) -> Result<String, UiError> {
    match source {
        SourceRef::LocalPath(p) => Ok(p),
        SourceRef::ServerPath { .. } => Err(UiError::new("invalid source for desktop backend")),
    }
}

/// The file to read for a local path, extracted first when it's in an archive.
async fn open_source(
    archives: &Archives,
    path: &str,
    on_progress: mkv_core::ProgressSink,
) -> Result<SourceFile, CoreError> {
    match split_archive_path(path) {
        Some((archive, member)) => archives.open(Path::new(archive), Some(member), on_progress).await,
        None => Ok(PathBuf::from(path).into()),
    }
}

/// The folder a source is in; for a file in an archive, the archive's.
fn folder_of(path: &str) -> Option<&Path> {
    Path::new(split_archive_path(path).map_or(path, |(archive, _)| archive)).parent()
}

impl Backend for DesktopBackend {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities { native_file_dialog: true }
    }

    fn list_roots(&self, cb: UiCallback<Vec<RootInfo>>) {
        // Desktop browses the filesystem via native dialogs, not server roots.
        cb(Ok(Vec::new()));
    }

    /// Folders are browsed with native dialogs; only archives are listed
    /// here. `root_id` is the archive's path.
    fn list_dir(&self, root_id: String, path: String, cb: UiCallback<DirListing>) {
        let archives = self.archives.clone();
        self.rt.spawn(async move {
            let result = archives
                .list_mkvs(Path::new(&root_id))
                .await
                .map(|members| DirListing {
                    entries: members
                        .into_iter()
                        .map(|member| DirEntry {
                            path: archive_member_path(&root_id, &member),
                            name: member,
                            is_dir: false,
                            is_archive: false,
                            size: None,
                        })
                        .collect(),
                    root_id,
                    path,
                })
                .map_err(|e| UiError::new(e.to_string()));
            deliver(cb, result);
        });
    }

    fn pick_open_paths(&self, cb: UiCallback<Vec<SourceRef>>) {
        // Native dialogs are modal; showing one synchronously from a UI
        // callback (already on the UI thread) is the standard pattern.
        let picked = rfd::FileDialog::new()
            .add_filter("MKV files and archives", &mkv_ui::file_types::openable_extensions())
            .set_title("Open MKV files, or archives with MKV files inside")
            .pick_files()
            .unwrap_or_default();
        cb(Ok(picked
            .into_iter()
            .map(|p| SourceRef::LocalPath(p.to_string_lossy().into_owned()))
            .collect()));
    }

    fn analyze(&self, source: SourceRef, cb: UiCallback<FileAnalysis>) {
        let path = match local(source) {
            Ok(p) => p,
            Err(e) => return cb(Err(e)),
        };
        let runner = self.runner.clone();
        let archives = self.archives.clone();
        self.rt.spawn(async move {
            let result = async {
                let source = open_source(&archives, &path, Box::new(|_| {})).await?;
                analyze(runner.as_ref(), source.path()).await
            };
            deliver(cb, result.await.map_err(|e| UiError::new(e.to_string())));
        });
    }

    fn submit_extract(&self, source: SourceRef, cb: UiCallback<JobId>) {
        let path = match local(source) {
            Ok(p) => p,
            Err(e) => return cb(Err(e)),
        };
        let job_id = JobId::new();
        self.pending.lock().unwrap().insert(job_id.clone(), PendingJob::Extract { path });
        deliver(cb, Ok(job_id));
    }

    fn release(&self, source: SourceRef) {
        let SourceRef::LocalPath(path) = source else { return };
        if let Some((archive, member)) = split_archive_path(&path) {
            self.archives.release(Path::new(archive), member);
        }
    }

    fn pick_save_path(&self, source: &SourceRef, suggested_name: String, cb: UiCallback<Option<SourceRef>>) {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("Matroska", &["mkv"])
            .set_file_name(&suggested_name)
            .set_title("Save edited MKV as");
        if let SourceRef::LocalPath(p) = source {
            if let Some(dir) = folder_of(p) {
                dialog = dialog.set_directory(dir);
            }
        }
        let picked = dialog.save_file();
        cb(Ok(picked.map(|p| SourceRef::LocalPath(p.to_string_lossy().into_owned()))));
    }

    fn pick_output_dir(&self, cb: UiCallback<Option<String>>) {
        let picked = rfd::FileDialog::new()
            .set_title("Save all edited files into…")
            .pick_folder();
        cb(Ok(picked.map(|p| p.to_string_lossy().into_owned())));
    }

    fn output_in(&self, dir: Option<&str>, file_name: &str) -> SourceRef {
        let path = match dir {
            Some(dir) => Path::new(dir).join(file_name),
            None => PathBuf::from(file_name),
        };
        SourceRef::LocalPath(path.to_string_lossy().into_owned())
    }

    fn submit_job(
        &self,
        source: SourceRef,
        output: SourceRef,
        kept_track_order: Vec<u64>,
        edits: Vec<TrackEdit>,
        remove_attachments: Vec<AttachmentInfo>,
        cb: UiCallback<JobId>,
    ) {
        let (source_path, output_path) = match (local(source), local(output)) {
            (Ok(s), Ok(o)) => (s, o),
            (Err(e), _) | (_, Err(e)) => return cb(Err(e)),
        };
        let mut plan = RemuxPlan {
            source_path,
            output_path,
            kept_track_order,
            edits,
            remove_attachments,
        };
        if let Err(e) = mkv_core::plan::validate(&plan) {
            return cb(Err(UiError::new(e.to_string())));
        }

        let runner = self.runner.clone();
        let archives = self.archives.clone();
        let pending = self.pending.clone();
        let job_id = JobId::new();

        self.rt.spawn(async move {
            let prepared = async {
                let source = open_source(&archives, &plan.source_path, Box::new(|_| {})).await?;
                plan.source_path = source.path().to_string_lossy().into_owned();
                // Re-probe at submit time so `classify()` compares against an
                // authoritative, current track order rather than a possibly
                // stale one from whenever the file was first opened.
                let original = probe(runner.as_ref(), source.path()).await?;
                Ok::<_, CoreError>(PendingJob::Edit { _source: source, original, plan })
            };
            let result = prepared.await.map(|job| {
                pending.lock().unwrap().insert(job_id.clone(), job);
                job_id
            });
            deliver(cb, result.map_err(|e| UiError::new(e.to_string())));
        });
    }

    fn submit_mux(
        &self,
        inputs: Vec<(SourceRef, Vec<AttachmentInfo>)>,
        output: SourceRef,
        tracks: Vec<MuxTrack>,
        cb: UiCallback<JobId>,
    ) {
        let output_path = match local(output) {
            Ok(o) => o,
            Err(e) => return cb(Err(e)),
        };
        let mut mux_inputs = Vec::with_capacity(inputs.len());
        for (source, remove_attachments) in inputs {
            match local(source) {
                Ok(source_path) => mux_inputs.push(MuxInput { source_path, remove_attachments }),
                Err(e) => return cb(Err(e)),
            }
        }
        let mut plan = MuxPlan { inputs: mux_inputs, output_path, tracks };

        let runner = self.runner.clone();
        let archives = self.archives.clone();
        let pending = self.pending.clone();
        let job_id = JobId::new();
        self.rt.spawn(async move {
            let prepared = async {
                // Validated against current probes, like `submit_job`.
                let mut originals = Vec::with_capacity(plan.inputs.len());
                let mut sources = Vec::with_capacity(plan.inputs.len());
                for input in &mut plan.inputs {
                    let source = open_source(&archives, &input.source_path, Box::new(|_| {})).await?;
                    input.source_path = source.path().to_string_lossy().into_owned();
                    originals.push(probe(runner.as_ref(), source.path()).await?);
                    sources.push(source);
                }
                mkv_core::mux::validate(&originals, &plan)?;
                Ok::<_, CoreError>(PendingJob::Mux { _sources: sources, originals, plan })
            };
            let result = prepared.await.map(|job| {
                pending.lock().unwrap().insert(job_id.clone(), job);
                job_id
            });
            deliver(cb, result.map_err(|e| UiError::new(e.to_string())));
        });
    }

    fn watch_job(&self, job: JobId, on_progress: ProgressCallback, on_done: UiCallback<JobOutcome>) {
        let Some(pending_job) = self.pending.lock().unwrap().remove(&job) else {
            deliver(on_done, Err(UiError::new("unknown job")));
            return;
        };

        let cancel_token = CancellationToken::new();
        self.running.lock().unwrap().insert(job.clone(), cancel_token.clone());
        let running = self.running.clone();
        let runner = self.runner.clone();
        let archives = self.archives.clone();

        self.rt.spawn(async move {
            let on_progress = Arc::new(on_progress);
            let sink: Box<dyn Fn(JobProgress) + Send + Sync> = {
                let on_progress = on_progress.clone();
                Box::new(move |p: JobProgress| {
                    let on_progress = on_progress.clone();
                    let _ = slint::invoke_from_event_loop(move || on_progress(p));
                })
            };

            let work = async {
                match &pending_job {
                    PendingJob::Edit { original, plan, .. } => execute_plan(runner.as_ref(), original, plan, sink).await,
                    PendingJob::Mux { originals, plan, .. } => execute_mux(runner.as_ref(), originals, plan, sink).await,
                    PendingJob::Extract { path } => {
                        let on_progress = Box::new(move |percent| {
                            sink(JobProgress {
                                phase: JobPhase::Running,
                                percent,
                                message: None,
                                output_path: None,
                                in_place: false,
                            })
                        });
                        open_source(&archives, path, on_progress).await?;
                        Ok(JobOutcome { output_path: String::new(), in_place: false })
                    }
                }
            };
            let outcome = tokio::select! {
                r = work => r.map_err(|e| UiError::new(e.to_string())),
                _ = cancel_token.cancelled() => Err(UiError::new("cancelled")),
            };

            running.lock().unwrap().remove(&job);
            deliver(on_done, outcome);
        });
    }

    fn cancel_job(&self, job: JobId) {
        if let Some(token) = self.running.lock().unwrap().remove(&job) {
            token.cancel();
        }
    }

    fn delete_file(&self, source: SourceRef, cb: UiCallback<()>) {
        let path = match local(source) {
            Ok(p) => p,
            Err(e) => return cb(Err(e)),
        };
        self.rt.spawn(async move {
            let result = match tokio::fs::metadata(&path).await {
                Ok(m) if !m.is_file() => Err(UiError::new("not a file")),
                Ok(_) => tokio::fs::remove_file(&path).await.map_err(|e| UiError::new(e.to_string())),
                Err(e) => Err(UiError::new(e.to_string())),
            };
            deliver(cb, result);
        });
    }

    fn load_config(&self, cb: UiCallback<AppConfig>) {
        let path = self.config_path.clone();
        self.rt.spawn(async move {
            let result = config_store::load_or_init(&path)
                .await
                .map_err(|e| UiError::new(e.to_string()));
            deliver(cb, result);
        });
    }

    fn save_config(&self, config: AppConfig, cb: UiCallback<()>) {
        let path = self.config_path.clone();
        self.rt.spawn(async move {
            let result = config_store::save(&path, &config)
                .await
                .map_err(|e| UiError::new(e.to_string()));
            deliver(cb, result);
        });
    }
}
