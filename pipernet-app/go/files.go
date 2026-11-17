package main

// File storage on top of the DHT.
//
// put:  split -> middle-out compress -> encrypt -> store each block on the
//       Replicas nodes closest to its hash; then store an encrypted manifest.
// link: piper://<manifest block id>#<file key>.  Nodes only ever see
//       ciphertext; whoever holds the link can fetch and decrypt.

import (
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"strings"
	"sync"
)

const (
	chunkSize = 16 * 1024
	parallel  = 4
)

type manifest struct {
	V      int      `json:"v"`
	Name   string   `json:"name"`
	Size   int      `json:"size"`
	Sha256 string   `json:"sha256"`
	Chunks []string `json:"chunks"`
}

// FileInfo describes a stored file.  Blocks lists the manifest block first.
type FileInfo struct {
	Link   string   `json:"link"`
	Name   string   `json:"name"`
	Size   int      `json:"size"`
	Stored int      `json:"stored"`
	Blocks []string `json:"-"`
}

func makeLink(key ID, secret []byte) string {
	return "piper://" + key.String() + "#" + base64.RawURLEncoding.EncodeToString(secret)
}

func parseLink(link string) (ID, []byte, error) {
	head, frag, found := strings.Cut(strings.TrimPrefix(strings.TrimSpace(link), "piper://"), "#")
	key, ok := parseID(head)
	secret, err := base64.RawURLEncoding.DecodeString(frag)
	if !found || !ok || err != nil || len(secret) != 32 {
		return key, nil, fmt.Errorf("%w: not a valid piper:// link", ErrBad)
	}
	return key, secret, nil
}

// forEach runs fn(i) for i in [0,count) on at most `parallel` goroutines and
// returns the first error.  The channel is used as a counting semaphore.
func forEach(count int, fn func(i int) error) error {
	sem := make(chan struct{}, parallel)
	var wg sync.WaitGroup
	var mu sync.Mutex
	var first error
	for i := 0; i < count; i++ {
		wg.Add(1)
		sem <- struct{}{} // blocks while `parallel` workers are busy
		go func() {
			defer wg.Done()
			defer func() { <-sem }()
			if err := fn(i); err != nil {
				mu.Lock()
				if first == nil {
					first = err
				}
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	return first
}

func putPiece(node *Node, secret, raw []byte) (ID, int, error) {
	blob := encryptBlock(secret, Compress(raw))
	key, err := node.putBlock(blob)
	return key, len(blob), err
}

func getPiece(node *Node, secret []byte, key ID) ([]byte, error) {
	blob, err := node.getBlock(key)
	if err != nil {
		return nil, err
	}
	packed, err := decryptBlock(secret, blob)
	if err != nil {
		return nil, fmt.Errorf("%w: block failed authentication (wrong key or tampered)", ErrCrypto)
	}
	return Decompress(packed)
}

func putFile(node *Node, name string, data []byte) (FileInfo, error) {
	secret := make([]byte, 32)
	rand.Read(secret)
	count := (len(data) + chunkSize - 1) / chunkSize
	keys, sizes := make([]ID, count), make([]int, count)
	err := forEach(count, func(i int) (err error) {
		keys[i], sizes[i], err = putPiece(node, secret, data[i*chunkSize:min((i+1)*chunkSize, len(data))])
		return err
	})
	if err != nil {
		return FileInfo{}, err
	}
	sum := sha256.Sum256(data)
	m := manifest{V: 1, Name: name, Size: len(data), Sha256: hex.EncodeToString(sum[:]), Chunks: []string{}}
	stored := 0
	for i, k := range keys {
		m.Chunks = append(m.Chunks, k.String())
		stored += sizes[i]
	}
	raw, _ := json.Marshal(m)
	mkey, msize, err := putPiece(node, secret, raw)
	if err != nil {
		return FileInfo{}, err
	}
	return FileInfo{
		Link: makeLink(mkey, secret), Name: name, Size: len(data), Stored: stored + msize,
		Blocks: append([]string{mkey.String()}, m.Chunks...),
	}, nil
}

func getFile(node *Node, link string) (manifest, []byte, error) {
	var m manifest
	mkey, secret, err := parseLink(link)
	if err != nil {
		return m, nil, err
	}
	raw, err := getPiece(node, secret, mkey)
	if err != nil {
		return m, nil, err
	}
	if json.Unmarshal(raw, &m) != nil {
		return m, nil, fmt.Errorf("%w: manifest is unreadable", ErrBad)
	}
	parts := make([][]byte, len(m.Chunks))
	err = forEach(len(m.Chunks), func(i int) (err error) {
		key, ok := parseID(m.Chunks[i])
		if !ok {
			return fmt.Errorf("%w: manifest is unreadable", ErrBad)
		}
		parts[i], err = getPiece(node, secret, key)
		return err
	})
	if err != nil {
		return m, nil, err
	}
	data := []byte{}
	for _, p := range parts {
		data = append(data, p...)
	}
	if sum := sha256.Sum256(data); hex.EncodeToString(sum[:]) != m.Sha256 {
		return m, nil, fmt.Errorf("%w: file failed its integrity check", ErrCrypto)
	}
	return m, data, nil
}
