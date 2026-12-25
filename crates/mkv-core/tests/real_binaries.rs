//! Integration tests against the *real* `mkvmerge`/`mkvpropedit` binaries
//! (not the mock). These synthesize a tiny multi-track sample with `ffmpeg`
//! and are skipped (not failed) when either tool isn't on `PATH`, since
//! `ffmpeg` is a test-fixture convenience, not a project dependency.

use mkv_core::archive::{sevenzip_from_env, Archives};
use mkv_core::{analyze, execute_mux, execute_plan, probe, ExecutionStrategy, TokioProcessRunner, ToolPaths};
use mkv_types::{JobProgress, MuxInput, MuxPlan, MuxTrack, RemuxPlan, TrackEdit, TrackFlags, TrackType};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::process::Command;

async fn binary_available(bin: &str) -> bool {
    // ffmpeg uses a single-dash `-version`; mkvmerge/mkvpropedit use `--version`.
    let flag = if bin == "ffmpeg" { "-version" } else { "--version" };
    Command::new(bin)
        .arg(flag)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Builds a ~1s mkv with one video, one audio, and one subtitle track using
/// ffmpeg's built-in (no external library) encoders.
async fn make_sample(dir: &Path) -> PathBuf {
    let srt_path = dir.join("sample.srt");
    tokio::fs::write(
        &srt_path,
        "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
    )
    .await
    .expect("write sample srt");

    let out_path = dir.join("sample.mkv");
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=1:size=64x64:rate=5",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
        ])
        .arg("-i")
        .arg(&srt_path)
        .args([
            "-c:v", "mpeg4",
            "-c:a", "aac",
            "-c:s", "srt",
            "-metadata:s:a:0", "language=eng",
            "-metadata:s:s:0", "language=eng",
        ])
        .arg(&out_path)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .expect("run ffmpeg");
    assert!(status.success(), "ffmpeg failed to build sample fixture");
    out_path
}

#[tokio::test]
async fn round_trips_reorder_and_removal_through_real_mkvmerge() {
    if !binary_available("mkvmerge").await || !binary_available("ffmpeg").await {
        eprintln!("skipping: mkvmerge or ffmpeg not available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let sample = make_sample(tmp.path()).await;
    let runner = TokioProcessRunner::new(ToolPaths::default());

    let original = probe(&runner, &sample).await.expect("probe sample");
    assert_eq!(original.tracks.len(), 3, "expected video+audio+subtitle tracks");

    let video = original
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Video)
        .unwrap();
    let audio = original
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Audio)
        .unwrap();
    let subs = original
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Subtitles)
        .unwrap();

    // Drop the subtitle track and reorder so audio comes before video.
    let output = tmp.path().join("out.mkv");
    let plan = RemuxPlan {
        source_path: sample.to_string_lossy().into_owned(),
        output_path: output.to_string_lossy().into_owned(),
        kept_track_order: vec![audio.id, video.id],
        edits: vec![
            TrackEdit {
                id: audio.id,
                uid: audio.uid,
                track_type: TrackType::Audio,
                name: Some("Renamed Audio".into()),
                language: Some("en".into()),
                flags: TrackFlags {
                    default: true,
                    original: true,
                    commentary: true,
                    visual_impaired: true,
                    ..TrackFlags::default()
                },
            },
            TrackEdit {
                id: video.id,
                uid: video.uid,
                track_type: TrackType::Video,
                name: video.name.clone(),
                language: video.language.clone(),
                flags: video.flags,
            },
        ],
        remove_attachments: vec![],
    };
    let _ = subs; // only used to assert original track count above

    assert_eq!(
        mkv_core::plan::classify(&original, &plan),
        ExecutionStrategy::Remux
    );

    let outcome = execute_plan(&runner, &original, &plan, Box::new(|_p: JobProgress| {}))
        .await
        .expect("remux should succeed");
    assert_eq!(outcome.output_path, plan.output_path);

    let result = probe(&runner, &output).await.expect("probe output");
    assert_eq!(result.tracks.len(), 2, "subtitle track should have been dropped");
    assert_eq!(result.tracks[0].track_type, TrackType::Audio, "audio should now be first");
    assert_eq!(result.tracks[0].name.as_deref(), Some("Renamed Audio"));
    let flags = result.tracks[0].flags;
    assert!(flags.default && flags.original && flags.commentary && flags.visual_impaired);
    assert!(!flags.forced && !flags.hearing_impaired);
    assert_eq!(result.tracks[1].track_type, TrackType::Video);
}

