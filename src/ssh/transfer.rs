//! SCP-style upload / download queue with live progress.
//!
//! The job list is driven by the SFTP subsystem rather than the scp protocol,
//! which gives exact byte counts (and therefore real progress bars and transfer
//! rates) for free.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use russh_sftp::client::SftpSession;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::t;

use crate::ssh::client::Connection;
use crate::ssh::sftp;
use crate::util::{remote_join, sanitize_file_name};

/// Which way the bytes flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Upload,
    Download,
}

impl Direction {
    pub fn label(self) -> &'static str {
        match self {
            Direction::Upload => "Upload",
            Direction::Download => "Download",
        }
    }

    pub fn arrow(self) -> &'static str {
        match self {
            Direction::Upload => "\u{2191}",
            Direction::Download => "\u{2193}",
        }
    }
}

/// Where a job is in its lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    Queued,
    Running,
    Done,
    Failed(String),
    Cancelled,
}

impl Default for Phase {
    fn default() -> Self {
        Phase::Queued
    }
}

impl Phase {
    pub fn is_finished(&self) -> bool {
        matches!(self, Phase::Done | Phase::Failed(_) | Phase::Cancelled)
    }

    pub fn label(&self) -> String {
        match self {
            Phase::Queued => t!("queued").into(),
            Phase::Running => t!("transferring").into(),
            Phase::Done => t!("done").into(),
            Phase::Failed(err) => t!("failed: {0}", err),
            Phase::Cancelled => t!("cancelled").into(),
        }
    }
}

/// Live state of a transfer.
#[derive(Debug, Clone)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    pub current: String,
    pub phase: Phase,
    pub started: Instant,
    pub finished: Option<Instant>,
}

impl Default for Progress {
    fn default() -> Self {
        Self {
            done: 0,
            total: 0,
            current: String::new(),
            phase: Phase::Queued,
            started: Instant::now(),
            finished: None,
        }
    }
}

impl Progress {
    pub fn percent(&self) -> f32 {
        if self.total == 0 {
            return match self.phase {
                Phase::Done => 100.0,
                _ => 0.0,
            };
        }
        (self.done as f32 / self.total as f32 * 100.0).min(100.0)
    }

    pub fn rate(&self) -> f64 {
        let end = self.finished.unwrap_or_else(Instant::now);
        let secs = end.duration_since(self.started).as_secs_f64();
        if secs <= 0.0 {
            0.0
        } else {
            self.done as f64 / secs
        }
    }

    pub fn eta(&self) -> f64 {
        let rate = self.rate();
        if rate <= 0.0 || self.done >= self.total {
            return 0.0;
        }
        (self.total - self.done) as f64 / rate
    }
}

/// A single queued transfer.
#[derive(Clone)]
pub struct Job {
    pub id: u64,
    pub direction: Direction,
    pub source: String,
    pub target: String,
    state: Arc<Mutex<Progress>>,
    cancel: Arc<AtomicBool>,
}

impl Job {
    pub fn snapshot(&self) -> Progress {
        self.state.lock().unwrap().clone()
    }

    pub fn percent(&self) -> f32 {
        self.state.lock().unwrap().percent()
    }

    pub fn is_finished(&self) -> bool {
        self.state.lock().unwrap().phase.is_finished()
    }

    /// Request cancellation; the worker notices between chunks.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

/// How many finished transfers the queue keeps before dropping the oldest.
///
/// Uploading a folder adds one job per file, so a session that works with
/// source trees otherwise accumulates a job for every file it ever moved - and
/// the transfers dialog and the SCP pane clone the whole list on every frame.
/// The history is there to say what just happened, not to be an audit log.
const KEEP_FINISHED_JOBS: usize = 200;

/// How deep a recursive copy may go. On download the server decides both the
/// path and the kind of every entry, so a directory that names its own parent
/// would otherwise recurse until the disk filled.
const MAX_TREE_DEPTH: usize = 64;

/// The list of transfers shown in the "Transfers" dialog.
#[derive(Clone, Default)]
pub struct Queue {
    next: Arc<AtomicU64>,
    jobs: Arc<Mutex<Vec<Job>>>,
}

impl Queue {
    pub fn new() -> Self {
        Self::default()
    }

