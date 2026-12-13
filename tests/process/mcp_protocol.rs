use super::support::{Command, Duration, McpProcess};

#[cfg(unix)]
#[test]
fn mcp_initialize_accepts_startup_within_doctor_contract() {
    let sandbox = leantoken_test_support::Sandbox::new(module_path!(), "delayed_mcp_startup")
        .expect("sandbox");
    std::fs::write(
        sandbox.repo().join("lib.rs"),
        "pub fn answer() -> u8 { 42 }\n",
    )
    .expect("write fixture");
    let database = sandbox.root().join("index.sqlite");
    let mut command = std::process::Command::new("/bin/sh");
    command
        .arg("-c")
        .arg("IFS= read -r initialize || exit 1; sleep 6; { printf '%s\\n' \"$initialize\"; cat; } | \"$@\"")
        .arg("leantoken-delayed-start")
        .arg(assert_cmd::cargo::cargo_bin!("leantoken"))
        .arg("--root")
        .arg(sandbox.repo())
        .arg("--database")
        .arg(database)
        .args(["--tokenizer", "estimate", "mcp"])
        .current_dir(sandbox.repo())
        .stderr(std::process::Stdio::piped());
    let mut process = McpProcess::spawn_hermetic_command(command, sandbox.repo());
    let initialized = process.initialize();
    assert_eq!(initialized["result"]["protocolVersion"], "2025-11-25");
    assert_eq!(initialized["result"]["serverInfo"]["name"], "leantoken");
    super::support::assert_runtime_version(&initialized["result"]["serverInfo"]["version"]);
    process.send_initialized();
    process.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}
    }));
    let catalog = process.response(Duration::from_secs(5));
    assert_eq!(catalog["id"], 2);
    assert!(
        catalog["result"]["tools"]
            .as_array()
            .expect("tool catalog")
            .iter()
            .any(|tool| tool["name"] == "context"),
        "{catalog}"
    );
    drop(process.stdin.take());
    let status = process
        .wait_timeout(Duration::from_secs(15))
        .expect("wait for MCP EOF")
        .expect("owned MCP process exits after EOF");
    assert!(status.success(), "MCP EOF exit: {status}");
}

#[test]
fn mcp_overload_replies_follow_each_requests_protocol() {
    for stateless in [false, true] {
        let root = tempfile::tempdir().expect("temporary repository");
        std::fs::write(root.path().join("lib.rs"), "pub fn answer() {}\n").expect("write fixture");
        let database = root.path().join("index.sqlite");
        let blocker = rusqlite::Connection::open(&database).expect("blocking connection");
        blocker
            .execute_batch("CREATE TABLE startup_blocker(value INTEGER); BEGIN EXCLUSIVE;")
            .expect("hold startup behind a write lock");
        let mut process =
            McpProcess::spawn_with_args(root.path(), &database, &["--max-index-workers", "1"]);
        let meta = serde_json::json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        });
        if stateless {
            process.send(serde_json::json!({
                "jsonrpc": "2.0", "id": "discover", "method": "server/discover",
                "params": {"_meta": meta}
            }));
            let discovery = process.response(Duration::from_secs(5));
            assert_eq!(discovery["id"], "discover");
            assert_eq!(discovery["result"]["resultType"], "complete", "{discovery}");
        } else {
            process.initialize();
            process.send_initialized();
        }

        // The documented dispatch capacity is 16. Each retrieval stays in
        // startup while SQLite is locked, keeping that capacity occupied.
        for id in 100..116 {
            process.send(serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {
                    "name": "files", "_meta": meta,
                    "arguments": {"operation": {"kind": "tree", "max_results": 1}}
                }
            }));
        }
        for (id, protocol, modern) in [(116, "2026-07-28", true), (117, "2025-11-25", false)] {
            let mut request_meta = meta.clone();
            request_meta["io.modelcontextprotocol/protocolVersion"] = protocol.into();
            process.send(serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {
                    "name": "files", "_meta": request_meta,
                    "arguments": {"operation": {"kind": "tree", "max_results": 1}}
                }
            }));
            let response = process.response(Duration::from_secs(5));
            assert_eq!(response["id"], id, "{response}");
            assert_eq!(response["result"]["isError"], false, "{response}");
            assert_eq!(
                response["result"]["structuredContent"]["reason"], "retrieval_capacity_exhausted",
                "{response}"
            );
            assert_eq!(
                response.pointer("/result/resultType"),
                modern.then_some(&serde_json::json!("complete")),
                "{response}"
            );
        }
        process.send(serde_json::json!({
            "jsonrpc": "2.0", "id": 118, "method": "tools/list",
            "params": {"_meta": meta}
        }));
        let catalog = process.response(Duration::from_secs(5));
        assert_eq!(catalog["id"], 118, "{catalog}");
        assert!(catalog["result"]["tools"].is_array(), "{catalog}");
        blocker.execute_batch("ROLLBACK").expect("release database");
        process.stop();
    }
}

