//! Port of packages/codemode/src/codec.ts (codemode 0.5.9, 4d40001).
//!
//! Host-side value codec.
//!
//! Two layers share the binary encoding (a tagged base64 envelope):
//!
//! - **Transport** (`stringify_for_codemode`/`parse_for_codemode`): used for the
//!   host-sandbox tool-call boundary. Must stay in lockstep with the sandbox's
//!   own codec (`SANDBOX_CODEC` in executor.ts).
//! - **Storage** (`stringify_for_storage`/`parse_for_storage`): used by the
//!   CodemodeRuntime facet to persist args/results in SQLite. Builds on the
//!   transport encoding and additionally round-trips `bigint` (which plain
//!   `JSON.stringify` rejects). The bigint tag is storage-only: it never
//!   crosses into the sandbox.

use base64::Engine as _;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig, STANDARD};
use serde_json::{Map, Value};

// Rust port: host-side values are `serde_json::Value`, which has no binary
// or BigInt type. So a binary value stays in its envelope
// (`{"__codemode_binary_v1__": "<kind>", "data": "<base64>"}`) on the Rust
// side, and this module gives helpers to build (`encode_codemode_value`) and
// read (`decode_codemode_value`) envelopes. The same goes for a BigInt
// (`encode_bigint`, `decode_bigint`). Because envelopes are already in place,
// the JSON replacer/reviver passes of the TypeScript become plain
// `serde_json` calls.

pub const BINARY_TAG: &str = "__codemode_binary_v1__";
const BIGINT_TAG: &str = "__codemode_bigint_v1__";

/// The binary kinds an envelope can carry (the `EncodedBinary` tag values).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryKind {
    Uint8Array,
    ArrayBuffer,
    ArrayBufferView,
}

impl BinaryKind {
    fn as_str(self) -> &'static str {
        match self {
            BinaryKind::Uint8Array => "Uint8Array",
            BinaryKind::ArrayBuffer => "ArrayBuffer",
            BinaryKind::ArrayBufferView => "ArrayBufferView",
        }
    }
}

/// A decoded binary envelope. Rust port: stands in for the `Uint8Array` or
/// `ArrayBuffer` the TypeScript returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Binary {
    pub kind: BinaryKind,
    pub bytes: Vec<u8>,
}

/// `atob` decodes with the WHATWG "forgiving-base64 decode": padding is
/// already stripped by the caller, and leftover bits are ignored.
const FORGIVING: GeneralPurpose = GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::RequireNone)
        .with_decode_allow_trailing_bits(true),
);

pub(crate) fn bytes_to_base64(bytes: &[u8]) -> String {
    // Rust port: `btoa` over a binary string is standard base64 with padding.
    STANDARD.encode(bytes)
}

pub(crate) fn base64_to_bytes(b64: &str) -> Result<Vec<u8>, String> {
    // Rust port: `atob`, with the DOMException message browsers give.
    let invalid = || "The string to be decoded is not correctly encoded.".to_string();
    // Remove ASCII whitespace (tab, LF, FF, CR, space).
    let mut data: Vec<char> = b64
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\u{000c}' | '\r' | ' '))
        .collect();
    // With a length divisible by 4, remove one or two trailing `=`.
    if data.len().is_multiple_of(4) {
        if data.last() == Some(&'=') {
            data.pop();
        }
        if data.last() == Some(&'=') {
            data.pop();
        }
    }
    if data.len() % 4 == 1 {
        return Err(invalid());
    }
    let data: String = data.into_iter().collect();
    FORGIVING.decode(data.as_bytes()).map_err(|_| invalid())
}

/// Build the envelope for a binary value.
pub fn encode_codemode_value(kind: BinaryKind, bytes: &[u8]) -> Value {
    let mut envelope = Map::new();
    envelope.insert(
        BINARY_TAG.to_string(),
        Value::String(kind.as_str().to_string()),
    );
    envelope.insert("data".to_string(), Value::String(bytes_to_base64(bytes)));
    Value::Object(envelope)
}

/// Read a binary envelope. `Ok(None)` when the value is not one.
pub fn decode_codemode_value(value: &Value) -> Result<Option<Binary>, String> {
    let Some(object) = value.as_object() else {
        return Ok(None);
    };
    let Some(tag) = object.get(BINARY_TAG) else {
        return Ok(None);
    };
    let Some(Value::String(data)) = object.get("data") else {
        return Ok(None);
    };
    let bytes = base64_to_bytes(data)?;
    // Anything other than "ArrayBuffer" decodes to a Uint8Array.
    let kind = if tag.as_str() == Some("ArrayBuffer") {
        BinaryKind::ArrayBuffer
    } else {
        BinaryKind::Uint8Array
    };
    Ok(Some(Binary { kind, bytes }))
}

