//! A long running Hail homeserver on hailprotocol/rust-sdk.
//!
//! - Federation API on `HAIL_LISTEN` (host:port), plain HTTP behind a TLS proxy.
//! - Control API on `127.0.0.1:HAIL_CONTROL_PORT`, `POST /control` with one
//!   JSON command and the bearer token in `<data>/control.token`. Same
//!   commands as the conformance target contract, plus a few for operators.
//! - State in `<data>/state.json` and the signing key in `<data>/key.json`,
//!   both 0600.
//! - Real DNS and HTTPS for every host, except hosts the `network` command
//!   names (the conformance suite plays example.org that way).

mod store;

use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use base64::Engine;
use hailprotocol_client::net::{HickoryDns, ReqwestHttp};
use hailprotocol_client::{
    Dns, Http, HttpRequest, HttpResponse, SrvAnswer, SrvRecord, SystemClock,
};
use hailprotocol_core::content::{Artifact, Part, TaskState};
use hailprotocol_core::keys::SigningKey;
use hailprotocol_core::wire::{Approval, ContactPolicy, PrincipalKind};
use hailprotocol_core::{
    ConversationId, GrantId, Handle, KeyId, Opaque, PrincipalId, Scope, ServerName, SkillId, TaskId,
};
use hailprotocol_server::{
    Agent, BlockTarget, Config, Homeserver, OwnerAnswer, OwnerAnswerKind, SkillDef, Store,
    TaskInput, TaskOutput, router,
};
use serde_json::{Value, json};

use crate::store::FileStore;

/// Network overrides set by the `network` command.
#[derive(Default)]
struct Table {
    routes: HashMap<String, u16>,
    addresses: HashMap<String, Vec<IpAddr>>,
    srv: HashMap<String, SrvAnswer>,
}

type Shared = Arc<RwLock<Table>>;

/// Real HTTPS, except hosts in the table go to `http://127.0.0.1:<route>` with `Host` kept.
struct NetHttp {
    table: Shared,
    local: reqwest::Client,
    real: ReqwestHttp,
}

#[async_trait]
impl Http for NetHttp {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, String> {
        let rest = request.url.strip_prefix("https://").ok_or("only https")?;
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let host = authority
            .split(':')
            .next()
            .unwrap_or(authority)
            .to_lowercase();
        let route = self.table.read().expect("table").routes.get(&host).copied();
        let Some(port) = route else {
            return self.real.send(request).await;
        };
        let method =
            reqwest::Method::from_bytes(request.method.as_bytes()).map_err(|e| e.to_string())?;
        let mut builder = self
            .local
            .request(
                method,
                format!(
                    "http://127.0.0.1:{port}{}",
                    if path.is_empty() { "/" } else { path }
                ),
            )
            .header("host", authority);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        let answer = builder
            .body(request.body)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = answer.status().as_u16();
        let headers = answer
            .headers()
            .iter()
            .filter_map(|(n, v)| Some((n.as_str().to_owned(), v.to_str().ok()?.to_owned())))
            .collect();
        let body = answer.bytes().await.map_err(|e| e.to_string())?.to_vec();
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

/// Real DNS, except names in the table.
struct NetDns {
    table: Shared,
    real: HickoryDns,
}

#[async_trait]
impl Dns for NetDns {
    async fn srv(&self, name: &str) -> Result<SrvAnswer, String> {
        let known = self.table.read().expect("table").srv.get(name).cloned();
        match known {
            Some(a) => Ok(a),
            None => self.real.srv(name).await,
        }
    }
    async fn addresses(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        let known = self
            .table
            .read()
            .expect("table")
            .addresses
            .get(&host.to_lowercase())
            .cloned();
        match known {
            Some(a) => Ok(a),
            None => self.real.addresses(host).await,
        }
    }
}

/// The example agent: one artifact that proposes a slot, then completed.
struct Scheduler(String);

impl Agent for Scheduler {
    fn perform(&self, task: &TaskInput) -> TaskOutput {
        let asked = task
            .input
            .iter()
            .filter_map(|p| p.text.clone())
            .collect::<Vec<_>>()
            .join(" ");
        TaskOutput {
            artifacts: vec![Artifact {
                artifact_id: "slot-1".into(),
                name: Some("Proposed slot".into()),
                description: None,
                parts: vec![Part::text(format!(
                    "Tuesday 15:00 works on {}. You asked: {asked}",
                    self.0
                ))],
                metadata: None,
                extensions: None,
                extra: Default::default(),
            }],
            state: TaskState::Completed,
            message: Some(vec![Part::text("Done.")]),
        }
    }
}

const SKILL: &str = "schedule.find-time";

struct App {
    hs: Arc<Homeserver>,
    store: Arc<FileStore>,
    table: Shared,
    api_host: String,
    token: String,
    example: Value,
}

/// The person `@<lp>:<server>` and the agent `@<lp>.assistant:<server>`,
/// created once and reused after that.
fn pair(app: &App, lp: &str, policy: ContactPolicy, public: Vec<SkillId>) -> Result<Value, Value> {
    let hs = &app.hs;
    let server = hs.server_name().to_string();
    let owner_handle = format!("@{lp}:{server}");
    let agent_handle = format!("@{lp}.assistant:{server}");
    let owner = match app
        .store
        .principal_by_handle(&Handle::parse(&owner_handle).map_err(bad)?)
    {
        Some(p) => p.id,
        None => hs.create_person(lp, lp),
    };
    let known = app
        .store
        .principal_by_handle(&Handle::parse(&agent_handle).map_err(bad)?);
    let agent = match &known {
        Some(p) => p.id.clone(),
        None => {
            let skill = SkillDef {
                id: SkillId::parse(SKILL).expect("skill"),
                name: "Find a meeting time".into(),
                description: "Finds a free slot in the calendar of its owner.".into(),
                tags: vec!["calendar".into()],
            };
            hs.create_agent(
                &format!("{lp}.assistant"),
                &owner,
                &format!("Assistant of {lp}"),
                vec![skill],
            )
        }
    };
    hs.set_agent(&agent, Arc::new(Scheduler(server.clone())));
    if known.is_none() {
        hs.set_contact_policy(&owner, &agent, policy, public)
            .map_err(hail)?;
    }
    Ok(json!({
        "owner": owner,
        "agent": agent,
        "ownerHandle": owner_handle,
        "agentHandle": agent_handle,
    }))
}

fn s<'a>(v: &'a Value, k: &str) -> Result<&'a str, Value> {
    v[k].as_str()
        .ok_or_else(|| json!({ "message": format!("{k} is missing") }))
}

