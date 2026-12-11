//! TS source: packages/contracts/src/devices/device-actions.ts, devices-rpc.ts,
//! paired-device.ts, user-devices.ts.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const APP_USAGE_TODAY: &str = "app_usage.today";
pub const DEVICE_INVOCATION_WINDOW_MS: i64 = 90_000;
pub const MAX_APP_USAGE_APPS: usize = 20;
pub const PAIRED_DEVICE_KIND_COMPUTER: &str = "computer";
pub const PAIRED_DEVICE_KIND_MOBILE: &str = "mobile";
pub const USER_DEVICE_PATH: &str = "/api/devices";
pub const USER_DEVICE_PAIR_PATH: &str = "/api/devices/pair";
pub const USER_DEVICE_CONNECT_PATH: &str = "/api/devices/connect";
pub const BROWSER_EGRESS_BROWSER_PATH: &str = "/api/devices/browser-egress";
pub const BROWSER_EGRESS_DESKTOP_PATH: &str = "/api/devices/browser-egress/join";
pub const BROWSER_EGRESS_BOTS_PATH: &str = "/api/devices/browser-egress/bots";
pub const USER_DEVICE_SESSION_PATH: &str = "/api/devices/self/session";
pub const PAIRING_KEY_TAKEN: &str = "PAIRING_KEY_TAKEN";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceActionId {
    #[serde(rename = "app_usage.today")]
    AppUsageToday,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUsageApp {
    pub name: String,
    pub package_name: String,
    pub foreground_ms: i64,
}

/// app_usage.today result (device-actions.ts discriminated union on `status`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "status",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum AppUsageTodayResult {
    Ok {
        from: String,
        to: String,
        #[serde(rename = "timeZone")]
        time_zone: String,
        apps: Vec<AppUsageApp>,
    },
    PermissionRequired,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceWork {
    pub invocation_id: String,
    pub action: DeviceActionId,
    pub action_version: i64,
    pub input: Value,
    pub deadline: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DevicePhone {
    pub paired: bool,
    pub grants: Vec<DeviceActionId>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceTokenInput {
    #[serde(rename = "deviceToken")]
    pub device_token: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceGrantInput {
    pub device_token: String,
    pub action: DeviceActionId,
    pub granted: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceResultInput {
    pub device_token: String,
    pub invocation_id: String,
    pub result: Value,
}

/// app_usage.today input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AppUsageTodayInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceClaimOutput {
    pub work: Vec<DeviceWork>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeviceResultOutput {
    pub accepted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum UserDevicePlatform {
    #[serde(rename = "darwin")]
    Darwin,
    #[serde(rename = "win32")]
    Win32,
    #[serde(rename = "linux")]
    Linux,
    #[serde(rename = "android")]
    Android,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserDevicePairRequest {
    pub name: String,
    pub platform: UserDevicePlatform,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_key: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserDevicePairResponse {
    pub device_id: String,
    pub user_id: String,
    pub token: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserDeviceSummary {
    pub device_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserPhoneSummary {
    pub device_id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UserDeviceList {
    pub devices: Vec<UserDeviceSummary>,
    #[serde(default)]
    pub phones: Vec<UserPhoneSummary>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: T) -> String
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(&value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
        json
    }

    #[test]
    fn device_actions_and_pairing_round_trip() {
        let result: AppUsageTodayResult = serde_json::from_str(
            r#"{"status":"ok","from":"2026-01-01T00:00:00Z","to":"2026-01-02T00:00:00Z","timeZone":"UTC","apps":[{"name":"Mail","packageName":"com.example.mail","foregroundMs":1000}]}"#,
        )
        .unwrap();
        let wire = round_trip(result);
        assert!(
            wire.contains(r#""packageName":"com.example.mail""#),
            "{wire}"
        );
        let list: UserDeviceList = serde_json::from_str(
            r#"{"devices":[{"deviceId":"d1","name":"Mac","connected":true}]}"#,
        )
        .unwrap();
        assert!(list.phones.is_empty());
        round_trip(list);
        round_trip(DeviceGrantInput {
            device_token: "tok".into(),
            action: DeviceActionId::AppUsageToday,
            granted: true,
        });
    }
}
