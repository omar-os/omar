//! `/v1/admin/*`: a small, versioned, read-only API for whoever runs this
//! daemon, e.g. to watch several self-hosted daemons or back up their chats.
//!
//! Every route needs this Unix user's credential (the local token or a
//! sign-in), even while root has no password, and is refused on the public
//! view port. Chat export also stays off the public HTTPS listener: only
//! loopback and the Unix socket. Every response says `"api": ADMIN_API`.

use std::collections::BTreeMap;
use std::net::TcpStream;

use anyhow::Result;
use serde_json::{json, Value};

use super::{stored_runs, write_json, Access, Listener, RunRecord, RunStatus, Workspaces};
use crate::chat_history::Conversation;
use crate::tmux::TmuxClient;

/// Bumped only when a field changes meaning or goes away; new fields may
/// appear within a version.
pub(super) const ADMIN_API: u32 = 1;
const PREFIX: &str = "/v1/admin";
/// The commit this binary was built from (`build.rs`); "unknown" outside git.
const BUILD_COMMIT: &str = env!("OMAR_BUILD_COMMIT");

/// Whether `route` (no query) is an admin route.
pub(super) fn is_admin(route: &str) -> bool {
    route == PREFIX || route.starts_with("/v1/admin/")
}

/// Answer one admin request (`path` with its query). `credentialed`: it
/// carried the local token or a live sign-in.
pub(super) fn handle(
    stream: &mut TcpStream,
    workspaces: &Workspaces,
    access: Access,
    listener: Listener,
    method: &str,
    path: &str,
    credentialed: bool,
) -> Result<()> {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let (status, body) = answer(
        workspaces,
        access,
        listener,
        method,
        route,
        query,
        credentialed,
    );
    // No CORS: this is for tools, not pages.
    write_json(stream, status, &body, None)
}

fn answer(
    workspaces: &Workspaces,
    access: Access,
    listener: Listener,
    method: &str,
    route: &str,
    query: &str,
    credentialed: bool,
) -> (u16, Value) {
    let error = |status: u16, message: &str| (status, json!({"api": ADMIN_API, "error": message}));
    if access == Access::View {
        return error(403, "the admin API is not served on the view port");
    }
    if !credentialed {
        return error(401, "sign in or send the local token");
    }
    if method != "GET" {
        return error(405, "the admin API is read-only");
    }
    let rest = &route[PREFIX.len()..];
    if rest == "/status" {
        return (200, status(workspaces));
    }
    if rest == "/activity" {
        let (status, mut body) = activity(workspaces, query);
        body["api"] = ADMIN_API.into();
        return (status, body);
    }
    if rest == "/usage" {
        let (status, mut body) = usage(workspaces, query);
        body["api"] = ADMIN_API.into();
        return (status, body);
    }
    let chats = rest
        .strip_prefix("/chats")
        .filter(|rest| rest.is_empty() || rest.starts_with('/'));
    let Some(chats) = chats else {
        return error(404, "not found");
    };
    if listener == Listener::Https {
        return error(
            403,
            "chat export is served on loopback and the Unix socket only",
        );
    }
    let history = workspaces.history.lock().expect("history poisoned");
    let shown = |chat: &&Conversation| !history.is_deleted(&chat.id);
    match chats.strip_prefix('/') {
        None => {
            let list: Vec<Value> = history
                .conversations
                .iter()
                .filter(shown)
                .map(|chat| chat_metadata(chat, history.is_removed(&chat.id)))
                .collect();
            (200, json!({"api": ADMIN_API, "chats": list}))
        }
        Some(id) => match history
            .conversations
            .iter()
            .filter(shown)
            .find(|chat| chat.id == id)
        {
            Some(chat) => {
                let mut value = chat_metadata(chat, history.is_removed(&chat.id));
                value["messages"] = json!(chat.messages);
                (200, json!({"api": ADMIN_API, "chat": value}))
            }
            None => error(404, "unknown chat"),
        },
    }
}

