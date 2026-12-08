use camino::{Utf8Path, Utf8PathBuf};
use std::borrow::Borrow;
use std::fmt::Formatter;
use std::ops::Deref;
use std::path::{Path, PathBuf, StripPrefixError};

#[repr(transparent)]
#[derive(Eq, PartialOrd, Ord)]
pub struct SystemPath(Utf8Path);

impl PartialEq for SystemPath {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0.as_std_path().cmp(other.0.as_std_path()).is_eq()
    }
}

impl std::hash::Hash for SystemPath {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::hash::Hash::hash(&self.0, state);
    }
}

impl SystemPath {
    pub fn new(path: &(impl AsRef<Utf8Path> + ?Sized)) -> &Self {
        let path = path.as_ref();
        // SAFETY: FsPath is marked as #[repr(transparent)] so the conversion from a
        unsafe { &*(path as *const Utf8Path as *const SystemPath) }
    }

    #[inline]
    pub fn simplified(&self) -> &SystemPath {
        // SAFETY: simplified only trims the path, that means the returned path must be a valid UTF-8 path.
        SystemPath::from_std_path(dunce::simplified(self.as_std_path())).unwrap()
    }

    #[doc = " Returns `true` if the `SystemPath` is absolute, i.e., if it is independent of"]
    #[doc = " the current directory."]
    #[doc = ""]
    #[doc = " * On Unix, a path is absolute if it starts with the root, so"]
    #[doc = "   `is_absolute` and [`has_root`] are equivalent."]
    #[doc = ""]
    #[doc = " * On Windows, a path is absolute if it has a prefix and starts with the"]
    #[doc = "   root: `c:\\windows` is absolute, while `c:temp` and `\\temp` are not."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " assert!(!SystemPath::new(\"foo.txt\").is_absolute());"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " [`has_root`]: Utf8Path::has_root"]
    #[inline]
    #[must_use]
    pub fn is_absolute(&self) -> bool {
        self.0.is_absolute()
    }

    #[doc = " Extracts the file extension, if possible."]
    #[doc = ""]
    #[doc = " The extension is:"]
    #[doc = ""]
    #[doc = " * [`None`], if there is no file name;"]
    #[doc = " * [`None`], if there is no embedded `.`;"]
    #[doc = " * [`None`], if the file name begins with `.` and has no other `.`s within;"]
    #[doc = " * Otherwise, the portion of the file name after the final `.`"]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " assert_eq!(\"rs\", SystemPath::new(\"foo.rs\").extension().unwrap());"]
    #[doc = " assert_eq!(\"gz\", SystemPath::new(\"foo.tar.gz\").extension().unwrap());"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " See [`Path::extension`] for more details."]
    #[inline]
    #[must_use]
    pub fn extension(&self) -> Option<&str> {
        self.0.extension()
    }

