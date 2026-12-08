use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};
use anyhow::{anyhow, bail};
use globset::{Candidate, GlobSet};
use ignore::{DirEntry, Error, ParallelVisitor, WalkBuilder, WalkState};
use itertools::Itertools;
use log::debug;
use matchit::{InsertError, Match, Router};
use path_absolutize::path_dedot;
use path_slash::PathExt;
use rustc_hash::{FxHashMap, FxHashSet};

use ruff_linter::fs;
use ruff_linter::package::PackageRoot;
use ruff_linter::packaging::is_package;

use crate::configuration::Configuration;
use crate::pyproject::settings_toml;
use crate::settings::Settings;
use crate::{FileResolverSettings, pyproject};

#[derive(Debug)]
pub struct RootSettings {
    pub strategy: PyprojectDiscoveryStrategy,
    pub resolved: ResolvedSettings,
}

#[derive(Debug, Copy, Clone)]
pub enum PyprojectDiscoveryStrategy {
    Fixed,
    Hierarchical,
}

impl PyprojectDiscoveryStrategy {
    #[inline]
    const fn is_hierarchical(self) -> bool {
        matches!(self, PyprojectDiscoveryStrategy::Hierarchical)
    }
}

#[derive(Debug)]
pub struct Resolver<'a> {
    root_settings: &'a RootSettings,
    settings: Vec<ResolvedSettings>,
    router: Router<usize>,
}

impl<'a> Resolver<'a> {
    pub fn new(root_settings: &'a RootSettings) -> Self {
        Self {
            root_settings,
            settings: Vec::new(),
            router: Router::new(),
        }
    }

    #[inline]
    pub fn root_settings(&self) -> &Settings {
        &self.root_settings.resolved.settings
    }

    #[inline]
    fn is_hierarchical(&self) -> bool {
        self.root_settings.strategy.is_hierarchical()
    }

    #[inline]
    pub fn force_exclude(&self) -> bool {
        self.root_settings().file_resolver.force_exclude
    }

    #[inline]
    fn respect_gitignore(&self) -> bool {
        self.root_settings().file_resolver.respect_gitignore
    }

    fn add(&mut self, path: &Path, settings: ResolvedSettings) {
        self.settings.push(settings);

        let path = path.to_slash_lossy().replace('{', "{{").replace('}', "}}");

        match self
            .router
            .insert(format!("{path}/{{*filepath}}"), self.settings.len() - 1)
        {
            Ok(()) => {}
            Err(InsertError::Conflict { .. }) => {
                return;
            }
            Err(_) => unreachable!("file paths are escaped before being inserted in the router"),
        }

        self.router.insert(path, self.settings.len() - 1).unwrap();
    }

    pub fn resolve(&self, path: &Path) -> &Settings {
        &self.resolve_with_path(path).settings
    }

    pub fn resolve_with_path(&self, path: &Path) -> &ResolvedSettings {
        match self.root_settings.strategy {
            PyprojectDiscoveryStrategy::Fixed => &self.root_settings.resolved,
            PyprojectDiscoveryStrategy::Hierarchical => self
                .router
                .at(path.to_slash_lossy().as_ref())
                .map(|Match { value, .. }| &self.settings[*value])
                .unwrap_or(&self.root_settings.resolved),
        }
    }

