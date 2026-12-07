//! Reads the public models.dev catalog for model limits and capabilities.
//!
//! Compatible providers usually list only model identifiers. The catalog adds
//! the context window, output limit, and reasoning/tool/image capabilities that
//! users would otherwise have to look up by hand.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use ::util::ResultExt as _;
use anyhow::{Context as _, Result};
use fs::Fs;
use gpui::BackgroundExecutor;
use http_client::HttpClient;
use serde::Deserialize;

use super::{api_compatible::FetchedModelMetadata, model_catalog_cache};

pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";

const CACHE_FILE: &str = "models.json";

const ENDPOINT_ALIASES: &[(&str, &str)] = &[
    ("opencode.ai/zen", "opencode.ai/inference/openai"),
    ("opencode.ai/zen/go", "opencode.ai/inference/go/openai"),
];

const REQUEST_PATH_SEGMENTS: &[&str] = &["responses", "messages"];

/// Model metadata from models.dev, keyed by the endpoints and model ids that
/// invoke each model.
#[derive(Clone, Debug, Default)]
pub struct ModelsDevCatalog {
    providers: Vec<ProviderRecord>,
    by_endpoint: HashMap<String, Vec<usize>>,
    by_model_id: HashMap<String, Vec<(usize, usize)>>,
    vendors: HashSet<String>,
}

#[derive(Clone, Debug)]
struct ProviderRecord {
    id: String,
    endpoint: Option<String>,
    models: Vec<ModelRecord>,
    by_lower_id: HashMap<String, usize>,
}

#[derive(Clone, Debug)]
struct ModelRecord {
    id: String,
    canonical_model_id: Option<String>,
    metadata: FetchedModelMetadata,
}

#[derive(Deserialize)]
struct ModelsDevProvider {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    api: Option<String>,
    #[serde(default)]
    models: BTreeMap<String, serde_json::Value>,
}

#[derive(Deserialize)]
struct ModelsDevModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    reasoning: Option<bool>,
    #[serde(default)]
    reasoning_options: Option<Vec<ModelsDevReasoningOption>>,
    #[serde(default)]
    tool_call: Option<bool>,
    #[serde(default)]
    modalities: Option<ModelsDevModalities>,
    #[serde(default)]
    limit: Option<ModelsDevLimit>,
    #[serde(default)]
    canonical_model_id: Option<String>,
}

#[derive(Deserialize)]
struct ModelsDevReasoningOption {
    #[serde(rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    values: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ModelsDevModalities {
    #[serde(default)]
    input: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ModelsDevLimit {
    #[serde(default)]
    context: Option<u64>,
    #[serde(default)]
    input: Option<u64>,
    #[serde(default)]
    output: Option<u64>,
}

impl ModelsDevModel {
    fn metadata(&self) -> FetchedModelMetadata {
        let context_window = self
            .limit
            .as_ref()
            .and_then(|limit| limit.context.or(limit.input))
            .filter(|tokens| *tokens > 0);
        let mut max_output_tokens = self
            .limit
            .as_ref()
            .and_then(|limit| limit.output)
            .filter(|tokens| *tokens > 0);
        if let (Some(context_window), Some(output)) = (context_window, max_output_tokens) {
            // Some entries repeat the context window as the output limit.
            if output >= context_window {
                max_output_tokens = None;
            }
        }

        let reasoning_efforts = self
            .reasoning_options
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter(|option| option.kind.as_deref() == Some("effort"))
            .flat_map(|option| option.values.as_deref().unwrap_or_default())
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>();
        let reasoning = self
            .reasoning
            .or_else(|| (!reasoning_efforts.is_empty()).then_some(true));
        let supports_images = self.modalities.as_ref().and_then(|modalities| {
            modalities.input.as_ref().map(|input| {
                input
                    .iter()
                    .any(|modality| modality.eq_ignore_ascii_case("image"))
            })
        });

        FetchedModelMetadata {
            display_name: self
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string),
            context_window,
            max_output_tokens,
            reasoning,
            reasoning_efforts,
            supports_tools: self.tool_call,
            supports_images,
        }
    }
}