    #[doc = " Determines whether `base` is a prefix of `self`."]
    #[doc = ""]
    #[doc = " Only considers whole path components to match."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " let path = SystemPath::new(\"/etc/passwd\");"]
    #[doc = ""]
    #[doc = " assert!(path.starts_with(\"/etc\"));"]
    #[doc = " assert!(path.starts_with(\"/etc/\"));"]
    #[doc = " assert!(path.starts_with(\"/etc/passwd\"));"]
    #[doc = " assert!(path.starts_with(\"/etc/passwd/\")); // extra slash is okay"]
    #[doc = " assert!(path.starts_with(\"/etc/passwd///\")); // multiple extra slashes are okay"]
    #[doc = ""]
    #[doc = " assert!(!path.starts_with(\"/e\"));"]
    #[doc = " assert!(!path.starts_with(\"/etc/passwd.txt\"));"]
    #[doc = ""]
    #[doc = " assert!(!SystemPath::new(\"/etc/foo.rs\").starts_with(\"/etc/foo\"));"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn starts_with(&self, base: impl AsRef<SystemPath>) -> bool {
        self.0.starts_with(base.as_ref())
    }

    #[doc = " Determines whether `child` is a suffix of `self`."]
    #[doc = ""]
    #[doc = " Only considers whole path components to match."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " let path = SystemPath::new(\"/etc/resolv.conf\");"]
    #[doc = ""]
    #[doc = " assert!(path.ends_with(\"resolv.conf\"));"]
    #[doc = " assert!(path.ends_with(\"etc/resolv.conf\"));"]
    #[doc = " assert!(path.ends_with(\"/etc/resolv.conf\"));"]
    #[doc = ""]
    #[doc = " assert!(!path.ends_with(\"/resolv.conf\"));"]
    #[doc = " assert!(!path.ends_with(\"conf\")); // use .extension() instead"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn ends_with(&self, child: impl AsRef<SystemPath>) -> bool {
        self.0.ends_with(child.as_ref())
    }

    #[doc = " Returns the `FileSystemPath` without its final component, if there is one."]
    #[doc = ""]
    #[doc = " Returns [`None`] if the path terminates in a root or prefix."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " let path = SystemPath::new(\"/foo/bar\");"]
    #[doc = " let parent = path.parent().unwrap();"]
    #[doc = " assert_eq!(parent, SystemPath::new(\"/foo\"));"]
    #[doc = ""]
    #[doc = " let grand_parent = parent.parent().unwrap();"]
    #[doc = " assert_eq!(grand_parent, SystemPath::new(\"/\"));"]
    #[doc = " assert_eq!(grand_parent.parent(), None);"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn parent(&self) -> Option<&SystemPath> {
        self.0.parent().map(SystemPath::new)
    }

    #[doc = " Produces an iterator over `SystemPath` and its ancestors."]
    #[doc = ""]
    #[doc = " The iterator will yield the `SystemPath` that is returned if the [`parent`] method is used zero"]
    #[doc = " or more times. That means, the iterator will yield `&self`, `&self.parent().unwrap()`,"]
    #[doc = " `&self.parent().unwrap().parent().unwrap()` and so on. If the [`parent`] method returns"]
    #[doc = " [`None`], the iterator will do likewise. The iterator will always yield at least one value,"]
    #[doc = " namely `&self`."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " let mut ancestors = SystemPath::new(\"/foo/bar\").ancestors();"]
    #[doc = " assert_eq!(ancestors.next(), Some(SystemPath::new(\"/foo/bar\")));"]
    #[doc = " assert_eq!(ancestors.next(), Some(SystemPath::new(\"/foo\")));"]
    #[doc = " assert_eq!(ancestors.next(), Some(SystemPath::new(\"/\")));"]
    #[doc = " assert_eq!(ancestors.next(), None);"]
    #[doc = ""]
    #[doc = " let mut ancestors = SystemPath::new(\"../foo/bar\").ancestors();"]
    #[doc = " assert_eq!(ancestors.next(), Some(SystemPath::new(\"../foo/bar\")));"]
    #[doc = " assert_eq!(ancestors.next(), Some(SystemPath::new(\"../foo\")));"]
    #[doc = " assert_eq!(ancestors.next(), Some(SystemPath::new(\"..\")));"]
    #[doc = " assert_eq!(ancestors.next(), Some(SystemPath::new(\"\")));"]
    #[doc = " assert_eq!(ancestors.next(), None);"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " [`parent`]: SystemPath::parent"]
    #[inline]
    pub fn ancestors(&self) -> impl Iterator<Item = &SystemPath> {
        self.0.ancestors().map(SystemPath::new)
    }

    #[doc = " Produces an iterator over the [`camino::Utf8Component`]s of the path."]
    #[doc = ""]
    #[doc = " When parsing the path, there is a small amount of normalization:"]
    #[doc = ""]
    #[doc = " * Repeated separators are ignored, so `a/b` and `a//b` both have"]
    #[doc = "   `a` and `b` as components."]
    #[doc = ""]
    #[doc = " * Occurrences of `.` are normalized away, except if they are at the"]
    #[doc = "   beginning of the path. For example, `a/./b`, `a/b/`, `a/b/.` and"]
    #[doc = "   `a/b` all have `a` and `b` as components, but `./a/b` starts with"]
    #[doc = "   an additional [`CurDir`] component."]
    #[doc = ""]
    #[doc = " * A trailing slash is normalized away, `/a/b` and `/a/b/` are equivalent."]
    #[doc = ""]
    #[doc = " Note that no other normalization takes place; in particular, `a/c`"]
    #[doc = " and `a/b/../c` are distinct, to account for the possibility that `b`"]
    #[doc = " is a symbolic link (so its parent isn't `a`)."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use camino::{Utf8Component};"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " let mut components = SystemPath::new(\"/tmp/foo.txt\").components();"]
    #[doc = ""]
    #[doc = " assert_eq!(components.next(), Some(Utf8Component::RootDir));"]
    #[doc = " assert_eq!(components.next(), Some(Utf8Component::Normal(\"tmp\")));"]
    #[doc = " assert_eq!(components.next(), Some(Utf8Component::Normal(\"foo.txt\")));"]
    #[doc = " assert_eq!(components.next(), None)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " [`CurDir`]: camino::Utf8Component::CurDir"]
    #[inline]
    pub fn components(&self) -> camino::Utf8Components<'_> {
        self.0.components()
    }

    #[doc = " Returns the final component of the `FileSystemPath`, if there is one."]
    #[doc = ""]
    #[doc = " If the path is a normal file, this is the file name. If it's the path of a directory, this"]
    #[doc = " is the directory name."]
    #[doc = ""]
    #[doc = " Returns [`None`] if the path terminates in `..`."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use camino::Utf8Path;"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " assert_eq!(Some(\"bin\"), SystemPath::new(\"/usr/bin/\").file_name());"]
    #[doc = " assert_eq!(Some(\"foo.txt\"), SystemPath::new(\"tmp/foo.txt\").file_name());"]
    #[doc = " assert_eq!(Some(\"foo.txt\"), SystemPath::new(\"foo.txt/.\").file_name());"]
    #[doc = " assert_eq!(Some(\"foo.txt\"), SystemPath::new(\"foo.txt/.//\").file_name());"]
    #[doc = " assert_eq!(None, SystemPath::new(\"foo.txt/..\").file_name());"]
    #[doc = " assert_eq!(None, SystemPath::new(\"/\").file_name());"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn file_name(&self) -> Option<&str> {
        self.0.file_name()
    }

    #[doc = " Extracts the stem (non-extension) portion of [`self.file_name`]."]
    #[doc = ""]
    #[doc = " [`self.file_name`]: SystemPath::file_name"]
    #[doc = ""]
    #[doc = " The stem is:"]
    #[doc = ""]
    #[doc = " * [`None`], if there is no file name;"]
    #[doc = " * The entire file name if there is no embedded `.`;"]
    #[doc = " * The entire file name if the file name begins with `.` and has no other `.`s within;"]
    #[doc = " * Otherwise, the portion of the file name before the final `.`"]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemPath;"]
    #[doc = ""]
    #[doc = " assert_eq!(\"foo\", SystemPath::new(\"foo.rs\").file_stem().unwrap());"]
    #[doc = " assert_eq!(\"foo.tar\", SystemPath::new(\"foo.tar.gz\").file_stem().unwrap());"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn file_stem(&self) -> Option<&str> {
        self.0.file_stem()
    }

    #[doc = " Returns a path that, when joined onto `base`, yields `self`."]
    #[doc = ""]
    #[doc = " # Errors"]
    #[doc = ""]
    #[doc = " If `base` is not a prefix of `self` (i.e., [`starts_with`]"]
    #[doc = " returns `false`), returns [`Err`]."]
    #[doc = ""]
    #[doc = " [`starts_with`]: SystemPath::starts_with"]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::{SystemPath, SystemPathBuf};"]
    #[doc = ""]
    #[doc = " let path = SystemPath::new(\"/test/haha/foo.txt\");"]
    #[doc = ""]
    #[doc = " assert_eq!(path.strip_prefix(\"/\"), Ok(SystemPath::new(\"test/haha/foo.txt\")));"]
    #[doc = " assert_eq!(path.strip_prefix(\"/test\"), Ok(SystemPath::new(\"haha/foo.txt\")));"]
    #[doc = " assert_eq!(path.strip_prefix(\"/test/\"), Ok(SystemPath::new(\"haha/foo.txt\")));"]
    #[doc = " assert_eq!(path.strip_prefix(\"/test/haha/foo.txt\"), Ok(SystemPath::new(\"\")));"]
    #[doc = " assert_eq!(path.strip_prefix(\"/test/haha/foo.txt/\"), Ok(SystemPath::new(\"\")));"]
    #[doc = ""]
    #[doc = " assert!(path.strip_prefix(\"test\").is_err());"]
    #[doc = " assert!(path.strip_prefix(\"/haha\").is_err());"]
    #[doc = ""]
    #[doc = " let prefix = SystemPathBuf::from(\"/test/\");"]
    #[doc = " assert_eq!(path.strip_prefix(prefix), Ok(SystemPath::new(\"haha/foo.txt\")));"]
    #[doc = " ```"]
    #[inline]
    pub fn strip_prefix(
        &self,
        base: impl AsRef<SystemPath>,
    ) -> std::result::Result<&SystemPath, StripPrefixError> {
        self.0.strip_prefix(base.as_ref()).map(SystemPath::new)
    }

    #[doc = " Creates an owned [`SystemPathBuf`] with `path` adjoined to `self`."]
    #[doc = ""]
    #[doc = " See [`std::path::PathBuf::push`] for more details on what it means to adjoin a path."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::{SystemPath, SystemPathBuf};"]
    #[doc = ""]
    #[doc = " assert_eq!(SystemPath::new(\"/etc\").join(\"passwd\"), SystemPathBuf::from(\"/etc/passwd\"));"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn join(&self, path: impl AsRef<SystemPath>) -> SystemPathBuf {
        SystemPathBuf::from_utf8_path_buf(self.0.join(&path.as_ref().0))
    }

    #[doc = " Creates an owned [`SystemPathBuf`] like `self` but with the given extension."]
    #[doc = ""]
    #[doc = " See [`std::path::PathBuf::set_extension`] for more details."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::{SystemPath, SystemPathBuf};"]
    #[doc = ""]
    #[doc = " let path = SystemPath::new(\"foo.rs\");"]
    #[doc = " assert_eq!(path.with_extension(\"txt\"), SystemPathBuf::from(\"foo.txt\"));"]
    #[doc = ""]
    #[doc = " let path = SystemPath::new(\"foo.tar.gz\");"]
    #[doc = " assert_eq!(path.with_extension(\"\"), SystemPathBuf::from(\"foo.tar\"));"]
    #[doc = " assert_eq!(path.with_extension(\"xz\"), SystemPathBuf::from(\"foo.tar.xz\"));"]
    #[doc = " assert_eq!(path.with_extension(\"\").with_extension(\"txt\"), SystemPathBuf::from(\"foo.txt\"));"]
    #[doc = " ```"]
    #[inline]
    pub fn with_extension(&self, extension: &str) -> SystemPathBuf {
        SystemPathBuf::from_utf8_path_buf(self.0.with_extension(extension))
    }

    pub fn to_path_buf(&self) -> SystemPathBuf {
        SystemPathBuf(self.0.to_path_buf())
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    #[inline]
    pub fn as_std_path(&self) -> &Path {
        self.0.as_std_path()
    }

    #[inline]
    pub fn as_utf8_path(&self) -> &Utf8Path {
        &self.0
    }

    pub fn from_std_path(path: &Path) -> Option<&SystemPath> {
        Some(SystemPath::new(Utf8Path::from_path(path)?))
    }

    #[doc = " Makes a path absolute and normalizes it without accessing the file system."]
    #[doc = ""]
    #[doc = " Adapted from [cargo](https://github.com/rust-lang/cargo/blob/fede83ccf973457de319ba6fa0e36ead454d2e20/src/cargo/util/paths.rs#L61)"]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ## Posix paths"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # #[cfg(unix)]"]
    #[doc = " # fn main() {"]
    #[doc = "   use ruff_db::system::{SystemPath, SystemPathBuf};"]
    #[doc = ""]
    #[doc = "   // Relative to absolute"]
    #[doc = "   let absolute = SystemPath::absolute(\"foo/./bar\", \"/tmp\");"]
    #[doc = "   assert_eq!(absolute, SystemPathBuf::from(\"/tmp/foo/bar\"));"]
    #[doc = ""]
    #[doc = "   // Path's going past the root are normalized to the root"]
    #[doc = "   let absolute = SystemPath::absolute(\"../../../\", \"/tmp\");"]
    #[doc = "   assert_eq!(absolute, SystemPathBuf::from(\"/\"));"]
    #[doc = ""]
    #[doc = "   // Absolute to absolute"]
    #[doc = "   let absolute = SystemPath::absolute(\"/foo//test/.././bar.rs\", \"/tmp\");"]
    #[doc = "   assert_eq!(absolute, SystemPathBuf::from(\"/foo/bar.rs\"));"]
    #[doc = " # }"]
    #[doc = " # #[cfg(not(unix))]"]
    #[doc = " # fn main() {}"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " ## Windows paths"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " # #[cfg(windows)]"]
    #[doc = " # fn main() {"]
    #[doc = "   use ruff_db::system::{SystemPath, SystemPathBuf};"]
    #[doc = ""]
    #[doc = "   // Relative to absolute"]
    #[doc = "   let absolute = SystemPath::absolute(r\"foo\\.\\bar\", r\"C:\\tmp\");"]
    #[doc = "   assert_eq!(absolute, SystemPathBuf::from(r\"C:\\tmp\\foo\\bar\"));"]
    #[doc = ""]
    #[doc = "   // Path's going past the root are normalized to the root"]
    #[doc = "   let absolute = SystemPath::absolute(r\"..\\..\\..\\\", r\"C:\\tmp\");"]
    #[doc = "   assert_eq!(absolute, SystemPathBuf::from(r\"C:\\\"));"]
    #[doc = ""]
    #[doc = "   // Absolute to absolute"]
    #[doc = "   let absolute = SystemPath::absolute(r\"C:\\foo//test\\..\\./bar.rs\", r\"C:\\tmp\");"]
    #[doc = "   assert_eq!(absolute, SystemPathBuf::from(r\"C:\\foo\\bar.rs\"));"]
    #[doc = " # }"]
    #[doc = " # #[cfg(not(windows))]"]
    #[doc = " # fn main() {}"]
    #[doc = " ```"]
    pub fn absolute(path: impl AsRef<SystemPath>, cwd: impl AsRef<SystemPath>) -> SystemPathBuf {
        fn absolute(path: &SystemPath, cwd: &SystemPath) -> SystemPathBuf {
            let path = &path.0;

            let mut components = path.components().peekable();
            let mut ret = if let Some(
                c @ (camino::Utf8Component::Prefix(..) | camino::Utf8Component::RootDir),
            ) = components.peek().cloned()
            {
                components.next();
                Utf8PathBuf::from(c.as_str())
            } else {
                cwd.0.to_path_buf()
            };

            for component in components {
                match component {
                    camino::Utf8Component::Prefix(..) => unreachable!(),
                    camino::Utf8Component::RootDir => {
                        ret.push(component);
                    }
                    camino::Utf8Component::CurDir => {}
                    camino::Utf8Component::ParentDir => {
                        ret.pop();
                    }
                    camino::Utf8Component::Normal(c) => {
                        ret.push(c);
                    }
                }
            }

            SystemPathBuf::from_utf8_path_buf(ret)
        }

        absolute(path.as_ref(), cwd.as_ref())
    }
}

