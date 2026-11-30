//! Canonical binary forms for wire-sensitive protocol fields.
//!
//! Each wrapper keeps the canonical string for human-readable formats and the
//! exact bytes for binary formats and identity hashing. A malformed legacy
//! value is kept as `Invalid` so one bad row cannot abort a rekey; ingestion
//! rejects it through `is_valid`.

use std::fmt;
use std::ops::Deref;

use base64::Engine as _;
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uuid::Uuid;

use crate::urlx::TinyText;

fn decode_b64(raw: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::prelude::BASE64_URL_SAFE_NO_PAD
        .decode(raw)
        .or_else(|_| base64::prelude::BASE64_STANDARD_NO_PAD.decode(raw))
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(raw))
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(raw))
        .ok()
}

fn encode_std(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn encode_url_nopad(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

enum TextOrBytes {
    Text(TinyText),
    Bytes(Vec<u8>),
}

fn deserialize_string_or_bytes<'de, D>(deserializer: D) -> Result<TextOrBytes, D::Error>
where
    D: Deserializer<'de>,
{
    struct TextVisitor;
    impl Visitor<'_> for TextVisitor {
        type Value = TextOrBytes;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a canonical string or its raw bytes")
        }
        fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
            Ok(TextOrBytes::Text(TinyText::from(v)))
        }
        fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
            Ok(TextOrBytes::Text(TinyText::from(v)))
        }
        fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
            Ok(TextOrBytes::Bytes(v.to_vec()))
        }
    }
    deserializer.deserialize_any(TextVisitor)
}

/// A fixed-length public key with a canonical string spelling.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct CanonicalKey<const N: usize> {
    text: TinyText,
    bytes: Option<[u8; N]>,
    url_safe: bool,
}

impl<const N: usize> CanonicalKey<N> {
    #[must_use]
    pub fn parse(raw: &str, url_safe: bool) -> Self {
        let decoded = decode_b64(raw);
        let bytes = decoded.as_deref().and_then(|b| <[u8; N]>::try_from(b).ok());
        let text = bytes.as_ref().map_or_else(
            || raw.to_owned(),
            |b| {
                if url_safe {
                    encode_url_nopad(b)
                } else {
                    encode_std(b)
                }
            },
        );
        Self {
            text: TinyText::from(text),
            bytes,
            url_safe,
        }
    }

    #[must_use]
    pub fn from_bytes(bytes: [u8; N], url_safe: bool) -> Self {
        let text = if url_safe {
            encode_url_nopad(&bytes)
        } else {
            encode_std(&bytes)
        };
        Self {
            text: TinyText::from(text),
            bytes: Some(bytes),
            url_safe,
        }
    }

    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.bytes.is_some()
    }

    #[must_use]
    pub const fn as_bytes(&self) -> Option<&[u8; N]> {
        self.bytes.as_ref()
    }

    #[must_use]
    pub fn into_bytes(self) -> Option<[u8; N]> {
        self.bytes
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl<const N: usize> Deref for CanonicalKey<N> {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

impl<const N: usize> fmt::Display for CanonicalKey<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl<const N: usize> fmt::Debug for CanonicalKey<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CanonicalKey").field(&self.text).finish()
    }
}

impl<const N: usize> PartialEq<str> for CanonicalKey<N> {
    fn eq(&self, other: &str) -> bool {
        self.text.as_str() == other
    }
}

impl<const N: usize> PartialEq<&str> for CanonicalKey<N> {
    fn eq(&self, other: &&str) -> bool {
        self.text.as_str() == *other
    }
}

impl<const N: usize> PartialEq<String> for CanonicalKey<N> {
    fn eq(&self, other: &String) -> bool {
        self.text.as_str() == other
    }
}

impl<const N: usize> From<String> for CanonicalKey<N> {
    fn from(raw: String) -> Self {
        Self::parse(&raw, false)
    }
}

