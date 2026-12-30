pub mod extent;
pub mod filesystem;
pub mod mode;
pub mod real;
pub mod target;

pub use self::extent::{InRepository, RepositoryDirectories, RepositoryPlace, Unplaced};
pub use self::filesystem::FileSystem;
pub use self::filesystem::FileSystemError;
pub use self::filesystem::{
    AbsentReason, DirectoryState, EnvironmentDirectory, ExecuteBits, FileIdentity, IfPresent,
    IoFailure, IrregularKind, ModeSet, OpenRefusal, OwnerExecute, Placed, PrivateMode, Removal,
    RepositoryRead, TargetRead, WriteMode, shell_operand, shell_operands, shell_option,
    shell_quote, shell_word,
};
pub use self::mode::{FileMode, InvalidMode};
pub use self::real::RealFileSystem;
pub use self::target::{
    HomeDir, StatePathError, TargetPath, TargetRejection, deploy_target, expand_target_path,
    state_directory,
};

#[cfg(any(test, feature = "with_mocks"))]
pub use self::filesystem::MockFileSystem;

/// Whether `a` and `b` are one file by identity, so two spellings of one name on
/// a case-insensitive volume count as one. Either one unreadable means no.
pub(crate) fn same_file(
    fs: &(impl FileSystem + ?Sized),
    a: &std::path::Path,
    b: &std::path::Path,
) -> bool {
    matches!((fs.identity(a), fs.identity(b)), (Ok(a), Ok(b)) if a == b)
}
