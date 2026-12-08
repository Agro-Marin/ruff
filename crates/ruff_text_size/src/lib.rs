#![doc = " Newtypes for working with text sizes/ranges in a more type-safe manner."]
#![doc = ""]
#![doc = " This library can help with two things:"]
#![doc = "   * Reducing storage requirements for offsets and ranges, under the"]
#![doc = "     assumption that 32 bits is enough."]
#![doc = "   * Providing standard vocabulary types for applications where text ranges"]
#![doc = "     are pervasive."]
#![doc = ""]
#![doc = " However, you should not use this library simply because you work with"]
#![doc = " strings. In the overwhelming majority of cases, using `usize` and"]
#![doc = " `std::ops::Range<usize>` is better. In particular, if you are publishing a"]
#![doc = " library, using only std types in the interface would make it more"]
#![doc = " interoperable. Similarly, if you are writing something like a lexer, which"]
#![doc = " produces, but does not *store* text ranges, then sticking to `usize` would"]
#![doc = " be better."]
#![doc = ""]
#![doc = " Minimal Supported Rust Version: latest stable."]
#![forbid(unsafe_code)]
#![warn(missing_debug_implementations, missing_docs)]

mod range;
mod size;
mod traits;

#[cfg(feature = "schemars")]
mod schemars_impls;
#[cfg(feature = "serde")]
mod serde_impls;

pub use crate::{
    range::TextRange, size::TextSize, traits::Ranged, traits::TextLen, traits::TextSlice,
};

#[cfg(target_pointer_width = "16")]
compile_error!("text-size assumes usize >= u32 and does not work on 16-bit targets");
