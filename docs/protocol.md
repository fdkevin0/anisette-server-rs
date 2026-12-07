# V1/V3 protocol reference

The HTTP and WebSocket routes follow [Dadoum/anisette-v3-server (`source/app.d`)](https://github.com/Dadoum/anisette-v3-server/blob/684895737aaf1a1c4586fcd5b67509ffd500a36c/source/app.d) and [SideStore's `omnisette` V3 client](https://github.com/SideStore/apple-private-apis/blob/03beb1aa42991ccdad6214dee77e72282bef461f/omnisette/src/remote_anisette_v3.rs). All four routes accept an optional `?backend=android|macos|windows` query parameter to override the server's default `--backend` per request (unrecognized or duplicate query parameters return `400 Bad Request`).

| Endpoint | Methods | Input | Output |
| --- | --- | --- | --- |
| `/` | `GET` | None | V1 headers JSON object |
| `/v3/client_info` | `GET`, `HEAD` | None | `{"client_info":"...","user_agent":"..."}` |
| `/v3/get_headers` | `POST` | `{"identifier":"<Base64>","adi_pb":"<Base64>"}` | `{"result":"Headers","X-Apple-I-MD":"...","X-Apple-I-MD-M":"...","X-Apple-I-MD-RINFO":"..."}` |
| `/v3/provisioning_session` | `GET` (WebSocket) | Interactive JSON handshake below | Interactive JSON handshake below |

## V3 provisioning handshake

```text
server -> {"result":"GiveIdentifier"}
client -> {"identifier":"<Base64 of 16 bytes>"}
server -> {"result":"GiveStartProvisioningData"}
client -> {"spim":"<Base64>"}
server -> {"result":"GiveEndProvisioningData","cpim":"<Base64>"}
client -> {"ptm":"<Base64>","tk":"<Base64>"}
server -> {"result":"ProvisioningSuccess","adi_pb":"<Base64>"}
server closes connection
```

## Identifiers and state envelopes

- `identifier` is standard padded Base64 encoding of 16 raw bytes. UUID formatting preserves byte order without Windows mixed-endian swapping. Android passes the first 16 characters of the uppercase hyphenated UUID string to ADI. The ADI `DSID` is `-2i64` (`0xfffffffffffffffe`).
- `adi_pb` is Base64-encoded state stored opaquely by the V3 client:
  - `android`: raw `adi.pb` file bytes.
  - `macos`: JSON envelope (`provider: "macos-adid"`, `version: 1`) bundling virtual filesystem files.
  - `windows`: JSON envelope (`provider: "windows-coreadi"`, `version: 1`) bundling virtual filesystem files.
- V1 (`GET /`) uses the server's own persisted identity (`identity.json`) and does not share state with V3 clients.

## V1 response fields

`GET /` generates `X-Apple-I-MD`, `X-Apple-I-MD-M`, and `X-Apple-I-MD-RINFO` from the provisioned backend. The persisted identity supplies `X-Apple-I-MD-LU` and `X-Mme-Device-Id`. `X-Apple-I-Client-Time` is the current UTC time. These fields, provisioning tokens and ADI state have no environment overrides.

| Static V1 field | Runtime environment variable | Default |
| --- | --- | --- |
| `X-Apple-I-SRL-NO` | `ANISETTE_SERIAL_NUMBER` | Saved serial on restore, `0` for a new identity |
| `X-Apple-I-TimeZone` | `ANISETTE_TIMEZONE` | `UTC` |
| `X-Apple-Locale` | `ANISETTE_LOCALE` | `en_US` |
| `X-Apple-Client-App-Name` | `ANISETTE_CLIENT_APP_NAME` | `Setup` |

`X-MMe-Client-Info` and `User-Agent` match the `client_info` and `user_agent` returned by `/v3/client_info` for the same backend. The server sends these two fields, the serial, and the app name during its Apple provisioning exchange. On V1 restore, the effective profile and serial replace the corresponding header metadata on the next save. The `identity.json` schema and backend ADI formats are unchanged.

| Backend | `X-MMe-Client-Info` | `User-Agent` | V3 fallback |
| --- | --- | --- | --- |
| Android | `ANISETTE_ANDROID_CLIENT_INFO` | `ANISETTE_ANDROID_USER_AGENT` | `ANISETTE_ANDROID_V3_ROUTING` |
| macOS | `ANISETTE_MACOS_CLIENT_INFO` | `ANISETTE_MACOS_USER_AGENT` | `ANISETTE_MACOS_V3_ROUTING` |
| Windows | `ANISETTE_WINDOWS_CLIENT_INFO` | `ANISETTE_WINDOWS_USER_AGENT` | `ANISETTE_WINDOWS_V3_ROUTING` |

All settings are optional and validated at startup. Header values accept printable ASCII, from 1 to 512 bytes, or up to 64 bytes for the serial. The exact compiled profiles, including the macOS `Mac OS X` token, appear in the [runtime configuration reference](operations.md#runtime-profile-and-header-reference).

## Error responses

- `POST /v3/get_headers`: Input validation and backend errors return HTTP `200 OK` with `{"result":"GetHeadersError","message":"..."}` to match the reference V3 contract.
- `WS /v3/provisioning_session`: Sends `InvalidIdentifier`, `Timeout`, `StartProvisioningError`, or `EndProvisioningError` (with `message` on start/end errors) and closes the WebSocket.

## Validation and resource budgets

- `identifier` must decode to exactly 16 bytes using canonical padded standard Base64.
- Binary provisioning fields (`spim`, `ptm`, `tk`) are bounded to 64 KiB decoded, and `adi_pb` is bounded to 3 MiB decoded; HTTP request bodies and WebSocket messages are bounded to 4 MiB + 4 KiB (`413 Payload Too Large` on oversized HTTP bodies).
- WebSocket upgrades reject browser `Origin` headers (`400 Bad Request`) to prevent cross-site WebSocket hijacking on loopback.
- All HTTP responses include `Cache-Control: no-store` and `Implementation-Version: anisette-server-rs/<version>`.
- WebSocket stages wait at most 3 seconds for each client message and 3 seconds per send; control frames (`Ping`/`Pong`) are bounded to 16 per read and do not extend stage deadlines.
- Concurrency budgets: 64 TCP connections (10s header timeout), 32 in-flight HTTP requests, 4 V3 OTP workers, 4 concurrent V3 provisioning sessions, and 1 V1 worker per active backend (queue depth 4). Exhausted capacity returns `503 Service Unavailable`.
- Each native Unicorn execution is bounded to 5 seconds or 50 million instructions.

## `X-Apple-I-MD-RINFO` extension in V3 finish messages

In addition to `ptm` and `tk`, the client's final provisioning message may include `"X-Apple-I-MD-RINFO"` as a positive `u64` integer or decimal string forwarded from Apple's finish-provisioning response:

1. Use the client-supplied value when present. An invalid explicit value fails the finish message.
2. Otherwise use non-zero native routing from the completed ADI session.
3. Otherwise use the selected backend's configured V3 fallback.
4. Otherwise use the compiled fallback. Android uses `17106176` (`0x01050500`), macOS uses the experimental `50660608` (`0x03050500`), and Windows uses `84215040` (`0x05050500`).
5. Return an error if no valid routing is available.

Environment routing values must contain decimal digits in the range `1` through `18446744073709551615`. A successful finish stores the resolved routing in the exported ADI state. `/v3/get_headers` prefers non-zero native routing restored from that state. Changing the fallback may therefore require a new provisioning session to observe the new value.

### Docker Compose example

To set the Android fallback and V1 locale for the [README Compose service](../README.md#docker-compose), add the following to `compose.override.yaml` and run `docker compose up -d`.

```yaml
services:
  anisette:
    environment:
      ANISETTE_ANDROID_V3_ROUTING: "17106176"
      ANISETTE_LOCALE: "fr_FR"
```

`GET /?backend=android` returns `X-Apple-Locale` as `fr_FR`. A standard V3 Android finish can use the configured routing when ADI returns zero. `GET /v3/client_info?backend=android` reads only the profile and can run before that backend's V1 state exists.
