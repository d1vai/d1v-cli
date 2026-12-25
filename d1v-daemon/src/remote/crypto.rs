//! Keys, ids, the pairing commitment and code, and the Noise session. See
//! `docs/local-daemon/remote-control.md` sections 1 and 3; `remote-vectors.json` next to
//! it holds what both implementations must produce.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use d1v_core::{CoreError, Result};
use sha2::{Digest, Sha256};
use snow::{
    Builder, HandshakeState,
    params::{DHChoice, NoiseParams},
    resolvers::{CryptoResolver, DefaultResolver},
};

const PATTERN: &str = "Noise_KK_25519_ChaChaPoly_SHA256";
/// Longest Noise message.
pub const NOISE_MAX: usize = 65535;

/// A Curve25519 key, nonce or commitment.
pub type Key = [u8; 32];

/// A Curve25519 key pair. `Debug` never prints the private half.
#[derive(Clone, PartialEq, Eq)]
pub struct KeyPair {
    pub private: Key,
    pub public: Key,
}

impl std::fmt::Debug for KeyPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KeyPair")
            .field("private", &"<redacted>")
            .field("public", &encode(&self.public))
            .finish()
    }
}

fn fail(error: impl std::fmt::Display) -> CoreError {
    CoreError::Other(format!("encryption failed: {error}"))
}

pub fn random() -> Result<Key> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(fail)?;
    Ok(bytes)
}

/// The public key of a private key.
pub fn public_of(private: &Key) -> Result<Key> {
    let mut dh = DefaultResolver
        .resolve_dh(&DHChoice::Curve25519)
        .ok_or_else(|| fail("no Curve25519"))?;
    dh.set(private);
    dh.pubkey().try_into().map_err(fail)
}

pub fn generate() -> Result<KeyPair> {
    let private = random()?;
    Ok(KeyPair {
        public: public_of(&private)?,
        private,
    })
}

pub fn encode(bytes: &[u8]) -> String {
    STANDARD.encode(bytes)
}

pub fn decode(text: &str) -> Option<Vec<u8>> {
    STANDARD.decode(text).ok()
}

/// A base64 value that must be 32 bytes.
pub fn decode_key(text: &str) -> Option<Key> {
    decode(text)?.try_into().ok()
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hash(parts: &[&[u8]]) -> Key {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// `host_id` / `device_id` of a public key.
pub fn id_of(public: &Key) -> String {
    hex(&hash(&[public])[..16])
}

pub fn commit(device_key: &Key, device_nonce: &Key) -> Key {
    hash(&[b"d1v-commit-v1", device_key, device_nonce])
}

/// The six digits both screens show.
pub fn code(device_key: &Key, host_key: &Key, device_nonce: &Key, host_nonce: &Key) -> String {
    let digest = hash(&[
        b"d1v-code-v1",
        device_key,
        host_key,
        device_nonce,
        host_nonce,
    ]);
    let number = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]);
    format!("{:06}", number % 1_000_000)
}

/// Compares in a time that does not depend on where the two differ.
pub fn same(a: &Key, b: &Key) -> bool {
    let difference = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(difference) == 0
}

pub fn prologue(host_id: &str, device_id: &str) -> String {
    format!("d1v-remote-v1|{host_id}|{device_id}")
}

fn params() -> Result<NoiseParams> {
    PATTERN.parse().map_err(fail)
}

