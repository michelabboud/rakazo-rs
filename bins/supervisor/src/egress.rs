//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/egress.ts
//! (`computerEgressReport` wording; `ensureComputerEgress` deferred)
//!
//! Divergence (per assignment): TS serves this report as text/plain; the
//! Rust supervisor serves spec-derived JSON carrying the same message text.
//! TODO(deferred): port `ensureComputerEgress` + egress-probe.ts — the host
//! firewall probe that verifies restricted egress and flips `auto` to
//! restricted. Until then the check state is the TS initial `pending` and
//! the effective mode is the TS initial mode (restricted only when the
//! setting itself is restricted).

use serde::Serialize;

use crate::spec::{ComputerEgressSetting, ComputerSpecConfig, ScreenNetworkMode};

/// TS `computerEgressMode`: restricted only when the setting is restricted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputerEgressMode {
    Open,
    Restricted,
}

impl ComputerEgressMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            ComputerEgressMode::Open => "open",
            ComputerEgressMode::Restricted => "restricted",
        }
    }
}

/// TS `egressCheck` state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EgressCheck {
    Pending,
    Verified,
    Missing,
    Failed,
}

impl EgressCheck {
    pub fn as_str(&self) -> &'static str {
        match self {
            EgressCheck::Pending => "pending",
            EgressCheck::Verified => "verified",
            EgressCheck::Missing => "missing",
            EgressCheck::Failed => "failed",
        }
    }
}

/// Spec-derived diagnostics payload for `GET /diagnostics/egress`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EgressReport {
    /// SANDBOX_COMPUTER_EGRESS as configured (open | restricted | auto).
    pub setting: String,
    /// Effective mode before any probe (open | restricted).
    pub mode: String,
    /// SANDBOX_SCREEN_NETWORK (published | internal | isolated).
    #[serde(rename = "screenNetworkMode")]
    pub screen_network_mode: String,
    /// Host-firewall check state (pending until the probe lands).
    pub check: String,
    /// The TS report text, minus its `SANDBOX_COMPUTER_EGRESS=…` first line
    /// (the setting is the `setting` field above).
    pub message: String,
}

/// TS `computerEgressReport` with the check state the supervisor can derive
/// without the deferred probe: internal screen networks and an open setting
/// answer immediately; anything else is still waiting for the host check.
pub fn egress_report(spec: &ComputerSpecConfig) -> EgressReport {
    let setting = spec.egress_setting;
    let mode = if setting == ComputerEgressSetting::Restricted {
        ComputerEgressMode::Restricted
    } else {
        ComputerEgressMode::Open
    };
    let check = EgressCheck::Pending;
    let rules = "Run infra/compose/restrict-computer-egress.sh on a supported Docker host.";
    let message = if spec.screen_network_mode == ScreenNetworkMode::Internal {
        "Computers use a shared network. Per-computer egress is not verified."
    } else if setting == ComputerEgressSetting::Open {
        "Open egress. Computers may reach the host, LAN and cloud metadata."
    } else {
        // pending (TS wording for the unverified state)
        "Waiting for the host firewall check."
    };
    let message = if spec.screen_network_mode == ScreenNetworkMode::Internal
        || setting == ComputerEgressSetting::Open
    {
        message.to_string()
    } else {
        // Keep the remediation hint discoverable while restricted/auto is
        // unverified; TS prints it in the `missing` branch.
        format!("{message}\n{rules}")
    };
    EgressReport {
        setting: setting.as_str().to_string(),
        mode: mode.as_str().to_string(),
        screen_network_mode: spec.screen_network_mode.as_str().to_string(),
        check: check.as_str().to_string(),
        message,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::spec::ComputerSpecConfig;

    fn spec_with(pairs: &[(&str, &str)]) -> ComputerSpecConfig {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        ComputerSpecConfig::from_env(&|n| map.get(n).cloned(), &[]).unwrap()
    }

    #[test]
    fn open_is_the_default_report() {
        let report = egress_report(&spec_with(&[]));
        assert_eq!(report.setting, "open");
        assert_eq!(report.mode, "open");
        assert!(report.message.starts_with("Open egress."));
    }

    #[test]
    fn restricted_starts_restricted_but_unverified() {
        let report = egress_report(&spec_with(&[("SANDBOX_COMPUTER_EGRESS", "restricted")]));
        assert_eq!(report.mode, "restricted");
        assert_eq!(report.check, "pending");
        assert!(
            report
                .message
                .contains("Waiting for the host firewall check.")
        );
    }

    #[test]
    fn internal_network_skips_verification() {
        let report = egress_report(&spec_with(&[
            ("SANDBOX_COMPUTER_EGRESS", "auto"),
            ("SANDBOX_SCREEN_NETWORK", "internal"),
        ]));
        assert!(report.message.contains("shared network"));
    }
}
