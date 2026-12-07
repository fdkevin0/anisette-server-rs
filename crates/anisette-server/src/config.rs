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
    pub v3_fallback: Option<NonZeroU64>,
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

    pub(super) fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self, String> {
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
                Some(s) => Some(
                    parse_decimal_routing(&s)
                        .ok_or_else(|| format!("{routing_name} must be a positive decimal u64"))?,
                ),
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
    use super::{Backend, OsString, RuntimeConfig};

    fn with_one(name: &str, value: &str) -> Result<RuntimeConfig, String> {
        RuntimeConfig::from_lookup(|key| (key == name).then(|| OsString::from(value)))
    }

    const BACKENDS: [(Backend, &str, u64); 3] = [
        (Backend::Android, "ANISETTE_ANDROID", 17_106_176),
        (Backend::Macos, "ANISETTE_MACOS", 50_660_608),
        (Backend::Windows, "ANISETTE_WINDOWS", 84_215_040),
    ];

    #[test]
    fn unset_preserves_compiled_defaults() {
        let config = RuntimeConfig::from_lookup(|_| None).unwrap();
        for (backend, _, routing) in BACKENDS {
            let settings = config.backend(backend);
            assert_eq!(
                settings.profile().client_info,
                backend.compiled_profile().client_info
            );
            assert_eq!(
                settings.profile().user_agent,
                backend.compiled_profile().user_agent
            );
            assert_eq!(settings.v3_fallback.unwrap().get(), routing);
        }
        assert!(
            config
                .macos
                .profile()
                .client_info
                .contains("<Mac OS X;26.7.1;25G241>")
        );
        assert_eq!(config.resolve_serial(None), "0");
        assert_eq!(config.timezone, "UTC");
        assert_eq!(config.locale, "en_US");
        assert_eq!(config.client_app_name, "Setup");
    }

    #[test]
    fn cached_profile_json_shares_the_escaped_payload() {
        let client_info = r#"<Example "Quoted"> \path"#;
        let config = with_one("ANISETTE_MACOS_CLIENT_INFO", client_info).unwrap();
        let backend = config.backend(Backend::Macos);
        let first = backend.profile_json();
        let second = backend.profile_json();
        assert_eq!(first.as_ptr(), second.as_ptr());
        let json: serde_json::Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(json["client_info"], client_info);
        assert_eq!(
            json["user_agent"],
            Backend::Macos.compiled_profile().user_agent
        );
    }

    #[test]
    fn each_backend_override_affects_only_its_own_setting() {
        for (selected, prefix, _) in BACKENDS {
            for (field, value) in [
                ("CLIENT_INFO", "<Example>"),
                ("USER_AGENT", "Example/1"),
                ("V3_ROUTING", "18446744073709551615"),
            ] {
                let config = with_one(&format!("{prefix}_{field}"), value).unwrap();
                for (other, _, routing) in BACKENDS {
                    let profile = other.compiled_profile();
                    let settings = config.backend(other);
                    assert_eq!(
                        settings.profile().client_info,
                        if other == selected && field == "CLIENT_INFO" {
                            value
                        } else {
                            profile.client_info
                        }
                    );
                    assert_eq!(
                        settings.profile().user_agent,
                        if other == selected && field == "USER_AGENT" {
                            value
                        } else {
                            profile.user_agent
                        }
                    );
                    assert_eq!(
                        settings.v3_fallback.unwrap().get(),
                        if other == selected && field == "V3_ROUTING" {
                            u64::MAX
                        } else {
                            routing
                        }
                    );
                }
            }
        }
    }

    #[test]
    fn rejects_invalid_routing_on_every_backend() {
        for (_, prefix, _) in BACKENDS {
            let key = format!("{prefix}_V3_ROUTING");
            for value in [
                "",
                "0",
                "00",
                " 1",
                "1 ",
                "+1",
                "-1",
                "0x01050500",
                "1.5",
                "1\n",
                "18446744073709551616",
            ] {
                let error = with_one(&key, value).unwrap_err();
                assert!(error.starts_with(&key));
            }
        }
    }

    #[test]
    fn validates_all_header_overrides_and_redacts_values() {
        let check = |key: &str, max: usize| {
            for value in [
                "",
                "bad\rname",
                "bad\nname",
                "bad\r\nInjected: yes",
                "bad\t",
                "bad\x7f",
                "café",
                &"x".repeat(max + 1),
            ] {
                let error = with_one(key, value).unwrap_err();
                assert_eq!(
                    error,
                    format!("{key} must contain 1 to {max} printable ASCII bytes")
                );
            }
            assert!(with_one(key, &"x".repeat(max)).is_ok());
        };
        for (_, prefix, _) in BACKENDS {
            check(&format!("{prefix}_CLIENT_INFO"), 512);
            check(&format!("{prefix}_USER_AGENT"), 512);
        }
        check("ANISETTE_SERIAL_NUMBER", 64);
        for name in [
            "ANISETTE_TIMEZONE",
            "ANISETTE_LOCALE",
            "ANISETTE_CLIENT_APP_NAME",
        ] {
            check(name, 512);
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_is_invalid_even_on_an_unselected_backend() {
        use std::os::unix::ffi::OsStringExt;
        let result = RuntimeConfig::from_lookup(|key| {
            (key == "ANISETTE_WINDOWS_USER_AGENT").then(|| OsString::from_vec(vec![0xff]))
        });
        assert_eq!(
            result.unwrap_err(),
            "ANISETTE_WINDOWS_USER_AGENT must be valid ASCII"
        );
    }
}
