use crate::backend::Backend;
use anisette::{
    protocol::{
        ClientInfo, MAX_HEADER_BYTES, MAX_SERIAL_BYTES, parse_decimal_routing, valid_header_value,
    },
    provisioning::{DEFAULT_CLIENT_APP_NAME, DEFAULT_SERIAL},
};
use hyper::body::Bytes;
use std::{ffi::OsString, num::NonZeroU64};

/// One startup snapshot, shared by every request and V1 worker.
#[derive(Debug)]
pub struct RuntimeConfig {
    android: BackendConfig,
    macos: BackendConfig,
    windows: BackendConfig,
    serial_override: Option<String>,
    pub timezone: String,
    pub locale: String,
    pub client_app_name: String,
}

#[derive(Debug)]
pub struct BackendConfig {
    client_info: String,
    user_agent: String,
    profile_json: Bytes,
    pub v3_fallback: NonZeroU64,
}

impl BackendConfig {
    pub fn profile_json(&self) -> Bytes {
        self.profile_json.clone()
    }

    pub fn profile(&self) -> ClientInfo<'_> {
        ClientInfo {
            client_info: &self.client_info,
            user_agent: &self.user_agent,
        }
    }
}

impl RuntimeConfig {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    #[cfg(test)]
    pub(super) fn from_pairs<const N: usize>(pairs: [(&str, &str); N]) -> Result<Self, String> {
        let values = std::collections::HashMap::from(pairs);
        Self::from_lookup(|key| values.get(key).map(OsString::from))
    }

    fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self, String> {
        let value = |name: &str| {
            lookup(name)
                .map(|s| {
                    s.into_string()
                        .map_err(|_| format!("{name} must be valid ASCII"))
                })
                .transpose()
        };
        let optional_header = |name: &str, limit| {
            let header = value(name)?;
            if header
                .as_deref()
                .is_some_and(|s| !valid_header_value(s, limit))
            {
                return Err(format!(
                    "{name} must contain 1 to {limit} printable ASCII bytes"
                ));
            }
            Ok(header)
        };
        let header = |name: &str, default: &str, limit| {
            optional_header(name, limit).map(|s| s.unwrap_or_else(|| default.to_owned()))
        };
        let backend_config = |backend: Backend| -> Result<BackendConfig, String> {
            let prefix = format!("ANISETTE_{}", backend.name().to_ascii_uppercase());
            let profile = backend.compiled_profile();
            let routing_name = format!("{prefix}_V3_ROUTING");
            let v3_fallback = match value(&routing_name)? {
                Some(s) => parse_decimal_routing(&s)
                    .ok_or_else(|| format!("{routing_name} must be a positive decimal u64"))?,
                None => backend.compiled_v3_fallback(),
            };
            let client_info = header(
                &format!("{prefix}_CLIENT_INFO"),
                profile.client_info,
                MAX_HEADER_BYTES,
            )?;
            let user_agent = header(
                &format!("{prefix}_USER_AGENT"),
                profile.user_agent,
                MAX_HEADER_BYTES,
            )?;
            let profile_json = serde_json::to_vec(&ClientInfo {
                client_info: &client_info,
                user_agent: &user_agent,
            })
            .expect("ClientInfo serializes")
            .into();
            Ok(BackendConfig {
                client_info,
                user_agent,
                profile_json,
                v3_fallback,
            })
        };
        Ok(Self {
            android: backend_config(Backend::Android)?,
            macos: backend_config(Backend::Macos)?,
            windows: backend_config(Backend::Windows)?,
            serial_override: optional_header("ANISETTE_SERIAL_NUMBER", MAX_SERIAL_BYTES)?,
            timezone: header("ANISETTE_TIMEZONE", "UTC", MAX_HEADER_BYTES)?,
            locale: header("ANISETTE_LOCALE", "en_US", MAX_HEADER_BYTES)?,
            client_app_name: header(
                "ANISETTE_CLIENT_APP_NAME",
                DEFAULT_CLIENT_APP_NAME,
                MAX_HEADER_BYTES,
            )?,
        })
    }

    pub fn backend(&self, backend: Backend) -> &BackendConfig {
        match backend {
            Backend::Android => &self.android,
            Backend::Macos => &self.macos,
            Backend::Windows => &self.windows,
        }
    }

