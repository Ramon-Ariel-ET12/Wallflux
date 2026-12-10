//! Wallflux application layer: the CLI, the wallpaper daemon, and the glue that
//! runs the two engines in sequence.
//!
//! The engines do not know each other:
//!
//! - [`wallflux_wallpaper`] puts pixels on the screen and reports which image is
//!   now visible;
//! - [`wallflux_colors`] turns an image (or color) into a palette, exports it as
//!   JSON, and renders user templates from it.
//!
//! Everything in this crate is coordination: configuration → engine calls →
//! IPC for the commands that need the daemon.

pub mod app;
pub mod cli;
pub mod daemon;
pub mod ipc;
pub mod pipeline;
pub mod state;
