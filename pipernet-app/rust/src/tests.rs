//! Tests.  Run with `cargo test`.

use std::collections::BTreeMap;
use std::sync::Arc;

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde_json::Value;

use crate::bench;
use crate::crypto::{self, Id, Identity};
use crate::error::Error;
use crate::files;
use crate::middleout::{self, Corrupt};
use crate::network::{Request, Want};
use crate::node::{name_key, sort_by_distance, Record, REPLICAS};
use crate::server::Server;
use crate::sim::Simulation;

// -------------------------------------------------------------------- codec

fn roundtrip(data: &[u8]) -> Vec<u8> {
    let packed = middleout::compress(data);
    assert_eq!(middleout::decompress(&packed).as_deref(), Ok(data), "roundtrip of {} bytes", data.len());
    packed
}

fn sample(id: &str, size: usize) -> Vec<u8> {
    bench::sample(id, size).unwrap().0
}

#[test]
fn codec_edge_cases() {
    for s in ["", "a", "ab", "abcabcabcabcabc", &"x".repeat(15), &"x".repeat(16), &"x".repeat(17)] {
        roundtrip(s.as_bytes());
    }
    roundtrip(&vec![0u8; 70_000]);
}

#[test]
fn codec_samples_compress() {
    for (id, _) in bench::SAMPLES {
        let data = sample(id, 40_000);
        let packed = roundtrip(&data);
        assert!(id == "random" || packed.len() < data.len() / 2, "{id}: {} -> {}", data.len(), packed.len());
    }
}

#[test]
fn codec_fuzz_small_alphabet() {
    let mut rng = StdRng::seed_from_u64(3);
    for _ in 0..300 {
        let data: Vec<u8> = (0..rng.gen_range(0..400)).map(|_| b"abc"[rng.gen_range(0..3)]).collect();
        roundtrip(&data);
    }
}

#[test]
fn codec_multi_block_and_mirror() {
    roundtrip(&sample("logs", middleout::BLOCK + 5000));
    let mut rng = StdRng::seed_from_u64(1);
    let seg: Vec<u8> = (0..3000).map(|_| rng.gen()).collect();
    let palindrome: Vec<u8> = seg.iter().chain(seg.iter().rev()).copied().collect();
    assert!(roundtrip(&palindrome).len() < 3600, "mirrored matches should halve a palindrome");
}

#[test]
fn codec_rejects_corruption() {
    let packed = middleout::compress(&sample("text", 5000));
    let mut rng = StdRng::seed_from_u64(5);
    for _ in 0..200 {
        // must never panic or hang; errors are fine
        let mut bad = packed.clone();
        let at = rng.gen_range(0..bad.len());
        bad[at] ^= 1 << rng.gen_range(0..8);
        let _ = middleout::decompress(&bad);
    }
    assert_eq!(middleout::decompress(b"nope"), Err(Corrupt));
    assert_eq!(middleout::decompress(&packed[..packed.len() - 20]), Err(Corrupt));
}

#[test]
fn weissman_reference_scores_one() {
    for row in bench::run(&sample("text", 8000)) {
        assert!(row.ok, "{} did not round-trip", row.codec);
        if row.codec == bench::REFERENCE {
            assert!((row.weissman - 1.0).abs() < 1e-9);
        }
    }
}

// ------------------------------------------------------------------- crypto

#[test]
fn seal_and_open() {
    let (alice, eve) = (Identity::new(None), Identity::new(None));
    let blob = crypto::seal(&alice.box_pub, b"hello");
    assert_eq!(alice.open(&blob).unwrap(), b"hello");
    assert!(matches!(eve.open(&blob), Err(Error::Crypto(_))));
}

#[test]
fn name_records_are_first_come() {
    let (owner, thief) = (Identity::new(None), Identity::new(None));
    let rec = Record::name(&owner, "site", "piper://a");
    let key = name_key("site");
    assert!(rec.valid(&key, None));
    assert!(!rec.valid(&name_key("other"), None), "wrong key");
    assert!(!Record::name(&thief, "site", "piper://b").valid(&key, Some(&rec)), "thief update");
    assert!(Record::name(&owner, "site", "piper://c").valid(&key, Some(&rec)), "owner update");
    let forged = Record { target: "piper://evil".into(), ..rec.clone() };
    assert!(!forged.valid(&key, None), "edited after signing");
}

// ------------------------------------------------------------------ network

async fn test_sim(nodes: usize, demo: bool) -> Arc<Simulation> {
    let sim = Simulation::new(nodes, 11, 0, 0, 0.0);
    sim.start(demo, false).await.unwrap();
    sim
}

async fn settle(sim: &Simulation) {
    for _ in 0..12 {
        for n in sim.nodes() {
            n.maintain().await;
        }
    }
}

fn min_replicas(sim: &Simulation, file: usize) -> u64 {
    let snap = sim.snapshot();
    snap["files"][file]["replicas"].as_array().unwrap().iter().map(|r| r.as_u64().unwrap()).min().unwrap()
}

