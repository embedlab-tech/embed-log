//! Instrument settings and the single policy check. Contract, section 1.

use serde::{Deserialize, Serialize};

pub const VOLTAGE_MV_MIN: u32 = 800;
pub const VOLTAGE_MV_MAX: u32 = 5000;
pub const INTERVAL_NS_MIN: u64 = 1_000_000;
pub const INTERVAL_NS_MAX: u64 = 1_000_000_000;
pub const RECENT_NS_MIN: u64 = 0;
pub const RECENT_NS_MAX: u64 = 300_000_000_000;
pub const MAX_CAPTURE_NS: u64 = 300_000_000_000;
pub const DEFAULT_INTERVAL_NS: u64 = 1_000_000;
pub const DEFAULT_RECENT_NS: u64 = 60_000_000_000;
pub const DEFAULT_MAX_SESSION_SIZE: u64 = 500_000_000;

/// `mode:` of an instrument source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum InstrumentMode {
    #[default]
    Source,
    Ampere,
}

impl InstrumentMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Source => "source",
            Self::Ampere => "ampere",
        }
    }
}

/// `on_exit:` of an instrument source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum OnExit {
    #[default]
    Off,
    Keep,
}

impl OnExit {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Keep => "keep",
        }
    }
}

/// The only accepted value of `policy.output`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PolicyOutput {
    Allow,
}

/// `policy.voltage_mv`: both ends are required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VoltagePolicy {
    pub min: u32,
    pub max: u32,
}

/// `policy.capture`: the longest capture or save allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapturePolicy {
    #[serde(
        rename = "max_duration",
        serialize_with = "serialize_duration_ns",
        deserialize_with = "deserialize_duration_ns"
    )]
    pub max_duration_ns: u64,
}

/// `policy:` of an instrument source. An omitted control is denied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct InstrumentPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<PolicyOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voltage_mv: Option<VoltagePolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CapturePolicy>,
}

/// `record:` of an instrument source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordConfig {
    #[serde(
        rename = "interval",
        default = "default_interval_ns",
        serialize_with = "serialize_duration_ns",
        deserialize_with = "deserialize_duration_ns"
    )]
    pub interval_ns: u64,
    #[serde(
        rename = "recent",
        default = "default_recent_ns",
        serialize_with = "serialize_duration_ns",
        deserialize_with = "deserialize_duration_ns"
    )]
    pub recent_ns: u64,
    #[serde(
        rename = "max_session_size",
        default = "default_max_session_size",
        serialize_with = "serialize_size_bytes",
        deserialize_with = "deserialize_size_bytes"
    )]
    pub max_session_size_bytes: u64,
}

fn default_interval_ns() -> u64 {
    DEFAULT_INTERVAL_NS
}

fn default_recent_ns() -> u64 {
    DEFAULT_RECENT_NS
}

fn default_max_session_size() -> u64 {
    DEFAULT_MAX_SESSION_SIZE
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self {
            interval_ns: DEFAULT_INTERVAL_NS,
            recent_ns: DEFAULT_RECENT_NS,
            max_session_size_bytes: DEFAULT_MAX_SESSION_SIZE,
        }
    }
}

/// A value asked of a control (milliseconds for capture/save).
#[derive(Debug, Clone, PartialEq)]
pub enum PolicyValue {
    Output(bool),
    VoltageMv(u32),
    DurationMs(u64),
}

impl PolicyValue {
    fn as_json(&self) -> serde_json::Value {
        match self {
            Self::Output(value) => serde_json::json!(value),
            Self::VoltageMv(value) => serde_json::json!(value),
            Self::DurationMs(value) => serde_json::json!(value),
        }
    }
}

/// The broken policy rule and the values needed to correct a request.
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyRule {
    pub rule: String,
    pub value: serde_json::Value,
    pub min: Option<serde_json::Value>,
    pub max: Option<serde_json::Value>,
    pub message: String,
}

/// Result of the policy check.
#[derive(Debug, Clone, PartialEq)]
pub enum PolicyCheck {
    Allowed,
    Broken(PolicyRule),
}

