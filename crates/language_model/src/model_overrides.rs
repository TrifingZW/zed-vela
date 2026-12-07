use crate::{LanguageModel, LanguageModelId, LanguageModelProviderId};
use collections::BTreeMap;

/// Per-model overrides for the common model contract shared by every provider.
///
/// These values replace the corresponding [`LanguageModel`] fields after the
/// provider has produced the model. They do not modify provider-specific model
/// configuration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LanguageModelOverrides {
    /// Replaces [`LanguageModel::max_token_count`].
    pub max_token_count: Option<u64>,
    /// Replaces [`LanguageModel::max_input_tokens`].
    pub max_input_tokens: Option<u64>,
    /// Replaces [`LanguageModel::max_output_tokens`].
    pub max_output_tokens: Option<u64>,
}

impl LanguageModelOverrides {
    pub fn is_empty(&self) -> bool {
        self.max_token_count.is_none()
            && self.max_input_tokens.is_none()
            && self.max_output_tokens.is_none()
    }
}

/// Overrides keyed by provider and model id.
pub type ModelOverrides =
    BTreeMap<(LanguageModelProviderId, LanguageModelId), LanguageModelOverrides>;

impl LanguageModel {
    /// Applies `overrides` directly to the common model fields.
    ///
    /// The override is authoritative: values are not merged with or clamped to
    /// the provider's declared limits. Zero is not a valid token limit and is
    /// ignored so a malformed setting cannot disable a model's window.
    pub fn apply_overrides(&mut self, overrides: LanguageModelOverrides) {
        if let Some(value) = overrides.max_token_count.filter(|value| *value > 0) {
            self.max_token_count = value;
        }
        if let Some(value) = overrides.max_input_tokens.filter(|value| *value > 0) {
            self.max_input_tokens = value;
        }
        if let Some(value) = overrides.max_output_tokens.filter(|value| *value > 0) {
            self.max_output_tokens = Some(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::LanguageModelOverrides;
    use crate::{
        LanguageModel, LanguageModelId, LanguageModelName, LanguageModelProviderId,
        LanguageModelProviderName,
    };

    fn model() -> LanguageModel {
        LanguageModel {
            max_output_tokens: Some(64_000),
            ..LanguageModel::new(
                LanguageModelId::from("model".to_string()),
                LanguageModelName::from("Model".to_string()),
                LanguageModelProviderId::from("provider".to_string()),
                LanguageModelProviderName::from("Provider".to_string()),
                "provider/model",
                200_000,
            )
        }
    }

    #[test]
    fn overrides_replace_common_limits_directly() {
        let mut model = model();
        model.apply_overrides(LanguageModelOverrides {
            max_token_count: Some(100_000),
            max_input_tokens: Some(90_000),
            max_output_tokens: Some(32_000),
        });

        assert_eq!(model.max_token_count, 100_000);
        assert_eq!(model.max_input_tokens, 90_000);
        assert_eq!(model.max_output_tokens, Some(32_000));
    }

    #[test]
    fn overrides_can_exceed_provider_declared_limits() {
        let mut model = model();
        model.apply_overrides(LanguageModelOverrides {
            max_token_count: Some(400_000),
            max_input_tokens: None,
            max_output_tokens: Some(128_000),
        });

        assert_eq!(model.max_token_count, 400_000);
        assert_eq!(model.max_input_tokens, 200_000);
        assert_eq!(model.max_output_tokens, Some(128_000));
    }

    #[test]
    fn zero_and_empty_overrides_leave_the_model_unchanged() {
        let mut model = model();
        model.apply_overrides(LanguageModelOverrides {
            max_token_count: Some(0),
            max_input_tokens: None,
            max_output_tokens: Some(0),
        });

        assert_eq!(model.max_token_count, 200_000);
        assert_eq!(model.max_input_tokens, 200_000);
        assert_eq!(model.max_output_tokens, Some(64_000));
    }
}