#[tokio::test]
async fn lookup_finds_globally_closest() {
    let sim = test_sim(20, false).await;
    let nodes = sim.nodes();
    let mut rng = StdRng::seed_from_u64(2);
    for _ in 0..20 {
        let target = Id(rng.gen());
        let src = &nodes[rng.gen_range(0..nodes.len())];
        let found = src.lookup(target, None).await.closest;
        let mut truth: Vec<_> = nodes.iter().filter(|n| n.id != src.id).map(|n| n.contact.clone()).collect();
        sort_by_distance(&mut truth, &target);
        for j in 0..REPLICAS {
            assert_eq!(found[j].id, truth[j].id, "position {j}");
        }
    }
}

#[tokio::test]
async fn file_roundtrip_and_bad_links() {
    let sim = test_sim(20, false).await;
    let nodes = sim.nodes();
    let data = sample("logs", 70_000);
    let entry = sim.put_file("logs.json", &data, Some(&nodes[0].name)).await.unwrap();
    assert!(entry.info.stored < data.len());
    let (manifest, got) = sim.get_file(&entry.info.link, Some(&nodes[7].name)).await.unwrap();
    assert_eq!((manifest.name.as_str(), got), ("logs.json", data));
    assert_eq!(min_replicas(&sim, 0), REPLICAS as u64);

    let empty = sim.put_file("empty", b"", None).await.unwrap();
    assert!(sim.get_file(&empty.info.link, None).await.unwrap().1.is_empty());
    assert!(matches!(sim.get_file("piper://nonsense", None).await, Err(Error::Bad(_))));
    let (key, _) = files::parse_link(&entry.info.link).unwrap();
    let wrong = files::make_link(&key, &crypto::random_bytes());
    assert!(matches!(sim.get_file(&wrong, None).await, Err(Error::Crypto(_))));

    let store = Request::Store { key: Id([1; 20]), value: Arc::new(b"not the preimage".to_vec()) };
    assert!(!nodes[0].call(&nodes[1].contact, store).await.unwrap().ok, "block must match its hash");
    assert!(nodes[0].lookup(key, Some(Want::Block)).await.block.is_some());
}

#[tokio::test]
async fn survives_failures_and_repairs() {
    let sim = test_sim(20, false).await;
    let data = sample("text", 60_000);
    let entry = sim.put_file("doc.txt", &data, Some("phone-01")).await.unwrap();
    let snap = sim.snapshot();
    let mut holders: Vec<(String, u64)> =
        snap["files"][0]["holders"].as_object().unwrap().iter().map(|(k, v)| (k.clone(), v.as_u64().unwrap())).collect();
    holders.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
    for (victim, _) in &holders[..2] {
        sim.kill(victim).unwrap(); // take down the two nodes holding the most blocks
    }
    let reader = sim.nodes().into_iter().find(|n| n.is_online()).unwrap();
    assert_eq!(sim.get_file(&entry.info.link, Some(&reader.name)).await.unwrap().1, data);
    assert!(min_replicas(&sim, 0) < REPLICAS as u64);
    settle(&sim).await;
    assert_eq!(min_replicas(&sim, 0), REPLICAS as u64, "network should repair itself");
    assert_eq!(sim.snapshot()["health"]["lost"], 0);
}

