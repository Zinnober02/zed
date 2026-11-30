//! OHOS file access for picked documents.
//!
//! The document picker hands back `file://docs` URIs and descriptors rather than
//! ordinary paths, and the HAP sandbox cannot open those paths directly, so
//! paths that come out of the picker are tagged:
//!
//! * `dir:<uri>`  - a picked directory, listed through the host.
//! * `file:<uri>` - a file inside a picked directory, opened by URI.
//! * `fd:<fd>`    - a file the host already opened for the picker.
//!
//! `OhosFs` decodes those tags and delegates everything else to the real
//! filesystem. The host entry points are injected at startup so this crate does
//! not depend on the platform backend. They are asynchronous because the host
//! bridge enters the ArkUI JavaScript VM, which only the UI thread may do.
//!
//! Zed's worktree keeps relative paths and rebuilds absolute ones with
//! `root.join(relative)`, so a file under a picked directory arrives as
//! `dir:<root uri>/<name>` rather than the tagged path `read_dir` produced.
//! The listing therefore records what it learned in `picked`, keyed by the same
//! joined path, and later lookups resolve through that map.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
};

use anyhow::{Result, anyhow};
use async_tar::Archive;
use futures::{AsyncRead, Stream, future::BoxFuture, stream};
use git::repository::GitRepository;
use rope::Rope;
use text::LineEnding;

use crate::{
    CopyOptions, CreateOptions, FileHandle, FileLock, FileLockKind, Fs, JobEventReceiver, MTime,
    Metadata, PathEvent, ReadSeek, RemoveOptions, RenameOptions, TrashId, TrashRestoreError,
    Watcher,
};

const DIR_PREFIX: &str = "dir:";
const FILE_PREFIX: &str = "file:";
const FD_PREFIX: &str = "fd:";

/// Host entry points the wrapper needs, registered by the OHOS entry point.
#[derive(Clone, Copy)]
pub struct OhosFsBridge {
    pub list_dir: fn(String) -> BoxFuture<'static, io::Result<Vec<(String, bool, String)>>>,
    pub open_file: fn(String) -> BoxFuture<'static, Option<i32>>,
    pub read_fd: fn(i32) -> BoxFuture<'static, io::Result<Vec<u8>>>,
    pub write_fd: fn(i32, Vec<u8>) -> BoxFuture<'static, io::Result<()>>,
    /// Release a descriptor opened for one operation, success or failure alike.
    ///
    /// The host releases it, because it is also the side that holds the handle the
    /// descriptor came from: only that side can give up both together.
    pub close_fd: fn(i32) -> BoxFuture<'static, io::Result<()>>,
    /// Create a directory under a picked root.
    pub create_dir: fn(String) -> BoxFuture<'static, io::Result<()>>,
    /// Remove a file or, when the flag is set, a directory.
    pub remove: fn(String, bool) -> BoxFuture<'static, io::Result<()>>,
    /// Rename or move an entry inside a picked root.
    pub rename: fn(String, String) -> BoxFuture<'static, io::Result<()>>,
    /// Diagnostic sink; the app log lives in a sandbox hdc cannot read.
    pub log: fn(&str),
}

static BRIDGE: OnceLock<OhosFsBridge> = OnceLock::new();

pub fn set_ohos_fs_bridge(bridge: OhosFsBridge) {
    let _ = BRIDGE.set(bridge);
}

/// Report one line of what the wrapper decided, when the host is installed.
fn debug(message: String) {
    if let Some(bridge) = BRIDGE.get() {
        (bridge.log)(&message);
    }
}

fn bridge() -> Result<&'static OhosFsBridge> {
    BRIDGE
        .get()
        .ok_or_else(|| anyhow!("the OHOS filesystem bridge is not installed"))
}

fn tagged<'a>(path: &'a Path, prefix: &str) -> Option<&'a str> {
    path.to_str()?.strip_prefix(prefix)
}

fn directory_uri(path: &Path) -> Option<&str> {
    tagged(path, DIR_PREFIX)
}