#[test]
fn mcp_repeatedly_exits_cleanly_on_stdio_eof() {
    let root = tempfile::tempdir().expect("temporary repository");
    std::fs::write(root.path().join("lib.rs"), "pub fn answer() -> u8 { 42 }\n")
        .expect("write fixture");
    let database = root.path().join("index.sqlite");

    for _ in 0..3 {
        Command::cargo_bin("leantoken")
            .expect("binary")
            .args([
                "--root",
                root.path().to_str().expect("root UTF-8"),
                "--database",
                database.to_str().expect("database UTF-8"),
                "mcp",
            ])
            .write_stdin("")
            // The deadline covers cold indexing and watcher startup as well as
            // transport shutdown, which is materially slower on Windows runners.
            .timeout(std::time::Duration::from_secs(30))
            .assert()
            .success();
    }
}

#[test]
fn mcp_approved_repository_contexts_are_isolated() {
    let primary_root = tempfile::tempdir().expect("primary repository");
    let docs_root = tempfile::tempdir().expect("approved repository");
    let notes_root = tempfile::tempdir().expect("notes repository");
    std::fs::write(
        notes_root.path().join("notes.rs"),
        "pub fn notes_marker() {}\n",
    )
    .expect("notes source");
    std::fs::write(
        primary_root.path().join("primary.rs"),
        "pub fn primary_marker() -> u8 { 1 }\n",
    )
    .expect("primary source");
    std::fs::write(
        docs_root.path().join("docs.rs"),
        "pub fn docs_marker() -> u8 { 2 }\n",
    )
    .expect("approved source");
    std::fs::write(
        primary_root.path().join(".leantoken.toml"),
        format!(
            "[repository_contexts.docs]\nroot = {:?}\nallow_external = true\n\
             [repository_contexts.notes]\nroot = {:?}\nallow_external = true\n",
            docs_root.path(),
            notes_root.path()
        ),
    )
    .expect("approved context config");
    let database = primary_root.path().join("index.sqlite");
    let mut process = McpProcess::spawn(primary_root.path(), &database);
    process.initialize();
    process.send_initialized();
    process.wait_until_ready(Duration::from_secs(30));

    process.send(serde_json::json!({
        "jsonrpc": "2.0", "id": 1199, "method": "resources/list"
    }));
    let listed = process.response(Duration::from_secs(10));
    let descriptor = listed["result"]["resources"]
        .as_array()
        .expect("resources")
        .iter()
        .find(|item| item["name"] == "repository_contexts")
        .expect("contexts resource");
    assert_eq!(descriptor["uri"], "leantoken://contexts/v1");

    let discover = |process: &mut McpProcess, id: u64| {
        process.send(serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": "resources/read",
            "params": {"uri": descriptor["uri"]}
        }));
        let response = process.response(Duration::from_secs(10));
        assert_eq!(response["id"], id);
        let content = &response["result"]["contents"][0];
        assert_eq!(content["mimeType"], descriptor["mimeType"]);
        let text = content["text"].as_str().expect("contexts JSON");
        for root in [&primary_root, &docs_root, &notes_root] {
            assert!(!text.contains(root.path().to_str().unwrap()));
        }
        let document: serde_json::Value = serde_json::from_str(text).expect("contexts document");
        assert_eq!(document["schema_version"], 1);
        assert_eq!(document["kind"], "repository_contexts");
        assert_eq!(document["uri"], descriptor["uri"]);
        assert_eq!(document["source_free"], true);
        let contexts = document["contexts"].as_array().expect("contexts");
        assert_eq!(contexts.len(), 3);
        contexts.clone()
    };
    let initial = discover(&mut process, 1200);
    assert_eq!(initial[0]["name"], "default");
    assert_eq!(initial[0]["readiness"], "ready");
    assert_eq!(
        initial[1],
        serde_json::json!({"name":"docs","readiness":"starting"})
    );
    assert_eq!(
        initial[2],
        serde_json::json!({"name":"notes","readiness":"starting"})
    );

    let mut ids = std::collections::BTreeSet::new();
    for (index, file) in ["primary.rs", "docs.rs", "notes.rs"].iter().enumerate() {
        let mut arguments = serde_json::json!({
            "operation": {"kind": "tree", "path": ".", "max_results": 10}
        });
        if index != 0 {
            arguments["repository_context"] = initial[index]["name"].clone();
        }
        process.send(serde_json::json!({
            "jsonrpc": "2.0", "id": 1210 + index, "method": "tools/call",
            "params": {"name": "files", "arguments": arguments}
        }));
        let response = process.response(Duration::from_secs(30));
        assert_eq!(response["id"], 1210 + index);
        assert!(response.to_string().contains(*file), "{response}");
        let ready = discover(&mut process, 1220 + index as u64);
        let entry = &ready[index];
        assert_eq!(entry["name"], initial[index]["name"]);
        assert_eq!(entry["readiness"], "ready");
        assert_eq!(entry["index_scope"], "full");
        assert!(entry.get("index_scope_digest").is_none());
        assert_eq!(
            entry["repository_id"],
            response["result"]["structuredContent"]["meta"]["repository_id"]
        );
        assert!(
            ids.insert(
                entry["repository_id"]
                    .as_str()
                    .expect("repository ID")
                    .to_owned()
            )
        );
        assert_eq!(ready[index + 1..], initial[index + 1..]);
    }

    process.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1203,
        "method": "tools/call",
        "params": {
            "name": "files",
            "arguments": {
                "repository_context": "unapproved",
                "operation": {"kind": "find", "query": "docs_marker"}
            }
        }
    }));
    let rejected = process.response(Duration::from_secs(10));
    assert_eq!(rejected["id"], 1203);
    assert_eq!(rejected["result"]["isError"], true);
    assert_eq!(
        rejected["result"]["structuredContent"]["category"],
        "invalid_input"
    );
    process.stop();
}