    pub fn package_roots(
        &'a self,
        files: &[&'a Path],
    ) -> FxHashMap<&'a Path, Option<PackageRoot<'a>>> {
        let mut package_cache: FxHashMap<&Path, bool> = FxHashMap::default();
        for file in files {
            if file.ends_with("__init__.py") {
                if let Some(parent) = file.parent() {
                    package_cache.insert(parent, true);
                }
            }
        }

        let has_namespace_packages = self
            .settings()
            .any(|settings| !settings.linter.namespace_packages.is_empty());

        let mut package_roots: FxHashMap<&Path, Option<PackageRoot<'_>>> = FxHashMap::default();
        for file in files {
            if let Some(package) = file.parent() {
                package_roots.entry(package).or_insert_with(|| {
                    let namespace_packages = if has_namespace_packages {
                        self.resolve(file).linter.namespace_packages.as_slice()
                    } else {
                        &[]
                    };
                    detect_package_root_with_cache(package, namespace_packages, &mut package_cache)
                        .map(|path| PackageRoot::Root { path })
                });
            }
        }

        let mut router: Router<&Path> = Router::new();
        for root in package_roots
            .values()
            .flatten()
            .copied()
            .map(PackageRoot::path)
            .collect::<BTreeSet<_>>()
        {
            let path = root.to_slash_lossy().replace('{', "{{").replace('}', "}}");
            if let Ok(matched) = router.at_mut(&path) {
                debug!(
                    "Ignoring nested package root: {} (under {})",
                    root.display(),
                    matched.value.display()
                );
                package_roots.insert(root, Some(PackageRoot::nested(root)));
            } else {
                let _ = router.insert(format!("{path}/{{*filepath}}"), root);
            }
        }

        package_roots
    }

    pub fn settings(&self) -> impl Iterator<Item = &Settings> {
        std::iter::once(self.root_settings())
            .chain(self.settings.iter().map(|entry| &entry.settings))
    }
}

#[derive(Debug)]
pub struct ResolvedSettings {
    pub settings: Settings,
    config_path: Option<PathBuf>,
}

impl ResolvedSettings {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            config_path: None,
        }
    }

    fn new_with_path(settings: Settings, path: PathBuf) -> Self {
        debug_assert!(path.is_absolute());
        debug_assert_eq!(path.as_os_str(), fs::normalize_path(&path).as_os_str());
        Self {
            settings,
            config_path: Some(path),
        }
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }
}

fn detect_package_root_with_cache<'a>(
    path: &'a Path,
    namespace_packages: &[PathBuf],
    package_cache: &mut FxHashMap<&'a Path, bool>,
) -> Option<&'a Path> {
    let mut current = None;
    for parent in path.ancestors() {
        if !is_package_with_cache(parent, namespace_packages, package_cache) {
            return current;
        }
        current = Some(parent);
    }
    current
}

fn is_package_with_cache<'a>(
    path: &'a Path,
    namespace_packages: &[PathBuf],
    package_cache: &mut FxHashMap<&'a Path, bool>,
) -> bool {
    *package_cache
        .entry(path)
        .or_insert_with(|| is_package(path, namespace_packages))
}

pub trait ConfigurationTransformer {
    fn transform(&self, config: Configuration) -> Configuration;
}

#[derive(Default)]
struct ConfigurationCache {
    configurations: RwLock<FxHashMap<(PathBuf, PathBuf), Arc<Configuration>>>,
}

impl ConfigurationCache {
    fn get_or_try_insert_with(
        &self,
        path: &Path,
        project_root: &Path,
        load: impl FnOnce() -> Result<Configuration>,
    ) -> Result<Configuration> {
        let key = (path.to_path_buf(), project_root.to_path_buf());
        let cached = self.configurations.read().unwrap().get(&key).cloned();
        if let Some(configuration) = cached {
            return Ok((*configuration).clone());
        }

        let configuration = Arc::new(load()?);
        let shared = self
            .configurations
            .write()
            .unwrap()
            .entry(key)
            .or_insert_with(|| Arc::clone(&configuration))
            .clone();
        Ok((*shared).clone())
    }
}

pub fn resolve_configuration(
    initial_config_path: &Path,
    origin: ConfigurationOrigin<'_>,
) -> Result<Configuration> {
    resolve_configuration_with_cache(initial_config_path, origin, None)
        .map(|(_, configuration)| configuration)
}