pub fn stringify_for_codemode(value: &Value) -> String {
    // Rust port: envelopes are already in place, so this is plain JSON.
    // `serde_json::Value` always serializes, so the `Err` arm cannot happen.
    serde_json::to_string(value).unwrap_or_default()
}

pub fn parse_for_codemode(json: &str) -> Result<Value, String> {
    // Rust port: envelopes stay as they are; decoding is left to
    // `decode_codemode_value`.
    serde_json::from_str(json).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// Storage codec: binary + bigint, for the runtime's SQLite columns.
// ---------------------------------------------------------------------------

/// Build the storage envelope for a BigInt from its decimal digits.
/// Rust port: Rust has no BigInt, so it stays in its envelope.
pub fn encode_bigint(digits: &str) -> Value {
    let mut envelope = Map::new();
    envelope.insert(BIGINT_TAG.to_string(), Value::String(digits.to_string()));
    Value::Object(envelope)
}

/// Read a BigInt envelope: its decimal digits, or `None` if the value is not one.
pub fn decode_bigint(value: &Value) -> Option<&str> {
    value.as_object()?.get(BIGINT_TAG)?.as_str()
}

/// Serialize a value for durable storage. Returns `None` when the value is
/// `None` (callers store SQL NULL, distinguishing "no value" from a
/// recorded `null`, which serializes to the string `"null"`).
///
/// The TypeScript throws on values JSON cannot represent even with the codec
/// (e.g. cycles): a durable replay log cannot faithfully store such a value,
/// and silently storing an approximation would corrupt replay.
// Rust port: `serde_json::Value` cannot hold a cycle, so nothing throws.
pub fn stringify_for_storage(value: Option<&Value>) -> Option<String> {
    value.map(stringify_for_codemode)
}

pub fn parse_for_storage(json: Option<&str>) -> Result<Option<Value>, String> {
    json.map(parse_for_codemode).transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    mod transport_codec {
        use super::*;

        #[test]
        fn round_trips_binary_values() {
            let value = json!({
                "bytes": encode_codemode_value(BinaryKind::Uint8Array, &[1, 2, 255]),
                "nested": [{ "buf": encode_codemode_value(BinaryKind::ArrayBuffer, &[7]) }],
            });
            let decoded = parse_for_codemode(&stringify_for_codemode(&value)).unwrap();
            let bytes = decode_codemode_value(&decoded["bytes"]).unwrap().unwrap();
            assert_eq!(bytes.bytes, vec![1, 2, 255]);
            assert_eq!(bytes.kind, BinaryKind::Uint8Array);
            let buf = decode_codemode_value(&decoded["nested"][0]["buf"])
                .unwrap()
                .unwrap();
            assert_eq!(buf.bytes, vec![7]);
            assert_eq!(buf.kind, BinaryKind::ArrayBuffer);
        }
    }

    mod storage_codec {
        use super::*;

        #[test]
        fn round_trips_binary_and_bigint_values() {
            let value = json!({
                "big": encode_bigint("123456789012345678901234567890"),
                "bytes": encode_codemode_value(BinaryKind::Uint8Array, &[0, 128, 255]),
                "plain": { "a": 1, "b": "two", "c": null },
            });
            let stored = stringify_for_storage(Some(&value));
            assert!(stored.is_some());
            let decoded = parse_for_storage(stored.as_deref()).unwrap().unwrap();
            assert_eq!(
                decode_bigint(&decoded["big"]),
                Some("123456789012345678901234567890")
            );
            let bytes = decode_codemode_value(&decoded["bytes"]).unwrap().unwrap();
            assert_eq!(bytes.bytes, vec![0, 128, 255]);
            assert_eq!(decoded["plain"], json!({ "a": 1, "b": "two", "c": null }));
        }

        #[test]
        fn distinguishes_undefined_no_value_from_a_recorded_null() {
            assert_eq!(stringify_for_storage(None), None);
            assert_eq!(
                stringify_for_storage(Some(&Value::Null)),
                Some("null".to_string())
            );
            assert_eq!(parse_for_storage(None), Ok(None));
            assert_eq!(parse_for_storage(Some("null")), Ok(Some(Value::Null)));
        }

        // Rust port: not ported: "throws on values a durable log cannot
        // represent (cycles)": serde_json::Value cannot hold a cycle.
    }

    // Rust port: extra tests (not in codec.test.ts)

    #[test]
    fn btoa_known_inputs() {
        assert_eq!(bytes_to_base64(b""), "");
        assert_eq!(bytes_to_base64(&[0x4d]), "TQ==");
        assert_eq!(bytes_to_base64(b"Ma"), "TWE=");
        assert_eq!(bytes_to_base64(b"Man"), "TWFu");
        assert_eq!(bytes_to_base64(&[0, 128, 255]), "AID/");
    }

    #[test]
    fn atob_accepts_whitespace_and_missing_padding() {
        assert_eq!(base64_to_bytes(""), Ok(vec![]));
        assert_eq!(base64_to_bytes("TQ=="), Ok(vec![0x4d]));
        assert_eq!(base64_to_bytes("TQ"), Ok(vec![0x4d]));
        assert_eq!(base64_to_bytes(" T\tW\nF\r\u{c}u "), Ok(b"Man".to_vec()));
        assert_eq!(base64_to_bytes("TWE"), Ok(b"Ma".to_vec()));
        // Leftover bits are ignored: "TR" has non-zero trailing bits.
        assert_eq!(base64_to_bytes("TR"), Ok(vec![0x4d]));
    }

    #[test]
    fn atob_rejects_bad_input() {
        let message = "The string to be decoded is not correctly encoded.";
        // Length % 4 == 1, even after removing padding.
        assert_eq!(base64_to_bytes("T"), Err(message.to_string()));
        assert_eq!(base64_to_bytes("TWFuT"), Err(message.to_string()));
        // Characters outside the standard alphabet.
        assert_eq!(base64_to_bytes("TW-u"), Err(message.to_string()));
        assert_eq!(base64_to_bytes("TW_u"), Err(message.to_string()));
        assert_eq!(base64_to_bytes("T\u{e9}Fu"), Err(message.to_string()));
        // `=` is only removed when the length is divisible by 4, and only at the end.
        assert_eq!(base64_to_bytes("TQ="), Err(message.to_string()));
        assert_eq!(base64_to_bytes("T=Fu"), Err(message.to_string()));
        assert_eq!(base64_to_bytes("TQ==="), Err(message.to_string()));
    }

    #[test]
    fn decode_reports_bad_base64() {
        let value = json!({ BINARY_TAG: "Uint8Array", "data": "T" });
        assert_eq!(
            decode_codemode_value(&value),
            Err("The string to be decoded is not correctly encoded.".to_string())
        );
    }

    #[test]
    fn encode_builds_envelope_in_order() {
        let value = encode_codemode_value(BinaryKind::Uint8Array, b"Man");
        assert_eq!(
            stringify_for_codemode(&value),
            r#"{"__codemode_binary_v1__":"Uint8Array","data":"TWFu"}"#
        );
    }

    #[test]
    fn array_buffer_view_decodes_to_uint8_array() {
        let value = encode_codemode_value(BinaryKind::ArrayBufferView, &[9, 8]);
        assert_eq!(value[BINARY_TAG], "ArrayBufferView");
        assert_eq!(
            decode_codemode_value(&value),
            Ok(Some(Binary {
                kind: BinaryKind::Uint8Array,
                bytes: vec![9, 8],
            }))
        );
    }

    #[test]
    fn non_envelopes_decode_to_none() {
        // `data` that is not a string.
        let value = json!({ BINARY_TAG: "Uint8Array", "data": 5 });
        assert_eq!(decode_codemode_value(&value), Ok(None));
        // No `data`, no tag, not an object.
        assert_eq!(
            decode_codemode_value(&json!({ BINARY_TAG: "Uint8Array" })),
            Ok(None)
        );
        assert_eq!(decode_codemode_value(&json!({ "data": "TQ==" })), Ok(None));
        assert_eq!(decode_codemode_value(&json!("TQ==")), Ok(None));
        assert_eq!(decode_codemode_value(&Value::Null), Ok(None));
    }

    #[test]
    fn bigint_envelope_round_trips() {
        let value = encode_bigint("42");
        assert_eq!(
            stringify_for_codemode(&value),
            r#"{"__codemode_bigint_v1__":"42"}"#
        );
        assert_eq!(decode_bigint(&value), Some("42"));
        assert_eq!(decode_bigint(&json!({ BIGINT_TAG: 42 })), None);
        assert_eq!(decode_bigint(&json!(1)), None);
    }

    #[test]
    fn parse_reports_invalid_json() {
        assert!(parse_for_codemode("{").is_err());
        assert!(parse_for_storage(Some("{")).is_err());
    }
}