#[test]
fn mcp_repository_contexts_fresh_session_reads_before_ready() {
    let primary_root = tempfile::tempdir().expect("primary repository");
    let docs_root = tempfile::tempdir().expect("docs repository");
    let notes_root = tempfile::tempdir().expect("notes repository");
    std::fs::write(
        primary_root.path().join("primary.rs"),
        "pub fn primary_marker() -> u8 { 1 }\n",
    )
    .expect("primary source");
    std::fs::write(
        docs_root.path().join("docs.rs"),
        "pub fn docs_marker() -> u8 { 2 }\n",
    )
    .expect("docs source");
    std::fs::write(
        notes_root.path().join("notes.rs"),
        "pub fn notes_marker() -> u8 { 3 }\n",
    )
    .expect("notes source");
    std::fs::write(
        primary_root.path().join(".leantoken.toml"),
        format!(
            "[repository_contexts.docs]\nroot = {:?}\nallow_external = true\n\
             [repository_contexts.notes]\nroot = {:?}\nallow_external = true\n",
            docs_root.path(),
            notes_root.path()
        ),
    )
    .expect("approved context config");

    let read_contexts_until_configured = |process: &mut McpProcess,
                                          starting_id: u64,
                                          forbidden_paths: &[&std::path::Path]|
     -> Vec<serde_json::Value> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut id = starting_id;
        loop {
            process.send(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "resources/read",
                "params": {"uri": "leantoken://contexts/v1"}
            }));
            let response = process.response(Duration::from_secs(10));
            assert_eq!(response["id"], id, "{response}");
            let text = response["result"]["contents"][0]["text"]
                .as_str()
                .expect("contexts JSON");
            for path in forbidden_paths {
                assert!(
                    !text.contains(path.to_str().expect("UTF-8 path")),
                    "response must not expose configured paths: {text}"
                );
            }
            let document: serde_json::Value =
                serde_json::from_str(text).expect("contexts document");
            assert_eq!(document["schema_version"], 1);
            assert_eq!(document["kind"], "repository_contexts");
            assert_eq!(document["uri"], "leantoken://contexts/v1");
            assert_eq!(document["source_free"], true);
            if document.get("status").and_then(serde_json::Value::as_str) == Some("retryable") {
                assert_eq!(document["reason"], "configuration_pending", "{document}");
                assert!(
                    document["retry_after_ms"]
                        .as_u64()
                        .is_some_and(|delay| delay > 0),
                    "{document}"
                );
                assert!(
                    document.get("contexts").is_none(),
                    "pending response must not expose a partial alias list: {document}"
                );
                assert!(
                    std::time::Instant::now() < deadline,
                    "repository contexts stayed pending past deadline: {document}"
                );
                id += 1;
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            assert!(document.get("status").is_none(), "{document}");
            return document["contexts"]
                .as_array()
                .expect("contexts array")
                .clone();
        }
    };

    let forbidden = [primary_root.path(), docs_root.path(), notes_root.path()];

    // Fresh session reading immediately after initialized, before wait_until_ready.
    let natural_db = primary_root.path().join("natural.sqlite");
    let mut natural = McpProcess::spawn(primary_root.path(), &natural_db);
    natural.initialize();
    natural.send_initialized();
    let contexts = read_contexts_until_configured(&mut natural, 2000, &forbidden);
    let names = contexts
        .iter()
        .map(|entry| entry["name"].as_str().expect("alias name"))
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["default", "docs", "notes"]);
    assert!(
        matches!(
            contexts[0]["readiness"].as_str(),
            Some("starting" | "ready")
        ),
        "{contexts:?}"
    );
    assert_eq!(
        contexts[1],
        serde_json::json!({"name": "docs", "readiness": "starting"})
    );
    assert_eq!(
        contexts[2],
        serde_json::json!({"name": "notes", "readiness": "starting"})
    );
    natural.stop();

    // Hold SQLite exclusively so primary storage remains starting while reading
    // leantoken://contexts/v1 before wait_until_ready.
    let blocked_db = primary_root.path().join("blocked.sqlite");
    let blocker = rusqlite::Connection::open(&blocked_db).expect("blocking connection");
    blocker
        .execute_batch("CREATE TABLE startup_blocker(value INTEGER); BEGIN EXCLUSIVE;")
        .expect("hold primary startup behind a write lock");
    let mut blocked = McpProcess::spawn(primary_root.path(), &blocked_db);
    blocked.initialize();
    blocked.send_initialized();
    let contexts = read_contexts_until_configured(&mut blocked, 2100, &forbidden);
    assert_eq!(
        contexts,
        vec![
            serde_json::json!({"name": "default", "readiness": "starting"}),
            serde_json::json!({"name": "docs", "readiness": "starting"}),
            serde_json::json!({"name": "notes", "readiness": "starting"}),
        ]
    );
    blocker
        .execute_batch("ROLLBACK")
        .expect("release startup lock");
    blocked.wait_until_ready(Duration::from_secs(30));
    let ready_contexts = read_contexts_until_configured(&mut blocked, 2200, &forbidden);
    assert_eq!(ready_contexts[0]["name"], "default");
    assert_eq!(ready_contexts[0]["readiness"], "ready");
    assert_eq!(
        ready_contexts[1],
        serde_json::json!({"name": "docs", "readiness": "starting"})
    );
    assert_eq!(
        ready_contexts[2],
        serde_json::json!({"name": "notes", "readiness": "starting"})
    );
    blocked.stop();

    // An unapproved external context must not block protocol startup or leak
    // its alias or path.
    let bad_primary = tempfile::tempdir().expect("invalid config primary");
    let outside_root = tempfile::tempdir().expect("unapproved outside root");
    std::fs::write(
        bad_primary.path().join(".leantoken.toml"),
        format!(
            "[repository_contexts.unapproved_alias]\nroot = {:?}\n",
            outside_root.path()
        ),
    )
    .expect("unapproved context config");
    let bad_db = bad_primary.path().join("invalid.sqlite");
    let mut rejected_process = McpProcess::spawn(bad_primary.path(), &bad_db);
    rejected_process.initialize();
    rejected_process.send_initialized();
    let bad_contexts = read_contexts_until_configured(
        &mut rejected_process,
        2300,
        &[bad_primary.path(), outside_root.path()],
    );
    assert_eq!(
        bad_contexts,
        vec![serde_json::json!({
            "name": "default",
            "readiness": "failed",
            "failure_reason": "invalid_configuration"
        })]
    );
    rejected_process.stop();
}