/// The computer's side of a session with a paired device.
pub fn responder(
    host_private: &Key,
    device_public: &Key,
    prologue: &str,
) -> Result<HandshakeState> {
    Builder::new(params()?)
        .local_private_key(host_private)
        .and_then(|builder| builder.remote_public_key(device_public))
        .and_then(|builder| builder.prologue(prologue.as_bytes()))
        .and_then(Builder::build_responder)
        .map_err(fail)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const VECTORS: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../docs/local-daemon/remote-vectors.json"
    );

    fn counting(from: u8) -> Key {
        std::array::from_fn(|index| from + index as u8)
    }

    /// The whole file, from fixed keys.
    fn vectors() -> Value {
        let (device_key, host_key) = (counting(0), counting(32));
        let (device_nonce, host_nonce) = ([1; 32], [2; 32]);
        let pairing = json!({
            "device_key": encode(&device_key),
            "host_key": encode(&host_key),
            "device_nonce": encode(&device_nonce),
            "host_nonce": encode(&host_nonce),
            "commit": hex(&commit(&device_key, &device_nonce)),
            "code": code(&device_key, &host_key, &device_nonce, &host_nonce),
            "device_id": id_of(&device_key),
        });

        let (phone, computer) = (counting(64), counting(96));
        let (phone_ephemeral, computer_ephemeral) = (counting(128), counting(160));
        let phone_public = public_of(&phone).unwrap();
        let computer_public = public_of(&computer).unwrap();
        let prologue = prologue(&id_of(&computer_public), &id_of(&phone_public));
        let mut initiator = Builder::new(params().unwrap())
            .local_private_key(&phone)
            .unwrap()
            .remote_public_key(&computer_public)
            .unwrap()
            .prologue(prologue.as_bytes())
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&phone_ephemeral)
            .build_initiator()
            .unwrap();
        let mut responder = Builder::new(params().unwrap())
            .local_private_key(&computer)
            .unwrap()
            .remote_public_key(&phone_public)
            .unwrap()
            .prologue(prologue.as_bytes())
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&computer_ephemeral)
            .build_responder()
            .unwrap();

        let mut buffer = vec![0; NOISE_MAX];
        let mut scratch = vec![0; NOISE_MAX];
        let n = initiator.write_message(&[], &mut buffer).unwrap();
        let first = buffer[..n].to_vec();
        responder.read_message(&first, &mut scratch).unwrap();
        let n = responder.write_message(&[], &mut buffer).unwrap();
        let second = buffer[..n].to_vec();
        initiator.read_message(&second, &mut scratch).unwrap();

        let mut initiator = initiator.into_transport_mode().unwrap();
        let mut responder = responder.into_transport_mode().unwrap();
        let lines = [
            (
                "initiator",
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"hello\",\"params\":{\"protocol\":1,\"client\":\"ios\",\"client_version\":\"1\"}}\n",
            ),
            (
                "responder",
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n",
            ),
            (
                "responder",
                "{\"jsonrpc\":\"2.0\",\"method\":\"session.changed\"",
            ),
            (
                "initiator",
                "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"remote.self\"}\n",
            ),
            ("responder", ",\"params\":{}}\n"),
        ];
        let transport: Vec<Value> = lines
            .iter()
            .map(|(from, text)| {
                let (sender, receiver) = if *from == "initiator" {
                    (&mut initiator, &mut responder)
                } else {
                    (&mut responder, &mut initiator)
                };
                let n = sender.write_message(text.as_bytes(), &mut buffer).unwrap();
                let read = receiver.read_message(&buffer[..n], &mut scratch).unwrap();
                assert_eq!(&scratch[..read], text.as_bytes());
                json!({
                    "from": from,
                    "plaintext": encode(text.as_bytes()),
                    "ciphertext": encode(&buffer[..n]),
                })
            })
            .collect();

        json!({
            "pairing": pairing,
            "noise": {
                "initiator_static_private": encode(&phone),
                "initiator_static_public": encode(&phone_public),
                "responder_static_private": encode(&computer),
                "responder_static_public": encode(&computer_public),
                "initiator_ephemeral_private": encode(&phone_ephemeral),
                "responder_ephemeral_private": encode(&computer_ephemeral),
                "prologue": prologue,
                "handshake_1": encode(&first),
                "handshake_2": encode(&second),
                "transport": transport,
            },
        })
    }

    #[test]
    #[ignore = "writes docs/local-daemon/remote-vectors.json"]
    fn write_vectors() {
        let text = serde_json::to_string_pretty(&vectors()).unwrap();
        std::fs::write(VECTORS, format!("{text}\n")).unwrap();
    }

    #[test]
    fn committed_vectors_match() {
        let committed: Value =
            serde_json::from_str(&std::fs::read_to_string(VECTORS).unwrap()).unwrap();
        assert_eq!(committed, vectors());
    }

    #[test]
    fn the_contract_test_vector() {
        let (device_key, host_key) = (counting(0), counting(32));
        assert_eq!(
            hex(&commit(&device_key, &[1; 32])),
            "5a9842006a4354c15b1c89d747ba52e018b197eec6c3a3f5ab3d6106b566e631"
        );
        assert_eq!(code(&device_key, &host_key, &[1; 32], &[2; 32]), "601963");
        assert_eq!(id_of(&device_key), "630dcd2966c4336691125448bbb25b4f");
    }

    #[test]
    fn keys_compare_and_hide() {
        let pair = generate().unwrap();
        assert_eq!(public_of(&pair.private).unwrap(), pair.public);
        assert!(!format!("{pair:?}").contains(&encode(&pair.private)));
        assert!(same(&pair.public, &pair.public.clone()));
        let mut other = pair.public;
        other[31] ^= 1;
        assert!(!same(&pair.public, &other));
        assert_eq!(decode_key("AAAA"), None);
        assert_eq!(decode_key("not base64"), None);
    }
}
