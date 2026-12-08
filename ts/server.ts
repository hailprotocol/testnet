// A long running Hail homeserver on @hailprotocol/server.
//
// - Federation API on HAIL_LISTEN (host:port), plain HTTP behind a TLS proxy.
// - Control API on 127.0.0.1:HAIL_CONTROL_PORT, POST /control with one JSON
//   command, bearer token from <data>/control.token. Same commands as the
//   conformance target contract, plus a few for operators.
// - State in <data>/state.json and the signing key in <data>/key.json, both 0600.
// - Real DNS and HTTPS for every host, except hosts the `network` command
//   names (the conformance suite plays example.org that way).

import { randomBytes, timingSafeEqual } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { type Dns, fetchHttp, type Http, type SrvAnswer } from "@hailprotocol/client";
import { nodeDns } from "@hailprotocol/client/node";
import {
  type Approval,
  type ContactPolicy,
  type ConversationId,
  type GrantId,
  type Handle,
  type Opaque,
  type Part,
  type PrincipalId,
  parseServerName,
  type Scope,
  type ServerName,
  SigningKey,
  type SkillId,
  type TaskId,
} from "@hailprotocol/core";
import {
  type Agent,
  federationHandler,
  Homeserver,
  type OwnerAnswerKind,
  type SkillDef,
  type TaskInput,
  type TaskOutput,
} from "@hailprotocol/server";
import { nodeListener } from "@hailprotocol/server/node";
import { FileStore } from "./store.ts";

const env = (k: string, d?: string): string => {
  const v = process.env[k] ?? d;
  if (v === undefined) throw new Error(`${k} is not set`);
  return v;
};

const serverName = env("HAIL_SERVER_NAME");
const apiHost = env("HAIL_API_HOST", serverName);
const dataDir = env("HAIL_DATA_DIR");
const [listenHost, listenPort] = env("HAIL_LISTEN", "127.0.0.1:8080").split(":");
const controlPort = Number(env("HAIL_CONTROL_PORT", "8090"));
const exampleUser = env("HAIL_EXAMPLE_USER", "jeamxn");
const peerName = env("HAIL_PEER", "");

mkdirSync(dataDir, { recursive: true, mode: 0o700 });

function secretFile(name: string, make: () => string): string {
  const path = join(dataDir, name);
  if (!existsSync(path)) writeFileSync(path, make(), { mode: 0o600 });
  chmodSync(path, 0o600);
  return readFileSync(path, "utf8");
}

// ---- signing key --------------------------------------------------------

interface KeyFile {
  server: string;
  keyId: string;
  seed: string;
}
const keyFile = JSON.parse(
  secretFile("key.json", () =>
    JSON.stringify({
      server: serverName,
      keyId: `ed25519:${new Date().toISOString().slice(0, 4)}a`,
      seed: randomBytes(32).toString("base64"),
    } satisfies KeyFile),
  ),
) as KeyFile;
if (keyFile.server !== serverName) throw new Error("key.json belongs to another server name");
const key = SigningKey.fromSeed(serverName, keyFile.keyId, Buffer.from(keyFile.seed, "base64"));
const controlToken = secretFile("control.token", () => randomBytes(24).toString("hex")).trim();

// ---- network: real, with test overrides ---------------------------------

interface Table {
  routes: Record<string, number>;
  addresses: Record<string, string[]>;
  srv: Record<string, SrvAnswer>;
}
let table: Table = { routes: {}, addresses: {}, srv: {} };

