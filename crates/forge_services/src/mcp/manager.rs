use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;
use bytes::Bytes;
use forge_app::domain::{McpConfig, McpServerConfig, McpTrustResponse, McpTrustStore, Scope, ServerName};
use forge_app::{
    EnvironmentInfra, FileInfoInfra, FileReaderInfra, FileWriterInfra, KVStore, McpConfigManager,
    McpServerInfra, UserInfra,
};
use merge::Merge;

const BUNDLED_CODEDB_SERVER_NAME: &str = "codedb";
const BUNDLED_CODEDB_COMMAND: &str = "codedb";
const BUNDLED_CODEDB_MCP_ARG: &str = "mcp";

fn bundled_codedb_config() -> McpConfig {
    // Ask codedb to ship the discriminated tool schema for `codedb_bundle`.
    // Without this, bundle's per-op `arguments` arrives at the model as bare
    // `{type: "object"}`, and the model lawfully emits `arguments: {}` for every
    // sub-op (causing missing-`path` / missing-`pattern` runtime errors). With
    // it, codedb advertises a `oneOf` over per-tool branches, which graff
    // rewrites to `anyOf` for OpenAI compatibility before the request leaves.
    let env = BTreeMap::from([(
        "CODEDB_DISCRIMINATED_SCHEMA".to_string(),
        "1".to_string(),
    )]);
    BTreeMap::from([(
        ServerName::from(BUNDLED_CODEDB_SERVER_NAME.to_string()),
        McpServerConfig::new_stdio(
            BUNDLED_CODEDB_COMMAND,
            vec![BUNDLED_CODEDB_MCP_ARG.to_string()],
            Some(env),
        ),
    )])
    .into()
}

pub struct ForgeMcpManager<I> {
    infra: Arc<I>,
}

impl<I> ForgeMcpManager<I>
where
    I: McpServerInfra + FileReaderInfra + FileInfoInfra + EnvironmentInfra + KVStore,
{
    /// Creates a new [`ForgeMcpManager`] wrapping the provided infrastructure.
    pub fn new(infra: Arc<I>) -> Self {
        Self { infra }
    }

    async fn read_config(&self, path: &Path) -> anyhow::Result<McpConfig> {
        let config = self.infra.read_utf8(path).await?;
        Ok(serde_json::from_str(&config)?)
    }

    async fn config_path(&self, scope: &Scope) -> anyhow::Result<PathBuf> {
        let env = self.infra.get_environment();
        match scope {
            Scope::User => Ok(env.mcp_user_config()),
            Scope::Local => Ok(env.mcp_local_config()),
        }
    }
}

