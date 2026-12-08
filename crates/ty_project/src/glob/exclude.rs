use std::fmt::Formatter;
use std::sync::Arc;

use globset::{Candidate, GlobBuilder, GlobSet, GlobSetBuilder};
use regex_automata::util::pool::Pool;
use ruff_db::system::SystemPath;

use crate::GlobFilterCheckMode;
use crate::glob::portable::AbsolutePortableGlobPattern;

#[derive(Clone, Debug, PartialEq, Eq, get_size2::GetSize)]
pub(crate) struct ExcludeFilter {
    ignore: Gitignore,
}

impl ExcludeFilter {
    pub(crate) fn match_directory(&self, path: &SystemPath, mode: GlobFilterCheckMode) -> bool {
        self.matches(path, mode, true)
    }

    pub(crate) fn match_file(&self, path: &SystemPath, mode: GlobFilterCheckMode) -> bool {
        self.matches(path, mode, false)
    }

    fn matches(&self, path: &SystemPath, mode: GlobFilterCheckMode, directory: bool) -> bool {
        if self.ignore.matched(path, directory).is_ignore() {
            return true;
        }

        match mode {
            GlobFilterCheckMode::TopDown => {
                false
            }
            GlobFilterCheckMode::Adhoc => {
                path.ancestors()
                    .skip(1)
                    .any(|ancestor| self.ignore.matched(ancestor, true).is_ignore())
            }
        }
    }
}

impl std::fmt::Display for ExcludeFilter {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(&self.ignore.globs).finish()
    }
}

pub(crate) struct ExcludeFilterBuilder {
    ignore: GitignoreBuilder,
}

impl ExcludeFilterBuilder {
    pub(crate) fn new() -> Self {
        Self {
            ignore: GitignoreBuilder::new(),
        }
    }

    pub(crate) fn add(
        &mut self,
        pattern: &AbsolutePortableGlobPattern,
    ) -> Result<&mut Self, globset::Error> {
        self.ignore.add(pattern)?;

        Ok(self)
    }

    pub(crate) fn build(self) -> Result<ExcludeFilter, globset::Error> {
        Ok(ExcludeFilter {
            ignore: self.ignore.build()?,
        })
    }
}

#[derive(Clone, get_size2::GetSize)]
struct Gitignore {
    #[get_size(ignore)]
    set: GlobSet,
    globs: Vec<IgnoreGlob>,
    #[get_size(ignore)]
    matches: Arc<Pool<Vec<usize>>>,
}

impl Gitignore {
    fn matched(&self, path: &SystemPath, is_dir: bool) -> Match {
        if self.globs.is_empty() {
            return Match::None;
        }

        let mut matches = self.matches.get();
        let candidate = Candidate::new(path);
        self.set.matches_candidate_into(&candidate, &mut matches);
        for &i in matches.iter().rev() {
            let glob = &self.globs[i];
            if !glob.is_only_dir || is_dir {
                return if glob.is_ignore() {
                    Match::Ignore
                } else {
                    Match::Allow
                };
            }
        }
        Match::None
    }
}

impl std::fmt::Debug for Gitignore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Gitignore")
            .field(&self.globs)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Gitignore {
    fn eq(&self, other: &Self) -> bool {
        self.globs == other.globs
    }
}

impl Eq for Gitignore {}

#[derive(Copy, Clone, Debug)]
enum Match {
    None,

    Ignore,

    Allow,
}

impl Match {
    const fn is_ignore(self) -> bool {
        matches!(self, Match::Ignore)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
struct IgnoreGlob {
    original: String,

    is_allow: bool,

    is_only_dir: bool,
}

impl IgnoreGlob {
    const fn is_ignore(&self) -> bool {
        !self.is_allow
    }
}

#[derive(Clone, Debug)]
struct GitignoreBuilder {
    builder: GlobSetBuilder,
    globs: Vec<IgnoreGlob>,
}

impl GitignoreBuilder {
    fn new() -> GitignoreBuilder {
        GitignoreBuilder {
            builder: GlobSetBuilder::new(),
            globs: vec![],
        }
    }

    fn build(&self) -> Result<Gitignore, globset::Error> {
        let set = self.builder.build()?;

        Ok(Gitignore {
            set,
            globs: self.globs.clone(),
            matches: Arc::new(Pool::new(Vec::new)),
        })
    }

    fn add(
        &mut self,
        pattern: &AbsolutePortableGlobPattern,
    ) -> Result<&mut GitignoreBuilder, globset::Error> {
        let mut glob = IgnoreGlob {
            original: pattern.absolute().to_string(),
            is_allow: false,
            is_only_dir: false,
        };

        let mut pattern = pattern.absolute();

        if pattern.starts_with("\\!") {
            pattern = &pattern[1..];
        } else if let Some(after) = pattern.strip_prefix("!") {
            glob.is_allow = true;
            pattern = after;
        }

        if let Some(before) = pattern.strip_suffix('/') {
            glob.is_only_dir = true;
            pattern = before;
        }

        let mut actual = pattern.to_string();

        if actual.ends_with("/**") {
            actual = format!("{actual}/*");
        }

        let parsed = GlobBuilder::new(&actual)
            .literal_separator(true)
            .backslash_escape(true)
            .build()?;

        self.builder.add(parsed);
        self.globs.push(glob);

        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::{ExcludeFilter, ExcludeFilterBuilder};
    use crate::GlobFilterCheckMode;
    use crate::glob::{PortableGlobKind, PortableGlobPattern};
    use ruff_db::system::SystemPath;

    #[test]
    fn equality_accounts_for_pattern_root() -> anyhow::Result<()> {
        let build = |root| -> anyhow::Result<ExcludeFilter> {
            let mut builder = ExcludeFilterBuilder::new();
            builder.add(
                &PortableGlobPattern::parse("**/.venv/", PortableGlobKind::Exclude)?
                    .into_absolute(root),
            )?;
            Ok(builder.build()?)
        };
        let member = build("/workspace/project")?;
        let workspace = build("/workspace")?;
        let environment = SystemPath::new("/workspace/.venv");

        assert!(!member.match_directory(environment, GlobFilterCheckMode::Adhoc));
        assert!(workspace.match_directory(environment, GlobFilterCheckMode::Adhoc));
        assert_ne!(member, workspace);
        assert_eq!(workspace, build("/workspace")?);
        Ok(())
    }
}
