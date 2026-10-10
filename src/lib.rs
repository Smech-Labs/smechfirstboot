//! Everything but the command line, as a library so test-fuzz can drive
//! parse and map directly. The binary in `main.rs` is the only supported
//! interface; nothing here is a stable API.

#![forbid(unsafe_code)]

pub mod atomic;
pub mod datasource;
pub mod fsutil;
pub mod ids;
pub mod interpret;
pub mod map;
pub mod mount;
pub mod offline;
#[cfg(test)]
mod property;
pub mod repos;
pub mod sink;
#[cfg(test)]
mod testutil;
pub mod userdb;
