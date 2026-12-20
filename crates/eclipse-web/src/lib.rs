//! The Eclipse dashboard, as a library and a binary.
//!
//! `eclipse-web` serves the dashboard on its own; `eclipse-gateway` serves the same dashboard
//! with the OpenAI-compatible API, the health readout and the scheduled upgrade check merged
//! on, from one pid. Both build their state through [`startup::prepare`], so they cannot
//! disagree about what a profile or a token means.

pub mod app;
pub mod bots;
pub mod calls;
pub mod fs;
pub mod logging;
pub mod loops_gateway;
pub mod runhub;
pub mod startup;
pub mod status;
pub mod terminal;
pub mod verb;
