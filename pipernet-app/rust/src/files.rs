//! File storage on top of the DHT.
//!
//! put:  split -> middle-out compress -> encrypt -> store each block on the
//!       REPLICAS nodes closest to its hash; then store an encrypted manifest.
//! link: `piper://<manifest block id>#<file key>`.  Nodes only ever see
//!       ciphertext; whoever holds the link can fetch and decrypt.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};

use crate::crypto::{self, Id};
use crate::error::{Error, Result};
use crate::middleout;
use crate::node::Node;

pub const CHUNK: usize = 16 * 1024;
const PARALLEL: usize = 4;

#[derive(Serialize, Deserialize)]
pub struct Manifest {
    pub v: u32,
    pub name: String,
    pub size: usize,
    pub sha256: String,
    pub chunks: Vec<String>,
}

/// A stored file.  `blocks` lists the manifest block first.
#[derive(Clone)]
pub struct FileInfo {
    pub link: String,
    pub name: String,
    pub size: usize,
    pub stored: usize,
    pub blocks: Vec<String>,
}

pub fn make_link(key: &Id, secret: &[u8; 32]) -> String {
    format!("piper://{}#{}", key.hex(), URL_SAFE_NO_PAD.encode(secret))
}

pub fn parse_link(link: &str) -> Result<(Id, [u8; 32])> {
    let parse = || {
        let (head, frag) = link.trim().strip_prefix("piper://").unwrap_or(link.trim()).split_once('#')?;
        let secret: [u8; 32] = URL_SAFE_NO_PAD.decode(frag).ok()?.try_into().ok()?;
        Some((Id::from_hex(head)?, secret))
    };
    parse().ok_or_else(|| Error::Bad("not a valid piper:// link".into()))
}

async fn put_piece(node: &Node, secret: &[u8; 32], raw: &[u8]) -> Result<(Id, usize)> {
    let blob = crypto::encrypt_block(secret, &middleout::compress(raw));
    let size = blob.len();
    Ok((node.put_block(blob).await?, size))
}

async fn get_piece(node: &Node, secret: &[u8; 32], key: Id) -> Result<Vec<u8>> {
    let blob = node.get_block(key).await?;
    Ok(middleout::decompress(&crypto::decrypt_block(secret, &blob)?)?)
}

pub async fn put_file(node: &Node, name: &str, data: &[u8]) -> Result<FileInfo> {
    let secret: [u8; 32] = crypto::random_bytes();
    // One future per chunk.  Futures are lazy: nothing runs until they are
    // polled.  `buffered` then drives up to PARALLEL of them at a time and
    // keeps the results in order; `try_collect` stops at the first error.
    let jobs: Vec<_> = data.chunks(CHUNK).map(|raw| put_piece(node, &secret, raw)).collect();
    let parts: Vec<(Id, usize)> = stream::iter(jobs).buffered(PARALLEL).try_collect().await?;
    let manifest = Manifest {
        v: 1,
        name: name.into(),
        size: data.len(),
        sha256: hex::encode(crypto::sha256(data)),
        chunks: parts.iter().map(|(key, _)| key.hex()).collect(),
    };
    let raw = serde_json::to_vec(&manifest).expect("manifests always serialise");
    let (mkey, msize) = put_piece(node, &secret, &raw).await?;
    let mut blocks = vec![mkey.hex()];
    blocks.extend(manifest.chunks);
    Ok(FileInfo {
        link: make_link(&mkey, &secret),
        name: name.into(),
        size: data.len(),
        stored: msize + parts.iter().map(|(_, n)| n).sum::<usize>(),
        blocks,
    })
}

pub async fn get_file(node: &Node, link: &str) -> Result<(Manifest, Vec<u8>)> {
    let (mkey, secret) = parse_link(link)?;
    let unreadable = || Error::Bad("manifest is unreadable".into());
    let manifest: Manifest =
        serde_json::from_slice(&get_piece(node, &secret, mkey).await?).map_err(|_| unreadable())?;
    let keys: Vec<Id> =
        manifest.chunks.iter().map(|h| Id::from_hex(h).ok_or_else(unreadable)).collect::<Result<_>>()?;
    let jobs: Vec<_> = keys.into_iter().map(|key| get_piece(node, &secret, key)).collect();
    let parts: Vec<Vec<u8>> = stream::iter(jobs).buffered(PARALLEL).try_collect().await?;
    let data = parts.concat();
    if hex::encode(crypto::sha256(&data)) != manifest.sha256 {
        return Err(Error::Crypto("file failed its integrity check".into()));
    }
    Ok((manifest, data))
}