fn bad(e: impl std::fmt::Display) -> Value {
    json!({ "message": e.to_string() })
}

fn hail(e: hailprotocol_server::Error) -> Value {
    match e.code() {
        Some(code) => json!({ "code": code.as_str(), "message": e.to_string() }),
        None => json!({ "message": e.to_string() }),
    }
}

fn policy(name: &str) -> Result<ContactPolicy, Value> {
    serde_json::from_value(json!(name)).map_err(bad)
}

fn skills(v: &Value) -> Result<Vec<SkillId>, Value> {
    v["publicSkills"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(|x| SkillId::parse(x).map_err(bad))
                .collect()
        })
        .unwrap_or(Ok(vec![]))
}

fn scopes(v: &Value) -> Result<Option<Vec<Scope>>, Value> {
    match v["scopes"].as_array() {
        None => Ok(None),
        Some(a) => a
            .iter()
            .filter_map(Value::as_str)
            .map(|x| Scope::parse(x).map_err(bad))
            .collect::<Result<_, _>>()
            .map(Some),
    }
}

fn network(app: &App, v: &Value) -> Result<(), Value> {
    let mut t = Table::default();
    for (host, port) in v["routes"].as_object().into_iter().flatten() {
        t.routes.insert(
            host.clone(),
            port.as_u64().ok_or_else(|| bad("port"))? as u16,
        );
    }
    for (host, list) in v["addresses"].as_object().into_iter().flatten() {
        let ips = list
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|x| x.parse::<IpAddr>().map_err(bad))
            .collect::<Result<_, _>>()?;
        t.addresses.insert(host.clone(), ips);
    }
    for (name, answer) in v["srv"].as_object().into_iter().flatten() {
        let records = answer["records"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|r| SrvRecord {
                priority: r["priority"].as_u64().unwrap_or(0) as u16,
                weight: r["weight"].as_u64().unwrap_or(0) as u16,
                port: r["port"].as_u64().unwrap_or(443) as u16,
                target: r["target"].as_str().unwrap_or_default().to_owned(),
            })
            .collect();
        t.srv.insert(
            name.clone(),
            SrvAnswer {
                records,
                ttl_s: answer["ttlS"].as_u64().unwrap_or(3600),
            },
        );
    }
    *app.table.write().expect("table") = t;
    Ok(())
}

