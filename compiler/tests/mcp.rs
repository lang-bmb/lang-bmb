//! MCP server end to end over stdio. The responses are
//! read with the tests' own JSON reader.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

use common::json::{self, Value};

struct Client {
    child: std::process::Child,
    out: BufReader<std::process::ChildStdout>,
    next: u64,
}

impl Client {
    fn start(root: &std::path::Path) -> Client {
        Client::start_with(root, &[])
    }

    fn start_with(root: &std::path::Path, flags: &[&str]) -> Client {
        let mut child = Command::new(common::bmb())
            .arg("mcp")
            .args(flags)
            .arg(root.to_str().unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        Client {
            child,
            out,
            next: 1,
        }
    }

    fn send(&mut self, text: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{text}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: &str) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(&format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"{method}\",\"params\":{params}}}"
        ));
        let mut line = String::new();
        self.out.read_line(&mut line).unwrap();
        let v = json::parse(&line).unwrap();
        assert_eq!(v.get("id").and_then(Value::as_i64), Some(id as i64));
        v
    }

    /// Calls a tool; returns (text, is_error).
    fn tool(&mut self, name: &str, args: &str) -> (String, bool) {
        let v = self.request(
            "tools/call",
            &format!("{{\"name\":\"{name}\",\"arguments\":{args}}}"),
        );
        let r = v.get("result").expect("result");
        let text = match r.get("content") {
            Some(Value::Array(items)) => items[0]
                .get("text")
                .and_then(Value::as_str)
                .unwrap()
                .to_string(),
            _ => panic!("no content"),
        };
        (text, r.get("isError") == Some(&Value::Bool(true)))
    }
}

fn q(s: &str) -> String {
    Value::Str(s.to_string()).to_json()
}

#[test]
fn agent_session_over_mcp() {
    let root = std::env::temp_dir().join(format!("bmb-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mut c = Client::start(&root);

    let init = c.request("initialize", r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}"#);
    assert_eq!(
        init.get("result")
            .unwrap()
            .get("serverInfo")
            .unwrap()
            .get("name")
            .unwrap()
            .as_str(),
        Some("bmb")
    );
    c.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);

    let tools = c.request("tools/list", "{}");
    let Value::Array(list) = tools.get("result").unwrap().get("tools").unwrap() else {
        panic!()
    };
    let names: Vec<&str> = list
        .iter()
        .map(|t| t.get("name").unwrap().as_str().unwrap())
        .collect();
    for n in [
        "query",
        "map",
        "verify",
        "build",
        "tx_begin",
        "tx_put",
        "tx_commit",
        "tx_abort",
    ] {
        assert!(names.contains(&n), "{n}");
    }

    // Write a program through a transaction.
    let (t, err) = c.tool("tx_begin", "{}");
    assert!(!err && t.contains("\"tx\":1"));
    c.tool(
        "tx_unit",
        &format!("{{\"tx\":1,\"path\":\"calc\",\"summary\":{}}}", q("calc")),
    );
    let bad = "#[effects(pure)]\nfn twice(x: i64) -> bool { x }";
    c.tool(
        "tx_put",
        &format!("{{\"tx\":1,\"unit\":\"calc\",\"code\":{}}}", q(bad)),
    );
    let (t, err) = c.tool("tx_commit", "{\"tx\":1}");
    assert!(
        err && t.contains("E0401") && t.contains("\"committed\":false"),
        "{t}"
    );
    assert!(
        !root.join("src").exists(),
        "rejected commit must write nothing"
    );

    c.tool("tx_begin", "{}");
    c.tool(
        "tx_unit",
        &format!("{{\"tx\":2,\"path\":\"calc\",\"summary\":{}}}", q("calc")),
    );
    let good = "#[effects(pure)]\nfn twice(x: i64) -> i64 { x.wrapping_mul(2) }";
    c.tool(
        "tx_put",
        &format!("{{\"tx\":2,\"unit\":\"calc\",\"code\":{}}}", q(good)),
    );
    c.tool(
        "tx_unit",
        &format!("{{\"tx\":2,\"path\":\"app\",\"summary\":{}}}", q("entry")),
    );
    let main = "#[effects(io)]\nfn main() -> () { print_i64(calc::twice(21)) }";
    c.tool(
        "tx_put",
        &format!("{{\"tx\":2,\"unit\":\"app\",\"code\":{}}}", q(main)),
    );
    let (t, err) = c.tool("tx_commit", "{\"tx\":2}");
    assert!(!err, "{t}");
    assert!(
        t.contains("\"changed\":[\"app::main\",\"calc::twice\"]"),
        "{t}"
    );

    // Read back through the maps only.
    let (t, _) = c.tool("query", "{\"name\":\"surface\",\"args\":[\"calc::twice\"]}");
    assert!(
        t.contains("\"signature\":\"fn twice(x: i64) -> i64\""),
        "{t}"
    );
    let (t, _) = c.tool(
        "query",
        "{\"name\":\"edges\",\"args\":[\"calc::twice\",\"in\"]}",
    );
    assert!(t.contains("\"from\":\"app::main\""), "{t}");

    // Prove and build; the binary prints 42.
    let (t, err) = c.tool("verify", "{}");
    assert!(!err, "{t}");
    let (t, err) = c.tool("build", "{\"name\":\"app\"}");
    assert!(!err, "{t}");
    let run = Command::new(root.join("target/app")).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&run.stdout), "42\n");

    // A stale transaction cannot overwrite newer work.
    c.tool("tx_begin", "{}");
    c.tool("tx_begin", "{}");
    c.tool(
        "tx_put",
        &format!(
            "{{\"tx\":4,\"unit\":\"calc\",\"code\":{}}}",
            q("#[effects(pure)]\nfn one() -> i64 { 1 }")
        ),
    );
    let (_, err) = c.tool("tx_commit", "{\"tx\":4}");
    assert!(!err);
    let (t, err) = c.tool("tx_commit", "{\"tx\":3}");
    assert!(err && t.contains("workspace changed"), "{t}");

    // Unknown methods are JSON-RPC errors.
    let v = c.request("no/such", "{}");
    assert!(v.get("error").is_some());

    drop(c.child.stdin.take());
    c.child.wait().unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

