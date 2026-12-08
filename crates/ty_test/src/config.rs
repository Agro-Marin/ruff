use std::collections::BTreeMap;

use char_str::CharStr;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_python_ast::PythonVersion;
use ruff_python_ast::script::ScriptTag;
use serde::{Deserialize, Serialize};
use ty_module_resolver::ModuleName;
use ty_python_core::platform::PythonPlatform;
use ty_python_semantic::ReturnTypeInference;
use ty_python_semantic::dependency::{
    DependencyDistribution, DependencyMetadata, DependencyProject, DependencyProjectKind,
};
use ty_python_semantic::lint::Level;

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) struct MarkdownTestConfig {
    pub(crate) environment: Option<Environment>,

    pub(crate) log: Option<Log>,

    pub(crate) rules: Option<Rules>,

    pub(crate) analysis: Option<Analysis>,

    pub(crate) system: Option<SystemKind>,

    pub(crate) project: Option<Project>,

    pub(crate) dependency_metadata: Option<DependencyMetadataFixture>,

    pub(crate) verbose: Option<bool>,
}

impl MarkdownTestConfig {
    pub(crate) fn python_version(&self) -> Option<PythonVersion> {
        self.environment.as_ref()?.python_version
    }

    pub(crate) fn python_platform(&self) -> Option<PythonPlatform> {
        self.environment.as_ref()?.python_platform.clone()
    }

    pub(crate) fn typeshed(&self) -> Option<&SystemPath> {
        self.environment.as_ref()?.typeshed.as_deref()
    }

    pub(crate) fn extra_paths(&self) -> Option<&[SystemPathBuf]> {
        self.environment.as_ref()?.extra_paths.as_deref()
    }

    pub(crate) fn python(&self) -> Option<&SystemPath> {
        self.environment.as_ref()?.python.as_deref()
    }

    pub(crate) fn dependencies(&self) -> Option<&[String]> {
        self.project.as_ref()?.dependencies.as_deref()
    }

    pub(crate) fn verbose(&self) -> bool {
        self.verbose.unwrap_or_default()
    }
}

#[derive(Deserialize, Debug)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) struct ScriptOptions {
    pub(crate) rules: Option<Rules>,
    pub(crate) analysis: Option<Analysis>,
    pub(crate) dependency_metadata: Option<DependencyMetadataFixture>,
}

#[derive(Deserialize)]
pub(crate) struct ScriptMetadata {
    tool: Option<ScriptTool>,
}

impl ScriptMetadata {
    pub(crate) fn from_source(source: &str) -> Option<Self> {
        let tag = ScriptTag::parse(source)?;
        toml::from_str(tag.metadata()).ok()
    }

    pub(crate) fn into_options(self) -> Option<ScriptOptions> {
        let mut options = self.tool?.ty?;
        if let Some(fixture) = &mut options.dependency_metadata {
            for project in &mut fixture.metadata.projects {
                project.kind = DependencyProjectKind::Script;
            }
        }

        Some(options)
    }
}

#[derive(Deserialize)]
struct ScriptTool {
    ty: Option<ScriptOptions>,
}

pub(crate) type Rules = BTreeMap<String, Level>;

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) struct Environment {
    python_version: Option<PythonVersion>,

    python_platform: Option<PythonPlatform>,

    typeshed: Option<SystemPathBuf>,

    extra_paths: Option<Vec<SystemPathBuf>>,

    #[serde(skip_serializing_if = "Option::is_none")]
    python: Option<SystemPathBuf>,
}

#[derive(Deserialize, Default, Debug, Clone)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) struct Analysis {
    pub(crate) return_type_inference: Option<ReturnTypeInference>,

    pub(crate) strict_generic_narrowing: Option<bool>,

    #[serde(alias = "strict-literal-narrowing")]
    pub(crate) strict_equality_semantics: Option<bool>,

    pub(crate) respect_type_ignore_comments: Option<bool>,

    pub(crate) allowed_unresolved_imports: Option<Vec<String>>,

    pub(crate) replace_imports_with_any: Option<Vec<String>>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(untagged)]
pub(crate) enum Log {
    Bool(bool),
    Filter(String),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Deserialize, Serialize, Default)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum SystemKind {
    #[default]
    InMemory,

    Os,
}

#[derive(Deserialize, Debug, Default, Clone)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) struct Project {
    dependencies: Option<Vec<String>>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(try_from = "DependencyMetadataOptions")]
pub(crate) struct DependencyMetadataFixture {
    pub(crate) metadata: DependencyMetadata,
}

impl TryFrom<DependencyMetadataOptions> for DependencyMetadataFixture {
    type Error = String;

    fn try_from(options: DependencyMetadataOptions) -> Result<Self, Self::Error> {
        let module_owners = options
            .module_owners
            .into_iter()
            .map(|(module, owners)| {
                let module_name = ModuleName::new(&module)
                    .ok_or_else(|| format!("Invalid dependency module name `{module}`"))?;
                Ok((module_name, owners.into_boxed_slice()))
            })
            .collect::<Result<_, Self::Error>>()?;

        Ok(Self {
            metadata: DependencyMetadata {
                projects: options
                    .projects
                    .into_iter()
                    .map(|project| DependencyProject {
                        path: project.path,
                        kind: DependencyProjectKind::Project,
                        distribution: project.distribution,
                        dependencies: project.dependencies.into_iter().collect(),
                        group_dependencies: project.group_dependencies.into_iter().collect(),
                    })
                    .collect(),
                distributions: options
                    .distributions
                    .into_iter()
                    .map(|(id, distribution)| {
                        (
                            id,
                            DependencyDistribution {
                                name: distribution.name,
                                editable_path: distribution.editable_path,
                            },
                        )
                    })
                    .collect(),
                module_owners,
            },
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct DependencyMetadataOptions {
    #[serde(default)]
    projects: Vec<DependencyProjectOptions>,
    #[serde(default)]
    distributions: BTreeMap<CharStr, DependencyDistributionOptions>,
    #[serde(default)]
    module_owners: BTreeMap<CharStr, Vec<CharStr>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct DependencyProjectOptions {
    path: SystemPathBuf,
    distribution: Option<CharStr>,
    #[serde(default)]
    dependencies: Vec<CharStr>,
    #[serde(default)]
    group_dependencies: Vec<CharStr>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct DependencyDistributionOptions {
    name: CharStr,
    editable_path: Option<SystemPathBuf>,
}
