mod client;
#[cfg(test)]
mod delivery_tests;
mod health;
mod private;
pub mod prompt;
mod session;

pub(crate) use client::Exited;
pub(crate) use client::BLOCKED_PROMPT_VAR;
pub use client::{flatten_agent_name, tmux_command, DeliveryOptions, Granted, TmuxClient};
pub use health::{HealthChecker, HealthState};
pub use private::{hide, restore};
pub use session::Session;

/// What a protocol runner says of its session.
pub(crate) use client::{APPROVAL_VAR, TURN_VAR};