impl ModelsDevCatalog {
    /// Parses the catalog. A provider or model that cannot be read is skipped
    /// so that one malformed entry does not hide the others.
    pub fn parse(catalog: &str) -> Result<Self> {
        let raw = serde_json::from_str::<BTreeMap<String, serde_json::Value>>(catalog)
            .context("parsing the models.dev catalog")?;

        let mut providers = Vec::new();
        let mut vendors = HashSet::new();
        for (provider_id, value) in raw {
            let provider = match serde_json::from_value::<ModelsDevProvider>(value) {
                Ok(provider) => provider,
                Err(error) => {
                    log::warn!("Skipping models.dev provider {provider_id}: {error}");
                    continue;
                }
            };

            let mut models = Vec::new();
            let mut by_lower_id = HashMap::new();
            for (model_key, value) in provider.models {
                let model = match serde_json::from_value::<ModelsDevModel>(value) {
                    Ok(model) => model,
                    Err(error) => {
                        log::warn!("Skipping models.dev model {provider_id}/{model_key}: {error}");
                        continue;
                    }
                };
                let id = model.id.as_deref().unwrap_or(&model_key).trim().to_string();
                if id.is_empty() {
                    continue;
                }
                let canonical_model_id = model.canonical_model_id.clone();
                if let Some((vendor, _)) = canonical_model_id
                    .as_deref()
                    .and_then(|canonical| canonical.split_once('/'))
                {
                    vendors.insert(vendor.to_string());
                }
                by_lower_id.insert(id.to_ascii_lowercase(), models.len());
                models.push(ModelRecord {
                    id,
                    canonical_model_id,
                    metadata: model.metadata(),
                });
            }

            providers.push(ProviderRecord {
                id: provider.id.unwrap_or(provider_id),
                endpoint: provider.api.as_deref().and_then(endpoint_key),
                models,
                by_lower_id,
            });
        }

        anyhow::ensure!(
            !providers.is_empty(),
            "the models.dev catalog contains no usable providers"
        );

        let mut catalog = Self {
            providers,
            by_endpoint: HashMap::new(),
            by_model_id: HashMap::new(),
            vendors,
        };
        catalog.rebuild_indexes();
        Ok(catalog)
    }

    fn rebuild_indexes(&mut self) {
        for (provider_index, provider) in self.providers.iter().enumerate() {
            if let Some(endpoint) = &provider.endpoint {
                self.by_endpoint
                    .entry(endpoint.clone())
                    .or_default()
                    .push(provider_index);
            }
            for (model_index, model) in provider.models.iter().enumerate() {
                self.by_model_id
                    .entry(normalize_model_id(&model.id))
                    .or_default()
                    .push((provider_index, model_index));
            }
        }
    }

    /// Metadata for `model_id` served by `base_url`. The endpoint's own entry
    /// is preferred; the vendor entry fills the fields it does not describe.
    pub fn resolve(&self, base_url: &str, model_id: &str) -> Option<FetchedModelMetadata> {
        let model_id = model_id.trim();
        if model_id.is_empty() {
            return None;
        }

        match (
            self.find_by_endpoint(base_url, model_id),
            self.find_by_vendor(model_id),
        ) {
            (None, None) => None,
            (Some(metadata), None) | (None, Some(metadata)) => Some(metadata),
            (Some(mut metadata), Some(vendor_metadata)) => {
                metadata.merge_missing(vendor_metadata);
                Some(metadata)
            }
        }
    }

    fn find_by_endpoint(&self, base_url: &str, model_id: &str) -> Option<FetchedModelMetadata> {
        let endpoint = endpoint_key(base_url)?;
        self.by_endpoint
            .get(&endpoint)?
            .iter()
            .find_map(|&provider_index| {
                self.providers[provider_index]
                    .find_model(model_id)
                    .map(|model| model.metadata.clone())
            })
    }

    fn find_by_vendor(&self, model_id: &str) -> Option<FetchedModelMetadata> {
        let normalized = normalize_model_id(model_id);
        let candidates = self.by_model_id.get(&normalized)?;

        let mut pointed = HashMap::new();
        let mut owned = HashMap::new();
        for &(provider_index, model_index) in candidates {
            let provider = &self.providers[provider_index];
            let model = &provider.models[model_index];
            if let Some((vendor_id, vendor_model_id)) = model
                .canonical_model_id
                .as_deref()
                .and_then(|canonical| canonical.split_once('/'))
            {
                if let Some(vendor_model) = self.find_in_provider(vendor_id, vendor_model_id) {
                    pointed
                        .entry(format!("{vendor_id}/{vendor_model_id}"))
                        .or_insert_with(|| vendor_model.metadata.clone());
                    continue;
                }
                if vendor_id != provider.id {
                    continue;
                }
            }
            if self.vendors.contains(&provider.id) {
                owned
                    .entry(format!("{}/{}", provider.id, model.id))
                    .or_insert_with(|| model.metadata.clone());
            }
        }

        let found = if pointed.is_empty() { owned } else { pointed };
        if found.len() == 1 {
            found.into_values().next()
        } else {
            None
        }
    }

