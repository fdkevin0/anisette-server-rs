//! Apple device provisioning over HTTPS. Never accepts Apple account credentials.
use crate::protocol::{
    ClientInfo, Identifier, MAX_FIELD_BYTES, MAX_HEADER_BYTES, MAX_SERIAL_BYTES, decode_binary,
    valid_header_value,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use plist::{Dictionary, Value};
use reqwest::{
    Certificate,
    blocking::{Client, RequestBuilder},
    header::{HeaderMap, HeaderValue},
    redirect,
};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    io::{Cursor, Read},
    time::Duration,
};
pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
fn field<'a>(v: &'a Value, key: &str) -> Result<&'a Value> {
    v.as_dictionary()
        .and_then(|d| d.get(key))
        .ok_or_else(|| "missing plist field".into())
}
fn string<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    field(v, key)?
        .as_string()
        .ok_or_else(|| "expected plist string".into())
}
const MAX_RESPONSE: usize = 1024 * 1024;
fn response(request: RequestBuilder, stage: &str, key: &str) -> Result<Value> {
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
        .map_err(|error| format!("Apple {stage} invalid plist: {error}"))?
        .into_dictionary()
        .and_then(|mut root| root.remove(key))
        .ok_or_else(|| "missing plist field".into())
}
fn endpoint(raw: &str) -> Result<url::Url> {
    let url = url::Url::parse(raw)?;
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
    let response = response(
        client
            .post(url)
            .header("X-Apple-I-Client-Time", client_time()?)
            .body(bytes),
        stage,
        "Response",
    )?;
    let status = field(&response, "Status")?;
    if field(status, "ec")?.as_signed_integer() != Some(0) {
        return Err(format!("Apple {stage} device provisioning rejected").into());
    }
    Ok(response)
}
#[must_use]
pub fn local_user_id(identifier: [u8; 16]) -> String {
    data_encoding::HEXUPPER.encode(&Sha256::digest(identifier))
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
#[derive(Clone, Copy, Debug)]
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
        let max = MAX_HEADER_BYTES;
        for (name, value, limit) in [
            ("x-mme-device-id", device.as_str(), max),
            ("x-apple-i-md-lu", lu.as_str(), max),
            ("x-apple-i-srl-no", self.serial, MAX_SERIAL_BYTES),
            ("x-mme-client-info", self.profile.client_info, max),
            ("user-agent", self.profile.user_agent, max),
            ("x-apple-client-app-name", self.client_app_name, max),
            ("content-type", "application/x-www-form-urlencoded", max),
        ] {
            if !valid_header_value(value, limit) {
                return Err("invalid provisioning header".into());
            }
            let mut value = HeaderValue::from_str(value)?;
            value.set_sensitive(true);
            headers.insert(name, value);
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
        let roots = Certificate::from_pem_bundle(include_bytes!("../apple-root-ca.pem"))?;
        let client = Client::builder()
            .tls_certs_merge(roots)
            .default_headers(headers.for_device(identifier)?)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .redirect(redirect::Policy::none())
            .http1_only()
            .build()?;
        let urls = response(
            client.get("https://gsa.apple.com/grandslam/GsService2/lookup"),
            "lookup",
            "urls",
        )?;
        let start = post(
            &client,
            endpoint(string(&urls, "midStartProvisioning")?)?,
            Dictionary::new(),
            "start provisioning",
        )?;
        let spim = decode_binary(string(&start, "spim")?, MAX_FIELD_BYTES)?;
        Ok((
            Self {
                client,
                finish_url: endpoint(string(&urls, "midFinishProvisioning")?)?,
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
            .and_then(std::num::NonZeroU64::new)
            .or_else(|| crate::protocol::parse_decimal_routing(value.as_string()?))
            .ok_or("invalid routing")?
            .get();
        Ok(FinishData {
            ptm: decode_binary(string(&finish, "ptm")?, MAX_FIELD_BYTES)?,
            tk: decode_binary(string(&finish, "tk")?, MAX_FIELD_BYTES)?,
            routing,
        })
    }
}

// The three native APIs share these calls but have distinct runtime and error types.
// Only a successful native finish consumes the handle. Routing happens after that.
#[doc(hidden)]
#[macro_export]
macro_rules! finish_exchange {
    ($runtime:ident, $session:ident, $result:expr) => {
        $result
            .and_then(|data| {
                $runtime.finish_provisioning($session, &data.ptm, &data.tk)?;
                ::core::result::Result::Ok(data.routing)
            })
            .inspect_err(|_| {
                let _ = $runtime.cancel_provisioning($session);
            })
    };
}

#[cfg(test)]
mod tests {
    use super::{ClientInfo, ProvisioningHeaders, endpoint};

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
        assert!(endpoint("https://gsa.apple.com/x").is_ok());
        assert!(endpoint("https://gsd.apple.com/x").is_ok());
        assert!(endpoint("http://gsa.apple.com/x").is_err());
        assert!(endpoint("https://example.com/x").is_err());
        assert!(endpoint("https://other.apple.com/x").is_err());
        assert!(endpoint("https://gsa.apple.com.evil.test/x").is_err());
        assert!(endpoint("https://gsd.apple.com.evil.test/x").is_err());
        assert!(endpoint("https://user@gsa.apple.com/x").is_err());
        assert!(endpoint("https://gsa.apple.com:444/x").is_err());
        assert!(endpoint("file:///etc/passwd").is_err());
    }
}
