//! A local provider for testing assembly without enabling HTTP or using a port.

pub(crate) struct StubProvider;

#[async_trait::async_trait]
impl mentra::Provider for StubProvider {
    fn descriptor(&self) -> mentra::ProviderDescriptor {
        mentra::ProviderDescriptor::new("stub")
    }

    async fn list_models(&self) -> Result<Vec<mentra::ModelInfo>, mentra::ProviderError> {
        Ok(vec![mentra::ModelInfo::new("stub-model", "stub")])
    }

    async fn stream(
        &self,
        _request: mentra::Request<'_>,
    ) -> Result<mentra::ProviderEventStream, mentra::ProviderError> {
        Err(mentra::ProviderError::UnsupportedCapability(
            "this stub is never streamed".to_string(),
        ))
    }
}
