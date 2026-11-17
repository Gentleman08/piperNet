package main

// Identities, signatures, sealed messages and block encryption.
//
// Ed25519 signs.  X25519 + HKDF + ChaCha20-Poly1305 seals a message so only
// the recipient can open it.  ChaCha20-Poly1305 encrypts file blocks.

import (
	"bytes"
	"crypto/ecdh"
	"crypto/ed25519"
	"crypto/hkdf"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"math/bits"

	"golang.org/x/crypto/chacha20poly1305"
)

// ErrCrypto means a signature or authentication check failed.
var ErrCrypto = errors.New("crypto check failed")

// ID is a 160-bit DHT key: a node id or the hash of some content.
type ID [20]byte

func hkey(data []byte) ID {
	sum := sha256.Sum256(data)
	var id ID
	copy(id[:], sum[:20])
	return id
}

func (id ID) String() string { return hex.EncodeToString(id[:]) }

func parseID(s string) (ID, bool) {
	var id ID
	b, err := hex.DecodeString(s)
	if err != nil || len(b) != len(id) {
		return id, false
	}
	copy(id[:], b)
	return id, true
}

// closer reports whether a is nearer to target than b, by XOR distance.
func closer(a, b, target ID) bool {
	for i := range target {
		da, db := a[i]^target[i], b[i]^target[i]
		if da != db {
			return da < db
		}
	}
	return false
}

// bucketIndex is the position of the highest bit in which a and b differ
// (0-159), or -1 when they are equal.
func bucketIndex(a, b ID) int {
	for i := range a {
		if x := a[i] ^ b[i]; x != 0 {
			return 159 - (i*8 + bits.LeadingZeros8(x))
		}
	}
	return -1
}

// Identity holds a node's long-term keys.  The node id is derived from the
// signing key, so nobody can claim an id without owning the key.
type Identity struct {
	signKey ed25519.PrivateKey
	boxKey  *ecdh.PrivateKey
	SignPub []byte
	BoxPub  []byte
	NodeID  ID
}

func nodeIDFor(signPub []byte) ID { return hkey(append([]byte("node:"), signPub...)) }

// NewIdentity derives keys from seed, or from fresh randomness when seed is nil.
func NewIdentity(seed []byte) *Identity {
	if seed == nil {
		seed = make([]byte, 32)
		rand.Read(seed)
	}
	signSeed := sha256.Sum256(append([]byte("sign"), seed...))
	boxSeed := sha256.Sum256(append([]byte("box"), seed...))
	signKey := ed25519.NewKeyFromSeed(signSeed[:])
	boxKey, err := ecdh.X25519().NewPrivateKey(boxSeed[:])
	if err != nil {
		panic(err) // cannot happen: the seed is always 32 bytes
	}
	id := &Identity{signKey: signKey, boxKey: boxKey}
	id.SignPub = signKey.Public().(ed25519.PublicKey)
	id.BoxPub = boxKey.PublicKey().Bytes()
	id.NodeID = nodeIDFor(id.SignPub)
	return id
}

func (i *Identity) Sign(data []byte) []byte { return ed25519.Sign(i.signKey, data) }

func verify(signPub, sig, data []byte) bool {
	return len(signPub) == ed25519.PublicKeySize && ed25519.Verify(signPub, data, sig)
}

func sealKey(shared, ephPub, recipientPub []byte) ([]byte, error) {
	salt := append(bytes.Clone(ephPub), recipientPub...)
	return hkdf.Key(sha256.New, shared, salt, "pipernet-seal-v1", 32)
}

// seal encrypts so that only the holder of the recipient's box key can read it.
// Output: ephemeral public key (32) + nonce (12) + ciphertext.
func seal(recipientBoxPub, plaintext []byte) ([]byte, error) {
	recipient, err := ecdh.X25519().NewPublicKey(recipientBoxPub)
	if err != nil {
		return nil, ErrCrypto
	}
	eph, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		return nil, err
	}
	shared, err := eph.ECDH(recipient)
	if err != nil {
		return nil, ErrCrypto
	}
	ephPub := eph.PublicKey().Bytes()
	key, err := sealKey(shared, ephPub, recipientBoxPub)
	if err != nil {
		return nil, err
	}
	return append(ephPub, encryptBlock(key, plaintext)...), nil
}

// Open decrypts a message sealed to this identity.
func (i *Identity) Open(blob []byte) ([]byte, error) {
	if len(blob) < 32+12+16 {
		return nil, ErrCrypto
	}
	eph, err := ecdh.X25519().NewPublicKey(blob[:32])
	if err != nil {
		return nil, ErrCrypto
	}
	shared, err := i.boxKey.ECDH(eph)
	if err != nil {
		return nil, ErrCrypto
	}
	key, err := sealKey(shared, blob[:32], i.BoxPub)
	if err != nil {
		return nil, err
	}
	return decryptBlock(key, blob[32:])
}

// encryptBlock returns nonce (12 bytes) + ciphertext.
func encryptBlock(key, data []byte) []byte {
	aead, err := chacha20poly1305.New(key)
	if err != nil {
		panic(err) // only fails for a wrong key length, which is a bug
	}
	nonce := make([]byte, aead.NonceSize())
	rand.Read(nonce)
	return aead.Seal(nonce, nonce, data, nil)
}

func decryptBlock(key, blob []byte) ([]byte, error) {
	aead, err := chacha20poly1305.New(key)
	if err != nil || len(blob) < aead.NonceSize() {
		return nil, ErrCrypto
	}
	plain, err := aead.Open(nil, blob[:12], blob[12:], nil)
	if err != nil {
		return nil, ErrCrypto
	}
	if plain == nil {
		plain = []byte{}
	}
	return plain, nil
}
