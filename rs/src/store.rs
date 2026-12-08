//! A `Store` kept in one JSON file: a `MemoryStore` for reads, and a mirror
//! of every record that is written to `<path>.tmp` and renamed over `<path>`
//! after each change. Small and slow on purpose; this server holds a handful
//! of principals.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Mutex;

use hailprotocol_core::content::TaskState;
use hailprotocol_core::event::Event;
use hailprotocol_core::wire::{
    ContactPolicy, Grant, Knock, KnockAnswer, KnockState, PrincipalKind,
};
use hailprotocol_core::{
    ConversationId, GrantId, Handle, Opaque, PrincipalId, Scope, ServerName, SkillId, TaskId,
};
use hailprotocol_server::store::{Conversation, GrantRecord, KnockRecord, TaskRecord};
use hailprotocol_server::{BlockTarget, MemoryStore, Principal, SkillDef, Store};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize, Deserialize, Clone)]
struct SkillFile {
    id: SkillId,
    name: String,
    description: String,
    tags: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
enum BlockFile {
    Principal(PrincipalId),
    Server(ServerName),
}

#[derive(Serialize, Deserialize, Clone)]
struct PrincipalFile {
    id: PrincipalId,
    handle: Handle,
    kind: PrincipalKind,
    owner: Option<PrincipalId>,
    name: String,
    contact_policy: ContactPolicy,
    public_skills: Vec<SkillId>,
    skills: Vec<SkillFile>,
    contacts: Vec<PrincipalId>,
    blocks: Vec<BlockFile>,
    contacted: Vec<ServerName>,
}

#[derive(Serialize, Deserialize, Clone)]
struct KnockFile {
    id: Opaque,
    origin: ServerName,
    knock: Knock,
    received_ts: u64,
    state: KnockState,
    answer: Option<KnockAnswer>,
    grant_id: Option<GrantId>,
    granted_scopes: Option<Vec<Scope>>,
    conversation: Option<ConversationId>,
    silently_declined: bool,
}

#[derive(Serialize, Deserialize, Clone)]
struct GrantFile {
    grant: Grant,
    once: bool,
    used: bool,
    task_times: Vec<u64>,
}

#[derive(Serialize, Deserialize, Clone)]
struct TaskFile {
    id: TaskId,
    requester: PrincipalId,
    performer: PrincipalId,
    skill: SkillId,
    grant_id: Option<GrantId>,
    state: TaskState,
    request: Event,
}

#[derive(Serialize, Deserialize, Clone)]
struct ConversationFile {
    id: ConversationId,
    events: Vec<Event>,
    tasks: Vec<TaskFile>,
}

#[derive(Serialize, Deserialize, Default)]
struct Snapshot {
    principals: BTreeMap<String, PrincipalFile>,
    knocks: BTreeMap<String, KnockFile>,
    grants: BTreeMap<String, GrantFile>,
    conversations: BTreeMap<String, ConversationFile>,
    /// Key is `<origin> <txnId>`.
    transactions: BTreeMap<String, Value>,
}

fn principal_out(p: &Principal) -> PrincipalFile {
    PrincipalFile {
        id: p.id.clone(),
        handle: p.handle.clone(),
        kind: p.kind,
        owner: p.owner.clone(),
        name: p.name.clone(),
        contact_policy: p.contact_policy,
        public_skills: p.public_skills.clone(),
        skills: p
            .skills
            .iter()
            .map(|s| SkillFile {
                id: s.id.clone(),
                name: s.name.clone(),
                description: s.description.clone(),
                tags: s.tags.clone(),
            })
            .collect(),
        contacts: p.contacts.clone(),
        blocks: p
            .blocks
            .iter()
            .map(|b| match b {
                BlockTarget::Principal(x) => BlockFile::Principal(x.clone()),
                BlockTarget::Server(x) => BlockFile::Server(x.clone()),
            })
            .collect(),
        contacted: p.contacted.clone(),
    }
}

fn principal_in(p: PrincipalFile) -> Principal {
    Principal {
        id: p.id,
        handle: p.handle,
        kind: p.kind,
        owner: p.owner,
        name: p.name,
        contact_policy: p.contact_policy,
        public_skills: p.public_skills,
        skills: p
            .skills
            .into_iter()
            .map(|s| SkillDef {
                id: s.id,
                name: s.name,
                description: s.description,
                tags: s.tags,
            })
            .collect(),
        contacts: p.contacts,
        blocks: p
            .blocks
            .into_iter()
            .map(|b| match b {
                BlockFile::Principal(x) => BlockTarget::Principal(x),
                BlockFile::Server(x) => BlockTarget::Server(x),
            })
            .collect(),
        contacted: p.contacted,
    }
}

fn knock_out(k: &KnockRecord) -> KnockFile {
    KnockFile {
        id: k.id.clone(),
        origin: k.origin.clone(),
        knock: k.knock.clone(),
        received_ts: k.received_ts,
        state: k.state,
        answer: k.answer,
        grant_id: k.grant_id.clone(),
        granted_scopes: k.granted_scopes.clone(),
        conversation: k.conversation.clone(),
        silently_declined: k.silently_declined,
    }
}

fn knock_in(k: KnockFile) -> KnockRecord {
    KnockRecord {
        id: k.id,
        origin: k.origin,
        knock: k.knock,
        received_ts: k.received_ts,
        state: k.state,
        answer: k.answer,
        grant_id: k.grant_id,
        granted_scopes: k.granted_scopes,
        conversation: k.conversation,
        silently_declined: k.silently_declined,
    }
}

fn conversation_out(c: &Conversation) -> ConversationFile {
    ConversationFile {
        id: c.id.clone(),
        events: c.events.clone(),
        tasks: c
            .tasks
            .values()
            .map(|t| TaskFile {
                id: t.id.clone(),
                requester: t.requester.clone(),
                performer: t.performer.clone(),
                skill: t.skill.clone(),
                grant_id: t.grant_id.clone(),
                state: t.state,
                request: t.request.clone(),
            })
            .collect(),
    }
}

fn conversation_in(c: ConversationFile) -> Conversation {
    let mut out = Conversation::new(c.id);
    out.events = c.events;
    for t in c.tasks {
        out.tasks.insert(
            t.id.clone(),
            TaskRecord {
                id: t.id,
                requester: t.requester,
                performer: t.performer,
                skill: t.skill,
                grant_id: t.grant_id,
                state: t.state,
                request: t.request,
            },
        );
    }
    out
}

/// The file backed store.
pub struct FileStore {
    path: PathBuf,
    mem: MemoryStore,
    snap: Mutex<Snapshot>,
}

impl FileStore {
    /// Opens `path`, or starts empty when it does not exist.
    pub fn open(path: PathBuf) -> Self {
        let snap: Snapshot = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).expect("state file"),
            Err(_) => Snapshot::default(),
        };
        let mem = MemoryStore::new();
        for p in snap.principals.values() {
            mem.put_principal(principal_in(p.clone()));
        }
        for k in snap.knocks.values() {
            mem.put_knock(knock_in(k.clone()));
        }
        for g in snap.grants.values() {
            mem.put_grant(GrantRecord {
                grant: g.grant.clone(),
                once: g.once,
                used: g.used,
                task_times: g.task_times.clone(),
            });
        }
        for c in snap.conversations.values() {
            mem.put_conversation(conversation_in(c.clone()));
        }
        for (key, answer) in &snap.transactions {
            if let Some((origin, txn)) = key.split_once(' ')
                && let Ok(origin) = ServerName::parse(origin)
            {
                mem.put_transaction(&origin, txn, answer.clone());
            }
        }
        Self {
            path,
            mem,
            snap: Mutex::new(snap),
        }
    }

    /// Every local principal, for wiring agent handlers after a restart.
    pub fn all_principals(&self) -> Vec<Principal> {
        let snap = self.snap.lock().expect("snapshot");
        snap.principals
            .values()
            .map(|p| principal_in(p.clone()))
            .collect()
    }

    /// Drops knocks and stored transaction answers of the given origins (see
    /// the `forgetOrigins` control command). The in memory copy keeps them
    /// until the next restart, so restart after calling this.
    pub fn forget_origins(&self, origins: &[String]) -> usize {
        let gone: Vec<String> = origins.iter().map(|o| o.to_lowercase()).collect();
        self.change(|s| {
            let before = s.knocks.len();
            s.knocks
                .retain(|_, k| !gone.contains(&k.origin.as_str().to_lowercase()));
            s.transactions.retain(|key, _| {
                !gone.contains(&key.split(' ').next().unwrap_or_default().to_lowercase())
            });
            before - s.knocks.len()
        })
    }

    fn change<T>(&self, f: impl FnOnce(&mut Snapshot) -> T) -> T {
        let mut snap = self.snap.lock().expect("snapshot");
        let out = f(&mut snap);
        let bytes = serde_json::to_vec(&*snap).expect("state json");
        let tmp = self.path.with_extension("json.tmp");
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .expect("state tmp");
        file.write_all(&bytes).expect("state write");
        file.sync_all().expect("state sync");
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600)).expect("state mode");
        fs::rename(&tmp, &self.path).expect("state rename");
        out
    }
}