#[test]
fn mcp_survives_malformed_and_invalid_messages() {
    let root = tempfile::tempdir().expect("temporary repository");
    std::fs::write(root.path().join("lib.rs"), "pub fn answer() -> u8 { 42 }\n")
        .expect("write fixture");
    let database = root.path().join("index.sqlite");
    let mut process = McpProcess::spawn_with_captured_stderr(root.path(), &database, &[]);
    process.initialize();
    process.send_initialized();

    // Oversized terminated and initially unterminated frames are discarded
    // without closing the transport. RMCP's codec ignores unparsable input;
    // structurally invalid JSON-RPC receives Invalid Request. None may close
    // the stdio transport or poison the next tool call.
    process.send_raw(&vec![b'x'; 4 * 1024 * 1024 + 1]);
    process.send_raw_line("");
    process.send_raw_line("{not json");
    process.send_raw_line(r#"{"foo":"bar"}"#);
    let invalid = process.message(Duration::from_secs(10));
    assert_eq!(invalid["error"]["code"], -32600);

    process.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 100,
        "method": "tools/call",
        "params": {
            "name": "files",
            "arguments": { "operation": {"kind": "tree", "max_results": 1} }
        }
    }));
    let response = process.response(Duration::from_secs(10));
    assert_eq!(response["id"], 100);
    assert!(response.get("result").is_some(), "{response}");
    assert!(process.child.try_wait().expect("poll process").is_none());
}

