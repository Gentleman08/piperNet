//! Identities, signatures, sealed messages and block encryption.
//!
//! Ed25519 signs.  X25519 + HKDF + ChaCha20-Poly1305 seals a message so only
//! the recipient can open it.  ChaCha20-Poly1305 encrypts file blocks.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::error::{Error, Result};

/// A 160-bit DHT key: a node id or the hash of some content.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug, Default)]
pub struct Id(pub [u8; 20]);

impl Id {
    pub fn hex(&self) -> String {
        hex::encode(self.0)
    }

    pub fn from_hex(s: &str) -> Option<Id> {
        Some(Id(hex::decode(s).ok()?.try_into().ok()?))
    }

    /// XOR distance.  Arrays compare lexicographically, which for big-endian
    /// bytes is the same as comparing the numbers, so the result sorts correctly.
    pub fn distance(&self, other: &Id) -> [u8; 20] {
        std::array::from_fn(|i| self.0[i] ^ other.0[i])
    }

    /// Position of the highest bit in which the ids differ (0-159), or None
    /// when they are equal.
    pub fn bucket_index(&self, other: &Id) -> Option<usize> {
        let d = self.distance(other);
        let i = d.iter().position(|&b| b != 0)?;
        Some(159 - (i * 8 + d[i].leading_zeros() as usize))
    }
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    Sha256::digest(data).into()
}

/// The 160-bit DHT key for some bytes.
pub fn hkey(data: &[u8]) -> Id {
    Id(sha256(data)[..20].try_into().unwrap())
}

pub fn node_id_for(sign_pub: &[u8]) -> Id {
    hkey(&[b"node:", sign_pub].concat())
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    OsRng.fill_bytes(&mut out);
    out
}

/// A node's long-term keys.  The node id is derived from the signing key, so
/// nobody can claim an id without owning the key.
pub struct Identity {
    sign_key: SigningKey,
    box_key: StaticSecret,
    pub sign_pub: [u8; 32],
    pub box_pub: [u8; 32],
    pub node_id: Id,
}

impl Identity {
    /// Derive keys from `seed`, or from fresh randomness when it is None.
    pub fn new(seed: Option<[u8; 32]>) -> Identity {
        let seed = seed.unwrap_or_else(random_bytes);
        let sign_key = SigningKey::from_bytes(&sha256(&[b"sign".as_slice(), &seed].concat()));
        let box_key = StaticSecret::from(sha256(&[b"box".as_slice(), &seed].concat()));
        let sign_pub = sign_key.verifying_key().to_bytes();
        Identity {
            box_pub: PublicKey::from(&box_key).to_bytes(),
            node_id: node_id_for(&sign_pub),
            sign_pub,
            sign_key,
            box_key,
        }
    }

    pub fn sign(&self, data: &[u8]) -> Vec<u8> {
        self.sign_key.sign(data).to_bytes().to_vec()
    }

    /// Decrypt a message sealed to this identity.
    pub fn open(&self, blob: &[u8]) -> Result<Vec<u8>> {
        if blob.len() < 32 + 12 + 16 {
            return Err(Error::Crypto("sealed message too short".into()));
        }
        let eph: [u8; 32] = blob[..32].try_into().unwrap();
        let shared = self.box_key.diffie_hellman(&PublicKey::from(eph));
        decrypt_block(&seal_key(shared.as_bytes(), &eph, &self.box_pub), &blob[32..])
            .map_err(|_| Error::Crypto("sealed message failed authentication".into()))
    }
}

pub fn verify(sign_pub: &[u8], sig: &[u8], data: &[u8]) -> bool {
    let Ok(key_bytes) = <[u8; 32]>::try_from(sign_pub) else { return false };
    let (Ok(key), Ok(sig)) = (VerifyingKey::from_bytes(&key_bytes), Signature::from_slice(sig)) else {
        return false;
    };
    key.verify(data, &sig).is_ok()
}

fn seal_key(shared: &[u8], eph_pub: &[u8], recipient_pub: &[u8]) -> [u8; 32] {
    let salt = [eph_pub, recipient_pub].concat();
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&salt), shared)
        .expand(b"pipernet-seal-v1", &mut key)
        .expect("32 bytes is a valid HKDF output length");
    key
}

/// Encrypt so that only the holder of the recipient's box key can read it.
/// Output: ephemeral public key (32) + nonce (12) + ciphertext.
pub fn seal(recipient_box_pub: &[u8; 32], plaintext: &[u8]) -> Vec<u8> {
    let eph = StaticSecret::random_from_rng(OsRng);
    let eph_pub = PublicKey::from(&eph).to_bytes();
    let shared = eph.diffie_hellman(&PublicKey::from(*recipient_box_pub));
    let key = seal_key(shared.as_bytes(), &eph_pub, recipient_box_pub);
    [eph_pub.as_slice(), &encrypt_block(&key, plaintext)].concat()
}

/// Returns nonce (12 bytes) + ciphertext.
pub fn encrypt_block(key: &[u8; 32], data: &[u8]) -> Vec<u8> {
    let nonce: [u8; 12] = random_bytes();
    let cipher = ChaCha20Poly1305::new(Key::from_slice(key));
    let ct = cipher.encrypt(Nonce::from_slice(&nonce), data).expect("encryption cannot fail");
    [nonce.as_slice(), &ct].concat()
}

pub fn decrypt_block(key: &[u8; 32], blob: &[u8]) -> Result<Vec<u8>> {
    let fail = || Error::Crypto("block failed authentication (wrong key or tampered)".into());
    if blob.len() < 12 {
        return Err(fail());
    }
    ChaCha20Poly1305::new(Key::from_slice(key))
        .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
        .map_err(|_| fail())
}
