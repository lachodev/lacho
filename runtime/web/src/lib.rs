//! Browser UI builds.
//!
//! A language runtime compiles its own guest. This crate builds the HTML
//! and JavaScript that guest serves, and a Go runtime calls it the same
//! way a Rust runtime does. The language runtime passes the output
//! directory the program already names. A folder name alone is not a path:
//! the app's web directory is that path, or the project root when it holds
//! `index.html`.

mod barrel;
mod css;
mod glob;
mod npm;
mod pnpm;
mod ui;
mod web;

pub use npm::{elapsed, Installed, Npm};
pub use ui::{locate, UiProject};
pub use web::{build, minify_file, PUBLIC_ENV_PREFIXES};