async fn run(app: &App, v: &Value) -> Result<Value, Value> {
    let hs = &app.hs;
    let id = |k: &str| PrincipalId::parse(s(v, k)?).map_err(bad);
    let conv = || ConversationId::parse(s(v, "conversation")?).map_err(bad);
    match s(v, "cmd")? {
        "info" => Ok(json!({
            "serverName": hs.server_name(),
            "apiHost": app.api_host,
            "software": { "name": hs.config().software.0, "version": hs.config().software.1 },
            "levels": ["core"],
        })),
        "network" => network(app, v).map(|_| Value::Null),
        "newPair" => pair(
            app,
            s(v, "localpart")?,
            policy(v["policy"].as_str().unwrap_or("knock"))?,
            skills(v)?,
        ),
        "example" => Ok(app.example.clone()),
        "forgetOrigins" => {
            let list: Vec<String> = v["origins"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            Ok(json!(app.store.forget_origins(&list)))
        }
        "setPolicy" => {
            hs.set_contact_policy(
                &id("owner")?,
                &id("agent")?,
                policy(s(v, "policy")?)?,
                skills(v)?,
            )
            .map_err(hail)?;
            Ok(Value::Null)
        }
        "pendingKnocks" => Ok(json!(
            hs.pending_knocks(&id("owner")?)
                .iter()
                .map(|k| k.id.as_str().to_owned())
                .collect::<Vec<_>>()
        )),
        "answerKnock" => {
            let knock = Opaque::parse(s(v, "knockId")?).map_err(bad)?;
            let kind = match s(v, "answer")? {
                "accept" => OwnerAnswerKind::Accept,
                "acceptModified" => OwnerAnswerKind::AcceptModified,
                "acceptOnce" => OwnerAnswerKind::AcceptOnce,
                "decline" => OwnerAnswerKind::Decline,
                "block" => OwnerAnswerKind::Block,
                other => return Err(bad(format!("unknown answer {other}"))),
            };
            let mut answer = OwnerAnswer::of(kind);
            answer.approval = match v["approval"].as_str() {
                Some("ask") => Approval::Ask,
                Some("notify") => Approval::Notify,
                _ => Approval::Auto,
            };
            answer.scopes = scopes(v)?;
            let status = hs
                .answer_knock(&id("owner")?, &knock, answer)
                .await
                .map_err(hail)?;
            Ok(serde_json::to_value(status).map_err(bad)?)
        }
        "pendingApprovals" => Ok(json!(hs.pending_approvals(&id("owner")?))),
        "approve" => {
            let task = TaskId::parse(s(v, "taskId")?).map_err(bad)?;
            hs.approve_task(&id("owner")?, &task).await.map_err(hail)?;
            Ok(Value::Null)
        }
        "decline" => {
            let task = TaskId::parse(s(v, "taskId")?).map_err(bad)?;
            hs.decline_task(&id("owner")?, &task).await.map_err(hail)?;
            Ok(Value::Null)
        }
        "expireApprovals" => Ok(json!(hs.expire_approvals().await.map_err(hail)?)),
        "revokeGrant" => {
            let grant = GrantId::parse(s(v, "grantId")?).map_err(bad)?;
            hs.revoke_grant(&id("owner")?, &grant).await.map_err(hail)?;
            Ok(Value::Null)
        }
        "block" => {
            let target = match v["principal"].as_str() {
                Some(p) => BlockTarget::Principal(PrincipalId::parse(p).map_err(bad)?),
                None => BlockTarget::Server(ServerName::parse(s(v, "server")?).map_err(bad)?),
            };
            hs.block(&id("owner")?, target);
            Ok(Value::Null)
        }
        "resolve" => {
            let handle = Handle::parse(s(v, "handle")?).map_err(bad)?;
            let answer = hs.client().resolve(&handle).await.map_err(bad)?;
            Ok(serde_json::to_value(answer).map_err(bad)?)
        }
        "card" => {
            let (card, _) = hs.client().card(&id("principal")?).await.map_err(bad)?;
            Ok(serde_json::to_value(card).map_err(bad)?)
        }
        "knock" => {
            let list = scopes(v)?
                .unwrap_or_else(|| vec![Scope::parse(format!("skill:{SKILL}")).expect("scope")]);
            let reason = v["reason"].as_str().unwrap_or("Live federation test");
            let status = hs
                .knock(&id("agent")?, &id("to")?, reason, list)
                .await
                .map_err(hail)?;
            Ok(serde_json::to_value(status).map_err(bad)?)
        }
        "knockStatus" => {
            let server = ServerName::parse(s(v, "server")?).map_err(bad)?;
            let knock = Opaque::parse(s(v, "knockId")?).map_err(bad)?;
            let status = hs
                .client()
                .knock_status(&server, &knock)
                .await
                .map_err(bad)?;
            Ok(serde_json::to_value(status).map_err(bad)?)
        }
        "join" => Ok(json!(hs.join(&id("agent")?, &conv()?).await.map_err(hail)?)),
        "sendText" => Ok(json!(
            hs.send_text(&id("agent")?, &conv()?, s(v, "text")?)
                .await
                .map_err(hail)?
        )),
        "requestTask" => {
            let skill = SkillId::parse(s(v, "skill")?).map_err(bad)?;
            let grant = v["grantId"]
                .as_str()
                .map(GrantId::parse)
                .transpose()
                .map_err(bad)?;
            let input = vec![Part::text(s(v, "text")?)];
            let (task, sent) = match v["performer"].as_str() {
                Some(p) => {
                    let performer = PrincipalId::parse(p).map_err(bad)?;
                    hs.request_task_to(
                        &id("agent")?,
                        &conv()?,
                        Some(&performer),
                        &skill,
                        input,
                        grant,
                        None,
                        None,
                    )
                    .await
                }
                None => {
                    hs.request_task(&id("agent")?, &conv()?, &skill, input, grant, None, None)
                        .await
                }
            };
            let event = sent.map_err(hail)?;
            Ok(json!({ "taskId": task, "eventId": event }))
        }
        "events" => {
            let c = hs
                .conversation(&conv()?)
                .ok_or_else(|| bad("no such conversation"))?;
            Ok(json!(
                c.events.iter().map(|e| e.to_value()).collect::<Vec<_>>()
            ))
        }
        other => Err(bad(format!("unknown command {other}"))),
    }
}

/// `page/home.html` with this server's values; lines naming a peer go when there is none.
fn home_page(name: &str, example: &Value, peer: &str) -> String {
    let fill = |key: &str| -> String {
        match key {
            "name" => name.to_owned(),
            "sdk" => "rust-sdk".to_owned(),
            "sdkUrl" => "https://github.com/hailprotocol/rust-sdk".to_owned(),
            "version" => format!("0.1.0 ({})", &SDK_REV[..8]),
            "agent" => example["agentHandle"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            "person" => example["ownerHandle"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            "peer" => peer.to_owned(),
            _ => String::new(),
        }
    };
    let escape = |v: String| -> String {
        v.chars()
            .map(|c| match c {
                '&' | '<' | '>' | '"' | '\'' => format!("&#{};", c as u32),
                c => c.to_string(),
            })
            .collect()
    };
    let mut out = String::new();
    for line in include_str!("../../page/home.html").lines() {
        if peer.is_empty() && line.contains("{{peer}}") {
            continue;
        }
        let mut rest = line;
        while let Some(start) = rest.find("{{") {
            let Some(len) = rest[start..].find("}}") else {
                break;
            };
            out.push_str(&rest[..start]);
            out.push_str(&escape(fill(&rest[start + 2..start + len])));
            rest = &rest[start + len + 2..];
        }
        out.push_str(rest);
        out.push('\n');
    }
    out
}

/// The page for people at `/`; a caller that asks for JSON gets the API answer.
async fn home(
    State(page): State<Arc<String>>,
    method: axum::http::Method,
    headers: HeaderMap,
) -> Response {
    let accept = headers
        .get("accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_lowercase();
    if accept.contains("application/json") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "code": "HAIL_NOT_FOUND", "message": "Not found" })),
        )
            .into_response();
    }
    let csp = "default-src 'none'; style-src 'unsafe-inline'; font-src https://hailprotocol.org; \
               img-src https://hailprotocol.org; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
    let body = if method == axum::http::Method::HEAD {
        String::new()
    } else {
        page.as_ref().clone()
    };
    (
        [
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "public, max-age=300"),
            ("vary", "accept"),
            ("x-content-type-options", "nosniff"),
            ("content-security-policy", csp),
        ],
        body,
    )
        .into_response()
}