#[test]
fn mcp_result_modes_project_exact_wire_shapes() {
    let root = tempfile::tempdir().expect("temporary repository");
    std::fs::write(root.path().join("lib.rs"), "pub fn answer() -> u8 { 42 }\n")
        .expect("write fixture");
    let database = root.path().join("index.sqlite");

    for (requested, client_name, client_version, protocol, text, structured) in [
        ("dual", "leantoken-test", "1", "2025-11-25", true, true),
        ("text", "leantoken-test", "1", "2025-11-25", true, false),
        (
            "structured",
            "leantoken-test",
            "1",
            "2025-11-25",
            false,
            true,
        ),
    ] {
        let mut process =
            McpProcess::spawn_with_mcp_args(root.path(), &database, &["--result-mode", requested]);
        process.initialize_as(client_name, client_version, protocol);
        process.send_initialized();
        process.wait_until_ready(Duration::from_secs(30));
        process.send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 900,
            "method": "tools/call",
            "params": {
                "name": "files",
                "arguments": {
                    "operation": {"kind": "tree", "max_results": 1}
                }
            }
        }));
        let response = process.response(Duration::from_secs(10));
        let result = &response["result"];
        assert_eq!(
            result["content"]
                .as_array()
                .is_some_and(|content| !content.is_empty()),
            text,
            "{requested} {client_name} {client_version}: {result}"
        );
        assert_eq!(
            result.get("structuredContent").is_some(),
            structured,
            "{requested} {client_name} {client_version}: {result}"
        );
        process.stop();
    }

    let mut process = McpProcess::spawn(root.path(), &database);
    process.initialize();
    process.send_initialized();
    process.wait_until_ready(Duration::from_secs(30));

    process.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 910,
        "method": "tools/call",
        "params": {
            "name": "files",
            "arguments": {
                "operation": {
                    "kind": "find",
                    "query": "lib",
                    "max_results": 1,
                    "projection": "paths"
                }
            }
        }
    }));
    let files_response = process.response(Duration::from_secs(10));
    let files_result = &files_response["result"];
    let files = &files_result["structuredContent"];
    assert_eq!(files_result["isError"], false, "{files_response}");
    assert_eq!(files["paths"][0], "lib.rs", "{files_response}");
    assert!(
        files["paths"]
            .as_array()
            .is_some_and(|paths| !paths.is_empty())
    );
    assert!(files.get("entries").is_none(), "{files_response}");

    process.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 911,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": {
                "operation": {
                    "kind": "identifier",
                    "query": "answer",
                    "max_results": 5,
                    "max_tokens": 1_000,
                    "projection": "compact"
                }
            }
        }
    }));
    let compact_response = process.response(Duration::from_secs(10));
    let compact_result = &compact_response["result"];
    let compact = &compact_result["structuredContent"];
    assert_eq!(compact_result["isError"], false, "{compact_response}");
    assert!(
        compact["hits"]
            .as_array()
            .is_some_and(|hits| !hits.is_empty()),
        "{compact_response}"
    );
    assert_eq!(compact["meta"]["source_tokens"], 0, "{compact_response}");
    assert!(
        compact["hits"][0].get("excerpt").is_none(),
        "{compact_response}"
    );

    process.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 912,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": {
                "operation": {
                    "kind": "text",
                    "query": "answer",
                    "max_results": 5,
                    "max_tokens": 1_000,
                    "projection": "grouped"
                }
            }
        }
    }));
    let grouped_response = process.response(Duration::from_secs(10));
    let grouped_result = &grouped_response["result"];
    let grouped = &grouped_result["structuredContent"];
    assert_eq!(grouped_result["isError"], false, "{grouped_response}");
    assert!(
        grouped["groups"]
            .as_array()
            .is_some_and(|groups| !groups.is_empty()),
        "{grouped_response}"
    );
    assert!(
        grouped["groups"][0]["total_hits"]
            .as_u64()
            .unwrap_or_default()
            > 0
    );
    assert!(grouped.get("hits").is_none(), "{grouped_response}");

    process.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 913,
        "method": "tools/call",
        "params": {
            "name": "outline",
            "arguments": {
                "paths": ["lib.rs"],
                "projection": "signatures"
            }
        }
    }));
    let outline_response = process.response(Duration::from_secs(10));
    let outline_result = &outline_response["result"];
    let outline = &outline_result["structuredContent"];
    assert_eq!(outline_result["isError"], false, "{outline_response}");
    assert!(
        outline["files"]
            .as_array()
            .is_some_and(|files| !files.is_empty()),
        "{outline_response}"
    );
    assert!(
        outline["files"][0]["signatures"]
            .as_array()
            .is_some_and(|signatures| !signatures.is_empty()),
        "{outline_response}"
    );
    assert!(
        outline["files"][0].get("symbols").is_none(),
        "{outline_response}"
    );
    assert!(
        outline["files"][0].get("imports").is_none(),
        "{outline_response}"
    );

    process.stop();
}