    /// A copy of the list, for drawing.
    ///
    /// `Job` is a handle - two `Arc`s and a couple of small strings - so
    /// cloning the vector is cheap, and the caller gets a snapshot it can walk
    /// without holding the lock while it draws. The clone is still linear in
    /// the number of entries, which is why the list is bounded at
    /// [`KEEP_FINISHED_JOBS`].
    pub fn jobs(&self) -> Vec<Job> {
        self.jobs.lock().unwrap().clone()
    }

    pub fn active(&self) -> usize {
        self.jobs
            .lock()
            .unwrap()
            .iter()
            .filter(|j| !j.is_finished())
            .count()
    }

    pub fn clear_finished(&self) {
        self.jobs.lock().unwrap().retain(|j| !j.is_finished());
    }

    fn push(&self, direction: Direction, source: String, target: String) -> Job {
        let job = Job {
            id: self.next.fetch_add(1, Ordering::Relaxed),
            direction,
            source,
            target,
            state: Arc::new(Mutex::new(Progress::default())),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        {
            let mut jobs = self.jobs.lock().unwrap();
            jobs.push(job.clone());
            // Drop the oldest finished entries once there are more of them
            // than the list is meant to show. A running transfer is never
            // dropped: its progress row is what the user is watching.
            let finished = jobs.iter().filter(|job| job.is_finished()).count();
            if finished > KEEP_FINISHED_JOBS {
                let mut excess = finished - KEEP_FINISHED_JOBS;
                jobs.retain(|job| {
                    if excess > 0 && job.is_finished() {
                        excess -= 1;
                        false
                    } else {
                        true
                    }
                });
            }
        }
        job
    }

    /// Queue a remote path (file or directory) for download into `local_dir`.
    pub fn download(
        &self,
        conn: Connection,
        remote: String,
        local_dir: PathBuf,
        recursive: bool,
    ) -> Job {
        let job = self.push(
            Direction::Download,
            remote.clone(),
            local_dir.display().to_string(),
        );
        let state = job.state.clone();
        let cancel = job.cancel.clone();
        tokio::spawn(async move {
            let (worker_state, worker_cancel) = (state.clone(), cancel.clone());
            run(state, cancel, Direction::Download, async move {
                let sftp = conn.sftp().await?;
                let local_dir = local_dir;
                if recursive {
                    let meta = sftp.symlink_metadata(&remote).await.ok();
                    let is_dir = meta.map(|m| m.is_dir()).unwrap_or(false);
                    if is_dir {
                        let name = crate::util::remote_file_name(&remote);
                        let target = crate::util::unique_local_path(
                            &local_dir.join(sanitize_file_name(&name)),
                        );
                        std::fs::create_dir_all(&target).ok();
                        pull_tree(&sftp, &remote, &target, &worker_state, &worker_cancel, 0).await
                    } else {
                        let name = crate::util::remote_file_name(&remote);
                        let target = crate::util::unique_local_path(
                            &local_dir.join(sanitize_file_name(&name)),
                        );
                        download_file(
                            &sftp,
                            &remote,
                            &target,
                            &worker_state,
                            &worker_cancel,
                            false,
                        )
                        .await
                    }
                } else {
                    let name = crate::util::remote_file_name(&remote);
                    let target =
                        crate::util::unique_local_path(&local_dir.join(sanitize_file_name(&name)));
                    download_file(
                        &sftp,
                        &remote,
                        &target,
                        &worker_state,
                        &worker_cancel,
                        false,
                    )
                    .await
                }
            })
            .await;
        });
        job
    }

    /// Download one remote file to an exact local path the user chose.
    ///
    /// [`Queue::download`] names the copy after the remote file; this keeps the
    /// name picked in the save dialog instead.
    pub fn download_to_file(&self, conn: Connection, remote: String, local: PathBuf) -> Job {
        let job = self.push(
            Direction::Download,
            remote.clone(),
            local.display().to_string(),
        );
        let state = job.state.clone();
        let cancel = job.cancel.clone();
        tokio::spawn(async move {
            let (worker_state, worker_cancel) = (state.clone(), cancel.clone());
            run(state, cancel, Direction::Download, async move {
                let sftp = conn.sftp().await?;
                download_file(&sftp, &remote, &local, &worker_state, &worker_cancel, true).await
            })
            .await;
        });
        job
    }
    /// Queue a local path (file or directory) for upload into `remote_dir`.
    pub fn upload(
        &self,
        conn: Connection,
        local: PathBuf,
        remote_dir: String,
        recursive: bool,
    ) -> Job {
        let job = self.push(
            Direction::Upload,
            local.display().to_string(),
            remote_dir.clone(),
        );
        let state = job.state.clone();
        let cancel = job.cancel.clone();
        tokio::spawn(async move {
            let (worker_state, worker_cancel) = (state.clone(), cancel.clone());
            run(state, cancel, Direction::Upload, async move {
                let sftp = conn.sftp().await?;
                mkdir_all(&sftp, &remote_dir).await?;
                if recursive && local.is_dir() {
                    let target = remote_join(
                        &remote_dir,
                        &local.file_name().unwrap_or_default().to_string_lossy(),
                    );
                    sftp::mkdir(&sftp, &target).await.ok();
                    push_tree(&sftp, &local, &target, &worker_state, &worker_cancel, 0).await
                } else if local.is_dir() {
                    push_tree(&sftp, &local, &remote_dir, &worker_state, &worker_cancel, 0).await
                } else {
                    let target = remote_join(&remote_dir, &file_name(&local));
                    upload_file(&sftp, &local, &target, &worker_state, &worker_cancel).await
                }
            })
            .await;
        });
        job
    }

    /// Queue one independent transfer for every file in a local folder.  The
    /// queue and the UI can therefore show a real progress row per file,
    /// instead of one row whose size is overwritten as recursion advances.
    pub fn upload_files(
        &self,
        conn: Connection,
        local: PathBuf,
        remote_dir: String,
        recursive: bool,
    ) -> Vec<Job> {
        let root = if recursive {
            remote_join(
                &remote_dir,
                &local.file_name().unwrap_or_default().to_string_lossy(),
            )
        } else {
            remote_dir.clone()
        };
        // The walk runs on this thread, so it is bounded: a folder with a
        // hundred thousand files took long enough to look like a freeze before
        // a single byte moved. Past the cap the per-file rows are abandoned and
        // the folder goes as one recursive job, which walks it on the runtime.
        let mut files = Vec::new();
        let walked = collect_local_files(&local, &root, &mut files);
        if files.len() > MAX_PER_FILE_JOBS || walked.is_err() {
            // Either too big to list, or the walk failed: queue the folder as
            // one recursive transfer and let the worker deal with it.
            return vec![self.upload(conn, local, remote_dir, recursive)];
        }
        let jobs: Vec<_> = files
            .iter()
            .map(|file| {
                let job = self.push(
                    Direction::Upload,
                    file.local.display().to_string(),
                    file.remote.clone(),
                );
                let mut state = job.state.lock().unwrap();
                state.total = file.size.unwrap_or(0);
                state.current = file.remote.clone();
                drop(state);
                job
            })
            .collect();
        let workers = jobs.clone();
        tokio::spawn(async move {
            // Keep the folder's transfers sequential, just as tree uploads
            // were before, while exposing every queued file independently.
            for (file, job) in files.into_iter().zip(workers) {
                run(
                    job.state.clone(),
                    job.cancel.clone(),
                    Direction::Upload,
                    async {
                        let sftp = conn.sftp().await?;
                        if file.size.is_none() {
                            mkdir_all(&sftp, &file.remote).await
                        } else {
                            mkdir_all(&sftp, &crate::util::remote_parent(&file.remote)).await?;
                            upload_file(&sftp, &file.local, &file.remote, &job.state, &job.cancel)
                                .await
                        }
                    },
                )
                .await;
            }
        });
        jobs
    }
}

/// SFTP has no `mkdir -p`, so walk down from the first existing ancestor.
async fn mkdir_all(sftp: &SftpSession, dir: &str) -> Result<()> {
    let mut missing: Vec<String> = Vec::new();
    let mut current = crate::util::remote_clean(dir);
    loop {
        if current == "/" || current == "." || current.is_empty() {
            break;
        }
        if sftp.metadata(&current).await.is_ok() {
            break;
        }
        missing.push(current.clone());
        let parent = crate::util::remote_parent(&current);
        if parent == current {
            break;
        }
        current = parent;
    }
    for path in missing.iter().rev() {
        match sftp::mkdir(sftp, path).await {
            Ok(()) => {}
            // A parallel job may have created it in the meantime.
            Err(err) if sftp.metadata(path).await.is_err() => return Err(err),
            Err(_) => {}
        }
    }
    Ok(())
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into())
}

struct UploadFile {
    local: PathBuf,
    remote: String,
    /// `None` is an empty directory, which still needs to be created.
    size: Option<u64>,
}

/// How many files may be listed as individual jobs before a folder is sent as
/// one recursive transfer instead.
///
/// A per-file progress row is worth having; a hundred thousand of them is not,
/// and building that list costs a full recursive walk on the UI thread before
/// any transfer starts.
const MAX_PER_FILE_JOBS: usize = 2_000;

fn collect_local_files(dir: &Path, remote_dir: &str, out: &mut Vec<UploadFile>) -> Result<()> {
    collect_local_files_bounded(dir, remote_dir, out, 0)
}

/// Keep one entry beyond the cap so `upload_files` can distinguish an
/// oversized tree from a complete plan of exactly [`MAX_PER_FILE_JOBS`].
fn collect_local_files_bounded(
    dir: &Path,
    remote_dir: &str,
    out: &mut Vec<UploadFile>,
    depth: usize,
) -> Result<()> {
    // A symlink loop would otherwise recurse until the stack runs out.
    if depth > 64 {
        anyhow::bail!("folder is nested more than 64 levels deep");
    }
    if out.len() > MAX_PER_FILE_JOBS {
        return Ok(());
    }
    let mut entries = std::fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    if entries.is_empty() {
        out.push(UploadFile {
            local: dir.to_path_buf(),
            remote: remote_dir.to_owned(),
            size: None,
        });
    }
    for entry in entries {
        // Checked per entry, not only on the way in: a folder with one
        // thousand-level-deep branch would otherwise fan out past the cap while
        // each individual call looked small.
        if out.len() > MAX_PER_FILE_JOBS {
            return Ok(());
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let remote = remote_join(remote_dir, &name);
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            collect_local_files_bounded(&path, &remote, out, depth + 1)?;
        } else {
            out.push(UploadFile {
                local: path,
                remote,
                size: Some(metadata.len()),
            });
        }
    }
    Ok(())
}

async fn run<F>(state: Arc<Mutex<Progress>>, cancel: Arc<AtomicBool>, direction: Direction, fut: F)
where
    F: std::future::Future<Output = Result<()>>,
{
    {
        let mut p = state.lock().unwrap();
        p.phase = Phase::Running;
        p.started = Instant::now();
    }
    if cancel.load(Ordering::Relaxed) {
        state.lock().unwrap().phase = Phase::Cancelled;
        return;
    }
    log::debug!("{direction:?} starting");
    match fut.await {
        Ok(()) => {
            // The future only returns Ok after its commit point. A cancel that
            // raced with the final rename did not undo the write, so reporting
            // Cancelled here would be a lie.
            let mut p = state.lock().unwrap();
            p.phase = Phase::Done;
            p.finished = Some(Instant::now());
        }
        Err(err) => {
            let mut p = state.lock().unwrap();
            p.phase = if cancel.load(Ordering::Relaxed) {
                Phase::Cancelled
            } else {
                Phase::Failed(format!("{err:#}"))
            };
            p.finished = Some(Instant::now());
            log::warn!("transfer failed: {err:#}");
        }
    }
}

async fn download_file(
    sftp: &SftpSession,
    remote: &str,
    local: &Path,
    state: &Arc<Mutex<Progress>>,
    cancel: &Arc<AtomicBool>,
    replace: bool,
) -> Result<()> {
    let src = sftp::open_read(sftp, remote).await?;
    let total = src.metadata().await.map(|m| m.len()).unwrap_or(0);
    receive_download(src, remote, local, total, state, cancel, replace).await
}

async fn receive_download(
    mut src: impl tokio::io::AsyncRead + Unpin,
    remote: &str,
    local: &Path,
    total: u64,
    state: &Arc<Mutex<Progress>>,
    cancel: &Arc<AtomicBool>,
    replace: bool,
) -> Result<()> {
    let parent = local
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    // Keep an existing download intact on cancellation, disconnect or write failure.
    // Stage beside the destination so the final rename stays on one filesystem.
    let (staged, path) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
    let mut file = tokio::fs::File::from_std(staged);
    match tokio::fs::symlink_metadata(local).await {
        Ok(metadata) => {
            if !metadata.is_file() || metadata.permissions().readonly() {
                bail!(
                    "cannot replace {}: expected a writable regular file",
                    local.display()
                );
            }
            // Keep the original access check when replacement uses a rename.
            tokio::fs::OpenOptions::new()
                .write(true)
                .open(local)
                .await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(std::fs::Permissions::from_mode(
                    metadata.permissions().mode() & 0o777,
                ))
                .await?;
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    {
        let mut p = state.lock().unwrap();
        // Once per file, not once per read: a multi-chunk file would otherwise
        // keep increasing its own denominator.
        p.total = p.total.saturating_add(total);
        p.current = remote.to_string();
    }
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let n = src.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).await?;
        state.lock().unwrap().done += n as u64;
    }
    file.flush().await?;
    drop(file);
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    if replace {
        path.persist(local)?;
    } else {
        // Automatic names must never overwrite a file another task created
        // after `unique_local_path` looked. The caller can choose a new name.
        path.persist_noclobber(local).map_err(|err| err.error)?;
    }
    Ok(())
}

async fn upload_file(
    sftp: &SftpSession,
    local: &Path,
    remote: &str,
    state: &Arc<Mutex<Progress>>,
    cancel: &Arc<AtomicBool>,
) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        bail!("cancelled");
    }
    let meta = tokio::fs::metadata(local).await?;
    let mut file = tokio::fs::File::open(local).await?;
    let target = sftp::lstat_opt(sftp, remote).await?;
    if let Some(target) = &target {
        if target.kind != sftp::Kind::File {
            bail!("refusing to replace a non-regular file at {remote}");
        }
    }
    // Preserve a legitimate 0000 mode; only a missing target gets 0600.
    let mode = target
        .as_ref()
        .map(|target| target.mode & 0o777)
        .unwrap_or(0o600);
    let temp = remote_upload_temp(remote);
    let mut dst = sftp::open_new(sftp, &temp, mode).await?;
    if mode != 0 {
        if let Err(err) = sftp::set_mode(sftp, &temp, mode).await {
            drop(dst);
            let _ = sftp.remove_file(&temp).await;
            return Err(err.context(format!("setting permissions on {temp}")));
        }
    }
    async fn cleanup(sftp: &SftpSession, temp: &str) {
        let _ = sftp.remove_file(temp).await;
    }
    {
        let mut p = state.lock().unwrap();
        p.total = p.total.saturating_add(meta.len());
        p.current = remote.to_string();
    }
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(dst);
            cleanup(sftp, &temp).await;
            bail!("cancelled");
        }
        let n = match file.read(&mut buf).await {
            Ok(n) => n,
            Err(err) => {
                drop(dst);
                cleanup(sftp, &temp).await;
                return Err(err.into());
            }
        };
        if n == 0 {
            break;
        }
        if let Err(err) = dst.write_all(&buf[..n]).await {
            drop(dst);
            cleanup(sftp, &temp).await;
            return Err(err.into());
        }
        state.lock().unwrap().done += n as u64;
    }
    match tokio::time::timeout(Duration::from_secs(30), dst.flush()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            drop(dst);
            cleanup(sftp, &temp).await;
            return Err(err.into());
        }
        Err(err) => {
            drop(dst);
            cleanup(sftp, &temp).await;
            bail!("upload flush timed out: {err}");
        }
    }
    // `shutdown` waits for outstanding writes and sends CLOSE; its error must
    // not be discarded, or a damaged upload is reported as success.
    match tokio::time::timeout(Duration::from_secs(30), dst.shutdown()).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            drop(dst);
            cleanup(sftp, &temp).await;
            return Err(err.into());
        }
        Err(err) => {
            drop(dst);
            cleanup(sftp, &temp).await;
            bail!("upload close timed out: {err}");
        }
    }
    drop(dst);
    if cancel.load(Ordering::Relaxed) {
        cleanup(sftp, &temp).await;
        bail!("cancelled");
    }
    // Ordinary SFTP v3 RENAME refuses to replace an existing target on
    // OpenSSH, so move the old file aside first and restore it if the second
    // rename fails. The temporary keeps the original mode.
    if target.is_some() {
        let backup = remote_upload_backup(remote);
        if let Err(err) = sftp::rename(sftp, remote, &backup).await {
            return Err(err.context(format!(
                "could not move the old {remote} aside; the uploaded copy is at {temp}"
            )));
        }
        if let Err(err) =
            tokio::time::timeout(Duration::from_secs(30), sftp::rename(sftp, &temp, remote))
                .await
                .map_err(|err| anyhow::anyhow!("upload replace timed out: {err}"))
                .and_then(|result| result)
        {
            let restored = sftp::rename(sftp, &backup, remote).await;
            return Err(err.context(format!(
                "could not replace {remote}; the old copy is at {backup} and the uploaded copy at {temp} (restore: {restored:?})"
            )));
        }
        if let Err(err) = sftp.remove_file(&backup).await {
            log::warn!("uploaded {remote} but could not remove backup {backup}: {err}");
        }
    } else if let Err(err) =
        tokio::time::timeout(Duration::from_secs(30), sftp::rename(sftp, &temp, remote))
            .await
            .map_err(|err| anyhow::anyhow!("upload replace timed out: {err}"))
            .and_then(|result| result)
    {
        return Err(err.context(format!(
            "could not commit {remote}; the uploaded copy is at {temp}"
        )));
    }
    Ok(())
}

