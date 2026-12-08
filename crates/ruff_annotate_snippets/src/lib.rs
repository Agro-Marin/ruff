#![doc = " Format [diagnostic reports][Report], including highlighting snippets of text"]
#![doc = ""]
#![doc = " # Example"]
#![doc = ""]
#![doc = " ```rust"]
#![doc = " # #[allow(clippy::needless_doctest_main)]"]
#![doc = include_str!("../examples/expected_type.rs")]
#![doc = include_str!("../examples/expected_type.svg")]
#![doc = include_str!("../examples/multi_suggestion.svg")]

#![cfg_attr(all(not(feature = "std"), not(test)), no_std)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![warn(clippy::print_stderr)]
#![warn(clippy::print_stdout)]
#![warn(clippy::std_instead_of_alloc)]
#![warn(clippy::std_instead_of_core)]
#![warn(missing_debug_implementations)]

extern crate alloc;

use alloc::string::String;

pub mod level;
pub mod renderer;
mod snippet;

pub fn normalize_untrusted_str(s: &str) -> String {
    renderer::normalize_whitespace(s).into_owned()
}

#[doc(inline)]
pub use level::Level;
#[doc(inline)]
pub use renderer::Renderer;
pub use snippet::*;

#[doc = include_str!("../README.md")]
#[cfg(doctest)]
pub struct ReadmeDoctests;
