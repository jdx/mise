import { DurableObject } from "cloudflare:workers";

import { initSync, issue } from "./pkg/signer.js";
import signer from "./pkg/signer_bg.wasm";

const encode = (value) => new TextEncoder().encode(JSON.stringify(value));
const origin = /^https:\/\/[a-z0-9.-]+(:\d{1,5})?\/?$/;

// One pair of sockets per invitation. The invitation identifies a room;
// only the two terminals can authorize the exchange inside it.
export default {
  fetch(request, env) {
    const path = new URL(request.url).pathname;
    const match =
      /^\/v1\/(setup|offer)\/([a-z]{2,12}-[a-z]{2,12}-[0-9]{6})$/.exec(path);
    if (
      !match ||
      request.method !== "GET" ||
      request.headers.get("Upgrade")?.toLowerCase() !== "websocket"
    )
      return new Response(null, { status: 404 });
    return env.ROOMS.getByName(match[2]).fetch(request);
  },
};

export class Room extends DurableObject {
  async fetch(request) {
    return this.ctx.blockConcurrencyWhile(async () => {
      const setup = new URL(request.url).pathname.startsWith("/v1/setup/");
      const peers = this.ctx.getWebSockets();
      const expiry = await this.ctx.storage.getAlarm();
      if (
        setup
          ? expiry !== null || peers.length
          : !expiry ||
            expiry <= Date.now() ||
            peers.length !== 1 ||
            peers[0].deserializeAttachment().paired
      )
        return new Response(null, { status: 409 });
      const [client, server] = Object.values(new WebSocketPair());
      if (setup) await this.ctx.storage.setAlarm(Date.now() + 600_000);
      this.ctx.acceptWebSocket(server);
      server.serializeAttachment({
        paired: !setup,
        ip: request.headers.get("CF-Connecting-IP"),
        messages: 0,
      });
      if (!setup) {
        peers[0].serializeAttachment({
          ...peers[0].deserializeAttachment(),
          paired: true,
        });
        peers[0].send("ready");
        server.send("ready");
      }
      return new Response(null, { status: 101, webSocket: client });
    });
  }

  // One private Durable Object per project UTC day. RPC is only accessible
  // via the binding, never through the invitation URL.
  async reserve(ips) {
    return this.ctx.blockConcurrencyWhile(async () => {
      const store = this.ctx.storage;
      const budget = (await store.get("budget")) ?? { total: 0, counts: {} };
      const hour = Math.floor(Date.now() / 3600000);
      const keys = [...new Set(ips)].map((ip) => hour + "/" + ip);
      if (budget.total >= 100 || keys.some((key) => budget.counts[key] >= 6))
        return false;
      if (!budget.total) await store.setAlarm(Date.now() + 86400000);
      budget.total++;
      for (const key of keys)
        budget.counts[key] = (budget.counts[key] ?? 0) + 1;
      await store.put("budget", budget);
      return true;
    });
  }

  async decide(a, b) {
    const states = [a, b].map((s) => s.deserializeAttachment());
    if (states.some((s) => s.messages !== 2)) return;
    const direct = states.every((s) => s.direct);
    const env = this.env;
    let proposed = null;
    if (
      !direct &&
      states.every((s) => s.hosted) &&
      (env.IROH_SERVICES_API_SECRET || env.IROH_RELAY_URL)
    ) {
      if (
        !env.IROH_SERVICES_API_SECRET ||
        !origin.test(env.IROH_RELAY_URL) ||
        states.some((s) => !s.ip) ||
        states[0].id === states[1].id
      )
        return this.close();
      proposed = env.IROH_RELAY_URL;
    }
    for (const [i, ws] of [a, b].entries()) {
      ws.serializeAttachment({ ...states[i], fallback: !direct, proposed });
      ws.send(encode([direct, proposed]));
    }
  }

  // Mint only after both operators approved. Neither the approval delay
  // nor a declined prompt should consume the lifetime of a grant.
  async grant(a, b) {
    const states = [a, b].map((s) => s.deserializeAttachment());
    if (!states.every((s) => s.approved)) return;
    const env = this.env;
    if (!states.every((s) => s.proposed === env.IROH_RELAY_URL))
      return this.close();
    const key = "grants/" + Math.floor(Date.now() / 86400000);
    if (!(await env.ROOMS.getByName(key).reserve(states.map((s) => s.ip)))) {
      for (const ws of [a, b]) ws.send("limit");
      return this.close();
    }
    initSync({ module: signer });
    const tokens = states.map((s) => issue(env.IROH_SERVICES_API_SECRET, s.id));
    if (!tokens.every(Boolean)) return this.close();
    a.send(encode(tokens[0]));
    b.send(encode(tokens[1]));
  }

  async webSocketMessage(socket, data) {
    const state = socket.deserializeAttachment();
    const peer = this.ctx.getWebSockets().find((s) => s !== socket);
    if (
      !state.paired ||
      !peer ||
      typeof data === "string" ||
      ++state.messages > 3 ||
      data.byteLength > 512
    ) {
      this.close();
      return;
    }
    // Accept only endpoint metadata. No repository data, tokens or
    // open-ended forwarding through the rendezvous worker.
    try {
      const fields = JSON.parse(
        new TextDecoder("utf-8", { fatal: true }).decode(data),
      );
      if (state.messages === 1) {
        if (
          !Array.isArray(fields) ||
          fields.length !== 3 ||
          typeof fields[2] !== "boolean" ||
          typeof fields[0] !== "string" ||
          !/^[a-f0-9]{64}$/.test(fields[0]) ||
          !(
            fields[1] === null ||
            (Number.isInteger(fields[1]) && fields[1] > 0 && fields[1] <= 65535)
          )
        )
          return this.close();
        state.id = fields[0];
        state.hosted = fields[2];
        // Use the address of this WebSocket, never a client-specified destination.
        const address =
          fields[1] && /^\d+(\.\d+){3}$/.test(state.ip)
            ? state.ip + ":" + fields[1]
            : null;
        data = encode([fields[0], address]);
      } else if (state.messages === 2) {
        if (typeof fields !== "boolean") return this.close();
        state.direct = fields;
        socket.serializeAttachment(state);
        await this.decide(socket, peer);
        return;
      } else if (state.proposed) {
        if (fields !== true) return this.close();
        state.approved = true;
        socket.serializeAttachment(state);
        await this.grant(socket, peer);
        return;
      } else if (
        !state.fallback ||
        typeof fields !== "string" ||
        !origin.test(fields)
      ) {
        return this.close();
      } else {
        // Wait for both home relays. Otherwise one client can close its
        // socket after reading the first announcement, before the other
        // announcement reaches the Worker.
        state.home = fields;
        socket.serializeAttachment(state);
        const other = peer.deserializeAttachment();
        if (other.home) {
          socket.send(encode(other.home));
          peer.send(encode(state.home));
        }
        return;
      }
    } catch {
      return this.close();
    }
    socket.serializeAttachment(state);
    peer.send(data);
  }

  close() {
    for (const ws of this.ctx.getWebSockets()) {
      if (ws.readyState === WebSocket.OPEN) {
        ws.send("end");
        ws.close(1000, "session ended");
      }
    }
  }

  webSocketClose(ws) {
    ws.close(1000, "session ended");
    this.close();
  }
  webSocketError() {
    this.close();
  }
  async alarm() {
    this.close();
    await this.ctx.storage.delete("budget");
  }
}