/// Token usage and cost (`crate::usage`), in total and per each grouping
/// `group_by` names (comma-separated; by default credential, conversation,
/// run and day), from `since` (unix seconds or `YYYY-MM-DD`) on. Credential
/// labels only, never a key.
pub(super) fn usage(workspaces: &Workspaces, query: &str) -> (u16, Value) {
    let since = match super::query_value(query, "since") {
        None => 0,
        Some(raw) => match crate::usage::parse_since(&raw) {
            Some(since) => since,
            None => {
                return (
                    400,
                    json!({"error": "since is unix seconds or a YYYY-MM-DD day"}),
                )
            }
        },
    };
    let requested = super::query_value(query, "group_by")
        .unwrap_or_else(|| "credential,conversation,run,day".into());
    let mut groups = Vec::new();
    for group in requested
        .split(',')
        .map(str::trim)
        .filter(|g| !g.is_empty())
    {
        match crate::usage::GROUPS.iter().find(|known| **known == group) {
            Some(known) => groups.push(*known),
            None => {
                return (
                    400,
                    json!({"error": format!(
                        "unknown group_by '{group}'; one or more of {}",
                        crate::usage::GROUPS.join(", ")
                    )}),
                )
            }
        }
    }
    let omar_dir = &workspaces.settings.omar_dir;
    let _ = crate::usage::compact(omar_dir, crate::backend::spool::now_secs());
    let records = crate::usage::load(omar_dir, since);
    let chats: BTreeMap<crate::ea::EaId, (String, String)> = {
        let history = workspaces.history.lock().expect("history poisoned");
        history
            .conversations
            .iter()
            // A deleted chat's usage still counts, but not under its title.
            .filter(|chat| !history.is_deleted(&chat.id))
            .filter_map(|chat| Some((chat.ea_id?, (chat.id.clone(), chat.title.clone()))))
            .collect()
    };
    let provided = std::env::var(crate::provided::VAR).ok();
    let mut body = crate::usage::summary(
        &records,
        &groups,
        &|ea| chats.get(&ea).cloned(),
        provided.as_deref(),
    );
    body["since"] = since.into();
    (200, body)
}

