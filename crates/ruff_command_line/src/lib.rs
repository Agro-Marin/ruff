mod color;

pub use color::TerminalColor;

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::Path;

pub fn expand_args(args: impl Iterator<Item = OsString>) -> io::Result<Vec<OsString>> {
    let mut expanded = Vec::with_capacity(args.size_hint().0);
    for arg in args {
        if is_response_file(&arg) {
            expanded.extend(argfile::expand_args_from(
                std::iter::once(arg),
                |content, prefix| {
                    content
                        .lines()
                        .map(|line| {
                            if is_response_file(OsStr::new(line)) {
                                argfile::Argument::parse_ref(line, prefix)
                            } else {
                                argfile::Argument::PassThrough(line.into())
                            }
                        })
                        .collect()
                },
                argfile::PREFIX,
            )?);
        } else {
            expanded.push(arg);
        }
    }
    Ok(expanded)
}

fn is_response_file(arg: &OsStr) -> bool {
    arg.as_encoded_bytes().starts_with(b"@") && Path::new(arg).symlink_metadata().is_err()
}