fn file_uri(path: &Path) -> Option<&str> {
    tagged(path, FILE_PREFIX)
}

fn descriptor(path: &Path) -> Option<i32> {
    tagged(path, FD_PREFIX)?.parse().ok()
}

fn is_tagged_file(path: &Path) -> bool {
    file_uri(path).is_some() || descriptor(path).is_some()
}

fn picked_metadata(is_dir: bool) -> Metadata {
    Metadata {
        inode: 0,
        mtime: MTime::from_seconds_and_nanos(0, 0),
        is_symlink: false,
        is_dir,
        len: 0,
        is_fifo: false,
        is_executable: false,
        is_writable: true,
    }
}

/// What a directory listing learned about one entry.
#[derive(Clone)]
struct PickedEntry {
    is_dir: bool,
    uri: String,
}

#[derive(Debug)]
struct PickedFileHandle {
    path: PathBuf,
}

impl FileHandle for PickedFileHandle {
    fn current_path(&self, _fs: &Arc<dyn Fs>) -> Result<PathBuf> {
        Ok(self.path.clone())
    }
}

struct NullWatcher;

impl Watcher for NullWatcher {
    fn add(&self, _path: &Path) -> Result<()> {
        Ok(())
    }

    fn remove(&self, _path: &Path) -> Result<()> {
        Ok(())
    }
}

/// Tagged paths are read and written through the host; everything else is the
/// real filesystem.
pub struct OhosFs {
    inner: Arc<dyn Fs>,
    picked: Mutex<HashMap<PathBuf, PickedEntry>>,
}

impl OhosFs {
    pub fn new(inner: Arc<dyn Fs>) -> Self {
        Self {
            inner,
            picked: Mutex::new(HashMap::new()),
        }
    }

    /// Whether the path names something behind the picker.
    fn is_picked(&self, path: &Path) -> bool {
        directory_uri(path).is_some()
            || is_tagged_file(path)
            || self.picked.lock().unwrap().contains_key(path)
    }

    fn picked_entry(&self, path: &Path) -> Option<PickedEntry> {
        self.picked.lock().unwrap().get(path).cloned()
    }

    /// The URI to hand the host for a picked path. A listed entry knows its own
    /// URI; a `dir:` root is its own URI.
    fn picked_uri(&self, path: &Path) -> Option<String> {
        if let Some(entry) = self.picked_entry(path) {
            return Some(entry.uri);
        }
        directory_uri(path).map(str::to_string)
    }

    async fn read_picked(&self, path: &Path) -> Result<Vec<u8>> {
        if let Some(fd) = descriptor(path) {
            return Ok((bridge()?.read_fd)(fd).await?);
        }
        let uri = self
            .picked_uri(path)
            .ok_or_else(|| anyhow!("{} is not a picked file", path.display()))?;
        let fd = (bridge()?.open_file)(uri.clone())
            .await
            .ok_or_else(|| anyhow!("could not open {uri}"))?;
        let bytes = (bridge()?.read_fd)(fd).await;
        (bridge()?.close_fd)(fd).await?;
        Ok(bytes?)
    }

    async fn write_picked(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        if let Some(fd) = descriptor(path) {
            return Ok((bridge()?.write_fd)(fd, bytes.to_vec()).await?);
        }
        let uri = self
            .picked_uri(path)
            .ok_or_else(|| anyhow!("{} is not a picked file", path.display()))?;
        let fd = (bridge()?.open_file)(uri.clone())
            .await
            .ok_or_else(|| anyhow!("could not open {uri}"))?;
        let written = (bridge()?.write_fd)(fd, bytes.to_vec()).await;
        (bridge()?.close_fd)(fd).await?;
        Ok(written?)
    }
}

#[async_trait::async_trait]
impl Fs for OhosFs {
    async fn create_dir(&self, path: &Path) -> Result<()> {
        let Some(uri) = self.picked_uri(path) else {
            return self.inner.create_dir(path).await;
        };
        (bridge()?.create_dir)(uri).await?;
        debug(format!("ohosfs create_dir {}", path.display()));
        Ok(())
    }

