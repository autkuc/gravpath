use gravpath::backend::acp::AcpBackend;
use gravpath::backend::agy;
use gravpath::types::{Backend, Config, Error, Event, SessionOpts, TurnRequest};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

fn mock_agy_path() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let status = Command::new("cargo")
            .args(["build", "--example", "mock_agy"])
            .status()
            .expect("failed to build mock_agy");
        assert!(status.success(), "cargo build --example mock_agy failed");

        let exe_name = if cfg!(windows) {
            "mock_agy.exe"
        } else {
            "mock_agy"
        };
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let path = manifest_dir.join("target").join("debug").join("examples").join(exe_name);
        assert!(path.is_file(), "mock_agy binary not found at {}", path.display());
        path
    })
    .clone()
}

fn mock_config(allow_all: bool, env: BTreeMap<String, String>) -> Config {
    Config {
        binary: Some(mock_agy_path()),
        cwd: None,
        allow_all,
        extra_args: Vec::new(),
        env,
    }
}

#[test]
fn clean_path_strips_windows_verbatim_prefixes() {
    assert_eq!(
        agy::clean_path(Path::new(r"\\?\C:\Users\me\proj")),
        PathBuf::from(r"C:\Users\me\proj")
    );
    assert_eq!(
        agy::clean_path(Path::new(r"\\?\UNC\server\share\dir")),
        PathBuf::from(r"\\server\share\dir")
    );
    assert_eq!(
        agy::clean_path(Path::new("/home/user/proj")),
        PathBuf::from("/home/user/proj")
    );
}

#[test]
fn find_binary_explicit_hit_and_miss() {
    let bin = mock_agy_path();
    let found = agy::find_binary(Some(&bin)).expect("explicit existing binary should be found");
    assert_eq!(found, bin);

    let missing = Path::new("/nonexistent/path/to/agy-does-not-exist");
    let err = agy::find_binary(Some(missing)).unwrap_err();
    assert!(matches!(err, Error::BinaryNotFound));
}

#[tokio::test]
async fn models_strips_cr_spinner_lines() {
    let bin = mock_agy_path();
    let list = agy::models(&bin, &BTreeMap::new()).await.expect("models failed");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].id, "gemini-4-neon-high");
    assert_eq!(list[0].display_name, "Gemini Neon (High)");
    assert_eq!(list[1].id, "gemini-4-hydrogen-low");
    assert_eq!(list[1].display_name, "Gemini Hydrogen (Low)");
}

#[tokio::test]
async fn oneshot_schema_uses_tempfile_and_ignores_unknown_fields() {
    let bin = mock_agy_path();
    let req = TurnRequest {
        prompt: "hello schema".into(),
        model: None,
        schema: Some(json!({ "type": "object", "properties": { "ok": { "type": "boolean" } } })),
        timeout_ms: Some(5000),
    };
    let res = agy::oneshot_schema(&bin, &BTreeMap::new(), None, Some("conv-42"), &req, false, &[])
        .await
        .expect("oneshot_schema failed");

    assert_eq!(res.session_id, "conv-42");
    assert_eq!(res.status, "SUCCESS");
    assert_eq!(res.usage.total_tokens, 15);
    assert_eq!(res.duration_ms, 250);
    let out = res.structured_output.expect("expected structured_output");
    assert_eq!(out["ok"], json!(true));
    assert_eq!(out["prompt"], json!("hello schema"));
    assert_eq!(out["schema_type"], json!("object"));
}