fn resolve_configuration_with_cache(
    initial_config_path: &Path,
    origin: ConfigurationOrigin<'_>,
    configuration_cache: Option<&ConfigurationCache>,
) -> Result<(PathBuf, Configuration)> {
    let mut configurations = indexmap::IndexMap::new();
    let mut next = Some(fs::normalize_path(initial_config_path));
    while let Some(path) = next {
        if configurations.contains_key(&path) {
            bail!(format!(
                "Circular configuration detected: {chain}",
                chain = configurations
                    .keys()
                    .chain([&path])
                    .map(|p| format!("`{}`", p.display()))
                    .join(" extends "),
            ));
        }

        let project_root = origin.project_root(&path);
        let load = || {
            let options = pyproject::load_options(&path).with_context(|| {
                if configurations.is_empty() {
                    format!(
                        "Failed to load configuration `{path}`",
                        path = path.display()
                    )
                } else {
                    let chain = configurations
                        .keys()
                        .chain([&path])
                        .map(|p| format!("`{}`", p.display()))
                        .join(" extends ");
                    format!(
                        "Failed to load extended configuration `{path}` ({chain})",
                        path = path.display()
                    )
                }
            })?;
            Configuration::from_options(options, Some(&path), project_root)
        };
        let configuration = if let Some(cache) = configuration_cache {
            cache.get_or_try_insert_with(&path, project_root, load)?
        } else {
            load()?
        };

        next = configuration.extend.as_ref().map(|extend| {
            fs::normalize_path_to(
                extend,
                path.parent()
                    .expect("Expected pyproject.toml file to be in parent directory"),
            )
        });

        configurations.insert(path, configuration);
    }

    let mut configurations = configurations.into_iter();
    let (config_path, mut configuration) = configurations.next().unwrap();
    for (_, extend) in configurations {
        configuration = configuration.combine(extend);
    }

    Ok((
        config_path,
        configuration.apply_fallbacks(origin, initial_config_path),
    ))
}

fn resolve_scoped_settings(
    pyproject: &Path,
    transformer: &dyn ConfigurationTransformer,
    origin: ConfigurationOrigin<'_>,
    configuration_cache: Option<&ConfigurationCache>,
) -> Result<ResolvedSettings> {
    let (config_path, configuration) =
        resolve_configuration_with_cache(pyproject, origin, configuration_cache)?;
    let settings = transformer
        .transform(configuration)
        .into_settings(origin.project_root(pyproject))?;
    Ok(ResolvedSettings::new_with_path(settings, config_path))
}

pub fn resolve_root_settings(
    pyproject: &Path,
    transformer: &dyn ConfigurationTransformer,
    origin: ConfigurationOrigin<'_>,
) -> Result<ResolvedSettings> {
    resolve_scoped_settings(pyproject, transformer, origin, None)
}

#[derive(Debug, Clone, Copy)]
pub enum ConfigurationOrigin<'a> {
    Unknown,
    UserSpecified,
    UserSettings { fallback_directory: &'a Path },
    Ancestor,
}

impl ConfigurationOrigin<'_> {
    fn project_root(self, path: &Path) -> &Path {
        match self {
            Self::Unknown | Self::Ancestor => path
                .parent()
                .expect("Expected pyproject.toml file to be in parent directory"),
            Self::UserSpecified | Self::UserSettings { .. } => &path_dedot::CWD,
        }
    }
}