    async fn create_symlink(&self, path: &Path, target: PathBuf) -> Result<()> {
        self.inner.create_symlink(path, target).await
    }

    async fn create_file(&self, path: &Path, options: CreateOptions) -> Result<()> {
        if self.is_picked(path) {
            self.write_picked(path, &[]).await
        } else {
            self.inner.create_file(path, options).await
        }
    }

    async fn create_file_with(
        &self,
        path: &Path,
        content: Pin<&mut (dyn AsyncRead + Send)>,
    ) -> Result<()> {
        self.inner.create_file_with(path, content).await
    }

    async fn extract_tar_file(
        &self,
        path: &Path,
        content: Archive<Pin<&mut (dyn AsyncRead + Send)>>,
    ) -> Result<()> {
        self.inner.extract_tar_file(path, content).await
    }

    async fn copy_file(&self, source: &Path, target: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_file(source, target, options).await
    }

    async fn rename(&self, source: &Path, target: &Path, options: RenameOptions) -> Result<()> {
        let (Some(from), Some(to)) = (self.picked_uri(source), self.picked_uri(target)) else {
            return self.inner.rename(source, target, options).await;
        };
        (bridge()?.rename)(from, to).await?;
        // Keep the listing cache in step with the new name.
        let entry = self.picked.lock().unwrap().remove(source);
        if let Some(mut entry) = entry {
            entry.uri = self
                .picked_uri(target)
                .unwrap_or_else(|| target.to_string_lossy().into_owned());
            self.picked
                .lock()
                .unwrap()
                .insert(target.to_path_buf(), entry);
        }
        Ok(())
    }

    async fn remove_dir(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        let Some(uri) = self.picked_uri(path) else {
            return self.inner.remove_dir(path, options).await;
        };
        (bridge()?.remove)(uri, true).await?;
        self.picked.lock().unwrap().remove(path);
        debug(format!("ohosfs remove_dir {}", path.display()));
        Ok(())
    }

    async fn trash(&self, path: &Path, options: RemoveOptions) -> Result<TrashId> {
        self.inner.trash(path, options).await
    }

    async fn remove_file(&self, path: &Path, options: RemoveOptions) -> Result<()> {
        let Some(uri) = self.picked_uri(path) else {
            return self.inner.remove_file(path, options).await;
        };
        (bridge()?.remove)(uri, false).await?;
        self.picked.lock().unwrap().remove(path);
        debug(format!("ohosfs remove_file {}", path.display()));
        Ok(())
    }

    async fn open_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>> {
        if self.is_picked(path) {
            Ok(Arc::new(PickedFileHandle {
                path: path.to_path_buf(),
            }))
        } else {
            self.inner.open_handle(path).await
        }
    }

    async fn open_sync(&self, path: &Path) -> Result<Box<dyn ReadSeek + Send + Sync>> {
        if self.is_picked(path) {
            let bytes = self.read_picked(path).await?;
            Ok(Box::new(io::Cursor::new(bytes)))
        } else {
            self.inner.open_sync(path).await
        }
    }

    async fn load_bytes(&self, path: &Path) -> Result<Vec<u8>> {
        if self.is_picked(path) {
            self.read_picked(path).await
        } else {
            self.inner.load_bytes(path).await
        }
    }

    async fn atomic_write(&self, path: PathBuf, text: String) -> Result<()> {
        if self.is_picked(&path) {
            self.write_picked(&path, text.as_bytes()).await
        } else {
            self.inner.atomic_write(path, text).await
        }
    }

    async fn save(&self, path: &Path, text: &Rope, line_ending: LineEnding) -> Result<()> {
        if self.is_picked(path) {
            let mut bytes = Vec::new();
            for chunk in text::chunks_with_line_ending(text, line_ending) {
                bytes.extend_from_slice(chunk.as_bytes());
            }
            self.write_picked(path, &bytes).await
        } else {
            self.inner.save(path, text, line_ending).await
        }
    }

