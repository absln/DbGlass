//! Connection import/export.
//!
//! The export is one JSON bundle (`format` / `version` header, the tree's groups, every connection's
//! fields), with the passwords XChaCha20-Poly1305-encrypted with the app's built-in key when the
//! export carries them.
//!
//! Import additionally reads Navicat's `*.ncx` export: XML whose `<Connection …/>` attributes carry
//! the fields, with the password hex-encoded AES-128-CBC (Navicat 12+) or Blowfish (Navicat 11).
//! The two are told apart by the first non-space character (`<` is XML).

use std::collections::BTreeMap;

use aes::Aes128;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use chacha20poly1305::aead::{Aead, Generate, KeyInit as _};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use dbglass_core::{
    ConnectionOptions, ConnectionProfile, TlsMode, TunnelAuth, TunnelKind, TunnelLayer,
};
use serde::{Deserialize, Serialize};

use crate::GroupEntry;

/// The `format` marker written into a bundle.
pub const DBGLASS_FORMAT: &str = "dbglass-connections";
/// The bundle schema version.
pub const DBGLASS_VERSION: u32 = 1;
/// The default file name offered by the export dialog.
pub const DBGLASS_FILE_NAME: &str = "dbglass-connections.json";

/// Navicat 12+'s password key/IV (AES-128-CBC).
const NAVICAT_KEY: &[u8; 16] = b"libcckeylibcckey";
const NAVICAT_IV: &[u8; 16] = b"libcciv libcciv ";
/// Navicat 11's Blowfish key seed; its key is `SHA1` of this string.
const NAVICAT_V1_KEY_SEED: &[u8] = b"3DC5CA39";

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

/// Parse an imported file, decrypting the passwords it protects. The shape decides the reader:
/// Navicat's XML starts with `<`, everything else is this app's own JSON bundle.
pub fn parse(content: &str) -> Result<ParsedConnections, TransferError> {
    if content.trim_start().starts_with('<') {
        return parse_navicat(content);
    }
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

/// Read Navicat's `*.ncx` export: every `<Connection>` element is one connection. Entries whose
/// engine this app has no driver for are skipped.
fn parse_navicat(content: &str) -> Result<ParsedConnections, TransferError> {
    let mut reader = quick_xml::Reader::from_str(content);
    reader.config_mut().trim_text(true);

    let mut parsed = ParsedConnections::default();
    loop {
        match reader.read_event() {
            Err(error) => return Err(TransferError::Parse(format!("invalid XML: {error}"))),
            Ok(quick_xml::events::Event::Eof) => break,
            Ok(quick_xml::events::Event::Start(element))
            | Ok(quick_xml::events::Event::Empty(element)) => {
                if !element.name().as_ref().eq_ignore_ascii_case(b"Connection") {
                    continue;
                }
                let mut values: BTreeMap<String, String> = BTreeMap::new();
                for attribute in element.attributes().flatten() {
                    let key = normalize_key(&String::from_utf8_lossy(attribute.key.as_ref()));
                    let value = attribute
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map(|value| value.into_owned())
                        .unwrap_or_default();
                    values.insert(key, value);
                }
                if let Some((connection, password_failed)) = navicat_connection(&values) {
                    if password_failed {
                        parsed.passwords_failed += 1;
                    }
                    parsed.connections.push(connection);
                }
            }
            _ => {}
        }
    }
    Ok(parsed)
}

/// Map one Navicat `<Connection>`'s normalized attributes onto a transfer entry plus whether a
/// password was present but could not be decrypted. `None` when the engine has no driver here.
fn navicat_connection(values: &BTreeMap<String, String>) -> Option<(TransferConnection, bool)> {
    let raw_type = pick(
        values,
        &[
            "conntype",
            "databasetype",
            "driver",
            "dbtype",
            "connectiontype",
            "type",
        ],
    )
    .unwrap_or_default();
    let port = pick(values, &["port", "serverport"])
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0);
    let driver = navicat_driver(&raw_type, port)?;

    let name = pick(
        values,
        &["connectionname", "name", "connname", "caption", "title"],
    )
    .filter(|name| !name.trim().is_empty())
    .unwrap_or_else(|| driver.to_string());

    let mut options: BTreeMap<String, String> = BTreeMap::new();
    let mut settings = ConnectionOptions::default();

    let host;
    let username;
    let mut database;
    if driver == "sqlite" {
        // A file engine stores its path in the profile's database field.
        let file = pick(
            values,
            &[
                "databasefile",
                "databasefilename",
                "filename",
                "filepath",
                "databasepath",
                "dbfile",
                "sqlitepath",
                "path",
                "database",
            ],
        )
        .unwrap_or_default();
        host = String::new();
        username = String::new();
        database = Some(file);
    } else {
        host = pick(
            values,
            &["host", "server", "hostname", "serverhost", "address"],
        )
        .unwrap_or_default();
        username = pick(values, &["username", "user", "uid"]).unwrap_or_default();
        database = pick(
            values,
            &[
                "database",
                "databasename",
                "initialdatabase",
                "servicename",
                "schema",
            ],
        )
        .filter(|value| !value.is_empty());
        if driver == "oracle" {
            if let Some(sid) = pick(values, &["sid"]).filter(|value| !value.is_empty()) {
                database = Some(sid);
                options.insert("oracle.connect_type".to_string(), "sid".to_string());
            } else {
                options.insert("oracle.connect_type".to_string(), "service".to_string());
            }
        }
    }

    let raw_password = pick(values, &["password"]).unwrap_or_default();
    let password = decrypt_navicat_password(&raw_password).filter(|password| !password.is_empty());
    let password_failed = !raw_password.trim().is_empty() && password.is_none();

    if truthy(pick(values, &["ssl", "usessl"]).as_deref()) {
        settings.tls.mode = TlsMode::Preferred;
    }
    if let Some(layer) = navicat_tunnel(values) {
        settings.tunnel.push(layer);
    }

    Some((
        TransferConnection {
            id: None,
            name,
            driver: driver.to_string(),
            host,
            port: port.unwrap_or(0),
            username,
            database,
            options,
            settings,
            password,
            color: None,
        },
        password_failed,
    ))
}

