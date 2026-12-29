//! rclaw-llm：LLM Provider 抽象层（RClaw 可扩展性的核心）。
//!
//! 两层抽象：
//! - 协议层 [`ChatProtocol`]：wire format 的构造与解析（当前实现 [`OpenAiCompat`]）。
//! - 身份层 [`ProviderConfig`] / [`Dialect`]：是谁、key、模型、方言。
//!
//! 高层入口 [`Provider`]（由 [`ProtocolProvider`] 通用实现）屏蔽所有 wire 细节，
//! agent loop 只调用 `chat` / `chat_stream`。
//!
//! DeepSeek、智谱、Kimi 等 provider 均可通过配置接入。

pub mod config;
pub mod error;
pub mod hotswap;
pub mod openai_compat;
pub mod protocol;
pub mod provider;
pub mod web;

// 顶层 re-export。
pub use config::{
    is_hunyuan_effort_model, is_kimi_k2_model, is_kimi_k3_model, is_qwen_effort_model,
    kimi_k3_efforts, model_supports_multimodal, normalize_effort_for_model, official_flavor_host,
    qwen_supports_enable_thinking, AuthScheme, Dialect, MaxTokensKey, MediaWire, ProtocolKind,
    ProviderConfig, ProviderFlavor, ReasoningConfig, ReasoningField,
};
pub use error::{redact_secrets, LlmError, LlmErrorClass, Result};
pub use hotswap::SwappableProvider;
pub use openai_compat::OpenAiCompat;
pub use protocol::{ChatProtocol, StreamDelta, StreamParser};
pub use provider::{build_provider, OnReasoning, OnText, ProtocolProvider, Provider};
pub use web::credential::{CredentialPersistence, MemoryWebCredentialStore, WebCredentialStore};
pub use web::{
    canonical_id, parse_canonical, CatalogRegistry, StreamEnd, WebCredential, WebModel,
    WebProvider, WebReply, WebVendor,
};

/// Crate 版本(关于页「版本信息」用)。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