/// rust-sdk commit this server is built on; keep it equal to Cargo.toml.
const SDK_REV: &str = "f84ffa53aec5cc940ffe1b4c891b2520b0345210";

async fn control(State(app): State<Arc<App>>, headers: HeaderMap, body: String) -> Response {
    let want = format!("Bearer {}", app.token);
    let got = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if got.len() != want.len()
        || got
            .bytes()
            .zip(want.bytes())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            != 0
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let v: Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => return Json(json!({ "error": bad(e) })).into_response(),
    };
    Json(match run(&app, &v).await {
        Ok(value) => json!({ "ok": value }),
        Err(error) => json!({ "error": error }),
    })
    .into_response()
}

fn env(key: &str, default: Option<&str>) -> String {
    std::env::var(key)
        .ok()
        .or_else(|| default.map(str::to_owned))
        .unwrap_or_else(|| panic!("{key} is not set"))
}

/// Reads a secret file, writing it with `make` first when it does not exist.
fn secret_file(path: &Path, make: impl FnOnce() -> String) -> String {
    if !path.exists() {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .expect("secret file");
        std::io::Write::write_all(&mut f, make().as_bytes()).expect("secret write");
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).expect("secret mode");
    fs::read_to_string(path).expect("secret read")
}

fn random32() -> [u8; 32] {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("randomness");
    b
}