/// Navicat's numeric `ConnType` values, plus the engine names newer exports carry.
fn navicat_driver(raw_type: &str, port: Option<u16>) -> Option<&'static str> {
    match normalize_key(raw_type).as_str() {
        "1" => Some("mysql"),
        "2" => Some("postgresql"),
        "3" => Some("sqlite"),
        "4" => Some("oracle"),
        "5" => Some("mariadb"),
        "7" => Some("sqlserver"),
        "" => None,
        key => {
            if key.contains("mariadb") {
                Some("mariadb")
            } else if key.contains("mysql") {
                Some("mysql")
            } else if key.contains("postgres") {
                Some("postgresql")
            } else if key.contains("sqlite") {
                Some("sqlite")
            } else if key.contains("sqlserver") || key.contains("mssql") {
                Some("sqlserver")
            } else if key.contains("oracle") {
                Some("oracle")
            } else if key.contains("odbc") {
                Some("odbc")
            } else {
                port.and_then(|port| match port {
                    3306 => Some("mysql"),
                    5432 => Some("postgresql"),
                    1433 => Some("sqlserver"),
                    1521 => Some("oracle"),
                    _ => None,
                })
            }
        }
    }
}

fn navicat_tunnel(values: &BTreeMap<String, String>) -> Option<TunnelLayer> {
    let enabled = truthy(
        pick(
            values,
            &[
                "ssh",
                "usessh",
                "sshenabled",
                "enablessh",
                "usesshtunnel",
                "sshtunnelenabled",
            ],
        )
        .as_deref(),
    );
    if !enabled {
        return None;
    }
    let host = pick(values, &["sshhost", "sshtunnelhost", "tunnelhost"])?;
    let username = pick(
        values,
        &[
            "sshusername",
            "sshuser",
            "sshtunnelusername",
            "sshtunneluser",
            "tunnelusername",
        ],
    )?;
    if host.is_empty() || username.is_empty() {
        return None;
    }
    let auth_value = normalize_key(
        &pick(
            values,
            &[
                "sshauthenmethod",
                "sshauthmethod",
                "sshauthenticationmethod",
                "sshauthentication",
                "sshauth",
            ],
        )
        .unwrap_or_default(),
    );
    let key_path = pick(
        values,
        &[
            "sshprivatekey",
            "sshkeyfile",
            "sshkeypath",
            "sshidentityfile",
            "sshtunnelprivatekey",
        ],
    )
    .unwrap_or_default();
    let uses_key =
        auth_value.contains("key") || (!auth_value.contains("password") && !key_path.is_empty());
    let password = if uses_key {
        String::new()
    } else {
        pick(values, &["sshpassword", "sshtunnelpassword"])
            .as_deref()
            .and_then(decrypt_navicat_password)
            .unwrap_or_default()
    };
    let port = pick(values, &["sshport", "sshtunnelport", "tunnelport"])
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|port| *port > 0)
        .unwrap_or(22);
    Some(TunnelLayer {
        kind: TunnelKind::Ssh,
        host,
        port,
        username,
        password,
        key_path: if uses_key { key_path } else { String::new() },
        auth: if uses_key {
            TunnelAuth::KeyFile
        } else {
            TunnelAuth::Password
        },
    })
}

