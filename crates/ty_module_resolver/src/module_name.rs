use std::fmt;
use std::num::NonZeroU32;
use std::ops::Deref;

use compact_str::{CompactString, ToCompactString};

use ruff_db::files::File;
use ruff_python_ast::{self as ast, PythonVersion};
use ruff_python_stdlib::identifiers::is_identifier;

use crate::db::Db;
use crate::resolve::file_to_module;
use crate::{ResolverEnvironment, ResolverFile};

#[derive(Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord, get_size2::GetSize)]
pub struct ModuleName(compact_str::CompactString);

impl ModuleName {
    #[inline]
    #[must_use]
    pub fn new(name: &str) -> Option<Self> {
        Self::is_valid_name(name).then(|| Self(CompactString::from(name)))
    }

    #[doc = " Creates a new module name for `name` where `name` is a static string."]
    #[doc = " Returns `Some` if `name` is a valid, absolute module name and `None` otherwise."]
    #[doc = ""]
    #[doc = " The module name is invalid if:"]
    #[doc = ""]
    #[doc = " * The name is empty"]
    #[doc = " * The name is relative"]
    #[doc = " * The name ends with a `.`"]
    #[doc = " * The name contains a sequence of multiple dots"]
    #[doc = " * A component of a name (the part between two dots) isn't a valid python identifier."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " assert_eq!(ModuleName::new_static(\"foo.bar\").as_deref(), Some(\"foo.bar\"));"]
    #[doc = " assert_eq!(ModuleName::new_static(\"\"), None);"]
    #[doc = " assert_eq!(ModuleName::new_static(\"..foo\"), None);"]
    #[doc = " assert_eq!(ModuleName::new_static(\".foo\"), None);"]
    #[doc = " assert_eq!(ModuleName::new_static(\"foo.\"), None);"]
    #[doc = " assert_eq!(ModuleName::new_static(\"foo..bar\"), None);"]
    #[doc = " assert_eq!(ModuleName::new_static(\"2000\"), None);"]
    #[doc = " ```"]
    #[inline]
    #[must_use]
    pub fn new_static(name: &'static str) -> Option<Self> {
        Self::is_valid_name(name).then(|| Self(CompactString::const_new(name)))
    }

    #[must_use]
    fn is_valid_name(name: &str) -> bool {
        !name.is_empty() && name.split('.').all(is_identifier)
    }

    #[doc = " An iterator over the components of the module name:"]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " assert_eq!(ModuleName::new_static(\"foo.bar.baz\").unwrap().components().collect::<Vec<_>>(), vec![\"foo\", \"bar\", \"baz\"]);"]
    #[doc = " ```"]
    pub fn components(&self) -> impl DoubleEndedIterator<Item = &str> {
        self.0.split('.')
    }

    #[doc = " Returns the first component in this module name."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " assert_eq!(ModuleName::new_static(\"foo.bar.baz\").unwrap().first_component(), \"foo\");"]
    #[doc = " ```"]
    #[must_use]
    pub fn first_component(&self) -> &str {
        self.components()
            .next()
            .expect("at least one module component")
    }

    #[doc = " Returns the last component in this module name."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " assert_eq!(ModuleName::new_static(\"foo.bar.baz\").unwrap().last_component(), \"baz\");"]
    #[doc = " ```"]
    #[must_use]
    pub fn last_component(&self) -> &str {
        self.components()
            .next_back()
            .expect("at least one module component")
    }

    #[doc = " The name of this module's immediate parent, if it has a parent."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " assert_eq!(ModuleName::new_static(\"foo.bar\").unwrap().parent(), Some(ModuleName::new_static(\"foo\").unwrap()));"]
    #[doc = " assert_eq!(ModuleName::new_static(\"foo.bar.baz\").unwrap().parent(), Some(ModuleName::new_static(\"foo.bar\").unwrap()));"]
    #[doc = " assert_eq!(ModuleName::new_static(\"root\").unwrap().parent(), None);"]
    #[doc = " ```"]
    #[must_use]
    pub fn parent(&self) -> Option<ModuleName> {
        let (parent, _) = self.0.rsplit_once('.')?;
        Some(Self(parent.to_compact_string()))
    }

