use std::collections::VecDeque;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{
    error::Error,
    fs::{File, Metadata, ReadDir},
    rawsession::{Limits, SftpResult},
    RawSftpSession,
};
use crate::{
    client::Config,
    extensions::{self, Statvfs},
    protocol::{FileAttributes, OpenFlags, Packet, StatusCode},
};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Features {
    pub hardlink: bool,
    pub fsync: bool,
    pub statvfs: bool,
    pub expand_path: bool,
    pub limits: Option<Limits>,
    pub max_concurrent_reads: usize,
    pub max_concurrent_writes: usize,
    pub max_write_packet_len: u32,
    pub max_packet_len: u32,
}

/// High-level SFTP implementation for easy interaction with a remote file system.
/// Contains most methods similar to the native [filesystem](std::fs)
pub struct SftpSession {
    session: Arc<RawSftpSession>,
    features: Features,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

/// Sends CLOSE if a directory-listing future is dropped or cancelled.
///
/// `close_nowait` only queues the packet and updates the handle count; it does
/// not wait for a reply, which makes it usable from `Drop`.
struct DirCloseGuard {
    session: Arc<RawSftpSession>,
    handle: Option<String>,
}

impl Drop for DirCloseGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            let _ = self.session.close_nowait(handle);
        }
    }
}

