#![forbid(unsafe_code)]

//! Pure-Rust Linux X11 window manager backend (`TDD.md §8.1–§8.2, §10.2`).
//!
//! Uses `x11rb::rust_connection::RustConnection`, live XKB Group-0 `GetMapReply`, and `xkeysym`
//! with **zero** C-library links (`libxcb`, `libxkbcommon`, `dlopen`) and `#![forbid(unsafe_code)]`.

pub mod atoms;
pub mod backend;
pub mod drag;
pub mod icccm;
pub mod keymap;
pub mod monitors;

pub use backend::{X11Backend, X11Config, X11Error, X11StartResult};
pub use icccm::recover_x11_windows_from_wal;
