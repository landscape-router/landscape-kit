use std::cmp::Ordering;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Pass,
    Warning,
    Error,
    Unknown,
}

impl PartialOrd for Status {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Status {
    fn cmp(&self, other: &Self) -> Ordering {
        self.severity().cmp(&other.severity())
    }
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warning => "WARN",
            Self::Error => "ERROR",
            Self::Unknown => "UNKNOWN",
        }
    }

    fn severity(self) -> u8 {
        match self {
            Self::Pass => 0,
            Self::Warning => 1,
            Self::Unknown => 2,
            Self::Error => 3,
        }
    }
}

/// Host service owning a detected port listener that network takeover may stop
/// on a matching service-manager backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortListenerService {
    SystemdResolved,
}

/// Ownership classification of a detected port listener.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortListenerKind {
    /// lkit-managed Landscape instance matching the recorded binary digest,
    /// install path, and arguments.
    Managed,
    /// lkit-managed Landscape instance whose running binary digest drifted from
    /// the recorded install state.
    ManagedDigestDrift,
    /// Suspected Landscape instance not managed by this lkit installation.
    ExternalInstance,
    /// Known host service whose lifecycle is tied to a specific init backend.
    HostService(PortListenerService),
    /// Any other identified process.
    Foreign,
    /// Listener owner could not be read or exited before inspection.
    Unreadable,
}

/// Structured listener inspection metadata attached to port checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortInspection {
    /// True only when all required `/proc/net` tables were readable.
    pub complete: bool,
    pub listeners: Vec<PortListenerKind>,
}

#[derive(Debug, Clone)]
pub struct CheckResult {
    pub id: &'static str,
    pub title: String,
    pub status: Status,
    pub value: String,
    pub reason: String,
    pub suggestion: String,
    pub details: Vec<String>,
    pub port_inspection: Option<PortInspection>,
    /// Structured active state attached to host-service checks when known.
    pub service_active: Option<bool>,
}

impl CheckResult {
    pub fn new(id: &'static str, title: impl Into<String>) -> Self {
        Self {
            id,
            title: title.into(),
            status: Status::Pass,
            value: String::new(),
            reason: String::new(),
            suggestion: String::new(),
            details: Vec::new(),
            port_inspection: None,
            service_active: None,
        }
    }

    pub fn set(
        mut self,
        status: Status,
        value: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        self.status = status;
        self.value = value.into();
        self.reason = reason.into();
        self
    }

    pub fn suggestion(mut self, suggestion: impl Into<String>) -> Self {
        self.suggestion = suggestion.into();
        self
    }

    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.details.push(detail.into());
        self
    }

    pub fn port_inspection(mut self, inspection: PortInspection) -> Self {
        self.port_inspection = Some(inspection);
        self
    }

    pub fn service_active(mut self, active: bool) -> Self {
        self.service_active = Some(active);
        self
    }
}

#[derive(Debug, Clone)]
pub struct CheckGroup {
    pub title: String,
    pub results: Vec<CheckResult>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct StatusCounts {
    pub pass: usize,
    pub warning: usize,
    pub error: usize,
    pub unknown: usize,
}

pub fn aggregate_status(statuses: impl IntoIterator<Item = Status>) -> Status {
    statuses.into_iter().max().unwrap_or(Status::Pass)
}

#[derive(Debug, Clone)]
pub struct CheckReport {
    pub groups: Vec<CheckGroup>,
    pub summary: Status,
    pub counts: StatusCounts,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_priority_is_error_over_unknown_over_warning_over_pass() {
        assert!(Status::Error > Status::Unknown);
        assert!(Status::Unknown > Status::Warning);
        assert!(Status::Warning > Status::Pass);
    }

    #[test]
    fn aggregate_picks_most_severe_status() {
        assert_eq!(
            aggregate_status([Status::Pass, Status::Warning, Status::Error]),
            Status::Error
        );
        assert_eq!(
            aggregate_status([Status::Pass, Status::Warning, Status::Unknown]),
            Status::Unknown
        );
        assert_eq!(
            aggregate_status([Status::Pass, Status::Warning]),
            Status::Warning
        );
        assert_eq!(aggregate_status([]), Status::Pass);
    }
}
