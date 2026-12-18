use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use std::time::SystemTime;

pub fn iso(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

pub fn now() -> String {
    iso(SystemTime::now().into())
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Stale,
    AuthExpired,
    Unavailable,
    Error,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Stale => "stale",
            Self::AuthExpired => "auth_expired",
            Self::Unavailable => "unavailable",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SourceKind {
    Live,
    LocalCache,
    Cli,
    Mock,
}

#[derive(Clone, Copy, Serialize)]
pub struct Source {
    pub kind: SourceKind,
    pub detail: &'static str,
}

impl Source {
    pub const fn new(kind: SourceKind, detail: &'static str) -> Self {
        Self { kind, detail }
    }

    pub fn marked(self, simulated: bool) -> Self {
        if simulated {
            Self::new(SourceKind::Mock, self.detail)
        } else {
            self
        }
    }

    pub fn simulated(&self) -> bool {
        matches!(self.kind, SourceKind::Mock)
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Session,
    Weekly,
    Monthly,
    Other,
}

impl Kind {
    pub fn for_minutes(minutes: Option<u64>) -> Self {
        match minutes {
            Some(43200..) => Self::Monthly,
            Some(10080..) => Self::Weekly,
            Some(1..) => Self::Session,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Session => "Session",
            Self::Weekly => "Weekly",
            Self::Monthly => "Monthly",
            Self::Other => "Limit",
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Window {
    pub id: String,
    pub kind: Kind,
    pub label: String,
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub resets_at: Option<String>,
    pub window_minutes: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_usd: Option<f64>,
}

impl Window {
    pub fn new(
        id: impl Into<String>,
        kind: Kind,
        label: impl Into<String>,
        used: f64,
        resets_at: Option<String>,
        window_minutes: Option<u64>,
    ) -> Self {
        let used_percent = used.clamp(0.0, 100.0);
        Self {
            id: id.into(),
            kind,
            label: label.into(),
            used_percent,
            remaining_percent: 100.0 - used_percent,
            resets_at,
            window_minutes,
            models: Vec::new(),
            used_usd: None,
            limit_usd: None,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
pub struct Problem {
    pub code: &'static str,
    pub message: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub provider: &'static str,
    pub status: Status,
    pub plan: Option<String>,
    pub checked_at: Option<String>,
    pub source: Source,
    pub simulated: bool,
    pub windows: Vec<Window>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Problem>,
}
