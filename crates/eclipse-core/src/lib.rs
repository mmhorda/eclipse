//! Core library for eclipse: configuration, sessions, LLM provider, tools and runtime.

pub mod cancel;
pub mod config;
pub mod context;
pub mod context_files;
pub mod dotenv;
pub mod error;
pub mod hooks;
pub mod html;
pub mod http;
pub mod interpolate;
pub mod memory;
pub mod message;
pub mod migrate;
pub mod netguard;
pub mod plugins;
pub mod provider;
pub mod redact;
pub mod router;
pub mod runtime;
pub mod session;
pub mod skills;
pub mod stream;
pub mod token;
pub mod tools;
pub mod tools_bridge;
pub mod tools_defer;
pub mod tools_delegate;
pub mod tools_exec;
pub mod tools_memory;
pub mod tools_patch;
pub mod tools_script;
pub mod tools_skills;
pub mod update;
pub mod usage;

pub use error::{Error, Result};
pub use runtime::{Agent, AgentEvent, MemoryStatus, RunResult};
