//! Live words: what the user is saying, shown in the pill while they speak.
//!
//! They are a preview only. They are never pasted, saved or used for the final
//! text, which is transcribed from the whole recording as before.

pub mod engine;
#[cfg(test)]
mod measure;
pub mod window;
