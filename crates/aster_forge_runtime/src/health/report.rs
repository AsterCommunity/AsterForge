//! The report model: a component's status, details and report, and the aggregate
//! [`SystemHealthReport`] with its metrics bridge.

use std::time::Duration;

use super::{duration_millis_display_value, duration_seconds, saturating_duration_millis};

/// Coarse status for a health component or an aggregate system report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HealthStatus {
    /// The component is operating normally.
    Healthy,
    /// The component works with reduced capability or a fallback.
    Degraded,
    /// The component is unavailable or failed its probe.
    Unhealthy,
}

impl HealthStatus {
    /// Returns the stable lowercase wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Degraded => "degraded",
            Self::Unhealthy => "unhealthy",
        }
    }

    /// Returns whether this status should be treated as an operational issue.
    #[must_use]
    pub const fn is_issue(self) -> bool {
        !matches!(self, Self::Healthy)
    }
}

/// Typed diagnostic value attached to a component detail.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub enum HealthComponentDetailValue {
    /// Human-facing text such as a backend, driver, region, or mode.
    Text(String),
    /// Signed integer value.
    Integer(i64),
    /// Unsigned counter or depth value.
    Unsigned(u64),
    /// Boolean flag.
    Boolean(bool),
    /// Duration value in milliseconds for latency, age, lag, or timeout diagnostics.
    DurationMillis(u64),
}

impl HealthComponentDetailValue {
    /// Returns the stable lowercase type name for product DTOs.
    #[must_use]
    pub const fn value_type(&self) -> &'static str {
        match self {
            Self::Text(_) => "text",
            Self::Integer(_) => "integer",
            Self::Unsigned(_) => "unsigned",
            Self::Boolean(_) => "boolean",
            Self::DurationMillis(_) => "duration_millis",
        }
    }

    /// Returns the text value when this detail stores text.
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(value) => Some(value),
            Self::Integer(_) | Self::Unsigned(_) | Self::Boolean(_) | Self::DurationMillis(_) => {
                None
            }
        }
    }

    /// Returns the signed integer value when this detail stores one.
    #[must_use]
    pub const fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            Self::Text(_) | Self::Unsigned(_) | Self::Boolean(_) | Self::DurationMillis(_) => None,
        }
    }

    /// Returns the unsigned integer value when this detail stores one.
    #[must_use]
    pub const fn as_unsigned(&self) -> Option<u64> {
        match self {
            Self::Unsigned(value) => Some(*value),
            Self::Text(_) | Self::Integer(_) | Self::Boolean(_) | Self::DurationMillis(_) => None,
        }
    }

    /// Returns the boolean value when this detail stores one.
    #[must_use]
    pub const fn as_boolean(&self) -> Option<bool> {
        match self {
            Self::Boolean(value) => Some(*value),
            Self::Text(_) | Self::Integer(_) | Self::Unsigned(_) | Self::DurationMillis(_) => None,
        }
    }

    /// Returns the duration value in milliseconds when this detail stores one.
    #[must_use]
    pub const fn as_duration_millis(&self) -> Option<u64> {
        match self {
            Self::DurationMillis(value) => Some(*value),
            Self::Text(_) | Self::Integer(_) | Self::Unsigned(_) | Self::Boolean(_) => None,
        }
    }

    /// Returns a stable human-facing display value.
    #[must_use]
    pub fn display_value(&self) -> String {
        match self {
            Self::Text(value) => value.clone(),
            Self::Integer(value) => value.to_string(),
            Self::Unsigned(value) => value.to_string(),
            Self::Boolean(value) => value.to_string(),
            Self::DurationMillis(value) => duration_millis_display_value(*value),
        }
    }
}

impl From<String> for HealthComponentDetailValue {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<&str> for HealthComponentDetailValue {
    fn from(value: &str) -> Self {
        Self::Text(value.to_string())
    }
}

impl From<i64> for HealthComponentDetailValue {
    fn from(value: i64) -> Self {
        Self::Integer(value)
    }
}

impl From<u64> for HealthComponentDetailValue {
    fn from(value: u64) -> Self {
        Self::Unsigned(value)
    }
}

impl From<bool> for HealthComponentDetailValue {
    fn from(value: bool) -> Self {
        Self::Boolean(value)
    }
}

impl From<Duration> for HealthComponentDetailValue {
    fn from(value: Duration) -> Self {
        Self::DurationMillis(saturating_duration_millis(value))
    }
}

/// Structured diagnostic detail attached to a component report.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct HealthComponentDetail {
    /// Stable detail key.
    pub key: String,
    /// Typed detail value.
    pub value: HealthComponentDetailValue,
}

impl HealthComponentDetail {
    /// Builds a typed component detail.
    pub fn new(key: impl Into<String>, value: impl Into<HealthComponentDetailValue>) -> Self {
        Self {
            key: key.into(),
            value: value.into(),
        }
    }
}

/// Health status for one named component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthComponentReport {
    /// Stable component name, such as `database`, `cache`, or `storage`.
    pub name: &'static str,
    /// Component status.
    pub status: HealthStatus,
    /// Human-facing diagnostic message.
    pub message: String,
    /// Duration spent running this component check.
    pub duration: Option<Duration>,
    /// Optional structured diagnostics.
    pub details: Vec<HealthComponentDetail>,
}

