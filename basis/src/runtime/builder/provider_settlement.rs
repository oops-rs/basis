//! Resolve a single provider source and register it with Mentra.

use super::{GatewayRingSpec, Wire};
use crate::{error::RunError, provider};
use mentra::{BuiltinProvider, Provider, ProviderId};
use std::sync::Arc;
#[cfg(feature = "http-providers")]
use {
    super::gateway_ring,
    crate::runtime::credential::Credential,
    mentra::provider_core::{AuthScheme, responses, responses::ResponsesProvider},
};

/// A host instance or the single configuration selected before assembly.
pub(super) enum ProviderSource {
    Host(Arc<dyn Provider>),
    /// The members are built at assembly, in `wire`, under `provider`'s id —
    /// the two things a ring still reads from the builder, exactly as a lone
    /// base URL does.
    #[cfg(feature = "http-providers")]
    Ring {
        spec: GatewayRingSpec,
        provider: BuiltinProvider,
    },
    #[cfg(feature = "http-providers")]
    Resolved(provider::ProviderChoice),
}

/// A host instance bypasses environment and credential lookup. An explicit
/// URL, provider, key or gateway conflicts with that instance. Otherwise a
/// gateway ring uses the selected provider ID and carries its own keys.
/// Configured endpoints take precedence over environment settings.
pub(super) fn settle(
    answers: Answers,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<ProviderSource, RunError> {
    let Answers {
        host_provider,
        gateway_ring,
        config_gateway_ring,
        provider,
        base_url,
        api_key,
    } = answers;
    let (gateway_ring, unstated_ring) = match gateway_ring {
        Some(spec) if spec.is_stated() => (Some(spec), None),
        other => (None, other),
    };
    match (host_provider, gateway_ring) {
        (Some(host), gateway_ring) => {
            for (also_set, knob) in [
                (provider.is_some(), "with_provider"),
                (base_url.is_some(), "with_base_url"),
                (api_key.is_some(), "with_api_key"),
                (gateway_ring.is_some(), "with_gateway_ring"),
            ] {
                if also_set {
                    return Err(provider::ProviderError::AmbiguousProviderSource { knob }.into());
                }
            }
            Ok(ProviderSource::Host(host))
        }
        #[cfg(not(feature = "http-providers"))]
        (None, _) => {
            // No credential lookup in a build that cannot use an endpoint.
            let _ = (lookup, config_gateway_ring, unstated_ring);
            Err(provider::ProviderError::HttpProvidersDisabled.into())
        }
        #[cfg(feature = "http-providers")]
        (None, Some(spec)) => {
            for (also_set, knob) in [
                (base_url.is_some(), "with_base_url"),
                (api_key.is_some(), "with_api_key"),
            ] {
                if also_set {
                    return Err(provider::ProviderError::AmbiguousProviderSource { knob }.into());
                }
            }
            Ok(ProviderSource::Ring {
                spec,
                provider: provider.unwrap_or(provider::DEFAULT_COMPATIBLE_PROVIDER),
            })
        }
        #[cfg(feature = "http-providers")]
        (None, None) => {
            let data_ring = match (&base_url, config_gateway_ring) {
                (Some(_), _) => None,
                (None, Some(ring)) => Some(ring),
                (None, None) => provider::env_gateway_ring(lookup)?,
            };
            match data_ring {
                Some(ring) => {
                    if api_key.is_some() {
                        return Err(provider::ProviderError::AmbiguousProviderSource {
                            knob: "with_api_key",
                        }
                        .into());
                    }
                    Ok(ProviderSource::Ring {
                        spec: unstated_ring.unwrap_or_default().filled_from(&ring),
                        provider: provider.unwrap_or(provider::DEFAULT_COMPATIBLE_PROVIDER),
                    })
                }
                None => Ok(ProviderSource::Resolved(provider::resolve_against(
                    lookup,
                    provider,
                    base_url.as_deref(),
                    api_key.as_deref(),
                )?)),
            }
        }
    }
}

/// Every answer the builder holds to "which provider, at which endpoint".
pub(super) struct Answers {
    pub(super) host_provider: Option<Arc<dyn Provider>>,
    pub(super) gateway_ring: Option<GatewayRingSpec>,
    pub(super) config_gateway_ring: Option<crate::GatewayRingConfig>,
    pub(super) provider: Option<BuiltinProvider>,
    pub(super) base_url: Option<String>,
    pub(super) api_key: Option<String>,
}

/// Register exactly one provider. Workspace MCP connections are opened
/// separately after the runtime is built (ADR-0018).
pub(super) fn assemble(
    source: ProviderSource,
    builder: mentra::RuntimeBuilder,
    wire: Wire,
    request_fields: serde_json::Map<String, serde_json::Value>,
) -> Result<(mentra::Runtime, ProviderId), RunError> {
    #[cfg(not(feature = "http-providers"))]
    let _ = wire;
    let builder = match source {
        ProviderSource::Host(_) if !request_fields.is_empty() => {
            return Err(provider::ProviderError::AmbiguousProviderSource {
                knob: "with_request_fields",
            }
            .into());
        }
        ProviderSource::Host(host) => builder.with_provider_instance(host),
        #[cfg(feature = "http-providers")]
        ProviderSource::Ring { spec, provider } => builder.with_provider_instance(
            gateway_ring::assemble(spec, provider, wire, &request_fields)?,
        ),
        #[cfg(feature = "http-providers")]
        ProviderSource::Resolved(choice) => match choice.base_url {
            Some(url) => builder.with_provider_instance(endpoint(
                choice.provider,
                &url,
                Credential::new(choice.api_key.as_deref()),
                wire,
                request_fields,
            )),
            None if !request_fields.is_empty() => {
                return Err(provider::ProviderError::RequestFieldsWithoutBaseUrl.into());
            }
            None => builder.with_provider(choice.provider, choice.api_key.unwrap_or_default()),
        },
    };
    let runtime = builder.build()?;
    // Registration captures the descriptor once. A second call into a
    // host's descriptor must not choose a different model lookup key.
    let id = runtime
        .providers()
        .into_iter()
        .next()
        .expect("a built runtime has a provider")
        .id;
    Ok((runtime, id))
}

/// A single endpoint and a ring member share URL, authentication and wire
/// handling. Only the ring overlays per-member fields and model prefixes.
#[cfg(feature = "http-providers")]
pub(super) fn endpoint(
    provider: BuiltinProvider,
    base_url: &str,
    credential: Credential,
    wire: Wire,
    fields: serde_json::Map<String, serde_json::Value>,
) -> Arc<dyn Provider> {
    match wire {
        Wire::Responses => responses_provider(provider, base_url, credential)
            .with_request_fields(fields)
            .into_shared(),
        Wire::ChatCompletions => {
            use mentra::provider_core::chat_completions;
            let mut definition = chat_completions::definition(ProviderId::from(provider), base_url);
            definition.descriptor.display_name = Some(format!("OpenAI-compatible ({base_url})"));
            if !credential.is_some() {
                definition.auth_scheme = AuthScheme::None;
            }
            chat_completions::ChatCompletionsProvider::new(definition, credential)
                .with_request_fields(fields)
                .into_shared()
        }
    }
}

/// Builds a provider aimed at a base URL that serves OpenAI's own Responses
/// wire — [`RuntimeBuilder::with_wire`](super::RuntimeBuilder::with_wire)'s
/// other answer.
///
/// mentra's OpenAI preset is the right shape — the Responses wire format and
/// bearer auth — so basis takes that definition, swaps the base URL, and disables
/// automatic Hybrid HTTP state chaining. Building on the preset avoids
/// describing a provider from scratch and drifting from whatever mentra learns
/// next.
///
/// The preset's own id is `openai`, which is right only when nothing named
/// another: it is filed under the resolved id so that `--provider …
/// --base-url …` finds its model rather than failing at the first turn under
/// a name nobody registered.
#[cfg(feature = "http-providers")]
pub(super) fn responses_provider(
    provider: BuiltinProvider,
    base_url: &str,
    credential: Credential,
) -> ResponsesProvider<Credential> {
    let mut definition = responses::openai_definition();
    definition.base_url = Some(base_url.to_string());
    definition.descriptor.id = ProviderId::from(provider);
    definition.descriptor.display_name = Some(format!("OpenAI-compatible ({base_url})"));
    if !credential.is_some() {
        definition.auth_scheme = AuthScheme::None;
    }

    // A compatible endpoint promises the Responses wire shape, not every
    // optional OpenAI extension. basis already replays the complete local
    // transcript, so do not probe `previous_response_id` support with a
    // request that may fail; native provider presets retain Hybrid chaining.
    ResponsesProvider::new(definition, credential).without_hybrid_http_previous_response_id()
}