/// A short sibling path for the staged upload.
fn remote_upload_temp(remote: &str) -> String {
    crate::util::remote_join(
        &crate::util::remote_parent(remote),
        &format!(".myterm-upload-{}", uuid::Uuid::new_v4().simple()),
    )
}

fn remote_upload_backup(remote: &str) -> String {
    crate::util::remote_join(
        &crate::util::remote_parent(remote),
        &format!(".myterm-backup-{}", uuid::Uuid::new_v4().simple()),
    )
}

async fn pull_tree(
    sftp: &SftpSession,
    remote: &str,
    local_dir: &Path,
    state: &Arc<Mutex<Progress>>,
    cancel: &Arc<AtomicBool>,
    depth: usize,
) -> Result<()> {
    if depth > MAX_TREE_DEPTH {
        bail!("remote folder is nested more than {MAX_TREE_DEPTH} levels deep");
    }
    let (entries, truncated) =
        sftp::list_with_status_cancellable(sftp, remote, Some(cancel.as_ref())).await?;
    if truncated {
        bail!("remote folder has more than 10,000 entries; copy aborted");
    }
    let mut skipped_links = 0usize;
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        // A link can point at the directory being walked, or at `/`, so a
        // directory link is skipped: following it is the one choice that
        // cannot be made loop-safe. A link to a file is copied through the
        // link path, which the server resolves to the target's contents.
        if entry.kind == sftp::Kind::Symlink {
            match sftp::stat_target(sftp, &entry.path).await {
                Ok(target) if target.kind == sftp::Kind::File => {}
                Ok(target) if target.kind == sftp::Kind::Directory => {
                    skipped_links += 1;
                    continue;
                }
                Ok(_) => {
                    // A link to a fifo or device must not be opened: some
                    // targets never reach EOF.
                    log::warn!(
                        "skipping symbolic link {} to a non-regular target",
                        entry.path
                    );
                    skipped_links += 1;
                    continue;
                }
                Err(err) => {
                    log::warn!("skipping unreadable symbolic link {}: {err:#}", entry.path);
                    skipped_links += 1;
                    continue;
                }
            }
        }
        let target =
            crate::util::unique_local_path(&local_dir.join(sanitize_file_name(&entry.name)));
        if entry.is_dir() {
            std::fs::create_dir_all(&target).ok();
            Box::pin(pull_tree(
                sftp,
                &entry.path,
                &target,
                state,
                cancel,
                depth + 1,
            ))
            .await?;
        } else {
            download_file(sftp, &entry.path, &target, state, cancel, false).await?;
        }
    }
    if skipped_links != 0 {
        log::warn!(
            "skipped {skipped_links} symbolic link(s) to directories, non-regular targets or unreadable links while copying {remote}; following directory links is not loop-safe"
        );
    }
    Ok(())
}

