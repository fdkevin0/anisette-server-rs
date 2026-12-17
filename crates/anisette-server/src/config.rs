use crate::backend::Backend;
use anisette::{
    protocol::{
        ClientInfo, MAX_HEADER_BYTES, MAX_SERIAL_BYTES, parse_decimal_routing, valid_header_value,
    },
    provisioning::{DEFAULT_CLIENT_APP_NAME, DEFAULT_SERIAL},
};
use std::{
    ffi::OsString,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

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
    binary_path: PathBuf,
    client_info: String,
    user_agent: String,
    pub v3_fallback: NonZeroU64,
}

impl BackendConfig {
    pub fn binary_path(&self) -> &Path {
        &self.binary_path
    }

    pub fn profile(&self) -> ClientInfo<'_> {
        ClientInfo {
            client_info: &self.client_info,
            user_agent: &self.user_agent,
        }
    }
}

pub fn resolve_binary_path(
    backend: Backend,
    cli_override: Option<&Path>,
) -> Result<PathBuf, String> {
    resolve_binary_path_from(backend, cli_override, |name| std::env::var_os(name))
}

pub(crate) fn resolve_binary_path_from(
    backend: Backend,
    cli_override: Option<&Path>,
    lookup: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf, String> {
    if let Some(path) = cli_override {
        return Ok(path.to_path_buf());
    }
    let name = backend.binary_env_var();
    match lookup(name) {
        Some(value) if value.is_empty() => Err(format!("{name} must not be empty")),
        Some(value) => Ok(PathBuf::from(value)),
        None => Ok(backend.default_binary_path().to_path_buf()),
    }
}

impl RuntimeConfig {
    pub fn from_env(cli_binary: Option<(Backend, &Path)>) -> Result<Self, String> {
        Self::from_lookup(cli_binary, |name| std::env::var_os(name))
    }

    #[cfg(test)]
    pub(super) fn from_pairs<const N: usize>(pairs: [(&str, &str); N]) -> Result<Self, String> {
        let values = std::collections::HashMap::from(pairs);
        Self::from_lookup(None, |key| values.get(key).map(OsString::from))
    }

    fn from_lookup(
        cli_binary: Option<(Backend, &Path)>,
        lookup: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Self, String> {
        let value = |name: &str| {
            lookup(name)
                .map(OsString::into_string)
                .transpose()
                .map_err(|_| format!("{name} must be valid ASCII"))
        };
        let optional_header = |name: &str, limit| {
            let header = value(name)?;
            if let Some(value) = &header
                && !valid_header_value(value, limit)
            {
                return Err(format!(
                    "{name} must contain 1 to {limit} printable ASCII bytes"
                ));
            }
            Ok(header)
        };
        let header = |name: &str, default: &str| {
            optional_header(name, MAX_HEADER_BYTES).map(|s| s.unwrap_or_else(|| default.to_owned()))
        };
        let backend_config = |backend: Backend, fallback: &str| -> Result<BackendConfig, String> {
            let prefix = format!("ANISETTE_{}", backend.name().to_ascii_uppercase());
            let profile = backend.compiled_profile();
            let routing_name = format!("{prefix}_V3_ROUTING");
            let routing = value(&routing_name)?;
            let v3_fallback = parse_decimal_routing(routing.as_deref().unwrap_or(fallback))
                .ok_or_else(|| format!("{routing_name} must be a positive decimal u64"))?;
            let cli_override =
                cli_binary.and_then(|(target, path)| (target == backend).then_some(path));
            Ok(BackendConfig {
                binary_path: resolve_binary_path_from(backend, cli_override, &lookup)?,
                client_info: header(&format!("{prefix}_CLIENT_INFO"), profile.client_info)?,
                user_agent: header(&format!("{prefix}_USER_AGENT"), profile.user_agent)?,
                v3_fallback,
            })
        };
        Ok(Self {
            // Standard V3 clients omit Apple's routing. The macOS value can vary by session.
            android: backend_config(Backend::Android, "17106176")?,
            macos: backend_config(Backend::Macos, "50660608")?,
            windows: backend_config(Backend::Windows, "84215040")?,
            serial_override: optional_header("ANISETTE_SERIAL_NUMBER", MAX_SERIAL_BYTES)?,
            timezone: header("ANISETTE_TIMEZONE", "UTC")?,
            locale: header("ANISETTE_LOCALE", "en_US")?,
            client_app_name: header("ANISETTE_CLIENT_APP_NAME", DEFAULT_CLIENT_APP_NAME)?,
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
    use super::{Backend, Path, RuntimeConfig, resolve_binary_path_from};

    #[test]
    fn unset_preserves_compiled_defaults() {
        let config = RuntimeConfig::from_pairs([]).unwrap();
        let android = config.backend(Backend::Android);
        let macos = config.backend(Backend::Macos);
        let windows = config.backend(Backend::Windows);

        assert_eq!(android.binary_path(), Path::new("/assets"));
        assert_eq!(macos.binary_path(), Path::new("/assets/CoreADI-26.x86_64"));
        assert_eq!(windows.binary_path(), Path::new("/assets/CoreADI.dll"));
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
    fn backend_overrides_are_independent() {
        let config = RuntimeConfig::from_pairs([
            ("ANISETTE_ANDROID_LIBS", "/custom/android"),
            ("ANISETTE_ANDROID_CLIENT_INFO", "<Android>"),
            ("ANISETTE_ANDROID_V3_ROUTING", "1"),
            ("ANISETTE_WINDOWS_BINARY", "/custom/CoreADI.dll"),
            ("ANISETTE_WINDOWS_USER_AGENT", "Windows/1"),
            ("ANISETTE_WINDOWS_V3_ROUTING", "18446744073709551615"),
        ])
        .unwrap();
        let android = config.backend(Backend::Android);
        let macos = config.backend(Backend::Macos);
        let windows = config.backend(Backend::Windows);

        assert_eq!(android.binary_path(), Path::new("/custom/android"));
        assert_eq!(android.profile().client_info, "<Android>");
        assert_eq!(android.profile().user_agent, adi_android::USER_AGENT);
        assert_eq!(android.v3_fallback.get(), 1);
        assert_eq!(macos.binary_path(), Path::new("/assets/CoreADI-26.x86_64"));
        assert_eq!(macos.v3_fallback.get(), 50_660_608);
        assert_eq!(
            macos.profile().user_agent,
            adi_macos::provisioning::USER_AGENT
        );
        assert_eq!(windows.binary_path(), Path::new("/custom/CoreADI.dll"));
        assert_eq!(windows.profile().client_info, adi_windows::CLIENT_INFO);
        assert_eq!(windows.profile().user_agent, "Windows/1");
        assert_eq!(windows.v3_fallback.get(), u64::MAX);
    }

    #[test]
    fn cli_binary_overrides_selected_empty_env_but_unselected_empty_env_fails() {
        let overridden = RuntimeConfig::from_lookup(
            Some((Backend::Windows, Path::new("/cli/CoreADI.dll"))),
            |key| {
                std::collections::HashMap::from([
                    ("ANISETTE_WINDOWS_BINARY", ""),
                    ("ANISETTE_ANDROID_LIBS", "/custom/android"),
                ])
                .get(key)
                .map(std::ffi::OsString::from)
            },
        )
        .unwrap();
        assert_eq!(
            overridden.backend(Backend::Windows).binary_path(),
            Path::new("/cli/CoreADI.dll")
        );
        assert_eq!(
            overridden.backend(Backend::Android).binary_path(),
            Path::new("/custom/android")
        );

        let unselected_empty = RuntimeConfig::from_lookup(
            Some((Backend::Windows, Path::new("/cli/CoreADI.dll"))),
            |key| {
                std::collections::HashMap::from([("ANISETTE_ANDROID_LIBS", "")])
                    .get(key)
                    .map(std::ffi::OsString::from)
            },
        );
        assert_eq!(
            unselected_empty.unwrap_err(),
            "ANISETTE_ANDROID_LIBS must not be empty"
        );
    }

    #[test]
    fn empty_binary_env_vars_are_rejected() {
        assert_eq!(
            RuntimeConfig::from_pairs([("ANISETTE_ANDROID_LIBS", "")]).unwrap_err(),
            "ANISETTE_ANDROID_LIBS must not be empty"
        );
        assert_eq!(
            RuntimeConfig::from_pairs([("ANISETTE_MACOS_BINARY", "")]).unwrap_err(),
            "ANISETTE_MACOS_BINARY must not be empty"
        );
        assert_eq!(
            RuntimeConfig::from_pairs([("ANISETTE_WINDOWS_BINARY", "")]).unwrap_err(),
            "ANISETTE_WINDOWS_BINARY must not be empty"
        );
    }

    #[test]
    fn resolve_binary_path_prefers_cli_then_env_then_default() {
        let with_env = |key: &str| {
            std::collections::HashMap::from([("ANISETTE_MACOS_BINARY", "/env/adid")])
                .get(key)
                .map(std::ffi::OsString::from)
        };
        assert_eq!(
            resolve_binary_path_from(Backend::Macos, Some(Path::new("/cli/adid")), with_env)
                .unwrap(),
            Path::new("/cli/adid")
        );
        assert_eq!(
            resolve_binary_path_from(Backend::Macos, None, with_env).unwrap(),
            Path::new("/env/adid")
        );
        assert_eq!(
            resolve_binary_path_from(Backend::Windows, None, with_env).unwrap(),
            Path::new("/assets/CoreADI.dll")
        );
        assert_eq!(
            resolve_binary_path_from(Backend::Windows, None, |_| Some(std::ffi::OsString::new()))
                .unwrap_err(),
            "ANISETTE_WINDOWS_BINARY must not be empty"
        );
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
        let result = RuntimeConfig::from_lookup(None, |key| values.get(key).cloned());
        assert_eq!(
            result.unwrap_err(),
            "ANISETTE_WINDOWS_USER_AGENT must be valid ASCII"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_binary_path_is_preserved_on_unix() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf};
        let raw = OsString::from_vec(b"/tmp/\xff/CoreADI.dll".to_vec());
        let expected = PathBuf::from(raw.clone());
        let resolved =
            resolve_binary_path_from(Backend::Windows, None, |_| Some(raw.clone())).unwrap();
        assert_eq!(resolved, expected);
    }
}
