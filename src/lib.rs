//! bucode: a native code editor built on BUI (Blender UI) in Rust.
//!
//! The crate is split into two layers:
//! * [`model`]: plain data and algorithms (documents, syntax, workspace,
//!   fuzzy search, commands) with no UI dependency.
//! * [`workbench`]: the BUI view that owns the models and draws the window.
//! * [`app`]: process entry, CLI flags, font loading and headless screenshots.

pub mod app;
pub mod model;
pub mod services;
pub mod workbench;
