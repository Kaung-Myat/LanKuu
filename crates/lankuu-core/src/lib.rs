use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use x25519_dalek::{PublicKey, StaticSecret};

pub mod network;

pub const MAGIC: &[u8; 8] = b"LANKUU04";
pub const HANDSHAKE_PUBLIC_BYTES: usize = 32;
pub const HANDSHAKE_MAC_BYTES: usize = 32;
pub const DEFAULT_TRANSFER_PORT: u16 = 45_454;
pub const DISCOVERY_PORT: u16 = 45_455;
pub const DISCOVERY_QUERY: &[u8] = b"LANKUU_DISCOVER_V1";
pub const DISCOVERY_RESPONSE_PREFIX: &str = "LANKUU_HERE_V1";
pub const MAX_NAME_BYTES: usize = 1_024;
pub const MAX_PAIRING_TOKEN_BYTES: usize = 128;
pub const MAX_TEXT_BYTES: u64 = 16 * 1024 * 1024;
pub const ACK_OK: &[u8; 2] = b"OK";
pub const ACK_ERROR: &[u8; 2] = b"ER";
// Larger authenticated frames reduce AES-GCM and syscall overhead on a LAN
// while still keeping memory bounded at each endpoint.
pub const CHUNK_BYTES: usize = 256 * 1024;
pub const GCM_TAG_BYTES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PayloadKind {
    Text = 1,
    File = 2,
}

impl TryFrom<u8> for PayloadKind {
    type Error = ProtocolError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Text),
            2 => Ok(Self::File),
            other => Err(ProtocolError::InvalidKind(other)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub kind: PayloadKind,
    pub name: String,
    pub payload_len: u64,
    pub pairing_token: String,
}

#[derive(Debug)]
pub enum ProtocolError {
    Io(io::Error),
    InvalidMagic,
    InvalidKind(u8),
    InvalidNameLength(usize),
    InvalidPairingTokenLength(usize),
    InvalidUtf8,
    Authentication,
    InvalidFrameLength(usize),
    Handshake,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "I/O error: {error}"),
            Self::InvalidMagic => write!(formatter, "not a LanKuu v4 message"),
            Self::InvalidKind(kind) => write!(formatter, "unsupported payload kind: {kind}"),
            Self::InvalidNameLength(length) => {
                write!(formatter, "invalid name length: {length} bytes")
            }
            Self::InvalidPairingTokenLength(length) => {
                write!(formatter, "invalid pairing token length: {length} bytes")
            }
            Self::InvalidUtf8 => write!(formatter, "payload name is not valid UTF-8"),
            Self::Authentication => write!(formatter, "message authentication failed"),
            Self::InvalidFrameLength(length) => {
                write!(formatter, "invalid encrypted frame length: {length}")
            }
            Self::Handshake => write!(formatter, "secure session handshake failed"),
        }
    }
}

pub struct ClientHandshake {
    secret: StaticSecret,
    public: [u8; 32],
}

pub fn begin_client_handshake() -> ClientHandshake {
    let secret = random_static_secret();
    let public = PublicKey::from(&secret).to_bytes();
    ClientHandshake { secret, public }
}

impl ClientHandshake {
    pub fn public_key(&self) -> &[u8; 32] {
        &self.public
    }

    pub fn finish(
        self,
        pairing_token: &str,
        server_public: [u8; 32],
        server_mac: &[u8],
    ) -> Result<[u8; 32], ProtocolError> {
        let auth_key = pairing_key(pairing_token)?;
        let transcript = handshake_transcript(&self.public, &server_public);
        verify_handshake_mac(&auth_key, &transcript, server_mac)?;
        derive_session_key(
            &auth_key,
            self.secret
                .diffie_hellman(&PublicKey::from(server_public))
                .as_bytes(),
            &transcript,
        )
    }
}

pub fn accept_handshake(
    pairing_token: &str,
    client_public: [u8; 32],
) -> Result<([u8; 32], [u8; 32], [u8; 32]), ProtocolError> {
    let auth_key = pairing_key(pairing_token)?;
    let secret = random_static_secret();
    let server_public = PublicKey::from(&secret).to_bytes();
    let transcript = handshake_transcript(&client_public, &server_public);
    let mac = handshake_mac(&auth_key, &transcript)?;
    let session_key = derive_session_key(
        &auth_key,
        secret
            .diffie_hellman(&PublicKey::from(client_public))
            .as_bytes(),
        &transcript,
    )?;
    Ok((server_public, mac, session_key))
}