impl ToOwned for SystemPath {
    type Owned = SystemPathBuf;

    fn to_owned(&self) -> Self::Owned {
        self.to_path_buf()
    }
}

#[doc = " An owned, mutable path on [`System`](`super::System`) (akin to [`String`])."]
#[doc = ""]
#[doc = " The path is guaranteed to be valid UTF-8."]
#[repr(transparent)]
#[derive(Eq, PartialEq, Clone, Hash, PartialOrd, Ord)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(transparent)
)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SystemPathBuf(#[cfg_attr(feature = "schemars", schemars(with = "String"))] Utf8PathBuf);

impl get_size2::GetSize for SystemPathBuf {
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        (self.0.capacity(), tracker)
    }
}

impl SystemPathBuf {
    pub fn new() -> Self {
        Self(Utf8PathBuf::new())
    }

    pub fn from_utf8_path_buf(path: Utf8PathBuf) -> Self {
        Self(path)
    }

    pub fn from_path_buf(
        path: std::path::PathBuf,
    ) -> std::result::Result<Self, std::path::PathBuf> {
        Utf8PathBuf::from_path_buf(path).map(Self)
    }

    pub fn from_path_buf_lossy(path: std::path::PathBuf) -> Self {
        Self::from_path_buf(path)
            .unwrap_or_else(|path| Self::from(path.to_string_lossy().to_string()))
    }