#[tokio::test]
async fn acp_session_stream_unknown_events_and_errors() {
    let backend = AcpBackend::connect(mock_config(false, BTreeMap::new()))
        .await
        .expect("connect failed");

    let s1 = backend
        .create_session(SessionOpts::default())
        .await
        .expect("create_session failed");
    let listed = backend.list_sessions().await.expect("list_sessions failed");
    assert!(listed.iter().any(|s| s.id == s1.id));

    let resumed = backend
        .resume_session(&s1.id, SessionOpts::default())
        .await
        .expect("resume_session failed");
    assert_eq!(resumed.id, s1.id);

    // Stream turn with thought, text, unknown event -> Raw, and Done with usage.
    let mut rx = backend
        .send_turn(
            &s1.id,
            TurnRequest {
                prompt: "hi".into(),
                ..Default::default()
            },
        )
        .await
        .expect("send_turn failed");

    let mut saw_thought = false;
    let mut saw_text = false;
    let mut saw_raw = false;
    let mut done_res = None;
    while let Some(ev) = rx.recv().await {
        match ev {
            Event::Thought { text } if text == "thinking..." => saw_thought = true,
            Event::Text { text } if text == "echo:hi" => saw_text = true,
            Event::Raw { payload } if payload["sessionUpdate"] == "future_event_type" => {
                saw_raw = true
            }
            Event::Done(r) => done_res = Some(r),
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert!(saw_thought);
    assert!(saw_text);
    assert!(saw_raw);
    let done = done_res.expect("missing Event::Done");
    assert_eq!(done.text, "echo:hi");
    assert_eq!(done.usage.total_tokens, 20);
    assert_eq!(done.usage.input_tokens, 12);
    assert_eq!(done.usage.thinking_tokens, 2);

    // -32000 -> AuthRequired
    let auth_err = backend
        .resume_session("auth-err", SessionOpts::default())
        .await
        .unwrap_err();
    assert!(matches!(auth_err, Error::AuthRequired(_)));

    // -32002 -> SessionNotFound
    let nf_err = backend
        .resume_session("does-not-exist", SessionOpts::default())
        .await
        .unwrap_err();
    assert!(matches!(nf_err, Error::SessionNotFound(_)));

    // acp_raw passthrough
    let raw = backend
        .acp_raw("custom/ping", json!({ "n": 7 }))
        .await
        .expect("acp_raw failed");
    assert_eq!(raw["echo_method"], json!("custom/ping"));
    assert_eq!(raw["params"]["n"], json!(7));

    // send_turn with schema delegates to oneshot_schema
    let mut srx = backend
        .send_turn(
            &s1.id,
            TurnRequest {
                prompt: "schema-via-acp".into(),
                schema: Some(json!({ "type": "object" })),
                ..Default::default()
            },
        )
        .await
        .expect("schema send_turn failed");
    let mut got_text = false;
    let mut got_done = false;
    while let Some(ev) = srx.recv().await {
        match ev {
            Event::Text { .. } => got_text = true,
            Event::Done(r) => {
                got_done = true;
                assert_eq!(r.structured_output.unwrap()["schema_type"], json!("object"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert!(got_text);
    assert!(got_done);

    backend.close_session(&s1.id).await.expect("close_session failed");
}

#[tokio::test]
async fn acp_passthrough_extra_args() {
    let mut cfg = mock_config(true, BTreeMap::new());
    cfg.extra_args = vec!["--sandbox".into(), "--add-dir".into(), "/tmp".into()];
    let backend = AcpBackend::connect(cfg).await.expect("connect failed");
    let s = backend
        .create_session(SessionOpts::default())
        .await
        .expect("create_session failed");
    let mut rx = backend
        .send_turn(
            &s.id,
            TurnRequest {
                prompt: "__ARGS__".into(),
                ..Default::default()
            },
        )
        .await
        .expect("send_turn failed");
    let mut text = String::new();
    while let Some(ev) = rx.recv().await {
        if let Event::Text { text: t } = ev {
            text.push_str(&t);
        }
    }
    assert_eq!(
        text,
        "--process-per-session --dangerously-skip-permissions --sandbox --add-dir /tmp"
    );
}

#[tokio::test]
async fn acp_permission_allow_and_reject() {
    for (allow_all, expected) in [(true, "perm:allow_once"), (false, "perm:reject_once")] {
        let backend = AcpBackend::connect(mock_config(allow_all, BTreeMap::new()))
            .await
            .expect("connect failed");
        let s = backend
            .create_session(SessionOpts::default())
            .await
            .expect("create_session failed");
        let mut rx = backend
            .send_turn(
                &s.id,
                TurnRequest {
                    prompt: "__PERM__".into(),
                    ..Default::default()
                },
            )
            .await
            .expect("send_turn failed");
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let Event::Text { text: t } = ev {
                text.push_str(&t);
            }
        }
        assert_eq!(text, expected);
    }
}

#[tokio::test]
async fn acp_crash_fails_waiter_and_transparently_respawns() {
    let marker_file = tempfile::NamedTempFile::new().expect("marker tempfile failed");
    let marker_path = marker_file.path().to_path_buf();
    // Remove so the first __CRASH__ triggers exit(42) and writes the marker.
    drop(marker_file);

    let mut env = BTreeMap::new();
    env.insert("MOCK_AGY_CRASH_ONCE".into(), "1".into());
    env.insert(
        "MOCK_AGY_CRASH_MARKER".into(),
        marker_path.to_string_lossy().into_owned(),
    );

    let backend = AcpBackend::connect(mock_config(false, env))
        .await
        .expect("connect failed");
    let s1 = backend
        .create_session(SessionOpts::default())
        .await
        .expect("create_session failed");

    let mut rx = backend
        .send_turn(
            &s1.id,
            TurnRequest {
                prompt: "__CRASH__".into(),
                ..Default::default()
            },
        )
        .await
        .expect("send_turn failed");

    let mut saw_error = false;
    while let Some(ev) = rx.recv().await {
        if let Event::Error { message } = ev {
            assert!(
                message.contains("agy exited") || message.contains("42"),
                "unexpected crash error message: {message}"
            );
            saw_error = true;
        }
    }
    assert!(saw_error, "expected Event::Error on crash");

    // Next call must transparently respawn and re-initialize.
    let s2 = backend
        .create_session(SessionOpts::default())
        .await
        .expect("respawn create_session failed");
    let mut rx2 = backend
        .send_turn(
            &s2.id,
            TurnRequest {
                prompt: "after-crash".into(),
                ..Default::default()
            },
        )
        .await
        .expect("post-crash send_turn failed");
    let mut text = String::new();
    while let Some(ev) = rx2.recv().await {
        if let Event::Text { text: t } = ev {
            text.push_str(&t);
        }
    }
    assert_eq!(text, "echo:after-crash");

    let _ = std::fs::remove_file(&marker_path);
}