/// How the user uses OMAR (`crate::activity`, where each metric is
/// defined), per `group_by` period (`day`, the default, or `week`), from
/// `since` (unix seconds or `YYYY-MM-DD`) on. Aggregates only.
fn activity(workspaces: &Workspaces, query: &str) -> (u16, Value) {
    let since = match super::query_value(query, "since") {
        None => 0,
        Some(raw) => match crate::usage::parse_since(&raw) {
            Some(since) => since,
            None => {
                return (
                    400,
                    json!({"error": "since is unix seconds or a YYYY-MM-DD day"}),
                )
            }
        },
    };
    let requested = super::query_value(query, "group_by").unwrap_or_else(|| "day".into());
    let Some(period) = crate::activity::Period::parse(&requested) else {
        return (
            400,
            json!({"error": format!(
                "unknown group_by '{requested}'; one of {}",
                crate::activity::Period::NAMES.join(", ")
            )}),
        );
    };
    let omar_dir = &workspaces.settings.omar_dir;
    let ea_dirs: Vec<std::path::PathBuf> = std::fs::read_dir(omar_dir.join("ea"))
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    let subdirs = |dir: std::path::PathBuf| -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default()
    };
    // Every run on disk, then the live ones, whose records are newer.
    let mut runs: BTreeMap<String, RunRecord> = BTreeMap::new();
    for run_dir in ea_dirs.iter().flat_map(|ea| subdirs(ea.join("serve"))) {
        if let Some(run) = std::fs::read(run_dir.join("run.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<RunRecord>(&bytes).ok())
        {
            runs.insert(run.run_id.clone(), run);
        }
    }
    for context in workspaces
        .contexts
        .lock()
        .expect("workspaces poisoned")
        .values()
    {
        for run in context.runs.lock().expect("runs poisoned").values() {
            runs.insert(run.run_id.clone(), run.clone());
        }
    }
    let workflows = ea_dirs
        .iter()
        .flat_map(|ea| subdirs(ea.join("topologies")))
        .filter_map(|dir| crate::deploy::DeploymentRecord::load(&dir).ok().flatten())
        .map(|deployment| deployment.sandbox_template.is_some())
        .collect();
    let own_keys = workspaces
        .login
        .vault()
        .names()
        .unwrap_or_default()
        .iter()
        .filter_map(|name| name.strip_prefix("backends/").map(str::to_owned))
        .collect();
    let sources = crate::activity::Sources {
        chats: workspaces
            .history
            .lock()
            .expect("history poisoned")
            .conversations
            .clone(),
        runs: runs.into_values().collect(),
        usage: crate::usage::load(omar_dir, since),
        workflows,
        credentials: crate::credential::choices(),
        own_keys,
    };
    (200, crate::activity::summary(&sources, since, period))
}

/// A chat without its messages.
fn chat_metadata(chat: &Conversation, archived: bool) -> Value {
    json!({
        "id": chat.id,
        "title": chat.title,
        "created_at": chat.created_at,
        "updated_at": chat.updated_at,
        "message_count": chat.messages.len(),
        "workflow_name": chat.workspace.name,
        "archived": archived,
    })
}

/// Health and counts only: no secrets, vault values or chat content.
fn status(workspaces: &Workspaces) -> Value {
    let vault = workspaces.login.vault();
    let (running, paused) = workflows(workspaces);
    let agents = TmuxClient::new(&workspaces.settings.session_prefix)
        .list_sessions()
        .map_or(0, |sessions| sessions.len());
    json!({
        "api": ADMIN_API,
        "omar": {"version": env!("CARGO_PKG_VERSION"), "commit": BUILD_COMMIT},
        "uptime_seconds": workspaces.started.elapsed().as_secs(),
        "vault": {"password": vault.has_password(), "unlocked": vault.is_unlocked()},
        "workflows": {
            "running": {"count": running.len(), "names": running},
            "paused": {"count": paused.len(), "names": paused},
        },
        "agents": {"live": agents},
        "managed": workspaces.managed().from_file,
    })
}

/// Team names of the running and the paused runs, sorted. Runs come from the
/// chats this daemon has open, then any paused run on disk none of them holds.
fn workflows(workspaces: &Workspaces) -> (Vec<String>, Vec<String>) {
    let mut runs: BTreeMap<String, (String, RunStatus)> = BTreeMap::new();
    for context in workspaces
        .contexts
        .lock()
        .expect("workspaces poisoned")
        .values()
    {
        for run in context.runs.lock().expect("runs poisoned").values() {
            runs.insert(run.run_id.clone(), (run.team.clone(), run.status));
        }
    }
    for value in stored_runs(&workspaces.settings.omar_dir) {
        if let Ok(run) = serde_json::from_value::<super::RunRecord>(value) {
            if run.status == RunStatus::Paused {
                runs.entry(run.run_id).or_insert((run.team, run.status));
            }
        }
    }
    let mut running = Vec::new();
    let mut paused = Vec::new();
    for (team, status) in runs.into_values() {
        if status.is_active() {
            running.push(team);
        } else if status == RunStatus::Paused {
            paused.push(team);
        }
    }
    running.sort();
    paused.sort();
    (running, paused)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};

    use super::super::{Config, RunRecord, Serve};
    use super::*;
    use crate::serve::ChatRole;

    /// A scratch OMAR home under `target/`, removed on drop.
    fn scratch() -> tempfile::TempDir {
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&target).unwrap();
        tempfile::Builder::new()
            .prefix("admin-")
            .tempdir_in(target)
            .unwrap()
    }

    fn server(home: &Path) -> Serve {
        Serve::start("127.0.0.1:0".parse().unwrap(), &Config::default(), home, 0).unwrap()
    }

    fn send(
        mut stream: impl Read + Write,
        path: &str,
        method: &str,
        headers: &str,
    ) -> (u16, Value) {
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: omar.example.com\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut response = String::new();
        // A TLS peer may close without close_notify: keep what was read.
        let _ = stream.read_to_string(&mut response);
        let status = response.split_whitespace().nth(1).unwrap().parse().unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(!head.contains("Access-Control-Allow-Origin"), "{head}");
        (status, serde_json::from_str(body).unwrap())
    }

    fn get(address: SocketAddr, path: &str, headers: &str) -> (u16, Value) {
        send(TcpStream::connect(address).unwrap(), path, "GET", headers)
    }

    fn bearer(server: &Serve) -> String {
        let token = crate::login::local_token(&server.workspaces.settings.omar_dir).unwrap();
        format!("Authorization: Bearer {}\r\n", token.as_str())
    }

    fn run(team: &str, status: RunStatus) -> RunRecord {
        RunRecord {
            run_id: format!("{team}-{status:?}"),
            team: team.to_string(),
            status,
            diagram_address: None,
            started_at: 0,
            activity_at: 0,
            finished_at: None,
            error: None,
            present: Vec::new(),
            outputs: BTreeMap::new(),
            state: BTreeMap::new(),
            mutation: None,
        }
    }

    const ROUTES: [&str; 5] = [
        "/v1/admin/status",
        "/v1/admin/activity",
        "/v1/admin/chats",
        "/v1/admin/chats/any",
        "/v1/admin/usage",
    ];

    #[test]
    fn every_admin_route_needs_a_credential_even_without_a_password() {
        let home = scratch();
        let server = server(home.path());
        // The rest of the API is open on loopback until root has a password.
        assert!(!server.workspaces.login.required());
        for route in ROUTES {
            for headers in [
                "",
                "Authorization: Bearer forged\r\n",
                "Cookie: omar_login_1=x\r\n",
            ] {
                let (status, body) = get(server.address(), route, headers);
                assert_eq!(status, 401, "{route} {headers}");
                assert_eq!(body["api"], ADMIN_API);
            }
        }
        for method in ["POST", "DELETE"] {
            let stream = TcpStream::connect(server.address()).unwrap();
            let (status, body) = send(stream, "/v1/admin/chats", method, "");
            assert_eq!((status, &body["api"]), (401, &json!(1)), "{method}");
        }
        // Once root has one, still 401, still versioned.
        server.vault().create("pw").unwrap();
        let (status, body) = get(server.address(), "/v1/admin/status", "");
        assert_eq!((status, &body["api"]), (401, &json!(ADMIN_API)));
        let (status, _) = get(server.address(), "/v1/admin/status", &bearer(&server));
        assert_eq!(status, 200);
    }

    #[test]
    fn usage_totals_per_chat_run_credential_and_day_by_name_only() {
        let home = scratch();
        let server = server(home.path());
        let omar_dir = &server.workspaces.settings.omar_dir;
        let ea = server.context.ea_id;
        let record =
            |agent: &str, run: Option<&str>, credential: &str, at: u64| crate::usage::Record {
                at,
                turns: 1,
                backend: "claude".into(),
                model: Some("claude-opus-5-5".into()),
                input_tokens: 1000,
                output_tokens: 100,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                cost_usd: Some(0.5),
                estimated_usd: None,
                credential: credential.into(),
                provided: false,
                agent: agent.into(),
                ea_id: ea,
                run_id: run.map(str::to_owned),
                team: run.map(|_| "Review".to_owned()),
                instance: None,
            };
        let today = crate::backend::spool::now_secs();
        for record in [
            record("ea", None, crate::usage::LOGIN, today),
            record("worker", None, "ANTHROPIC_API_KEY", today),
            record("coder", Some("run-1"), "vault:backends/claude", today),
            record("old", None, "ANTHROPIC_API_KEY", 86_400),
        ] {
            crate::usage::append(omar_dir, &record).unwrap();
        }
        let token = bearer(&server);
        let since = crate::usage::day(today);
        let (status, body) = get(
            server.address(),
            &format!("/v1/admin/usage?since={since}"),
            &token,
        );
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["api"], ADMIN_API);
        assert_eq!(body["total"]["turns"], 3);
        assert_eq!(body["total"]["cost_usd"], 1.5);
        let chats = body["groups"]["conversation"].as_array().unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(
            chats[0]["conversation_id"],
            json!(server.context.conversation_id)
        );
        assert_eq!(chats[0]["turns"], 3);
        let runs = body["groups"]["run"].as_array().unwrap();
        assert_eq!(
            (runs.len(), &runs[0]["run_id"], &runs[0]["turns"]),
            (1, &json!("run-1"), &json!(1))
        );
        let credentials: Vec<&str> = body["groups"]["credential"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["credential"].as_str().unwrap())
            .collect();
        assert_eq!(credentials.len(), 3, "{credentials:?}");
        assert_eq!(body["groups"]["day"].as_array().unwrap().len(), 1);
        // One grouping on request; an unknown one or a bad day refused.
        let (_, only) = get(server.address(), "/v1/admin/usage?group_by=day", &token);
        assert_eq!(only["groups"]["day"].as_array().unwrap().len(), 2);
        assert!(only["groups"].get("credential").is_none());
        let (status, _) = get(server.address(), "/v1/admin/usage?group_by=key", &token);
        assert_eq!(status, 400);
        let (status, _) = get(server.address(), "/v1/admin/usage?since=yesterday", &token);
        assert_eq!(status, 400);
        // A turn in progress is in it too, for its agent.
        let mut running = crate::usage::Running::start(omar_dir).unwrap();
        running
            .update(&record("worker", None, "ANTHROPIC_API_KEY", today))
            .unwrap();
        let (_, live) = get(
            server.address(),
            "/v1/admin/usage?group_by=agent,conversation",
            &token,
        );
        let worker = |body: &Value| {
            let agents = body["groups"]["agent"].as_array().unwrap();
            assert_eq!(agents.len(), 3, "{agents:?}");
            agents.iter().find(|row| row["agent"] == "worker").unwrap()["turns"].clone()
        };
        assert_eq!(worker(&live), 2);
        assert_eq!(live["groups"]["conversation"][0]["turns"], 5);
        running
            .finish(
                omar_dir,
                &record("worker", None, "ANTHROPIC_API_KEY", 86_400),
            )
            .unwrap();
        let (_, ended) = get(server.address(), "/v1/admin/usage?group_by=agent", &token);
        assert_eq!(
            (worker(&ended), &ended["total"]["turns"]),
            (json!(2), &json!(5))
        );
        // Mission Control's own route answers the same, and only on the
        // full port.
        let (status, ui) = get(server.address(), "/v1/usage", "");
        assert_eq!((status, &ui["total"]["turns"]), (200, &json!(5)));
        let view = server.start_viewer("127.0.0.1:0".parse().unwrap()).unwrap();
        assert_ne!(get(view, "/v1/usage", "").0, 200);
        // A deleted chat's usage still counts, under no chat.
        {
            let mut history = server.workspaces.history.lock().unwrap();
            let id = server.context.conversation_id.clone();
            history.set_removed(&id, true).unwrap();
            history.delete_archived(&id).unwrap();
        }
        let (_, deleted) = get(server.address(), "/v1/admin/usage", &token);
        let chats = &deleted["groups"]["conversation"];
        assert_eq!(chats[0]["conversation_id"], Value::Null, "{chats}");
        assert_eq!(deleted["total"]["turns"], 5);
    }

    #[test]
    fn activity_is_derived_from_stored_chats_runs_and_files_without_content() {
        let home = scratch();
        let server = server(home.path());
        let omar_dir = server.workspaces.settings.omar_dir.clone();
        let ea_dir = crate::ea::ea_state_dir(server.context.ea_id, &omar_dir);
        let content = "admin-activity-chat-content-77a1";
        server
            .context
            .publish(
                ChatRole::Operator,
                format!("{content}\n\n[Attached image: /home/a.png]"),
                false,
                None,
            )
            .unwrap();
        server.vault().create("activity-password").unwrap();
        server.vault().set("backends/claude", b"sk-test").unwrap();
        let now = crate::backend::spool::now_secs();
        // An ended run on disk, and a live one whose stale record on disk
        // the daemon's newer one replaces.
        let mut ended = run("Old", RunStatus::Completed);
        (ended.started_at, ended.finished_at) = (now - 120, Some(now - 60));
        let mut live = run("Live", RunStatus::Running);
        live.started_at = now;
        let mut stale = live.clone();
        (stale.status, stale.finished_at) = (RunStatus::Failed, Some(now));
        for record in [&ended, &stale] {
            let dir = ea_dir.join("serve").join(&record.run_id);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("run.json"), serde_json::to_vec(record).unwrap()).unwrap();
        }
        server
            .context
            .runs
            .lock()
            .unwrap()
            .insert(live.run_id.clone(), live);

        let token = bearer(&server);
        let (status, body) = get(server.address(), "/v1/admin/activity?group_by=week", &token);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["api"], ADMIN_API);
        assert_eq!(body["group_by"], "week");
        let total = &body["total"];
        assert_eq!(total["messages_sent"], 1, "{body}");
        assert!(total["chats_created"].as_u64().unwrap() >= 1);
        assert_eq!(
            (
                &total["runs_started"],
                &total["runs_completed"],
                &total["runs_failed"],
                &total["median_run_seconds"],
                &total["files_attached"],
            ),
            (&json!(2), &json!(1), &json!(0), &json!(60), &json!(1))
        );
        assert_eq!(total["sessions"], 1);
        assert_eq!(body["current"]["backends_with_own_key"], json!(["claude"]));
        assert!(!body.to_string().contains(content), "{body}");
        assert!(!body.to_string().contains("sk-test"), "{body}");
        // The message carries the time it was sent, which places it.
        let history = server.workspaces.history.lock().unwrap();
        let sent = history
            .conversation(&server.context.conversation_id)
            .messages
            .last()
            .unwrap()
            .at
            .unwrap();
        drop(history);
        assert!(sent / 1000 >= now - 5 && sent / 1000 <= now + 5, "{sent}");
        let (_, later) = get(
            server.address(),
            &format!("/v1/admin/activity?since={}", now + 3600),
            &token,
        );
        assert_eq!(later["total"]["messages_sent"], 0, "{later}");
        for refused in ["group_by=month", "since=yesterday"] {
            let (status, body) = get(
                server.address(),
                &format!("/v1/admin/activity?{refused}"),
                &token,
            );
            assert_eq!((status, &body["api"]), (400, &json!(ADMIN_API)), "{body}");
        }
    }

    #[test]
    fn the_view_port_refuses_the_admin_api_even_with_the_local_token() {
        let home = scratch();
        let server = server(home.path());
        let view = server.start_viewer("127.0.0.1:0".parse().unwrap()).unwrap();
        for route in ROUTES {
            let (status, body) = get(view, route, &bearer(&server));
            assert_eq!(status, 403, "{route}");
            assert_eq!(body["api"], ADMIN_API);
        }
    }

    #[test]
    fn status_reports_health_and_counts_but_no_secret_or_chat() {
        let home = scratch();
        let server = server(home.path());
        let password = "admin-test-password-7f3a";
        let secret = "admin-test-secret-value-91c2";
        let chat = "admin-test-chat-content-5e8d";
        server.vault().create(password).unwrap();
        server
            .vault()
            .set("EXAMPLE_API_KEY", secret.as_bytes())
            .unwrap();
        server
            .context
            .publish(ChatRole::Operator, chat.into(), false, None)
            .unwrap();
        {
            let mut runs = server.context.runs.lock().unwrap();
            for record in [
                run("Beta", RunStatus::Running),
                run("Alpha", RunStatus::Starting),
                run("Gamma", RunStatus::Paused),
                run("Done", RunStatus::Completed),
            ] {
                runs.insert(record.run_id.clone(), record);
            }
        }
        let token = bearer(&server);
        let (status, body) = get(server.address(), "/v1/admin/status?x=1", &token);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["api"], 1);
        assert_eq!(body["omar"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(!body["omar"]["commit"].as_str().unwrap().is_empty());
        assert!(body["uptime_seconds"].is_u64());
        assert_eq!(body["vault"], json!({"password": true, "unlocked": true}));
        assert_eq!(
            body["workflows"],
            json!({
                "running": {"count": 2, "names": ["Alpha", "Beta"]},
                "paused": {"count": 1, "names": ["Gamma"]},
            })
        );
        assert!(body["agents"]["live"].is_u64());
        assert_eq!(body["managed"], false);
        let text = body.to_string();
        let local = crate::login::local_token(home.path()).unwrap();
        for leaked in [password, secret, "EXAMPLE_API_KEY", chat, local.as_str()] {
            assert!(!text.contains(leaked), "status leaks {leaked}: {text}");
        }

        server.manage(crate::managed::Managed {
            from_file: true,
            ..Default::default()
        });
        let (_, body) = get(server.address(), "/v1/admin/status", &token);
        assert_eq!(body["managed"], true);
    }

    #[test]
    fn chats_export_metadata_then_messages_read_only() {
        let home = scratch();
        let server = server(home.path());
        server
            .context
            .publish(ChatRole::Operator, "hello admin".into(), false, None)
            .unwrap();
        let id = server.context.conversation_id.clone();
        let token = bearer(&server);
        let (status, body) = get(server.address(), "/v1/admin/chats", &token);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["api"], 1);
        let listed = &body["chats"][0];
        assert_eq!(listed["id"], id);
        assert_eq!(listed["message_count"], 1);
        assert_eq!(listed["archived"], false);
        for key in ["title", "created_at", "updated_at", "workflow_name"] {
            assert!(listed.get(key).is_some(), "{key}: {listed}");
        }
        assert!(listed.get("messages").is_none());

        let (status, body) = get(server.address(), &format!("/v1/admin/chats/{id}"), &token);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["api"], 1);
        assert_eq!(body["chat"]["id"], id);
        assert_eq!(body["chat"]["messages"][0]["text"], "hello admin");
        assert_eq!(body["chat"]["messages"][0]["role"], "operator");

        let (status, body) = get(server.address(), "/v1/admin/chats/nope", &token);
        assert_eq!((status, &body["api"]), (404, &json!(1)));
        let (status, body) = get(server.address(), "/v1/admin/nope", &token);
        assert_eq!((status, &body["api"]), (404, &json!(1)));
        for method in ["POST", "DELETE"] {
            let stream = TcpStream::connect(server.address()).unwrap();
            let (status, body) = send(stream, "/v1/admin/chats", method, &token);
            assert_eq!((status, &body["api"]), (405, &json!(1)), "{method}");
        }
    }

    #[test]
    fn chats_are_served_on_the_unix_socket_to_a_signed_in_user() {
        use std::os::unix::fs::PermissionsExt;
        let home = scratch();
        let server = server(home.path());
        let dir: PathBuf = home.path().join("s");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.join("mc.sock");
        let _socket = server.serve_unix(&path, None).unwrap();
        let unix = |route: &str, headers: &str| {
            send(
                std::os::unix::net::UnixStream::connect(&path).unwrap(),
                route,
                "GET",
                headers,
            )
        };
        assert_eq!(unix("/v1/admin/chats", "").0, 401);
        assert_eq!(unix("/v1/admin/chats", &bearer(&server)).0, 200);

        // A browser's sign-in is this user, too.
        server.vault().create("pw").unwrap();
        let token = match server
            .workspaces
            .login
            .sign_in(crate::login::user(), "pw")
            .unwrap()
        {
            crate::login::SignIn::Token(token) => token,
            _ => panic!("not signed in"),
        };
        let cookie = format!(
            "Cookie: omar_login_{}={}\r\n",
            server.address().port(),
            token.as_str()
        );
        let (status, body) = unix("/v1/admin/chats", &cookie);
        assert_eq!(status, 200, "{body}");
        assert_eq!(unix("/v1/admin/status", &cookie).0, 200);
    }

    #[test]
    fn the_public_https_listener_serves_status_but_not_chats() {
        let home = scratch();
        let server = server(home.path());
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["omar.example.com".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let tls_dir = home.path().join("tls");
        std::fs::create_dir(&tls_dir).unwrap();
        std::fs::write(tls_dir.join("cert.pem"), cert.pem()).unwrap();
        std::fs::write(tls_dir.join("key.pem"), key.serialize_pem()).unwrap();
        let https = server
            .serve_https(
                "127.0.0.1:0".parse().unwrap(),
                crate::tls::Source::SelfSigned {
                    host: "omar.example.com".into(),
                    dir: tls_dir,
                },
            )
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let config = std::sync::Arc::new(
            rustls::ClientConfig::builder_with_provider(crate::tls::provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let token = bearer(&server);
        let tls_get = |route: &str, headers: &str| {
            let connection = rustls::ClientConnection::new(
                config.clone(),
                "omar.example.com".try_into().unwrap(),
            )
            .unwrap();
            let tls = rustls::StreamOwned::new(connection, TcpStream::connect(https).unwrap());
            send(tls, route, "GET", headers)
        };
        let id = server.context.conversation_id.clone();
        let chat = format!("/v1/admin/chats/{id}");
        for route in ["/v1/admin/status", "/v1/admin/chats", chat.as_str()] {
            let (status, body) = tls_get(route, "");
            assert_eq!((status, &body["api"]), (401, &json!(1)), "{route}");
        }
        let (status, body) = tls_get("/v1/admin/status", &token);
        assert_eq!((status, &body["api"]), (200, &json!(1)), "{body}");
        for route in ["/v1/admin/chats", chat.as_str()] {
            let (status, body) = tls_get(route, &token);
            assert_eq!((status, &body["api"]), (403, &json!(1)), "{route}: {body}");
            assert!(body.get("chats").is_none() && body.get("chat").is_none());
        }
        // The same chat is there on loopback: HTTPS is what refuses it.
        assert_eq!(get(server.address(), &chat, &token).0, 200);
    }

    /// Kills tmux sessions on drop, so a failing test leaves none behind.
    struct Sessions(Vec<String>);
    impl Drop for Sessions {
        fn drop(&mut self) {
            let client = TmuxClient::new("");
            for name in &self.0 {
                let _ = client.kill_session(name);
            }
        }
    }

    #[test]
    fn status_counts_the_live_agents_under_this_daemons_prefix_only() {
        let home = scratch();
        let prefix = format!("admin-live-{}-", uuid::Uuid::new_v4().simple());
        let mut config = Config::default();
        config.dashboard.session_prefix = prefix.clone();
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, home.path(), 0).unwrap();
        let sessions = Sessions(vec![
            format!("{prefix}one"),
            format!("{prefix}two"),
            format!("other-{}", uuid::Uuid::new_v4().simple()),
        ]);
        let client = TmuxClient::new("");
        for name in &sessions.0 {
            client.new_session(name, "sleep 300", None).unwrap();
        }
        let (status, body) = get(server.address(), "/v1/admin/status", &bearer(&server));
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["agents"]["live"], 2, "{body}");
        drop(sessions);
        let (_, body) = get(server.address(), "/v1/admin/status", &bearer(&server));
        assert_eq!(body["agents"]["live"], 0, "{body}");
    }
}