    #[doc = " Extends `self` with `path`."]
    #[doc = ""]
    #[doc = " If `path` is absolute, it replaces the current path."]
    #[doc = ""]
    #[doc = " On Windows:"]
    #[doc = ""]
    #[doc = " * if `path` has a root but no prefix (e.g., `\\windows`), it"]
    #[doc = "   replaces everything except for the prefix (if any) of `self`."]
    #[doc = " * if `path` has a prefix but no root, it replaces `self`."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " Pushing a relative path extends the existing path:"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemPathBuf;"]
    #[doc = ""]
    #[doc = " let mut path = SystemPathBuf::from(\"/tmp\");"]
    #[doc = " path.push(\"file.bk\");"]
    #[doc = " assert_eq!(path, SystemPathBuf::from(\"/tmp/file.bk\"));"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Pushing an absolute path replaces the existing path:"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " use ruff_db::system::SystemPathBuf;"]
    #[doc = ""]
    #[doc = " let mut path = SystemPathBuf::from(\"/tmp\");"]
    #[doc = " path.push(\"/etc\");"]
    #[doc = " assert_eq!(path, SystemPathBuf::from(\"/etc\"));"]
    #[doc = " ```"]
    pub fn push(&mut self, path: impl AsRef<SystemPath>) {
        self.0.push(&path.as_ref().0);
    }