    #[doc = " Returns `true` if the name starts with `other`."]
    #[doc = ""]
    #[doc = " This is equivalent to checking if `self` is a sub-module of `other`."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " assert!(ModuleName::new_static(\"foo.bar\").unwrap().starts_with(&ModuleName::new_static(\"foo\").unwrap()));"]
    #[doc = ""]
    #[doc = " assert!(!ModuleName::new_static(\"foo.bar\").unwrap().starts_with(&ModuleName::new_static(\"bar\").unwrap()));"]
    #[doc = " assert!(!ModuleName::new_static(\"foo_bar\").unwrap().starts_with(&ModuleName::new_static(\"foo\").unwrap()));"]
    #[doc = " ```"]
    #[must_use]
    pub fn starts_with(&self, other: &ModuleName) -> bool {
        let mut self_components = self.components();
        let other_components = other.components();

        for other_component in other_components {
            if self_components.next() != Some(other_component) {
                return false;
            }
        }

        true
    }

    #[doc = " Given a parent module name of this module name, return the relative"]
    #[doc = " portion of this module name."]
    #[doc = ""]
    #[doc = " For example, a parent module name of `importlib` with this module name"]
    #[doc = " as `importlib.resources`, this returns `resources`."]
    #[doc = ""]
    #[doc = " If `parent` isn't a parent name of this module name, then this returns"]
    #[doc = " `None`."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " This example shows some cases where `parent` is an actual parent of the"]
    #[doc = " module name:"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " let this = ModuleName::new_static(\"importlib.resources\").unwrap();"]
    #[doc = " let parent = ModuleName::new_static(\"importlib\").unwrap();"]
    #[doc = " assert_eq!(this.relative_to(&parent), ModuleName::new_static(\"resources\"));"]
    #[doc = ""]
    #[doc = " let this = ModuleName::new_static(\"foo.bar.baz.quux\").unwrap();"]
    #[doc = " let parent = ModuleName::new_static(\"foo.bar\").unwrap();"]
    #[doc = " assert_eq!(this.relative_to(&parent), ModuleName::new_static(\"baz.quux\"));"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " This shows some cases where it isn't a parent:"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " let this = ModuleName::new_static(\"importliblib.resources\").unwrap();"]
    #[doc = " let parent = ModuleName::new_static(\"importlib\").unwrap();"]
    #[doc = " assert_eq!(this.relative_to(&parent), None);"]
    #[doc = ""]
    #[doc = " let this = ModuleName::new_static(\"foo.bar.baz.quux\").unwrap();"]
    #[doc = " let parent = ModuleName::new_static(\"foo.barbaz\").unwrap();"]
    #[doc = " assert_eq!(this.relative_to(&parent), None);"]
    #[doc = ""]
    #[doc = " let this = ModuleName::new_static(\"importlibbbbb.resources\").unwrap();"]
    #[doc = " let parent = ModuleName::new_static(\"importlib\").unwrap();"]
    #[doc = " assert_eq!(this.relative_to(&parent), None);"]
    #[doc = " ```"]
    #[must_use]
    pub fn relative_to(&self, parent: &ModuleName) -> Option<ModuleName> {
        let relative_name = self.0.strip_prefix(&*parent.0)?.strip_prefix('.')?;
        assert!(!relative_name.is_empty());
        debug_assert!(self.starts_with(parent));
        Some(ModuleName(CompactString::from(relative_name)))
    }