    fn find_in_provider(&self, provider_id: &str, model_id: &str) -> Option<&ModelRecord> {
        self.providers
            .iter()
            .find(|provider| provider.id == provider_id)?
            .find_model(model_id)
    }
}

impl ProviderRecord {
    fn find_model(&self, model_id: &str) -> Option<&ModelRecord> {
        if let Some(&index) = self.by_lower_id.get(&model_id.trim().to_ascii_lowercase()) {
            return self.models.get(index);
        }
        let normalized = normalize_model_id(model_id);
        self.models
            .iter()
            .find(|model| normalize_model_id(&model.id) == normalized)
    }
}

/// Loads the catalog from disk when it is fresh enough, otherwise fetches it
/// from models.dev and refreshes the disk copy.
pub async fn load_catalog(
    client: Arc<dyn HttpClient>,
    fs: Arc<dyn Fs>,
    executor: BackgroundExecutor,
) -> Result<ModelsDevCatalog> {
    let cache_path = paths::temp_dir().join("models-dev").join(CACHE_FILE);
    let cached =
        model_catalog_cache::load_cached_with(fs.clone(), &cache_path, &executor, |text| {
            ModelsDevCatalog::parse(&text)
        })
        .await
        .log_err()
        .flatten();

    if let Some((catalog, true)) = &cached {
        return Ok(catalog.clone());
    }

    match fetch_and_store(&client, &fs, &executor, cache_path).await {
        Ok(catalog) => Ok(catalog),
        Err(error) => {
            if let Some((catalog, _)) = cached {
                log::debug!("Using a stale models.dev catalog: {error:#}");
                Ok(catalog)
            } else {
                Err(error)
            }
        }
    }
}

async fn fetch_and_store(
    client: &Arc<dyn HttpClient>,
    fs: &Arc<dyn Fs>,
    executor: &BackgroundExecutor,
    cache_path: PathBuf,
) -> Result<ModelsDevCatalog> {
    let catalog = model_catalog_cache::fetch(client.as_ref(), executor, MODELS_DEV_URL).await?;
    let parsed = ModelsDevCatalog::parse(&catalog)?;
    if let Err(error) = model_catalog_cache::store_cached(fs.as_ref(), cache_path, catalog).await {
        log::warn!("Failed to cache the models.dev catalog: {error:#}");
    }
    Ok(parsed)
}

/// The endpoint without a trailing API version or request path, so that
/// `https://api.example.com/v1` and `https://api.example.com/v1/chat/completions`
/// identify the same provider.
fn endpoint_key(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_scheme = trimmed.split_once("://").map_or(trimmed, |(_, rest)| rest);
    let without_query = without_scheme
        .split_once('?')
        .map_or(without_scheme, |(rest, _)| rest);
    let without_fragment = without_query
        .split_once('#')
        .map_or(without_query, |(rest, _)| rest);
    let (host, path) = without_fragment
        .split_once('/')
        .unwrap_or((without_fragment, ""));
    let host = host.rsplit('@').next().unwrap_or(host).to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }

    let mut segments = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| segment.to_ascii_lowercase())
        .collect::<Vec<_>>();
    loop {
        let Some(last) = segments.last() else {
            break;
        };
        if last == "completions" && segments.len() >= 2 && segments[segments.len() - 2] == "chat" {
            segments.truncate(segments.len() - 2);
        } else if REQUEST_PATH_SEGMENTS
            .iter()
            .any(|segment| *segment == last.as_str())
            || is_version_segment(last)
        {
            segments.pop();
        } else {
            break;
        }
    }

    let key = if segments.is_empty() {
        host
    } else {
        format!("{host}/{}", segments.join("/"))
    };
    Some(
        ENDPOINT_ALIASES
            .iter()
            .find_map(|(alias, target)| (key.as_str() == *alias).then(|| (*target).to_string()))
            .unwrap_or(key),
    )
}

fn is_version_segment(segment: &str) -> bool {
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    let mut chars = rest.chars();
    chars.next().is_some_and(|c| c.is_ascii_digit()) && chars.all(|c| c.is_ascii_alphanumeric())
}