    pub fn resolve_serial(&self, saved: Option<String>) -> String {
        self.serial_override
            .clone()
            .or(saved)
            .unwrap_or_else(|| DEFAULT_SERIAL.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::{Backend, RuntimeConfig};
    use serde_json::{Value, json};

    #[test]
    fn unset_preserves_compiled_defaults() {
        let config = RuntimeConfig::from_pairs([]).unwrap();
        let android = config.backend(Backend::Android);
        let macos = config.backend(Backend::Macos);
        let windows = config.backend(Backend::Windows);

        assert_eq!(android.v3_fallback.get(), 17_106_176);
        assert_eq!(macos.v3_fallback.get(), 50_660_608);
        assert_eq!(windows.v3_fallback.get(), 84_215_040);
        assert_eq!(android.profile().client_info, adi_android::CLIENT_INFO);
        assert!(
            macos
                .profile()
                .client_info
                .contains("<Mac OS X;26.7.1;25G241>")
        );
        assert_eq!(windows.profile().user_agent, adi_windows::USER_AGENT);
        assert_eq!(config.resolve_serial(None), "0");
        assert_eq!(config.timezone, "UTC");
        assert_eq!(config.locale, "en_US");
        assert_eq!(config.client_app_name, "Setup");
    }

    #[test]
    fn backend_overrides_are_independent_and_preserve_quoted_client_info() {
        let quoted = r#"<Example "Quoted"> \path"#;
        let config = RuntimeConfig::from_pairs([
            ("ANISETTE_ANDROID_CLIENT_INFO", "<Android>"),
            ("ANISETTE_ANDROID_V3_ROUTING", "1"),
            ("ANISETTE_MACOS_CLIENT_INFO", quoted),
            ("ANISETTE_WINDOWS_USER_AGENT", "Windows/1"),
            ("ANISETTE_WINDOWS_V3_ROUTING", "18446744073709551615"),
        ])
        .unwrap();
        let android = config.backend(Backend::Android);
        let macos = config.backend(Backend::Macos);
        let windows = config.backend(Backend::Windows);

        assert_eq!(android.profile().client_info, "<Android>");
        assert_eq!(android.profile().user_agent, adi_android::USER_AGENT);
        assert_eq!(android.v3_fallback.get(), 1);
        assert_eq!(macos.v3_fallback.get(), 50_660_608);
        assert_eq!(
            serde_json::from_slice::<Value>(&macos.profile_json()).unwrap(),
            json!({"client_info": quoted, "user_agent": adi_macos::provisioning::USER_AGENT})
        );
        assert_eq!(windows.profile().client_info, adi_windows::CLIENT_INFO);
        assert_eq!(windows.profile().user_agent, "Windows/1");
        assert_eq!(windows.v3_fallback.get(), u64::MAX);
    }

    #[test]
    fn invalid_routing_is_rejected_without_echoing_the_value() {
        let reject = |key, value| {
            assert_eq!(
                RuntimeConfig::from_pairs([(key, value)]).unwrap_err(),
                format!("{key} must be a positive decimal u64")
            );
        };
        reject("ANISETTE_ANDROID_V3_ROUTING", "");
        reject("ANISETTE_MACOS_V3_ROUTING", "0");
        reject("ANISETTE_WINDOWS_V3_ROUTING", "18446744073709551616");
        reject("ANISETTE_MACOS_V3_ROUTING", " 1");
        reject("ANISETTE_MACOS_V3_ROUTING", "1 ");
        reject("ANISETTE_MACOS_V3_ROUTING", "+1");
        reject("ANISETTE_MACOS_V3_ROUTING", "-1");
        reject("ANISETTE_MACOS_V3_ROUTING", "0x03050500");
        reject("ANISETTE_MACOS_V3_ROUTING", "1.5");
        reject("ANISETTE_MACOS_V3_ROUTING", "1\n");
    }

    #[test]
    fn header_limits_are_inclusive() {
        let profile = "x".repeat(512);
        let serial = "y".repeat(64);
        let config = RuntimeConfig::from_pairs([
            ("ANISETTE_MACOS_CLIENT_INFO", &profile),
            ("ANISETTE_SERIAL_NUMBER", &serial),
        ])
        .unwrap();
        assert_eq!(
            config.backend(Backend::Macos).profile().client_info,
            profile
        );
        assert_eq!(config.resolve_serial(None), serial);
    }

    #[test]
    fn invalid_headers_name_the_setting_and_redact_the_value() {
        let reject = |key: &str, value: &str, limit: usize| {
            assert_eq!(
                RuntimeConfig::from_pairs([(key, value)]).unwrap_err(),
                format!("{key} must contain 1 to {limit} printable ASCII bytes")
            );
        };
        reject("ANISETTE_ANDROID_CLIENT_INFO", "", 512);
        reject("ANISETTE_ANDROID_USER_AGENT", "bad\rname", 512);
        reject("ANISETTE_MACOS_CLIENT_INFO", "bad\nname", 512);
        reject("ANISETTE_MACOS_USER_AGENT", "café", 512);
        reject("ANISETTE_WINDOWS_CLIENT_INFO", "bad\r\nInjected: yes", 512);
        reject("ANISETTE_WINDOWS_USER_AGENT", "bad\t", 512);
        reject("ANISETTE_TIMEZONE", "bad\x7f", 512);
        reject("ANISETTE_LOCALE", "", 512);
        reject("ANISETTE_CLIENT_APP_NAME", &"x".repeat(513), 512);
        reject("ANISETTE_SERIAL_NUMBER", &"x".repeat(65), 64);
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_is_invalid_even_on_an_unselected_backend() {
        use std::{collections::HashMap, ffi::OsString, os::unix::ffi::OsStringExt};
        let values = HashMap::from([(
            "ANISETTE_WINDOWS_USER_AGENT",
            OsString::from_vec(vec![0xff]),
        )]);
        let result = RuntimeConfig::from_lookup(|key| values.get(key).cloned());
        assert_eq!(
            result.unwrap_err(),
            "ANISETTE_WINDOWS_USER_AGENT must be valid ASCII"
        );
    }
}