    #[must_use]
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[doc = " Construct a [`ModuleName`] from a sequence of parts."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " assert_eq!(&*ModuleName::from_components([\"a\"]).unwrap(), \"a\");"]
    #[doc = " assert_eq!(&*ModuleName::from_components([\"a\", \"b\"]).unwrap(), \"a.b\");"]
    #[doc = " assert_eq!(&*ModuleName::from_components([\"a\", \"b\", \"c\"]).unwrap(), \"a.b.c\");"]
    #[doc = ""]
    #[doc = " assert_eq!(ModuleName::from_components([\"a-b\"]), None);"]
    #[doc = " assert_eq!(ModuleName::from_components([\"a\", \"a-b\"]), None);"]
    #[doc = " assert_eq!(ModuleName::from_components([\"a\", \"b\", \"a-b-c\"]), None);"]
    #[doc = " ```"]
    #[must_use]
    pub fn from_components<'a>(components: impl IntoIterator<Item = &'a str>) -> Option<Self> {
        let mut components = components.into_iter();
        let first_part = components.next()?;
        if !is_identifier(first_part) {
            return None;
        }
        let mut name = CompactString::from(first_part);
        for part in components {
            if !is_identifier(part) {
                return None;
            }
            name.push('.');
            name.push_str(part);
        }
        Some(Self(name))
    }

    #[must_use]
    pub fn join(&self, other: &ModuleName) -> Self {
        let mut name = self.clone();
        name.extend(other);
        name
    }

    #[doc = " Extend `self` with the components of `other`"]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " let mut module_name = ModuleName::new_static(\"foo\").unwrap();"]
    #[doc = " module_name.extend(&ModuleName::new_static(\"bar\").unwrap());"]
    #[doc = " assert_eq!(&module_name, \"foo.bar\");"]
    #[doc = " module_name.extend(&ModuleName::new_static(\"baz.eggs.ham\").unwrap());"]
    #[doc = " assert_eq!(&module_name, \"foo.bar.baz.eggs.ham\");"]
    #[doc = " ```"]
    pub fn extend(&mut self, other: &ModuleName) {
        self.0.push('.');
        self.0.push_str(other);
    }

    #[doc = " Returns an iterator of this module name and all of its parent modules."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " assert_eq!("]
    #[doc = "     ModuleName::new_static(\"foo.bar.baz\").unwrap().ancestors().collect::<Vec<_>>(),"]
    #[doc = "     vec!["]
    #[doc = "         ModuleName::new_static(\"foo.bar.baz\").unwrap(),"]
    #[doc = "         ModuleName::new_static(\"foo.bar\").unwrap(),"]
    #[doc = "         ModuleName::new_static(\"foo\").unwrap(),"]
    #[doc = "     ],"]
    #[doc = " );"]
    #[doc = " ```"]
    pub fn ancestors(&self) -> impl Iterator<Item = Self> {
        std::iter::successors(Some(self.clone()), Self::parent)
    }

    pub fn from_import_statement<'db>(
        db: &'db dyn Db,
        importing_file: ImportingFile<'db>,
        node: &ast::StmtImportFrom,
    ) -> Result<Self, ModuleNameResolutionError> {
        let ast::StmtImportFrom {
            module,
            level,
            names: _,
            is_lazy: _,
            range: _,
            node_index: _,
        } = node;
        Self::from_identifier_parts(db, importing_file, module.as_deref(), *level)
    }

    pub fn from_identifier_parts<'db>(
        db: &'db dyn Db,
        importing_file: ImportingFile<'db>,
        module: Option<&str>,
        level: u32,
    ) -> Result<Self, ModuleNameResolutionError> {
        if let Some(level) = NonZeroU32::new(level) {
            relative_module_name(db, importing_file.resolver_file(db), module, level)
        } else {
            module
                .and_then(Self::new)
                .ok_or(ModuleNameResolutionError::InvalidSyntax)
        }
    }

    pub fn package_for_file<'db>(
        db: &'db dyn Db,
        importing_file: ImportingFile<'db>,
    ) -> Result<Self, ModuleNameResolutionError> {
        Self::from_identifier_parts(db, importing_file, None, 1)
    }

    #[doc = " Returns `true` if the module name given appears to be a test module."]
    #[doc = ""]
    #[doc = " This routine is meant to codify a Python ecosystem convention. That is,"]
    #[doc = " a module is considered a test module if any of the following are true:"]
    #[doc = ""]
    #[doc = " * Any non-root component is `test` or `tests`"]
    #[doc = "   (e.g., `numpy.tests.test_core`)."]
    #[doc = " * The final component is `conftest` (pytest configuration)."]
    #[doc = ""]
    #[doc = " Note that top-level \"testing\" modules like `pandas.testing` are"]
    #[doc = " intentionally not filtered, as they provide utilities meant for external"]
    #[doc = " use."]
    #[doc = ""]
    #[doc = " # Usage"]
    #[doc = ""]
    #[doc = " Callers should be mindful when using this routine to filter items"]
    #[doc = " presented to end users. For example, auto-import uses this to filter"]
    #[doc = " completions offered, but only for completions outside of the end"]
    #[doc = " user's first party code. That is, end users still expect to see"]
    #[doc = " suggestions from their own test modules, but not for test modules in"]
    #[doc = " their dependencies."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " // Some positive examples."]
    #[doc = " let module_name = ModuleName::new_static(\"numpy.tests\").unwrap();"]
    #[doc = " assert!(module_name.is_test_module());"]
    #[doc = " let module_name = ModuleName::new_static(\"requests.test\").unwrap();"]
    #[doc = " assert!(module_name.is_test_module());"]
    #[doc = " let module_name = ModuleName::new_static(\"conftest\").unwrap();"]
    #[doc = " assert!(module_name.is_test_module());"]
    #[doc = " let module_name = ModuleName::new_static(\"foo.bar.conftest\").unwrap();"]
    #[doc = " assert!(module_name.is_test_module());"]
    #[doc = ""]
    #[doc = " // Some negative examples."]
    #[doc = " let module_name = ModuleName::new_static(\"foo.testing\").unwrap();"]
    #[doc = " assert!(!module_name.is_test_module());"]
    #[doc = " let module_name = ModuleName::new_static(\"tests\").unwrap();"]
    #[doc = " assert!(!module_name.is_test_module());"]
    #[doc = " let module_name = ModuleName::new_static(\"test\").unwrap();"]
    #[doc = " assert!(!module_name.is_test_module());"]
    #[doc = " let module_name = ModuleName::new_static(\"pytest\").unwrap();"]
    #[doc = " assert!(!module_name.is_test_module());"]
    #[doc = " let module_name = ModuleName::new_static(\"unittest\").unwrap();"]
    #[doc = " assert!(!module_name.is_test_module());"]
    #[doc = " ```"]
    pub fn is_test_module(&self) -> bool {
        if self.last_component() == "conftest" {
            return true;
        }
        self.components()
            .skip(1)
            .any(|c| c == "test" || c == "tests")
    }

    #[doc = " Returns `true` if the module name is considered private."]
    #[doc = ""]
    #[doc = " This routine is meant to codify a Python ecosystem convention. That is,"]
    #[doc = " a module is considered private if itself or any of its parent modules"]
    #[doc = " starts with a `_`."]
    #[doc = ""]
    #[doc = " # Usage"]
    #[doc = ""]
    #[doc = " Callers should be mindful when using this routine to filter items"]
    #[doc = " presented to end users. For example, auto-import uses this to filter"]
    #[doc = " completions offered, but only for completions outside of the end user's"]
    #[doc = " first party code. That is, end users still expect to see suggestions"]
    #[doc = " from their private modules, but not for private modules in their"]
    #[doc = " dependencies."]
    #[doc = ""]
    #[doc = " # Examples"]
    #[doc = ""]
    #[doc = " ```"]
    #[doc = " use ty_module_resolver::ModuleName;"]
    #[doc = ""]
    #[doc = " let module_name = ModuleName::new_static(\"_foo\").unwrap();"]
    #[doc = " assert!(module_name.is_private());"]
    #[doc = " let module_name = ModuleName::new_static(\"foo._bar\").unwrap();"]
    #[doc = " assert!(module_name.is_private());"]
    #[doc = " let module_name = ModuleName::new_static(\"foo._bar.quux\").unwrap();"]
    #[doc = " assert!(module_name.is_private());"]
    #[doc = " ```"]
    pub fn is_private(&self) -> bool {
        self.components().any(|c| c.starts_with('_'))
    }
}