    pub fn into_utf8_path_buf(self) -> Utf8PathBuf {
        self.0
    }

    pub fn into_std_path_buf(self) -> PathBuf {
        self.0.into_std_path_buf()
    }

    pub fn into_string(self) -> String {
        self.0.into_string()
    }

    #[inline]
    pub fn as_path(&self) -> &SystemPath {
        SystemPath::new(&self.0)
    }
}

impl From<&SystemPath> for Box<SystemPath> {
    fn from(path: &SystemPath) -> Self {
        Box::from(path.to_path_buf())
    }
}

impl From<SystemPathBuf> for Box<SystemPath> {
    fn from(path: SystemPathBuf) -> Self {
        let path = Box::into_raw(path.0.into_boxed_path()) as *mut SystemPath;
        // SAFETY: SystemPath is marked as #[repr(transparent)] so the conversion from a
        unsafe { Box::from_raw(path) }
    }
}

impl Clone for Box<SystemPath> {
    fn clone(&self) -> Self {
        Box::from(&**self)
    }
}

impl get_size2::GetSize for Box<SystemPath> {
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        (std::mem::size_of_val(&**self), tracker)
    }
}

impl Borrow<SystemPath> for SystemPathBuf {
    fn borrow(&self) -> &SystemPath {
        self.as_path()
    }
}

