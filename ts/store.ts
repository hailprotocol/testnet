// A Store kept in one JSON file. Every write marks the state dirty and a
// short timer writes the whole state to a temporary file, then renames it
// over the old one, so a crash leaves either the old or the new state.
// Small and slow on purpose: this server holds a handful of principals.

import { chmodSync, existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import type {
  ConversationId,
  GrantId,
  HailEvent,
  Handle,
  Opaque,
  PrincipalId,
  ServerName,
  TaskId,
  TransactionResult,
} from "@hailprotocol/core";
import {
  type ApprovalRecord,
  type Conversation,
  type GrantRecord,
  type KnockRecord,
  type Principal,
  type Store,
  StoreConflict,
  type TaskRecord,
} from "@hailprotocol/server";

interface State {
  principals: Record<string, Principal>;
  knocks: Record<string, KnockRecord>;
  grants: Record<string, GrantRecord>;
  conversations: Record<string, Conversation>;
  transactions: Record<string, TransactionResult>;
  approvals: Record<string, ApprovalRecord>;
}

const empty = (): State => ({
  principals: {},
  knocks: {},
  grants: {},
  conversations: {},
  transactions: {},
  approvals: {},
});

const copy = <T>(v: T | undefined): T | undefined =>
  v === undefined ? undefined : structuredClone(v);

const depthOf = (c: Conversation): number => c.events.length;

export class FileStore implements Store {
  readonly #path: string;
  #s: State;
  #timer: ReturnType<typeof setTimeout> | undefined;

  constructor(path: string) {
    this.#path = path;
    this.#s = existsSync(path)
      ? { ...empty(), ...(JSON.parse(readFileSync(path, "utf8")) as Partial<State>) }
      : empty();
  }

  /** Writes now. Call before the process exits. */
  flush(): void {
    if (this.#timer) clearTimeout(this.#timer);
    this.#timer = undefined;
    const tmp = `${this.#path}.tmp`;
    writeFileSync(tmp, JSON.stringify(this.#s), { mode: 0o600 });
    chmodSync(tmp, 0o600);
    renameSync(tmp, this.#path);
  }

  #dirty(): void {
    if (!this.#timer) this.#timer = setTimeout(() => this.flush(), 25);
  }

  /** Every local principal, for wiring agent handlers after a restart. */
  allPrincipals(): Principal[] {
    return Object.values(this.#s.principals).map((p) => structuredClone(p));
  }

  /**
   * Drops knocks and stored transaction answers of the given origin servers.
   * The conformance suite knocks from example.org many times a run; without
   * this the daily knock limit of that origin would fail the next run.
   */
  forgetOrigins(origins: string[]): number {
    const gone = new Set(origins.map((o) => o.toLowerCase()));
    let n = 0;
    for (const [id, k] of Object.entries(this.#s.knocks))
      if (gone.has(k.origin.toLowerCase())) {
        delete this.#s.knocks[id];
        n++;
      }
    for (const key of Object.keys(this.#s.transactions))
      if (gone.has((key.split(" ")[0] ?? "").toLowerCase())) delete this.#s.transactions[key];
    this.#dirty();
    return n;
  }

  async principal(id: PrincipalId) {
    return copy(this.#s.principals[id]);
  }
  async principalByHandle(handle: Handle) {
    for (const p of Object.values(this.#s.principals)) if (p.handle === handle) return copy(p);
    return undefined;
  }
  async putPrincipal(p: Principal) {
    this.#s.principals[p.id] = structuredClone(p);
    this.#dirty();
  }
  async knock(id: Opaque) {
    return copy(this.#s.knocks[id]);
  }
  async knocks() {
    return Object.values(this.#s.knocks).map((k) => structuredClone(k));
  }
  async putKnock(k: KnockRecord) {
    this.#s.knocks[k.id] = structuredClone(k);
    this.#dirty();
  }
  async grant(id: GrantId) {
    return copy(this.#s.grants[id]);
  }
  async grantsForAgent(agent: PrincipalId) {
    return Object.values(this.#s.grants)
      .filter((g) => g.grant.agent === agent)
      .map((g) => structuredClone(g));
  }
  async putGrant(g: GrantRecord) {
    this.#s.grants[g.grant.grantId] = structuredClone(g);
    this.#dirty();
  }
  async conversation(id: ConversationId) {
    return copy(this.#s.conversations[id]);
  }
  async conversationIds() {
    return Object.keys(this.#s.conversations) as ConversationId[];
  }
  async appendEvents(id: ConversationId, events: HailEvent[], fromDepth: number) {
    let c = this.#s.conversations[id];
    if (!c && fromDepth === 0) c = { id, events: [], tasks: {} } as unknown as Conversation;
    if (!c) throw new StoreConflict(`conversation ${id} does not exist`);
    if (depthOf(c) !== fromDepth)
      throw new StoreConflict(`conversation ${id} ends at ${depthOf(c)}, not ${fromDepth}`);
    for (const ev of events) c.events.push(structuredClone(ev));
    this.#s.conversations[id] = c;
    this.#dirty();
  }
  async events(id: ConversationId, from: number, limit: number) {
    const c = this.#s.conversations[id];
    return c ? c.events.slice(from, from + limit).map((e) => structuredClone(e)) : [];
  }
  async putTask(conversation: ConversationId, task: TaskRecord) {
    const c = this.#s.conversations[conversation];
    if (!c) throw new StoreConflict(`conversation ${conversation} does not exist`);
    c.tasks[task.id] = structuredClone(task);
    this.#dirty();
  }
  async approval(taskId: TaskId) {
    return copy(this.#s.approvals[taskId]);
  }
  async approvals() {
    return Object.values(this.#s.approvals).map((a) => structuredClone(a));
  }
  async putApproval(a: ApprovalRecord) {
    this.#s.approvals[a.taskId] = structuredClone(a);
    this.#dirty();
  }
  async deleteApproval(taskId: TaskId) {
    delete this.#s.approvals[taskId];
    this.#dirty();
  }
  async transaction(origin: ServerName, txnId: string) {
    return copy(this.#s.transactions[`${origin} ${txnId}`]);
  }
  async putTransaction(origin: ServerName, txnId: string, result: TransactionResult) {
    this.#s.transactions[`${origin} ${txnId}`] = structuredClone(result);
    this.#dirty();
  }
}