fn temp_root(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("bmb-mcp-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn snapshot(root: &std::path::Path) -> Vec<(String, String)> {
    // The workspace's source files (`src/*.bmb`), by path.
    let Ok(dir) = std::fs::read_dir(root.join("src")) else {
        return Vec::new();
    };
    let mut v: Vec<(String, String)> = dir
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "bmb"))
        .map(|p| {
            (
                p.display().to_string(),
                std::fs::read_to_string(&p).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

/// Commits one transaction of (tool, args) steps; panics unless it commits.
fn commit_ok(c: &mut Client, steps: &[(&str, String)]) {
    let (t, err) = c.tool("tx_begin", "{}");
    assert!(!err, "{t}");
    let id = json::parse(&t)
        .unwrap()
        .get("tx")
        .unwrap()
        .as_i64()
        .unwrap();
    for (tool, args) in steps {
        let (t, err) = c.tool(tool, &format!("{{\"tx\":{id},{args}}}"));
        assert!(!err, "{t}");
    }
    let (t, err) = c.tool("tx_commit", &format!("{{\"tx\":{id}}}"));
    assert!(!err, "{t}");
}

/// Error paths of the tools: each is a tool error
/// (`isError: true`) with a reason, and none changes the workspace.
#[test]
fn tool_errors_over_mcp() {
    let root = temp_root("errors");
    let mut c = Client::start(&root);

    // Unknown tool, missing arguments, unknown or closed transactions.
    let (t, err) = c.tool("teleport", "{}");
    assert!(err && t.contains("unknown tool"), "{t}");
    let (t, err) = c.tool("query", "{}");
    assert!(err && t.contains("missing `name`"), "{t}");
    let (t, err) = c.tool("tx_put", "{\"unit\":\"a\",\"code\":\"\"}");
    assert!(err && t.contains("missing `tx`"), "{t}");
    let (t, err) = c.tool("tx_commit", "{}");
    assert!(err && t.contains("missing `tx`"), "{t}");
    let (t, err) = c.tool("build", "{}");
    assert!(err && t.contains("missing `name`"), "{t}");
    for tool in ["tx_unit", "tx_put", "tx_remove", "tx_remove_unit"] {
        let (t, err) = c.tool(
            tool,
            "{\"tx\":99,\"path\":\"a\",\"summary\":\"s\",\"unit\":\"a\",\"code\":\"\",\"def\":\"a::f\"}",
        );
        assert!(err && t.contains("no open transaction 99"), "{tool}: {t}");
    }
    let (t, err) = c.tool("tx_unit", "{\"tx\":99,\"path\":\"a\"}");
    assert!(err && t.contains("missing `summary`"), "{t}");
    for tool in ["tx_commit", "tx_abort"] {
        let (t, err) = c.tool(tool, "{\"tx\":99}");
        assert!(err && t.contains("no open transaction 99"), "{tool}: {t}");
    }

    // Abort discards; the id is closed afterwards.
    let (t, _) = c.tool("tx_begin", "{}");
    assert!(t.contains("\"tx\":1"), "{t}");
    c.tool("tx_unit", "{\"tx\":1,\"path\":\"gone\",\"summary\":\"s\"}");
    let (t, err) = c.tool("tx_abort", "{\"tx\":1}");
    assert!(!err && t.contains("\"aborted\":true"), "{t}");
    let (t, err) = c.tool("tx_commit", "{\"tx\":1}");
    assert!(err && t.contains("no open transaction 1"), "{t}");
    assert!(!root.join("src").exists());

    // A program without `main`, then one that is not fully proved.
    let lib = "#[effects(pure)]\nfn inc(x: i64) -> i64 { x.wrapping_add(1) }";
    commit_ok(
        &mut c,
        &[
            ("tx_unit", "\"path\":\"lib\",\"summary\":\"s\"".into()),
            ("tx_put", format!("\"unit\":\"lib\",\"code\":{}", q(lib))),
        ],
    );
    // An `impl` block with no function writes nothing: the commit is
    // rejected rather than dropping it (ADR-0074 §4).
    let (t, _) = c.tool("tx_begin", "{}");
    let id = json::parse(&t)
        .unwrap()
        .get("tx")
        .unwrap()
        .as_i64()
        .unwrap();
    let mixed = format!("impl Q {{ }}\n\n{lib}");
    let (t, err) = c.tool(
        "tx_put",
        &format!("{{\"tx\":{id},\"unit\":\"lib\",\"code\":{}}}", q(&mixed)),
    );
    assert!(!err, "{t}");
    let (t, err) = c.tool("tx_commit", &format!("{{\"tx\":{id}}}"));
    assert!(
        err && t.contains("`impl Q { }` contains no definition")
            && t.contains("\"committed\":false"),
        "{t}"
    );

    let (t, err) = c.tool("build", "{\"name\":\"app\"}");
    assert!(err && t.contains("build refused: no `main`"), "{t}");
    for bad in ["../x", ".x", "a/b", "a\\\\b", "", ".."] {
        let (t, err) = c.tool("build", &format!("{{\"name\":\"{bad}\"}}"));
        assert!(err && t.contains("plain file name"), "{bad}: {t}");
    }
    assert!(!root.join("target").exists());
    assert!(!root.join("x").exists());

    let main = "#[effects(io)]\nfn main() -> () { print_i64(lib::dec(1)) }";
    let dec = "#[effects(pure)]\nfn dec(x: i64) -> i64 { x - 1 }";
    commit_ok(
        &mut c,
        &[
            ("tx_put", format!("\"unit\":\"lib\",\"code\":{}", q(dec))),
            ("tx_unit", "\"path\":\"app\",\"summary\":\"s\"".into()),
            ("tx_put", format!("\"unit\":\"app\",\"code\":{}", q(main))),
        ],
    );
    let (t, err) = c.tool("verify", "{}");
    assert!(
        err && t.contains("E0803") && t.contains("\"status\":\"failed\""),
        "{t}"
    );
    let (t, err) = c.tool("build", "{\"name\":\"app\"}");
    assert!(err && t.contains("build refused: not fully proved"), "{t}");
    assert!(!root.join("target/app").exists());

    // Maps by level.
    let (l0, err) = c.tool("map", "{\"level\":\"L0\"}");
    assert!(!err && l0.contains("\"path\":\"lib::dec\""), "{l0}");
    let (l2, err) = c.tool("map", "{\"level\":\"L2\"}");
    assert!(
        !err && l2.contains("\"from\":\"app::main\",\"to\":\"lib::dec\""),
        "{l2}"
    );
    assert_ne!(l0, l2);
    let (t, err) = c.tool("map", "{\"level\":\"L9\"}");
    assert!(err, "{t}");

    // Removal through transactions: a definition still called is a type
    // error, removing the caller first works, and missing targets are errors.
    let before = snapshot(&root);
    let (t, _) = c.tool("tx_begin", "{}");
    let id = json::parse(&t)
        .unwrap()
        .get("tx")
        .unwrap()
        .as_i64()
        .unwrap();
    c.tool(
        "tx_remove",
        &format!("{{\"tx\":{id},\"def\":\"lib::dec\"}}"),
    );
    let (t, err) = c.tool("tx_commit", &format!("{{\"tx\":{id}}}"));
    assert!(
        err && t.contains("E0304") && t.contains("\"committed\":false"),
        "{t}"
    );
    assert_eq!(snapshot(&root), before);
    let (t, _) = c.tool("tx_begin", "{}");
    let id = json::parse(&t)
        .unwrap()
        .get("tx")
        .unwrap()
        .as_i64()
        .unwrap();
    c.tool(
        "tx_remove",
        &format!("{{\"tx\":{id},\"def\":\"lib::nope\"}}"),
    );
    c.tool(
        "tx_remove_unit",
        &format!("{{\"tx\":{id},\"path\":\"nope\"}}"),
    );
    let (t, err) = c.tool("tx_commit", &format!("{{\"tx\":{id}}}"));
    assert!(
        err && t.contains("no definition `lib::nope`") && t.contains("no unit `nope`"),
        "{t}"
    );
    assert_eq!(snapshot(&root), before);
    commit_ok(
        &mut c,
        &[
            ("tx_remove_unit", "\"path\":\"app\"".into()),
            ("tx_remove", "\"def\":\"lib::dec\"".into()),
        ],
    );
    let files = snapshot(&root);
    assert_eq!(files.len(), 1);
    assert!(files[0].0.ends_with("lib.bmb") && !files[0].1.contains("fn dec"));

    // Path traversal and bad `put` code are rejected at commit.
    let before = snapshot(&root);
    for steps in [
        vec![(
            "tx_unit",
            "\"path\":\"../../evil\",\"summary\":\"s\"".to_string(),
        )],
        vec![("tx_put", format!("\"unit\":\"lib\",\"code\":{}", q("")))],
        vec![(
            "tx_put",
            format!(
                "\"unit\":\"lib\",\"code\":{}",
                q("#[summary(\"x\")]\nmod inner {\n#[effects(pure)]\nfn f() -> i64 { 1 }\n}")
            ),
        )],
    ] {
        let (t, _) = c.tool("tx_begin", "{}");
        let id = json::parse(&t)
            .unwrap()
            .get("tx")
            .unwrap()
            .as_i64()
            .unwrap();
        for (tool, args) in &steps {
            c.tool(tool, &format!("{{\"tx\":{id},{args}}}"));
        }
        let (t, err) = c.tool("tx_commit", &format!("{{\"tx\":{id}}}"));
        assert!(err && t.contains("\"committed\":false"), "{t}");
        assert_eq!(snapshot(&root), before);
    }
    assert!(!root.parent().unwrap().join("evil.bmb").exists());

    // The server survives malformed and deeply nested input.
    c.send(&"[".repeat(200_000));
    let mut line = String::new();
    c.out.read_line(&mut line).unwrap();
    assert!(
        line.contains("-32700") && line.contains("nesting"),
        "{line}"
    );
    let v = c.request("ping", "{}");
    assert!(v.get("result").is_some());

    drop(c.child.stdin.take());
    assert!(c.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&root);
}

/// Valid JSON that is not a request object, and a request without `method`,
/// are answered with JSON-RPC "invalid request" (-32600) instead of silence,
/// which left the client waiting (found by the session fuzzer).
#[test]
fn invalid_requests_get_an_error_response() {
    let root = temp_root("invalid");
    let mut c = Client::start(&root);
    for (line, id) in [
        ("\"str\"", "null"),
        ("42", "null"),
        ("[1,2]", "null"),
        ("[]", "null"),
        ("{\"jsonrpc\":\"2.0\",\"id\":7}", "7"),
        ("{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":3}", "8"),
    ] {
        c.send(line);
        let mut out = String::new();
        c.out.read_line(&mut out).unwrap();
        let v = json::parse(&out).unwrap();
        assert_eq!(v.get("id").unwrap().to_json(), id, "{line}: {out}");
        assert_eq!(
            v.get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_i64),
            Some(-32600),
            "{line}: {out}"
        );
    }
    // A notification without `method` still gets no answer; the next request does.
    c.send("{\"jsonrpc\":\"2.0\"}");
    let v = c.request("ping", "{}");
    assert!(v.get("result").is_some());
    drop(c.child.stdin.take());
    assert!(c.child.wait().unwrap().success());
    let _ = std::fs::remove_dir_all(&root);
}

/// Threat model of the MCP surface (docs/mcp-threat-model.md):
/// a workspace made by someone else cannot make the tools read or write
/// outside it through symbolic links, transactions are capped, and text from
/// the workspace stays data inside one response line.
#[cfg(unix)]
#[test]
fn untrusted_workspace_cannot_reach_outside() {
    use std::os::unix::fs::symlink;
    let base = temp_root("threats");
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("victim.txt"), "secret\n").unwrap();
    std::fs::write(outside.join("keep.bmb"), "precious\n").unwrap();
    let unit = "#[summary(\"a\")]\nmod a {\n    #[effects(pure)]\n    fn f(x: i64) -> i64 {\n        x\n    }\n}\n";
    let put = (
        "tx_put",
        format!(
            "\"unit\":\"a\",\"code\":{}",
            q("#[effects(pure)]\nfn g(x: i64) -> i64 {\n    x\n}")
        ),
    );
    let untouched = |what: &str| {
        assert_eq!(
            std::fs::read_to_string(outside.join("victim.txt")).unwrap(),
            "secret\n",
            "{what}"
        );
        assert_eq!(
            std::fs::read_to_string(outside.join("keep.bmb")).unwrap(),
            "precious\n",
            "{what}"
        );
    };

    // A planted temporary file is replaced, not followed (it overwrote the
    // target before the fix).
    let ws = base.join("planted");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/a.bmb"), unit).unwrap();
    symlink(outside.join("victim.txt"), ws.join("src/.a.bmb.tmp")).unwrap();
    let mut c = Client::start(&ws);
    commit_ok(&mut c, std::slice::from_ref(&put));
    untouched("planted temporary file");
    assert!(
        !std::fs::symlink_metadata(ws.join("src/a.bmb"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        std::fs::read_to_string(ws.join("src/a.bmb"))
            .unwrap()
            .contains("fn g(")
    );

    // At most 64 open transactions (each holds a copy of the files,
    // `mcp::MAX_OPEN_TXS`).
    for _ in 0..64 {
        assert!(!c.tool("tx_begin", "{}").1);
    }
    let (t, err) = c.tool("tx_begin", "{}");
    assert!(err && t.contains("too many open transactions"), "{t}");
    assert!(!c.tool("tx_abort", "{\"tx\":2}").1);
    assert!(!c.tool("tx_begin", "{}").1);

    // Workspace text is data: a summary that looks like a protocol message
    // stays inside one response line.
    let (t, err) = c.tool("query", "{\"name\":\"units\"}");
    assert!(!err, "{t}");
    let tricky = "x\\\"}\\n{\\\"jsonrpc\\\":\\\"2.0\\\",\\\"id\\\":99}";
    let (t, _) = c.tool(
        "tx_unit",
        &format!("{{\"tx\":3,\"path\":\"b\",\"summary\":\"{tricky}\"}}"),
    );
    assert!(t.contains("\"ops\""), "{t}");
    let _ = c.tool("tx_commit", "{\"tx\":3}");
    let (t, _) = c.tool("query", "{\"name\":\"units\"}");
    assert!(!t.contains("\"id\":99}\n"), "{t}");

    // A commit after another writer changed the files is refused (T10).
    let (t, err) = c.tool("tx_begin", "{}");
    assert!(!err, "{t}");
    let id = json::parse(&t)
        .unwrap()
        .get("tx")
        .unwrap()
        .as_i64()
        .unwrap();
    let before = std::fs::read_to_string(ws.join("src/a.bmb")).unwrap();
    std::fs::write(ws.join("src/a.bmb"), before.replace("fn g(", "fn h(")).unwrap();
    let (t, err) = c.tool("tx_commit", &format!("{{\"tx\":{id}}}"));
    assert!(err && t.contains("workspace changed since tx_begin"), "{t}");
    drop(c);

    // Links in place of the directories and files the tools use.
    let cases: [(&str, &str, &str, &str); 4] = [
        ("src-link", "src", "query", "{\"name\":\"units\"}"),
        ("cache-link", ".bmb-cache", "verify", "{}"),
        ("target-link", "target", "build", "{\"name\":\"x\"}"),
        ("unit-link", "src/b.bmb", "query", "{\"name\":\"units\"}"),
    ];
    for (name, link, tool, args) in cases {
        let ws = base.join(name);
        std::fs::create_dir_all(ws.join("src")).unwrap();
        if link == "src" {
            std::fs::remove_dir(ws.join("src")).unwrap();
            symlink(&outside, ws.join("src")).unwrap();
        } else {
            std::fs::write(ws.join("src/a.bmb"), unit).unwrap();
            let target = if link.ends_with(".bmb") {
                outside.join("keep.bmb")
            } else {
                outside.clone()
            };
            symlink(target, ws.join(link)).unwrap();
        }
        let mut c = Client::start(&ws);
        let (t, err) = c.tool(tool, args);
        assert!(err && t.contains("symbolic link"), "{name}: {t}");
        let (t, err) = c.tool("tx_begin", "{}");
        assert!(err && t.contains("symbolic link"), "{name}: {t}");
        drop(c);
        untouched(name);
    }
    let _ = std::fs::remove_dir_all(&base);
}

/// `write`: one call creates the unit, puts the definitions,
/// commits and proves; a rejected write changes nothing; a proof failure is a
/// tool error after the commit, with its counterexample.
#[test]
fn write_tool_commits_and_proves_in_one_call() {
    let root = temp_root("write");
    // Without the flag the tool list is the frozen one and `write` is unknown.
    let mut plain = Client::start(&root);
    let tools = plain.request("tools/list", "{}").to_json();
    assert!(!tools.contains("\"write\""), "{tools}");
    let (t, err) = plain.tool("write", "{\"unit\":\"calc\"}");
    assert!(err && t.contains("unknown tool"), "{t}");
    let mut c = Client::start_with(&root, &["--write-tool"]);
    c.request("initialize", r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}"#);
    assert!(
        c.request("tools/list", "{}")
            .to_json()
            .contains("\"write\"")
    );

    // A type error: nothing is written.
    let bad = "#[effects(pure)]\nfn twice(x: i64) -> bool { x }";
    let (t, err) = c.tool(
        "write",
        &format!(
            "{{\"unit\":\"calc\",\"summary\":{},\"code\":{}}}",
            q("calc"),
            q(bad)
        ),
    );
    assert!(
        err && t.contains("E0401") && t.contains("\"committed\":false"),
        "{t}"
    );
    assert!(
        snapshot(&root).is_empty(),
        "a rejected write must write nothing"
    );

    // Unit, definitions and proof in one call.
    let good = "spec fn small(x: i64) -> bool { -1000 <= x && x <= 1000 }\n\n#[effects(pure)]\n#[uses(small)]\nfn twice(x: i64) -> i64\n    requires small(x),\n{\n    x + x\n}";
    let (t, err) = c.tool(
        "write",
        &format!(
            "{{\"unit\":\"calc\",\"summary\":{},\"code\":{}}}",
            q("calc"),
            q(good)
        ),
    );
    assert!(!err, "{t}");
    assert!(t.starts_with("{\"committed\":true"), "{t}");
    assert!(
        t.contains("\"def\":\"calc::twice\",\"status\":\"verified\""),
        "{t}"
    );

    // A type and its `impl` with the functions commit and prove in one call
    // (ADR-0074; they were once rejected, and before that dropped).
    let mixed = "struct P { x: i64 }\n\nimpl P {\n    #[effects(pure)]\n    fn get(self: &P) -> i64 { self.x }\n}\n\n#[effects(pure)]\nfn one() -> i64 { 1 }";
    let (t, err) = c.tool(
        "write",
        &format!("{{\"unit\":\"calc\",\"code\":{}}}", q(mixed)),
    );
    assert!(
        !err && t.starts_with(
            "{\"committed\":true,\"changed\":[\"calc::P\",\"calc::P::get\",\"calc::one\"]"
        ) && t.contains("\"def\":\"calc::P::get\",\"status\":\"verified\""),
        "{t}"
    );

    // A definition that does not prove is committed, and the call says why.
    let weak = "#[effects(pure)]\nfn thrice(x: i64) -> i64 {\n    x + x + x\n}";
    let (t, err) = c.tool(
        "write",
        &format!("{{\"unit\":\"calc\",\"code\":{}}}", q(weak)),
    );
    assert!(
        err && t.contains("\"committed\":true") && t.contains("counterexample"),
        "{t}"
    );
    assert!(
        snapshot(&root)
            .iter()
            .any(|(_, text)| text.contains("fn thrice"))
    );

    // Removing it in the same kind of call proves the workspace again.
    let (t, err) = c.tool("write", "{\"unit\":\"calc\",\"remove\":[\"calc::thrice\"]}");
    assert!(!err && t.contains("\"removed\":[\"calc::thrice\"]"), "{t}");
    let (t, err) = c.tool("write", "{\"unit\":\"calc\"}");
    assert!(err && t.contains("nothing to write"), "{t}");
    let _ = std::fs::remove_dir_all(&root);
}

/// The file diff surface (`--file-tools`, ADR-0073): a
/// unified diff creates, edits and deletes unit files, then the call commits
/// and proves; a diff that does not apply, or a result with a type error or a
/// file holding another unit, writes nothing; the stored file is the normal
/// form and the call says when that differs from the diff's text.
#[test]
fn a_slice_of_an_impl_function_writes_back_as_it_is() {
    // ADR-0182: what `slice` shows of an `impl` function is the function
    // inside its block's head, the text `write` takes.
    let root = temp_root("slice-impl");
    let mut c = Client::start_with(&root, &["--write-tool", "--compact"]);
    c.request("initialize", r#"{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}"#);
    let code = "struct Acc { n: u32 }\n\nimpl Acc {\n    #[effects(pure)]\n    fn get(self: &Acc) -> u32 { self.n }\n\n    #[effects(pure)]\n    fn zero(self: &Acc) -> bool { self.n == 0 }\n}\n\nstruct Pair<T> { a: T, b: T }\n\nimpl<T: Copy> Pair<T> {\n    #[effects(pure)]\n    fn first(self: &Pair<T>) -> T { self.a }\n}";
    let (t, err) = c.tool(
        "write",
        &format!(
            "{{\"unit\":\"calc\",\"summary\":{},\"code\":{}}}",
            q("calc"),
            q(code)
        ),
    );
    assert!(!err && t.contains("\"committed\":true"), "{t}");
    let before = snapshot(&root);
    for (path, head) in [
        ("calc::Acc::get", "impl Acc {\n"),
        ("calc::Acc::zero", "impl Acc {\n"),
        ("calc::Pair::first", "impl<T: Copy> Pair<T> {\n"),
    ] {
        let (t, err) = c.tool(
            "query",
            &format!("{{\"name\":\"slice\",\"args\":[{}]}}", q(path)),
        );
        assert!(!err, "{t}");
        // The definition's text: after its `// PATH` line, up to the next one.
        let shown = t.strip_prefix(&format!("// {path}\n")).expect(&t);
        let shown = &shown[..shown.find("\n// ").map_or(shown.len(), |k| k + 1)];
        assert!(shown.starts_with(head), "{shown}");
        let (t, err) = c.tool(
            "write",
            &format!("{{\"unit\":\"calc\",\"code\":{}}}", q(shown)),
        );
        assert!(!err && t.contains("\"committed\":true"), "{path}: {t}");
        // The other functions of the block stay.
        assert_eq!(snapshot(&root), before, "{path}");
    }
    // A method written outside its block is told where it goes.
    let (t, err) = c.tool(
        "write",
        &format!(
            "{{\"unit\":\"calc\",\"code\":{}}}",
            q("#[effects(pure)]\nfn get(self: &Acc) -> u32 { self.n }")
        ),
    );
    assert!(
        err && t.contains("E0310") && t.contains("write the function inside `impl Acc { .. }`"),
        "{t}"
    );
    drop(c.child.stdin.take());
    c.child.wait().unwrap();
}

#[test]
fn file_tools_edit_by_unified_diff() {
    let root = temp_root("file-tools");
    for flags in [&[][..], &["--write-tool"][..]] {
        let mut c = Client::start_with(&root, flags);
        let tools = c.request("tools/list", "{}").to_json();
        assert!(!tools.contains("\"edit_file\"") && !tools.contains("\"read_file\""));
        let (t, err) = c.tool("edit_file", "{\"diff\":\"\"}");
        assert!(err && t.contains("unknown tool"), "{t}");
    }
    let mut c = Client::start_with(&root, &["--file-tools"]);
    let tools = c.request("tools/list", "{}").to_json();
    assert!(
        tools.contains("\"edit_file\"") && !tools.contains("\"write\""),
        "{tools}"
    );
    let edit =
        |c: &mut Client, diff: &str| c.tool("edit_file", &format!("{{\"diff\":{}}}", q(diff)));

    // A type error: nothing is written, positions are the diff's file.
    let create = "--- /dev/null\n+++ b/src/calc.bmb\n@@ -0,0 +1,7 @@\n+#[summary(\"calc\")]\n+mod calc {\n+    #[effects(pure)]\n+    fn twice(x: i64) -> bool {\n+        x\n+    }\n+}\n";
    let (t, err) = edit(&mut c, create);
    assert!(
        err && t.contains("E0401") && t.contains("\"file\":\"src/calc.bmb\",\"line\":5"),
        "{t}"
    );
    assert!(
        snapshot(&root).is_empty(),
        "a rejected diff must write nothing"
    );
    // A file must hold the unit its name says.
    let (t, err) = edit(&mut c, &create.replace("b/src/calc.bmb", "b/src/other.bmb"));
    assert!(
        err && t.contains("src/other.bmb must hold exactly one top-level unit, `mod other`"),
        "{t}"
    );

    // Created, committed and proved; the extra blank line is normalized away.
    let good = "--- /dev/null\n+++ b/src/calc.bmb\n@@ -0,0 +1,9 @@\n+#[summary(\"calc\")]\n+mod calc {\n+    #[effects(pure)]\n+    fn twice(x: i64) -> i64 {\n+        let y: i64 = x % 1000;\n+\n+        y + y\n+    }\n+}\n";
    let (t, err) = edit(&mut c, good);
    assert!(!err, "{t}");
    assert!(t.starts_with("{\"committed\":true,\"changed\":[\"calc::twice\"],\"removed\":[],\"reformatted\":[\"src/calc.bmb\"]}"), "{t}");
    assert!(
        t.contains("\"def\":\"calc::twice\",\"status\":\"verified\""),
        "{t}"
    );
    let (file, err) = c.tool("read_file", "{\"path\":\"src/calc.bmb\"}");
    assert!(
        !err && file.contains("        let y: i64 = x % 1000;\n        y + y\n"),
        "{file}"
    );
    let (t, err) = c.tool("read_file", "{\"path\":\"src/nope.bmb\"}");
    assert!(err && t.contains("the files are: src/calc.bmb"), "{t}");

    // A hunk that does not match the file is refused and says why.
    let (t, err) = edit(
        &mut c,
        "--- a/src/calc.bmb\n+++ b/src/calc.bmb\n@@ -5,2 +5,2 @@\n-        y * y\n+        y\n",
    );
    assert!(
        err && t.contains("`        y * y` is not in the file"),
        "{t}"
    );
    // An edit that does not prove is committed, with its counterexample;
    // wrong counts are recounted.
    let (t, err) = edit(
        &mut c,
        "--- a/src/calc.bmb\n+++ b/src/calc.bmb\n@@ -5,99 +5,1 @@\n         let y: i64 = x % 1000;\n-        y + y\n+        y * 9223372036854775807\n",
    );
    assert!(
        err && t.contains("\"committed\":true") && t.contains("counterexample"),
        "{t}"
    );
    assert!(!t.contains("reformatted"), "{t}");
    // Deleting the file removes the unit.
    let (t, err) = edit(&mut c, "--- a/src/calc.bmb\n+++ /dev/null\n");
    assert!(!err && t.contains("\"removed\":[\"calc::twice\"]"), "{t}");
    assert!(snapshot(&root).is_empty());
    let _ = std::fs::remove_dir_all(&root);
}

/// The JSON AST surface (`--ast-tools`, ADR-0073): the tree
/// is read at a pointer and edited by a JSON Patch, then committed and
/// proved; a bad patch or tree writes nothing, and diagnostics point into
/// the tree (`at`) instead of a text position.
#[test]
fn ast_tools_edit_by_json_patch() {
    let root = temp_root("ast-tools");
    let mut plain = Client::start_with(&root, &["--write-tool"]);
    assert!(
        !plain
            .request("tools/list", "{}")
            .to_json()
            .contains("\"edit_ast\"")
    );
    let mut c = Client::start_with(&root, &["--ast-tools"]);
    let tools = c.request("tools/list", "{}").to_json();
    assert!(
        tools.contains("\"read_ast\"") && tools.contains("\"edit_ast\""),
        "{tools}"
    );
    let (t, err) = c.tool("read_ast", "{}");
    assert!(!err && t == "{}", "{t}");

    let int = |v: i64| format!("{{\"kind\":\"int\",\"value\":{v}}}");
    let ty = |k: &str| format!("{{\"kind\":\"{k}\"}}");
    let twice = |ret: &str| {
        format!(
            "{{\"kind\":\"fn\",\"effects\":[\"pure\"],\"params\":[{{\"name\":\"x\",\"ty\":{}}}],\"ret\":{{\"ty\":{}}},\"body\":{{\"stmts\":[{{\"kind\":\"let\",\"name\":\"y\",\"ty\":{},\"init\":{{\"kind\":\"binary\",\"op\":\"%\",\"lhs\":{{\"kind\":\"var\",\"name\":\"x\"}},\"rhs\":{}}}}}],\"tail\":{{\"kind\":\"binary\",\"op\":\"+\",\"lhs\":{{\"kind\":\"var\",\"name\":\"y\"}},\"rhs\":{{\"kind\":\"var\",\"name\":\"y\"}}}}}}}}",
            ty("i64"),
            ty(ret),
            ty("i64"),
            int(1000)
        )
    };
    let unit = |f: &str| format!("{{\"summary\":\"calc\",\"fns\":{{\"twice\":{f}}}}}");
    let edit = |c: &mut Client, patch: &str| c.tool("edit_ast", &format!("{{\"patch\":{patch}}}"));

    // A type error: nothing is written, and the diagnostic names the node.
    let (t, err) = edit(
        &mut c,
        &format!(
            "[{{\"op\":\"add\",\"path\":\"/calc\",\"value\":{}}}]",
            unit(&twice("bool"))
        ),
    );
    assert!(
        err && t.contains("\"code\":\"E0401\"")
            && t.contains("\"at\":\"/calc/fns/twice/body/tail\""),
        "{t}"
    );
    assert!(!t.contains("\"line\""), "{t}");
    assert!(
        snapshot(&root).is_empty(),
        "a rejected patch must write nothing"
    );
    // A tree that is not one, and a patch that does not apply.
    let (t, err) = edit(
        &mut c,
        &format!(
            "[{{\"op\":\"add\",\"path\":\"/calc\",\"value\":{}}}]",
            unit(&twice("i65"))
        ),
    );
    assert!(
        err && t.contains("/calc/fns/twice/ret/ty: unknown type kind `i65`"),
        "{t}"
    );
    let (t, err) = edit(&mut c, "[{\"op\":\"remove\",\"path\":\"/calc\"}]");
    assert!(
        err && t.contains("operation 0: remove `/calc`: no such member"),
        "{t}"
    );
    // A keyword where a name goes does not print as itself.
    let (t, err) = edit(
        &mut c,
        &format!(
            "[{{\"op\":\"add\",\"path\":\"/calc\",\"value\":{}}}]",
            unit(&twice("i64")).replace("\"name\":\"y\"", "\"name\":\"loop\"")
        ),
    );
    assert!(err, "{t}");
    assert!(snapshot(&root).is_empty());
    // A tree whose text parses back as another tree says what it becomes:
    // an `if` statement at the end of a block is the block's value.
    let last_if = "{\"kind\":\"fn\",\"effects\":[\"pure\"],\"ret\":{\"ty\":{\"kind\":\"unit\"}},\"body\":{\"stmts\":[{\"kind\":\"expr\",\"expr\":{\"kind\":\"if\",\"cond\":{\"kind\":\"bool\",\"value\":true},\"then\":{}}}]}}";
    let (t, err) = edit(
        &mut c,
        &format!(
            "[{{\"op\":\"add\",\"path\":\"/calc\",\"value\":{}}}]",
            unit(last_if)
        ),
    );
    assert!(
        err && t.starts_with("/calc/fns/twice/body: this part of the tree has no text of its own: it prints and parses back as {\"tail\":{\"kind\":\"if\""),
        "{t}"
    );
    assert!(snapshot(&root).is_empty());

    // Unit, function and proof in one call; the patch may come as JSON text.
    let patch = format!(
        "[{{\"op\":\"add\",\"path\":\"/calc\",\"value\":{}}}]",
        unit(&twice("i64"))
    );
    let (t, err) = c.tool("edit_ast", &format!("{{\"patch\":{}}}", q(&patch)));
    assert!(!err, "{t}");
    assert!(
        t.starts_with("{\"committed\":true,\"changed\":[\"calc::twice\"],\"removed\":[]}"),
        "{t}"
    );
    let (t, err) = c.tool("read_ast", "{\"path\":\"/calc/fns/twice/body/tail/op\"}");
    assert!(!err && t == "\"+\"", "{t}");

    // A node replaced in place; a proof failure points at the node.
    let (t, err) = edit(
        &mut c,
        &format!(
            "[{{\"op\":\"test\",\"path\":\"/calc/fns/twice/body/tail/op\",\"value\":\"+\"}},{{\"op\":\"replace\",\"path\":\"/calc/fns/twice/body/tail/rhs\",\"value\":{}}}]",
            int(9223372036854775807i64)
        ),
    );
    assert!(
        err && t.contains("\"committed\":true")
            && t.contains("\"at\":\"/calc/fns/twice/body/tail\""),
        "{t}"
    );
    let (t, err) = c.tool("verify", "{}");
    assert!(
        err && t.contains("\"at\":\"/calc/fns/twice/body/tail\"") && !t.contains("\"line\""),
        "{t}"
    );
    let (t, err) = edit(
        &mut c,
        "[{\"op\":\"remove\",\"path\":\"/calc/fns/twice\"},{\"op\":\"add\",\"path\":\"/calc/fns/zero\",\"value\":{\"kind\":\"fn\",\"effects\":[\"pure\"],\"ret\":{\"name\":\"r\",\"ty\":{\"kind\":\"u8\"}},\"body\":{\"tail\":{\"kind\":\"int\",\"value\":0}}}}]",
    );
    assert!(!err && t.contains("\"removed\":[\"calc::twice\"]"), "{t}");
    assert!(snapshot(&root)[0].1.contains("fn zero() -> (r: u8) {"));
    let _ = std::fs::remove_dir_all(&root);
}

/// `--compact` (ADR-0068): the same answers in the compact
/// agent view. Every surface keeps its path, status, signature and contract,
/// every definition and edge is listed, no hash or file position is shown,
/// verified definitions become a count, and the default server is unchanged.
#[test]
fn compact_view_carries_the_same_answers() {
    let root = temp_root("compact");
    let mut w = Client::start_with(&root, &["--write-tool"]);
    let code = "spec fn small(x: i64) -> bool { -1000 <= x && x <= 1000 }\n\nspec fn bigger(x: i64, r: i64) -> bool { r > x }\n\n#[effects(pure)]\n#[uses(small, bigger)]\nfn inc(x: i64) -> (r: i64)\n    requires small(x),\n    ensures bigger(x, r),\n{\n    x + 1\n}\n\n#[effects(pure)]\nfn get(a: &[i64], i: usize) -> i64 {\n    a[i]\n}";
    let (t, err) = w.tool(
        "write",
        &format!(
            "{{\"unit\":\"calc\",\"summary\":{},\"code\":{}}}",
            q("calc"),
            q(code)
        ),
    );
    assert!(err && t.contains("\"committed\":true"), "{t}");
    let mut plain = Client::start(&root);
    let mut c = Client::start_with(&root, &["--compact"]);

    // Same tool names; only the read and proof descriptions differ.
    let names = |v: &Value| -> Vec<(String, String)> {
        let Value::Array(list) = v.get("result").unwrap().get("tools").unwrap() else {
            panic!()
        };
        list.iter()
            .map(|t| {
                (
                    t.get("name").unwrap().as_str().unwrap().to_string(),
                    t.get("description").unwrap().as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let (a, b) = (
        names(&plain.request("tools/list", "{}")),
        names(&c.request("tools/list", "{}")),
    );
    assert_eq!(a.len(), b.len());
    for ((na, da), (nb, db)) in a.iter().zip(&b) {
        assert_eq!(na, nb);
        assert_eq!(
            da != db,
            ["query", "map", "verify"].contains(&na.as_str()),
            "{na}"
        );
    }

    let rows = |text: &str| -> Vec<Value> {
        text.lines()
            .filter_map(|l| json::parse(l).ok())
            .filter(|v| v.get("schema").is_none())
            .collect()
    };
    let strs = |v: &Value, k: &str| -> Vec<String> {
        match v.get(k) {
            Some(Value::Array(xs)) => xs.iter().map(|x| x.as_str().unwrap().to_string()).collect(),
            _ => Vec::new(),
        }
    };
    let (full, _) = plain.tool("map", "{\"level\":\"all\"}");
    let (short, _) = c.tool("map", "{\"level\":\"all\"}");
    assert!(short.len() * 2 < full.len(), "{short}");
    assert!(
        !short.contains("sha256:") && !short.contains(".bmb"),
        "{short}"
    );
    for r in rows(&full) {
        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        match (s("level").as_str(), s("kind").as_str()) {
            ("L0", "unit") => assert!(
                short.contains(&format!(
                    "#[summary({})] mod {};",
                    q(&s("summary")),
                    s("path")
                )),
                "{short}"
            ),
            ("L0", _) => assert!(
                short.contains(&format!("{} {}\n", s("def_kind"), s("path"))),
                "{short}"
            ),
            ("L1", _) => {
                let status = match s("status").as_str() {
                    "verified" => ": verified".to_string(),
                    "failed" => format!(
                        ": failed {} of {} obligations",
                        r.get("failed").unwrap().as_i64().unwrap(),
                        r.get("obligations").unwrap().as_i64().unwrap()
                    ),
                    _ => String::new(),
                };
                let head = format!("// {}{status}\n", s("path"));
                let at = short.find(&head).unwrap_or_else(|| panic!("{head}"));
                let surface = &short[at..];
                assert!(surface.contains(&s("signature")), "{surface}");
                for clause in ["requires", "ensures"] {
                    for item in strs(&r, clause) {
                        assert!(surface.contains(&item), "{item}");
                    }
                }
                for u in strs(&r, "uses") {
                    assert!(surface.contains(&u), "{u}");
                }
            }
            ("L2", _) => assert!(
                short.contains(&format!("{} {} {}", s("from"), s("kind"), s("to"))),
                "{short}"
            ),
            _ => {}
        }
    }

    // Verify: diagnostics as they are, failed definitions without proof
    // cost, verified ones as a count.
    let (full, e1) = plain.tool("verify", "{}");
    let (short, e2) = c.tool("verify", "{}");
    assert!(e1 && e2);
    let verified = rows(&full)
        .iter()
        .filter(|r| r.get("status").and_then(Value::as_str) == Some("verified"))
        .count();
    assert!(verified > 0);
    assert!(
        short.ends_with(&format!("{{\"verified\":{verified}}}\n")),
        "{short}"
    );
    for line in full.lines().filter(|l| l.contains("\"severity\"")) {
        assert!(short.contains(line), "{line}");
    }
    assert!(
        short.contains(
            "{\"def\":\"calc::get\",\"status\":\"failed\",\"obligations\":1,\"failed\":1}"
        ),
        "{short}"
    );
    assert!(!short.contains("rlimit"), "{short}");

    // A slice is the code itself, not an escaped JSON string.
    let (t, err) = c.tool("query", "{\"name\":\"slice\",\"args\":[\"calc::inc\"]}");
    assert!(
        !err && t.starts_with("// calc::inc\n") && t.contains("    x + 1\n"),
        "{t}"
    );
    for mut client in [w, plain, c] {
        drop(client.child.stdin.take());
        client.child.wait().unwrap();
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// `--tool-docs`: the tool descriptions document the tools
/// on their own, so a prompt need not. Only `query` and `write` read
/// differently; names and arguments stay (`write` describes its arguments in
/// the schema only); no design reference is left in them; `--compact` still says which form results come in; without the flag
/// the list is the frozen one.
#[test]
fn tool_docs_document_the_tools_on_their_own() {
    let root = temp_root("tool-docs");
    let list = |flags: &[&str]| -> Vec<(String, String, String)> {
        let mut c = Client::start_with(&root, flags);
        let Value::Array(list) = c
            .request("tools/list", "{}")
            .get("result")
            .unwrap()
            .get("tools")
            .unwrap()
            .clone()
        else {
            panic!()
        };
        list.iter()
            .map(|t| {
                (
                    t.get("name").unwrap().as_str().unwrap().to_string(),
                    t.get("description").unwrap().as_str().unwrap().to_string(),
                    t.get("inputSchema").unwrap().to_json(),
                )
            })
            .collect()
    };
    for compact in [false, true] {
        let base: Vec<&str> = if compact {
            vec!["--write-tool", "--compact"]
        } else {
            vec!["--write-tool"]
        };
        let docs: Vec<&str> = base.iter().copied().chain(["--tool-docs"]).collect();
        let (a, b) = (list(&base), list(&docs));
        assert_eq!(a.len(), b.len());
        for ((na, da, sa), (nb, db, sb)) in a.iter().zip(&b) {
            assert_eq!(na, nb);
            // `write` describes its arguments in the schema; the arguments stay.
            assert_eq!(sa != sb, na == "write", "{na}");
            let props = |s: &str| {
                let v = json::parse(s).unwrap();
                let Some(Value::Object(p)) = v.get("properties") else {
                    panic!()
                };
                (
                    p.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>(),
                    v.get("required").unwrap().to_json(),
                )
            };
            assert_eq!(props(sa), props(sb), "{na}");
            assert_eq!(da != db, ["query", "write"].contains(&na.as_str()), "{na}");
            if da != db {
                assert!(!db.contains("ADR-") && !db.contains("backlog"), "{db}");
            }
        }
        let desc = |n: &str| b.iter().find(|t| t.0 == n).unwrap().1.clone();
        for part in [
            "`surface DEF` (signature, contract, proof status)",
            "`slice DEF` (the definition and the contracts it depends on)",
            "&mut writes",
        ] {
            assert!(desc("query").contains(part), "{part}");
        }
        assert!(desc("write").starts_with("The only way to write:"));
        assert_eq!(
            desc("query").contains("Rust-shaped text"),
            compact,
            "{}",
            desc("query")
        );
    }
    // Without `--write-tool` there is no `write`, and `--tool-docs` alone
    // changes only `query`.
    let (a, b) = (list(&[]), list(&["--tool-docs"]));
    assert!(b.iter().all(|t| t.0 != "write"));
    for ((na, da, _), (_, db, _)) in a.iter().zip(&b) {
        assert_eq!(da != db, na == "query", "{na}");
    }
    let _ = std::fs::remove_dir_all(&root);
}

/// The tool list every frozen set's server shows is byte-for-byte the one it
/// was frozen with (ADR-0074 §6): the hashes were taken before
/// `put` and `remove` learned types, `impl` blocks and traits, whose new
/// descriptions appear only with `--item-docs`. A change here changes what
/// the model sees in those sets (ADR-0070): make it a new flag instead.
#[test]
fn frozen_tool_lists_keep_their_bytes() {
    let root = temp_root("frozen-tool-lists");
    let frozen: [(&[&str], &str); 5] = [
        (
            &[],
            "sha256:4a29da37758a220ee71556a98fe60b4c55599d52a7aad71dfd4172cbe5c7465b",
        ),
        (
            &["--write-tool"],
            "sha256:ea8a6d8b238c6dc448a35ad8e457f5e3bd45680cc6c5a62c5d59ccaac08885ff",
        ),
        (
            &["--write-tool", "--tool-docs"],
            "sha256:97a613f47d86414cf2da6ef408f3ae54a1336e3acb1e9cd86de213c2e33fb2af",
        ),
        (
            &["--file-tools"],
            "sha256:83f82cf0f107a01abd63428efce8d945038199610fa639e4d5ad271a863e1f17",
        ),
        (
            &["--ast-tools"],
            "sha256:fbce265402f4cf4db5aee88eb679e76cee7cd3b893d3d80bf6756160c11dfd2b",
        ),
    ];
    let mut got = Vec::new();
    for (flags, _) in &frozen {
        let mut c = Client::start_with(&root, flags);
        let list = c
            .request("tools/list", "{}")
            .get("result")
            .unwrap()
            .to_json();
        got.push(sha256(&list));
    }
    let want: Vec<String> = frozen.iter().map(|(_, h)| h.to_string()).collect();
    assert_eq!(got, want, "flags: {:?}", frozen.map(|(f, _)| f));
}

/// `--item-docs` (ADR-0074 §6): `tx_put`, `tx_remove` and `write` name every
/// item they take; the other tools and every argument stay; without the
/// flag the lists keep their frozen bytes (`frozen_tool_lists_keep_their_bytes`).
#[test]
fn item_docs_name_every_item() {
    let root = temp_root("item-docs");
    let tools = |flags: &[&str]| -> Vec<(String, String, String)> {
        let mut c = Client::start_with(&root, flags);
        let Value::Array(list) = c
            .request("tools/list", "{}")
            .get("result")
            .unwrap()
            .get("tools")
            .unwrap()
            .clone()
        else {
            panic!()
        };
        list.iter()
            .map(|t| {
                (
                    t.get("name").unwrap().as_str().unwrap().to_string(),
                    t.get("description").unwrap().as_str().unwrap().to_string(),
                    t.get("inputSchema").unwrap().to_json(),
                )
            })
            .collect()
    };
    for base in [&["--write-tool"][..], &["--write-tool", "--tool-docs"][..]] {
        let items: Vec<&str> = base.iter().copied().chain(["--item-docs"]).collect();
        let (a, b) = (tools(base), tools(&items));
        assert_eq!(
            a.iter().map(|x| &x.0).collect::<Vec<_>>(),
            b.iter().map(|x| &x.0).collect::<Vec<_>>()
        );
        for ((name, da, sa), (_, db, sb)) in a.iter().zip(&b) {
            let changed = ["tx_put", "tx_remove", "write"].contains(&name.as_str());
            assert_eq!(da != db, changed, "{name}");
            if changed {
                assert!(
                    db.contains("unit::Trait") || db.contains("trait impl"),
                    "{name}: {db}"
                );
            }
            let keys = |s: &str| {
                let v = json::parse(s).unwrap();
                let Some(Value::Object(p)) = v.get("properties") else {
                    panic!()
                };
                p.iter().map(|(k, _)| k.clone()).collect::<Vec<_>>()
            };
            assert_eq!(keys(sa), keys(sb), "{name}");
        }
    }
    let put = tools(&["--item-docs"])
        .into_iter()
        .find(|t| t.0 == "tx_remove")
        .unwrap();
    assert!(put.1.contains("`<unit::T as unit::Trait>`"), "{}", put.1);
}

/// The SHA-256 of `text` as `sha256:` and lowercase hex (coreutils
/// `sha256sum`).
fn sha256(text: &str) -> String {
    let mut child = Command::new("sha256sum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    format!("sha256:{}", &String::from_utf8(out.stdout).unwrap()[..64])
}

/// `--undecided-info` (ADR-0108 §2): when a `write`'s proof
/// fails and a diagnostic suggests `#[uses(..)]`, the response carries the
/// search's row (`proved` with the list and the attribute's replacement),
/// and the workspace is not changed; without the flag there is no row.
#[test]
fn undecided_info_runs_the_uses_search_in_the_response() {
    let code = "spec fn big(r: i64) -> bool { huge(r) }\n\nspec fn huge(r: i64) -> bool { r > 10 }\n\n#[effects(pure)]\nfn eleven() -> (r: i64)\n    ensures big(r),\n{\n    11\n}";
    let args = format!(
        "{{\"unit\":\"u\",\"summary\":{},\"code\":{}}}",
        q("t"),
        q(code)
    );
    for (flags, row) in [
        (&["--write-tool"][..], false),
        (&["--write-tool", "--undecided-info"][..], true),
    ] {
        let root = temp_root("undecided-info");
        let mut c = Client::start_with(&root, flags);
        let (t, err) = c.tool("write", &args);
        assert!(
            err && t.contains("\"committed\":true") && t.contains("add to #[uses(huge)]"),
            "{t}"
        );
        assert_eq!(t.contains("\"uses_search\""), row, "{t}");
        if row {
            assert!(
                t.contains("{\"uses_search\":{\"def\":\"u::eleven\",\"uses\":[\"huge\"],\"status\":\"proved\""),
                "{t}"
            );
            assert!(t.contains("\"replacement\":\"#[uses(huge)]\\n"), "{t}");
            let src = std::fs::read_to_string(root.join("src").join("u.bmb")).unwrap();
            assert!(!src.contains("#[uses"), "the search does not write: {src}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// `probe` (ADR-0109): offered only with `--probe-tool` (the frozen tool
/// lists stay as they were), and it does not write.
#[test]
fn probe_tool_on_request_and_read_only() {
    let code = "#[effects(pure)]\nfn sum(n: u64) -> (r: u64)\n    requires n < 1000,\n    ensures r <= 1000 * n,\n{\n    let mut s: u64 = 0;\n    let mut i: u64 = 0;\n    while i < n\n        decreases n - i,\n    {\n        s = s + i;\n        i = i + 1;\n    }\n    s\n}";
    let args = format!(
        "{{\"unit\":\"lp\",\"summary\":{},\"code\":{}}}",
        q("t"),
        q(code)
    );
    let root = temp_root("probe-tool");
    let mut plain = Client::start_with(&root, &["--write-tool"]);
    assert!(
        !plain
            .request("tools/list", "{}")
            .to_json()
            .contains("\"probe\"")
    );
    let (_, err) = plain.tool("write", &args);
    assert!(err, "the loop needs invariants");
    drop(plain);
    let before = std::fs::read_to_string(root.join("src").join("lp.bmb")).unwrap();
    let mut c = Client::start_with(&root, &["--write-tool", "--probe-tool"]);
    assert!(
        c.request("tools/list", "{}")
            .to_json()
            .contains("\"probe\"")
    );
    let (t, err) = c.tool(
        "probe",
        "{\"def\":\"lp::sum\",\"candidates\":[\"i <= n\",\"s <= 1000 * i\",\"i > 5\"]}",
    );
    assert!(!err, "{t}");
    assert!(t.contains("\"kept\":[0,1],\"verified\":true"), "{t}");
    assert_eq!(
        std::fs::read_to_string(root.join("src").join("lp.bmb")).unwrap(),
        before
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// `--bounded` (ADR-0127): `query` and `map` results are
/// windows of the CLI's response, the tools take `offset` and `limit` and
/// say so; without the flag the response is whole and the tool lists keep
/// their bytes (`frozen_tool_lists_keep_their_bytes`).
#[test]
fn bounded_results_are_windows_of_the_response() {
    let root = temp_root("bounded");
    std::fs::create_dir_all(root.join("src")).unwrap();
    // 600 definitions: `units` is well over the budget.
    let mut unit = String::from("#[summary(\"many\")]\nmod many {\n");
    for i in 0..600 {
        unit.push_str(&format!(
            "    #[effects(pure)]\n    fn definition_number_{i}(x: i64) -> i64 {{\n        x\n    }}\n\n"
        ));
    }
    unit.push_str("}\n");
    std::fs::write(root.join("src/many.bmb"), unit).unwrap();
    let (whole, err) = Client::start(&root).tool("query", "{\"name\":\"units\"}");
    assert!(!err && whole.len() > 2 * 32768, "{}", whole.len());
    let rows: Vec<&str> = whole.lines().collect();

    let mut c = Client::start_with(&root, &["--bounded"]);
    let list = c.request("tools/list", "{}").to_json();
    assert!(
        list.contains("A result over 32768 bytes")
            && list.contains("`overview [PATH..]`")
            && list.contains("\"offset\":{\"type\":\"integer\""),
        "{list}"
    );
    let mut got: Vec<String> = Vec::new();
    let mut offset = 0;
    while offset < rows.len() {
        let (page, err) = c.tool(
            "query",
            &format!("{{\"name\":\"units\",\"offset\":{offset}}}"),
        );
        assert!(!err, "{page}");
        let mut page: Vec<&str> = page.lines().collect();
        let last = page.pop().unwrap();
        assert!(last.starts_with("{\"truncated\":true"), "{last}");
        let bytes: usize = page.iter().map(|r| r.len() + 1).sum();
        assert!(!page.is_empty() && bytes <= 32768);
        offset += page.len();
        got.extend(page.iter().map(|r| r.to_string()));
    }
    assert_eq!(got, rows);
    // `limit`, the map, a small answer as it is, a bad count.
    let (two, _) = c.tool("query", "{\"name\":\"units\",\"limit\":2}");
    assert_eq!(two.lines().count(), 3, "{two}");
    let (map, _) = c.tool("map", "{\"level\":\"L0\"}");
    assert!(
        map.len() <= 32768 + 300 && map.contains("\"truncated\":true"),
        "{}",
        map.len()
    );
    let (small, _) = c.tool("query", "{\"name\":\"overview\"}");
    assert_eq!(
        small,
        "{\"schema\":\"bmb.map\",\"version\":1}\n{\"kind\":\"unit\",\"path\":\"many\",\"summary\":\"many\",\"units\":0,\"defs\":600,\"types\":0}\n"
    );
    let (bad, err) = c.tool("query", "{\"name\":\"units\",\"offset\":-1}");
    assert!(err && bad.contains("`offset` is a count of rows"), "{bad}");
    // `--bounded-16k`: the same window at half the budget, and the description says so.
    let mut half = Client::start_with(&root, &["--bounded-16k"]);
    let list = half.request("tools/list", "{}").to_json();
    assert!(list.contains("A result over 16384 bytes"), "{list}");
    let (mut got, mut offset) = (Vec::new(), 0);
    while offset < rows.len() {
        let (page, _) = half.tool(
            "query",
            &format!("{{\"name\":\"units\",\"offset\":{offset}}}"),
        );
        let mut page: Vec<String> = page.lines().map(str::to_string).collect();
        let last = page.pop().unwrap();
        assert!(last.starts_with("{\"truncated\":true"), "{last}");
        let bytes: usize = page.iter().map(|r| r.len() + 1).sum();
        // A row over the budget is shown alone (the unit row names 600 definitions).
        assert!(
            !page.is_empty() && (bytes <= 16384 || page.len() == 1),
            "{bytes}"
        );
        offset += page.len();
        got.extend(page);
    }
    assert_eq!(got, rows);
    // The compact view of a window keeps the last row.
    let mut c = Client::start_with(&root, &["--bounded", "--compact"]);
    let (page, _) = c.tool("query", "{\"name\":\"units\"}");
    assert!(
        page.lines()
            .last()
            .unwrap()
            .starts_with("{\"truncated\":true,\"offset\":0,"),
        "{page}"
    );
}

/// `--rename-ops`: `tx_rename` and `tx_expect`, and `rename`
/// and `expect` in `write`, offered only on request (the frozen tool lists
/// keep their bytes). A rename rewrites the declaration and every reference
/// and keeps the identities; an `expect` rejects a write that depends on a
/// definition someone changed.
#[test]
fn rename_and_expect_on_request() {
    let code = "#[effects(pure)]\nfn twice(x: i64) -> (r: i64)\n    requires x < 1000 && x > -1000,\n    ensures r == 2 * x,\n{\n    x + x\n}\n\n#[effects(pure)]\nfn four(x: i64) -> (r: i64)\n    requires x < 100 && x > -100,\n    ensures r == 4 * x,\n{\n    twice(twice(x))\n}\n";
    let root = temp_root("rename-ops");
    let mut plain = Client::start_with(&root, &["--write-tool"]);
    let list = plain.request("tools/list", "{}").to_json();
    assert!(
        !list.contains("tx_rename") && !list.contains("\"expect\""),
        "{list}"
    );
    let (t, err) = plain.tool(
        "write",
        &format!(
            "{{\"unit\":\"m\",\"summary\":{},\"code\":{}}}",
            q("t"),
            q(code)
        ),
    );
    assert!(!err, "{t}");
    // Without the flag the operations are not there.
    let (t, err) = plain.tool(
        "write",
        "{\"rename\":[{\"def\":\"m::twice\",\"to\":\"double\"}]}",
    );
    assert!(err && t.contains("missing `unit`"), "{t}");
    let (t, err) = plain.tool(
        "tx_rename",
        "{\"tx\":1,\"def\":\"m::twice\",\"to\":\"double\"}",
    );
    assert!(err && t.contains("unknown tool"), "{t}");
    drop(plain);

    let mut c = Client::start_with(&root, &["--write-tool", "--rename-ops"]);
    let list = c.request("tools/list", "{}").to_json();
    for part in ["\"tx_rename\"", "\"tx_expect\"", "\"rename\"", "\"expect\""] {
        assert!(list.contains(part), "{part}: {list}");
    }
    let id_of = |c: &mut Client, def: &str| -> String {
        let (t, err) = c.tool(
            "query",
            &format!("{{\"name\":\"surface\",\"args\":[{}]}}", q(def)),
        );
        assert!(!err, "{t}");
        let at = t.find("\"id\":\"").expect(&t) + 6;
        t[at..].split('"').next().unwrap().to_string()
    };
    let (twice, four) = (id_of(&mut c, "m::twice"), id_of(&mut c, "m::four"));

    // A rename alone: the declaration and both references, proved again.
    let (t, err) = c.tool(
        "write",
        &format!(
            "{{\"expect\":[{{\"def\":\"m::twice\",\"id\":{}}}],\"rename\":[{{\"def\":\"m::twice\",\"to\":\"double\"}}]}}",
            q(&twice)
        ),
    );
    assert!(!err, "{t}");
    assert!(t.contains("\"committed\":true"), "{t}");
    let text = std::fs::read_to_string(root.join("src").join("m.bmb")).unwrap();
    assert!(
        text.contains("fn double(") && text.contains("double(double(x))"),
        "{text}"
    );
    assert!(!text.contains("twice"), "{text}");
    // The identities are the ones before the rename.
    assert_eq!(id_of(&mut c, "m::double"), twice);
    assert_eq!(id_of(&mut c, "m::four"), four);

    // An `expect` that no longer holds rejects the whole write.
    let before = text;
    let (t, err) = c.tool(
        "write",
        &format!(
            "{{\"unit\":\"m\",\"expect\":[{{\"def\":\"m::double\",\"id\":{}}}],\"remove\":[\"m::four\"]}}",
            q(&four)
        ),
    );
    assert!(err && t.contains("\"committed\":false"), "{t}");
    assert_eq!(
        std::fs::read_to_string(root.join("src").join("m.bmb")).unwrap(),
        before
    );
    // A name that is taken is rejected.
    let (t, err) = c.tool(
        "write",
        "{\"rename\":[{\"def\":\"m::double\",\"to\":\"four\"}]}",
    );
    assert!(err && t.contains("\"committed\":false"), "{t}");
    // Nothing to write, and a malformed list.
    let (t, err) = c.tool("write", "{}");
    assert!(err && t.contains("or `rename`"), "{t}");
    let (t, err) = c.tool("write", "{\"rename\":[\"m::double\"]}");
    assert!(err && t.contains("objects with `def` and `to`"), "{t}");

    // The same through a transaction.
    let (t, err) = c.tool("tx_begin", "{}");
    assert!(!err, "{t}");
    let (t, err) = c.tool(
        "tx_expect",
        &format!("{{\"tx\":1,\"def\":\"m::four\",\"id\":{}}}", q(&four)),
    );
    assert!(!err, "{t}");
    let (t, err) = c.tool(
        "tx_rename",
        "{\"tx\":1,\"def\":\"m::double\",\"to\":\"twice\"}",
    );
    assert!(!err && t.contains("\"ops\":2"), "{t}");
    let (t, err) = c.tool("tx_commit", "{\"tx\":1}");
    assert!(!err && t.contains("\"committed\":true"), "{t}");
    let text = std::fs::read_to_string(root.join("src").join("m.bmb")).unwrap();
    assert!(
        text.contains("twice(twice(x))") && !text.contains("double"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