/// Decrypt a Navicat password field. Navicat 11 and 12+ use different ciphers, so both are tried:
/// AES-128-CBC first (12+, where the hex is a whole number of 16-byte blocks), then Blowfish (11,
/// where the ciphertext matches the password length). A result that is not valid UTF-8 or holds a
/// control character is rejected, so a wrong cipher choice cannot silently yield garbage.
fn decrypt_navicat_password(value: &str) -> Option<String> {
    let ciphertext = hex::decode(value.trim())
        .ok()
        .filter(|bytes| !bytes.is_empty())?;
    if ciphertext.len() % 16 == 0
        && let Some(password) = decrypt_navicat_v2(&ciphertext)
        && plausible_password(&password)
    {
        return Some(password);
    }
    decrypt_navicat_v1(&ciphertext).filter(|password| plausible_password(password))
}

/// Navicat 12+: AES-128-CBC with the fixed key/IV above.
fn decrypt_navicat_v2(ciphertext: &[u8]) -> Option<String> {
    let plaintext = cbc::Decryptor::<Aes128>::new(NAVICAT_KEY.into(), NAVICAT_IV.into())
        .decrypt_padded_vec_mut::<Pkcs7>(ciphertext)
        .ok()?;
    String::from_utf8(plaintext).ok()
}

/// Navicat 11: Blowfish chained over ECB blocks. The key is `SHA1("3DC5CA39")` and the IV is the
/// encryption of an all-`0xFF` block.
fn decrypt_navicat_v1(ciphertext: &[u8]) -> Option<String> {
    use blowfish::Blowfish;
    use blowfish::cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit};
    use sha1::Digest as _;

    let mut hasher = sha1::Sha1::new();
    hasher.update(NAVICAT_V1_KEY_SEED);
    let cipher: Blowfish = Blowfish::new_from_slice(&hasher.finalize()).ok()?;
    let block = |value: [u8; 8], decrypt: bool| -> [u8; 8] {
        let mut bytes = Block::<Blowfish>::from(value);
        if decrypt {
            cipher.decrypt_block(&mut bytes);
        } else {
            cipher.encrypt_block(&mut bytes);
        }
        bytes.into()
    };

    let mut current = block([0xff; 8], false);
    let rounds = ciphertext.len() / 8;
    let mut plaintext = Vec::with_capacity(ciphertext.len());
    let (blocks, _) = ciphertext[..rounds * 8].as_chunks::<8>();
    for chunk in blocks {
        let mut decrypted = block(*chunk, true);
        for (index, byte) in chunk.iter().enumerate() {
            decrypted[index] ^= current[index];
            current[index] ^= byte;
        }
        plaintext.extend_from_slice(&decrypted);
    }
    let leftover = &ciphertext[rounds * 8..];
    if !leftover.is_empty() {
        current = block(current, false);
        plaintext.extend(leftover.iter().enumerate().map(|(i, b)| b ^ current[i]));
    }
    String::from_utf8(plaintext).ok()
}

/// Whether a decrypted password looks like real text: invalid UTF-8 is already rejected by
/// [`String::from_utf8`], and this additionally rejects control characters.
fn plausible_password(password: &str) -> bool {
    !password.is_empty() && !password.chars().any(char::is_control)
}

