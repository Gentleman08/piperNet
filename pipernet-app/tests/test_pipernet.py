import asyncio
import json
import os
import random
import unittest
import urllib.error
import urllib.request

from pipernet import bench, crypto, files, middleout, sites
from pipernet.node import REPLICAS, NotFound, make_name, name_key, valid_record
from pipernet.server import Server
from pipernet.sim import Simulation


class MiddleOut(unittest.TestCase):
    def roundtrip(self, data: bytes) -> bytes:
        packed = middleout.compress(data)
        self.assertEqual(middleout.decompress(packed), data)
        return packed

    def test_edge_cases(self):
        for data in (b"", b"a", b"ab", b"abc" * 5, bytes(70_000), b"x" * 15, b"x" * 16, b"x" * 17):
            self.roundtrip(data)

    def test_samples(self):
        for name in bench.SAMPLES:
            data = bench.sample(name, 40_000)
            packed = self.roundtrip(data)
            if name != "random":
                self.assertLess(len(packed), len(data) // 2, name)

    def test_fuzz_small_alphabet(self):
        rng = random.Random(3)
        for _ in range(300):
            self.roundtrip(bytes(rng.choice(b"abc") for _ in range(rng.randint(0, 400))))

    def test_multi_block(self):
        self.roundtrip(bench.sample("logs", middleout.BLOCK + 5000))

    def test_mirrored_matches_help(self):
        seg = random.Random(1).randbytes(3000)
        self.assertLess(len(self.roundtrip(seg + seg[::-1])), 3600)

    def test_random_is_stored(self):
        data = os.urandom(4096)
        self.assertLessEqual(len(self.roundtrip(data)), len(data) + 12)

    def test_corruption_is_detected_or_harmless(self):
        packed = bytearray(middleout.compress(bench.sample("text", 5000)))
        rng = random.Random(5)
        for _ in range(200):
            bad = bytearray(packed)
            bad[rng.randrange(len(bad))] ^= 1 << rng.randrange(8)
            try:
                middleout.decompress(bytes(bad))
            except middleout.CorruptData:
                pass
        with self.assertRaises(middleout.CorruptData):
            middleout.decompress(b"nope")
        with self.assertRaises(middleout.CorruptData):
            middleout.decompress(bytes(packed[:-20]))

    def test_weissman_reference_scores_one(self):
        rows = bench.run(bench.sample("text", 8000))
        ref = next(r for r in rows if r["codec"] == bench.REFERENCE)
        self.assertAlmostEqual(ref["weissman"], 1.0)
        self.assertTrue(all(r["ok"] for r in rows))


class Crypto(unittest.TestCase):
    def test_seal_open(self):
        alice, eve = crypto.Identity(), crypto.Identity()
        blob = crypto.seal(alice.box_pub, b"hello")
        self.assertEqual(alice.open(blob), b"hello")
        with self.assertRaises(crypto.CryptoError):
            eve.open(blob)

    def test_block_tamper(self):
        key = os.urandom(32)
        blob = bytearray(crypto.encrypt_block(key, b"data"))
        blob[-1] ^= 1
        with self.assertRaises(crypto.CryptoError):
            crypto.decrypt_block(key, bytes(blob))

    def test_name_records_are_first_come(self):
        owner, thief = crypto.Identity(), crypto.Identity()
        rec = make_name(owner, "site", "piper://a")
        self.assertTrue(valid_record(name_key("site"), rec))
        self.assertFalse(valid_record(name_key("other"), rec))
        self.assertFalse(valid_record(name_key("site"), make_name(thief, "site", "piper://b"), existing=rec))
        self.assertTrue(valid_record(name_key("site"), make_name(owner, "site", "piper://c"), existing=rec))
        self.assertFalse(valid_record(name_key("site"), dict(rec, target="piper://evil")))


class Network(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.sim = Simulation(nodes=20, seed=11, latency_ms=(0, 0))
        await self.sim.start(demo=False, maintain=False)
        self.names = list(self.sim.nodes)

    async def settle(self, rounds: int = 12):
        for _ in range(rounds):
            for n in self.sim.nodes.values():
                await n.maintain()

    async def test_lookup_finds_globally_closest(self):
        nodes = list(self.sim.nodes.values())
        rng = random.Random(2)
        for _ in range(20):
            target = rng.getrandbits(crypto.ID_BITS)
            src = rng.choice(nodes)
            _, found = await src.lookup(target)
            truth = sorted((n for n in nodes if n is not src), key=lambda n: n.id ^ target)[:REPLICAS]
            self.assertEqual([c.id for c in found[:REPLICAS]], [n.id for n in truth])

    async def test_file_roundtrip_from_another_node(self):
        data = bench.sample("logs", 70_000)
        entry = await self.sim.put_file("logs.json", data, self.names[0])
        self.assertLess(entry["stored"], len(data))
        manifest, got = await self.sim.get_file(entry["link"], self.names[7])
        self.assertEqual(got, data)
        self.assertEqual(manifest["name"], "logs.json")
        snap = self.sim.snapshot()
        self.assertTrue(all(r == REPLICAS for r in snap["files"][0]["replicas"]))

    async def test_empty_file_and_bad_links(self):
        entry = await self.sim.put_file("empty", b"")
        self.assertEqual((await self.sim.get_file(entry["link"]))[1], b"")
        with self.assertRaises(files.BadLink):
            await self.sim.get_file("piper://nonsense")
        key, _ = files.parse_link(entry["link"])
        with self.assertRaises(crypto.CryptoError):
            await self.sim.get_file(files.make_link(key, os.urandom(32)))

    async def test_nodes_reject_blocks_with_wrong_hash(self):
        a, b = (self.sim.node(n) for n in self.names[:2])
        res = await a.call(b.contact, "store", key=123, value=b"not the preimage")
        self.assertFalse(res["ok"])

    async def test_survives_failures_and_repairs(self):
        data = bench.sample("text", 60_000)
        entry = await self.sim.put_file("doc.txt", data, self.names[0])
        placement = self.sim.snapshot()["files"][0]["holders"]
        victims = sorted(placement, key=placement.get, reverse=True)[:2]
        for v in victims:
            self.sim.kill(v)
        reader = next(n for n in self.names if n not in victims)
        self.assertEqual((await self.sim.get_file(entry["link"], reader))[1], data)
        self.assertLess(min(self.sim.snapshot()["files"][0]["replicas"]), REPLICAS)
        await self.settle()
        self.assertEqual(min(self.sim.snapshot()["files"][0]["replicas"]), REPLICAS)
        self.assertEqual(self.sim.snapshot()["health"]["lost"], 0)

    async def test_direct_message(self):
        a, b = self.names[0], self.names[5]
        rec = await self.sim.send(a, b, "hi")
        self.assertEqual(rec["status"], "delivered")
        self.assertEqual(self.sim.node(b).inbox[-1]["text"], "hi")
        self.assertEqual(self.sim.node(b).inbox[-1]["from"], a)

    async def test_offline_message_waits_in_mailbox(self):
        a, b = self.names[0], self.names[5]
        self.sim.kill(b)
        rec = await self.sim.send(a, b, "read this later")
        self.assertEqual(rec["status"], "mailboxed")
        self.assertEqual(self.sim.node(b).inbox, [])
        for n in self.sim.nodes.values():  # mailbox holders only see ciphertext
            for items in n.mailbox.values():
                self.assertNotIn(b"read this later", b"".join(blob for _, blob in items))
        await self.sim.revive(b)
        self.assertEqual([m["text"] for m in self.sim.node(b).inbox], ["read this later"])
        self.assertEqual(self.sim.messages()[-1]["received"], "mailbox")

    async def test_forged_message_is_dropped(self):
        a, b = self.sim.node(self.names[0]), self.sim.node(self.names[1])
        self.assertFalse(b._receive(crypto.seal(b.identity.box_pub, b'{"from":"x"}'), "direct"))
        self.assertFalse(b._receive(os.urandom(100), "direct"))
        self.assertEqual(b.inbox, [])
        self.assertTrue(a.online)

    async def test_site_publish_resolve_update_and_squatting(self):
        content = {"index.html": b"<h1>v1</h1>", "css/site.css": b"body{}"}
        await self.sim.publish("my-site", content, self.names[0])
        self.assertEqual(await self.sim.site_file("my-site", "", self.names[9]), b"<h1>v1</h1>")
        self.assertEqual(await self.sim.site_file("my-site", "css/site.css", self.names[4]), b"body{}")
        with self.assertRaises(NotFound):
            await self.sim.site_file("my-site", "missing.html")
        with self.assertRaises(NotFound):
            await self.sim.site_file("no-such-site", "")
        await self.sim.publish("my-site", {"index.html": b"<h1>v2</h1>"}, self.names[0])
        self.assertEqual(await self.sim.site_file("my-site", "index.html", self.names[9]), b"<h1>v2</h1>")
        with self.assertRaises(PermissionError):
            await self.sim.publish("my-site", {"index.html": b"stolen"}, self.names[3])
        with self.assertRaises(ValueError):
            await sites.publish(self.sim.pick(), "Bad Name!", content)

    async def test_join_and_demo(self):
        node = await self.sim.add_node("server")
        self.assertGreater(len(node.table.all()), 3)
        await self.sim.stop()
        demo = Simulation(nodes=10, seed=1, latency_ms=(0, 0))
        await demo.start(demo=True, maintain=False)
        self.assertIn(b"<html", (await demo.site_file("welcome", "")).lower())
        self.assertEqual(len(demo.messages()), 2)

    async def test_packet_loss_is_tolerated(self):
        self.sim.net.loss = 0.15
        data = bench.sample("source", 30_000)
        entry = await self.sim.put_file("src.py", data, self.names[0])
        self.assertEqual((await self.sim.get_file(entry["link"], self.names[8]))[1], data)


class Http(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.sim = Simulation(nodes=8, seed=3, latency_ms=(0, 0))
        await self.sim.start(demo=True, maintain=False)
        self.server = Server(self.sim, port=0)
        await self.server.start()
        self.base = f"http://127.0.0.1:{self.server.port}"
        self.gate = f"http://127.0.0.1:{self.server.gateway_port}"

    async def asyncTearDown(self):
        await self.server.stop()

    async def req(self, url, data=None, headers=None, method=None):
        def go():
            r = urllib.request.Request(url, data=data, headers=headers or {}, method=method)
            try:
                with urllib.request.urlopen(r, timeout=20) as resp:
                    return resp.status, resp.read(), resp.headers
            except urllib.error.HTTPError as e:
                return e.code, e.read(), e.headers

        return await asyncio.to_thread(go)

    async def test_file_upload_and_download(self):
        data = bench.sample("logs", 20_000)
        status, body, _ = await self.req(self.base + "/api/files?name=a%20b.json", data)
        self.assertEqual(status, 200)
        info = json.loads(body)
        self.assertEqual(info["name"], "a b.json")
        status, got, headers = await self.req(f"{self.base}/api/files/{info['id']}/download")
        self.assertEqual((status, got), (200, data))
        self.assertIn("a_b.json", headers["Content-Disposition"])
        status, got, _ = await self.req(self.base + "/api/get", json.dumps({"link": info["link"]}).encode())
        self.assertEqual((status, got), (200, data))

    async def test_sites_live_on_their_own_origin(self):
        self.assertNotEqual(self.server.port, self.server.gateway_port)
        status, body, headers = await self.req(self.gate + "/site/welcome/")
        self.assertEqual(status, 200)
        self.assertIn(b"no server", body)
        self.assertTrue(headers["Content-Type"].startswith("text/html"))
        status, _, headers = await self.req(self.gate + "/site/welcome/style.css")
        self.assertEqual((status, headers["Content-Type"]), (200, "text/css; charset=utf-8"))
        self.assertEqual((await self.req(self.gate + "/api/state"))[0], 404)
        self.assertEqual((await self.req(self.gate + "/site/welcome/nope.html"))[0], 404)
        status, body, _ = await self.req(self.base + "/site/welcome/")  # follows the redirect
        self.assertIn(b"no server", body)

    async def test_guards_and_errors(self):
        post = dict(data=b"{}", method="POST")
        self.assertEqual((await self.req(self.base + "/api/nodes", headers={"Origin": "http://evil.example"}, **post))[0], 403)
        self.assertEqual((await self.req(self.base + "/api/nodes", headers={"Origin": self.gate}, **post))[0], 403)
        self.assertEqual((await self.req(self.base + "/api/state", headers={"Host": "evil.example"}))[0], 403)
        self.assertEqual((await self.req(self.base + "/api/nodes/ghost-99/kill", **post))[0], 404)
        self.assertEqual((await self.req(self.base + "/api/get", b'{"link": "piper://x"}'))[0], 400)
        self.assertEqual((await self.req(self.base + "/api/config", b'{"loss": 9}'))[0], 400)
        self.assertEqual((await self.req(self.base + "/api/messages", b'{"from": "a", "to": "b", "text": ""}'))[0], 400)
        status, body, _ = await self.req(self.base + "/api/bench?sample=dna", b"", method="POST")
        self.assertEqual(status, 200)
        self.assertEqual(len(json.loads(body)["rows"]), 4)
        status, body, _ = await self.req(self.base + "/api/nodes", **post)
        self.assertEqual(status, 200)
        self.assertIn(json.loads(body)["name"], self.sim.nodes)
        await self.sim.stop()


if __name__ == "__main__":
    unittest.main()