#[test]
fn mcp_receipt_created_by_one_process_is_reused_by_another() {
    let root = tempfile::tempdir().expect("temporary repository");
    std::fs::write(
        root.path().join("lib.rs"),
        "pub fn persistent_receipt_answer() -> u8 { 42 }\n",
    )
    .expect("write fixture");
    let database = root.path().join("index.sqlite");

    let mut first = McpProcess::spawn(root.path(), &database);
    first.initialize();
    first.send_initialized();
    first.wait_until_ready(Duration::from_secs(30));
    first.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 901,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": {
                "operation": {
                    "kind": "identifier",
                    "query": "persistent_receipt_answer",
                    "max_results": 5,
                    "max_tokens": 1_000
                }
            }
        }
    }));
    let first_response = first.response(Duration::from_secs(10));
    let first_result = &first_response["result"]["structuredContent"];
    assert!(
        first_result["hits"]
            .as_array()
            .is_some_and(|hits| !hits.is_empty()),
        "{first_response}"
    );
    let receipt_id = first_result["meta"]["receipt_id"]
        .as_str()
        .expect("receipt id")
        .to_owned();
    first.stop();

    let mut second = McpProcess::spawn(root.path(), &database);
    second.initialize();
    second.send_initialized();
    second.wait_until_ready(Duration::from_secs(30));
    second.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 902,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": {
                "operation": {
                    "kind": "identifier",
                    "query": "persistent_receipt_answer",
                    "max_results": 5,
                    "max_tokens": 1_000,
                    "receipt_id": receipt_id
                }
            }
        }
    }));
    let second_response = second.response(Duration::from_secs(10));
    let second_result = &second_response["result"]["structuredContent"];
    assert!(
        second_result["hits"].as_array().is_some_and(Vec::is_empty),
        "{second_response}"
    );
    assert!(
        second_result["meta"]["receipt_suppressed_exact"]
            .as_u64()
            .unwrap_or_default()
            + second_result["meta"]["receipt_suppressed_overlap"]
                .as_u64()
                .unwrap_or_default()
            > 0,
        "{second_response}"
    );
    assert_eq!(second_result["meta"]["receipt_id"], receipt_id);
}