impl SftpSession {
    /// Creates a new session by initializing the protocol and extensions
    pub async fn new<S>(stream: S) -> SftpResult<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::new_with_config(stream, Config::default()).await
    }

    /// Creates a new session with custom configuration
    pub async fn new_with_config<S>(stream: S, cfg: Config) -> SftpResult<Self>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let max_concurrent_reads = cfg.max_concurrent_reads.max(1);
        let max_concurrent_writes = cfg.max_concurrent_writes.max(1);
        let max_write_packet_len = cfg.max_write_packet_len;
        let max_packet_len = cfg.max_packet_len;
        let mut session = RawSftpSession::new_with_config(stream, cfg);

        let version = session.init().await?;
        let has_extension = |name, ver| version.extensions.get(name).is_some_and(|v| v == ver);

        let mut features = Features {
            hardlink: has_extension(extensions::HARDLINK, "1"),
            fsync: has_extension(extensions::FSYNC, "1"),
            statvfs: has_extension(extensions::STATVFS, "2"),
            expand_path: has_extension(extensions::EXPAND_PATH, "1"),
            limits: None,
            max_concurrent_reads,
            max_concurrent_writes,
            max_write_packet_len,
            max_packet_len,
        };

        if has_extension(extensions::LIMITS, "1") {
            let limits = Limits::from(session.limits().await?);
            session.set_limits(limits);
            features.limits = Some(limits);
            if let Some(plen) = limits.packet_len {
                features.max_packet_len = (plen as u32).min(max_packet_len);
            }
        }

        Ok(Self {
            session: Arc::new(session),
            features,
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    /// Set the maximum response time in seconds.
    /// Default: 10 seconds
    pub fn set_timeout(&self, secs: u64) {
        self.session.set_timeout(secs);
    }

    /// Closes the inner channel stream.
    pub async fn close(&self) -> SftpResult<()> {
        self.session.close_session()
    }

    /// Attempts to open a file in read-only mode.
    pub async fn open<T: Into<String>>(&self, filename: T) -> SftpResult<File> {
        self.open_with_flags(filename, OpenFlags::READ).await
    }

    /// Opens a file in write-only mode.
    ///
    /// This function will create a file if it does not exist, and will truncate it if it does.
    pub async fn create<T: Into<String>>(&self, filename: T) -> SftpResult<File> {
        self.open_with_flags(
            filename,
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
        )
        .await
    }

    /// Attempts to open or create the file in the specified mode
    pub async fn open_with_flags<T: Into<String>>(
        &self,
        filename: T,
        flags: OpenFlags,
    ) -> SftpResult<File> {
        self.open_with_flags_and_attributes(filename, flags, FileAttributes::empty())
            .await
    }

    /// Attempts to open or create the file in the specified mode and with specified file attributes
    pub async fn open_with_flags_and_attributes<T: Into<String>>(
        &self,
        filename: T,
        flags: OpenFlags,
        attributes: FileAttributes,
    ) -> SftpResult<File> {
        let handle = self.session.open(filename, flags, attributes).await?.handle;
        Ok(File::new(self.session.clone(), handle, self.features))
    }

    /// Requests the remote party for the absolute from the relative path.
    pub async fn canonicalize<T: Into<String>>(&self, path: T) -> SftpResult<String> {
        let name = self.session.realpath(path).await?;
        match name.files.first() {
            Some(file) => Ok(file.filename.to_owned()),
            None => Err(Error::UnexpectedBehavior("no file".to_owned())),
        }
    }

    /// Creates a new empty directory.
    pub async fn create_dir<T: Into<String>>(&self, path: T) -> SftpResult<()> {
        self.session
            .mkdir(path, FileAttributes::empty())
            .await
            .map(|_| ())
    }

    /// Reads the contents of a file located at the specified path to the end.
    pub async fn read<P: Into<String>>(&self, path: P) -> SftpResult<Vec<u8>> {
        let mut file = self.open(path).await?;
        let mut buffer = Vec::new();

        file.read_to_end(&mut buffer).await?;
        file.close().await?;

        Ok(buffer)
    }

    /// Writes the contents to a file whose path is specified.
    pub async fn write<P: Into<String>>(&self, path: P, data: &[u8]) -> SftpResult<()> {
        let mut file = self.open_with_flags(path, OpenFlags::WRITE).await?;
        file.write_all(data).await?;
        file.close().await?;
        Ok(())
    }

    /// Checks a file or folder exists at the specified path
    pub async fn try_exists<P: Into<String>>(&self, path: P) -> SftpResult<bool> {
        match self.metadata(path).await {
            Ok(_) => Ok(true),
            Err(Error::Status(status)) if status.status_code == StatusCode::NoSuchFile => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Whether this subsystem was closed because a late HANDLE could not be
    /// recovered. The connection actor can then create a fresh subsystem.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// OPENDIR whose late HANDLE is closed if the caller is cancelled before
    /// receiving it. A plain `.await` drops the request future and leaves a
    /// server-side directory handle with no owner.
    async fn opendir_guarded(&self, path: String) -> SftpResult<DirCloseGuard> {
        let session = self.session.clone();
        let closed = self.closed.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let result = session.opendir(path).await;
            if matches!(result, Err(Error::Timeout)) {
                // The timed-out request forgot its id, so a late HANDLE can
                // no longer be attributed. Close the subsystem and let the
                // connection actor create a fresh one.
                let _ = session.close_session();
                closed.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            match result {
                Ok(handle) => {
                    // Send the guard itself. If the receiver is gone, dropping
                    // it closes the late HANDLE instead of leaking it.
                    let guard = DirCloseGuard {
                        session,
                        handle: Some(handle.handle),
                    };
                    let _ = tx.send(Ok(guard));
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                }
            }
        });
        match rx.await {
            Ok(result) => result,
            Err(_) => Err(Error::UnexpectedBehavior(
                "opening the directory ended unexpectedly".into(),
            )),
        }
    }

    /// Read at most `max` visible entries and report whether the directory
    /// had more.
    ///
    /// The upstream `read_dir` collects the whole directory before returning,
    /// which lets a remote server choose the client's memory use. Browsers and
    /// recursive copy/delete callers cap the list and use the flag to avoid
    /// treating a partial listing as complete.
    ///
    /// `.` and `..` do not count towards `max`; a directory with exactly
    /// `max` real entries is not truncated just because the server also sent
    /// its dot entries. The handle is closed on every exit, including a
    /// mid-listing error or a server that keeps returning empty NAME pages.
    pub async fn read_dir_limited<P: Into<String>>(
        &self,
        path: P,
        max: usize,
    ) -> SftpResult<(ReadDir, bool)> {
        self.read_dir_limited_cancellable(path, max, None).await
    }

    /// `read_dir_limited` with a cooperative cancellation flag checked between
    /// pages. A cancelled future still runs the close guard.
    pub async fn read_dir_limited_cancellable<P: Into<String>>(
        &self,
        path: P,
        max: usize,
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> SftpResult<(ReadDir, bool)> {
        const MAX_EMPTY_PAGES: usize = 1024;
        const MAX_LIST_BYTES: usize = 16 * 1024 * 1024;
        const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
        const LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
        let deadline = std::time::Instant::now() + LIST_TIMEOUT;
        let path: String = path.into();
        let parent = Arc::from(path.as_str());
        let mut close_guard = self.opendir_guarded(path).await?;
        let handle = close_guard
            .handle
            .clone()
            .ok_or_else(|| Error::UnexpectedBehavior("directory handle missing".into()))?;
        let mut files = VecDeque::new();
        let mut kept_bytes = 0usize;
        let mut truncated = false;
        let mut empty_pages = 0usize;
        let outcome = loop {
            if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed)) {
                break Err(Error::UnexpectedBehavior("cancelled".into()));
            }
            if std::time::Instant::now() >= deadline {
                break Err(Error::Timeout);
            }
            let page = match tokio::time::timeout(
                READ_TIMEOUT,
                self.session.readdir(handle.as_str()),
            )
            .await
            {
                Ok(result) => result,
                Err(_) => break Err(Error::Timeout),
            };
            match page {
                Ok(name) => {
                    let mut progressed = false;
                    for entry in name.files {
                        if entry.filename == "." || entry.filename == ".." {
                            continue;
                        }
                        progressed = true;
                        let cost = entry.filename.len().saturating_add(256);
                        if files.len() >= max
                            || kept_bytes.saturating_add(cost) > MAX_LIST_BYTES
                        {
                            truncated = true;
                            break;
                        }
                        kept_bytes = kept_bytes.saturating_add(cost);
                        files.push_back((entry.filename, entry.attrs));
                    }
                    if truncated {
                        break Ok(());
                    }
                    if progressed {
                        empty_pages = 0;
                    } else {
                        // A page containing only dot entries is no progress.
                        // Counting raw empty pages let a server reset the
                        // guard with `.`/`..` pages indefinitely.
                        empty_pages += 1;
                        if empty_pages >= MAX_EMPTY_PAGES {
                            break Err(Error::UnexpectedBehavior(
                                "directory listing made no progress".into(),
                            ));
                        }
                    }
                }
                Err(Error::Status(status)) if status.status_code == StatusCode::Eof => {
                    break Ok(());
                }
                Err(err) => break Err(err),
            }
        };
        // Close even when reading failed; the raw session counted this handle
        // when OPENDIR succeeded, and a long-lived connection would otherwise
        // leak one per failed listing. Bound the wait: a server that never
        // answers CLOSE must not park the listing task for ever.
        // `close` queues CLOSE before awaiting the reply. Call `close_nowait`
        // ourselves so the guard can be disarmed exactly once the packet is
        // queued; timing the reply out must not send a second CLOSE (which
        // would decrement the handle count twice).
        let closed: SftpResult<()> = match self.session.close_nowait(handle) {
            Ok(request) => {
                close_guard.handle = None;
                match tokio::time::timeout(std::time::Duration::from_secs(5), request).await {
                    Ok(Ok(Packet::Status(status)))
                        if status.status_code == StatusCode::Ok =>
                    {
                        Ok(())
                    }
                    Ok(Ok(Packet::Status(status))) => Err(Error::Status(status)),
                    Ok(Ok(_)) => Err(Error::UnexpectedPacket),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(Error::Timeout),
                }
            }
            Err(err) => Err(err),
        };
        match outcome {
            Ok(()) => {
                closed?;
                Ok((ReadDir { parent, entries: files }, truncated))
            }
            Err(err) => {
                if let Err(close_err) = closed {
                    log::debug!("closing a failed directory listing: {close_err}");
                }
                Err(err)
            }
        }
    }

    /// Returns an iterator over the entries within a directory.
    pub async fn read_dir<P: Into<String>>(&self, path: P) -> SftpResult<ReadDir> {
        let path: String = path.into();
        let parent = Arc::from(path.as_str());

        let handle = self.session.opendir(path).await?.handle;
        let mut files = vec![];

        loop {
            match self.session.readdir(handle.as_str()).await {
                Ok(name) => {
                    files = name
                        .files
                        .into_iter()
                        .map(|f| (f.filename, f.attrs))
                        .chain(files)
                        .collect();
                }
                Err(Error::Status(status)) if status.status_code == StatusCode::Eof => break,
                Err(err) => return Err(err),
            }
        }

        self.session.close(handle).await?;

        Ok(ReadDir {
            parent,
            entries: files.into(),
        })
    }

    /// Reads a symbolic link, returning the file that the link points to.
    pub async fn read_link<P: Into<String>>(&self, path: P) -> SftpResult<String> {
        let name = self.session.readlink(path).await?;
        match name.files.first() {
            Some(file) => Ok(file.filename.to_owned()),
            None => Err(Error::UnexpectedBehavior("no file".to_owned())),
        }
    }

    /// Removes the specified folder.
    pub async fn remove_dir<P: Into<String>>(&self, path: P) -> SftpResult<()> {
        self.session.rmdir(path).await.map(|_| ())
    }

    /// Removes the specified file.
    pub async fn remove_file<T: Into<String>>(&self, filename: T) -> SftpResult<()> {
        self.session.remove(filename).await.map(|_| ())
    }

    /// Rename a file or directory to a new name.
    pub async fn rename<O, N>(&self, oldpath: O, newpath: N) -> SftpResult<()>
    where
        O: Into<String>,
        N: Into<String>,
    {
        self.session.rename(oldpath, newpath).await.map(|_| ())
    }

    /// Creates a symlink of the specified target.
    pub async fn symlink<P, T>(&self, path: P, target: T) -> SftpResult<()>
    where
        P: Into<String>,
        T: Into<String>,
    {
        self.session.symlink(path, target).await.map(|_| ())
    }

    /// Queries metadata about the remote file.
    pub async fn metadata<P: Into<String>>(&self, path: P) -> SftpResult<Metadata> {
        Ok(self.session.stat(path).await?.attrs)
    }

    /// Sets metadata for a remote file.
    pub async fn set_metadata<P: Into<String>>(
        &self,
        path: P,
        metadata: Metadata,
    ) -> Result<(), Error> {
        self.session.setstat(path, metadata).await.map(|_| ())
    }

    pub async fn symlink_metadata<P: Into<String>>(&self, path: P) -> SftpResult<Metadata> {
        Ok(self.session.lstat(path).await?.attrs)
    }

    pub async fn hardlink<O, N>(&self, oldpath: O, newpath: N) -> SftpResult<bool>
    where
        O: Into<String>,
        N: Into<String>,
    {
        if !self.features.hardlink {
            return Ok(false);
        }

        self.session.hardlink(oldpath, newpath).await.map(|_| true)
    }

    /// Performs a statvfs on the remote file system path.
    /// Returns `Ok(None)` if the remote SFTP server does not support `statvfs@openssh.com` extension v2.
    pub async fn fs_info<P: Into<String>>(&self, path: P) -> SftpResult<Option<Statvfs>> {
        if !self.features.statvfs {
            return Ok(None);
        }

        self.session.statvfs(path).await.map(Some)
    }

    /// Expands a `~`/`~user`-prefixed or relative path and returns its canonicalized absolute form.
    /// Returns `Ok(None)` if the remote SFTP server does not support `expand-path@openssh.com` extension v1.
    pub async fn expand_path<P: Into<String>>(&self, path: P) -> SftpResult<Option<String>> {
        if !self.features.expand_path {
            return Ok(None);
        }

        let name = self.session.expand_path(path).await?;
        match name.files.first() {
            Some(file) => Ok(Some(file.filename.to_owned())),
            None => Err(Error::UnexpectedBehavior("no file".to_owned())),
        }
    }
}
