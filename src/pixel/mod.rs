// The same folder is used by smith, sts, kbq and mbq: change it in all four together.
#![allow(dead_code, unused_imports)]

pub mod canvas;
mod encode;
mod live;
#[cfg(unix)]
mod screen;
#[cfg(not(unix))]
#[path = "screen_unsupported.rs"]
mod screen;

pub use encode::SixelEncoder;
pub use live::{Clock, Live, Scene, clip, painted};
pub use screen::{Screen, are_animations_allowed, defer_interrupts, image_cell_size};