impl<const N: usize> From<&str> for CanonicalKey<N> {
    fn from(raw: &str) -> Self {
        Self::parse(raw, false)
    }
}

impl<const N: usize> Serialize for CanonicalKey<N> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&self.text)
        } else if let Some(bytes) = self.bytes {
            serializer.serialize_bytes(&bytes)
        } else {
            serializer.serialize_str(&self.text)
        }
    }
}

impl<'de, const N: usize> Deserialize<'de> for CanonicalKey<N> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match deserialize_string_or_bytes(deserializer)? {
            TextOrBytes::Text(raw) => Ok(Self::parse(&raw, false)),
            TextOrBytes::Bytes(bytes) => {
                let bytes = <[u8; N]>::try_from(bytes)
                    .map_err(|_| de::Error::custom("wrong fixed-key byte length"))?;
                Ok(Self {
                    text: TinyText::from(encode_std(&bytes)),
                    bytes: Some(bytes),
                    url_safe: false,
                })
            }
        }
    }
}

/// REALITY public key: 32 bytes, canonical base64url without padding.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct RealityPbk(CanonicalKey<32>);

impl RealityPbk {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        Self(CanonicalKey::parse(raw, true))
    }
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.0.is_valid()
    }
    #[must_use]
    pub const fn as_bytes(&self) -> Option<&[u8; 32]> {
        self.0.as_bytes()
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Deref for RealityPbk {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for RealityPbk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for RealityPbk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RealityPbk").field(&self.0).finish()
    }
}

impl From<String> for RealityPbk {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

impl From<&str> for RealityPbk {
    fn from(raw: &str) -> Self {
        Self::parse(raw)
    }
}

impl Serialize for RealityPbk {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for RealityPbk {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match deserialize_string_or_bytes(d)? {
            TextOrBytes::Text(raw) => Ok(Self::parse(&raw)),
            TextOrBytes::Bytes(bytes) => {
                let bytes = <[u8; 32]>::try_from(bytes)
                    .map_err(|_| de::Error::custom("reality key must be 32 bytes"))?;
                Ok(Self(CanonicalKey::from_bytes(bytes, true)))
            }
        }
    }
}

/// TLS SPKI pin: 32-byte SHA-256 digest, canonical standard base64.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct SpkiPin(CanonicalKey<32>);

impl SpkiPin {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        Self(CanonicalKey::parse(raw, false))
    }
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.0.is_valid()
    }
    #[must_use]
    pub const fn as_bytes(&self) -> Option<&[u8; 32]> {
        self.0.as_bytes()
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Deref for SpkiPin {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for SpkiPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for SpkiPin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SpkiPin").field(&self.0).finish()
    }
}

impl From<String> for SpkiPin {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

impl From<&str> for SpkiPin {
    fn from(raw: &str) -> Self {
        Self::parse(raw)
    }
}

impl Serialize for SpkiPin {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for SpkiPin {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(CanonicalKey::deserialize(d)?))
    }
}

/// REALITY short id: eight bytes, hex, right-padded with zeros.
///
/// The zero id is the empty string; export trims trailing zero bytes, matching
/// mainstream servers' fixed-buffer decode.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ShortId {
    text: TinyText,
    bytes: [u8; 8],
}

