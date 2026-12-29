//! Connection import/export: one JSON bundle (`format` / `version` header, the tree's groups, every
//! connection's fields). Passwords are XChaCha20-Poly1305-encrypted with the app's built-in key
//! when the export carries them.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use chacha20poly1305::aead::{Aead, Generate, KeyInit as _};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use dbglass_core::{ConnectionOptions, ConnectionProfile};
use serde::{Deserialize, Serialize};

use crate::GroupEntry;

/// The `format` marker written into a bundle.
pub const DBGLASS_FORMAT: &str = "dbglass-connections";
/// The bundle schema version.
pub const DBGLASS_VERSION: u32 = 1;
/// The default file name offered by the export dialog.
pub const DBGLASS_FILE_NAME: &str = "dbglass-connections.json";

/// One connection as read from (or written to) a bundle, mapped 1:1 onto [`ConnectionProfile`]
/// apart from `driver` (a [`DriverId`](dbglass_core::DriverId) string) and the password.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransferConnection {
    /// The source profile id, so an import can rebuild the tree's groups and ordering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub driver: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    #[serde(
        default,
        skip_serializing_if = "is_zero",
        deserialize_with = "port_from_any"
    )]
    pub port: u16,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub username: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub options: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "ConnectionOptions::is_default")]
    pub settings: ConnectionOptions,
    /// The plaintext password, or the encrypted token while inside a file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// The optional environment colour id (`red`/`yellow`/`green`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
}

/// How a bundle protects the passwords it carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasswordProtection {
    /// Passwords are absent or plaintext.
    #[default]
    None,
    /// Passwords are XChaCha20-Poly1305-encrypted with the app's built-in key.
    Builtin,
}

/// A bundle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionsFile {
    pub format: String,
    pub version: u32,
    #[serde(default)]
    pub password_protection: PasswordProtection,
    /// The tree layout, restricted to the exported connections. Empty for a flat bundle.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<GroupEntry>,
    #[serde(default)]
    pub connections: Vec<TransferConnection>,
}

/// A parsed bundle and the number of passwords that could not be decrypted.
#[derive(Debug, Clone, Default)]
pub struct ParsedConnections {
    pub connections: Vec<TransferConnection>,
    pub groups: Vec<GroupEntry>,
    pub passwords_failed: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum TransferError {
    #[error("could not parse the connection file: {0}")]
    Parse(String),
}

/// Parse an exported bundle, decrypting the passwords it protects.
pub fn parse(content: &str) -> Result<ParsedConnections, TransferError> {
    let mut file: ConnectionsFile =
        serde_json::from_str(content).map_err(|error| TransferError::Parse(error.to_string()))?;
    if file.format != DBGLASS_FORMAT {
        return Err(TransferError::Parse(format!(
            "unexpected format \"{}\"",
            file.format
        )));
    }
    let mut passwords_failed = 0;
    if file.password_protection == PasswordProtection::Builtin {
        for connection in &mut file.connections {
            if let Some(token) = connection.password.take() {
                match decrypt_password(&token) {
                    Some(password) => connection.password = Some(password),
                    None => passwords_failed += 1,
                }
            }
        }
    }
    Ok(ParsedConnections {
        connections: file.connections,
        groups: file.groups,
        passwords_failed,
    })
}

/// Build a bundle from export-ready connections and the tree layout (groups and ordering).
pub fn build_dbglass_file(
    connections: Vec<TransferConnection>,
    groups: Vec<GroupEntry>,
) -> ConnectionsFile {
    ConnectionsFile {
        format: DBGLASS_FORMAT.to_string(),
        version: DBGLASS_VERSION,
        password_protection: PasswordProtection::None,
        groups,
        connections,
    }
}

/// Serialize a bundle as pretty JSON, encrypting the passwords it carries and flagging the file so
/// the importer knows to decrypt them.
pub fn serialize_dbglass(file: &ConnectionsFile) -> Result<String, TransferError> {
    let mut file = file.clone();
    let mut encrypted = false;
    for connection in &mut file.connections {
        if let Some(password) = connection.password.take()
            && !password.is_empty()
        {
            connection.password = Some(encrypt_password(&password)?);
            encrypted = true;
        }
    }
    if encrypted {
        file.password_protection = PasswordProtection::Builtin;
    }
    serde_json::to_string_pretty(&file).map_err(|error| TransferError::Parse(error.to_string()))
}

/// Build a [`ConnectionProfile`] from a transfer entry under a fresh id and a deduplicated name.
pub fn to_profile(connection: &TransferConnection, id: String, name: String) -> ConnectionProfile {
    ConnectionProfile {
        id,
        name,
        driver: dbglass_core::DriverId::new(connection.driver.clone()),
        host: connection.host.clone(),
        port: connection.port,
        username: connection.username.clone(),
        database: connection.database.clone(),
        options: connection.options.clone(),
        settings: connection.settings.clone(),
    }
}

/// The fixed key for the exported file's passwords. Not a secret: it only keeps them out of plain
/// sight, not a passphrase substitute.
const PASSWORD_KEY: [u8; 32] = [
    0x72, 0x75, 0x73, 0x74, 0x67, 0x72, 0x69, 0x64, 0x2d, 0x63, 0x6f, 0x6e, 0x6e, 0x65, 0x63, 0x74,
    0x69, 0x6f, 0x6e, 0x73, 0x2d, 0x76, 0x31, 0x2d, 0x78, 0x63, 0x68, 0x61, 0x32, 0x30, 0x70, 0x79,
];
/// XChaCha20-Poly1305 nonce length.
const NONCE_LEN: usize = 24;

fn password_cipher() -> XChaCha20Poly1305 {
    XChaCha20Poly1305::new_from_slice(&PASSWORD_KEY).expect("the export key is a valid 32-byte key")
}

/// Encrypt one password for the exported file: `base64(nonce || ciphertext || tag)`.
fn encrypt_password(plaintext: &str) -> Result<String, TransferError> {
    let nonce = XNonce::generate();
    let ciphertext = password_cipher()
        .encrypt(&nonce, plaintext.as_bytes())
        .map_err(|_| TransferError::Parse("could not encrypt a password".to_string()))?;
    let mut blob = nonce.as_slice().to_vec();
    blob.extend_from_slice(&ciphertext);
    Ok(STANDARD.encode(blob))
}

/// Decrypt one password from an exported file; `None` when it is not a valid protected value.
fn decrypt_password(encoded: &str) -> Option<String> {
    let blob = STANDARD.decode(encoded).ok()?;
    if blob.len() <= NONCE_LEN {
        return None;
    }
    let nonce = XNonce::try_from(&blob[..NONCE_LEN]).ok()?;
    let plaintext = password_cipher().decrypt(&nonce, &blob[NONCE_LEN..]).ok()?;
    String::from_utf8(plaintext).ok()
}

fn is_zero(value: &u16) -> bool {
    *value == 0
}

/// Accept both a JSON number and a numeric string for `port`.
fn port_from_any<'de, D>(deserializer: D) -> Result<u16, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .or_else(|| value.as_str().and_then(|value| value.trim().parse().ok()))
        .unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ConnectionGroup;

