//! `heavy` runs test suites, e2e packs and builds in a few machine-wide slots, so that many agents can share
//! one machine without overloading it. This library is the program's own: the binary is its only user.

pub mod acquire;
pub mod classify;
pub mod cli;
pub mod config;
pub mod journal;
pub mod message;
pub mod model;
pub mod place;
pub mod policy;
pub mod run;
pub mod status;
pub mod store;
pub mod sys;
