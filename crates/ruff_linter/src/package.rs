use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageRoot<'a> {
    Root { path: &'a Path },
    #[doc = " A nested package root. That is, a package root that's a subdirectory (direct or indirect) of"]
    #[doc = " another Python package root."]
    #[doc = ""]
    #[doc = " For example, `foo/bar/baz` in:"]
    #[doc = " ```text"]
    #[doc = " foo/"]
    #[doc = " ├── __init__.py"]
    #[doc = " └── bar/"]
    #[doc = "     └── baz/"]
    #[doc = "         └── __init__.py"]
    #[doc = " ```"]
    Nested { path: &'a Path },
}

impl<'a> PackageRoot<'a> {
    pub fn root(path: &'a Path) -> Self {
        Self::Root { path }
    }

    pub fn nested(path: &'a Path) -> Self {
        Self::Nested { path }
    }

    pub fn path(self) -> &'a Path {
        match self {
            Self::Root { path } => path,
            Self::Nested { path } => path,
        }
    }
}