impl Deref for ModuleName {
    type Target = str;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl PartialEq<str> for ModuleName {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<ModuleName> for str {
    fn eq(&self, other: &ModuleName) -> bool {
        self == other.as_str()
    }
}

impl std::fmt::Display for ModuleName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[doc = " The file from which an import is resolved."]
#[doc = ""]
#[doc = " Most absolute imports only need the resolver environment. Creating a [`ResolverFile`] for each"]
#[doc = " such import would unnecessarily intern the file and environment together, even though that"]
#[doc = " combined identity is never used:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " resolve_module(ImportingFile::File(shared.py, environment), \"dependency\")"]
#[doc = "     -> resolve using environment; no ResolverFile needed"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Relative imports, on the other hand, need the importing file's module identity and therefore"]
#[doc = " require a [`ResolverFile`]:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " from .dependency import value"]
#[doc = "     -> importing_file.resolver_file(db)"]
#[doc = "     -> ResolverFile(shared.py, environment)"]
#[doc = " ```"]
#[doc = ""]
#[doc = " [`ImportingFile::File`] defers interning until such a code path actually calls"]
#[doc = " [`ImportingFile::resolver_file`]. Callers that already have an interned resolver file can pass"]
#[doc = " [`ImportingFile::ResolverFile`] to reuse it directly."]
#[derive(Clone, Copy)]
pub enum ImportingFile<'db> {
    ResolverFile(ResolverFile<'db>),
    File(File, ResolverEnvironment<'db>),
}

impl<'db> ImportingFile<'db> {
    pub fn file(self, db: &dyn Db) -> File {
        match self {
            Self::ResolverFile(file) => file.file(db),
            Self::File(file, _) => file,
        }
    }

    pub(crate) fn resolver_environment(self, db: &'db dyn Db) -> ResolverEnvironment<'db> {
        match self {
            Self::ResolverFile(file) => file.environment(db),
            Self::File(_, resolver_environment) => resolver_environment,
        }
    }

    pub fn python_version(self, db: &'db dyn Db) -> PythonVersion {
        self.resolver_environment(db).python_version(db)
    }

    pub fn resolver_file(self, db: &'db dyn Db) -> ResolverFile<'db> {
        match self {
            Self::ResolverFile(file) => file,
            Self::File(file, resolver_environment) => {
                ResolverFile::new(db, file, resolver_environment)
            }
        }
    }
}

fn relative_module_name<'db>(
    db: &'db dyn Db,
    importing_file: ResolverFile<'db>,
    tail: Option<&str>,
    level: NonZeroU32,
) -> Result<ModuleName, ModuleNameResolutionError> {
    let module = file_to_module(db, importing_file)
        .ok_or(ModuleNameResolutionError::UnknownCurrentModule)?;
    let mut level = level.get();

    if module.kind(db).is_package() {
        level = level.saturating_sub(1);
    }

    let mut module_name = module
        .name(db)
        .ancestors()
        .nth(level as usize)
        .ok_or(ModuleNameResolutionError::TooManyDots)?;

    if let Some(tail) = tail {
        let tail = ModuleName::new(tail).ok_or(ModuleNameResolutionError::InvalidSyntax)?;
        module_name.extend(&tail);
    }

    Ok(module_name)
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum ModuleNameResolutionError {
    InvalidSyntax,

    UnknownCurrentModule,

    TooManyDots,
}
