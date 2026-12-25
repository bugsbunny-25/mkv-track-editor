//! MKV files inside archives (zip, 7z, rar, tar, and their multi-volume
//! forms), read with 7-Zip. MKVToolNix and MediaInfo need a real, seekable
//! file, so a member is extracted in full to a temporary file, which is
//! reused by everything done with it afterwards. Archives are never modified.
//!
//! Members are streamed from 7-Zip's stdout into a file this module names,
//! so nothing stored in an archive decides where data is written.

use crate::error::CoreError;
use crate::process::ProgressSink;
use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::Semaphore;

const SESSION_PREFIX: &str = "mkv-extract-";
const LOCK_FILE: &str = "lock";

/// Extractions running at once; more would only make the disk seek.
const MAX_EXTRACTIONS: usize = 2;

/// 7-Zip's command-line program: `MKV_7Z_BIN`, else the first of its usual
/// names found on `PATH`.
pub fn sevenzip_from_env() -> String {
    if let Ok(bin) = std::env::var("MKV_7Z_BIN") {
        return bin;
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    ["7zz", "7z", "7za"]
        .into_iter()
        .find(|name| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
        .unwrap_or("7zz")
        .to_string()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Member {
    path: String,
    size: Option<u64>,
    encrypted: bool,
}

/// Identifies one state of an archive on disk, so a replaced archive is
/// read again.
type Stamp = (u64, Option<SystemTime>);

/// An extracted file; deleted when the last user drops it.
#[derive(Debug)]
struct Extracted {
    dir: PathBuf,
    path: PathBuf,
}

impl Drop for Extracted {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A file the tools can read. One extracted from an archive stays on disk
/// at least as long as this value lives.
#[derive(Debug, Clone)]
pub struct SourceFile {
    path: PathBuf,
    _extracted: Option<Arc<Extracted>>,
}

impl SourceFile {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl From<PathBuf> for SourceFile {
    fn from(path: PathBuf) -> Self {
        Self { path, _extracted: None }
    }
}

struct Slot {
    stamp: Stamp,
    last_used: Mutex<Instant>,
    /// Locked while extracting, so simultaneous users wait for one copy.
    file: tokio::sync::Mutex<Option<Arc<Extracted>>>,
}

/// This process's own directory of extracted files. The lock file stays
/// locked while the process lives, which tells leftovers of a crashed one
/// from the files of another running instance.
struct Session {
    dir: PathBuf,
    _lock: File,
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub struct Archives {
    bin: String,
    base: PathBuf,
    session: Mutex<Option<Session>>,
    next_id: AtomicU64,
    listings: Mutex<HashMap<PathBuf, (Stamp, Arc<Vec<Member>>)>>,
    slots: Mutex<HashMap<(PathBuf, String), Arc<Slot>>>,
    permits: Semaphore,
}

impl Archives {
    /// `base` is where extracted files go (created when first needed);
    /// what crashed runs left there is removed now.
    pub fn new(bin: String, base: PathBuf) -> Self {
        remove_stale_sessions(&base);
        Self {
            bin,
            base,
            session: Mutex::new(None),
            next_id: AtomicU64::new(0),
            listings: Mutex::default(),
            slots: Mutex::default(),
            permits: Semaphore::new(MAX_EXTRACTIONS),
        }
    }

    /// Whether 7-Zip can be run at all.
    pub async fn is_available(&self) -> bool {
        self.command().arg("i").stdout(Stdio::null()).stderr(Stdio::null()).status().await.is_ok_and(|s| s.success())
    }

    /// Paths of the MKV files inside `archive`, sorted.
    pub async fn list_mkvs(&self, archive: &Path) -> Result<Vec<String>, CoreError> {
        let members = self.members(archive).await?;
        let mut paths: Vec<String> = members.iter().map(|m| m.path.clone()).collect();
        paths.sort();
        Ok(paths)
    }

    /// The file `path` for the tools to read: itself, or with `member` that
    /// MKV file of the archive at `path`, extracted unless it already is.
    pub async fn open(
        &self,
        path: &Path,
        member: Option<&str>,
        on_progress: ProgressSink,
    ) -> Result<SourceFile, CoreError> {
        let Some(member) = member else {
            return Ok(path.to_path_buf().into());
        };
        let stamp = stamp(path)?;
        let slot = {
            let mut slots = self.slots.lock().unwrap();
            let key = (path.to_path_buf(), member.to_string());
            match slots.get(&key).filter(|slot| slot.stamp == stamp) {
                Some(slot) => slot.clone(),
                None => {
                    let slot = Arc::new(Slot {
                        stamp,
                        last_used: Mutex::new(Instant::now()),
                        file: tokio::sync::Mutex::new(None),
                    });
                    slots.insert(key, slot.clone());
                    slot
                }
            }
        };
        let mut file = slot.file.lock().await;
        let extracted = match &*file {
            Some(extracted) => extracted.clone(),
            None => {
                let result = self.extract(path, member, on_progress).await;
                if result.is_err() {
                    // Read afresh next time: a missing volume, say, may
                    // have been added since.
                    self.listings.lock().unwrap().remove(path);
                }
                let extracted = Arc::new(result?);
                *file = Some(extracted.clone());
                extracted
            }
        };
        *slot.last_used.lock().unwrap() = Instant::now();
        Ok(SourceFile { path: extracted.path.clone(), _extracted: Some(extracted) })
    }

    /// Forgets an extracted file nobody needs any more. It's deleted once
    /// the last job reading it is done, and extracted again if asked for.
    pub fn release(&self, archive: &Path, member: &str) {
        self.slots.lock().unwrap().remove(&(archive.to_path_buf(), member.to_string()));
    }

    /// Releases the files not asked for during `idle`.
    pub fn release_idle(&self, idle: Duration) {
        self.slots.lock().unwrap().retain(|_, slot| {
            // Locked: being extracted right now.
            slot.file.try_lock().is_err() || slot.last_used.lock().unwrap().elapsed() < idle
        });
    }

    /// Deletes every extracted file; for when the app exits.
    pub fn clear(&self) {
        self.slots.lock().unwrap().clear();
        self.session.lock().unwrap().take();
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.bin);
        // No stdin: 7-Zip must never wait for a password or an answer.
        command.stdin(Stdio::null()).kill_on_drop(true);
        command
    }

    fn spawn_error(&self, source: std::io::Error) -> CoreError {
        if source.kind() == std::io::ErrorKind::NotFound {
            return CoreError::Archive(
                "opening archives needs 7-Zip: install it (macOS: `brew install sevenzip`, Debian/Ubuntu: \
                 `apt install 7zip 7zip-rar`) or set MKV_7Z_BIN"
                    .into(),
            );
        }
        CoreError::Spawn { program: self.bin.clone(), source }
    }

    /// The MKV files in `archive`, remembered until it changes on disk.
    async fn members(&self, archive: &Path) -> Result<Arc<Vec<Member>>, CoreError> {
        let stamp = stamp(archive)?;
        if let Some((known, members)) = self.listings.lock().unwrap().get(archive) {
            if *known == stamp {
                return Ok(members.clone());
            }
        }
        // `-p`: an empty password, so an encrypted archive fails right away.
        let output = self
            .command()
            .args(["l", "-slt", "-ba", "-sccUTF-8", "-p", "--"])
            .arg(archive)
            .output()
            .await
            .map_err(|e| self.spawn_error(e))?;
        // 1 means a warning, e.g. data after the end of the archive.
        if !matches!(output.status.code(), Some(0 | 1)) {
            return Err(CoreError::Archive(format!(
                "could not read “{}”: {}",
                file_name(archive),
                failure_reason(&output.stderr)
            )));
        }
        let members = Arc::new(parse_listing(&String::from_utf8_lossy(&output.stdout)));
        self.listings.lock().unwrap().insert(archive.to_path_buf(), (stamp, members.clone()));
        Ok(members)
    }

    async fn extract(&self, archive: &Path, member: &str, on_progress: ProgressSink) -> Result<Extracted, CoreError> {
        let _permit = self.permits.acquire().await.expect("never closed");
        // Only what the listing has, so `member` needs no other checks.
        let members = self.members(archive).await?;
        let Some(info) = members.iter().find(|m| m.path == member) else {
            return Err(CoreError::Archive(format!("“{}” has no MKV file “{member}”", file_name(archive))));
        };
        if info.encrypted {
            return Err(CoreError::Archive(format!("“{}” is protected with a password", file_name(archive))));
        }

        let name = member.rsplit('/').next().unwrap_or(member);
        let failed = |reason: String| CoreError::Archive(format!("could not extract “{name}”: {reason}"));
        let extracted = self.reserve(name).map_err(|e| failed(e.to_string()))?;
        tracing::info!(archive = %archive.display(), member, to = %extracted.path.display(), "extracting");

        let mut child = self
            .command()
            // -so: to stdout; -spd: no wildcards; -i!: takes the name
            // literally, even one starting with `-` or `@`.
            .args(["x", "-so", "-spd", "-sccUTF-8", "-p"])
            .arg(format!("-i!{member}"))
            .arg("--")
            .arg(archive)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| self.spawn_error(e))?;
        let mut stdout = child.stdout.take().expect("stdout was piped");
        let mut stderr = child.stderr.take().expect("stderr was piped");
        // Drained alongside, so a full pipe can't block 7-Zip.
        let stderr = tokio::spawn(async move {
            let mut text = Vec::new();
            let _ = stderr.read_to_end(&mut text).await;
            text
        });

        let mut file = tokio::fs::File::create(&extracted.path).await.map_err(|e| failed(e.to_string()))?;
        let mut buffer = vec![0; 1 << 20];
        let (mut written, mut percent) = (0u64, 0u8);
        loop {
            let n = stdout.read(&mut buffer).await.map_err(|e| failed(e.to_string()))?;
            if n == 0 {
                break;
            }
            file.write_all(&buffer[..n]).await.map_err(|e| failed(e.to_string()))?;
            written += n as u64;
            if let Some(size) = info.size.filter(|s| *s > 0) {
                let now = (written.saturating_mul(100) / size).min(100) as u8;
                if now != percent {
                    percent = now;
                    on_progress(percent);
                }
            }
        }
        file.flush().await.map_err(|e| failed(e.to_string()))?;

        let status = child.wait().await.map_err(|e| failed(e.to_string()))?;
        let stderr = stderr.await.unwrap_or_default();
        if !matches!(status.code(), Some(0 | 1)) {
            return Err(failed(failure_reason(&stderr)));
        }
        if info.size.is_some_and(|size| size != written) {
            return Err(failed("the archive is incomplete or damaged".into()));
        }
        Ok(extracted)
    }

    /// A new place for a file called `name`, in its own directory so that
    /// the file can keep that name: naming is derived from it.
    fn reserve(&self, name: &str) -> std::io::Result<Extracted> {
        let mut session = self.session.lock().unwrap();
        if session.is_none() {
            *session = Some(start_session(&self.base)?);
        }
        let root = &session.as_ref().expect("just started").dir;
        let dir = root.join(self.next_id.fetch_add(1, Ordering::Relaxed).to_string());
        std::fs::create_dir(&dir)?;
        Ok(Extracted { path: dir.join(name), dir })
    }
}

fn start_session(base: &Path) -> std::io::Result<Session> {
    std::fs::create_dir_all(base)?;
    let nanos = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let dir = base.join(format!("{SESSION_PREFIX}{}-{nanos}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir)?;
    let lock = File::create(dir.join(LOCK_FILE))?;
    // Where locks aren't supported, only the cleanup after a crash suffers.
    let _ = lock.try_lock();
    Ok(Session { dir, _lock: lock })
}

/// Removes session directories whose process is gone. Anything else in
/// `base` isn't ours and is left alone.
fn remove_stale_sessions(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(SESSION_PREFIX) {
            continue;
        }
        let Ok(lock) = File::open(entry.path().join(LOCK_FILE)) else { continue };
        if lock.try_lock().is_ok() {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn stamp(path: &Path) -> std::io::Result<Stamp> {
    let metadata = std::fs::metadata(path)?;
    Ok((metadata.len(), metadata.modified().ok()))
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// Reads `7zz l -slt -ba`: one block of `Key = Value` lines per member,
/// separated by blank lines. Only MKV files are returned.
fn parse_listing(stdout: &str) -> Vec<Member> {
    let mut members = Vec::new();
    let mut current: Option<Member> = None;
    for line in stdout.lines().chain([""]) {
        if line.is_empty() {
            members.extend(current.take());
        } else if let Some((key, value)) = line.split_once(" = ") {
            match (key, &mut current) {
                ("Path", None) => current = Some(Member { path: value.to_string(), size: None, encrypted: false }),
                ("Size", Some(member)) => member.size = value.trim().parse().ok(),
                ("Encrypted", Some(member)) => member.encrypted = value.trim() == "+",
                _ => {}
            }
        }
    }
    members.retain(|m| is_mkv(&m.path));
    members
}

/// An MKV file's path; not a macOS resource fork (`__MACOSX/._a.mkv`).
fn is_mkv(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.len() > 4 && name.to_ascii_lowercase().ends_with(".mkv") && !name.starts_with("._")
}

/// What went wrong, from 7-Zip's stderr, without the server's paths.
fn failure_reason(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let has = |needle: &str| text.contains(needle);
    if has("Wrong password") || has("encrypted archive") {
        "it is protected with a password".into()
    } else if has("Missing volume") {
        "a volume of the archive is missing".into()
    } else if has("Unsupported Method") {
        "this 7-Zip can't read its compression method".into()
    } else if has("Cannot open the file as") || has("Is not archive") {
        "it is damaged, or this 7-Zip can't read its format".into()
    } else {
        "the archive is incomplete or damaged".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_listings() {
        let listing = "Path = Season 1\nFolder = +\nSize = 0\nEncrypted = -\n\n\
                       Path = Season 1/ep = 1.MKV\nFolder = -\nSize = 25158\nEncrypted = +\nComment = \n\n\
                       Path = __MACOSX/._a.mkv\nSize = 3\n\n\
                       Path = notes.txt\nSize = 3\n\n\
                       Path = a.mkv\nSize = \n";
        assert_eq!(
            parse_listing(listing),
            [
                Member { path: "Season 1/ep = 1.MKV".into(), size: Some(25158), encrypted: true },
                Member { path: "a.mkv".into(), size: None, encrypted: false },
            ]
        );
    }

    #[test]
    fn cleans_up_after_crashed_runs_only() {
        let base = tempfile::tempdir().unwrap();
        let stale = base.path().join("mkv-extract-1-1");
        std::fs::create_dir(&stale).unwrap();
        std::fs::write(stale.join(LOCK_FILE), b"").unwrap();
        std::fs::write(stale.join("big.mkv"), b"x").unwrap();
        let unrelated = base.path().join("holiday.mkv");
        std::fs::write(&unrelated, b"x").unwrap();
        let running = start_session(base.path()).unwrap();

        let _archives = Archives::new("7zz".into(), base.path().to_path_buf());
        assert!(!stale.exists());
        assert!(unrelated.exists());
        assert!(running.dir.exists(), "another instance's files are in use");
    }

    #[tokio::test]
    async fn explains_a_missing_7zip() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.zip");
        std::fs::write(&archive, b"x").unwrap();
        let archives = Archives::new("/nonexistent/7zz".into(), dir.path().join("tmp"));
        assert!(!archives.is_available().await);
        let err = archives.list_mkvs(&archive).await.unwrap_err();
        assert!(err.to_string().contains("needs 7-Zip"), "{err}");
    }
}