fn random_static_secret() -> StaticSecret {
    let mut bytes = [0_u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    StaticSecret::from(bytes)
}

fn handshake_transcript(client: &[u8; 32], server: &[u8; 32]) -> Vec<u8> {
    [MAGIC.as_slice(), b"x25519-server", client, server].concat()
}

fn handshake_mac(auth_key: &[u8; 32], transcript: &[u8]) -> Result<[u8; 32], ProtocolError> {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(auth_key).map_err(|_| ProtocolError::Handshake)?;
    mac.update(transcript);
    Ok(mac.finalize().into_bytes().into())
}

fn verify_handshake_mac(
    auth_key: &[u8; 32],
    transcript: &[u8],
    expected: &[u8],
) -> Result<(), ProtocolError> {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(auth_key).map_err(|_| ProtocolError::Handshake)?;
    mac.update(transcript);
    mac.verify_slice(expected)
        .map_err(|_| ProtocolError::Handshake)
}

fn derive_session_key(
    auth_key: &[u8; 32],
    shared: &[u8; 32],
    transcript: &[u8],
) -> Result<[u8; 32], ProtocolError> {
    let hkdf = Hkdf::<Sha256>::new(Some(auth_key), shared);
    let mut key = [0_u8; 32];
    hkdf.expand(
        &[b"lankuu-v4-session".as_slice(), transcript].concat(),
        &mut key,
    )
    .map_err(|_| ProtocolError::Handshake)?;
    Ok(key)
}

/// Derives the transfer key locally. The pairing secret is never put on the wire.
pub fn pairing_key(pairing_token: &str) -> Result<[u8; 32], ProtocolError> {
    let bytes = pairing_token.as_bytes();
    if bytes.is_empty() || bytes.len() > MAX_PAIRING_TOKEN_BYTES {
        return Err(ProtocolError::InvalidPairingTokenLength(bytes.len()));
    }
    Ok(Sha256::digest(bytes).into())
}

pub fn random_nonce_prefix() -> [u8; 8] {
    let mut prefix = [0_u8; 8];
    rand::rng().fill_bytes(&mut prefix);
    prefix
}

pub fn crypt_frame(
    key: &[u8; 32],
    prefix: &[u8; 8],
    counter: u32,
    plaintext: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| ProtocolError::Authentication)?;
    let mut nonce = [0_u8; 12];
    nonce[..8].copy_from_slice(prefix);
    nonce[8..].copy_from_slice(&counter.to_be_bytes());
    cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad: MAGIC,
            },
        )
        .map_err(|_| ProtocolError::Authentication)
}

pub fn decrypt_frame(
    key: &[u8; 32],
    prefix: &[u8; 8],
    counter: u32,
    ciphertext: &[u8],
) -> Result<Vec<u8>, ProtocolError> {
    if ciphertext.len() < GCM_TAG_BYTES
        || ciphertext.len() > CHUNK_BYTES + GCM_TAG_BYTES + MAX_NAME_BYTES + 11
    {
        return Err(ProtocolError::InvalidFrameLength(ciphertext.len()));
    }
    let cipher = Aes256Gcm::new_from_slice(key).map_err(|_| ProtocolError::Authentication)?;
    let mut nonce = [0_u8; 12];
    nonce[..8].copy_from_slice(prefix);
    nonce[8..].copy_from_slice(&counter.to_be_bytes());
    cipher
        .decrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: ciphertext,
                aad: MAGIC,
            },
        )
        .map_err(|_| ProtocolError::Authentication)
}

impl std::error::Error for ProtocolError {}

impl From<io::Error> for ProtocolError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn copy_exact<R: Read, W: Write>(reader: &mut R, writer: &mut W, size: u64) -> io::Result<u64> {
    let mut limited = reader.take(size);
    let copied = io::copy(&mut limited, writer)?;
    if copied != size {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("expected {size} bytes but received {copied}"),
        ));
    }
    Ok(copied)
}

pub fn safe_file_name(raw: &str) -> String {
    let final_component = Path::new(raw)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("received.bin");

    let cleaned: String = final_component
        .chars()
        .map(|character| match character {
            '/' | '\\' => '_',
            ':' if cfg!(windows) => '_',
            character if character.is_control() => '_',
            character => character,
        })
        .collect();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "received.bin".to_owned()
    } else {
        cleaned
    }
}

pub fn unique_destination(directory: &Path, requested_name: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let safe_name = safe_file_name(requested_name);
    let initial = directory.join(&safe_name);
    if destination_is_available(&initial)? {
        return Ok(initial);
    }

    let path = Path::new(&safe_name);
    let stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("received");
    let extension = path.extension().and_then(|value| value.to_str());

    for suffix in 1_u32.. {
        let candidate_name = match extension {
            Some(extension) => format!("{stem} ({suffix}).{extension}"),
            None => format!("{stem} ({suffix})"),
        };
        let candidate = directory.join(candidate_name);
        if destination_is_available(&candidate)? {
            return Ok(candidate);
        }
    }

    unreachable!("the suffix space is practically unbounded")
}

fn destination_is_available(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn path_components_are_removed_from_file_names() {
        assert_eq!(safe_file_name("../../secret.txt"), "secret.txt");
        assert_eq!(safe_file_name("..\\secret.txt"), ".._secret.txt");
        assert_eq!(safe_file_name(".."), "received.bin");
    }

    #[test]
    fn copy_exact_detects_a_truncated_payload() {
        let mut input = Cursor::new(b"abc");
        let mut output = Vec::new();
        let error = copy_exact(&mut input, &mut output, 4).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn encrypted_frame_requires_the_pairing_secret() {
        let key = pairing_key("test-pairing-token").unwrap();
        let prefix = [7_u8; 8];
        let encrypted = crypt_frame(&key, &prefix, 0, b"private payload").unwrap();
        assert_eq!(
            decrypt_frame(&key, &prefix, 0, &encrypted).unwrap(),
            b"private payload"
        );
        assert!(decrypt_frame(
            &pairing_key("different-token").unwrap(),
            &prefix,
            0,
            &encrypted
        )
        .is_err());
    }

    #[test]
    fn authenticated_x25519_handshake_derives_the_same_ephemeral_key() {
        let client = begin_client_handshake();
        let client_public = *client.public_key();
        let (server_public, server_mac, server_key) =
            accept_handshake("test-pairing-token", client_public).unwrap();
        let client_key = client
            .finish("test-pairing-token", server_public, &server_mac)
            .unwrap();
        assert_eq!(client_key, server_key);

        let wrong_client = begin_client_handshake();
        let wrong_public = *wrong_client.public_key();
        let (server_public, server_mac, _) =
            accept_handshake("test-pairing-token", wrong_public).unwrap();
        assert!(wrong_client
            .finish("wrong-pairing-token", server_public, &server_mac)
            .is_err());
    }
}