#[tokio::test]
async fn metadata_only_edit_takes_mkvpropedit_fast_path() {
    if !binary_available("mkvmerge").await
        || !binary_available("mkvpropedit").await
        || !binary_available("ffmpeg").await
    {
        eprintln!("skipping: mkvmerge/mkvpropedit/ffmpeg not available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let sample = make_sample(tmp.path()).await;
    let runner = TokioProcessRunner::new(ToolPaths::default());

    let original = probe(&runner, &sample).await.expect("probe sample");
    let edits: Vec<TrackEdit> = original
        .tracks
        .iter()
        .map(|t| TrackEdit {
            id: t.id,
            uid: t.uid,
            track_type: t.track_type,
            name: if t.track_type == TrackType::Video {
                Some("Renamed Video".into())
            } else {
                t.name.clone()
            },
            language: t.language.clone(),
            flags: if t.track_type == TrackType::Subtitles {
                TrackFlags { forced: true, hearing_impaired: true, ..t.flags }
            } else {
                t.flags
            },
        })
        .collect();
    let output = tmp.path().join("out.mkv");
    let plan = RemuxPlan {
        source_path: sample.to_string_lossy().into_owned(),
        output_path: output.to_string_lossy().into_owned(),
        kept_track_order: original.tracks.iter().map(|t| t.id).collect(),
        edits,
        remove_attachments: vec![],
    };

    assert_eq!(
        mkv_core::plan::classify(&original, &plan),
        ExecutionStrategy::MetadataOnly
    );

    execute_plan(&runner, &original, &plan, Box::new(|_p: JobProgress| {}))
        .await
        .expect("metadata-only edit should succeed");

    let result = probe(&runner, &output).await.expect("probe output");
    assert_eq!(result.tracks.len(), 3, "no tracks should be dropped");
    let renamed_video = result
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Video)
        .unwrap();
    assert_eq!(renamed_video.name.as_deref(), Some("Renamed Video"));

    let subs = result
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Subtitles)
        .unwrap();
    assert!(subs.flags.forced && subs.flags.hearing_impaired, "flags set via mkvpropedit");
}

