//! Decentralised web hosting.
//!
//! A site is a set of files stored with `put_file` plus an index mapping
//! paths to links.  A signed name record in the DHT points a human name at
//! the index: name -> index link -> file links -> blocks.
//!
//! Names are first-come: only the key that registered a name can repoint it.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::files::{self, FileInfo};
use crate::node::{name_key, Node, Record};

#[derive(Serialize, Deserialize)]
struct SiteIndex {
    v: u32,
    name: String,
    files: BTreeMap<String, String>, // path -> link
}

#[derive(Clone)]
pub struct SiteInfo {
    pub name: String,
    pub link: String,
    pub files: Vec<String>,
    pub size: usize,
    pub stored: usize,
    pub blocks: Vec<String>,
}

pub fn clean_path(path: &str) -> Result<String> {
    let parts: Vec<&str> = path.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.contains(&"..") {
        return Err(Error::Bad("path may not contain '..'".into()));
    }
    Ok(parts.join("/"))
}

fn valid_name(name: &str) -> bool {
    let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    (1..=63).contains(&name.len()) && name.starts_with(ok) && name.chars().all(|c| ok(c) || c == '-')
}

pub async fn publish(node: &Node, name: &str, content: &BTreeMap<String, Vec<u8>>) -> Result<SiteInfo> {
    let name = name.to_lowercase();
    if !valid_name(&name) {
        return Err(Error::Bad("site names use a-z, 0-9 and '-', up to 63 characters".into()));
    }
    if content.is_empty() {
        return Err(Error::Bad("a site needs at least one file".into()));
    }
    let mut index = SiteIndex { v: 1, name: name.clone(), files: BTreeMap::new() };
    let (mut blocks, mut size, mut stored) = (Vec::new(), 0, 0);
    for (path, data) in content {
        let clean = clean_path(path)?;
        let f: FileInfo = files::put_file(node, path, data).await?;
        index.files.insert(clean, f.link);
        blocks.extend(f.blocks);
        size += f.size;
        stored += f.stored;
    }
    let raw = serde_json::to_vec(&index).expect("indexes always serialise");
    let f = files::put_file(node, "site.json", &raw).await?;
    node.put_record(name_key(&name), Record::name(&node.identity, &name, &f.link)).await?;
    blocks.extend(f.blocks);
    Ok(SiteInfo { name, link: f.link, files: index.files.into_keys().collect(), size, stored: stored + f.stored, blocks })
}

pub async fn resolve(node: &Node, name: &str) -> Result<String> {
    match node.get_record(name_key(name)).await {
        Ok(record) => Ok(record.target),
        Err(_) => Err(Error::NotFound(format!("no site named '{name}'"))),
    }
}

pub async fn load_index(node: &Node, link: &str) -> Result<BTreeMap<String, String>> {
    let (_, data) = files::get_file(node, link).await?;
    let index: SiteIndex = serde_json::from_slice(&data).map_err(|_| Error::Bad("site index is unreadable".into()))?;
    Ok(index.files)
}

pub async fn fetch(node: &Node, index: &BTreeMap<String, String>, path: &str) -> Result<Vec<u8>> {
    let mut path = clean_path(path)?;
    if path.is_empty() {
        path = "index.html".into();
    }
    if !index.contains_key(&path) && index.contains_key(&format!("{path}/index.html")) {
        path += "/index.html";
    }
    let link = index.get(&path).ok_or_else(|| Error::NotFound(format!("'{path}' is not part of this site")))?;
    Ok(files::get_file(node, link).await?.1)
}
