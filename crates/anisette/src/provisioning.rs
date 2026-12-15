//! Apple device provisioning over HTTPS. Never accepts Apple account credentials.
use crate::protocol::{
    ClientInfo, Identifier, MAX_HEADER_BYTES, MAX_SERIAL_BYTES, decode_binary, valid_header_value,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use plist::{Dictionary, Value};
use reqwest::{
    Certificate,
    blocking::{Client, RequestBuilder},
    header::{HeaderMap, HeaderName, HeaderValue},
    redirect,
};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    io::{Cursor, Read},
    sync::LazyLock,
    time::Duration,
};
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MAX_FIELD_BYTES: usize = 65536;
static APPLE_ROOTS: LazyLock<Vec<Certificate>> = LazyLock::new(|| {
    Certificate::from_pem_bundle(include_bytes!("../apple-root-ca.pem"))
        .expect("valid Apple root CA bundle")
});
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a Value> {
    v.as_dictionary()
        .and_then(|d| d.get(key))
        .ok_or("missing plist field".into())
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    field(v, key)?
        .as_string()
        .ok_or("expected plist string".into())
}
const MAX_RESPONSE: usize = 1024 * 1024;
fn response(request: RequestBuilder, stage: &str) -> Result<Value> {
    let response = request.send().map_err(|error| {
        let kind = if error.is_timeout() {
            "timed out"
        } else if error.is_connect() {
            "connection failed (DNS, proxy or TLS)"
        } else {
            "request failed"
        };
        format!("Apple {stage} {kind}: {}", error.without_url())
    })?;
    if !response.status().is_success() {
        return Err(format!("Apple {stage} returned HTTP {}", response.status()).into());
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_RESPONSE as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("Apple {stage} response read failed: {error}"))?;
    if bytes.len() > MAX_RESPONSE {
        return Err(format!("Apple {stage} response too large").into());
    }
    Value::from_reader(Cursor::new(bytes))
        .map_err(|error| format!("Apple {stage} invalid plist: {error}").into())
}
fn endpoint(value: &Value, key: &str) -> Result<url::Url> {
    let url = url::Url::parse(string(value, key)?)?;
    if url.scheme() != "https"
        || !matches!(url.host_str(), Some("gsa.apple.com" | "gsd.apple.com"))
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("unexpected Apple provisioning endpoint".into());
    }
    Ok(url)
}
fn post(client: &Client, url: url::Url, request: Dictionary, stage: &str) -> Result<Value> {
    let root = Value::Dictionary(Dictionary::from_iter([
        ("Header", Value::Dictionary(Dictionary::new())),
        ("Request", Value::Dictionary(request)),
    ]));
    let mut bytes = vec![];
    root.to_writer_xml(&mut bytes)?;
    let value = response(
        client
            .post(url)
            .header("X-Apple-I-Client-Time", client_time()?)
            .body(bytes),
        stage,
    )?;
    let response = field(&value, "Response")?;
    let status = field(response, "Status")?;
    if field(status, "ec")?.as_signed_integer() != Some(0) {
        return Err(format!("Apple {stage} device provisioning rejected").into());
    }
    Ok(response.clone())
}
#[must_use]
pub fn local_user_id(identifier: [u8; 16]) -> String {
    Sha256::digest(identifier)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect()
}
/// Formats the current UTC time for Apple request headers.
///
/// # Errors
/// Returns an error if the timestamp cannot be normalized or formatted as RFC 3339.
pub fn client_time() -> Result<String> {
    Ok(time::OffsetDateTime::now_utc()
        .replace_nanosecond(0)?
        .format(&time::format_description::well_known::Rfc3339)?)
}
/// One Apple device exchange, also usable by a V3 client. No account credentials.
pub struct Exchange {
    client: Client,
    finish_url: url::Url,
}

impl fmt::Debug for Exchange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Exchange")
            .field("finish_url", &self.finish_url)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct FinishData {
    pub ptm: Vec<u8>,
    pub tk: Vec<u8>,
    pub routing: u64,
}
pub const DEFAULT_SERIAL: &str = "0";
pub const DEFAULT_CLIENT_APP_NAME: &str = "Setup";

/// Static fields accepted by the Apple device exchange.
#[derive(Clone, Copy)]
pub struct ProvisioningHeaders<'a> {
    pub profile: ClientInfo<'a>,
    pub serial: &'a str,
    pub client_app_name: &'a str,
}

impl ProvisioningHeaders<'_> {
    fn for_device(self, identifier: [u8; 16]) -> Result<HeaderMap> {
        let device = Identifier::from_bytes(identifier).uuid();
        let lu = local_user_id(identifier);
        let mut headers = HeaderMap::new();
        for (name, value, limit) in [
            ("X-Mme-Device-Id", device.as_str(), MAX_HEADER_BYTES),
            ("X-Apple-I-MD-LU", lu.as_str(), MAX_HEADER_BYTES),
            ("X-Apple-I-SRL-NO", self.serial, MAX_SERIAL_BYTES),
            (
                "X-MMe-Client-Info",
                self.profile.client_info,
                MAX_HEADER_BYTES,
            ),
            ("User-Agent", self.profile.user_agent, MAX_HEADER_BYTES),
            (
                "X-Apple-Client-App-Name",
                self.client_app_name,
                MAX_HEADER_BYTES,
            ),
            (
                "Content-Type",
                "application/x-www-form-urlencoded",
                MAX_HEADER_BYTES,
            ),
        ] {
            if !valid_header_value(value, limit) {
                return Err("invalid provisioning header".into());
            }
            let mut value = HeaderValue::from_str(value)?;
            value.set_sensitive(true);
            headers.insert(HeaderName::from_bytes(name.as_bytes())?, value);
        }
        Ok(headers)
    }
}

