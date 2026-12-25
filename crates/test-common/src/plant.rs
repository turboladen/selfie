//! A file system double that stages the races a write has to survive:
//!
//! - something appears at a target just before a write reaches it, as for a write
//!   to an absent target;
//! - a file changes just before a write reaches it, as for a rewrite;
//! - a file's mode changes just after it is read, as for a copy of it.

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use selfie::fs::{
    DirectoryState, ExecuteBits, FileIdentity, FileMode, FileSystem, FileSystemError, IfPresent,
    ModeSet, OpenRefusal, Placed, PrivateMode, RealFileSystem, Removal, RepositoryRead, TargetPath,
    TargetRead, WriteMode,
};

/// A high-entropy value standing in for another tool's own credential, written at
/// a target while selfie writes it. A leak test asserts it reaches no output.
pub const PLANTED: &str = "pl4nted-t0ken-9fK2qZx7Wm";

/// What appears at the target.
#[derive(Clone, Debug)]
pub enum Plant {
    /// A regular file with this content and mode.
    File(&'static str, u32),
    /// An empty directory.
    Directory,
    /// A symlink to a path beside the target, with the extension `nowhere`, that
    /// does not exist.
    DanglingLink,
}

/// What another writer does to a file selfie read earlier.
#[derive(Clone, Copy, Debug)]
pub enum Rewrite {
    /// The file is replaced by a rename with this content, as an editor or
    /// `git checkout` replaces one. It gets a new inode and a modification time
    /// ten seconds after the old one, whether or not the content differs.
    File(&'static str),
    /// The file is replaced by a rename with this content, readable only by its owner,
    /// as a program that stores a credential writes one.
    Private(&'static str),
    /// The file is removed.
    Removed,
    /// The file is removed, and a named pipe is made in its place.
    Fifo,
    /// The file is removed, and an empty directory is made in its place.
    Directory,
    /// The file is moved beside the target, with the extension `moved`, and a
    /// symlink to it takes its place.
    Link,
    /// The file keeps its inode, and this text is appended to it, as an editor that
    /// saves in place writes.
    Appended(&'static str),
}

/// A file's inode and modification time, which a [`Rewrite::File`] changes.
pub type Stamp = (u64, SystemTime);

/// [`RealFileSystem`], except that `plant` appears at `target` immediately before
/// the first write to it is delegated, as an app writing its first config would. A
/// change of its mode is such a write.
/// Optionally, what is at `target` is removed again at the first read after that.
/// Built with [`chmodded_after_first_read`](Self::chmodded_after_first_read), it
/// plants nothing and instead changes `target`'s mode right after it is read.
#[derive(Clone, Debug)]
pub struct PlantsBeforeWrite {
    target: PathBuf,
    // Where the plant lands: `target`, unless `landing_at` moved it.
    plant_at: PathBuf,
    plant: Option<Plant>,
    vanish: bool,
    planted: Arc<AtomicBool>,
    planted_inode: Arc<Mutex<Option<u64>>>,
    vanished: Arc<AtomicBool>,
    rewrite: Option<Rewrite>,
    // Whether the rewrite waits for the first removal of the target rather than
    // for the first write to it.
    rewrite_before_remove: bool,
    rewrite_claimed: Arc<AtomicBool>,
    rewritten: Arc<AtomicBool>,
    stamps: Arc<Mutex<Option<(Stamp, Stamp)>>>,
    chmod_after_read: Option<u32>,
    chmodded: Arc<AtomicBool>,
    new_file_mode: Option<FileMode>,
}

impl PlantsBeforeWrite {
    /// Plant `plant` at `target` before the first write to it.
    #[must_use]
    pub fn new(target: &Path, plant: Plant) -> Self {
        Self::with(target, Some(plant))
    }

    /// Plant nothing, and remove the file at `target` at the first read of it, so
    /// the checks ahead of that read find it and the read does not.
    #[must_use]
    pub fn vanishing_at_first_read(target: &Path) -> Self {
        Self::with(target, None).vanishing()
    }

    /// Plant nothing, and apply `rewrite` to `target` immediately before the
    /// first write to it, by either writer, is delegated.
    #[must_use]
    pub fn rewritten_before_write(target: &Path, rewrite: Rewrite) -> Self {
        let mut fs = Self::with(target, None);
        fs.rewrite = Some(rewrite);
        fs
    }

    /// Plant nothing, and apply `rewrite` to `target` immediately before the
    /// first removal of it is delegated, after every load and lookup ahead of it.
    #[must_use]
    pub fn rewritten_before_remove(target: &Path, rewrite: Rewrite) -> Self {
        let mut fs = Self::with(target, None);
        fs.rewrite = Some(rewrite);
        fs.rewrite_before_remove = true;
        fs
    }

    /// Plant nothing, and set `target`'s mode to `mode` immediately after the first
    /// [`read_file_no_follow`](FileSystem::read_file_no_follow) of it returns, so
    /// the read's answer and the file on disk disagree. No other read triggers it.
    #[must_use]
    pub fn chmodded_after_first_read(target: &Path, mode: u32) -> Self {
        let mut fs = Self::with(target, None);
        fs.chmod_after_read = Some(mode);
        fs
    }

    /// Plant nothing, and answer [`new_file_mode`](FileSystem::new_file_mode) with
    /// `mode`, whatever the umask of the test process is. What is written still gets the
    /// mode that umask gives.
    #[must_use]
    pub fn answering_new_file_mode(target: &Path, mode: u32) -> Self {
        let mut fs = Self::with(target, None);
        fs.new_file_mode = Some(FileMode::of_bits(mode));
        fs
    }

    /// Whether the mode was changed after a read, so a test can confirm it was
    /// reached.
    #[must_use]
    pub fn chmodded(&self) -> bool {
        self.chmodded.load(SeqCst)
    }

    /// Whether the rewrite was made and finished, so a test can confirm it was
    /// reached.
    #[must_use]
    pub fn rewritten(&self) -> bool {
        self.rewritten.load(SeqCst)
    }

    /// The file's inode and modification time just before and just after a
    /// [`Rewrite::File`], so a test can confirm both moved.
    ///
    /// # Panics
    ///
    /// If another thread panicked while recording them.
    #[must_use]
    pub fn stamps(&self) -> Option<(Stamp, Stamp)> {
        *self.stamps.lock().unwrap()
    }

    /// Also remove what was planted at the first read of `target` after it was
    /// planted.
    #[must_use]
    pub fn vanishing(mut self) -> Self {
        self.vanish = true;
        self
    }

    /// Also apply `rewrite` to what was planted, immediately before the next write to
    /// `target` after it.
    #[must_use]
    pub fn then_rewritten(mut self, rewrite: Rewrite) -> Self {
        self.rewrite = Some(rewrite);
        self
    }

    /// Put the plant at `path` instead of at the target. It still appears just
    /// before the first write to the target.
    #[must_use]
    pub fn landing_at(mut self, path: &Path) -> Self {
        self.plant_at = path.to_path_buf();
        self
    }

    /// Whether the plant was made, so a test can confirm the write was reached.
    #[must_use]
    pub fn planted(&self) -> bool {
        self.planted.load(SeqCst)
    }

    /// Whether something at the target was removed by a read.
    #[must_use]
    pub fn vanished(&self) -> bool {
        self.vanished.load(SeqCst)
    }

    /// The inode of what was planted, so a test can tell it was not replaced.
    ///
    /// # Panics
    ///
    /// If another thread panicked while recording it.
    #[must_use]
    pub fn planted_inode(&self) -> Option<u64> {
        *self.planted_inode.lock().unwrap()
    }

    fn with(target: &Path, plant: Option<Plant>) -> Self {
        Self {
            target: target.to_path_buf(),
            plant_at: target.to_path_buf(),
            plant,
            vanish: false,
            planted: Arc::default(),
            planted_inode: Arc::default(),
            vanished: Arc::default(),
            rewrite: None,
            rewrite_before_remove: false,
            rewrite_claimed: Arc::default(),
            rewritten: Arc::default(),
            stamps: Arc::default(),
            chmod_after_read: None,
            chmodded: Arc::default(),
            new_file_mode: None,
        }
    }

    fn chmod_if_first_read(&self, path: &Path) {
        let Some(mode) = self.chmod_after_read else {
            return;
        };
        if path != self.target || self.chmodded.swap(true, SeqCst) {
            return;
        }
        set_mode(path, mode);
    }

    fn rewrite_before_write(&self, path: &Path) {
        if !self.rewrite_before_remove && (self.plant.is_none() || self.planted()) {
            self.rewrite_if_first(path);
        }
    }

    fn rewrite_if_first(&self, path: &Path) {
        let Some(rewrite) = self.rewrite else {
            return;
        };
        if path != self.target || self.rewrite_claimed.swap(true, SeqCst) {
            return;
        }
        match rewrite {
            Rewrite::File(content) => {
                let before = stamp(path);
                let staged = path.with_extension("rewrite");
                std::fs::write(&staged, content).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&staged)
                    .unwrap()
                    .set_modified(before.1 + Duration::from_secs(10))
                    .unwrap();
                std::fs::rename(&staged, path).unwrap();
                *self.stamps.lock().unwrap() = Some((before, stamp(path)));
            }
            Rewrite::Private(content) => {
                let staged = path.with_extension("rewrite");
                std::fs::write(&staged, content).unwrap();
                set_mode(&staged, 0o600);
                std::fs::rename(&staged, path).unwrap();
            }
            Rewrite::Removed => std::fs::remove_file(path).unwrap(),
            Rewrite::Fifo => {
                std::fs::remove_file(path).unwrap();
                nix::unistd::mkfifo(path, nix::sys::stat::Mode::S_IRWXU).unwrap();
            }
            Rewrite::Directory => {
                std::fs::remove_file(path).unwrap();
                std::fs::create_dir(path).unwrap();
            }
            Rewrite::Link => {
                let moved = path.with_extension("moved");
                std::fs::rename(path, &moved).unwrap();
                std::os::unix::fs::symlink(moved, path).unwrap();
            }
            Rewrite::Appended(text) => {
                use std::io::Write as _;
                let mut file = std::fs::File::options().append(true).open(path).unwrap();
                file.write_all(text.as_bytes()).unwrap();
            }
        }
        self.rewritten.store(true, SeqCst);
    }

    fn plant_if_first(&self, path: &Path) {
        let Some(plant) = &self.plant else {
            return;
        };
        if path != self.target || self.planted.swap(true, SeqCst) {
            return;
        }
        let path = self.plant_at.as_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        match plant {
            Plant::File(content, mode) => {
                std::fs::write(path, content).unwrap();
                set_mode(path, *mode);
            }
            Plant::Directory => std::fs::create_dir(path).unwrap(),
            Plant::DanglingLink => {
                std::os::unix::fs::symlink(path.with_extension("nowhere"), path).unwrap();
            }
        }
        *self.planted_inode.lock().unwrap() = std::fs::symlink_metadata(path)
            .ok()
            .map(|metadata| metadata.ino());
    }

    fn vanish_if_armed(&self, path: &Path) {
        let armed = self.plant.is_none() || self.planted();
        if self.vanish && armed && path == self.target && !self.vanished.swap(true, SeqCst) {
            std::fs::remove_file(path).unwrap();
        }
    }
}

fn set_mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn stamp(path: &Path) -> Stamp {
    let metadata = std::fs::symlink_metadata(path).unwrap();
    (metadata.ino(), metadata.modified().unwrap())
}

impl FileSystem for PlantsBeforeWrite {
    fn read_file(&self, path: &Path) -> Result<String, FileSystemError> {
        RealFileSystem.read_file(path)
    }
    fn read_repository_file(&self, path: &Path) -> Result<String, RepositoryRead> {
        RealFileSystem.read_repository_file(path)
    }
    fn read_file_no_follow(&self, path: &TargetPath) -> Result<TargetRead, FileSystemError> {
        self.vanish_if_armed(path.path());
        let read = RealFileSystem.read_file_no_follow(path);
        self.chmod_if_first_read(path.path());
        read
    }
    fn write_file_private_with_mode(
        &self,
        path: &TargetPath,
        data: &[u8],
        if_present: IfPresent,
        mode: PrivateMode,
    ) -> Result<Placed, FileSystemError> {
        self.rewrite_before_write(path.path());
        self.plant_if_first(path.path());
        RealFileSystem.write_file_private_with_mode(path, data, if_present, mode)
    }
    fn write_file_no_follow_with_mode(
        &self,
        path: &TargetPath,
        data: &[u8],
        if_present: IfPresent,
        mode: WriteMode,
    ) -> Result<Placed, FileSystemError> {
        self.rewrite_before_write(path.path());
        self.plant_if_first(path.path());
        RealFileSystem.write_file_no_follow_with_mode(path, data, if_present, mode)
    }
    fn execute_bits(&self, path: &Path) -> Option<ExecuteBits> {
        RealFileSystem.execute_bits(path)
    }
    fn symlink_refusal(&self, path: &TargetPath) -> Option<FileSystemError> {
        RealFileSystem.symlink_refusal(path)
    }
    fn irregular_target_refusal(&self, path: &TargetPath) -> Option<FileSystemError> {
        RealFileSystem.irregular_target_refusal(path)
    }
    fn open_for_read_refusal(&self, path: &TargetPath) -> Option<OpenRefusal> {
        RealFileSystem.open_for_read_refusal(path)
    }
    fn access_refusal(&self, directory: &Path) -> Option<FileSystemError> {
        RealFileSystem.access_refusal(directory)
    }

    fn can_search(&self, directory: &Path) -> bool {
        RealFileSystem.can_search(directory)
    }

    fn new_file_mode(&self, path: &TargetPath) -> Result<FileMode, FileSystemError> {
        self.new_file_mode
            .map_or_else(|| RealFileSystem.new_file_mode(path), Ok)
    }

    fn set_mode_if_holding(
        &self,
        path: &TargetPath,
        expected: &[u8],
        mode: FileMode,
    ) -> Result<ModeSet, FileSystemError> {
        self.rewrite_before_write(path.path());
        self.plant_if_first(path.path());
        RealFileSystem.set_mode_if_holding(path, expected, mode)
    }

    fn restrict_mode(
        &self,
        path: &TargetPath,
        mode: FileMode,
    ) -> Result<FileMode, FileSystemError> {
        self.rewrite_before_write(path.path());
        self.plant_if_first(path.path());
        RealFileSystem.restrict_mode(path, mode)
    }

    fn target_mode(&self, path: &TargetPath) -> Result<FileMode, FileSystemError> {
        RealFileSystem.target_mode(path)
    }
    fn remove_file(&self, path: &Path) -> Result<(), FileSystemError> {
        RealFileSystem.remove_file(path)
    }
    fn remove_file_if_holding(
        &self,
        path: &TargetPath,
        expected: &[u8],
    ) -> Result<Removal, FileSystemError> {
        if self.rewrite_before_remove {
            self.rewrite_if_first(path.path());
        }
        RealFileSystem.remove_file_if_holding(path, expected)
    }
    fn path_exists(&self, path: &Path) -> bool {
        RealFileSystem.path_exists(path)
    }
    fn is_symlink(&self, path: &Path) -> bool {
        RealFileSystem.is_symlink(path)
    }
    fn directory_state(&self, path: &Path) -> DirectoryState {
        RealFileSystem.directory_state(path)
    }
    fn expand_path(&self, path: &Path) -> Result<PathBuf, FileSystemError> {
        RealFileSystem.expand_path(path)
    }
    fn list_directory(&self, path: &Path) -> Result<Vec<PathBuf>, FileSystemError> {
        RealFileSystem.list_directory(path)
    }
    fn canonicalize(&self, path: &Path) -> Result<PathBuf, FileSystemError> {
        RealFileSystem.canonicalize(path)
    }
    fn identity(&self, path: &Path) -> Result<FileIdentity, FileSystemError> {
        RealFileSystem.identity(path)
    }
    fn git_work_tree(&self, directory: &Path) -> Result<Option<PathBuf>, FileSystemError> {
        RealFileSystem.git_work_tree(directory)
    }
    fn git_could_commit(&self, work_tree: &Path, file: &Path) -> Result<bool, FileSystemError> {
        RealFileSystem.git_could_commit(work_tree, file)
    }
    fn config_dir(&self) -> Result<PathBuf, FileSystemError> {
        RealFileSystem.config_dir()
    }
}