impl HealthComponentReport {
    /// Builds a healthy component report.
    pub fn healthy(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            name,
            status: HealthStatus::Healthy,
            message: message.into(),
            duration: None,
            details: Vec::new(),
        }
    }

    /// Builds a degraded component report.
    pub fn degraded(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            name,
            status: HealthStatus::Degraded,
            message: message.into(),
            duration: None,
            details: Vec::new(),
        }
    }

    /// Builds an unhealthy component report.
    pub fn unhealthy(name: &'static str, message: impl Into<String>) -> Self {
        Self {
            name,
            status: HealthStatus::Unhealthy,
            message: message.into(),
            duration: None,
            details: Vec::new(),
        }
    }

    /// Returns this report with runtime duration attached.
    #[must_use]
    pub fn with_duration(mut self, duration: Duration) -> Self {
        self.duration = Some(duration);
        self
    }

    /// Returns this report with a structured diagnostic detail appended.
    #[must_use]
    pub fn with_detail(
        mut self,
        key: impl Into<String>,
        value: impl Into<HealthComponentDetailValue>,
    ) -> Self {
        self.details.push(HealthComponentDetail::new(key, value));
        self
    }

    /// Returns the first structured detail value for `key`.
    #[must_use]
    pub fn detail(&self, key: &str) -> Option<&HealthComponentDetailValue> {
        self.details
            .iter()
            .find(|detail| detail.key == key)
            .map(|detail| &detail.value)
    }

    /// Returns component duration in seconds, if present.
    pub fn duration_seconds(&self) -> Option<f64> {
        self.duration.map(duration_seconds)
    }
}

/// Product-side bridge for recording health reports into a metrics backend.
///
/// Forge does not depend on a concrete metrics exporter here. Product crates
/// implement this trait for their own recorder or a small adapter, then call
/// [`SystemHealthReport::record_metrics`] after a health run.
pub trait HealthMetricsRecorder {
    /// Records the aggregate health result for `scope`.
    fn record_health_report(
        &self,
        scope: &'static str,
        status: HealthStatus,
        duration_seconds: f64,
    );

    /// Records one component result for `scope`.
    fn record_health_component(
        &self,
        scope: &'static str,
        component: &HealthComponentReport,
        duration_seconds: f64,
    );
}

/// Aggregate health report for a service instance.
///
/// The report types describe component health and aggregate status.
/// Product crates decide which components to probe and how to map the report
/// into HTTP responses, task results, metrics, or admin UI payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemHealthReport {
    /// Component reports included in this health check run.
    pub components: Vec<HealthComponentReport>,
    /// Total duration of the aggregate health run.
    pub duration: Option<Duration>,
}

impl SystemHealthReport {
    /// Returns a report from component entries.
    #[must_use]
    pub fn new(components: Vec<HealthComponentReport>) -> Self {
        Self {
            components,
            duration: None,
        }
    }

    /// Returns a report from component entries and aggregate duration.
    #[must_use]
    pub fn with_duration(components: Vec<HealthComponentReport>, duration: Duration) -> Self {
        Self {
            components,
            duration: Some(duration),
        }
    }

    /// Returns aggregate duration in seconds, if present.
    pub fn duration_seconds(&self) -> Option<f64> {
        self.duration.map(duration_seconds)
    }

    /// Records this report through a product-provided metrics bridge.
    pub fn record_metrics<R>(&self, scope: &'static str, recorder: &R)
    where
        R: HealthMetricsRecorder + ?Sized,
    {
        recorder.record_health_report(
            scope,
            self.status(),
            self.duration_seconds().unwrap_or_default(),
        );

        for component in &self.components {
            recorder.record_health_component(
                scope,
                component,
                component.duration_seconds().unwrap_or_default(),
            );
        }
    }

    /// Returns whether any component is degraded or unhealthy.
    #[must_use]
    pub fn has_issues(&self) -> bool {
        self.components
            .iter()
            .any(|component| component.status.is_issue())
    }

    /// Returns the worst status across all components.
    ///
    /// `Unhealthy` dominates `Degraded`, and an empty report is considered
    /// healthy because no product probe reported an issue.
    #[must_use]
    pub fn status(&self) -> HealthStatus {
        if self
            .components
            .iter()
            .any(|component| matches!(component.status, HealthStatus::Unhealthy))
        {
            HealthStatus::Unhealthy
        } else if self
            .components
            .iter()
            .any(|component| matches!(component.status, HealthStatus::Degraded))
        {
            HealthStatus::Degraded
        } else {
            HealthStatus::Healthy
        }
    }

    /// Returns a compact operator-facing summary.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.components.is_empty() {
            return "system health check did not run any components".to_string();
        }

        self.components
            .iter()
            .map(|component| format!("{} {}", component.name, component.status.as_str()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Returns component status and diagnostic messages for every component.
    #[must_use]
    pub fn details(&self) -> String {
        self.components
            .iter()
            .map(|component| {
                format!(
                    "{}={}: {}",
                    component.name,
                    component.status.as_str(),
                    component.message
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Returns a compact summary of only degraded or unhealthy components.
    ///
    /// When no component reports an issue, this falls back to [`Self::summary`].
    #[must_use]
    pub fn issue_summary(&self) -> String {
        let summary = self
            .components
            .iter()
            .filter(|component| component.status.is_issue())
            .map(|component| format!("{} {}", component.name, component.status.as_str()))
            .collect::<Vec<_>>()
            .join(", ");

        if summary.is_empty() {
            self.summary()
        } else {
            summary
        }
    }

    /// Returns diagnostic details for only degraded or unhealthy components.
    ///
    /// When no component reports an issue, this falls back to [`Self::details`].
    #[must_use]
    pub fn issue_details(&self) -> String {
        let details = self
            .components
            .iter()
            .filter(|component| component.status.is_issue())
            .map(|component| {
                format!(
                    "{}={}: {}",
                    component.name,
                    component.status.as_str(),
                    component.message
                )
            })
            .collect::<Vec<_>>()
            .join("; ");

        if details.is_empty() {
            self.details()
        } else {
            details
        }
    }
}
