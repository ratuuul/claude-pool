use serde::Serialize;

/// Default chat model for the pool. Haiku 5.5 is the current free-plan
/// default and the fastest option, which keeps account limits lasting longer.
pub const DEFAULT_MODEL: &str = "claude-haiku-5-5";
/// The web client marks Medium as "Recommended" for every free model.
pub const DEFAULT_EFFORT: &str = "medium";

/// Effort levels exposed by Claude Pool. The web selector also has Extra and
/// Max, but those consume limits much faster and are intentionally omitted.
pub const EFFORTS: [&str; 3] = ["low", "medium", "high"];

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSpec {
    pub id: &'static str,
    /// Display name (same wording as the claude.ai picker).
    pub name: &'static str,
    pub short_name: &'static str,
    pub description: &'static str,
    /// Context window reported by claude.ai, in tokens.
    pub context: u32,
    /// `free` or `pro`.
    pub tier: &'static str,
    /// Older model kept for compatibility. It is not in the current picker,
    /// but claude.ai still accepts it.
    pub legacy: bool,
    pub default_effort: &'static str,
    pub recommended_effort: &'static str,
}

/// Curated from the authenticated `model_selector_config` served to a free
/// claude.ai account (December 2026). Keeping it in one place means the UI and
/// the transport validate against the same ids.
const CATALOG: &[ModelSpec] = &[
    ModelSpec {
        id: "claude-haiku-5-5",
        name: "Haiku 5.5",
        short_name: "Haiku",
        description: "Fastest for quick answers",
        context: 950_000,
        tier: "free",
        legacy: false,
        default_effort: "medium",
        recommended_effort: "medium",
    },
    ModelSpec {
        id: "claude-sonnet-5-5",
        name: "Sonnet 5.5",
        short_name: "Sonnet",
        description: "Most efficient for simpler tasks",
        context: 950_000,
        tier: "free",
        legacy: false,
        default_effort: "medium",
        recommended_effort: "medium",
    },
    ModelSpec {
        id: "claude-sonnet-5",
        name: "Sonnet 5",
        short_name: "Sonnet",
        description: "Balanced for everyday work",
        context: 950_000,
        tier: "free",
        legacy: false,
        default_effort: "medium",
        recommended_effort: "medium",
    },
    ModelSpec {
        id: "claude-haiku-4-5",
        name: "Haiku 4.5",
        short_name: "Haiku",
        description: "Legacy fast model, still accepted",
        context: 200_000,
        tier: "free",
        legacy: true,
        default_effort: "medium",
        recommended_effort: "medium",
    },
    ModelSpec {
        id: "claude-opus-5-5",
        name: "Opus 5.5",
        short_name: "Opus",
        description: "For complex work and everyday tasks",
        context: 950_000,
        tier: "pro",
        legacy: false,
        default_effort: "medium",
        recommended_effort: "medium",
    },
    ModelSpec {
        id: "claude-fable-5-2",
        name: "Fable 5.2",
        short_name: "Fable",
        description: "For your toughest challenges",
        context: 950_000,
        tier: "pro",
        legacy: false,
        default_effort: "medium",
        recommended_effort: "medium",
    },
];

pub fn catalog() -> &'static [ModelSpec] {
    CATALOG
}

/// Models the app may actually send: free-plan only. Pro entries are listed in
/// the picker so the upgrade path is visible, but the pool rotates free
/// accounts, so they are not selectable.
pub fn is_selectable(id: &str) -> bool {
    CATALOG
        .iter()
        .any(|model| model.id == id && model.tier == "free")
}

pub fn find(id: &str) -> Option<&'static ModelSpec> {
    CATALOG.iter().find(|model| model.id == id)
}

/// Clamp an effort value to one the pool supports. Unknown values use the
/// web client's recommended default instead of breaking startup.
pub fn normalize_effort(effort: &str) -> &'static str {
    EFFORTS
        .iter()
        .copied()
        .find(|known| *known == effort)
        .unwrap_or(DEFAULT_EFFORT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_ids_are_unique_and_default_is_known() {
        let mut ids = std::collections::HashSet::new();
        for model in catalog() {
            assert!(ids.insert(model.id), "duplicate model id {}", model.id);
        }
        assert!(is_selectable(DEFAULT_MODEL));
        assert!(is_selectable("claude-haiku-4-5"));
        assert!(!is_selectable("claude-opus-5-5"));
        assert!(!is_selectable("claude-nope"));
    }

    #[test]
    fn effort_is_clamped_to_supported_values() {
        assert_eq!(normalize_effort("low"), "low");
        assert_eq!(normalize_effort("high"), "high");
        assert_eq!(normalize_effort("max"), DEFAULT_EFFORT);
        assert_eq!(normalize_effort(""), DEFAULT_EFFORT);
    }
}
