//! Model configuration and host-supplied providers for [`RuntimeBuilder`].

use mentra::{BuiltinProvider, ModelSelector, Provider};

use super::{
    GatewayRingSpec, ResponsesStateMode, ResponsesTransport, RetryPolicy, RuntimeBuilder, Wire,
};
use crate::runtime::ProviderRetry;

impl RuntimeBuilder {
    /// Select the preset used for credential and model resolution. Supplying
    /// it together with [`Self::with_provider_instance`] is ambiguous.
    pub fn with_provider(self, provider: BuiltinProvider) -> Self {
        Self {
            provider: Some(provider),
            ..self
        }
    }

    /// Use a host provider, a configured adapter from [`crate::provider_core`]
    /// or a provider session scope. The last instance supplied wins.
    ///
    /// Basis skips provider and credential discovery. Explicit provider, URL,
    /// key, gateway and request-field settings conflict with an instance and
    /// [`Self::build`] reports the conflicting setting. The host controls
    /// the provider's wire and each workspace resolves models under its ID.
    ///
    /// A retained Responses clone can warm the shared connection. Mentra
    /// keeps the response chain local to each conversation.
    #[must_use]
    pub fn with_provider_instance<P: Provider + 'static>(self, provider: P) -> Self {
        Self {
            host_provider: Some(provider.into_shared()),
            ..self
        }
    }

    /// Points the runtime at an OpenAI-compatible endpoint.
    ///
    /// Paste the URL the server publishes. A trailing `/v1` is stripped during
    /// resolution, because every gateway advertises itself with one — that is
    /// the form the OpenAI SDKs take — and mentra's transports append their
    /// own `v1/…`; without the strip the published URL would produce
    /// `/v1/v1/…` and a 404 that names nothing.
    ///
    /// **The endpoint is spoken to in `chat/completions`**, which is what
    /// "OpenAI-compatible" means in the wild: Ollama, LM Studio, vLLM,
    /// llama.cpp, and the gateways in front of them serve that wire and not
    /// OpenAI's own `v1/responses`. A proxy that does serve Responses is
    /// reached by saying [`with_wire(Wire::Responses)`](Self::with_wire), and
    /// such an endpoint then uses complete local replay rather than automatic
    /// `previous_response_id` chaining.
    ///
    /// Beside either host-provider seam this is refused at
    /// [`build`](Self::build): an instance reaches its endpoint itself, so a
    /// base URL next to one has nowhere left to point.
    pub fn with_base_url(self, base_url: impl Into<String>) -> Self {
        Self {
            base_url: Some(base_url.into()),
            ..self
        }
    }

    /// Supplies the provider credential directly, instead of having basis read it
    /// from the environment.
    ///
    /// A host whose key lives in a vault, a keychain, or a token it just
    /// exchanged should not have to export an environment variable for basis to
    /// find it again. Unset by default, which is the behavior every existing
    /// caller has: the key is looked up by the variable names the ecosystem
    /// already uses (see [`crate::provider`]).
    ///
    /// A key with no [`with_provider`](Self::with_provider) and no
    /// [`with_base_url`](Self::with_base_url) is refused rather than guessed
    /// at — with nothing to attribute it to, basis would be picking a service to
    /// send someone's credential to.
    ///
    /// Beside either host-provider seam this is refused at
    /// [`build`](Self::build) for the same reason: an instance authenticates
    /// itself, so a key basis cannot hand it is a credential on its way to
    /// being ignored.
    pub fn with_api_key(self, api_key: impl Into<String>) -> Self {
        Self {
            api_key: Some(api_key.into()),
            ..self
        }
    }

    /// Sets the model resolution *policy*: what every workspace on this runtime
    /// resolves unless it overrides with
    /// [`WorkspaceBuilder::with_model`](crate::WorkspaceBuilder::with_model).
    ///
    /// A policy rather than a resolved model, because resolution needs the
    /// provider and may need the network, and both are workspace-open facts:
    /// the resolved id stays a [`Workspace`](crate::Workspace) fact (ADR-0018).
    pub fn with_model(self, model: ModelSelector) -> Self {
        Self {
            model: Some(model),
            ..self
        }
    }

    /// Fills in what a `config.json` said, wherever this builder has not been
    /// told otherwise.
    ///
    /// The provider, the endpoint and the model policy are this builder's
    /// three answers that a [`Config`](crate::Config) can also give, and it
    /// gives them from a file rather than from the process's arguments — so
    /// they go *below* every `with_*` call above and *above* the environment,
    /// which [`build`](Self::build) consults only for what nothing has
    /// answered. A host calling `with_provider` and then this keeps its
    /// provider; a host calling them the other way round keeps it too, because
    /// what this reads is emptiness rather than order.
    ///
    /// `effort` is not here because a runtime has no effort: it is a per-turn
    /// request, and [`Workspace`](crate::Workspace) applies the file's answer
    /// as the default for a [`RunSpec`](crate::workspace::RunSpec) that asked
    /// for none.
    ///
    /// **A workspace file cannot reach `base_url`.** [`Config`](crate::Config) refuses to
    /// carry one from a repository at all (see [`crate::config`]), so what
    /// arrives here is always the user's own — this method needs no rule of
    /// its own to keep that true.
    /// The same holds for `gateways`, the ring said in data: at
    /// [`build`](Self::build) it becomes this builder's
    /// [`with_gateway_ring`](Self::with_gateway_ring) if the code stated no
    /// ring and no base URL, keeping any policy and observer the host did
    /// state. A host's base URL or ring leaves the file's ring unread, in
    /// whichever order the two were called.
    ///
    /// [`Workspace::open`](crate::Workspace::open) calls this for the private
    /// runtime it builds, with whatever [`Config`](crate::Config) the host
    /// handed the workspace — none unless it handed one: the SDK reads no
    /// `config.json` it was not given (ADR-0046). A host building a shared
    /// [`Runtime`](crate::Runtime) states its own process facts and calls this
    /// itself if it wants a file to speak for them.
    ///
    /// [`Self::with_provider_instance`] leaves the file's provider and base
    /// URL unread. Its model policy still applies.
    #[must_use]
    pub fn with_config(self, config: &crate::Config) -> Self {
        // See the doc above: with an instance supplied the provider question
        // is not empty, and emptiness is all a file may fill.
        let provider_unanswered = self.host_provider.is_none();
        // A ring answers the endpoint question in full, so a file's base URL
        // does not join one the host stated.
        let ring_stated = self
            .gateway_ring
            .as_ref()
            .is_some_and(GatewayRingSpec::is_stated);
        Self {
            provider: self.provider.or_else(|| {
                config
                    .provider
                    .as_ref()
                    .filter(|_| provider_unanswered)
                    .map(|provider| provider.value)
            }),
            base_url: self.base_url.clone().or_else(|| {
                config
                    .base_url
                    .as_ref()
                    .filter(|_| provider_unanswered && !ring_stated)
                    .map(|url| url.value.clone())
            }),
            // Held apart from `gateway_ring` rather than merged into it, so
            // a host's own `with_base_url` after this call is not refused as
            // a base URL beside a ring: which endpoint answer a file gets to
            // give is settled at build, where every host answer is known.
            config_gateway_ring: self.config_gateway_ring.clone().or_else(|| {
                config
                    .gateways
                    .as_ref()
                    .filter(|_| provider_unanswered)
                    .map(|ring| ring.value.clone())
            }),
            model: self.model.or_else(|| config.model_selector()),
            ..self
        }
    }

    /// How patiently every run minted on this runtime waits out a provider
    /// that is failing transiently.
    ///
    /// mentra retries a transient provider error on a doubling backoff and
    /// gives up when the budget runs out. Its default — five retries after the
    /// initial call, from 500ms, capped at 5s — permits six calls and waits
    /// about **12.5 seconds** before the run fails, which is tuned for a
    /// provider that hiccups and not for one that is rate-limiting you: a
    /// gateway's 429 routinely names a window longer
    /// than that, so the whole schedule elapses inside a limit that was never
    /// going to lift, and the caller reads a provider failure where the honest
    /// answer was *wait*.
    ///
    /// What a host knows that basis cannot is how long its own caller will
    /// hold still. An interactive editor session should fail fast, because
    /// somebody is watching a cursor blink; a chat bot whose turn already
    /// takes eight minutes can afford to spend one of them waiting, and would
    /// far rather do that than hand back an error the user has to re-ask. That
    /// is the judgement this knob is for, and it is why the number is the
    /// host's rather than a constant here.
    ///
    /// Runtime-scoped (ADR-0018) because it describes the *connection to the
    /// provider* — the same kind of fact as the credential and the base URL
    /// beside it. Every run [`Workspace`](crate::Workspace) mints on this
    /// runtime carries it as its default; an exceptional turn can override it
    /// with [`TurnOptions::with_provider_retry`](crate::TurnOptions::with_provider_retry).
    /// It also reaches every subagent a run delegates to through
    /// [`spawn`](crate::tools::spawn): a child that reset to the default would
    /// be a delegated run quietly less patient than the run that delegated it,
    /// against the same rate limit.
    ///
    /// Unset is exactly mentra's default, so a host that never calls this gets
    /// the behavior it has always had. Takes mentra's own
    /// [`ProviderRetry`] rather than a basis type — see the re-export in
    /// [`crate::runtime`] for why there is only one spelling of this policy.
    ///
    /// **Not a deadline.** [`TurnOptions::with_deadline`](crate::TurnOptions::with_deadline)
    /// still bounds the whole turn, and a generous schedule inside a short
    /// deadline is bounded by the deadline. Set both, and set them knowingly.
    ///
    /// **Sets the waits, not the count.** mentra keeps how many retries follow
    /// the initial call on `RunOptions::retry_budget`, so widening the
    /// schedule alone still gives up after five retries (six calls) —
    /// [`with_provider_retry_budget`](Self::with_provider_retry_budget) is the
    /// other half, and the rate-limit case above needs both.
    #[must_use]
    pub fn with_provider_retry(self, provider_retry: ProviderRetry) -> Self {
        Self {
            retry_policy: RetryPolicy {
                schedule: provider_retry,
                ..self.retry_policy
            },
            ..self
        }
    }

    /// How many times a run minted here retries a transient provider error
    /// before giving up. Five by default.
    ///
    /// The count half of [`with_provider_retry`](Self::with_provider_retry),
    /// separate because mentra keeps the two apart: the schedule is a value
    /// with a type, the count is a bare number on each run's options. They are
    /// two knobs here rather than one because they are genuinely two questions
    /// — *how long between retries* and *how many retries* — and because the
    /// commonest adjustment is this one alone, which should not require
    /// constructing a [`ProviderRetry`] to express.
    ///
    /// Worth doing the arithmetic before choosing: with the default schedule
    /// the waits double from 500ms to a 5s ceiling, so raising the count from
    /// five to eight reaches about 27 seconds in total — still short of the
    /// minute a rate-limit window usually wants. Widening the schedule is what
    /// makes a larger count worth having.
    ///
    /// Runtime-scoped by default and inherited by delegated runs, exactly as
    /// the schedule is; a turn may override the count with
    /// [`TurnOptions::with_retry_budget`](crate::TurnOptions::with_retry_budget).
    #[must_use]
    pub fn with_provider_retry_budget(self, budget: usize) -> Self {
        Self {
            retry_policy: RetryPolicy {
                budget,
                ..self.retry_policy
            },
            ..self
        }
    }

    /// Which transport mentra streams the Responses wire format over.
    ///
    /// Passed straight through to mentra, which owns both transports and the
    /// choice between them. Unset, mentra picks, and what it picks is HTTP+SSE
    /// — the transport every basis run has ever used.
    ///
    /// Who asks for it: a host driving basis against an endpoint where the
    /// websocket transport is the point rather than an option — lower
    /// per-turn setup on a long conversation, or a gateway that only offers
    /// it. Nothing else in basis selects a transport, so before this method a
    /// host that wanted one had to build the mentra runtime itself and give up
    /// basis's own surface to get it.
    ///
    /// **Two ways this can disappoint, and neither is basis's to soften.**
    /// Selecting [`ResponsesTransport::WebSocket`] needs basis's
    /// `responses-websocket` feature, which forwards to mentra's, which
    /// forwards to mentra-provider's and compiles the websocket client back
    /// in. It is off by default — the default build links no websocket stack
    /// — and without it the choice is accepted here and **fails at request
    /// time**, loudly, which is mentra's stance rather than a silent fallback
    /// to HTTP+SSE: a host that asked for a transport should learn it did not
    /// get one, not discover later that its traffic went the other way. The
    /// second is the provider: not every one serves websockets — Anthropic and
    /// Gemini report that they do not — and such a provider refuses an
    /// explicit `WebSocket` at its first request, naming itself, for the same
    /// reason and with the same loudness.
    ///
    /// Read back through `Runtime::mentra_runtime().responses_transport()`,
    /// for a host that reports its own configuration.
    #[must_use]
    pub fn with_responses_transport(self, transport: ResponsesTransport) -> Self {
        Self {
            responses_transport: Some(transport),
            ..self
        }
    }

    /// Chooses whether Responses requests chain a `previous_response_id`.
    ///
    /// [`ResponsesStateMode::ReplayOnly`] by default, and that default is the
    /// one basis wants: every request carries the projected transcript, and
    /// nothing elides the items a chain would repeat, so a chained id can only
    /// hand the endpoint the same context twice. It is also the safe answer
    /// about *whose* context — a chain head belongs to a provider scope, and a
    /// host that got that wrong would chain one conversation from another.
    ///
    /// So this exists for the host that wants chaining anyway: an endpoint
    /// whose pricing or routing rewards a chained id despite the repetition.
    /// Stating [`Hybrid`](ResponsesStateMode::Hybrid) or
    /// [`Stateful`](ResponsesStateMode::Stateful) here says so once, for the
    /// runtime, instead of restating a complete `ProviderRequestOptions` on
    /// every run profile to change one field.
    ///
    /// Read back through `Runtime::mentra_runtime().responses_state_mode()`,
    /// beside the transport's reader and for its reason.
    #[must_use]
    pub fn with_responses_state_mode(self, state_mode: ResponsesStateMode) -> Self {
        Self {
            responses_state_mode: Some(state_mode),
            ..self
        }
    }

    /// Which request format the endpoint behind
    /// [`with_base_url`](Self::with_base_url) is spoken to in.
    ///
    /// [`Wire::ChatCompletions`] by default, and that default is the point: an
    /// operator who pastes a base URL has pasted Ollama, LM Studio, vLLM,
    /// llama.cpp, or a gateway in front of one of them, and every one of those
    /// serves `chat/completions` alone. OpenAI's own `v1/responses` is served
    /// by OpenAI — reached through the `openai` preset with no base URL at all
    /// — and by a handful of proxies that forward to it.
    ///
    /// So this exists for those proxies, and for nothing else. Without it the
    /// new default would not be a default but a removal: a Responses-speaking
    /// gateway was reachable by base URL before, and one word here keeps it
    /// reachable rather than sending its operator off to build a mentra
    /// runtime by hand. Choosing wrong is not subtle — the wrong wire is a 404
    /// on the first turn.
    ///
    /// **Read only when a base URL is set.** A provider preset carries the
    /// wire its vendor speaks, so calling this without
    /// [`with_base_url`](Self::with_base_url) says nothing: basis will not
    /// talk `chat/completions` to Anthropic because a builder asked.
    ///
    /// **`#[doc(hidden)]`, not private.** Same reasoning as
    /// [`with_provider_instance`](Self::with_provider_instance): no
    /// production caller has reached for a custom Responses-speaking gateway
    /// yet, and this crate's own cross-crate test suites call it directly,
    /// which is what keeps it `pub`.
    #[doc(hidden)]
    #[must_use]
    pub fn with_wire(self, wire: Wire) -> Self {
        Self { wire, ..self }
    }

    /// Adds `fields` at the top level of every request body sent to the
    /// endpoint behind [`with_base_url`](Self::with_base_url), or to every
    /// member of a [gateway ring](Self::with_gateway_ring), on either
    /// [`Wire`].
    ///
    /// For a parameter a gateway or a vendor takes that basis does not model.
    /// LiteLLM forwards an `extra_body` object to the upstream model, so
    /// `{"extra_body": {"thinking": {"type": "disabled"}}}` reaches DeepSeek
    /// as `thinking`.
    ///
    /// **Fields only add.** A field basis or mentra already set on a request
    /// — `model`, `tools`, `tool_choice`, `reasoning_effort` on a turn that
    /// asked for effort — is never replaced: that request fails, naming the
    /// field. A ring member's own
    /// [`GatewayMember::with_request_fields`](super::GatewayMember::with_request_fields)
    /// is added beside these, and a
    /// field both name is refused at [`build`](Self::build).
    ///
    /// Refused at [`build`](Self::build) beside a host-supplied provider,
    /// which builds its own requests, and for a provider preset with no base
    /// URL, whose requests basis does not build either. A later call replaces
    /// the earlier fields.
    #[must_use]
    pub fn with_request_fields(self, fields: serde_json::Map<String, serde_json::Value>) -> Self {
        Self {
            request_fields: fields,
            ..self
        }
    }
}
