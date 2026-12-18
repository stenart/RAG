use std::path::Path;

use anyhow::Result;
use rust_rag::{Config, config::TokenizerSource};

fn layered(defaults: &str, project: &str) -> Result<Config> {
    Config::validate_layers(&[
        ("user/rag.toml".into(), defaults.into()),
        ("project/rag.toml".into(), project.into()),
    ])
}

#[test]
fn builtins_expose_scoped_bindings_even_without_models() -> Result<()> {
    let defaults = Config::default();
    let openai = defaults.provider_model("openai")?;
    assert_eq!(openai.base_url, "https://api.openai.com/v1");
    assert_eq!(openai.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
    let claude = defaults.provider_model("claude")?;
    assert_eq!(claude.base_url, "https://api.anthropic.com/v1");
    assert_eq!(claude.api_key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
    assert!(claude.is_anthropic());
    assert!(defaults.provider_model("missing").is_err());
    let cfg = layered(
        "[providers.claude]\napi_key_keyring = 'personal'\ntokenizer_source = 'remote'",
        r#"
[chat]
provider = "claude"
model = "assistant"
[reranker]
provider = "claude"
model = "sort"
api = "chat"
"#,
    )?;
    for model in [&cfg.chat, &cfg.reranker.endpoint] {
        assert!(model.is_anthropic());
        assert_eq!(model.tokenizer_source, Some(TokenizerSource::Remote));
        assert_eq!(model.api_key_keyring.as_deref(), Some("personal"));
        assert!(model.api_key_env.is_none());
    }
    Ok(())
}

#[test]
fn role_overrides_win_without_changing_shared_provider_defaults() -> Result<()> {
    let cfg = layered(
        r#"
[providers.office]
base_url = "https://models.invalid/v1"
api_key_env = "OFFICE_KEY"
context_limit = 8192
tokenizer_source = "remote"
tokenize_endpoint = "/tokenize"
tokenize_field = "prompt"
"#,
        r#"
[chat]
provider = "office"
model = "answer"
tokenize_field = "messages"
context_limit = 32000
[embeddings]
provider = "office"
model = "embed"
[reranker]
provider = "office"
model = "rank"
tokenizer_source = "local"
tokenizer = "rank.json"
"#,
    )?;
    for model in [&cfg.chat, &cfg.embeddings, &cfg.reranker.endpoint] {
        assert_eq!(model.base_url, "https://models.invalid/v1");
        assert_eq!(model.api_key_env.as_deref(), Some("OFFICE_KEY"));
        assert!(!model.is_anthropic());
    }
    assert_eq!(cfg.chat.context_limit, Some(32000));
    assert_eq!(cfg.chat.tokenize_field.as_deref(), Some("messages"));
    assert_eq!(cfg.chat.tokenize_endpoint.as_deref(), Some("/tokenize"));
    assert_eq!(cfg.embeddings.context_limit, Some(8192));
    assert_eq!(cfg.embeddings.tokenize_field.as_deref(), Some("prompt"));
    let rank = &cfg.reranker.endpoint;
    assert_eq!(
        rank.tokenizer.as_deref(),
        Some(Path::new("project/rank.json"))
    );
    assert_eq!(rank.tokenizer_source, Some(TokenizerSource::Local));
    assert!(rank.tokenize_endpoint.is_none() && rank.tokenize_field.is_none());
    Ok(())
}

#[test]
fn provider_destination_changes_clear_inherited_bindings() -> Result<()> {
    for binding in ["api_key_env = 'SERVICE_KEY'", "api_key_keyring = 'office'"] {
        let base = format!(
            "[providers.service]\nbase_url = 'https://service.invalid/v1'\n{binding}\n[chat]\nprovider = 'service'"
        );
        for change in [
            "base_url = 'https://other.invalid/v1'",
            "type = 'anthropic'",
        ] {
            let cfg = layered(&base, &format!("[providers.service]\n{change}"))?;
            assert!(cfg.chat.api_key_env.is_none() && cfg.chat.api_key_keyring.is_none());
        }
        let cfg = layered(&base, "[providers.service]\ntype = 'openai-compatible'")?;
        assert!(cfg.chat.api_key_env.is_some() || cfg.chat.api_key_keyring.is_some());
        let cfg = layered(
            &base,
            "[providers.service]\ntype='anthropic'\nbase_url='http://127.0.0.1:8000/v1'\napi_key_env='NEW_KEY'",
        )?;
        assert!(cfg.chat.is_anthropic());
        assert_eq!(cfg.chat.api_key_env.as_deref(), Some("NEW_KEY"));
        assert!(cfg.chat.api_key_keyring.is_none());
    }
    Ok(())
}

#[test]
fn validation_rechecks_edited_provider_bindings_before_use() -> Result<()> {
    let mut cfg = layered("", "[chat]\nprovider = 'openai'\nmodel = 'chat'")?;
    cfg.chat.base_url = "https://other.invalid/v1".into();
    assert!(cfg.validate().is_err());
    Ok(())
}

#[test]
fn removed_inline_settings_fail_with_guidance_without_disclosing_values() {
    for role in ["chat", "embeddings", "reranker"] {
        for key in ["base_url", "api_key_env", "api_key_keyring", "api_key"] {
            let invalid = format!("[{role}]\n{key}='redacted-value'");
            let error = layered(&invalid, "").unwrap_err().to_string();
            assert!(error.contains(&format!("{role}.{key}")));
            assert!(error.contains("[providers.NAME]"));
            assert!(!error.contains("redacted-value"));
        }
    }
}

#[test]
fn invalid_providers_and_unsupported_protocol_combinations_are_rejected() {
    let defaults = "[providers.proxy]\nbase_url = 'http://localhost:3000/v1'";
    for invalid in [
        "[providers.openai]\nbase_url = 'https://other.invalid/v1'",
        "[providers.claude]\ntype = 'openai-compatible'",
        "[providers.openai]\ntokenizer_source = 'remote'",
        "[providers.other]\ntype = 'unknown'",
        "[providers.other]\napi_key_env='KEY'",
        "[providers.proxy]\nbase_url = 'https://user:pass@bad.invalid'",
        "[providers.proxy]\napi_key_env='KEY'\napi_key_keyring='account'",
        "[providers.proxy]\ncontext_limit = 0",
        "[providers.proxy]\ntokenize_field = 'prompt'",
        "[providers.proxy]\ntokenizer_source='remote'\ntokenize_endpoint='//evil.invalid'",
        "[chat]\nprovider='missing'",
        "[chat]\nprovider='openai'\ntokenizer_source='remote'",
        "[chat]\nprovider='claude'\ntokenizer_source='remote'\ntokenize_field='prompt'",
        "[embeddings]\nprovider='claude'",
        "[embeddings]\nprovider='proxy'\ntokenizer_source='remote'\ntokenize_field='messages'",
        "[reranker]\nprovider='claude'",
        "[reranker]\nprovider='openai'",
        "[reranker]\nprovider='proxy'\ntokenizer_source='remote'\ntokenize_field='messages'",
    ] {
        assert!(layered(defaults, invalid).is_err(), "{invalid}");
    }
}
