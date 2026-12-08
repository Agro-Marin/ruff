use std::ffi::OsStr;
use std::path::Path;

pub fn is_module_file(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(OsStr::to_str),
        Some("__init__.py" | "__init__.pyi" | "__main__.py" | "__main__.pyi")
    )
}