pub fn project_files_in_path<'a>(
    paths: &[PathBuf],
    root_settings: &'a RootSettings,
    transformer: &(dyn ConfigurationTransformer + Sync),
) -> Result<(Vec<Result<ResolvedFile, ignore::Error>>, Resolver<'a>)> {
    let mut paths: Vec<PathBuf> = paths.iter().map(fs::normalize_path).unique().collect();

    let mut resolver = Resolver::new(root_settings);
    let mut seen = FxHashSet::default();
    let configuration_cache = ConfigurationCache::default();

    if let Some(config_path) = &root_settings.resolved.config_path {
        seen.insert(config_path.parent().unwrap());
    }

    if resolver.is_hierarchical() {
        for path in &paths {
            for ancestor in path.ancestors() {
                if seen.insert(ancestor) {
                    if let Some(pyproject) = settings_toml(ancestor)? {
                        let settings = resolve_scoped_settings(
                            &pyproject,
                            transformer,
                            ConfigurationOrigin::Ancestor,
                            Some(&configuration_cache),
                        )?;
                        resolver.add(ancestor, settings);
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }

    if resolver.force_exclude() {
        paths.retain(|path| !is_file_excluded(path, &resolver));
        if paths.is_empty() {
            return Ok((vec![], resolver));
        }
    }

    let (first_path, rest_paths) = paths
        .split_first()
        .ok_or_else(|| anyhow!("Expected at least one path to search for Python files"))?;
    let mut builder = WalkBuilder::new(first_path);

    if let Ok(cwd) = std::env::current_dir() {
        builder.current_dir(cwd);
    }

    for path in rest_paths {
        builder.add(path);
    }
    builder.standard_filters(resolver.respect_gitignore());
    builder.hidden(false);

    builder.threads(ruff_db::max_parallelism().get().min(12));

    let walker = builder.build_parallel();

    let state = WalkPythonFilesState::new(resolver, configuration_cache);
    let mut visitor = PythonFilesVisitorBuilder::new(transformer, &state);
    walker.visit(&mut visitor);

    state.finish()
}

type ResolvedFiles = Vec<Result<ResolvedFile, ignore::Error>>;

struct WalkPythonFilesState<'config> {
    is_hierarchical: bool,
    merged: std::sync::Mutex<(ResolvedFiles, Result<()>)>,
    resolver: RwLock<Resolver<'config>>,
    configuration_cache: ConfigurationCache,
}

impl<'config> WalkPythonFilesState<'config> {
    fn new(resolver: Resolver<'config>, configuration_cache: ConfigurationCache) -> Self {
        Self {
            is_hierarchical: resolver.is_hierarchical(),
            merged: std::sync::Mutex::new((Vec::new(), Ok(()))),
            resolver: RwLock::new(resolver),
            configuration_cache,
        }
    }

    fn finish(self) -> Result<(Vec<Result<ResolvedFile, ignore::Error>>, Resolver<'config>)> {
        let (files, error) = self.merged.into_inner().unwrap();
        error?;

        let deduplicated_files = deduplicate_files(files);

        Ok((deduplicated_files, self.resolver.into_inner().unwrap()))
    }
}

fn deduplicate_files(mut files: ResolvedFiles) -> ResolvedFiles {
    files.sort_by(|a, b| match (a, b) {
        (Ok(a_file), Ok(b_file)) => a_file.cmp(b_file),
        (Ok(_), Err(_)) => Ordering::Less,
        (Err(_), Ok(_)) => Ordering::Greater,
        (Err(_), Err(_)) => Ordering::Equal,
    });

    files.dedup_by(|a, b| match (a, b) {
        (Ok(a_file), Ok(b_file)) => a_file.path() == b_file.path(),
        _ => false,
    });

    files
}

struct PythonFilesVisitorBuilder<'s, 'config> {
    state: &'s WalkPythonFilesState<'config>,
    transformer: &'s (dyn ConfigurationTransformer + Sync),
}

impl<'s, 'config> PythonFilesVisitorBuilder<'s, 'config> {
    fn new(
        transformer: &'s (dyn ConfigurationTransformer + Sync),
        state: &'s WalkPythonFilesState<'config>,
    ) -> Self {
        Self { state, transformer }
    }
}

struct PythonFilesVisitor<'s, 'config> {
    local_files: Vec<Result<ResolvedFile, ignore::Error>>,
    local_error: Result<()>,
    global: &'s WalkPythonFilesState<'config>,
    transformer: &'s (dyn ConfigurationTransformer + Sync),
}

impl<'config, 's> ignore::ParallelVisitorBuilder<'s> for PythonFilesVisitorBuilder<'s, 'config>
where
    'config: 's,
{
    fn build(&mut self) -> Box<dyn ignore::ParallelVisitor + 's> {
        Box::new(PythonFilesVisitor {
            local_files: vec![],
            local_error: Ok(()),
            global: self.state,
            transformer: self.transformer,
        })
    }
}

impl ParallelVisitor for PythonFilesVisitor<'_, '_> {
    fn visit(&mut self, result: std::result::Result<DirEntry, Error>) -> WalkState {
        if let Ok(entry) = &result {
            if entry.depth() > 0 {
                let path = entry.path();
                let resolver = self.global.resolver.read().unwrap();
                let settings = resolver.resolve(path);
                if let Some(file_name) = path.file_name() {
                    let file_path = Candidate::new(path);
                    let file_basename = Candidate::new(file_name);
                    if match_candidate_exclusion(
                        &file_path,
                        &file_basename,
                        &settings.file_resolver.exclude,
                    ) {
                        debug!("Ignored path via `exclude`: {path:?}");
                        return WalkState::Skip;
                    } else if match_candidate_exclusion(
                        &file_path,
                        &file_basename,
                        &settings.file_resolver.extend_exclude,
                    ) {
                        debug!("Ignored path via `extend-exclude`: {path:?}");
                        return WalkState::Skip;
                    }
                } else {
                    debug!("Ignored path due to error in parsing: {path:?}");
                    return WalkState::Skip;
                }
            }
        }

        if self.global.is_hierarchical {
            if let Ok(entry) = &result {
                if entry
                    .file_type()
                    .is_some_and(|file_type| file_type.is_dir())
                {
                    match settings_toml(entry.path()) {
                        Ok(Some(pyproject)) => match resolve_scoped_settings(
                            &pyproject,
                            self.transformer,
                            ConfigurationOrigin::Ancestor,
                            Some(&self.global.configuration_cache),
                        ) {
                            Ok(settings) => {
                                self.global
                                    .resolver
                                    .write()
                                    .unwrap()
                                    .add(entry.path(), settings);
                            }
                            Err(err) => {
                                self.local_error = Err(err);
                                return WalkState::Quit;
                            }
                        },
                        Ok(None) => {}
                        Err(err) => {
                            self.local_error = Err(err);
                            return WalkState::Quit;
                        }
                    }
                }
            }
        }

        match result {
            Ok(entry) => {
                let resolved = if entry.file_type().is_none_or(|ft| ft.is_dir()) {
                    None
                } else if entry.depth() == 0 {
                    Some(ResolvedFile::Root(entry.into_path()))
                } else {
                    let path = entry.path();
                    let resolver = self.global.resolver.read().unwrap();
                    let settings = resolver.resolve(path);
                    if settings.file_resolver.include.is_match(path) {
                        debug!("Included path via `include`: {path:?}");
                        Some(ResolvedFile::Nested(entry.into_path()))
                    } else if settings.file_resolver.extend_include.is_match(path) {
                        debug!("Included path via `extend-include`: {path:?}");
                        Some(ResolvedFile::Nested(entry.into_path()))
                    } else {
                        None
                    }
                };

                if let Some(resolved) = resolved {
                    self.local_files.push(Ok(resolved));
                }
            }
            Err(err) => {
                self.local_files.push(Err(err));
            }
        }

        WalkState::Continue
    }
}

impl Drop for PythonFilesVisitor<'_, '_> {
    fn drop(&mut self) {
        let mut merged = self.global.merged.lock().unwrap();
        let (files, error) = &mut *merged;

        if files.is_empty() {
            *files = std::mem::take(&mut self.local_files);
        } else {
            files.append(&mut self.local_files);
        }

        let local_error = std::mem::replace(&mut self.local_error, Ok(()));
        if error.is_ok() {
            *error = local_error;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Ord, PartialOrd)]
pub enum ResolvedFile {
    Root(PathBuf),
    Nested(PathBuf),
}

impl ResolvedFile {
    pub fn into_path(self) -> PathBuf {
        match self {
            ResolvedFile::Root(path) => path,
            ResolvedFile::Nested(path) => path,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            ResolvedFile::Root(root) => root.as_path(),
            ResolvedFile::Nested(root) => root.as_path(),
        }
    }

    pub fn file_name(&self) -> &OsStr {
        let path = self.path();
        path.file_name().unwrap_or(path.as_os_str())
    }

    pub fn is_root(&self) -> bool {
        matches!(self, ResolvedFile::Root(_))
    }
}

pub fn project_file_at_path(
    path: &Path,
    resolver: &mut Resolver,
    transformer: &dyn ConfigurationTransformer,
) -> Result<bool> {
    let path = fs::normalize_path(path);

    if resolver.is_hierarchical() {
        for ancestor in path.ancestors() {
            if let Some(pyproject) = settings_toml(ancestor)? {
                let settings = resolve_scoped_settings(
                    &pyproject,
                    transformer,
                    ConfigurationOrigin::Unknown,
                    None,
                )?;
                resolver.add(ancestor, settings);
                break;
            }
        }
    }

    Ok(!is_file_excluded(&path, resolver))
}

fn is_file_excluded(path: &Path, resolver: &Resolver) -> bool {
    for path in path.ancestors() {
        let settings = resolver.resolve(path);
        if let Some(file_name) = path.file_name() {
            let file_path = Candidate::new(path);
            let file_basename = Candidate::new(file_name);
            if match_candidate_exclusion(
                &file_path,
                &file_basename,
                &settings.file_resolver.exclude,
            ) {
                debug!("Ignored path via `exclude`: {path:?}");
                return true;
            } else if match_candidate_exclusion(
                &file_path,
                &file_basename,
                &settings.file_resolver.extend_exclude,
            ) {
                debug!("Ignored path via `extend-exclude`: {path:?}");
                return true;
            }
        } else {
            break;
        }
        if path == settings.file_resolver.project_root {
            break;
        }
    }
    false
}

#[inline]
pub fn match_exclusion<P: AsRef<Path>, R: AsRef<Path>>(
    file_path: P,
    file_basename: R,
    exclusion: &GlobSet,
) -> bool {
    match_candidate_exclusion(
        &Candidate::new(file_path.as_ref()),
        &Candidate::new(file_basename.as_ref()),
        exclusion,
    )
}

fn match_candidate_exclusion(
    file_path: &Candidate,
    file_basename: &Candidate,
    exclusion: &GlobSet,
) -> bool {
    if exclusion.is_empty() {
        return false;
    }
    exclusion.is_match_candidate(file_path) || exclusion.is_match_candidate(file_basename)
}

#[derive(Debug, Copy, Clone)]
pub enum ExclusionKind {
    Exclude,
    ExtendExclude,
    LintExclude,
    FormatExclude,
}

impl std::fmt::Display for ExclusionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ExclusionKind::Exclude => write!(f, "exclude"),
            ExclusionKind::ExtendExclude => write!(f, "extend-exclude"),
            ExclusionKind::LintExclude => write!(f, "lint.exclude"),
            ExclusionKind::FormatExclude => write!(f, "lint.extend-exclude"),
        }
    }
}