impl From<&str> for SystemPathBuf {
    fn from(value: &str) -> Self {
        SystemPathBuf::from_utf8_path_buf(Utf8PathBuf::from(value))
    }
}

impl From<String> for SystemPathBuf {
    fn from(value: String) -> Self {
        SystemPathBuf::from_utf8_path_buf(Utf8PathBuf::from(value))
    }
}

impl Default for SystemPathBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl AsRef<SystemPath> for SystemPathBuf {
    #[inline]
    fn as_ref(&self) -> &SystemPath {
        self.as_path()
    }
}

impl AsRef<SystemPath> for SystemPath {
    #[inline]
    fn as_ref(&self) -> &SystemPath {
        self
    }
}

impl AsRef<SystemPath> for Utf8Path {
    #[inline]
    fn as_ref(&self) -> &SystemPath {
        SystemPath::new(self)
    }
}

impl AsRef<SystemPath> for Utf8PathBuf {
    #[inline]
    fn as_ref(&self) -> &SystemPath {
        SystemPath::new(self.as_path())
    }
}

impl AsRef<SystemPath> for camino::Utf8Component<'_> {
    #[inline]
    fn as_ref(&self) -> &SystemPath {
        SystemPath::new(self.as_str())
    }
}

impl AsRef<SystemPath> for str {
    #[inline]
    fn as_ref(&self) -> &SystemPath {
        SystemPath::new(self)
    }
}

impl AsRef<SystemPath> for String {
    #[inline]
    fn as_ref(&self) -> &SystemPath {
        SystemPath::new(self)
    }
}

impl AsRef<Path> for SystemPath {
    #[inline]
    fn as_ref(&self) -> &Path {
        self.0.as_std_path()
    }
}

impl Deref for SystemPathBuf {
    type Target = SystemPath;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_path()
    }
}

impl AsRef<Path> for SystemPathBuf {
    #[inline]
    fn as_ref(&self) -> &Path {
        self.0.as_std_path()
    }
}

impl<P: AsRef<SystemPath>> FromIterator<P> for SystemPathBuf {
    fn from_iter<I: IntoIterator<Item = P>>(iter: I) -> Self {
        let mut buf = SystemPathBuf::new();
        buf.extend(iter);
        buf
    }
}

impl<P: AsRef<SystemPath>> Extend<P> for SystemPathBuf {
    fn extend<I: IntoIterator<Item = P>>(&mut self, iter: I) {
        for path in iter {
            self.push(path);
        }
    }
}