#[tokio::test]
async fn messaging_direct_and_mailbox() {
    let sim = test_sim(20, false).await;
    let nodes = sim.nodes();
    let (a, b) = (&nodes[0], &nodes[5]);
    assert_eq!(sim.send(&a.name, &b.name, "hi").await.unwrap().status, "delivered");
    sim.kill(&b.name).unwrap();
    assert_eq!(sim.send(&a.name, &b.name, "read this later").await.unwrap().status, "mailboxed");
    for n in &nodes {
        // mailbox holders only ever see ciphertext
        for (_, blob) in n.state.lock().unwrap().mailbox.values().flatten() {
            assert!(!blob.windows(15).any(|w| w == b"read this later"));
        }
    }
    sim.revive(&b.name).await.unwrap();
    {
        let st = b.state.lock().unwrap();
        assert_eq!(st.inbox.len(), 2);
        assert_eq!((st.inbox[1].text.as_str(), st.inbox[1].via.as_str()), ("read this later", "mailbox"));
    }
    let forged = crypto::seal(&b.identity.box_pub, br#"{"from":"x"}"#);
    let mut st = b.state.lock().unwrap();
    assert!(!b.receive(&mut st, &forged, "direct") && !b.receive(&mut st, &[7u8; 100], "direct"));
}

#[tokio::test]
async fn sites_publish_update_and_squatting() {
    let sim = test_sim(20, true).await;
    let page = sim.site_file("welcome", "/", None).await.unwrap();
    assert!(String::from_utf8_lossy(&page).contains("no server"));
    let nodes = sim.nodes();
    let (owner, other) = (Some(nodes[0].name.as_str()), Some(nodes[3].name.as_str()));
    let content: BTreeMap<String, Vec<u8>> =
        [("index.html", "<h1>v1</h1>"), ("css/site.css", "body{}")].map(|(p, d)| (p.to_string(), d.into())).into();
    sim.publish("my-site", &content, owner).await.unwrap();
    assert_eq!(sim.site_file("my-site", "css/site.css", other).await.unwrap(), b"body{}");
    assert!(matches!(sim.site_file("my-site", "missing.html", None).await, Err(Error::NotFound(_))));
    let v2: BTreeMap<String, Vec<u8>> = [("index.html".to_string(), b"<h1>v2</h1>".to_vec())].into();
    sim.publish("my-site", &v2, owner).await.unwrap();
    assert_eq!(sim.site_file("my-site", "", other).await.unwrap(), b"<h1>v2</h1>");
    assert!(matches!(sim.publish("my-site", &content, other).await, Err(Error::Forbidden(_))), "squatting");
    assert!(matches!(sim.publish("Bad Name!", &content, owner).await, Err(Error::Bad(_))));
}

#[tokio::test]
async fn tolerates_packet_loss() {
    let sim = test_sim(20, false).await;
    sim.net.conditions.lock().unwrap().loss = 0.15;
    let data = sample("source", 30_000);
    let entry = sim.put_file("src.rs", &data, None).await.unwrap();
    assert_eq!(sim.get_file(&entry.info.link, Some("laptop-02")).await.unwrap().1, data);
}

// --------------------------------------------------------------------- HTTP

/// A blocking HTTP call, run off the async threads.  Returns (status, body, headers we care about).
async fn http(method: &'static str, url: String, body: Vec<u8>, headers: Vec<(&'static str, String)>) -> (u16, Vec<u8>, String, String) {
    tokio::task::spawn_blocking(move || {
        let mut req = ureq::request(method, &url);
        for (k, v) in &headers {
            req = req.set(k, v);
        }
        let result = if method == "GET" { req.call() } else { req.send_bytes(&body) };
        let resp = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => panic!("request failed: {e}"),
        };
        let (status, ctype) = (resp.status(), resp.header("Content-Type").unwrap_or("").to_string());
        let disposition = resp.header("Content-Disposition").unwrap_or("").to_string();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut resp.into_reader(), &mut data).unwrap();
        (status, data, ctype, disposition)
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn http_api_and_gateway() {
    let sim = test_sim(8, true).await;
    let server = Server::start(sim.clone(), 0, 0).await.unwrap();
    let base = format!("http://127.0.0.1:{}", server.port);
    let gate = format!("http://127.0.0.1:{}", server.gateway_port);
    let get = |url: String| http("GET", url, vec![], vec![]);
    let post = |url: String, body: &str, headers| http("POST", url, body.as_bytes().to_vec(), headers);

    let data = sample("logs", 20_000);
    let (status, body, ..) = http("POST", format!("{base}/api/files?name=a%20b.json"), data.clone(), vec![]).await;
    assert_eq!(status, 200);
    let info: Value = serde_json::from_slice(&body).unwrap();
    let (status, got, _, disposition) = get(format!("{base}/api/files/{}/download", info["id"])).await;
    assert_eq!((status, got), (200, data));
    assert!(disposition.contains("a_b.json"), "{disposition}");

    let (status, page, ctype, _) = get(format!("{gate}/site/welcome/")).await;
    assert!(status == 200 && String::from_utf8_lossy(&page).contains("no server") && ctype.starts_with("text/html"));
    assert_eq!(get(format!("{gate}/site/welcome/style.css")).await.2, "text/css; charset=utf-8");
    assert_eq!(get(format!("{gate}/api/state")).await.0, 404, "API must not exist on the gateway port");
    let (_, page, ..) = get(format!("{base}/site/welcome/")).await; // follows the redirect
    assert!(String::from_utf8_lossy(&page).contains("no server"));

    let evil = vec![("Origin", "http://evil.example".to_string())];
    assert_eq!(post(format!("{base}/api/nodes"), "{}", evil).await.0, 403);
    assert_eq!(post(format!("{base}/api/nodes"), "{}", vec![("Origin", gate.clone())]).await.0, 403);
    assert_eq!(http("GET", format!("{base}/api/state"), vec![], vec![("Host", "evil.example".into())]).await.0, 403);
    assert_eq!(post(format!("{base}/api/nodes/ghost-99/kill"), "", vec![]).await.0, 404);
    assert_eq!(post(format!("{base}/api/get"), r#"{"link": "piper://x"}"#, vec![]).await.0, 400);
    assert_eq!(post(format!("{base}/api/config"), r#"{"loss": 9}"#, vec![]).await.0, 400);
    let (status, body, ..) = post(format!("{base}/api/bench?sample=dna"), "", vec![]).await;
    let rows: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!((status, rows["rows"].as_array().unwrap().len()), (200, bench::CODECS.len()));
    let (status, body, ..) = post(format!("{base}/api/nodes"), "{}", vec![]).await;
    let joined: Value = serde_json::from_slice(&body).unwrap();
    assert!(status == 200 && sim.node(joined["name"].as_str().unwrap()).is_ok());
    server.stop();
    sim.stop();
}
