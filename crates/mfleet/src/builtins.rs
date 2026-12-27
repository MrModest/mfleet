//! The registry of built-in connectors compiled into this binary.
//!
//! To add one, put its crate in `crates/connectors/<name>/`, add its line to
//! the `[dependencies]` in this crate's Cargo.toml and its entry here. To
//! remove one, delete those two lines and its folder.

use mfleet_connectors::builtin::Builtin;

pub(crate) static BUILTINS: &[&dyn Builtin] = &[&mfleet_connector_example::Example];
