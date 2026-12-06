//! M3 store modules (usage, pricing, spend, anthropic_usage).
//!
//! Orchestrator wiring: add these five declarations to `lib.rs` (they must sit
//! at the crate root: the modules refer to each other as `crate::pricing`,
//! `crate::usage`, `crate::m3_support`), then merge the four routers as
//! documented at the top of each module's `mod.rs`:
//!
//! ```ignore
//! pub mod m3_support;
//! pub mod pricing;
//! pub mod usage;
//! pub mod spend;
//! pub mod anthropic_usage;
//! ```
//!
//! This file is documentation plus the canonical declaration list; it is NOT
//! itself a `mod` (declaring `mod m3_modules;` would nest the modules and break
//! the `crate::` paths). `include!("m3_modules.rs")` at the lib.rs root works.

pub mod m3_support;
pub mod pricing;
pub mod usage;
pub mod spend;
pub mod anthropic_usage;
