// Knock, accept and one task between two running test homeservers.
//   node deploy/exchange.mjs <asker.env> <performer.env>
// Each env file is the one its server runs with (see deploy/*.env.example):
// HAIL_SERVER_NAME, HAIL_CONTROL_PORT and HAIL_DATA_DIR (for control.token).
// The asker agent knocks the performer agent, the performer owner accepts,
// the asker joins and asks for one task, and both copies of the
// conversation are compared. Exits non zero on any failure.

import { readFileSync } from "node:fs";

function side(path) {
  const env = {};
  for (const line of readFileSync(path, "utf8").split("\n")) {
    const m = /^\s*([A-Z_]+)=(.*)$/.exec(line);
    if (m) env[m[1]] = m[2].trim();
  }
  for (const k of ["HAIL_SERVER_NAME", "HAIL_CONTROL_PORT", "HAIL_DATA_DIR"])
    if (!env[k]) throw new Error(`${path}: ${k} is missing`);
  return {
    server: env.HAIL_SERVER_NAME,
    port: Number(env.HAIL_CONTROL_PORT),
    token: readFileSync(`${env.HAIL_DATA_DIR}/control.token`, "utf8").trim(),
  };
}

const [fromPath, toPath] = process.argv.slice(2);
if (!fromPath || !toPath) throw new Error("usage: exchange.mjs <asker.env> <performer.env>");
const SIDES = { from: side(fromPath), to: side(toPath) };
const fromName = "from";
const toName = "to";
const to = SIDES.to;

async function call(sideName, cmd, args = {}) {
  const side = SIDES[sideName];
  const res = await fetch(`http://127.0.0.1:${side.port}/control`, {
    method: "POST",
    headers: { authorization: `Bearer ${side.token}`, "content-type": "application/json" },
    body: JSON.stringify({ cmd, ...args }),
  });
  const body = await res.json();
  if (body.error) throw new Error(`${sideName} ${cmd}: ${JSON.stringify(body.error)}`);
  return body.ok;
}

const until = async (what, fn, ms = 30000) => {
  const end = Date.now() + ms;
  for (;;) {
    try {
      const v = await fn();
      if (v) return v;
    } catch {}
    if (Date.now() > end) throw new Error(`timed out: ${what}`);
    await new Promise((r) => setTimeout(r, 300));
  }
};

const log = (...a) => console.log(new Date().toISOString(), ...a);
const SKILL = "schedule.find-time";

const a = await call(fromName, "example");
const b = await call(toName, "example");
log(`asker ${a.agentHandle} (${a.agent})`);
log(`performer ${b.agentHandle} (${b.agent})`);

const resolved = await call(fromName, "resolve", { handle: b.agentHandle });
log(`resolve ${b.agentHandle} on ${SIDES.from.server}:`, JSON.stringify(resolved));

const k = await call(fromName, "knock", {
  agent: a.agent,
  to: b.agent,
  reason: `Live test ${SIDES.from.server} to ${to.server}`,
  scopes: [`skill:${SKILL}`],
});
log(`knock sent ${k.knockId}`);

const pending = await until("the knock reached the owner", async () => {
  const list = await call(toName, "pendingKnocks", { owner: b.owner });
  return list.includes(k.knockId) ? list : undefined;
});
log(`pending at ${toName} owner: ${pending.length}`);

const answer = await call(toName, "answerKnock", {
  owner: b.owner,
  knockId: k.knockId,
  answer: "accept",
  approval: "auto",
});
log(`answered accept:`, JSON.stringify(answer));

const st = await until("the knock answer reached the asker", async () => {
  const s = await call(fromName, "knockStatus", { server: to.server, knockId: k.knockId });
  return s.status === "accepted" && s.conversation ? s : undefined;
});
log(`knock status at ${fromName}:`, JSON.stringify(st));

await until("the invite reached the asker", () => call(fromName, "events", { conversation: st.conversation }));
await call(fromName, "join", { agent: a.agent, conversation: st.conversation });
log(`joined ${st.conversation}`);

await until("the join reached the host", async () => {
  const ev = await call(toName, "events", { conversation: st.conversation });
  return ev.some(
    (e) => e.type === "hail.member" && e.content.principal === a.agent && e.content.membership === "join",
  );
});

const r = await call(fromName, "requestTask", {
  agent: a.agent,
  conversation: st.conversation,
  skill: SKILL,
  text: "Find 30 minutes next week",
  grantId: st.grantId,
  performer: b.agent,
});
log(`task asked ${r.taskId}`);

const events = await until("the task completed in the asker copy", async () => {
  const ev = await call(fromName, "events", { conversation: st.conversation });
  return ev.some((e) => e.type === "hail.task.status" && e.content.taskId === r.taskId && e.content.state === "TASK_STATE_COMPLETED")
    ? ev
    : undefined;
});
const artifact = events.find((e) => e.type === "hail.task.artifact" && e.content.taskId === r.taskId);
log(`artifact:`, JSON.stringify(artifact?.content?.artifact?.parts ?? artifact?.content));
const host = await call(toName, "events", { conversation: st.conversation });
log(`events ${fromName} copy ${events.length}, ${toName} host ${host.length}`);
for (const e of host) log(`  ${e.depth ?? ""} ${e.type} ${e.sender} ${e.eventId ?? ""}`);
const ids = (list) => list.map((e) => e.eventId).join(" ");
if (!artifact) throw new Error("no artifact in the asker copy");
if (ids(events) !== ids(host.slice(0, events.length)))
  throw new Error("the asker copy differs from the host");
console.log("RESULT ok");