/// Lower-case a key and drop every non-alphanumeric character, so `SSH_Host`, `sshHost` and
/// `ssh host` all collapse to `sshhost`.
fn normalize_key(value: &str) -> String {
    value
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// The first non-empty value among `keys`, trimmed.
fn pick(values: &BTreeMap<String, String>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| values.get(*key))
        .map(|value| value.trim())
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

/// Interpret a Navicat boolean flag (`1`/`true`/`yes`/`on`/`checked`).
fn truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "y" | "on" | "checked"
        )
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
    use cbc::cipher::BlockEncryptMut;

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

    /// Encrypt like Navicat 12+: AES-128-CBC + PKCS7, hex-encoded (upper-case).
    fn encrypt_navicat(password: &str) -> String {
        type Enc = cbc::Encryptor<Aes128>;
        hex::encode_upper(
            Enc::new(NAVICAT_KEY.into(), NAVICAT_IV.into())
                .encrypt_padded_vec_mut::<cbc::cipher::block_padding::Pkcs7>(password.as_bytes()),
        )
    }

    #[test]
    fn navicat_decrypts_password_and_maps_fields() {
        let password = encrypt_navicat("db-secret");
        let text = format!(
            r#"<Connections>
  <Connection ConnType="MYSQL" ConnectionName="prod" Host="10.0.0.1" Port="3307" UserName="root" Password="{password}" Database="app"/>
</Connections>"#
        );
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed.connections.len(), 1);
        let connection = &parsed.connections[0];
        assert_eq!(connection.name, "prod");
        assert_eq!(connection.driver, "mysql");
        assert_eq!(connection.host, "10.0.0.1");
        assert_eq!(connection.port, 3307);
        assert_eq!(connection.username, "root");
        assert_eq!(connection.database, Some("app".to_string()));
        assert_eq!(connection.password, Some("db-secret".to_string()));
        assert_eq!(parsed.passwords_failed, 0);
    }

    #[test]
    fn navicat_v1_and_v2_match_reference_samples() {
        // Both samples come from `how-does-navicat-encrypt-password` and decode to the same string.
        assert_eq!(
            decrypt_navicat_password("B75D320B6211468D63EB3B67C9E85933").as_deref(),
            Some("This is a test"),
            "Navicat 12+ (AES)"
        );
        assert_eq!(
            decrypt_navicat_password("0EA71F51DD37BFB60CCBA219BE3A").as_deref(),
            Some("This is a test"),
            "Navicat 11 (Blowfish)"
        );
    }

    #[test]
    fn navicat_sqlite_path_and_missing_password() {
        let text = r#"<Connections>
  <Connection ConnType="SQLite" Name="local" DatabaseFile="C:\data\demo.db"/>
  <Connection ConnType="POSTGRESQL" Name="pg" Host="db" Port="5432"/>
</Connections>"#;
        let parsed = parse(text).unwrap();
        assert_eq!(parsed.connections.len(), 2);
        assert_eq!(parsed.connections[0].driver, "sqlite");
        assert_eq!(
            parsed.connections[0].database,
            Some("C:\\data\\demo.db".to_string())
        );
        assert!(parsed.connections[0].host.is_empty());
        assert_eq!(parsed.connections[1].driver, "postgresql");
        assert_eq!(parsed.connections[1].password, None);
    }

    #[test]
    fn navicat_skips_unsupported_engines() {
        let text = r#"<Connections>
  <Connection ConnType="MONGODB" Name="mongo" Host="localhost" Port="27017"/>
  <Connection ConnType="ORACLE" Name="ora" Host="db" Port="1521" Database="ORCL"/>
</Connections>"#;
        let parsed = parse(text).unwrap();
        assert_eq!(parsed.connections.len(), 1);
        assert_eq!(parsed.connections[0].driver, "oracle");
        assert_eq!(
            parsed.connections[0].options.get("oracle.connect_type"),
            Some(&"service".to_string())
        );
    }

    #[test]
    fn navicat_maps_ssh_tunnel() {
        let ssh_password = encrypt_navicat("ssh-secret");
        let text = format!(
            r#"<Connections>
  <Connection ConnType="MYSQL" Name="t" Host="db" SSH="true" SSH_Host="jump" SSH_Port="2202" SSH_UserName="deploy" SSH_AuthenMethod="PASSWORD" SSH_Password="{ssh_password}"/>
</Connections>"#
        );
        let parsed = parse(&text).unwrap();
        let tunnel = &parsed.connections[0].settings.tunnel;
        assert_eq!(tunnel.len(), 1);
        assert_eq!(tunnel[0].host, "jump");
        assert_eq!(tunnel[0].port, 2202);
        assert_eq!(tunnel[0].username, "deploy");
        assert_eq!(tunnel[0].password, "ssh-secret");
        assert_eq!(tunnel[0].auth, TunnelAuth::Password);
    }
}
