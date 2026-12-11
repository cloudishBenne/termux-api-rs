//! In-process Android Binder RPC daemon (`0` external crates, `unsafe_code = "forbid"`).
//!
//! Provides bounded length-prefixed framing over dual transports (`--stdio` for direct SSH/russh
//! forced-command tunneling and `0600` `--unix <path>` domain sockets) plus an on-demand
//! sliding-window `IPowerManager` partial wake-lease controller.

#![forbid(unsafe_code)]

pub mod framing;
pub mod lease;
pub mod service;
pub mod transport;
