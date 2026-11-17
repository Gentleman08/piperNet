"""Identities, signatures, sealed messages and block encryption.

Built on the `cryptography` library: Ed25519 for signing, X25519 + HKDF +
ChaCha20-Poly1305 for sealed (anonymous-sender) messages, and
ChaCha20-Poly1305 for file blocks.
"""

from __future__ import annotations

import hashlib
import json
import os

from cryptography.exceptions import InvalidSignature, InvalidTag
from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey, Ed25519PublicKey
from cryptography.hazmat.primitives.asymmetric.x25519 import X25519PrivateKey, X25519PublicKey
from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305
from cryptography.hazmat.primitives.kdf.hkdf import HKDF
from cryptography.hazmat.primitives.serialization import Encoding, PublicFormat

ID_BYTES = 20
ID_BITS = ID_BYTES * 8


class CryptoError(Exception):
    pass


def hkey(data: bytes) -> int:
    """160-bit DHT key for some bytes."""
    return int.from_bytes(hashlib.sha256(data).digest()[:ID_BYTES], "big")


def key_hex(key: int) -> str:
    return f"{key:040x}"


def _raw(pub) -> bytes:
    return pub.public_bytes(Encoding.Raw, PublicFormat.Raw)


def node_id_for(sign_pub: bytes) -> int:
    return hkey(b"node:" + sign_pub)


class Identity:
    """A node's long-term keys. The node id is derived from the signing key."""

    def __init__(self, seed: bytes | None = None) -> None:
        seed = seed or os.urandom(32)
        self._sign = Ed25519PrivateKey.from_private_bytes(hashlib.sha256(b"sign" + seed).digest())
        self._box = X25519PrivateKey.from_private_bytes(hashlib.sha256(b"box" + seed).digest())
        self.sign_pub = _raw(self._sign.public_key())
        self.box_pub = _raw(self._box.public_key())
        self.node_id = node_id_for(self.sign_pub)

    def sign(self, data: bytes) -> bytes:
        return self._sign.sign(data)

    def open(self, blob: bytes) -> bytes:
        """Decrypt a message sealed to this identity."""
        if len(blob) < 32 + 12 + 16:
            raise CryptoError("sealed message too short")
        eph, nonce, ct = blob[:32], blob[32:44], blob[44:]
        shared = self._box.exchange(X25519PublicKey.from_public_bytes(eph))
        try:
            return ChaCha20Poly1305(_seal_key(shared, eph, self.box_pub)).decrypt(nonce, ct, None)
        except InvalidTag:
            raise CryptoError("sealed message failed authentication") from None


def verify(sign_pub: bytes, sig: bytes, data: bytes) -> bool:
    try:
        Ed25519PublicKey.from_public_bytes(sign_pub).verify(sig, data)
        return True
    except (InvalidSignature, ValueError):
        return False


def _seal_key(shared: bytes, eph_pub: bytes, recipient_pub: bytes) -> bytes:
    return HKDF(hashes.SHA256(), 32, salt=eph_pub + recipient_pub, info=b"pipernet-seal-v1").derive(shared)


def seal(recipient_box_pub: bytes, plaintext: bytes) -> bytes:
    """Encrypt so that only the holder of the recipient's box key can read it."""
    eph = X25519PrivateKey.generate()
    eph_pub = _raw(eph.public_key())
    shared = eph.exchange(X25519PublicKey.from_public_bytes(recipient_box_pub))
    nonce = os.urandom(12)
    ct = ChaCha20Poly1305(_seal_key(shared, eph_pub, recipient_box_pub)).encrypt(nonce, plaintext, None)
    return eph_pub + nonce + ct


def encrypt_block(key: bytes, data: bytes) -> bytes:
    nonce = os.urandom(12)
    return nonce + ChaCha20Poly1305(key).encrypt(nonce, data, None)


def decrypt_block(key: bytes, blob: bytes) -> bytes:
    try:
        return ChaCha20Poly1305(key).decrypt(blob[:12], blob[12:], None)
    except (InvalidTag, ValueError):
        raise CryptoError("block failed authentication (wrong key or tampered)") from None


def canonical(obj: dict) -> bytes:
    """Stable byte encoding of a JSON-able dict, used for signing."""
    return json.dumps(obj, sort_keys=True, separators=(",", ":")).encode()
