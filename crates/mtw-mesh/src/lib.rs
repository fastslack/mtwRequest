//! A peer network between instances that hides where each one is.
//!
//! - Relay only: no direct connection, so a peer never learns our address.
//!   The relay does see it, and who talks to whom, but not what is said.
//! - A closed list of messages (see [`wire`]).
//! - One key per relationship (see [`link`]).
//!
//! It runs as its own process (`mtw-mesh`) and shares nothing with the host
//! but a pair of pipes that carry that same list.

pub mod city;
pub mod link;
pub mod wire;