impl std::fmt::Debug for SystemPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Display for SystemPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Debug for SystemPathBuf {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Display for SystemPathBuf {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(feature = "cache")]
impl ruff_cache::CacheKey for SystemPath {
    fn cache_key(&self, hasher: &mut ruff_cache::CacheKeyHasher) {
        self.0.as_str().cache_key(hasher);
    }
}

#[cfg(feature = "cache")]
impl ruff_cache::CacheKey for SystemPathBuf {
    fn cache_key(&self, hasher: &mut ruff_cache::CacheKeyHasher) {
        self.as_path().cache_key(hasher);
    }
}

#[repr(transparent)]
#[derive(Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct SystemVirtualPath(str);

impl SystemVirtualPath {
    pub const fn new(path: &str) -> &SystemVirtualPath {
        // SAFETY: SystemVirtualPath is marked as #[repr(transparent)] so the conversion from a
        unsafe { &*(path as *const str as *const SystemVirtualPath) }
    }

    pub fn to_path_buf(&self) -> SystemVirtualPathBuf {
        SystemVirtualPathBuf(self.0.to_string())
    }

    #[doc = " Extracts the file extension, if possible."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ruff_db::system::SystemVirtualPath;"]
    #[doc = ""]
    #[doc = " assert_eq!(None, SystemVirtualPath::new(\"untitled:Untitled-1\").extension());"]
    #[doc = " assert_eq!(\"ipynb\", SystemVirtualPath::new(\"untitled:Untitled-1.ipynb\").extension().unwrap());"]
    #[doc = " assert_eq!(\"ipynb\", SystemVirtualPath::new(\"vscode-notebook-cell:Untitled-1.ipynb\").extension().unwrap());"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " See [`Path::extension`] for more details."]
    pub fn extension(&self) -> Option<&str> {
        Path::new(&self.0).extension().and_then(|ext| ext.to_str())
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Eq, PartialEq, Clone, Hash, PartialOrd, Ord, get_size2::GetSize)]
pub struct SystemVirtualPathBuf(String);

impl SystemVirtualPathBuf {
    #[inline]
    pub const fn as_path(&self) -> &SystemVirtualPath {
        SystemVirtualPath::new(self.0.as_str())
    }
}

impl From<&SystemVirtualPath> for Box<SystemVirtualPath> {
    fn from(path: &SystemVirtualPath) -> Self {
        Box::from(path.to_path_buf())
    }
}

impl From<SystemVirtualPathBuf> for Box<SystemVirtualPath> {
    fn from(path: SystemVirtualPathBuf) -> Self {
        let path = Box::into_raw(path.0.into_boxed_str()) as *mut SystemVirtualPath;
        // SAFETY: SystemVirtualPath is marked as #[repr(transparent)] so the conversion from a
        unsafe { Box::from_raw(path) }
    }
}

impl Clone for Box<SystemVirtualPath> {
    fn clone(&self) -> Self {
        Box::from(&**self)
    }
}

impl get_size2::GetSize for Box<SystemVirtualPath> {
    fn get_heap_size_with_tracker<T: get_size2::GetSizeTracker>(&self, tracker: T) -> (usize, T) {
        (std::mem::size_of_val(&**self), tracker)
    }
}

impl From<String> for SystemVirtualPathBuf {
    fn from(value: String) -> Self {
        SystemVirtualPathBuf(value)
    }
}

impl AsRef<SystemVirtualPath> for SystemVirtualPathBuf {
    #[inline]
    fn as_ref(&self) -> &SystemVirtualPath {
        self.as_path()
    }
}

impl AsRef<SystemVirtualPath> for SystemVirtualPath {
    #[inline]
    fn as_ref(&self) -> &SystemVirtualPath {
        self
    }
}

impl AsRef<SystemVirtualPath> for str {
    #[inline]
    fn as_ref(&self) -> &SystemVirtualPath {
        SystemVirtualPath::new(self)
    }
}

impl AsRef<SystemVirtualPath> for String {
    #[inline]
    fn as_ref(&self) -> &SystemVirtualPath {
        SystemVirtualPath::new(self)
    }
}

impl Deref for SystemVirtualPathBuf {
    type Target = SystemVirtualPath;