/// The only policy check. A control that is not configured is denied.
/// `voltage`/`voltage_mv` checks millivolts, `capture`/`save` checks a
/// duration in milliseconds, and `output` checks a switch value.
pub fn check_policy(
    policy: Option<&InstrumentPolicy>,
    control: &str,
    value: PolicyValue,
) -> PolicyCheck {
    let rule = match control {
        "voltage" | "voltage_mv" => "voltage_mv",
        "capture" | "save" => "capture",
        "output" => "output",
        other => other,
    };

    match rule {
        "output" => {
            let PolicyValue::Output(requested) = value else {
                return broken(
                    rule,
                    &value,
                    None,
                    None,
                    "policy output expects a switch value".to_string(),
                );
            };
            if policy.and_then(|policy| policy.output).is_some() {
                PolicyCheck::Allowed
            } else {
                broken(
                    rule,
                    &value,
                    None,
                    None,
                    format!("policy does not allow output (requested {requested})"),
                )
            }
        }
        "voltage_mv" => {
            let PolicyValue::VoltageMv(requested) = value else {
                return broken(
                    rule,
                    &value,
                    None,
                    None,
                    "policy voltage_mv expects millivolts".to_string(),
                );
            };
            match policy.and_then(|policy| policy.voltage_mv.as_ref()) {
                Some(range) if range.min <= requested && requested <= range.max => {
                    PolicyCheck::Allowed
                }
                Some(range) => broken(
                    rule,
                    &value,
                    Some(serde_json::json!(range.min)),
                    Some(serde_json::json!(range.max)),
                    format!(
                        "policy voltage_mv allows {} to {} mV (requested {} mV)",
                        range.min, range.max, requested
                    ),
                ),
                None => broken(
                    rule,
                    &value,
                    None,
                    None,
                    format!("policy does not allow voltage_mv (requested {requested} mV)"),
                ),
            }
        }
        "capture" => {
            let PolicyValue::DurationMs(requested_ms) = value else {
                return broken(
                    rule,
                    &value,
                    None,
                    None,
                    "policy capture expects a duration".to_string(),
                );
            };
            match policy.and_then(|policy| policy.capture.as_ref()) {
                Some(capture)
                    if requested_ms.saturating_mul(1_000_000) <= capture.max_duration_ns =>
                {
                    PolicyCheck::Allowed
                }
                Some(capture) => broken(
                    rule,
                    &value,
                    None,
                    Some(duration_ms_json(capture.max_duration_ns)),
                    format!(
                        "policy capture max_duration is {} (requested {})",
                        format_duration_ns(capture.max_duration_ns),
                        format_duration_ns(requested_ms.saturating_mul(1_000_000))
                    ),
                ),
                None => broken(
                    rule,
                    &value,
                    None,
                    None,
                    "policy does not allow capture or save".to_string(),
                ),
            }
        }
        other => broken(
            rule,
            &value,
            None,
            None,
            format!("policy has no control {other:?}"),
        ),
    }
}

fn broken(
    rule: &str,
    value: &PolicyValue,
    min: Option<serde_json::Value>,
    max: Option<serde_json::Value>,
    message: String,
) -> PolicyCheck {
    PolicyCheck::Broken(PolicyRule {
        rule: rule.to_string(),
        value: value.as_json(),
        min,
        max,
        message,
    })
}

fn duration_ms_json(ns: u64) -> serde_json::Value {
    if ns % 1_000_000 == 0 {
        serde_json::json!(ns / 1_000_000)
    } else {
        serde_json::json!(ns as f64 / 1_000_000.0)
    }
}

/// Parse a config duration: a non-negative number with `ms`, `s` or `min`.
pub fn parse_duration_ns(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, factor) = if let Some(number) = text.strip_suffix("ms") {
        (number, 1_000_000.0)
    } else if let Some(number) = text.strip_suffix("min") {
        (number, 60_000_000_000.0)
    } else {
        (text.strip_suffix("s")?, 1_000_000_000.0)
    };
    let number = number.trim();
    if number.is_empty() {
        return None;
    }
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let ns = (value * factor).round();
    if ns > u64::MAX as f64 {
        return None;
    }
    Some(ns as u64)
}

/// Canonical config spelling of a duration.
pub fn format_duration_ns(ns: u64) -> String {
    if ns == 0 {
        "0s".to_string()
    } else if ns >= 1_000_000_000 && ns % 1_000_000_000 == 0 {
        format!("{}s", ns / 1_000_000_000)
    } else if ns % 1_000_000 == 0 {
        format!("{}ms", ns / 1_000_000)
    } else {
        format!("{}ms", ns as f64 / 1_000_000.0)
    }
}

