//! Durable eviction operation identities, intents, and recoverable eviction records.

use std::fmt;

use super::{ContentCacheKey, ContentEvictionPlan, ContentEvictionTarget};
use crate::{CloudFilesCoreError, Result, SessionGeneration};

/// Stable identity of one durable eviction operation.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ContentEvictionOperationId(String);

impl ContentEvictionOperationId {
    /// Creates a non-empty opaque eviction operation identity.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn new(value: impl Into<String>) -> Result<Self> {
        let value = value.into();
        if value.is_empty() {
            return Err(CloudFilesCoreError::empty("content eviction operation id"));
        }
        Ok(Self(value))
    }

    /// Returns the opaque operation identity.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ContentEvictionOperationId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ContentEvictionOperationId")
            .field("byte_len", &self.0.len())
            .finish()
    }
}

/// Durable eviction intent captured before any physical cache or platform effect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentEvictionIntent {
    operation_id: ContentEvictionOperationId,
    cache_key: ContentCacheKey,
    target: ContentEvictionTarget,
    session_generation: SessionGeneration,
}

impl ContentEvictionIntent {
    /// Creates a product-neutral eviction intent.
    #[must_use]
    pub const fn new(
        operation_id: ContentEvictionOperationId,
        cache_key: ContentCacheKey,
        target: ContentEvictionTarget,
        session_generation: SessionGeneration,
    ) -> Self {
        Self {
            operation_id,
            cache_key,
            target,
            session_generation,
        }
    }

    /// Returns the durable operation identity.
    #[must_use]
    pub const fn operation_id(&self) -> &ContentEvictionOperationId {
        &self.operation_id
    }

    /// Returns the revision-bound content key.
    #[must_use]
    pub const fn cache_key(&self) -> &ContentCacheKey {
        &self.cache_key
    }

    /// Returns the selected physical eviction target.
    #[must_use]
    pub const fn target(&self) -> ContentEvictionTarget {
        self.target
    }

    /// Returns the platform session generation that created the intent.
    #[must_use]
    pub const fn session_generation(&self) -> SessionGeneration {
        self.session_generation
    }
}

/// One idempotent physical effect observed during eviction recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentEvictionPhysicalEffect {
    /// Provider-owned backing bytes are absent.
    ProviderCacheRemoved,
    /// Platform-owned materialized bytes are absent.
    PlatformMaterializationEvicted,
    /// Native/kernel content caches were invalidated after provider removal.
    PlatformContentInvalidated,
}

/// Durable eviction journal state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentEvictionState {
    /// Intent and required physical plan are durable.
    IntentPersisted,
    /// Every required physical effect has been observed and recorded.
    PhysicalEffectsApplied,
    /// Content metadata reflects the physical result.
    MetadataReconciled,
    /// The operation is terminal and the entry reservation is released.
    Completed,
}

/// Result of an idempotent eviction record transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentEvictionRecordTransition {
    /// Durable state changed.
    Applied,
    /// Equivalent state was already durable.
    AlreadyApplied,
}

/// Recoverable durable eviction record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentEvictionRecord {
    intent: ContentEvictionIntent,
    plan: ContentEvictionPlan,
    pub(super) state: ContentEvictionState,
    provider_cache_removed: bool,
    platform_materialization_evicted: bool,
    platform_content_invalidated: bool,
}

impl ContentEvictionRecord {
    /// Creates the first recoverable state after the entry reservation is durable.
    #[must_use]
    pub const fn persist(intent: ContentEvictionIntent, plan: ContentEvictionPlan) -> Self {
        Self {
            intent,
            plan,
            state: ContentEvictionState::IntentPersisted,
            provider_cache_removed: false,
            platform_materialization_evicted: false,
            platform_content_invalidated: false,
        }
    }

    /// Returns the immutable eviction intent.
    #[must_use]
    pub const fn intent(&self) -> &ContentEvictionIntent {
        &self.intent
    }

    /// Returns the required physical effect plan.
    #[must_use]
    pub const fn plan(&self) -> ContentEvictionPlan {
        self.plan
    }

    /// Returns the current durable state.
    #[must_use]
    pub const fn state(&self) -> ContentEvictionState {
        self.state
    }

