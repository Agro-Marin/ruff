use std::collections::{BTreeMap, BTreeSet};

use char_str::CharStr;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ty_module_resolver::{
    ImportingFile, Module, ModuleName, editable_search_paths, file_to_module,
    resolve_real_shadowable_module,
};
use ty_python_core::ProgramFile;

use crate::Db;

#[salsa::tracked(returns(as_ref), heap_size=ruff_memory_usage::heap_size)]
pub(crate) fn missing_direct_dependency<'db>(
    db: &'db dyn Db,
    importing_file: ProgramFile<'db>,
    imported_module: Module<'db>,
) -> Option<MissingDependency> {
    let metadata = db.dependency_metadata(importing_file.file(db))?;
    metadata.missing_dependency(db, importing_file, imported_module)
}

#[salsa::tracked]
pub(crate) fn is_direct_dependency<'db>(
    db: &'db dyn Db,
    importing_file: ProgramFile<'db>,
    imported_module: Module<'db>,
) -> bool {
    let Some(metadata) = db.dependency_metadata(importing_file.file(db)) else {
        return false;
    };
    let Some(project) = metadata.project_for_file(db, importing_file) else {
        return false;
    };
    let Some(id) = metadata.import_owner(db, importing_file, imported_module) else {
        return false;
    };

    project.dependencies.contains(id)
        || (project.group_dependencies.contains(id)
            && !metadata.is_package_file(db, importing_file, project))
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct DependencyMetadata {
    pub projects: Box<[DependencyProject]>,
    pub distributions: BTreeMap<CharStr, DependencyDistribution>,
    pub module_owners: BTreeMap<ModuleName, Box<[CharStr]>>,
}

impl DependencyMetadata {
    fn project_for_file(&self, db: &dyn Db, file: ProgramFile<'_>) -> Option<&DependencyProject> {
        let path = file.file(db).path(db).as_system_path()?;
        self.projects
            .iter()
            .filter(|project| match project.kind {
                DependencyProjectKind::Project => path.starts_with(&project.path),
                DependencyProjectKind::Script => path == project.path.as_path(),
            })
            .max_by_key(|project| project.path.as_str().len())
    }

    fn missing_dependency<'db>(
        &self,
        db: &'db dyn Db,
        importing_file: ProgramFile<'db>,
        imported_module: Module<'db>,
    ) -> Option<MissingDependency> {
        let project = self.project_for_file(db, importing_file)?;
        let id = self.import_owner(db, importing_file, imported_module)?;

        if project.distribution.as_deref() == Some(id) || project.dependencies.contains(id) {
            return None;
        }

        let group_dependency = project.group_dependencies.contains(id);
        if group_dependency && !self.is_package_file(db, importing_file, project) {
            return None;
        }

        Some(MissingDependency {
            distribution_name: self.distributions.get(id)?.name.clone(),
            group_dependency,
            project_kind: project.kind,
        })
    }

    fn import_owner<'db>(
        &self,
        db: &'db dyn Db,
        importing_file: ProgramFile<'db>,
        imported_module: Module<'db>,
    ) -> Option<&str> {
        let runtime_module = resolve_real_shadowable_module(
            db,
            ImportingFile::File(
                importing_file.file(db),
                importing_file.resolver_environment(db),
            ),
            imported_module.name(db),
        )
        .unwrap_or(imported_module);
        self.owner(db, runtime_module)
    }

    fn owner<'db>(&self, db: &'db dyn Db, module: Module<'db>) -> Option<&str> {
        let search_path = module.search_path(db)?;
        if search_path.is_standard_library() {
            if module.name(db).first_component() != "typing_extensions" {
                return None;
            }
        } else if !search_path.is_site_packages() {
            if let Some(path) = module
                .file(db)
                .and_then(|file| file.path(db).as_system_path())
                && let Some(owner) = self.editable_owner(path)
            {
                return Some(owner);
            }

            if !search_path.is_editable() {
                return None;
            }
        }

        self.module_owner(module.name(db))
    }

    fn module_owner(&self, module: &ModuleName) -> Option<&str> {
        let owners = module
            .ancestors()
            .find_map(|name| self.module_owners.get(&name))?;

        match owners.as_ref() {
            [owner] => Some(owner.as_str()),
            _ => None,
        }
    }

    fn editable_owner(&self, path: &SystemPath) -> Option<&str> {
        let mut owner = None;
        let mut longest_root = 0;

        for (id, distribution) in &self.distributions {
            let Some(root) = &distribution.editable_path else {
                continue;
            };
            if !path.starts_with(root) {
                continue;
            }

            match root.as_str().len().cmp(&longest_root) {
                std::cmp::Ordering::Greater => {
                    longest_root = root.as_str().len();
                    owner = Some(id.as_str());
                }
                std::cmp::Ordering::Equal => owner = None,
                std::cmp::Ordering::Less => {}
            }
        }

        owner
    }

    fn is_package_file(
        &self,
        db: &dyn Db,
        file: ProgramFile<'_>,
        project: &DependencyProject,
    ) -> bool {
        let Some(id) = &project.distribution else {
            return false;
        };

        if let Some(module) = file_to_module(db, file.resolver_file(db))
            && self.module_owner(module.name(db)) == Some(id.as_str())
        {
            return true;
        }

        let Some(root) = self
            .distributions
            .get(id)
            .and_then(|distribution| distribution.editable_path.as_ref())
        else {
            return false;
        };
        let Some(path) = file.file(db).path(db).as_system_path() else {
            return false;
        };

        editable_search_paths(db, file.resolver_environment(db)).any(|search_root| {
            search_root != root.as_path()
                && search_root.starts_with(root)
                && path.starts_with(search_root)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct DependencyProject {
    pub path: SystemPathBuf,
    pub kind: DependencyProjectKind,
    pub distribution: Option<CharStr>,
    pub dependencies: BTreeSet<CharStr>,
    pub group_dependencies: BTreeSet<CharStr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize)]
pub enum DependencyProjectKind {
    Project,
    Script,
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct DependencyDistribution {
    pub name: CharStr,
    pub editable_path: Option<SystemPathBuf>,
}

#[derive(Debug, PartialEq, Eq, get_size2::GetSize)]
pub(crate) struct MissingDependency {
    pub(crate) distribution_name: CharStr,
    pub(crate) group_dependency: bool,
    pub(crate) project_kind: DependencyProjectKind,
}
