use std::fmt::{Formatter, Write};
use std::hash::Hasher;

use tracing::info;

use ruff_cache::{CacheKey, CacheKeyHasher};
use ruff_db::files::Files;
use ruff_db::system::{SystemPath, SystemPathBuf};
use rustc_hash::FxHashSet;
use ty_module_resolver::system_module_search_paths;

use crate::Project;
use crate::db::{Db, ProjectDatabase};
use crate::script::Script;
use crate::uv::UvMetadata;
use crate::watch::Watcher;

pub struct ProjectWatcher {
    watcher: Watcher,

    watched_paths: Vec<SystemPathBuf>,

    has_errored_paths: bool,

    cache_key: Option<u64>,
}

impl ProjectWatcher {
    pub fn new(watcher: Watcher, db: &mut ProjectDatabase) -> Self {
        let mut watcher = Self {
            watcher,
            watched_paths: Vec::new(),
            cache_key: None,
            has_errored_paths: false,
        };

        watcher.update(db);

        watcher
    }

    pub fn update(&mut self, db: &mut ProjectDatabase) {
        const MAX_RECONCILIATION_PASSES: usize = 10;

        for _ in 0..MAX_RECONCILIATION_PASSES {
            if !self.update_once(db) {
                return;
            }

            if self.cache_key == Some(watch_paths(db, db.project()).cache_key()) {
                return;
            }
        }

        tracing::warn!(
            "File watcher paths did not stabilize after {MAX_RECONCILIATION_PASSES} updates; changes outside the registered paths may be missed until the next update"
        );
    }

    fn update_once(&mut self, db: &mut ProjectDatabase) -> bool {
        let watch_plan = watch_paths(db, db.project());

        if self.cache_key == Some(watch_plan.cache_key()) {
            return false;
        }

        let paths = watch_plan.paths();
        let previously_watched = self.watched_paths.clone();
        let mut watcher_paths = self.watcher.paths_mut();
        let mut newly_covered_paths = Vec::new();

        let first_new_path = if !self.has_errored_paths && paths.starts_with(&self.watched_paths) {
            self.watched_paths.len()
        } else {
            for path in self.watched_paths.drain(..) {
                if let Err(error) = watcher_paths.remove(&path) {
                    info!("Failed to remove the file watcher for path `{path}`: {error}");
                }
            }
            0
        };

        self.has_errored_paths = false;

        for path in paths.iter().skip(first_new_path) {
            if let Err(error) = watcher_paths.add(path) {
                tracing::warn!(
                    "Failed to setup watcher for path `{path}`: {error}. You have to restart ty after making changes to files under this path or you might see stale results."
                );
                self.has_errored_paths = true;
            } else {
                if self.cache_key.is_some()
                    && !previously_watched
                        .iter()
                        .any(|watched| path.starts_with(watched))
                {
                    newly_covered_paths.push(path.clone());
                }
                self.watched_paths.push(path.clone());
            }
        }

        if let Err(error) = watcher_paths.commit() {
            tracing::warn!(
                "Failed to apply file watcher updates: {error}. You have to restart ty after making changes to watched files or you might see stale results."
            );
            self.has_errored_paths = true;
        }

        info!(
            "Set up file watchers for {}",
            DisplayWatchedPaths {
                paths: &self.watched_paths
            }
        );

        self.cache_key = Some(watch_plan.cache_key());

        if newly_covered_paths.is_empty() {
            return false;
        }

        Files::sync_all_recursive(db, newly_covered_paths);

        true
    }

    pub fn has_errored_paths(&self) -> bool {
        self.has_errored_paths
    }

    pub fn flush(&self) {
        self.watcher.flush();
    }

    pub fn stop(self) {
        self.watcher.stop();
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatchPaths {
    cache_key: u64,
    paths: Box<[SystemPathBuf]>,
}

impl WatchPaths {
    pub fn cache_key(&self) -> u64 {
        self.cache_key
    }

    pub fn paths(&self) -> &[SystemPathBuf] {
        &self.paths
    }
}

#[salsa::tracked(returns(ref))]
pub fn watch_paths(db: &dyn Db, project: Project) -> WatchPaths {
    let project_path = project.root(db);
    let workspace_root = project
        .metadata(db)
        .uv_workspace_metadata()
        .map(UvMetadata::workspace_root);
    let virtual_environment = project
        .program_settings(db)
        .virtual_environment()
        .filter(|environment| !environment.starts_with(project_path));

    let included_paths = ruff_db::system::deduplicate_nested_paths(
        std::iter::once(project_path).chain(workspace_root).chain(
            project
                .included_paths_list(db)
                .iter()
                .map(SystemPathBuf::as_path),
        ),
    );

    let environment = project.program(db).resolver_environment(db);
    let mut search_paths: Vec<_> = system_module_search_paths(db, environment).collect();
    for file in project.script_files(db).iter() {
        if let Some(script) = Script::for_file(db, file) {
            search_paths.extend(system_module_search_paths(
                db,
                script.program(db).resolver_environment(db),
            ));
        }
    }

    let module_paths = search_paths
        .into_iter()
        .filter(|path| *path != project_path);

    let paths: Vec<_> = included_paths
        .chain(virtual_environment)
        .chain(module_paths)
        .chain(project.metadata(db).extra_configuration_paths())
        .map(SystemPath::to_path_buf)
        .collect();

    let mut seen = FxHashSet::default();
    let mut unique_paths = Vec::new();
    for path in paths.into_iter().rev() {
        if seen.insert(path.clone()) {
            unique_paths.push(path);
        }
    }
    unique_paths.reverse();
    let paths = unique_paths.into_boxed_slice();

    let mut hasher = CacheKeyHasher::new();
    paths.cache_key(&mut hasher);
    WatchPaths {
        cache_key: hasher.finish(),
        paths,
    }
}

struct DisplayWatchedPaths<'a> {
    paths: &'a [SystemPathBuf],
}

impl std::fmt::Display for DisplayWatchedPaths<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_char('[')?;

        let mut iter = self.paths.iter();
        if let Some(first) = iter.next() {
            write!(f, "\"{first}\"")?;

            for path in iter {
                write!(f, ", \"{path}\"")?;
            }
        }

        f.write_char(']')
    }
}