impl ShortId {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let decoded = (raw.len() <= 16 && raw.len().is_multiple_of(2))
            .then(|| hex::decode(raw).ok())
            .flatten();
        let Some(decoded) = decoded else {
            return Self {
                text: TinyText::from(raw),
                bytes: [0; 8],
            };
        };
        let mut bytes = [0u8; 8];
        bytes[..decoded.len()].copy_from_slice(&decoded);
        Self {
            text: TinyText::from(minimal_hex(bytes)),
            bytes,
        }
    }

    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.text.len() <= 16
            && self.text.len().is_multiple_of(2)
            && hex::decode(&*self.text).is_ok()
    }

    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.bytes == [0; 8]
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 8] {
        &self.bytes
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

fn minimal_hex(bytes: [u8; 8]) -> String {
    let end = bytes.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    let mut out = String::with_capacity(end * 2);
    for b in &bytes[..end] {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

impl Deref for ShortId {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

impl fmt::Display for ShortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Debug for ShortId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ShortId").field(&self.text).finish()
    }
}

impl From<String> for ShortId {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

impl From<&str> for ShortId {
    fn from(raw: &str) -> Self {
        Self::parse(raw)
    }
}

impl Serialize for ShortId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&self.text)
        } else {
            serializer.serialize_bytes(&self.bytes)
        }
    }
}

impl<'de> Deserialize<'de> for ShortId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match deserialize_string_or_bytes(d)? {
            TextOrBytes::Text(raw) => Ok(Self::parse(&raw)),
            TextOrBytes::Bytes(bytes) => {
                let bytes = <[u8; 8]>::try_from(bytes)
                    .map_err(|_| de::Error::custom("short id must be 8 bytes"))?;
                Ok(Self {
                    text: TinyText::from(minimal_hex(bytes)),
                    bytes,
                })
            }
        }
    }
}

/// REALITY ML-DSA-65 verification key: 1952 bytes, canonical base64url.
#[derive(Clone, PartialEq, Eq)]
pub struct Mldsa65Verify {
    text: TinyText,
    bytes: Option<Box<[u8; 1952]>>,
}

impl Mldsa65Verify {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        let bytes =
            decode_b64(raw).and_then(|v| <Box<[u8; 1952]>>::try_from(v.into_boxed_slice()).ok());
        let text = bytes
            .as_deref()
            .map_or_else(|| raw.to_owned(), |b| encode_url_nopad(b));
        Self {
            text: TinyText::from(text),
            bytes,
        }
    }
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.bytes.is_some()
    }
    #[must_use]
    pub fn as_bytes(&self) -> Option<&[u8; 1952]> {
        self.bytes.as_deref()
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl Deref for Mldsa65Verify {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

impl fmt::Display for Mldsa65Verify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Debug for Mldsa65Verify {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Mldsa65Verify").field(&self.text).finish()
    }
}

impl From<String> for Mldsa65Verify {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

impl From<&str> for Mldsa65Verify {
    fn from(raw: &str) -> Self {
        Self::parse(raw)
    }
}

impl Serialize for Mldsa65Verify {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&self.text)
        } else if let Some(bytes) = &self.bytes {
            serializer.serialize_bytes(bytes.as_slice())
        } else {
            serializer.serialize_str(&self.text)
        }
    }
}

impl<'de> Deserialize<'de> for Mldsa65Verify {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match deserialize_string_or_bytes(d)? {
            TextOrBytes::Text(raw) => Ok(Self::parse(&raw)),
            TextOrBytes::Bytes(bytes) => {
                let bytes = <Box<[u8; 1952]>>::try_from(bytes.into_boxed_slice())
                    .map_err(|_| de::Error::custom("mldsa65 key must be 1952 bytes"))?;
                Ok(Self {
                    text: TinyText::from(encode_url_nopad(bytes.as_slice())),
                    bytes: Some(bytes),
                })
            }
        }
    }
}

/// `WireGuard` key: 32 bytes, canonical standard base64.
///
/// Xray accepts a 64-hex dialect as well; both spellings canonicalize to the
/// same standard-base64 key.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct WireguardKey(CanonicalKey<32>);

impl WireguardKey {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        if raw.len() == 64
            && let Ok(bytes) = hex::decode(raw)
            && let Ok(bytes) = <[u8; 32]>::try_from(bytes)
        {
            return Self(CanonicalKey::from_bytes(bytes, false));
        }
        Self(CanonicalKey::parse(raw, false))
    }
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.0.is_valid()
    }
    #[must_use]
    pub const fn as_bytes(&self) -> Option<&[u8; 32]> {
        self.0.as_bytes()
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl Deref for WireguardKey {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl fmt::Display for WireguardKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl fmt::Debug for WireguardKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("WireguardKey").field(&self.0).finish()
    }
}