    fn sample(name: &str, driver: &str, port: u16) -> TransferConnection {
        TransferConnection {
            id: Some(format!("conn-{name}")),
            name: name.to_string(),
            driver: driver.to_string(),
            host: "db".to_string(),
            port,
            username: "root".to_string(),
            database: None,
            options: BTreeMap::new(),
            settings: ConnectionOptions::default(),
            password: None,
            color: None,
        }
    }

    #[test]
    fn bundle_round_trips_with_groups_and_protected_password() {
        let groups = vec![
            GroupEntry::Group(ConnectionGroup {
                id: 7,
                name: "Prod".to_string(),
                expanded: true,
                children: vec![
                    GroupEntry::Connection("conn-conn-a".to_string()),
                    GroupEntry::Connection("conn-conn-b".to_string()),
                ],
            }),
            GroupEntry::Connection("conn-conn-c".to_string()),
        ];
        let mut first = sample("a", "mysql", 3306);
        first.database = Some("app".to_string());
        first.password = Some("secret".to_string());
        first.color = Some("red".to_string());
        let file = build_dbglass_file(
            vec![
                first,
                sample("b", "sqlite", 0),
                sample("c", "postgresql", 5432),
            ],
            groups.clone(),
        );
        let text = serialize_dbglass(&file).unwrap();
        // The password never appears in plaintext, but the rest of the file is readable JSON.
        assert!(!text.contains("secret"), "password must not be plaintext");
        assert!(text.contains("\"password_protection\""));
        assert!(text.contains("\"builtin\""));

        let parsed = parse(&text).unwrap();
        assert_eq!(parsed.connections, file.connections);
        assert_eq!(parsed.groups, groups);
        assert_eq!(parsed.passwords_failed, 0);
    }

    #[test]
    fn bundle_without_password_stays_password_free() {
        let file = build_dbglass_file(vec![sample("a", "postgresql", 5432)], Vec::new());
        let text = serialize_dbglass(&file).unwrap();
        assert!(text.contains("\"password_protection\": \"none\""));
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed.connections[0].password, None);
        assert_eq!(parsed.passwords_failed, 0);
    }

    #[test]
    fn a_password_that_cannot_be_decrypted_is_reported() {
        let text = r#"{"format":"dbglass-connections","version":1,"password_protection":"builtin","connections":[{"name":"A","driver":"mysql","password":"not-a-valid-token"}]}"#;
        let parsed = parse(text).unwrap();
        assert_eq!(parsed.connections[0].password, None);
        assert_eq!(parsed.passwords_failed, 1);
    }

    #[test]
    fn a_foreign_format_is_rejected() {
        let text = r#"{"format":"other","version":1,"connections":[]}"#;
        assert!(parse(text).is_err());
    }
}