#[test]
fn mcp_query_receipt_created_by_one_process_is_reused_by_another() {
    let root = tempfile::tempdir().expect("temporary repository");
    std::fs::write(
        root.path().join("lib.rs"),
        "pub fn persistent_query_receipt_answer() -> u8 { 42 }\n",
    )
    .expect("write fixture");
    let database = root.path().join("index.sqlite");

    let mut first = McpProcess::spawn(root.path(), &database);
    first.initialize();
    first.send_initialized();
    first.wait_until_ready(Duration::from_secs(30));
    first.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 903,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": {
                "operation": {
                    "kind": "text",
                    "query": "persistent_query_receipt_answer",
                    "all_occurrences": true,
                    "coordinates_only": true,
                    "max_results": 100,
                    "max_tokens": 10_000,
                    "query_receipt": {"kind": "record"}
                }
            }
        }
    }));
    let first_response = first.response(Duration::from_secs(10));
    let first_result = &first_response["result"]["structuredContent"];
    assert_eq!(
        first_result["query_receipt"]["status"], "recorded",
        "{first_response}"
    );
    let receipt_id = first_result["query_receipt"]["receipt_id"]
        .as_str()
        .expect("query receipt id")
        .to_owned();
    first.stop();

    let mut second = McpProcess::spawn(root.path(), &database);
    second.initialize();
    second.send_initialized();
    second.wait_until_ready(Duration::from_secs(30));
    second.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 904,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": {
                "operation": {
                    "kind": "text",
                    "query": "persistent_query_receipt_answer",
                    "all_occurrences": true,
                    "coordinates_only": true,
                    "max_results": 100,
                    "max_tokens": 10_000,
                    "query_receipt": {
                        "kind": "reuse",
                        "receipt_id": receipt_id
                    }
                }
            }
        }
    }));
    let second_response = second.response(Duration::from_secs(10));
    let second_result = &second_response["result"]["structuredContent"];
    assert_eq!(
        second_result["query_receipt"]["status"], "already_covered",
        "{second_response}"
    );
    assert_eq!(second_result["groups"], serde_json::json!([]));
    assert_eq!(second_result["occurrences_returned"], 0);
    assert_eq!(second_result["occurrences_total"], 1);
}

