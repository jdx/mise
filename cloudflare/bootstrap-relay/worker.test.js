// Run against the local Workers runtime started with cf dev.
import assert from "node:assert/strict";
import { once } from "node:events";
import { generateKeyPairSync, randomInt } from "node:crypto";
import test from "node:test";

const url = process.env.RELAY_URL ?? "ws://127.0.0.1:5173";
const encode = (x) => Buffer.from(JSON.stringify(x));
const hello = encode(["1".repeat(64), null, false]);

function connect(role, room) {
  return new WebSocket(url + "/v1/" + role + "/" + room);
}

async function pair(t) {
  const room = "quiet-river-" + randomInt(100000, 1000000);
  const a = connect("setup", room);
  await once(a, "open");
  const ready = once(a, "message");
  const b = connect("offer", room);
  t.after(() => {
    a.close();
    b.close();
  });
  const both = await Promise.all([ready, once(b, "message")]);
  for (const [msg] of both) assert.equal(msg.data, "ready");
  return { a, b, room };
}

async function exchange(a, b, left, right) {
  a.binaryType = b.binaryType = "arraybuffer";
  const replies = [once(a, "message"), once(b, "message")];
  a.send(left);
  b.send(right);
  return (await Promise.all(replies)).map(([msg]) =>
    typeof msg.data === "string" ? msg.data : JSON.parse(Buffer.from(msg.data)),
  );
}

test(
  "one handshake each, no third peer or replay",
  { timeout: 5000 },
  async (t) => {
    const { a, b, room } = await pair(t);
    await once(connect("offer", room), "error");
    const intro = ["1".repeat(64), null];
    assert.deepEqual(await exchange(a, b, hello, hello), [intro, intro]);
    assert.deepEqual(await exchange(a, b, encode(false), encode(true)), [
      [false, null],
      [false, null],
    ]);
    const relay = "https://example.org:1234/";
    const replies = [once(a, "message"), once(b, "message")];
    let released = false;
    replies[1].then(() => {
      released = true;
    });
    a.send(encode(relay));
    await new Promise((resolve) => setTimeout(resolve, 100));
    assert.equal(released, false);
    b.send(encode("https://other.example.org/"));
    assert.deepEqual(
      (await Promise.all(replies)).map(([msg]) =>
        JSON.parse(Buffer.from(msg.data)),
      ),
      ["https://other.example.org/", relay],
    );
    const closed = once(b, "close");
    a.send(hello);
    await closed;
    await once(connect("setup", room), "error");
  },
);

function hosted() {
  const { x } = generateKeyPairSync("ed25519").publicKey.export({
    format: "jwk",
  });
  return encode([Buffer.from(x, "base64url").toString("hex"), null, true]);
}

test(
  "direct connections never receive grants",
  { timeout: 5000 },
  async (t) => {
    const { a, b } = await pair(t);
    await exchange(a, b, hosted(), hosted());
    assert.deepEqual(await exchange(a, b, encode(true), encode(true)), [
      [true, null],
      [true, null],
    ]);
  },
);

test(
  "six paid fallbacks from a shared IP, then limited",
  { skip: !process.env.TEST_GRANTS, timeout: 10000 },
  async (t) => {
    for (let i = 0; i < 7; i++) {
      const { a, b } = await pair(t);
      await exchange(a, b, hosted(), hosted());
      const proposal = [false, "https://paid.invalid/"];
      assert.deepEqual(await exchange(a, b, encode(false), encode(false)), [
        proposal,
        proposal,
      ]);
      const results = await exchange(a, b, encode(true), encode(true));
      if (i === 6) {
        assert.deepEqual(results, ["limit", "limit"]);
        return;
      }
      for (const token of results)
        assert.ok(typeof token === "string" && /^[a-z2-7]+$/.test(token));
      assert.ok(results[0] !== results[1]);
      a.close();
      b.close();
    }
  },
);

for (const data of [
  Buffer.from("not an introduction"),
  Buffer.alloc(513),
  Buffer.from(JSON.stringify(["1".repeat(64), "127.0.0.1:9999", false])),
]) {
  test(
    "reject unexpected data of length " + data.length,
    { timeout: 5000 },
    async (t) => {
      const { a, b } = await pair(t);
      const response = once(b, "message");
      a.send(data);
      assert.equal((await response)[0].data, "end");
    },
  );
}