/// Drops the namespace prefix, `:variant` suffix, and `[1m]` marker so the
/// same model under different providers resolves to one id.
fn normalize_model_id(model_id: &str) -> String {
    let id = model_id.rsplit('/').next().unwrap_or(model_id);
    let id = id.split(':').next().unwrap_or(id);
    let mut normalized = id.trim().replace('@', "-").to_ascii_lowercase();
    if normalized.ends_with("[1m]") {
        normalized.truncate(normalized.len() - "[1m]".len());
        normalized = normalized.trim_end().to_string();
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog_json() -> &'static str {
        r#"{
            "anthropic": {
                "id": "anthropic",
                "api": "https://api.anthropic.com/v1",
                "models": {
                    "claude-sonnet-4-5": {
                        "id": "claude-sonnet-4-5",
                        "name": "Claude Sonnet 4.5",
                        "reasoning": true,
                        "reasoning_options": [
                            { "type": "effort", "values": ["low", "medium", "high"] }
                        ],
                        "tool_call": true,
                        "modalities": { "input": ["text", "image"], "output": ["text"] },
                        "limit": { "context": 200000, "output": 64000 }
                    }
                }
            },
            "openrouter": {
                "id": "openrouter",
                "api": "https://openrouter.ai/api/v1",
                "models": {
                    "anthropic/claude-sonnet-4.5": {
                        "id": "anthropic/claude-sonnet-4.5",
                        "name": "Claude Sonnet 4.5 (OpenRouter)",
                        "canonical_model_id": "anthropic/claude-sonnet-4-5",
                        "tool_call": true,
                        "limit": { "context": 1000000, "output": 64000 }
                    }
                }
            },
            "no-limits": {
                "id": "no-limits",
                "api": "https://example.com/v1",
                "models": {
                    "broken": {
                        "id": "broken",
                        "limit": { "context": 100, "output": 100 }
                    }
                }
            }
        }"#
    }

    #[test]
    fn resolves_limits_and_capabilities_by_endpoint() {
        let catalog = ModelsDevCatalog::parse(catalog_json()).expect("parse catalog");
        let metadata = catalog
            .resolve("https://api.anthropic.com/v1/messages", "claude-sonnet-4-5")
            .expect("resolve Anthropic model");

        assert_eq!(metadata.display_name.as_deref(), Some("Claude Sonnet 4.5"));
        assert_eq!(metadata.context_window, Some(200_000));
        assert_eq!(metadata.max_output_tokens, Some(64_000));
        assert_eq!(metadata.reasoning, Some(true));
        assert_eq!(
            metadata.reasoning_efforts,
            vec!["low".to_string(), "medium".to_string(), "high".to_string()]
        );
        assert_eq!(metadata.supports_tools, Some(true));
        assert_eq!(metadata.supports_images, Some(true));
    }

    #[test]
    fn prefers_the_endpoint_entry_over_the_vendor_entry() {
        let catalog = ModelsDevCatalog::parse(catalog_json()).expect("parse catalog");
        let metadata = catalog
            .resolve(
                "https://openrouter.ai/api/v1",
                "anthropic/claude-sonnet-4.5",
            )
            .expect("resolve endpoint model");

        assert_eq!(metadata.context_window, Some(1_000_000));
    }

    #[test]
    fn falls_back_to_the_vendor_entry() {
        let catalog = ModelsDevCatalog::parse(catalog_json()).expect("parse catalog");
        let metadata = catalog
            .resolve(
                "https://proxy.example.com/v1",
                "anthropic/claude-sonnet-4.5",
            )
            .expect("resolve vendor model");

        assert_eq!(metadata.context_window, Some(200_000));
        assert_eq!(metadata.supports_tools, Some(true));
        assert_eq!(metadata.supports_images, Some(true));
    }

    #[test]
    fn drops_output_limits_that_meet_the_context_window() {
        let catalog = ModelsDevCatalog::parse(catalog_json()).expect("parse catalog");
        let metadata = catalog
            .resolve("https://example.com/v1", "broken")
            .expect("resolve broken model");

        assert_eq!(metadata.context_window, Some(100));
        assert_eq!(metadata.max_output_tokens, None);
    }

    #[test]
    fn normalizes_model_ids() {
        assert_eq!(normalize_model_id("openai/GPT-5@2025"), "gpt-5-2025");
        assert_eq!(normalize_model_id("zhipuai/glm-5:free"), "glm-5");
        assert_eq!(
            normalize_model_id("google/gemini-2.5-pro[1m]"),
            "gemini-2.5-pro"
        );
    }

    #[test]
    fn normalizes_endpoints() {
        assert_eq!(
            endpoint_key("https://api.example.com/v1/chat/completions").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(
            endpoint_key("api.example.com/v1beta").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(
            endpoint_key("https://opencode.ai/zen/go/v1").as_deref(),
            Some("opencode.ai/inference/go/openai")
        );
    }
}