#[test]
fn mcp_receipt_rebase_is_cross_process_and_exact_only() {
    const DIAGNOSTIC_FILTER: &str = "warn,leantoken::services::receipt_rebase=debug,leantoken::services::reconciliation=debug,leantoken::indexer=debug";
    let root = tempfile::tempdir().expect("temporary repository");
    std::fs::write(
        root.path().join("lib.rs"),
        "pub fn cross_process_rebase_answer() -> u8 { 42 }\n",
    )
    .expect("write fixture");
    let database = root.path().join("index.sqlite");

    let mut first = McpProcess::spawn_with_captured_stderr(root.path(), &database, &[]);
    first.initialize();
    first.send_initialized();
    first.wait_until_ready(Duration::from_secs(30));
    first.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 903,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": {
                "operation": {
                    "kind": "identifier",
                    "query": "cross_process_rebase_answer",
                    "max_results": 5,
                    "max_tokens": 1_000
                }
            }
        }
    }));
    let first_response = first.response(Duration::from_secs(10));
    let source_receipt = first_response["result"]["structuredContent"]["meta"]["receipt_id"]
        .as_str()
        .expect("source receipt")
        .to_owned();
    let source_generation =
        first_response["result"]["structuredContent"]["meta"]["repository_generation"]
            .as_u64()
            .expect("source generation");
    first.stop();

    std::fs::write(root.path().join("unrelated.rs"), "fn unrelated() {}\n")
        .expect("write unrelated source");
    let mut second =
        McpProcess::spawn_with_diagnostic_stderr(root.path(), &database, DIAGNOSTIC_FILTER);
    second.initialize();
    second.send_initialized();
    second.wait_until_ready(Duration::from_secs(30));
    second.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 904,
        "method": "tools/call",
        "params": {
            "name": "receipt_rebase",
            "arguments": {
                "receipt_id": source_receipt,
                "consistency": "reconcile_working_tree",
                "max_samples_per_outcome": 4
            }
        }
    }));
    let second_response = second.response(Duration::from_secs(10));
    let rebased = &second_response["result"]["structuredContent"];
    assert_eq!(rebased["counts"]["carried"], 1, "{second_response}");
    assert_eq!(rebased["counts"]["changed"], 0, "{second_response}");
    assert!(
        rebased["meta"]["repository_generation"]
            .as_u64()
            .is_some_and(|generation| generation > source_generation),
        "{second_response}"
    );
    let rebased_receipt = rebased["meta"]["receipt_id"]
        .as_str()
        .expect("rebased receipt")
        .to_owned();
    second.stop();
    let diagnostics = String::from_utf8(second.take_stderr()).expect("UTF-8 diagnostics");
    let mut progress = diagnostics
        .lines()
        .filter(|line| line.contains("receipt rebase progress"));
    for phase in [
        "consistency",
        "worker_admission",
        "load_source",
        "classify",
        "response_budget",
        "persist_receipt",
        "finalize_response",
        "record_savings",
        "complete",
    ] {
        assert!(
            progress.next().is_some_and(|line| line.contains(phase)),
            "missing or out-of-order {phase}: {diagnostics}"
        );
    }
    let mut reconciliation = diagnostics
        .lines()
        .filter(|line| line.contains("reconciliation progress"));
    for phase in ["admission", "operation_lock", "release_operation"] {
        assert!(
            reconciliation
                .next()
                .is_some_and(|line| line.contains(phase)),
            "missing or out-of-order reconciliation {phase}: {diagnostics}"
        );
    }
    assert!(
        diagnostics.lines().any(|line| {
            line.contains("repository reconciliation profile") && line.contains("total_ms")
        }),
        "missing indexer timings: {diagnostics}"
    );
    assert!(
        !diagnostics.contains("pub fn cross_process_rebase_answer"),
        "diagnostics must not include source text"
    );

    let mut third = McpProcess::spawn_with_captured_stderr(root.path(), &database, &[]);
    third.initialize();
    third.send_initialized();
    third.wait_until_ready(Duration::from_secs(30));
    third.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 905,
        "method": "tools/call",
        "params": {
            "name": "search",
            "arguments": {
                "operation": {
                    "kind": "identifier",
                    "query": "cross_process_rebase_answer",
                    "max_results": 5,
                    "max_tokens": 1_000,
                    "receipt_id": rebased_receipt
                }
            }
        }
    }));
    let third_response = third.response(Duration::from_secs(10));
    let third_result = &third_response["result"]["structuredContent"];
    assert!(
        third_result["hits"].as_array().is_some_and(Vec::is_empty),
        "{third_response}"
    );
    assert!(
        third_result["meta"]["receipt_suppressed_exact"]
            .as_u64()
            .unwrap_or_default()
            + third_result["meta"]["receipt_suppressed_overlap"]
                .as_u64()
                .unwrap_or_default()
            > 0,
        "{third_response}"
    );
}
