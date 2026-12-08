#![allow(clippy::print_stderr)]


use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use anyhow::{Context, Result};
use ruff_db::diagnostic::DiagnosticId;
use ruff_db::system::{MemoryFileSystem, SystemPath, SystemPathBuf};
use ty_project::ProjectDatabase;
use ty_project::metadata::python_version::SupportedPythonVersion;

use crate::checkout::checkout_project;

pub const TY_ECOSYSTEM_PIN: &str = "2026-06-17T06:46:32Z";

#[track_caller]
pub fn check_project(db: &ProjectDatabase, project_name: &str) {
    for diagnostic in db.check() {
        assert!(
            !diagnostic.severity().is_fatal() && !matches!(diagnostic.id(), DiagnosticId::Io),
            "{project_name}: {}",
            diagnostic.concise_message(),
        );
    }
}

#[derive(Debug, Clone)]
pub struct RealWorldProject<'a> {
    pub name: &'a str,
    pub repository: &'a str,
    pub commit: &'a str,
    pub paths: &'a [&'a str],
    pub dependencies: &'a [&'a str],
    pub max_dep_date: &'a str,
    pub python_version: SupportedPythonVersion,
}

impl<'a> RealWorldProject<'a> {
    pub fn setup(self) -> Result<InstalledProject<'a>> {
        let start = Instant::now();
        tracing::debug!("Setting up project {}", self.name);

        let project_root = checkout_project(self.name, self.repository, self.commit)?;
        let checkout = Checkout {
            path: project_root,
            project: self,
        };

        tracing::debug!(
            "Installing {} dependencies for project '{}'...",
            checkout.project().dependencies.len(),
            checkout.project().name
        );
        let start_install = std::time::Instant::now();
        install_dependencies(&checkout)?;
        tracing::debug!(
            "Dependency installation completed in {:.2}s",
            start_install.elapsed().as_secs_f64()
        );

        tracing::debug!("Project setup took: {:.2}s", start.elapsed().as_secs_f64());

        Ok(InstalledProject {
            path: checkout.path,
            config: checkout.project,
        })
    }
}

struct Checkout<'a> {
    project: RealWorldProject<'a>,
    path: PathBuf,
}

impl<'a> Checkout<'a> {
    fn venv_path(&self) -> PathBuf {
        self.path.join(".venv")
    }

    fn project(&self) -> &RealWorldProject<'a> {
        &self.project
    }
}

pub struct InstalledProject<'a> {
    pub path: PathBuf,
    pub config: RealWorldProject<'a>,
}

impl InstalledProject<'_> {
    pub fn check_paths(&self) -> &[&str] {
        self.config.paths
    }

    pub fn copy_to_memory_fs(&self) -> anyhow::Result<MemoryFileSystem> {
        let fs = MemoryFileSystem::new();

        copy_directory_recursive(&fs, &self.path, &SystemPathBuf::from("/"))?;

        Ok(fs)
    }
}

pub fn install_dependencies_to_cache(
    name: &str,
    dependencies: &[&str],
    venv_path: &PathBuf,
    python_version: SupportedPythonVersion,
    max_dep_date: &str,
) -> Result<()> {
    let uv_check = Command::new("uv")
        .arg("--version")
        .output()
        .context("Failed to execute uv version check.")?;

    if !uv_check.status.success() {
        anyhow::bail!(
            "uv is not installed or not found in PATH. If you need to install it, follow the instructions at https://docs.astral.sh/uv/getting-started/installation/"
        );
    }

    let python_version_str = python_version.to_string();

    let output = Command::new("uv")
        .args(["venv", "--python", &python_version_str, "--allow-existing"])
        .arg(venv_path)
        .output()
        .context("Failed to execute uv venv command")?;

    anyhow::ensure!(
        output.status.success(),
        "Failed to create virtual environment: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    if dependencies.is_empty() {
        tracing::debug!("No dependencies to install for project '{}'", name);
        return Ok(());
    }

    let mut cmd = Command::new("uv");
    cmd.args([
        "pip",
        "install",
        "--python",
        venv_path.to_str().unwrap(),
        "--exclude-newer",
        max_dep_date,
    ])
    .args(dependencies);

    let output = cmd
        .output()
        .context("Failed to execute uv pip install command")?;

    anyhow::ensure!(
        output.status.success(),
        "Dependency installation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    Ok(())
}

fn install_dependencies(checkout: &Checkout) -> Result<()> {
    let venv_path = checkout.venv_path();
    let project = checkout.project();
    install_dependencies_to_cache(
        project.name,
        project.dependencies,
        &venv_path,
        project.python_version,
        project.max_dep_date,
    )
}

pub fn copy_directory_recursive(
    fs: &MemoryFileSystem,
    source_path: &Path,
    dest_path: &SystemPath,
) -> Result<()> {
    if source_path.is_file() {
        if source_path.file_name().and_then(OsStr::to_str) == Some("pyvenv.cfg") {
            return Ok(());
        }

        match std::fs::read_to_string(source_path) {
            Ok(content) => {
                fs.write_file_all(dest_path.to_path_buf(), content)
                    .with_context(|| {
                        format!("Failed to write file to memory filesystem: {dest_path}")
                    })?;
            }
            Err(error) => {
                if error.kind() == std::io::ErrorKind::InvalidData {
                    return Ok(());
                }
                return Err(error)
                    .with_context(|| format!("Failed to read file: {}", source_path.display()));
            }
        }
    } else if source_path.is_dir() {
        fs.create_directory_all(dest_path.to_path_buf())
            .with_context(|| {
                format!("Failed to create directory in memory filesystem: {dest_path}")
            })?;

        let entries = std::fs::read_dir(source_path)
            .with_context(|| format!("Failed to read directory: {}", source_path.display()))?;

        for entry in entries {
            let entry = entry.with_context(|| {
                format!("Failed to read directory entry: {}", source_path.display())
            })?;

            let file_name = entry.file_name();
            let file_name = file_name.to_str().context("Expected UTF8 path")?;
            let source_child = source_path.join(file_name);
            let dest_child = dest_path.join(file_name);

            if file_name != ".venv" && (file_name.starts_with('.') || matches!(file_name, ".git")) {
                continue;
            }

            copy_directory_recursive(fs, &source_child, &dest_child)?;
        }
    }

    Ok(())
}