pub fn match_any_exclusion(
    path: &Path,
    resolver_settings: &FileResolverSettings,
    lint_exclude: Option<&GlobSet>,
    format_exclude: Option<&GlobSet>,
) -> Option<ExclusionKind> {
    for path in path.ancestors() {
        if let Some(basename) = path.file_name() {
            let path = Candidate::new(path);
            let basename = Candidate::new(basename);
            if match_candidate_exclusion(&path, &basename, &resolver_settings.exclude) {
                return Some(ExclusionKind::Exclude);
            }
            if match_candidate_exclusion(&path, &basename, &resolver_settings.extend_exclude) {
                return Some(ExclusionKind::ExtendExclude);
            }
            if let Some(lint_exclude) = lint_exclude {
                if match_candidate_exclusion(&path, &basename, lint_exclude) {
                    return Some(ExclusionKind::LintExclude);
                }
            }
            if let Some(format_exclude) = format_exclude {
                if match_candidate_exclusion(&path, &basename, format_exclude) {
                    return Some(ExclusionKind::FormatExclude);
                }
            }
        }
        if path == resolver_settings.project_root {
            break;
        }
    }
    None
}

#[derive(Debug, Copy, Clone)]
pub enum InclusionKind {
    Include,
    ExtendInclude,
}

impl std::fmt::Display for InclusionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InclusionKind::Include => write!(f, "include"),
            InclusionKind::ExtendInclude => write!(f, "extend-include"),
        }
    }
}

