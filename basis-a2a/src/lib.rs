//! The A2A server over basis: any basis agent — or any host's own tasks —
//! reachable by any [A2A](https://a2a-protocol.org/v1.0.0/specification)
//! client.
//!
//! ADR-0028 made A2A basis's agent-to-agent protocol. ACP is how a person's
//! editor drives an agent and MCP is how an agent calls tools; A2A is how
//! one agent hands work to another whose insides it cannot see. This crate
//! is the half that *receives* work. The half that sends it — fetching a
//! card, handing a remote agent a task as `spawn "@<agent> …"` (ADR-0029) —
//! is mentra's `a2a` client, configured through basis's `.basis/a2a.json`.
//!
//! # Workspace features
//!
//! Both workspace and hosted tasks are available by default. Enable
//! `builtin-files` for bundled editors, `mcp` for MCP discovery or
//! `a2a-client` for outgoing delegation and its configuration watch.
//! The CLI selects all three. Inbound hops and deadlines work in every build.
//!
//! # Who runs a task
//!
//! By default, `basis-tasks`, and there is no second lifecycle here. Every
//! accepted message is one `basis-tasks` spawn in the served workspace, and
//! what A2A reports is read straight off it — see the `project` module for
//! the table. So a served task is as durable as any other: it survives this
//! server restarting, `basis list` shows it, and `basis watch` replays it. A
//! `contextId` is a conversation; a follow-up in one continues it with
//! `Continuation::Named`, and `basis-tasks`' own one-executor-per-conversation
//! rule is what refuses a second message while the first is still running.
//!
//! A host that already runs tasks of its own serves those instead
//! (ADR-0033): it implements [`TaskHost`] — start, standing, cancel, settled,
//! progress — and opens the service with [`ServeConfig::hosted`]. Everything
//! else on this page is the same for its tasks. The server mints each A2A id
//! and keeps the host's beside it; a follow-up hands the host the id of the
//! latest task in its context as [`HostedStart::continues`], the initial
//! `messageId` as [`HostedStart::message_id`], and the A2A id itself as
//! [`HostedStart::task_id`]; two-phase hosts that defer irreversible work
//! until durable index publication may implement [`TaskHost::published`] and
//! [`TaskHost::aborted`]; a completed task's parts, text or
//! data, are its one `result` artifact, after which come any artifacts the
//! host gives of its own through [`TaskHost::artifacts`]; and a restart
//! awaits every unsettled task again through [`TaskHost::settled`], never
//! [`TaskHost::start`], [`TaskHost::published`], or [`TaskHost::aborted`]. A host may also ask its caller (ADR-0034): a task
//! that stands [`HostedStanding::InputRequired`] is `INPUT_REQUIRED` with
//! the host's parts as its question — a blocking send answers there and a
//! stream closes there — and the caller's reply, a message carrying the
//! task's `taskId`, reaches the host through [`TaskHost::reply`] and resumes
//! the same task. The approval extension below is a `basis-tasks` mechanism,
//! so a hosted config refuses [`InboundApproval::AskCaller`], as it refuses
//! the shell and the run defaults.
//!
//! ```no_run
//! # async fn serve(host: std::sync::Arc<dyn basis_a2a::TaskHost>) -> Result<(), Box<dyn std::error::Error>> {
//! use basis_a2a::{A2aServer, A2aService, AgentIdentity, BearerToken, ServeConfig};
//!
//! // `host` is the embedder's own `impl TaskHost`.
//! let identity = AgentIdentity::new("librarian", "Answers from its own catalog.");
//! let token = BearerToken::new(std::env::var("A2A_TOKEN")?).ok_or("A2A_TOKEN is empty")?;
//! let config = ServeConfig::hosted(identity, "/var/lib/librarian/a2a", host).with_token(token);
//! let server = A2aServer::bind("0.0.0.0:8080".parse()?, A2aService::open(config)?).await?;
//! server.serve().await?;
//! # Ok(())
//! # }
//! ```
//!
//! # What is served
//!
//! A2A v1.0 in full over two bindings, every method on each (ADR-0030):
//! JSON-RPC at the endpoint's root and HTTP+JSON under [`HTTP_JSON_PATH`],
//! both with SSE streaming, both listed on the Agent Card at
//! [`AGENT_CARD_PATH`] — JSON-RPC first. gRPC is not served. Each binding
//! only parses; one service answers both, so they cannot drift apart.
//!
//! - **Principals.** Named bearer tokens ([`ServeConfig::with_principal`]);
//!   every task belongs to the principal that created it, and every
//!   task-scoped call sees only the caller's own — another's is "not found".
//!   A loopback server with no token is one anonymous principal, and
//!   anything but a loopback address needs a [`BearerToken`]. A server
//!   behind a gateway that signs a token per request plugs in an
//!   [`Authenticator`] of its own instead
//!   ([`ServeConfig::with_authenticator`]): it turns a request's head into a
//!   [`Principal`] before the body is read, and declares the card's
//!   security schemes.
//! - **Parts.** Text, data and textual inline files enter the prompt.
//!   Other inline files go to the workspace or host. Files by URL are refused.
//! - **Push notifications**, when the operator turns them on: configs stored
//!   beside the task, every status change delivered at least once, across
//!   restarts, only to webhooks that resolve to public addresses.
//! - **The extended card**, when the operator gives one, to authenticated
//!   callers.
//! - **Asking the caller.** [`InboundApproval::AskCaller`] puts a
//!   consequential call to whoever sent the task, as `INPUT_REQUIRED`
//!   (`docs/a2a/approval-v1.md`). [`InboundApproval`] still has no variant
//!   that asks a person at this server: there is none.
//! - **Hops.** A message's hop and deadline (`docs/a2a/hops-v1.md`) are read,
//!   past the hop cap refused, and the caller's deadline clamps the task's.
//! - **Workflows**, when the operator configures them
//!   ([`ServeConfig::with_workflows`]): each card skill is a workflow with
//!   tools and skills behind it, a request may use only the workflows its
//!   authenticator verified for it ([`Principal::with_workflows`]), each run
//!   is built with those workflows' tools and skills and no others, and a
//!   task is stopped once a `GetTask` or a reply shows that a workflow it
//!   was built with has been withdrawn.
//!
//! The card declares each optional feature when, and only when, it is on. A
//! served agent has no shell unless the operator grants one.
//!
//! ```no_run
//! # async fn serve() -> Result<(), Box<dyn std::error::Error>> {
//! use basis_a2a::{A2aServer, A2aService, AgentIdentity, ServeConfig};
//!
//! let identity = AgentIdentity::new("helper", "Answers questions about this repository.");
//! let service = A2aService::open(ServeConfig::new("/path/to/repo", identity))?;
//! let server = A2aServer::bind("127.0.0.1:8080".parse()?, service).await?;
//! println!("serving {}", server.endpoint());
//! server.serve().await?;
//! # Ok(())
//! # }
//! ```

mod authenticator;
mod card;
mod config;
mod gate;
mod host;
mod http;
mod index;
mod listener;
mod ops;
mod project;
mod push;
mod rest;
mod rpc;
mod service;
mod stream;

pub use a2a;
pub use authenticator::{Authenticator, Refusal, RequestHead, Security};
pub use card::AGENT_CARD_PATH;
pub use config::{
    AgentIdentity, BearerToken, DEFAULT_LIVE_TASK_QUOTA, DEFAULT_PRINCIPAL, ExtendedCard,
    InboundApproval, Principal, PrincipalError, RunDefaults, ServeConfig, Workflow, Workflows,
};
pub use host::{HostError, HostedProgress, HostedReply, HostedStanding, HostedStart, TaskHost};
pub use http::{A2aServer, BindError, router};
pub use rest::HTTP_JSON_PATH;
pub use service::{A2aService, DEFAULT_HOP_CAP, DEFAULT_STREAM_CAP, OpenError};