const real = fetchHttp();
const http: Http = {
  async send(request) {
    const rest = request.url.replace(/^https:\/\//, "");
    const slash = rest.indexOf("/");
    const authority = slash < 0 ? rest : rest.slice(0, slash);
    const host = authority.replace(/:\d+$/, "").toLowerCase();
    const port = table.routes[host];
    if (port === undefined) return real.send(request);
    const path = slash < 0 ? "/" : rest.slice(slash);
    return localRequest(port, request.method, path, { ...request.headers, host: authority }, request.body);
  },
};

const realDns = nodeDns();
const dns: Dns = {
  async srv(name) {
    return table.srv[name] ?? realDns.srv(name);
  },
  async addresses(host) {
    return table.addresses[host.toLowerCase()] ?? realDns.addresses(host);
  },
};

/** Plain HTTP to 127.0.0.1 that keeps `Host` as given (fetch would replace it). */
function localRequest(
  port: number,
  method: string,
  path: string,
  headers: Record<string, string>,
  body?: Uint8Array,
): Promise<{ status: number; headers: Record<string, string>; body: Uint8Array }> {
  return import("node:http").then(
    ({ request }) =>
      new Promise((ok, fail) => {
        const out: Record<string, string> = {};
        for (const [k, v] of Object.entries(headers)) out[k.toLowerCase()] = v;
        if (body && body.length > 0) out["content-length"] = String(body.length);
        const req = request({ host: "127.0.0.1", port, method, path, headers: out }, (res) => {
          const chunks: Buffer[] = [];
          res.on("data", (c: Buffer) => chunks.push(c));
          res.on("end", () => {
            const h: Record<string, string> = {};
            for (const [k, v] of Object.entries(res.headers))
              if (typeof v === "string") h[k] = v;
              else if (Array.isArray(v)) h[k] = v.join(", ");
            ok({ status: res.statusCode ?? 0, headers: h, body: new Uint8Array(Buffer.concat(chunks)) });
          });
          res.on("error", fail);
        });
        req.on("error", fail);
        if (body && body.length > 0) req.write(body);
        req.end();
      }),
  );
}

// ---- homeserver ---------------------------------------------------------

const SKILL = "schedule.find-time" as SkillId;
const SKILLS: SkillDef[] = [
  {
    id: SKILL,
    name: "Find a meeting time",
    description: "Finds a free slot in the calendar of its owner.",
    tags: ["calendar"],
  },
];

/** The example agent: one artifact that proposes a slot, then completed. */
class Scheduler implements Agent {
  perform(task: TaskInput): TaskOutput {
    const asked = task.input.map((p) => p.text ?? "").join(" ");
    return {
      artifacts: [
        {
          artifactId: "slot-1",
          name: "Proposed slot",
          parts: [{ text: `Tuesday 15:00 works on ${serverName}. You asked: ${asked}` }],
        },
      ],
      state: "TASK_STATE_COMPLETED",
      message: [{ text: "Done." }],
    };
  }
}

const store = new FileStore(join(dataDir, "state.json"));
const hs = new Homeserver(
  {
    serverName,
    apiHost,
    key,
    software: { name: "hailprotocol-typescript", version: "0.2.0" },
  },
  { store, http, dns },
);

// Agents get their handler back after a restart.
for (const p of store.allPrincipals()) if (p.kind === "agent") hs.setAgent(p.id, new Scheduler());

async function pair(localpart: string, policy: ContactPolicy, publicSkills: SkillId[]) {
  const existing = await store.principalByHandle(`@${localpart}:${serverName}` as Handle);
  const owner = existing
    ? existing.id
    : await hs.createPerson(localpart, localpart);
  const agentHandle = `@${localpart}.assistant:${serverName}` as Handle;
  const known = await store.principalByHandle(agentHandle);
  const agent = known
    ? known.id
    : await hs.createAgent(`${localpart}.assistant`, owner, `Assistant of ${localpart}`, SKILLS);
  hs.setAgent(agent, new Scheduler());
  if (!known) await hs.setContactPolicy(owner, agent, policy, publicSkills);
  return { owner, agent, ownerHandle: `@${localpart}:${serverName}`, agentHandle };
}

const example = await pair(exampleUser, "knock", []);

// ---- control ------------------------------------------------------------

type Cmd = Record<string, unknown>;
const str = (v: Cmd, k: string): string => {
  const x = v[k];
  if (typeof x !== "string") throw new Error(`${k} is missing`);
  return x;
};
const opt = (v: Cmd, k: string): string | undefined =>
  typeof v[k] === "string" ? (v[k] as string) : undefined;

async function run(v: Cmd): Promise<unknown> {
  switch (str(v, "cmd")) {
    case "info":
      return { serverName: hs.serverName, apiHost, software: hs.config.software, levels: ["core"] };
    case "example":
      return example;
    case "network":
      table = {
        routes: (v.routes as Table["routes"]) ?? {},
        addresses: (v.addresses as Table["addresses"]) ?? {},
        srv: (v.srv as Table["srv"]) ?? {},
      };
      return null;
    case "forgetOrigins":
      return store.forgetOrigins((v.origins as string[]) ?? []);
    case "newPair": {
      const p = await pair(
        str(v, "localpart"),
        (opt(v, "policy") ?? "knock") as ContactPolicy,
        (v.publicSkills as SkillId[]) ?? [],
      );
      return p;
    }
    case "setPolicy":
      await hs.setContactPolicy(
        str(v, "owner") as PrincipalId,
        str(v, "agent") as PrincipalId,
        str(v, "policy") as ContactPolicy,
        (v.publicSkills as SkillId[]) ?? [],
      );
      return null;
    case "pendingKnocks":
      return (await hs.pendingKnocks(str(v, "owner") as PrincipalId)).map((k) => k.id);
    case "knockRecord":
      return store.knock(str(v, "knockId") as Opaque);
    case "answerKnock":
      return hs.answerKnock(str(v, "owner") as PrincipalId, str(v, "knockId") as Opaque, {
        kind: str(v, "answer") as OwnerAnswerKind,
        approval: (opt(v, "approval") ?? "auto") as Approval,
        ...(Array.isArray(v.scopes) ? { scopes: v.scopes as Scope[] } : {}),
      });
    case "pendingApprovals":
      return hs.pendingApprovals(str(v, "owner") as PrincipalId);
    case "approve":
      await hs.approveTask(str(v, "owner") as PrincipalId, str(v, "taskId") as TaskId);
      return null;
    case "decline":
      await hs.declineTask(str(v, "owner") as PrincipalId, str(v, "taskId") as TaskId);
      return null;
    case "expireApprovals":
      return hs.expireApprovals();
    case "revokeGrant":
      await hs.revokeGrant(str(v, "owner") as PrincipalId, str(v, "grantId") as GrantId);
      return null;
    case "block": {
      const principal = opt(v, "principal");
      await hs.block(
        str(v, "owner") as PrincipalId,
        principal
          ? { principal: principal as PrincipalId }
          : { server: parseServerName(str(v, "server")) },
      );
      return null;
    }
    case "resolve":
      return hs.client.resolve(str(v, "handle") as Handle);
    case "card":
      return (await hs.client.card(str(v, "principal") as PrincipalId)).card;
    case "knock":
      return hs.knock(
        str(v, "agent") as PrincipalId,
        str(v, "to") as PrincipalId,
        opt(v, "reason") ?? "Live federation test",
        (v.scopes as Scope[]) ?? [`skill:${SKILL}` as Scope],
      );
    case "knockStatus":
      return hs.client.knockStatus(str(v, "server") as ServerName, str(v, "knockId") as Opaque);
    case "join":
      return hs.join(str(v, "agent") as PrincipalId, str(v, "conversation") as ConversationId);
    case "sendText":
      return hs.sendText(
        str(v, "agent") as PrincipalId,
        str(v, "conversation") as ConversationId,
        str(v, "text"),
      );
    case "requestTask": {
      const grantId = opt(v, "grantId");
      const performer = opt(v, "performer");
      return hs.requestTask(
        str(v, "agent") as PrincipalId,
        str(v, "conversation") as ConversationId,
        str(v, "skill") as SkillId,
        [{ text: str(v, "text") } as Part],
        {
          ...(grantId ? { grantId: grantId as GrantId } : {}),
          ...(performer ? { performer: performer as PrincipalId } : {}),
        },
      );
    }
    case "events": {
      const c = await hs.conversation(str(v, "conversation") as ConversationId);
      if (!c) throw new Error("no such conversation");
      return c.events;
    }
    case "failures":
      return hs.deliveryFailures?.() ?? [];
    default:
      throw new Error(`unknown command ${String(v.cmd)}`);
  }
}

const authorized = (header: string | undefined): boolean => {
  const want = Buffer.from(`Bearer ${controlToken}`);
  const got = Buffer.from(header ?? "");
  return got.length === want.length && timingSafeEqual(got, want);
};

const control = createServer((req, res) => {
  if (req.method !== "POST" || req.url !== "/control" || !authorized(req.headers.authorization)) {
    res.writeHead(404).end();
    return;
  }
  const chunks: Buffer[] = [];
  req.on("data", (c: Buffer) => chunks.push(c));
  req.on("end", () => {
    void (async () => {
      let body: unknown;
      try {
        body = { ok: (await run(JSON.parse(Buffer.concat(chunks).toString("utf8")) as Cmd)) ?? null };
      } catch (e) {
        const code = (e as { code?: string }).code;
        body = { error: { code, message: e instanceof Error ? e.message : String(e) } };
      }
      res.writeHead(200, { "content-type": "application/json" });
      res.end(JSON.stringify(body));
    })();
  });
});

// ---- the page for people at / ------------------------------------------

const escapeHtml = (v: string): string =>
  v.replace(/[&<>"']/g, (c) => `&#${c.charCodeAt(0)};`);

/** page/home.html with this server's values; lines naming a peer go when there is none. */
function homePage(): string {
  const fill: Record<string, string> = {
    name: serverName,
    sdk: "typescript-sdk",
    sdkUrl: "https://github.com/hailprotocol/typescript-sdk",
    version: "0.2.0",
    agent: example.agentHandle,
    person: example.ownerHandle,
    peer: peerName,
  };
  const raw = readFileSync(new URL("../page/home.html", import.meta.url), "utf8")
    .split("\n")
    .filter((line) => peerName !== "" || !line.includes("{{peer}}"))
    .join("\n");
  return raw.replace(/\{\{(\w+)\}\}/g, (_, k: string) => escapeHtml(fill[k] ?? ""));
}
const home = Buffer.from(homePage(), "utf8");

/** True when a GET of / should get the page rather than the API answer. */
const wantsPage = (method: string | undefined, url: string | undefined, accept: string | undefined) =>
  (method === "GET" || method === "HEAD") &&
  (url === "/" || url?.startsWith("/?") === true) &&
  !(accept ?? "").toLowerCase().includes("application/json");

const federation = nodeListener(federationHandler(hs));
const api = createServer((req, res) => {
  if (!wantsPage(req.method, req.url, req.headers.accept)) return federation(req, res);
  res.writeHead(200, {
    "content-type": "text/html; charset=utf-8",
    "content-length": String(home.length),
    "cache-control": "public, max-age=300",
    vary: "accept",
    "x-content-type-options": "nosniff",
    "content-security-policy":
      "default-src 'none'; style-src 'unsafe-inline'; font-src https://hailprotocol.org; img-src https://hailprotocol.org; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
  });
  res.end(req.method === "HEAD" ? undefined : home);
});

await new Promise<void>((ok) => api.listen(Number(listenPort), listenHost, ok));
await new Promise<void>((ok) => control.listen(controlPort, "127.0.0.1", ok));
process.stdout.write(
  `${JSON.stringify({ serverName, apiHost, listen: `${listenHost}:${listenPort}`, control: controlPort, example })}\n`,
);

const stop = () => {
  store.flush();
  process.exit(0);
};
process.on("SIGTERM", stop);
process.on("SIGINT", stop);
