use std::collections::BTreeMap;
use std::process::Output;

use super::{Result, SystemPath, SystemPathBuf};

#[derive(Debug)]
pub struct Command {
    executable: String,
    arguments: Vec<String>,
    current_directory: Option<SystemPathBuf>,
    environment: CommandEnv,
}

impl Command {
    pub fn new(executable: impl Into<String>) -> Self {
        Self {
            executable: executable.into(),
            arguments: Vec::new(),
            current_directory: None,
            environment: CommandEnv::default(),
        }
    }

    pub fn arg(&mut self, argument: impl Into<String>) -> &mut Self {
        self.arguments.push(argument.into());
        self
    }

    pub fn args<I, S>(&mut self, arguments: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.arguments.extend(arguments.into_iter().map(Into::into));
        self
    }

    pub fn current_dir(&mut self, directory: impl AsRef<SystemPath>) -> &mut Self {
        self.current_directory = Some(directory.as_ref().to_path_buf());
        self
    }

    pub fn env_clear(&mut self) -> &mut Self {
        self.environment.clear();
        self
    }

    pub fn env(&mut self, name: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.environment.set(name, value);
        self
    }

    pub fn env_remove(&mut self, name: impl Into<String>) -> &mut Self {
        self.environment.remove(name);
        self
    }

    #[doc = " Returns the environment variables explicitly set or removed for the command."]
    #[doc = ""]
    #[doc = " Removed variables have a value of `None`. Variables inherited from the parent process"]
    #[doc = " are not included."]
    #[cfg_attr(
        not(feature = "os"),
        expect(dead_code, reason = "available to non-OS command executors")
    )]
    pub(crate) fn get_envs(&self) -> impl Iterator<Item = (&str, Option<&str>)> {
        self.environment
            .vars
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_deref()))
    }

    #[doc = " Returns whether the command clears environment variables inherited from its parent process."]
    #[cfg_attr(
        not(feature = "os"),
        expect(dead_code, reason = "available to non-OS command executors")
    )]
    pub(crate) fn get_env_clear(&self) -> bool {
        self.environment.get_clear()
    }

    pub fn get_executable(&self) -> &str {
        &self.executable
    }

    pub fn get_args(&self) -> &[String] {
        &self.arguments
    }

    pub fn get_current_dir(&self) -> Option<&SystemPath> {
        self.current_directory.as_deref()
    }

    pub(super) fn env_merge(&mut self, environment: &CommandEnv) {
        self.environment.merge(environment);
    }
}

#[derive(Debug, Default)]
pub(super) struct CommandEnv {
    clear: bool,
    vars: BTreeMap<String, Option<String>>,
}

impl CommandEnv {
    pub(super) fn get_clear(&self) -> bool {
        self.clear
    }

    pub(super) fn get(&self, name: &str) -> Option<&Option<String>> {
        self.vars.get(name)
    }

    pub(super) fn clear(&mut self) {
        self.clear = true;
        self.vars.clear();
    }

    pub(super) fn set(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.vars.insert(name.into(), Some(value.into()));
    }

    pub(super) fn remove(&mut self, name: impl Into<String>) {
        let name = name.into();
        if self.clear {
            self.vars.remove(&name);
        } else {
            self.vars.insert(name, None);
        }
    }

    fn merge(&mut self, environment: &Self) {
        if self.clear {
            return;
        }

        self.clear = environment.clear;
        for (name, value) in &environment.vars {
            self.vars
                .entry(name.clone())
                .or_insert_with(|| value.clone());
        }
    }
}

pub trait CommandExecutor: Send + Sync {
    fn execute(&self, command: Command) -> Result<Output>;

    fn dyn_clone(&self) -> Box<dyn CommandExecutor>;
}