pub fn match_any_inclusion(
    path: &Path,
    resolver_settings: &FileResolverSettings,
) -> Option<InclusionKind> {
    if resolver_settings.include.is_match(path) {
        Some(InclusionKind::Include)
    } else if resolver_settings.extend_include.is_match(path) {
        Some(InclusionKind::ExtendInclude)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{File, create_dir};
    use std::path::Path;

    use anyhow::Result;
    use globset::GlobSet;
    use itertools::Itertools;
    use path_absolutize::Absolutize;
    use tempfile::TempDir;

    use ruff_linter::settings::{
        TargetVersion,
        types::{FilePattern, GlobPath, PythonVersion},
    };

    use crate::configuration::Configuration;
    use crate::pyproject::find_settings_toml;
    use crate::resolver::{
        ConfigurationOrigin, ConfigurationTransformer, PyprojectDiscoveryStrategy, ResolvedFile,
        ResolvedSettings, Resolver, RootSettings, is_file_excluded, match_exclusion,
        project_files_in_path, resolve_root_settings,
    };
    use crate::tests::test_resource_path;

    struct NoOpTransformer;

    impl ConfigurationTransformer for NoOpTransformer {
        fn transform(&self, config: Configuration) -> Configuration {
            config
        }
    }

    #[test]
    fn resolve_root_settings_normalizes_configuration_path() -> Result<()> {
        let root = TempDir::new()?;
        let config_path = root.path().join("ruff.toml");
        File::create(&config_path)?;
        let resolved = resolve_root_settings(
            &root.path().join("sub/../ruff.toml"),
            &NoOpTransformer,
            ConfigurationOrigin::Ancestor,
        )?;
        assert_eq!(resolved.config_path(), Some(config_path.as_path()));
        Ok(())
    }

    #[test]
    fn rooted_exclusion() -> Result<()> {
        let package_root = test_resource_path("package");
        let root_settings = RootSettings {
            strategy: PyprojectDiscoveryStrategy::Hierarchical,
            resolved: resolve_root_settings(
                &find_settings_toml(&package_root)?.unwrap(),
                &NoOpTransformer,
                ConfigurationOrigin::Ancestor,
            )?,
        };
        let resolver = Resolver::new(&root_settings);
        assert!(!is_file_excluded(
            &package_root.join("src/app.py"),
            &resolver,
        ));
        assert!(is_file_excluded(
            &package_root.join("resources/ignored.py"),
            &resolver,
        ));
        Ok(())
    }

    #[test]
    fn find_python_files() -> Result<()> {
        let tmp_dir = TempDir::new()?;
        let root = tmp_dir.path();
        let file1 = root.join("file1.py");
        let dir1 = root.join("dir1.py");
        let file2 = dir1.join("file2.py");
        let dir2 = root.join("dir2.py");
        File::create(&file1)?;
        create_dir(dir1)?;
        File::create(&file2)?;
        create_dir(dir2)?;

        let (paths, _) = project_files_in_path(
            &[root.to_path_buf()],
            &RootSettings {
                strategy: PyprojectDiscoveryStrategy::Fixed,
                resolved: ResolvedSettings::new(Configuration::default().into_settings(root)?),
            },
            &NoOpTransformer,
        )?;
        let paths = paths
            .into_iter()
            .flatten()
            .map(ResolvedFile::into_path)
            .sorted()
            .collect::<Vec<_>>();
        assert_eq!(paths, [file2, file1]);

        Ok(())
    }

    fn make_exclusion(file_pattern: FilePattern) -> GlobSet {
        let mut builder = globset::GlobSetBuilder::new();
        file_pattern.add_to(&mut builder).unwrap();
        builder.build().unwrap()
    }

    #[test]
    fn exclusions() {
        let project_root = Path::new("/tmp/");

        let path = Path::new("foo").absolutize_from(project_root);
        let exclude =
            FilePattern::User("foo".to_string(), GlobPath::normalize("foo", project_root));
        let file_path = &path;
        let file_basename = path.file_name().unwrap();
        assert!(match_exclusion(
            file_path,
            file_basename,
            &make_exclusion(exclude),
        ));

        let path = Path::new("foo/bar").absolutize_from(project_root);
        let exclude =
            FilePattern::User("bar".to_string(), GlobPath::normalize("bar", project_root));
        let file_path = &path;
        let file_basename = path.file_name().unwrap();
        assert!(match_exclusion(
            file_path,
            file_basename,
            &make_exclusion(exclude),
        ));

        let path = Path::new("foo/bar/baz.py").absolutize_from(project_root);
        let exclude = FilePattern::User(
            "baz.py".to_string(),
            GlobPath::normalize("baz.py", project_root),
        );
        let file_path = &path;
        let file_basename = path.file_name().unwrap();
        assert!(match_exclusion(
            file_path,
            file_basename,
            &make_exclusion(exclude),
        ));

        let path = Path::new("foo/bar").absolutize_from(project_root);
        let exclude = FilePattern::User(
            "foo/bar".to_string(),
            GlobPath::normalize("foo/bar", project_root),
        );
        let file_path = &path;
        let file_basename = path.file_name().unwrap();
        assert!(match_exclusion(
            file_path,
            file_basename,
            &make_exclusion(exclude),
        ));

        let path = Path::new("foo/bar/baz.py").absolutize_from(project_root);
        let exclude = FilePattern::User(
            "foo/bar/baz.py".to_string(),
            GlobPath::normalize("foo/bar/baz.py", project_root),
        );
        let file_path = &path;
        let file_basename = path.file_name().unwrap();
        assert!(match_exclusion(
            file_path,
            file_basename,
            &make_exclusion(exclude),
        ));

        let path = Path::new("foo/bar/baz.py").absolutize_from(project_root);
        let exclude = FilePattern::User(
            "foo/bar/*.py".to_string(),
            GlobPath::normalize("foo/bar/*.py", project_root),
        );
        let file_path = &path;
        let file_basename = path.file_name().unwrap();
        assert!(match_exclusion(
            file_path,
            file_basename,
            &make_exclusion(exclude),
        ));

        let path = Path::new("foo/bar/baz.py").absolutize_from(project_root);
        let exclude =
            FilePattern::User("baz".to_string(), GlobPath::normalize("baz", project_root));
        let file_path = &path;
        let file_basename = path.file_name().unwrap();
        assert!(!match_exclusion(
            file_path,
            file_basename,
            &make_exclusion(exclude),
        ));
    }

    #[test]
    fn project_requires_python_overrides_user_target_version() -> Result<()> {
        let user = TempDir::new()?;
        let config = user.path().join("ruff.toml");
        std::fs::write(&config, "target-version = 'py39'")?;
        let project = TempDir::new()?;
        std::fs::write(
            project.path().join("pyproject.toml"),
            r"
            [project]
            requires-python = '>=3.12'
            ",
        )?;

        let resolved = resolve_root_settings(
            &config,
            &NoOpTransformer,
            ConfigurationOrigin::UserSettings {
                fallback_directory: project.path(),
            },
        )?;
        assert_eq!(
            resolved.settings.linter.unresolved_target_version.0,
            Some(PythonVersion::Py312.into())
        );
        Ok(())
    }

    #[test]
    fn extend_respects_target_version() -> Result<()> {
        let tmp_dir = TempDir::new()?;
        let root = tmp_dir.path();

        let ruff_toml = root.join("ruff.toml");
        std::fs::write(&ruff_toml, "target-version = \"py310\"")?;

        let dot_ruff_toml = root.join(".ruff.toml");
        std::fs::write(&dot_ruff_toml, "extend = \"ruff.toml\"")?;

        let pyproject_toml = root.join("pyproject.toml");
        std::fs::write(
            &pyproject_toml,
            r#"[project]
name = "repro-ruff"
version = "0.1.0"
requires-python = ">=3.13"
"#,
        )?;

        let main_py = root.join("main.py");
        std::fs::write(
            &main_py,
            r#"from typing import TypeAlias

A: TypeAlias = str | int
"#,
        )?;

        let resolved = resolve_root_settings(
            &dot_ruff_toml,
            &NoOpTransformer,
            ConfigurationOrigin::Ancestor,
        )?;
        assert_eq!(
            resolved.settings.linter.unresolved_target_version,
            TargetVersion(Some(PythonVersion::Py310.into()))
        );

        Ok(())
    }
}