    async fn write(&self, path: &Path, content: &[u8]) -> Result<()> {
        if self.is_picked(path) {
            self.write_picked(path, content).await
        } else {
            self.inner.write(path, content).await
        }
    }

    async fn canonicalize(&self, path: &Path) -> Result<PathBuf> {
        if self.is_picked(path) {
            return Ok(path.to_path_buf());
        }
        self.inner.canonicalize(path).await
    }

    async fn is_file(&self, path: &Path) -> bool {
        if let Some(entry) = self.picked_entry(path) {
            return !entry.is_dir;
        }
        if is_tagged_file(path) {
            return true;
        }
        if directory_uri(path).is_some() {
            return false;
        }
        self.inner.is_file(path).await
    }

    async fn is_dir(&self, path: &Path) -> bool {
        if let Some(entry) = self.picked_entry(path) {
            return entry.is_dir;
        }
        if directory_uri(path).is_some() {
            return true;
        }
        if is_tagged_file(path) {
            return false;
        }
        self.inner.is_dir(path).await
    }

    async fn metadata(&self, path: &Path) -> Result<Option<Metadata>> {
        if let Some(entry) = self.picked_entry(path) {
            return Ok(Some(picked_metadata(entry.is_dir)));
        }
        if directory_uri(path).is_some() {
            return Ok(Some(picked_metadata(true)));
        }
        if is_tagged_file(path) {
            return Ok(Some(picked_metadata(false)));
        }
        self.inner.metadata(path).await
    }

    async fn is_symlink(&self, path: &Path) -> Result<bool> {
        if self.is_picked(path) || directory_uri(path).is_some() || is_tagged_file(path) {
            return Ok(false);
        }
        self.inner.is_symlink(path).await
    }

    async fn read_link(&self, path: &Path) -> Result<PathBuf> {
        self.inner.read_link(path).await
    }

    async fn lock_file(&self, path: &Path, kind: FileLockKind) -> Result<FileLock> {
        self.inner.lock_file(path, kind).await
    }

    async fn try_lock_file(&self, path: &Path, kind: FileLockKind) -> Result<Option<FileLock>> {
        self.inner.try_lock_file(path, kind).await
    }

    fn path_exists(&self, path: &Path) -> bool {
        if self.is_picked(path) || directory_uri(path).is_some() || is_tagged_file(path) {
            return true;
        }
        self.inner.path_exists(path)
    }

    fn is_path_case_sensitive(&self, path: &Path) -> bool {
        self.inner.is_path_case_sensitive(path)
    }

    fn requires_poll_watcher(&self, path: &Path) -> bool {
        self.inner.requires_poll_watcher(path)
    }

    async fn read_dir(
        &self,
        path: &Path,
    ) -> Result<Pin<Box<dyn Send + Stream<Item = Result<PathBuf>>>>> {
        let Some(uri) = self.picked_uri(path) else {
            return self.inner.read_dir(path).await;
        };
        let entries = (bridge()?.list_dir)(uri.clone()).await?;
        let base = path.to_path_buf();
        {
            let mut picked = self.picked.lock().unwrap();
            for (name, is_dir, child_uri) in &entries {
                picked.insert(
                    base.join(name),
                    PickedEntry {
                        is_dir: *is_dir,
                        uri: child_uri.clone(),
                    },
                );
            }
        }
        let children = entries
            .into_iter()
            .map(move |(name, _, _)| Ok(base.join(name)));
        Ok(Box::pin(stream::iter(children)))
    }

