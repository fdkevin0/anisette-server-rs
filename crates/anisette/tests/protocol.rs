use anisette::protocol::{
    ClientInfo, HeadersRequest, Identifier, InputError, MAX_MESSAGE_BYTES, MAX_STATE_BYTES,
    ServerMessage, StartMessage, V1Headers, decode_binary, parse_message,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

#[test]
fn identifier_uses_uuid_byte_order_and_android_string_prefix() {
    let id = Identifier::decode("ABEiM0RVZneImaq7zN3u/w==").unwrap();
    assert_eq!(id.uuid(), "00112233-4455-6677-8899-AABBCCDDEEFF");
    assert_eq!(id.android_adi_identifier(), "00112233-4455-66");
}

#[test]
fn hex_identifiers_decode_to_the_same_bytes_as_standard_base64() {
    let expected = Identifier::decode("ABEiM0RVZneImaq7zN3u/w==").unwrap();
    for hex in [
        "00112233445566778899aabbccddeeff",
        "00112233445566778899AABBCCDDEEFF",
        "00112233445566778899AaBbCcDdEeFf",
    ] {
        assert_eq!(Identifier::decode(hex).unwrap().bytes(), expected.bytes());
    }
}

#[test]
fn binary_hashes_require_lowercase_and_local_user_ids_use_uppercase() {
    use anisette::{binary::verify_sha256, provisioning::local_user_id};
    let digest = "374708fff7719dd5979ec875d56cd2286f6d3cf7ec317a3b25632aab28ec37bb";
    let header = digest.to_ascii_uppercase();
    assert!(verify_sha256(&[0; 16], digest));
    assert!(!verify_sha256(&[0; 16], &header));
    assert_eq!(local_user_id([0; 16]), header);
}

#[test]
fn rejects_malformed_identifiers_and_wrong_decoded_lengths() {
    let reject = |input: &str| {
        assert_eq!(
            Identifier::decode(input).unwrap_err(),
            InputError::InvalidIdentifier
        );
    };
    reject("");
    reject("00112233445566778899aabbccddeef");
    reject("00112233445566778899aabbccddeeff0");
    reject("00112233445566778899aabbccddeefg");
    reject("00112233-4455-6677-8899-aabbccddeeff");
    reject(&STANDARD.encode([0]));
    reject(&STANDARD.encode([0; 15]));
    reject(&STANDARD.encode([0; 17]));
    reject(&STANDARD.encode([0; 18]));
    reject(&STANDARD.encode([0; 32]));
    reject("!");
    reject("ABEiM0RVZneImaq7zN3u_w==");
    reject("ABEiM0RVZneImaq7zN3u/w");
    reject(" ABEiM0RVZneImaq7zN3u/w==");
}

#[test]
fn binary_size_limits_apply_before_and_after_decode() {
    assert_eq!(decode_binary("YWJj", 3).unwrap(), b"abc");
    assert_eq!(decode_binary("YWJj", 2), Err(InputError::TooLarge));
    assert_eq!(decode_binary("YWJjZA==", 3), Err(InputError::TooLarge));
    assert_eq!(decode_binary("", 3), Err(InputError::EmptyData));
    assert_eq!(decode_binary("????", 3), Err(InputError::InvalidBase64));
}

#[test]
fn json_rejects_wrong_fields_types_duplicates_and_oversize() {
    let reject = |input: &[u8]| {
        assert_eq!(
            parse_message::<StartMessage>(input).unwrap_err(),
            InputError::InvalidJson
        );
    };
    reject(b"{}");
    reject(br#"{"spim":5}"#);
    reject(br#"{"spim":"YQ==","spim":"Yg=="}"#);
    reject(br#"{"tk":"YQ=="}"#);
    assert!(matches!(
        parse_message::<Value>(&vec![b' '; MAX_MESSAGE_BYTES + 1]),
        Err(InputError::TooLarge)
    ));
    assert!(parse_message::<StartMessage>(br#"{"spim":"YQ==","extra":true}"#).is_ok());
}

#[test]
fn maximum_state_roundtrips_through_provisioning_and_headers() {
    let state = vec![0xab; MAX_STATE_BYTES];
    let encoded = STANDARD.encode(&state);
    let response =
        serde_json::to_vec(&ServerMessage::ProvisioningSuccess { adi_pb: &encoded }).unwrap();
    let response: Value = parse_message(&response).unwrap();
    let request = serde_json::to_vec(&json!({
        "identifier": STANDARD.encode([1; 16]),
        "adi_pb": response["adi_pb"],
    }))
    .unwrap();
    let request: HeadersRequest = parse_message(&request).unwrap();
    let (identifier, decoded) = request.decode().unwrap();
    assert_eq!(identifier.bytes(), [1; 16]);
    assert_eq!(
        decoded, state,
        "maximum state must survive the wire roundtrip"
    );
}

#[test]
fn server_messages_match_wire_contract() {
    let messages = [
        ServerMessage::GiveIdentifier,
        ServerMessage::GiveStartProvisioningData,
        ServerMessage::GiveEndProvisioningData { cpim: "YQ==" },
        ServerMessage::ProvisioningSuccess { adi_pb: "Yg==" },
        ServerMessage::InvalidIdentifier,
        ServerMessage::Timeout,
        ServerMessage::StartProvisioningError { message: "failed" },
        ServerMessage::EndProvisioningError { message: "failed" },
        ServerMessage::GetHeadersError { message: "failed" },
        ServerMessage::Headers {
            otp: "YQ==",
            machine_id: "Yg==",
            routing: "123",
        },
    ];
    let expected = json!([
        {"result":"GiveIdentifier"},
        {"result":"GiveStartProvisioningData"},
        {"result":"GiveEndProvisioningData","cpim":"YQ=="},
        {"result":"ProvisioningSuccess","adi_pb":"Yg=="},
        {"result":"InvalidIdentifier"},
        {"result":"Timeout"},
        {"result":"StartProvisioningError","message":"failed"},
        {"result":"EndProvisioningError","message":"failed"},
        {"result":"GetHeadersError","message":"failed"},
        {"result":"Headers","X-Apple-I-MD":"YQ==","X-Apple-I-MD-M":"Yg==","X-Apple-I-MD-RINFO":"123"},
    ]);
    assert_eq!(serde_json::to_value(messages).unwrap(), expected);
    assert_eq!(
        serde_json::to_value(ClientInfo {
            client_info: "synthetic",
            user_agent: "test"
        })
        .unwrap(),
        json!({"client_info":"synthetic","user_agent":"test"})
    );
}

#[test]
fn v1_headers_match_wire_contract() {
    let value = serde_json::to_value(V1Headers {
        otp: "YQ==",
        machine_id: "Yg==",
        routing: "123",
        local_user_id: "synthetic-user",
        serial: "0",
        device_id: "synthetic-device",
        client_time: "2026-10-30T00:00:00Z",
        timezone: "UTC",
        locale: "en_US",
        client_info: "backend-profile",
        user_agent: "backend-agent",
        client_app_name: "Setup",
    })
    .unwrap();
    let expected = json!({
        "X-Apple-I-MD":"YQ==", "X-Apple-I-MD-M":"Yg==", "X-Apple-I-MD-RINFO":"123",
        "X-Apple-I-MD-LU":"synthetic-user", "X-Apple-I-SRL-NO":"0", "X-Mme-Device-Id":"synthetic-device",
        "X-Apple-I-Client-Time":"2026-10-30T00:00:00Z", "X-Apple-I-TimeZone":"UTC", "X-Apple-Locale":"en_US",
        "X-MMe-Client-Info":"backend-profile", "User-Agent":"backend-agent", "X-Apple-Client-App-Name":"Setup"
    });
    assert_eq!(value, expected);
    assert!(value.get("result").is_none());
}

#[test]
fn canonical_uuid_roundtrip_rejects_malformed_separators_and_unicode() {
    use anisette::protocol::Identifier;
    let id = Identifier::from_bytes([0xab; 16]);
    assert!(Identifier::from_uuid(&id.uuid()).unwrap() == id);
    assert!(Identifier::from_uuid(&id.uuid().to_ascii_lowercase()).unwrap() == id);
    let reject = |value| assert!(Identifier::from_uuid(value).is_err());
    reject("");
    reject("abababababab-abab-abab-abab-abababab");
    reject("abababababababababababababababab");
    reject("{abababab-abab-abab-abab-abababababab}");
    reject("urn:uuid:abababab-abab-abab-abab-abababababab");
    reject("ZZZZZZZZ-ZZZZ-ZZZZ-ZZZZ-ZZZZZZZZZZZZ");
    reject("éééééééé-éééé-éééé-éééé-éééééééééééé");
}
