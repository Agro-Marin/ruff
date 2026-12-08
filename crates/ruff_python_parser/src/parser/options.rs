use ruff_python_ast::{PySourceType, PythonVersion};

use crate::{AsMode, Mode};

#[doc = " Options for controlling how a source file is parsed."]
#[doc = ""]
#[doc = " You can construct a [`ParseOptions`] directly from a [`Mode`]:"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_python_parser::{Mode, ParseOptions};"]
#[doc = ""]
#[doc = " let options = ParseOptions::from(Mode::Module);"]
#[doc = " ```"]
#[doc = ""]
#[doc = " or from a [`PySourceType`]"]
#[doc = ""]
#[doc = " ```"]
#[doc = " use ruff_python_ast::PySourceType;"]
#[doc = " use ruff_python_parser::ParseOptions;"]
#[doc = ""]
#[doc = " let options = ParseOptions::from(PySourceType::Python);"]
#[doc = " ```"]
#[derive(Clone, Debug)]
pub struct ParseOptions {
    pub(crate) mode: Mode,
    pub(crate) target_version: PythonVersion,
}

impl ParseOptions {
    #[must_use]
    pub fn with_target_version(mut self, target_version: PythonVersion) -> Self {
        self.target_version = target_version;
        self
    }

    pub fn target_version(&self) -> PythonVersion {
        self.target_version
    }
}

impl From<Mode> for ParseOptions {
    fn from(mode: Mode) -> Self {
        Self {
            mode,
            target_version: PythonVersion::default(),
        }
    }
}

impl From<PySourceType> for ParseOptions {
    fn from(source_type: PySourceType) -> Self {
        Self {
            mode: source_type.as_mode(),
            target_version: PythonVersion::default(),
        }
    }
}
