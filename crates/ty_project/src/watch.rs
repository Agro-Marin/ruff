use std::{borrow::Cow, fs};

pub use project_watcher::{ProjectWatcher, WatchPaths, watch_paths};
use ruff_db::Db;
use ruff_db::system::{System, SystemPath, SystemPathBuf, SystemVirtualPathBuf};
pub use watcher::{EventHandler, Watcher, directory_watcher};

mod project_watcher;
mod watcher;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeEvent {
    Opened(SystemPathBuf),

    Created {
        path: SystemPathBuf,
        kind: CreatedKind,
    },

    Changed {
        path: SystemPathBuf,
        kind: ChangedKind,
    },

    Deleted {
        path: SystemPathBuf,
        kind: DeletedKind,
    },

    CreatedVirtual(SystemVirtualPathBuf),

    ChangedVirtual(SystemVirtualPathBuf),

    DeletedVirtual(SystemVirtualPathBuf),

    Rescan,
}

impl ChangeEvent {
    pub fn file_content_changed(path: SystemPathBuf) -> ChangeEvent {
        ChangeEvent::Changed {
            path,
            kind: ChangedKind::FileContent,
        }
    }

    pub(crate) fn resolve(&self, db: &dyn Db) -> Cow<'_, Self> {
        if let Self::Deleted {
            path,
            kind: DeletedKind::Any,
        } = self
            && db
                .files()
                .try_system(db, path)
                .is_some_and(|file| file.exists(db))
        {
            Cow::Owned(Self::Deleted {
                path: path.clone(),
                kind: DeletedKind::File,
            })
        } else {
            Cow::Borrowed(self)
        }
    }

    pub fn file_name(&self) -> Option<&str> {
        self.system_path().and_then(|path| path.file_name())
    }

    pub(crate) fn system_path(&self) -> Option<&SystemPath> {
        match self {
            ChangeEvent::Opened(path)
            | ChangeEvent::Created { path, .. }
            | ChangeEvent::Changed { path, .. }
            | ChangeEvent::Deleted { path, .. } => Some(path),
            _ => None,
        }
    }

    pub const fn is_rescan(&self) -> bool {
        matches!(self, ChangeEvent::Rescan)
    }

    pub(crate) const fn is_created(&self) -> bool {
        matches!(self, ChangeEvent::Created { .. })
    }

    pub const fn is_changed(&self) -> bool {
        matches!(self, ChangeEvent::Changed { .. })
    }

    pub const fn is_deleted(&self) -> bool {
        matches!(self, ChangeEvent::Deleted { .. })
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum CreatedKind {
    File,

    Directory,

    Any,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ChangedKind {
    FileContent,

    FileMetadata,

    Any,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DeletedKind {
    File,
    Directory,
    Any,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ExistingPathKind {
    File,
    Directory,
    Any,
}

impl ExistingPathKind {
    pub fn from_system(system: &dyn System, path: &SystemPath) -> Self {
        match system.path_metadata(path) {
            Ok(metadata) if metadata.file_type().is_file() => Self::File,
            Ok(metadata) if metadata.file_type().is_directory() => Self::Directory,
            Ok(_) | Err(_) => Self::Any,
        }
    }

    fn from_io_metadata(metadata: &std::io::Result<fs::Metadata>) -> Self {
        match metadata {
            Ok(metadata) if metadata.is_file() => Self::File,
            Ok(metadata) if metadata.is_dir() => Self::Directory,
            Ok(_) | Err(_) => Self::Any,
        }
    }

    pub const fn is_file(self) -> bool {
        matches!(self, Self::File)
    }
}

impl From<ExistingPathKind> for CreatedKind {
    fn from(value: ExistingPathKind) -> Self {
        match value {
            ExistingPathKind::File => Self::File,
            ExistingPathKind::Directory => Self::Directory,
            ExistingPathKind::Any => Self::Any,
        }
    }
}