async fn push_tree(
    sftp: &SftpSession,
    local_dir: &Path,
    remote_dir: &str,
    state: &Arc<Mutex<Progress>>,
    cancel: &Arc<AtomicBool>,
    depth: usize,
) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(local_dir)?
        .filter_map(|e| e.ok())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    if depth > MAX_TREE_DEPTH {
        bail!("folder is nested more than {MAX_TREE_DEPTH} levels deep");
    }
    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let target = remote_join(remote_dir, &name);
        // A link can point at the directory being walked, or at `/`. Skipping
        // links is the only loop-safe choice here; following them also let a
        // local tree escape the folder the user selected.
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if metadata.file_type().is_symlink() {
            continue;
        }
        if metadata.is_dir() {
            sftp::mkdir(sftp, &target).await.ok();
            Box::pin(push_tree(sftp, &path, &target, state, cancel, depth + 1)).await?;
        } else {
            upload_file(sftp, &path, &target, state, cancel).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interrupted_download_preserves_the_previous_file() {
        struct Disconnect;
        impl tokio::io::AsyncRead for Disconnect {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::ErrorKind::ConnectionReset.into()))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("report");
        std::fs::write(&dst, b"previous").unwrap();
        let state = Arc::new(Mutex::new(Progress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        let partial = (&b"incomplete"[..]).chain(Disconnect);
        assert!(
            receive_download(partial, "/report", &dst, 20, &state, &cancel, true)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"previous");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);

        cancel.store(true, Ordering::Relaxed);
        assert!(
            receive_download(&b"new"[..], "/report", &dst, 3, &state, &cancel, true)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"previous");
        cancel.store(false, Ordering::Relaxed);
        receive_download(&b"new"[..], "/report", &dst, 3, &state, &cancel, true)
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn an_automatic_download_never_clobbers_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("report");
        std::fs::write(&dst, b"previous").unwrap();
        let state = Arc::new(Mutex::new(Progress::default()));
        let cancel = Arc::new(AtomicBool::new(false));
        assert!(
            receive_download(&b"new"[..], "/report", &dst, 3, &state, &cancel, false)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&dst).unwrap(), b"previous");
        assert_eq!(state.lock().unwrap().total, 3, "total was counted twice");
    }

    #[test]
    fn the_upload_walk_distinguishes_a_full_plan_from_an_oversized_tree() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..MAX_PER_FILE_JOBS {
            std::fs::write(dir.path().join(format!("f{index:05}")), b"x").unwrap();
        }
        let mut files = Vec::new();
        collect_local_files(dir.path(), "/dest", &mut files).unwrap();
        assert_eq!(files.len(), MAX_PER_FILE_JOBS);

        // Cross the boundary inside the last directory, then stop the walk.
        let nested = dir.path().join("z");
        std::fs::create_dir(&nested).unwrap();
        for name in ["a", "b"] {
            std::fs::write(nested.join(name), b"x").unwrap();
        }
        files.clear();
        collect_local_files(dir.path(), "/dest", &mut files).unwrap();
        assert_eq!(files.len(), MAX_PER_FILE_JOBS + 1);
    }

    #[test]
    fn an_upload_is_staged_beside_its_target() {
        let temp = remote_upload_temp("/srv/data/report.txt");
        assert!(temp.starts_with("/srv/data/.myterm-upload-"), "{temp}");
        // A long original name must not push the staging leaf over NAME_MAX.
        let long = format!("/srv/data/{}.txt", "x".repeat(230));
        assert!(remote_upload_temp(&long).len() < 80);
        assert_ne!(temp, remote_upload_temp("/srv/data/report.txt"));
    }

    #[test]
    fn folder_upload_lists_every_file_with_its_own_size_and_keeps_empty_dirs() {
        let dir = std::env::temp_dir().join(format!(
            "myterm-upload-plan-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join("nested/empty")).unwrap();
        std::fs::write(dir.join("a.txt"), b"abc").unwrap();
        std::fs::write(dir.join("nested/b.txt"), b"1234567").unwrap();
        std::fs::write(dir.join("zero.txt"), b"").unwrap();
        let mut files = Vec::new();
        collect_local_files(&dir, "/dest/folder", &mut files).unwrap();
        let planned: Vec<_> = files
            .iter()
            .map(|file| (file.remote.as_str(), file.size))
            .collect();
        assert_eq!(
            planned,
            vec![
                ("/dest/folder/a.txt", Some(3)),
                ("/dest/folder/nested/b.txt", Some(7)),
                ("/dest/folder/nested/empty", None),
                ("/dest/folder/zero.txt", Some(0)),
            ]
        );
        assert_eq!(files.iter().filter_map(|file| file.size).sum::<u64>(), 10);
        let missing = dir.join("missing");
        assert!(collect_local_files(&missing, "/dest/missing", &mut Vec::new()).is_err());
        std::fs::remove_file(dir.join("a.txt")).unwrap();
        std::fs::remove_file(dir.join("zero.txt")).unwrap();
        std::fs::remove_file(dir.join("nested/b.txt")).unwrap();
        std::fs::remove_dir(dir.join("nested/empty")).unwrap();
        std::fs::remove_dir(dir.join("nested")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