#[tokio::test]
async fn analyze_joins_mkvmerge_and_real_mediainfo_by_uid() {
    if !binary_available("mkvmerge").await
        || !binary_available("mediainfo").await
        || !binary_available("ffmpeg").await
    {
        eprintln!("skipping: mkvmerge/mediainfo/ffmpeg not available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let sample = make_sample(tmp.path()).await;
    let runner = TokioProcessRunner::new(ToolPaths::default());

    let analysis = analyze(&runner, &sample).await.expect("analyze sample");
    assert_eq!(analysis.file_name, "sample.mkv");
    assert_eq!(analysis.probe.tracks.len(), 3);
    for track in &analysis.probe.tracks {
        let media = analysis
            .media
            .track(track.uid)
            .unwrap_or_else(|| panic!("MediaInfo has no track with uid {}", track.uid));
        assert_eq!(media.kind, Some(track.track_type));
    }
    let video = analysis
        .probe
        .tracks
        .iter()
        .find(|t| t.track_type == TrackType::Video)
        .unwrap();
    assert_eq!(analysis.media.track(video.uid).unwrap().width, Some(64));

    let titles: Vec<_> = analysis.sections.iter().map(|s| s.title.as_str()).collect();
    assert!(titles.contains(&"General") && titles.contains(&"Video") && titles.contains(&"Audio"));
    let complete_name = analysis.sections[0]
        .rows
        .iter()
        .find(|r| r.key == "Complete name")
        .unwrap();
    assert_eq!(complete_name.value, "sample.mkv", "absolute path must not leak");
}

/// Attaches a cover image and a font to the sample with mkvmerge.
async fn with_attachments(dir: &Path, sample: &Path) -> PathBuf {
    let cover = dir.join("cover.jpg");
    let font = dir.join("font.ttf");
    tokio::fs::write(&cover, b"not really a jpeg").await.unwrap();
    tokio::fs::write(&font, b"not really a font").await.unwrap();
    let out = dir.join("attached.mkv");
    let status = Command::new("mkvmerge")
        .arg("-q")
        .arg("-o")
        .arg(&out)
        .args(["--attachment-mime-type", "image/jpeg", "--attach-file"])
        .arg(&cover)
        .args(["--attachment-mime-type", "font/ttf", "--attach-file"])
        .arg(&font)
        .arg(sample)
        .stdout(Stdio::null())
        .status()
        .await
        .expect("run mkvmerge");
    assert!(status.success(), "mkvmerge failed to attach files");
    out
}

#[tokio::test]
async fn removes_image_attachments_and_keeps_fonts_on_both_paths() {
    if !binary_available("mkvmerge").await
        || !binary_available("mkvpropedit").await
        || !binary_available("ffmpeg").await
    {
        eprintln!("skipping: mkvmerge/mkvpropedit/ffmpeg not available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let sample = with_attachments(tmp.path(), &make_sample(tmp.path()).await).await;
    let runner = TokioProcessRunner::new(ToolPaths::default());
    let original = probe(&runner, &sample).await.expect("probe sample");
    assert_eq!(original.attachments.len(), 2);
    let images: Vec<_> = original.attachments.iter().filter(|a| a.is_image()).cloned().collect();
    assert_eq!(images.len(), 1);

    let edits = |tracks: &[mkv_types::TrackInfo]| -> Vec<TrackEdit> {
        tracks
            .iter()
            .map(|t| TrackEdit {
                id: t.id,
                uid: t.uid,
                track_type: t.track_type,
                name: t.name.clone(),
                language: t.language.clone(),
                flags: t.flags,
            })
            .collect()
    };
    let all_ids: Vec<u64> = original.tracks.iter().map(|t| t.id).collect();
    let no_subs: Vec<u64> = original
        .tracks
        .iter()
        .filter(|t| t.track_type != TrackType::Subtitles)
        .map(|t| t.id)
        .collect();
    let kept = |ids: &[u64]| -> Vec<mkv_types::TrackInfo> {
        original.tracks.iter().filter(|t| ids.contains(&t.id)).cloned().collect()
    };

    // Metadata-only (mkvpropedit) and remux (mkvmerge) paths.
    for (name, ids, strategy) in [
        ("propedit.mkv", all_ids.clone(), ExecutionStrategy::MetadataOnly),
        ("remux.mkv", no_subs.clone(), ExecutionStrategy::Remux),
    ] {
        let output = tmp.path().join(name);
        let plan = RemuxPlan {
            source_path: sample.to_string_lossy().into_owned(),
            output_path: output.to_string_lossy().into_owned(),
            kept_track_order: ids.clone(),
            edits: edits(&kept(&ids)),
            remove_attachments: images.clone(),
        };
        assert_eq!(mkv_core::plan::classify(&original, &plan), strategy);
        execute_plan(&runner, &original, &plan, Box::new(|_p: JobProgress| {}))
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));

        let result = probe(&runner, &output).await.expect("probe output");
        let names: Vec<&str> = result.attachments.iter().map(|a| a.file_name.as_str()).collect();
        assert_eq!(names, ["font.ttf"], "{name}: only the image is removed");
    }
}

#[tokio::test]
async fn muxes_tracks_from_two_files_through_real_mkvmerge() {
    if !binary_available("mkvmerge").await || !binary_available("ffmpeg").await {
        eprintln!("skipping: mkvmerge or ffmpeg not available");
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let (dir_a, dir_b) = (tmp.path().join("a"), tmp.path().join("b"));
    tokio::fs::create_dir_all(&dir_a).await.unwrap();
    tokio::fs::create_dir_all(&dir_b).await.unwrap();
    let (a, b) = (make_sample(&dir_a).await, make_sample(&dir_b).await);
    let runner = TokioProcessRunner::new(ToolPaths::default());
    let originals = [probe(&runner, &a).await.unwrap(), probe(&runner, &b).await.unwrap()];

    let edit = |input: usize, track_type: TrackType, name: &str, language: &str| {
        let t = originals[input].tracks.iter().find(|t| t.track_type == track_type).unwrap();
        MuxTrack {
            input,
            edit: TrackEdit {
                id: t.id,
                uid: t.uid,
                track_type,
                name: Some(name.into()),
                language: Some(language.into()),
                flags: TrackFlags { default: track_type != TrackType::Subtitles, ..TrackFlags::default() },
            },
        }
    };
    // Video and subtitles from A, audio from B, audio placed last.
    let output = tmp.path().join("muxed.mkv");
    let plan = MuxPlan {
        inputs: vec![
            MuxInput { source_path: a.to_string_lossy().into_owned(), remove_attachments: vec![] },
            MuxInput { source_path: b.to_string_lossy().into_owned(), remove_attachments: vec![] },
        ],
        output_path: output.to_string_lossy().into_owned(),
        tracks: vec![
            edit(0, TrackType::Video, "Video A", "und"),
            edit(0, TrackType::Subtitles, "Subs A", "en"),
            edit(1, TrackType::Audio, "Telugu B", "te"),
        ],
    };
    execute_mux(&runner, &originals, &plan, Box::new(|_: JobProgress| {})).await.expect("mux");

    let muxed = probe(&runner, &output).await.expect("probe muxed output");
    let tracks: Vec<(TrackType, Option<&str>)> =
        muxed.tracks.iter().map(|t| (t.track_type, t.name.as_deref())).collect();
    assert_eq!(
        tracks,
        [
            (TrackType::Video, Some("Video A")),
            (TrackType::Subtitles, Some("Subs A")),
            (TrackType::Audio, Some("Telugu B")),
        ]
    );
    assert!(a.exists() && b.exists(), "sources are untouched");
}

fn no_progress() -> mkv_core::ProgressSink {
    Box::new(|_| {})
}

/// Entries of `dir`, or none if it doesn't exist.
fn file_count(dir: &Path) -> usize {
    std::fs::read_dir(dir).map(|d| d.count()).unwrap_or_default()
}

#[tokio::test]
async fn opens_mkvs_inside_archives() {
    let sevenzip = sevenzip_from_env();
    let tmp = tempfile::tempdir().unwrap();
    let extract_dir = tmp.path().join("extracted");
    let archives = Archives::new(sevenzip.clone(), extract_dir.clone());
    if !archives.is_available().await {
        eprintln!("skipping: 7-Zip not available");
        return;
    }

    // Names 7-Zip would treat as switches, list files or wildcards.
    let content = tmp.path().join("content");
    let members = ["-b.mkv", "@c.mkv", "Season 1/ep [1] * é.mkv", "a.mkv"];
    std::fs::create_dir_all(content.join("Season 1")).unwrap();
    for (i, member) in members.iter().enumerate() {
        std::fs::write(content.join(member), vec![i as u8; 300_000 + i]).unwrap();
    }
    std::fs::write(content.join("readme.txt"), b"hi").unwrap();
    let pack = |name: &str, args: &[&str]| {
        let status = std::process::Command::new(&sevenzip)
            .arg("a")
            .args(args)
            .args(["--", &format!("../{name}"), "."])
            .current_dir(&content)
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "could not create {name}");
        tmp.path().join(name)
    };

    let volumes = pack("d.7z", &["-mx0", "-v500k"]);
    assert!(!volumes.exists(), "split into volumes");
    for archive in [pack("a.zip", &[]), pack("b.7z", &[]), pack("c.tar", &[]), tmp.path().join("d.7z.001")] {
        assert_eq!(archives.list_mkvs(&archive).await.unwrap(), members, "{}", archive.display());
        for (i, member) in members.iter().enumerate() {
            let source = archives.open(&archive, Some(member), no_progress()).await.unwrap();
            assert!(source.path().ends_with(member.rsplit('/').next().unwrap()));
            assert_eq!(std::fs::read(source.path()).unwrap(), vec![i as u8; 300_000 + i]);
        }
    }

    // Reused while open; after a release it lives as long as its users.
    let archive = tmp.path().join("a.zip");
    let first = archives.open(&archive, Some("a.mkv"), no_progress()).await.unwrap();
    let again = archives.open(&archive, Some("a.mkv"), no_progress()).await.unwrap();
    assert_eq!(first.path(), again.path());
    archives.release(&archive, "a.mkv");
    drop(first);
    assert!(again.path().exists());
    let path = again.path().to_path_buf();
    drop(again);
    assert!(!path.exists());

    // Neither a name the archive lacks nor a failure leaves a file behind.
    archives.release_idle(std::time::Duration::ZERO);
    let session = std::fs::read_dir(&extract_dir).unwrap().next().unwrap().unwrap().path();
    assert_eq!(file_count(&session), 1, "only the lock file");
    assert!(archives.open(&archive, Some("../a.mkv"), no_progress()).await.is_err());
    std::fs::remove_file(tmp.path().join("d.7z.002")).unwrap();
    assert!(archives.open(&tmp.path().join("d.7z.001"), Some("a.mkv"), no_progress()).await.is_err());
    assert_eq!(file_count(&session), 1);

    let secret = pack("secret.zip", &["-psecret"]);
    let err = archives.open(&secret, Some("a.mkv"), no_progress()).await.unwrap_err();
    assert!(err.to_string().contains("password"), "{err}");
    let hidden = pack("hidden.7z", &["-psecret", "-mhe=on"]);
    let err = archives.list_mkvs(&hidden).await.unwrap_err();
    assert!(err.to_string().contains("password"), "{err}");

    archives.clear();
    assert!(!session.exists());
}