impl PartialEq<str> for WireguardKey {
    fn eq(&self, other: &str) -> bool {
        self.0.as_str() == other
    }
}

impl PartialEq<&str> for WireguardKey {
    fn eq(&self, other: &&str) -> bool {
        self.0.as_str() == *other
    }
}

impl From<String> for WireguardKey {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

impl From<&str> for WireguardKey {
    fn from(raw: &str) -> Self {
        Self::parse(raw)
    }
}

impl Serialize for WireguardKey {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for WireguardKey {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match deserialize_string_or_bytes(d)? {
            TextOrBytes::Text(raw) => Ok(Self::parse(&raw)),
            TextOrBytes::Bytes(bytes) => {
                let bytes = <[u8; 32]>::try_from(bytes)
                    .map_err(|_| de::Error::custom("wireguard key must be 32 bytes"))?;
                Ok(Self(CanonicalKey::from_bytes(bytes, false)))
            }
        }
    }
}

/// A UUID credential that keeps malformed legacy spellings.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct UuidText {
    text: TinyText,
    uuid: Option<Uuid>,
}

impl UuidText {
    #[must_use]
    pub fn parse(raw: &str) -> Self {
        Uuid::parse_str(raw).map_or_else(
            |_| Self {
                text: TinyText::from(raw),
                uuid: None,
            },
            |uuid| Self {
                text: TinyText::from(uuid.to_string()),
                uuid: Some(uuid),
            },
        )
    }

    #[must_use]
    pub fn from_uuid(uuid: Uuid) -> Self {
        Self {
            text: TinyText::from(uuid.to_string()),
            uuid: Some(uuid),
        }
    }

    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.uuid.is_some()
    }

    #[must_use]
    pub const fn as_uuid(&self) -> Option<Uuid> {
        self.uuid
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    pub fn clear(&mut self) {
        self.text = TinyText::from("");
        self.uuid = None;
    }
}

impl Deref for UuidText {
    type Target = str;
    fn deref(&self) -> &Self::Target {
        &self.text
    }
}

impl fmt::Display for UuidText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl fmt::Debug for UuidText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("UuidText").field(&self.text).finish()
    }
}

impl From<String> for UuidText {
    fn from(raw: String) -> Self {
        Self::parse(&raw)
    }
}

impl From<&str> for UuidText {
    fn from(raw: &str) -> Self {
        Self::parse(raw)
    }
}

impl PartialEq<str> for UuidText {
    fn eq(&self, other: &str) -> bool {
        self.text.as_str() == other
    }
}

impl PartialEq<&str> for UuidText {
    fn eq(&self, other: &&str) -> bool {
        self.text.as_str() == *other
    }
}

impl PartialEq<String> for UuidText {
    fn eq(&self, other: &String) -> bool {
        self.text.as_str() == other
    }
}

impl From<Uuid> for UuidText {
    fn from(uuid: Uuid) -> Self {
        Self::from_uuid(uuid)
    }
}

impl Serialize for UuidText {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if serializer.is_human_readable() {
            serializer.serialize_str(&self.text)
        } else if let Some(uuid) = self.uuid {
            serializer.serialize_bytes(uuid.as_bytes())
        } else {
            serializer.serialize_str(&self.text)
        }
    }
}

