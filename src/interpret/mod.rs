//! Interpreters: user-data in, internal document out.
//!
//! Two formats, as `ucd` had: cloud-config YAML, and a `#!`-prefixed shell
//! script. The script interpreter lands with M5, where generated oneshot units
//! give it somewhere to go.

pub mod cloud_config;
