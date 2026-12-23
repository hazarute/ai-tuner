//! Hardware daemon for AI Tuner: the only process that writes to hardware.

pub mod config;
pub mod core;
pub mod guard;
pub mod platform_registry;
pub mod registry;
pub mod server;
pub mod startup;
pub mod store;
pub mod watchdog;

#[cfg(test)]
mod crash_tests;
#[cfg(test)]
mod killed_tests;