impl Store for FileStore {
    fn principal(&self, id: &PrincipalId) -> Option<Principal> {
        self.mem.principal(id)
    }
    fn principal_by_handle(&self, handle: &Handle) -> Option<Principal> {
        self.mem.principal_by_handle(handle)
    }
    fn put_principal(&self, principal: Principal) {
        self.change(|s| {
            s.principals
                .insert(principal.id.to_string(), principal_out(&principal))
        });
        self.mem.put_principal(principal);
    }
    fn knock(&self, id: &Opaque) -> Option<KnockRecord> {
        self.mem.knock(id)
    }
    fn put_knock(&self, knock: KnockRecord) {
        self.change(|s| s.knocks.insert(knock.id.to_string(), knock_out(&knock)));
        self.mem.put_knock(knock);
    }
    fn knocks(&self) -> Vec<KnockRecord> {
        let snap = self.snap.lock().expect("snapshot");
        let live: HashMap<_, _> = self
            .mem
            .knocks()
            .into_iter()
            .map(|k| (k.id.to_string(), k))
            .collect();
        live.into_iter()
            .filter(|(id, _)| snap.knocks.contains_key(id))
            .map(|(_, k)| k)
            .collect()
    }
    fn grant(&self, id: &GrantId) -> Option<GrantRecord> {
        self.mem.grant(id)
    }
    fn put_grant(&self, grant: GrantRecord) {
        self.change(|s| {
            s.grants.insert(
                grant.grant.grant_id.to_string(),
                GrantFile {
                    grant: grant.grant.clone(),
                    once: grant.once,
                    used: grant.used,
                    task_times: grant.task_times.clone(),
                },
            )
        });
        self.mem.put_grant(grant);
    }
    fn grants_for_agent(&self, agent: &PrincipalId) -> Vec<GrantRecord> {
        self.mem.grants_for_agent(agent)
    }
    fn conversation(&self, id: &ConversationId) -> Option<Conversation> {
        self.mem.conversation(id)
    }
    fn put_conversation(&self, conversation: Conversation) {
        self.change(|s| {
            s.conversations
                .insert(conversation.id.to_string(), conversation_out(&conversation))
        });
        self.mem.put_conversation(conversation);
    }
    fn conversation_ids(&self) -> Vec<ConversationId> {
        self.mem.conversation_ids()
    }
    fn transaction(&self, origin: &ServerName, txn_id: &str) -> Option<Value> {
        let snap = self.snap.lock().expect("snapshot");
        snap.transactions
            .get(&format!("{origin} {txn_id}"))
            .cloned()
    }
    fn put_transaction(&self, origin: &ServerName, txn_id: &str, answer: Value) {
        self.change(|s| {
            s.transactions
                .insert(format!("{origin} {txn_id}"), answer.clone())
        });
        self.mem.put_transaction(origin, txn_id, answer);
    }
}