    async fn watch(
        &self,
        path: &Path,
        latency: std::time::Duration,
    ) -> (
        Pin<Box<dyn Send + Stream<Item = Vec<PathEvent>>>>,
        Arc<dyn Watcher>,
    ) {
        let Some(uri) = self.picked_uri(path) else {
            return self.inner.watch(path, latency).await;
        };
        // The host can only list a directory on demand, so watch picked trees by
        // polling the listing and diffing the entries. Modified files are not
        // reported, only created and removed ones.
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        let root = path.to_path_buf();
        let interval = latency.max(std::time::Duration::from_millis(800));
        std::thread::spawn(move || {
            let mut known: Option<std::collections::HashSet<PathBuf>> = None;
            // The message of the failure that is still going on, so that a listing
            // which stays broken reports itself once instead of every interval.
            let mut failing: Option<String> = None;
            loop {
                if sender.is_closed() {
                    return;
                }
                let listed = match bridge() {
                    Ok(bridge) => smol::block_on((bridge.list_dir)(uri.clone())),
                    Err(error) => Err(io::Error::other(error.to_string())),
                };
                let entries = match listed {
                    Ok(entries) => {
                        failing = None;
                        entries
                    }
                    Err(error) => {
                        // A failed listing says nothing about which entries went
                        // away; diffing it as an empty directory told the workspace
                        // that every file in the picked folder had been deleted.
                        let message = error.to_string();
                        if failing.as_deref() != Some(message.as_str()) {
                            debug(format!(
                                "ohosfs watcher for {} cannot list: {message}",
                                root.display()
                            ));
                            failing = Some(message);
                        }
                        std::thread::sleep(interval);
                        continue;
                    }
                };
                let current: std::collections::HashSet<PathBuf> = entries
                    .into_iter()
                    .map(|(name, _, _)| root.join(name))
                    .collect();
                if let Some(previous) = known.as_ref() {
                    let mut events = Vec::new();
                    for path in current.difference(previous) {
                        events.push(PathEvent {
                            path: path.clone(),
                            kind: Some(crate::PathEventKind::Created),
                        });
                    }
                    for path in previous.difference(&current) {
                        events.push(PathEvent {
                            path: path.clone(),
                            kind: Some(crate::PathEventKind::Removed),
                        });
                    }
                    if !events.is_empty() && sender.unbounded_send(events).is_err() {
                        return;
                    }
                }
                known = Some(current);
                std::thread::sleep(interval);
            }
        });
        (Box::pin(receiver), Arc::new(NullWatcher))
    }

    fn open_repo(
        &self,
        abs_dot_git: &Path,
        system_git_binary_path: Option<&Path>,
    ) -> Result<Arc<dyn GitRepository>> {
        self.inner.open_repo(abs_dot_git, system_git_binary_path)
    }

    async fn git_init(
        &self,
        abs_work_directory: &Path,
        fallback_branch_name: String,
    ) -> Result<()> {
        self.inner
            .git_init(abs_work_directory, fallback_branch_name)
            .await
    }

    async fn git_clone(&self, abs_work_directory: &Path, repo_url: &str) -> Result<()> {
        self.inner.git_clone(abs_work_directory, repo_url).await
    }

    async fn git_config(&self, abs_work_directory: &Path, args: Vec<String>) -> Result<String> {
        self.inner.git_config(abs_work_directory, args).await
    }

    async fn git_command(
        &self,
        git_binary_path: &Path,
        abs_work_directory: &Path,
        args: Vec<String>,
    ) -> Result<String> {
        self.inner
            .git_command(git_binary_path, abs_work_directory, args)
            .await
    }

    fn is_fake(&self) -> bool {
        self.inner.is_fake()
    }

    async fn is_case_sensitive(&self) -> bool {
        self.inner.is_case_sensitive().await
    }

    fn subscribe_to_jobs(&self) -> JobEventReceiver {
        self.inner.subscribe_to_jobs()
    }

    fn original_path_for_trash_id(&self, trash_id: TrashId) -> Option<PathBuf> {
        self.inner.original_path_for_trash_id(trash_id)
    }

    async fn restore(&self, trash_id: TrashId) -> std::result::Result<PathBuf, TrashRestoreError> {
        self.inner.restore(trash_id).await
    }
}
