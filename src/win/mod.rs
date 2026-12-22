//! Support for the Windows service mode. Only `user` exists on every platform.

#[cfg(windows)]
pub mod desktop;
#[cfg(windows)]
pub mod pipe;
#[cfg(windows)]
pub mod service;
pub mod user;