impl Exchange {
    /// Contacts Apple to obtain start data for one device provisioning exchange.
    ///
    /// # Errors
    /// Returns an error for invalid profile headers, transport failures, untrusted endpoints, or invalid Apple responses.
    pub fn start(identifier: [u8; 16], profile: ClientInfo<'_>) -> Result<(Self, Vec<u8>)> {
        Self::start_with_headers(
            identifier,
            ProvisioningHeaders {
                profile,
                serial: DEFAULT_SERIAL,
                client_app_name: DEFAULT_CLIENT_APP_NAME,
            },
        )
    }

    /// Starts an Apple device exchange with the supplied static header values.
    ///
    /// # Errors
    /// Returns an error for invalid headers, transport failures, untrusted endpoints, or invalid responses.
    pub fn start_with_headers(
        identifier: [u8; 16],
        headers: ProvisioningHeaders<'_>,
    ) -> Result<(Self, Vec<u8>)> {
        // Apple's provisioning roots are absent from common Linux trust stores.
        let client = Client::builder()
            .tls_certs_merge(APPLE_ROOTS.iter().cloned())
            .default_headers(headers.for_device(identifier)?)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .redirect(redirect::Policy::none())
            .http1_only()
            .build()?;
        let bag = response(
            client.get("https://gsa.apple.com/grandslam/GsService2/lookup"),
            "lookup",
        )?;
        let urls = field(&bag, "urls")?;
        let start = post(
            &client,
            endpoint(urls, "midStartProvisioning")?,
            Dictionary::new(),
            "start provisioning",
        )?;
        let spim = decode_binary(string(&start, "spim")?, MAX_FIELD_BYTES)?;
        Ok((
            Self {
                client,
                finish_url: endpoint(urls, "midFinishProvisioning")?,
            },
            spim,
        ))
    }
    /// Submits CPIM to Apple and returns the completion data and routing value.
    ///
    /// # Errors
    /// Returns an error for empty or oversized CPIM, transfer failures, rejected provisioning, or invalid completion fields.
    pub fn finish(self, cpim: &[u8]) -> Result<FinishData> {
        if cpim.is_empty() || cpim.len() > MAX_FIELD_BYTES {
            return Err("invalid CPIM size".into());
        }
        let finish = post(
            &self.client,
            self.finish_url,
            Dictionary::from_iter([("cpim", Value::String(STANDARD.encode(cpim)))]),
            "finish provisioning",
        )?;
        let value = field(&finish, "X-Apple-I-MD-RINFO")?;
        let routing = value
            .as_unsigned_integer()
            .or_else(|| value.as_string()?.parse().ok())
            .filter(|n| *n != 0)
            .ok_or("invalid routing")?;
        Ok(FinishData {
            ptm: decode_binary(string(&finish, "ptm")?, MAX_FIELD_BYTES)?,
            tk: decode_binary(string(&finish, "tk")?, MAX_FIELD_BYTES)?,
            routing,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{ClientInfo, Dictionary, ProvisioningHeaders, Value, endpoint};

    #[test]
    fn apple_exchange_uses_selected_headers_and_derives_device_fields() {
        let configured = ProvisioningHeaders {
            profile: ClientInfo {
                client_info: "<Selected>",
                user_agent: "Selected/1",
            },
            serial: "configured serial",
            client_app_name: "Configured App",
        };
        let headers = configured.for_device([9; 16]).unwrap();
        assert_eq!(headers["X-MMe-Client-Info"], "<Selected>");
        assert_eq!(headers["User-Agent"], "Selected/1");
        assert_eq!(headers["X-Apple-I-SRL-NO"], "configured serial");
        assert_eq!(headers["X-Apple-Client-App-Name"], "Configured App");
        assert_eq!(
            headers["X-Mme-Device-Id"],
            "09090909-0909-0909-0909-090909090909"
        );
        assert_eq!(
            headers["X-Apple-I-MD-LU"],
            "06232B08DABB5A4FDB466598179349C845B0DC3436324794E270257B4E0FDBCE"
        );
        assert!(headers.values().all(|value| value.is_sensitive()));
    }
    #[test]
    fn lookup_only_accepts_trusted_provisioning_endpoints() {
        let parse = |url: &str| {
            let value =
                Value::Dictionary(Dictionary::from_iter([("url", Value::String(url.into()))]));
            endpoint(&value, "url")
        };
        assert!(parse("https://gsa.apple.com/x").is_ok());
        assert!(parse("https://gsd.apple.com/x").is_ok());
        assert!(parse("http://gsa.apple.com/x").is_err());
        assert!(parse("https://example.com/x").is_err());
        assert!(parse("https://other.apple.com/x").is_err());
        assert!(parse("https://gsa.apple.com.evil.test/x").is_err());
        assert!(parse("https://gsd.apple.com.evil.test/x").is_err());
        assert!(parse("https://user@gsa.apple.com/x").is_err());
        assert!(parse("https://gsa.apple.com:444/x").is_err());
        assert!(parse("file:///etc/passwd").is_err());
    }
}
