//! basis-host — host-side basis machinery shared by adapters.
//!
//! `basis` is the SDK and owns conventions, the run surface, and the durable
//! event schema. What lives here is the next layer up that a long-lived host
//! needs regardless of protocol. The first shared seam is approval policy and
//! its session-scoped remembered answers.
//!
//! The layer line is ADR-0025's application of ADR-0011: this crate depends on
//! [`basis`] and nothing heavier. Protocol bindings stay in `basis-acp`;
//! terminal bindings stay in `basis-cli`; durable task coordination stays in
//! `basis-tasks`.
//!
//! Disable defaults for approval policy and live session control alone.
//! `configured-source` adds session discovery, configuration and pooling.
//! `builtin-files` includes the workspace's bundled file tools.

mod approval;
#[cfg(feature = "configured-source")]
mod config;
mod session;
#[cfg(feature = "configured-source")]
mod source;
mod timestamp;

pub use approval::{ApprovalPolicy, PolicyApprover, PolicyGate, SessionApproval};
#[cfg(feature = "configured-source")]
pub use config::{Discovery, SessionSource, SessionTemplate};
pub use session::{HostSession, Interrupt};
#[cfg(feature = "configured-source")]
pub use source::ConfiguredSource;
pub use timestamp::rfc3339;
