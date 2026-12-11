//! fleetly: durable mailbox and delivery contract for coordinated coding agents.
//!
//! This crate currently holds the domain model and the SQLite store; transport
//! (HTTP, MCP) and harness adapters come in later phases.

pub mod bridge;
pub mod cli;
pub mod config;
pub mod domain;
pub mod server;
pub mod store;
