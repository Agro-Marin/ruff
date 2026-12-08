use ruff_db::files::File;
use ruff_python_ast::PythonVersion;

use crate::{Db, ModuleResolveMode, SearchPaths, search_paths};

#[salsa::interned(debug, heap_size = ruff_memory_usage::heap_size)]
pub struct ResolverEnvironment<'db> {
    #[returns(copy)]
    pub python_version: PythonVersion,

    #[returns(ref)]
    pub search_paths: SearchPaths,
}

impl get_size2::GetSize for ResolverEnvironment<'_> {}

impl<'db> ResolverEnvironment<'db> {
    pub fn display_search_paths(
        self,
        db: &'db dyn Db,
        mode: ModuleResolveMode,
    ) -> impl std::fmt::Display {
        std::fmt::from_fn(move |f| {
            let mut paths = search_paths(db, self, mode).peekable();

            if paths.peek().is_none() {
                return f.write_str("[]");
            }

            writeln!(f, "[")?;
            for path in paths {
                writeln!(f, "  {path},")?;
            }
            f.write_str("]")
        })
    }
}

#[doc = " A file interpreted within a particular module-resolution environment."]
#[doc = ""]
#[doc = " The same file can resolve imports differently depending on the Python version and search paths"]
#[doc = " used to interpret it."]
#[doc = ""]
#[doc = " For example, consider a file containing:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " from zipfile._path import Path"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Typeshed makes `zipfile._path` available only on Python 3.12 and newer:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " resolve_module(ResolverFile(shared.py, Python 3.11), \"zipfile._path\")"]
#[doc = "     -> unresolved"]
#[doc = ""]
#[doc = " resolve_module(ResolverFile(shared.py, Python 3.12), \"zipfile._path\")"]
#[doc = "     -> zipfile/_path/__init__.pyi"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Search paths can also change which file an import resolves to, even when the Python version is"]
#[doc = " identical:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " resolve_module(ResolverFile(shared.py, project environment), \"dependency\")"]
#[doc = "     -> .venv/lib/dependency.py"]
#[doc = ""]
#[doc = " resolve_module(ResolverFile(shared.py, script environment), \"dependency\")"]
#[doc = "     -> .script-venv/lib/dependency.py"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Including the resolver environment in the file's identity keeps these resolution results"]
#[doc = " separate. Projects and scripts with equivalent resolver environments can still share resolution"]
#[doc = " results."]
#[salsa::interned(debug, heap_size = ruff_memory_usage::heap_size)]
pub struct ResolverFile<'db> {
    #[returns(copy)]
    pub file: File,

    #[returns(copy)]
    pub environment: ResolverEnvironment<'db>,
}

impl get_size2::GetSize for ResolverFile<'_> {}
