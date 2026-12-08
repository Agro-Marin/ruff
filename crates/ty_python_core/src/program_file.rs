use ruff_db::PythonFile;
use ruff_db::files::File;
use ruff_python_ast::PythonVersion;
use ty_module_resolver::{ResolverEnvironment, ResolverFile};

use crate::{Db, program::Program};

#[doc = " A file interpreted within a particular Python program."]
#[doc = ""]
#[doc = " The same file can participate in multiple programs, each with different Python versions, search"]
#[doc = " paths, or other settings that affect type inference."]
#[doc = ""]
#[doc = " For example:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " project/"]
#[doc = " ├── app.py         # Project program: Python 3.11"]
#[doc = " ├── generate.py    # Script program:  Python 3.12"]
#[doc = " └── shared.py      # Imported by both"]
#[doc = " ```"]
#[doc = ""]
#[doc = " In `shared.py`, version-dependent code can produce different types:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " import sys"]
#[doc = ""]
#[doc = " if sys.version_info >= (3, 12):"]
#[doc = "     value = 1"]
#[doc = " else:"]
#[doc = "     value = \"one\""]
#[doc = " ```"]
#[doc = ""]
#[doc = " The two interpretations therefore need separate semantic identities:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " ProgramFile(shared.py, project program) -> value: str"]
#[doc = " ProgramFile(shared.py, script program)  -> value: int"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Semantic queries, such as `semantic_index`, use `ProgramFile` to avoid sharing results between"]
#[doc = " incompatible programs. Lower-level operations use narrower identities where possible:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " program_file.python_file(db)   -> File + Python version"]
#[doc = " program_file.resolver_file(db) -> File + resolver environment"]
#[doc = " ```"]
#[doc = ""]
#[doc = " This allows programs with the same Python version to share parsed syntax, and programs with"]
#[doc = " equivalent resolver environments to share module resolution, while keeping type inference"]
#[doc = " isolated."]
#[salsa::interned(
    debug,
    constructor = new_internal,
    heap_size = ruff_memory_usage::heap_size
)]
pub struct ProgramFile<'db> {
    #[returns(copy)]
    pub python_file: PythonFile<'db>,

    #[returns(copy)]
    pub program: Program<'db>,
}

impl get_size2::GetSize for ProgramFile<'_> {}

impl<'db> ProgramFile<'db> {
    pub fn new(db: &'db dyn Db, file: File, program: Program<'db>) -> Self {
        let python_file = PythonFile::new(db, file, program.python_version(db));
        Self::new_internal(db, python_file, program)
    }

    pub fn file(self, db: &'db dyn Db) -> File {
        self.python_file(db).file(db)
    }

    pub fn resolver_environment(self, db: &'db dyn Db) -> ResolverEnvironment<'db> {
        self.program(db).resolver_environment(db)
    }

    pub fn resolver_file(self, db: &'db dyn Db) -> ResolverFile<'db> {
        ResolverFile::new(db, self.file(db), self.resolver_environment(db))
    }

    pub fn python_version(self, db: &'db dyn Db) -> PythonVersion {
        self.program(db).python_version(db)
    }
}