impl<'de> Deserialize<'de> for UuidText {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match deserialize_string_or_bytes(d)? {
            TextOrBytes::Text(raw) => Ok(Self::parse(&raw)),
            TextOrBytes::Bytes(bytes) => {
                let uuid = Uuid::from_slice(&bytes)
                    .map_err(|_| de::Error::custom("uuid must be 16 bytes"))?;
                Ok(Self::from_uuid(uuid))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pbk_hex() -> [u8; 32] {
        let mut b = [0u8; 32];
        for (i, v) in b.iter_mut().enumerate() {
            *v = u8::try_from(i).expect("fits");
        }
        b
    }

    #[test]
    fn pbk_accepts_padded_and_unpadded_spellings() {
        let raw = pbk_hex();
        let padded = base64::engine::general_purpose::URL_SAFE.encode(raw);
        let bare = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        assert_eq!(
            RealityPbk::parse(&padded).as_bytes(),
            RealityPbk::parse(&bare).as_bytes()
        );
        assert_eq!(RealityPbk::parse(&padded).as_str(), bare);
    }

    #[test]
    fn short_id_collapses_trailing_zeroes() {
        assert_eq!(ShortId::parse("01"), ShortId::parse("0100"));
        assert_eq!(ShortId::parse("AB"), ShortId::parse("ab"));
        assert_eq!(ShortId::parse("ab").as_str(), "ab");
        assert!(ShortId::parse("").is_zero());
    }

    #[test]
    fn short_id_rejects_odd_and_oversized() {
        assert!(!ShortId::parse("abc").is_valid());
        assert!(!ShortId::parse("001122334455667788").is_valid());
        assert!(!ShortId::parse("zz").is_valid());
    }

    #[test]
    fn pin_accepts_standard_and_urlsafe() {
        let raw = [0xABu8; 32];
        let std = base64::engine::general_purpose::STANDARD.encode(raw);
        let url = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        assert_eq!(
            SpkiPin::parse(&std).as_bytes(),
            SpkiPin::parse(&url).as_bytes()
        );
    }

    #[test]
    fn uuid_is_lowercase_and_keeps_invalid_text() {
        assert_eq!(
            UuidText::parse("B831381D-6324-4D53-AD4F-8CDA48B30811").as_str(),
            "b831381d-6324-4d53-ad4f-8cda48b30811"
        );
        assert!(!UuidText::parse("not-a-uuid").is_valid());
        assert_eq!(UuidText::parse("not-a-uuid").as_str(), "not-a-uuid");
    }

    #[test]
    fn json_round_trip_and_invalid_arms() {
        let json = serde_json::to_string(&RealityPbk::parse("!!not-base64!!")).expect("json");
        assert_eq!(
            serde_json::from_str::<RealityPbk>(&json)
                .expect("invalid survives")
                .as_str(),
            "!!not-base64!!"
        );
        assert!(!RealityPbk::parse("Zm9v").is_valid());
        assert!(!SpkiPin::parse("Zm9v").is_valid());
        assert!(!Mldsa65Verify::parse("Zm9v").is_valid());
        assert!(!Mldsa65Verify::parse(&"A".repeat(2600)).is_valid());
    }

    #[test]
    fn wireguard_accepts_64_hex_and_base64() {
        let raw = [0x11u8; 32];
        let hex = hex::encode(raw);
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw);
        assert_eq!(
            WireguardKey::parse(&hex).as_bytes(),
            WireguardKey::parse(&b64).as_bytes()
        );
        assert_eq!(WireguardKey::parse(&hex).as_str(), b64);
        assert_eq!(
            serde_json::from_str::<WireguardKey>(&format!("\"{hex}\"")).expect("json hex"),
            WireguardKey::parse(&hex)
        );
    }

    #[test]
    fn binary_round_trip_uses_raw_bytes() {
        let pbk =
            RealityPbk::parse(&base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pbk_hex()));
        let bytes = rmp_serde::to_vec_named(&pbk).expect("encode");
        assert_eq!(bytes.len(), 34, "rmp bin8 header + 32 raw key bytes");
        assert_eq!(
            rmp_serde::from_slice::<RealityPbk>(&bytes).expect("decode"),
            pbk
        );
    }
}
