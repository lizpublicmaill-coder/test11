//! Library target for the OPENFLOW desktop app (`openflow-app`).
//!
//! The binary (`main.rs`) hosts the Tauri runtime and command handlers; this
//! library exposes the testable modules so `cargo test -p openflow-app --lib`
//! can run without launching an app instance.
//!
//! Only modules with no Tauri-runtime requirements are reachable here.
//! `audio`, `export` and `history` are wired into the binary's state and
//! `generate_handler!`, so they stay private to `main.rs` for now.

pub mod recent;
