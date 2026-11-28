//! Individual-gift estimate from shared delayed ask observations.
mod calculation;
mod display;
mod result;
pub use result::*;
mod strategy;
pub use strategy::GiftFloor;
#[cfg(test)]
pub(crate) mod tests;