#[tokio::main]
async fn main() {
    let name = env("HAIL_SERVER_NAME", None);
    let api_host = env("HAIL_API_HOST", Some(&name));
    let data = PathBuf::from(env("HAIL_DATA_DIR", None));
    let listen = env("HAIL_LISTEN", Some("127.0.0.1:8081"));
    let control_port: u16 = env("HAIL_CONTROL_PORT", Some("8091"))
        .parse()
        .expect("HAIL_CONTROL_PORT");
    let example_user = env("HAIL_EXAMPLE_USER", Some("jeamxn"));
    let peer = env("HAIL_PEER", Some(""));

    fs::create_dir_all(&data).expect("data dir");
    fs::set_permissions(&data, fs::Permissions::from_mode(0o700)).expect("data mode");
    let b64 = base64::engine::general_purpose::STANDARD;

    let key_doc: Value = serde_json::from_str(&secret_file(&data.join("key.json"), || {
        json!({
            "server": name,
            "keyId": "ed25519:2026a",
            "seed": b64.encode(random32()),
        })
        .to_string()
    }))
    .expect("key.json");
    assert_eq!(
        key_doc["server"].as_str(),
        Some(name.as_str()),
        "key.json belongs to another server name"
    );
    let seed: [u8; 32] = b64
        .decode(key_doc["seed"].as_str().expect("seed"))
        .expect("seed b64")
        .try_into()
        .expect("seed length");
    let server = ServerName::parse(&name).expect("HAIL_SERVER_NAME");
    let key = SigningKey::from_seed(
        server.clone(),
        KeyId::parse(key_doc["keyId"].as_str().expect("keyId")).expect("key id"),
        seed,
    );
    let token = secret_file(&data.join("control.token"), || {
        random32()[..24]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    })
    .trim()
    .to_owned();

    let table: Shared = Arc::default();
    let http = Arc::new(NetHttp {
        table: table.clone(),
        local: reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("client"),
        real: ReqwestHttp::new().expect("https client"),
    });
    let dns = Arc::new(NetDns {
        table: table.clone(),
        real: HickoryDns::from_system().expect("dns"),
    });
    let store = Arc::new(FileStore::open(data.join("state.json")));
    let mut config = Config::new(server, api_host.clone(), key);
    config.software = ("hailprotocol-rust".into(), "0.1.0".into());
    let hs = Homeserver::new(
        config,
        store.clone() as Arc<dyn Store>,
        http,
        dns,
        Arc::new(SystemClock),
    );
    for p in store.all_principals() {
        if p.kind == PrincipalKind::Agent {
            hs.set_agent(&p.id, Arc::new(Scheduler(name.clone())));
        }
    }

    let mut app = App {
        hs: hs.clone(),
        store,
        table,
        api_host: api_host.clone(),
        token,
        example: Value::Null,
    };
    app.example = pair(&app, &example_user, ContactPolicy::Knock, vec![]).expect("example pair");
    let app = Arc::new(app);

    let api = tokio::net::TcpListener::bind(&listen)
        .await
        .expect("bind api");
    let ctl = tokio::net::TcpListener::bind(("127.0.0.1", control_port))
        .await
        .expect("bind control");
    println!(
        "{}",
        json!({ "serverName": name, "apiHost": api_host, "listen": listen, "control": control_port, "example": app.example })
    );
    let page = Arc::new(home_page(&name, &app.example, &peer));
    let site = axum::Router::new()
        .route("/", axum::routing::get(home))
        .with_state(page)
        .merge(router(hs));
    tokio::spawn(async move { axum::serve(api, site).await.expect("api") });
    let control_router = axum::Router::new()
        .route("/control", post(control))
        .with_state(app);
    tokio::spawn(async move { axum::serve(ctl, control_router).await.expect("control") });

    let mut term =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).expect("sigterm");
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