    fn deref(&self) -> &Self::Target {
        self.as_path()
    }
}

impl std::fmt::Debug for SystemVirtualPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Display for SystemVirtualPath {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Debug for SystemVirtualPathBuf {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::fmt::Display for SystemVirtualPathBuf {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[cfg(feature = "cache")]
impl ruff_cache::CacheKey for SystemVirtualPath {
    fn cache_key(&self, hasher: &mut ruff_cache::CacheKeyHasher) {
        self.as_str().cache_key(hasher);
    }
}

#[cfg(feature = "cache")]
impl ruff_cache::CacheKey for SystemVirtualPathBuf {
    fn cache_key(&self, hasher: &mut ruff_cache::CacheKeyHasher) {
        self.as_path().cache_key(hasher);
    }
}

impl Borrow<SystemVirtualPath> for SystemVirtualPathBuf {
    fn borrow(&self) -> &SystemVirtualPath {
        self.as_path()
    }
}

#[doc = " Deduplicates identical paths and removes nested paths."]
#[doc = ""]
#[doc = " # Examples"]
#[doc = " ```rust"]
#[doc = " use ruff_db::system::{SystemPath, deduplicate_nested_paths};///"]
#[doc = ""]
#[doc = " let paths = vec![SystemPath::new(\"/a/b/c\"), SystemPath::new(\"/a/b\"), SystemPath::new(\"/a/beta\"), SystemPath::new(\"/a/b/c\")];"]
#[doc = " assert_eq!(deduplicate_nested_paths(paths).collect::<Vec<_>>(), &[SystemPath::new(\"/a/b\"), SystemPath::new(\"/a/beta\")]);"]
#[doc = " ```"]
pub fn deduplicate_nested_paths<P, I>(paths: I) -> DeduplicatedNestedPathsIter<P>
where
    I: IntoIterator<Item = P>,
    P: AsRef<SystemPath>,
{
    DeduplicatedNestedPathsIter::new(paths)
}

pub struct DeduplicatedNestedPathsIter<P> {
    inner: std::vec::IntoIter<P>,
    next: Option<P>,
}

impl<P> DeduplicatedNestedPathsIter<P>
where
    P: AsRef<SystemPath>,
{
    fn new<I>(paths: I) -> Self
    where
        I: IntoIterator<Item = P>,
    {
        let mut paths = paths.into_iter().collect::<Vec<_>>();
        paths.sort_unstable_by(|left, right| left.as_ref().cmp(right.as_ref()));

        let mut iter = paths.into_iter();

        Self {
            next: iter.next(),
            inner: iter,
        }
    }
}

impl<P> Iterator for DeduplicatedNestedPathsIter<P>
where
    P: AsRef<SystemPath>,
{
    type Item = P;

    fn next(&mut self) -> Option<Self::Item> {
        let current = self.next.take()?;

        for next in self.inner.by_ref() {
            if !next.as_ref().starts_with(current.as_ref()) {
                self.next = Some(next);
                break;
            }
        }

        Some(current)
    }
}

#[cfg(test)]
mod tests {
    use super::{SystemPath, SystemPathBuf};

    #[test]
    fn component_equality_and_borrowed_lookup() {
        let paths = dashmap::DashMap::new();
        paths.insert(SystemPathBuf::from("a/b"), 1);

        for alias in ["a/b", "a//b", "a/./b", "a/b/", "a/b/."] {
            let path = SystemPath::new(alias);
            assert_eq!(path, SystemPath::new("a/b"));
            assert_eq!(paths.get(path).map(|value| *value), Some(1));
        }
        for distinct in ["./a/b", "a/x/../b", "a/c"] {
            let path = SystemPath::new(distinct);
            assert_ne!(path, SystemPath::new("a/b"));
            assert!(paths.get(path).is_none());
        }
        assert_ne!(SystemPath::new(""), SystemPath::new("."));
    }

    #[test]
    #[cfg(windows)]
    fn windows_component_equality_and_borrowed_lookup() {
        let paths = dashmap::DashMap::new();
        paths.insert(SystemPathBuf::from(r"C:\a\b"), 1);

        for alias in [r"C:\a\b", "C:/a/b", r"C:\a\.\b"] {
            assert_eq!(
                paths.get(SystemPath::new(alias)).map(|value| *value),
                Some(1)
            );
        }
        for distinct in [r"C:\a\x\..\b", r"\\?\C:\a\b"] {
            assert!(paths.get(SystemPath::new(distinct)).is_none());
        }
    }
}