/// Parse a config size: a non-negative number with `MB` or `GB` (powers of 1000).
pub fn parse_size_bytes(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, factor) = if let Some(number) = text.strip_suffix("GB") {
        (number, 1_000_000_000.0)
    } else {
        (text.strip_suffix("MB")?, 1_000_000.0)
    };
    let number = number.trim();
    if number.is_empty() {
        return None;
    }
    let value: f64 = number.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let bytes = (value * factor).round();
    if bytes > u64::MAX as f64 {
        return None;
    }
    Some(bytes as u64)
}

/// Canonical config spelling of a size.
pub fn format_size_bytes(bytes: u64) -> String {
    if bytes % 1_000_000_000 == 0 {
        format!("{}GB", bytes / 1_000_000_000)
    } else if bytes % 1_000_000 == 0 {
        format!("{}MB", bytes / 1_000_000)
    } else {
        format!("{}MB", bytes as f64 / 1_000_000.0)
    }
}

fn serialize_duration_ns<S: serde::Serializer>(ns: &u64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_duration_ns(*ns))
}

fn deserialize_duration_ns<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_duration_ns(&text)
        .ok_or_else(|| serde::de::Error::custom(format!("invalid duration {text:?}")))
}

fn serialize_size_bytes<S: serde::Serializer>(
    bytes: &u64,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format_size_bytes(*bytes))
}

fn deserialize_size_bytes<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<u64, D::Error> {
    let text = String::deserialize(deserializer)?;
    parse_size_bytes(&text)
        .ok_or_else(|| serde::de::Error::custom(format!("invalid size {text:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_and_size_units_use_ms_s_min_and_powers_of_1000() {
        assert_eq!(parse_duration_ns("1ms"), Some(1_000_000));
        assert_eq!(parse_duration_ns("2.5s"), Some(2_500_000_000));
        assert_eq!(parse_duration_ns("1min"), Some(60_000_000_000));
        assert_eq!(parse_duration_ns("10"), None);
        assert_eq!(parse_size_bytes("500MB"), Some(500_000_000));
        assert_eq!(parse_size_bytes("1GB"), Some(1_000_000_000));
        assert_eq!(parse_size_bytes("1MiB"), None);
    }

    #[test]
    fn policy_check_allows_and_names_the_broken_rule() {
        let policy = InstrumentPolicy {
            output: Some(PolicyOutput::Allow),
            voltage_mv: Some(VoltagePolicy {
                min: 1800,
                max: 5000,
            }),
            capture: Some(CapturePolicy {
                max_duration_ns: 10_000_000_000,
            }),
        };
        assert_eq!(
            check_policy(Some(&policy), "output", PolicyValue::Output(true)),
            PolicyCheck::Allowed
        );
        assert_eq!(
            check_policy(Some(&policy), "voltage", PolicyValue::VoltageMv(3000)),
            PolicyCheck::Allowed
        );
        assert_eq!(
            check_policy(Some(&policy), "voltage", PolicyValue::VoltageMv(1800)),
            PolicyCheck::Allowed
        );
        assert_eq!(
            check_policy(Some(&policy), "voltage", PolicyValue::VoltageMv(5000)),
            PolicyCheck::Allowed
        );
        assert_eq!(
            check_policy(Some(&policy), "capture", PolicyValue::DurationMs(5000)),
            PolicyCheck::Allowed
        );
        assert_eq!(
            check_policy(Some(&policy), "save", PolicyValue::DurationMs(10000)),
            PolicyCheck::Allowed
        );
        let PolicyCheck::Broken(rule) =
            check_policy(Some(&policy), "voltage", PolicyValue::VoltageMv(1500))
        else {
            panic!("expected refusal");
        };
        assert_eq!(rule.rule, "voltage_mv");
        assert_eq!(rule.min, Some(serde_json::json!(1800)));
        assert_eq!(rule.max, Some(serde_json::json!(5000)));
        assert!(rule.message.contains("1800") && rule.message.contains("5000"));
        let PolicyCheck::Broken(rule) =
            check_policy(Some(&policy), "capture", PolicyValue::DurationMs(10001))
        else {
            panic!("expected refusal");
        };
        assert_eq!(rule.rule, "capture");
        assert_eq!(rule.max, Some(serde_json::json!(10000)));
        assert!(rule.message.contains("10s"));
        assert_eq!(
            check_policy(None, "output", PolicyValue::Output(true)),
            PolicyCheck::Broken(PolicyRule {
                rule: "output".to_string(),
                value: serde_json::json!(true),
                min: None,
                max: None,
                message: "policy does not allow output (requested true)".to_string(),
            })
        );
    }
}
