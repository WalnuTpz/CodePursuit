//! Native Provider adapters and capability catalogs.
//!
//! Native JSON remains private to this crate. Consumers receive only the
//! Provider-neutral lifecycle owned by `codepursuit-core`.

mod anthropic;
mod anthropic_parts;
mod chat_completions;
mod common;
mod context_budget;
mod gemini;
mod gemini_parts;
mod model_discovery;
mod openai;
mod openai_parts;
mod request;
mod runtime;
mod transport;

pub use anthropic::{
    ANTHROPIC_DEFAULT_OUTPUT_TOKENS, AnthropicMessagesAdapter, AnthropicPromptCache,
    AnthropicThinking, anthropic_continuation_contains_thinking,
    anthropic_continuation_requires_tool_results,
};
pub use chat_completions::{ChatCompletionsAdapter, ChatCompletionsDialect};
pub use common::{
    NativeProviderAdapter, NativeProviderLivePreview, NativeReasoningEffort, NativeTransportEnd,
    ProviderAdapterError,
};
pub use gemini::{GeminiGenerateContentAdapter, GeminiThinking};
pub use model_discovery::AvailableModel;
pub use openai::OpenAiResponsesAdapter;
pub use request::{EncodedProviderRequest, ProviderToolDefinition, permits_native_replay};
pub use runtime::HttpProviderPort;
pub use transport::{
    CredentialBroker, CredentialLease, HttpTransport, HttpTransportError, ProviderEndpointPolicy,
    ProviderTransportCancellation, WorkspaceEgressGrant, validate_provider_endpoint,
};

#[cfg(test)]
mod request_tests;
