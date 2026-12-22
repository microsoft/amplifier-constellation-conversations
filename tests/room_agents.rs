use agent_conversations::{
    config::{Agent, Config},
    server,
    state::AppState,
};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tempfile::TempDir;
use tower::ServiceExt;

struct Fixture {
    _home: TempDir,
    app: Router,
    token: String,
}

fn fixture() -> Fixture {
    let home = tempfile::tempdir().unwrap();
    Config {
        id: uuid::Uuid::new_v4().to_string(),
        label: "Room agents fixture".into(),
        owner: "owner".into(),
        allowed_users: vec![],
        embed_origins: vec![],
        bind: "127.0.0.1".into(),
        port: 0,
        public_url: "https://rooms.example".into(),
        pam_service: "agent-conversations".into(),
        tls_cert: home.path().join("cert"),
        tls_key: home.path().join("key"),
        tls_ca: None,
        import_source: "fixture".into(),
        import_surface: "fixture".into(),
        auth_mode: Default::default(),
        transport: Default::default(),
        agent: Some(Agent {
            label: "Default agent".into(),
            command: "does-not-exist".into(),
            args: vec![],
            cwd: home.path().to_string_lossy().into_owned(),
            session_cwd: None,
            env: BTreeMap::new(),
            mcp_servers: vec![],
            timeout_seconds: 30,
            client: Default::default(),
        }),
    }
    .save(home.path())
    .unwrap();
    let state = AppState::open(home.path().into()).unwrap();
    let app = server::router(state);
    let token = std::fs::read_to_string(home.path().join("secrets/control-token")).unwrap();
    Fixture {
        _home: home,
        app,
        token,
    }
}

async fn send(f: &Fixture, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", f.token.trim()));
    let payload = if let Some(v) = body {
        b = b.header(header::CONTENT_TYPE, "application/json");
        Body::from(v.to_string())
    } else {
        Body::empty()
    };
    let res = f
        .app
        .clone()
        .oneshot(b.body(payload).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 1024 * 1024).await.unwrap();
    let val = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn rooms_support_more_than_eight_agents_and_view_targets() {
    let f = fixture();
    let cwd = f._home.path().to_string_lossy().into_owned();

    // Register 12 distinct agent connections beyond "default".
    let mut agent_ids: Vec<String> = Vec::new();
    for i in 1..=12 {
        let id = format!("agent-{i}");
        let (st, body) = send(
            &f,
            "POST",
            "/api/v1/agents",
            Some(json!({
                "id": id,
                "config": {
                    "label": format!("Agent {i}"),
                    "command": "does-not-exist",
                    "args": [],
                    "cwd": cwd,
                    "timeout_seconds": 30
                }
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "add_agent {i}: {body}");
        agent_ids.push(id);
    }

    // Creating a room with 10 distinct agents succeeds (previously capped at 8).
    let (st, room) = send(
        &f,
        "POST",
        "/api/v1/conversations",
        Some(json!({
            "title": "Large agent room",
            "agent_ids": agent_ids[..10]
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::CREATED,
        "create room with 10 agents: {room}"
    );
    let room_id = room["id"].as_str().unwrap().to_string();
    assert_eq!(room["agents"].as_array().unwrap().len(), 10);

    // Attaching an 11th and 12th agent also succeeds (previously capped at 8).
    for id in &agent_ids[10..] {
        let (st, updated) = send(
            &f,
            "POST",
            &format!("/api/v1/conversations/{room_id}/agents"),
            Some(json!({"agent_id": id, "share_history": true})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "attach {id}: {updated}");
    }
    let (st, fetched) = send(&f, "GET", &format!("/api/v1/conversations/{room_id}"), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(fetched["agents"].as_array().unwrap().len(), 12);

    // Re-attaching an already-attached agent is idempotent and does not duplicate membership.
    let (st, reattached) = send(
        &f,
        "POST",
        &format!("/api/v1/conversations/{room_id}/agents"),
        Some(json!({"agent_id": "agent-1", "share_history": true})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "re-attach agent-1: {reattached}");
    assert_eq!(reattached["agents"].as_array().unwrap().len(), 12);

    // Duplicate agent IDs are still rejected on room creation.
    let (st, dup) = send(
        &f,
        "POST",
        "/api/v1/conversations",
        Some(json!({
            "title": "Duplicate agents",
            "agent_ids": ["agent-1", "agent-1"]
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "duplicate agents: {dup}");

    // Saved view state accepts >8 target_agent_ids (up to 100) and rejects oversized lists/IDs.
    let view_id = uuid::Uuid::new_v4().to_string();
    let (st, saved) = send(
        &f,
        "PUT",
        &format!("/api/v1/views/{view_id}"),
        Some(json!({
            "expected_revision": 0,
            "state": {
                "panel": "conversation",
                "selected_conversation_id": room_id,
                "draft": "",
                "search": "",
                "target_agent_ids": agent_ids
            }
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "save view with 12 target_agent_ids: {saved}"
    );

    // Exact boundary: 100 target_agent_ids with an 80-byte ID succeeds.
    let mut exact_max: Vec<String> = (0..99).map(|i| format!("a-{i}")).collect();
    exact_max.push("x".repeat(80));
    let (st, saved) = send(
        &f,
        "PUT",
        &format!("/api/v1/views/{view_id}"),
        Some(json!({
            "expected_revision": saved["revision"],
            "state": {
                "panel": "conversation",
                "selected_conversation_id": room_id,
                "draft": "",
                "search": "",
                "target_agent_ids": exact_max
            }
        })),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::OK,
        "save view at exact 100/80 boundary: {saved}"
    );

    let too_many: Vec<String> = (0..101).map(|i| format!("a-{i}")).collect();
    let (st, _) = send(
        &f,
        "PUT",
        &format!("/api/v1/views/{view_id}"),
        Some(json!({
            "expected_revision": saved["revision"],
            "state": {
                "panel": "conversation",
                "selected_conversation_id": room_id,
                "draft": "",
                "search": "",
                "target_agent_ids": too_many
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _) = send(
        &f,
        "PUT",
        &format!("/api/v1/views/{view_id}"),
        Some(json!({
            "expected_revision": saved["revision"],
            "state": {
                "panel": "conversation",
                "selected_conversation_id": room_id,
                "draft": "",
                "search": "",
                "target_agent_ids": ["x".repeat(81)]
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}