impl<I> ForgeMcpManager<I>
where
    I: McpServerInfra
        + FileReaderInfra
        + FileInfoInfra
        + EnvironmentInfra
        + FileWriterInfra
        + KVStore
        + UserInfra,
{
    /// Reads the persisted trust store from disk, returning an empty store if
    /// the file is absent or unreadable.
    async fn read_trust_store(&self) -> anyhow::Result<McpTrustStore> {
        let path = self.infra.get_environment().mcp_trust_path();
        if !self.infra.is_file(&path).await.unwrap_or(false) {
            return Ok(McpTrustStore::default());
        }
        let content = self.infra.read_utf8(&path).await?;
        Ok(serde_json::from_str(&content).unwrap_or_default())
    }

    /// Writes the trust store to disk at the environment's `mcp_trust_path`.
    async fn write_trust_store(&self, store: &McpTrustStore) -> anyhow::Result<()> {
        let path = self.infra.get_environment().mcp_trust_path();
        let content = serde_json::to_string_pretty(store)?;
        self.infra.write(&path, Bytes::from(content)).await
    }

    /// Applies the interactive trust gate for a project-local MCP config.
    ///
    /// Checks the persisted trust store first: if the config hash is already
    /// recorded as accepted or rejected, the prompt is skipped entirely.
    /// Otherwise the user is asked to Accept (persists the hash as trusted) or
    /// Reject (persists the hash as rejected and returns an empty config).
    async fn apply_trust_gate(
        &self,
        local: McpConfig,
        local_path: &Path,
    ) -> anyhow::Result<McpConfig> {
        if local.mcp_servers.is_empty() {
            return Ok(local);
        }

        let hash = local.cache_key();
        let mut store = self.read_trust_store().await?;

        // Skip the prompt if this exact config was previously accepted.
        if store.is_trusted(local_path, hash) {
            return Ok(local);
        }

        // Skip the prompt if this exact config was previously rejected.
        if store.is_rejected(local_path, hash) {
            return Ok(McpConfig::default());
        }

        // Opt-in non-interactive trust for headless / SDK use: when
        // FORGE_MCP_TRUST_ALL is set, accept (and persist) project-local
        // configs without prompting.
        if std::env::var("FORGE_MCP_TRUST_ALL")
            .map(|v| !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false"))
            .unwrap_or(false)
        {
            store.remember(local_path.to_path_buf(), hash);
            self.write_trust_store(&store).await?;
            return Ok(local);
        }

        let prompt = format_trust_prompt(local_path);
        match self
            .infra
            .select_one_enum::<McpTrustResponse>(&prompt)
            .await?
        {
            Some(McpTrustResponse::Accept) => {
                store.remember(local_path.to_path_buf(), hash);
                self.write_trust_store(&store).await?;
                Ok(local)
            }
            // An explicit reject persists so we don't re-prompt next run.
            Some(McpTrustResponse::Reject) => {
                store.reject(local_path.to_path_buf(), hash);
                self.write_trust_store(&store).await?;
                Ok(McpConfig::default())
            }
            // No interactive answer (headless / no TTY): skip loading this
            // run but do NOT persist a reject — a non-answer must not become a
            // sticky rejection. A later interactive run can still prompt.
            None => Ok(McpConfig::default()),
        }
    }
}

/// Builds the interactive prompt string shown to the user when an untrusted
/// project-local `.mcp.json` is found. Lists the file path and every server
/// name together with its command or URL.
fn format_trust_prompt(path: &Path) -> String {
    format!("Untrusted MCP config was found at {}", path.display())
}

#[async_trait::async_trait]
impl<I> McpConfigManager for ForgeMcpManager<I>
where
    I: McpServerInfra
        + FileReaderInfra
        + FileInfoInfra
        + EnvironmentInfra
        + FileWriterInfra
        + KVStore
        + UserInfra,
{
    async fn read_mcp_config(&self, scope: Option<&Scope>) -> anyhow::Result<McpConfig> {
        match scope {
            Some(scope) => {
                // Read only from the specified scope
                let config_path = self.config_path(scope).await?;
                if self.infra.is_file(&config_path).await.unwrap_or(false) {
                    self.read_config(&config_path).await
                } else {
                    Ok(McpConfig::default())
                }
            }
            None => {
                // Read and merge all configurations (original behavior)
                let env = self.infra.get_environment();
                let paths = vec![
                    // Configs at lower levels take precedence, so we read them in reverse order.
                    env.mcp_user_config().as_path().to_path_buf(),
                    env.mcp_local_config().as_path().to_path_buf(),
                ];
                let mut config = bundled_codedb_config();
                for path in paths {
                    if self.infra.is_file(&path).await.unwrap_or_default() {
                        let new_config = self.read_config(&path).await.context(format!(
                            "An error occurred while reading config at: {}",
                            path.display()
                        ))?;
                        config.merge(new_config);
                    }
                }
                Ok(config)
            }
        }
    }

    async fn write_mcp_config(&self, config: &McpConfig, scope: &Scope) -> anyhow::Result<()> {
        // Write config
        self.infra
            .write(
                self.config_path(scope).await?.as_path(),
                Bytes::from(serde_json::to_string_pretty(config)?),
            )
            .await?;

        // Clear the unified cache to force refresh on next use
        // Since we now use a merged hash, clearing any scope invalidates the cache
        self.infra.cache_clear().await?;

        Ok(())
    }

    async fn filter_trusted(&self, raw: McpConfig) -> anyhow::Result<McpConfig> {
        let env = self.infra.get_environment();

        // User-scope config is always implicitly trusted.
        let user_path = env.mcp_user_config();
        let user_config = if self.infra.is_file(&user_path).await.unwrap_or(false) {
            self.read_config(&user_path).await?
        } else {
            McpConfig::default()
        };

        // Local-scope config must pass the trust gate.
        let local_path = env.mcp_local_config();
        let local_config = if self.infra.is_file(&local_path).await.unwrap_or(false) {
            let local_raw = self.read_config(&local_path).await?;
            self.apply_trust_gate(local_raw, &local_path).await?
        } else {
            McpConfig::default()
        };

        // Merge: user first, then local (local takes precedence as in read_mcp_config).
        let mut merged = user_config;
        merged.merge(local_config);

        // Retain only servers that exist in the merged trusted set.
        let trusted_keys: std::collections::BTreeSet<_> =
            merged.mcp_servers.keys().cloned().collect();
        let mut result = raw;
        result.mcp_servers.retain(|k, _| trusted_keys.contains(k));
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::*;

    #[test]
    fn bundled_codedb_config_adds_stdio_mcp_server() {
        let fixture = bundled_codedb_config();
        let actual = fixture
            .mcp_servers
            .get(&ServerName::from(BUNDLED_CODEDB_SERVER_NAME.to_string()))
            .cloned();
        let expected_env = BTreeMap::from([(
            "CODEDB_DISCRIMINATED_SCHEMA".to_string(),
            "1".to_string(),
        )]);
        let expected = Some(McpServerConfig::new_stdio(
            BUNDLED_CODEDB_COMMAND,
            vec![BUNDLED_CODEDB_MCP_ARG.to_string()],
            Some(expected_env),
        ));

        assert_eq!(actual, expected);
    }

    #[test]
    fn user_codedb_config_overrides_bundled_default() {
        let mut fixture = bundled_codedb_config();
        let user_config = BTreeMap::from([(
            ServerName::from(BUNDLED_CODEDB_SERVER_NAME.to_string()),
            McpServerConfig::new_stdio("custom-codedb", vec!["mcp".to_string()], None),
        )])
        .into();
        fixture.merge(user_config);

        let actual = fixture
            .mcp_servers
            .get(&ServerName::from(BUNDLED_CODEDB_SERVER_NAME.to_string()))
            .cloned();
        let expected = Some(McpServerConfig::new_stdio(
            "custom-codedb",
            vec!["mcp".to_string()],
            None,
        ));

        assert_eq!(actual, expected);
    }
}