    /// Returns whether one required physical effect has been observed.
    #[must_use]
    pub const fn has_observed_effect(&self, effect: ContentEvictionPhysicalEffect) -> bool {
        match effect {
            ContentEvictionPhysicalEffect::ProviderCacheRemoved => self.provider_cache_removed,
            ContentEvictionPhysicalEffect::PlatformMaterializationEvicted => {
                self.platform_materialization_evicted
            }
            ContentEvictionPhysicalEffect::PlatformContentInvalidated => {
                self.platform_content_invalidated
            }
        }
    }

    /// Records one idempotent physical effect and advances when the complete plan is observed.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn record_physical_effect(
        &mut self,
        effect: ContentEvictionPhysicalEffect,
    ) -> Result<ContentEvictionRecordTransition> {
        let required = match effect {
            ContentEvictionPhysicalEffect::ProviderCacheRemoved => self.plan.remove_provider_cache,
            ContentEvictionPhysicalEffect::PlatformMaterializationEvicted => {
                self.plan.evict_platform_materialization
            }
            ContentEvictionPhysicalEffect::PlatformContentInvalidated => {
                self.plan.invalidate_platform_content
            }
        };
        if !required {
            return Err(CloudFilesCoreError::invalid_content_eviction(
                "physical effect is not required by the eviction plan",
            ));
        }
        let observed = match effect {
            ContentEvictionPhysicalEffect::ProviderCacheRemoved => &mut self.provider_cache_removed,
            ContentEvictionPhysicalEffect::PlatformMaterializationEvicted => {
                &mut self.platform_materialization_evicted
            }
            ContentEvictionPhysicalEffect::PlatformContentInvalidated => {
                &mut self.platform_content_invalidated
            }
        };
        if *observed {
            return Ok(ContentEvictionRecordTransition::AlreadyApplied);
        }
        if !matches!(
            self.state,
            ContentEvictionState::IntentPersisted | ContentEvictionState::PhysicalEffectsApplied
        ) {
            return Err(CloudFilesCoreError::invalid_content_eviction(
                "physical effect must precede metadata reconciliation",
            ));
        }
        *observed = true;
        if self.all_required_effects_observed() {
            self.state = ContentEvictionState::PhysicalEffectsApplied;
        }
        Ok(ContentEvictionRecordTransition::Applied)
    }

    /// Marks content metadata reconciled after all physical effects are durable or observable.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn mark_metadata_reconciled(&mut self) -> Result<ContentEvictionRecordTransition> {
        match self.state {
            ContentEvictionState::PhysicalEffectsApplied => {
                self.state = ContentEvictionState::MetadataReconciled;
                Ok(ContentEvictionRecordTransition::Applied)
            }
            ContentEvictionState::MetadataReconciled | ContentEvictionState::Completed => {
                Ok(ContentEvictionRecordTransition::AlreadyApplied)
            }
            ContentEvictionState::IntentPersisted => {
                Err(CloudFilesCoreError::invalid_content_eviction(
                    "metadata reconciliation requires all physical effects",
                ))
            }
        }
    }

    /// Marks the eviction terminal after metadata reconciliation.
    /// # Errors
    ///
    /// Returns an error when validation fails or an underlying backend, store, or platform
    /// operation fails.
    pub fn complete(&mut self) -> Result<ContentEvictionRecordTransition> {
        match self.state {
            ContentEvictionState::MetadataReconciled => {
                self.state = ContentEvictionState::Completed;
                Ok(ContentEvictionRecordTransition::Applied)
            }
            ContentEvictionState::Completed => Ok(ContentEvictionRecordTransition::AlreadyApplied),
            ContentEvictionState::IntentPersisted
            | ContentEvictionState::PhysicalEffectsApplied => {
                Err(CloudFilesCoreError::invalid_content_eviction(
                    "eviction completion requires metadata reconciliation",
                ))
            }
        }
    }

    const fn all_required_effects_observed(&self) -> bool {
        (!self.plan.remove_provider_cache || self.provider_cache_removed)
            && (!self.plan.evict_platform_materialization || self.platform_materialization_evicted)
            && (!self.plan.invalidate_platform_content || self.platform_content_invalidated)
    }
}
