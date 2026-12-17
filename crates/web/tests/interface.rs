//! The owner interface over a real loopback socket and a real SQLite file.
//!
//! Each test starts its own server on an ephemeral port, talks HTTP/1.1 on a
//! raw socket (no client library, so the wire bytes are checked), and uses the
//! same kernel and store the binary composes.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use pad_store::SqliteStore;
use pad_web::{Web, serve};

const OLD_PASS: &str = "correct horse battery staple";

struct Fixture {
    port: u16,
    dir: PathBuf,
    db: PathBuf,
    mirror: PathBuf,
}

impl Fixture {
    fn start(name: &str) -> Self {
        Self::start_with_mirror(name, true)
    }

    fn start_without_mirror(name: &str) -> Self {
        Self::start_with_mirror(name, false)
    }

    fn start_with_mirror(name: &str, mirror: bool) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "pad-web-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db = dir.join("pad.db");
        let ledger = dir.join("deletion-ledger.jsonl");
        let mirror_path = dir.join("mirror-ledger.jsonl");
        let mirror_option = mirror.then_some(mirror_path.as_path());
        let store = Arc::new(
            SqliteStore::open_with_ledger_and_mirror(&db, Some(&ledger), mirror_option)
                .expect("store"),
        );
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let web = Web::new(store, port);
        std::thread::spawn(move || serve(listener, web));
        Self {
            port,
            dir,
            db,
            mirror: mirror_path,
        }
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Reply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    fn session_cookie(&self) -> Option<String> {
        let raw = self.header("set-cookie")?;
        raw.split(';')
            .next()
            .and_then(|pair| pair.trim().strip_prefix("pad_session="))
            .map(str::to_string)
    }
}

fn send_raw(port: u16, raw: &[u8]) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("timeout");
    stream.write_all(raw).expect("write");
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).expect("read");
    let text = String::from_utf8(bytes).expect("utf8");
    let (head, body) = text.split_once("\r\n\r\n").expect("head/body split");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .expect("status line")
        .split(' ')
        .nth(1)
        .expect("status")
        .parse::<u16>()
        .expect("status number");
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    Reply {
        status,
        headers,
        body: body.to_string(),
    }
}

fn get(fixture: &Fixture, path: &str, cookie: Option<&str>) -> Reply {
    let mut raw = format!("GET {path} HTTP/1.1\r\nHost: {}\r\n", fixture.host());
    if let Some(cookie) = cookie {
        raw.push_str(&format!("Cookie: pad_session={cookie}\r\n"));
    }
    raw.push_str("\r\n");
    send_raw(fixture.port, raw.as_bytes())
}

fn post(
    fixture: &Fixture,
    path: &str,
    cookie: Option<&str>,
    origin: Option<&str>,
    body: &str,
) -> Reply {
    let mut raw = format!(
        "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
        fixture.host(),
        body.len()
    );
    if let Some(cookie) = cookie {
        raw.push_str(&format!("Cookie: pad_session={cookie}\r\n"));
    }
    if let Some(origin) = origin {
        raw.push_str(&format!("Origin: {origin}\r\n"));
    }
    raw.push_str("\r\n");
    raw.push_str(body);
    send_raw(fixture.port, raw.as_bytes())
}

fn encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn form(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

fn hidden(body: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let start = body
        .find(&marker)
        .unwrap_or_else(|| panic!("no hidden field {name} in {body}"))
        + marker.len();
    let rest = &body[start..];
    let end = rest.find('"').expect("closing quote");
    rest[..end].to_string()
}

/// Bootstrap the owner, sign in and return the session cookie.
fn signed_in(fixture: &Fixture) -> String {
    let reply = post(
        fixture,
        "/setup",
        None,
        None,
        &form(&[("passphrase", OLD_PASS), ("confirm", OLD_PASS)]),
    );
    assert_eq!(reply.status, 303, "setup: {}", reply.body);
    let reply = post(
        fixture,
        "/login",
        None,
        Some(&format!("http://{}", fixture.host())),
        &form(&[("passphrase", OLD_PASS)]),
    );
    assert_eq!(reply.status, 303, "login: {}", reply.body);
    let set_cookie = reply.header("set-cookie").expect("set-cookie");
    assert!(set_cookie.contains("HttpOnly"), "{set_cookie}");
    assert!(set_cookie.contains("SameSite=Strict"), "{set_cookie}");
    assert!(set_cookie.contains("Path=/"), "{set_cookie}");
    reply.session_cookie().expect("session cookie")
}

fn create_project(fixture: &Fixture, cookie: &str, title: &str) -> String {
    let page = get(fixture, "/", Some(cookie));
    let csrf = hidden(&page.body, "csrf");
    let command_id = hidden(&page.body, "command_id");
    let reply = post(
        fixture,
        "/projects",
        Some(cookie),
        Some(&format!("http://{}", fixture.host())),
        &form(&[
            ("csrf", &csrf),
            ("command_id", &command_id),
            ("title", title),
            ("objective", "ship the kernel"),
            ("criteria", "tests pass\nreview done"),
            ("maximum_data_class", "D1"),
        ]),
    );
    assert_eq!(reply.status, 303, "create: {}", reply.body);
    reply
        .header("location")
        .expect("location")
        .trim_start_matches("/projects/")
        .to_string()
}

fn page_state(fixture: &Fixture, cookie: &str, id: &str) -> (String, String, String) {
    let detail = get(fixture, &format!("/projects/{id}"), Some(cookie));
    assert_eq!(detail.status, 200, "detail: {}", detail.body);
    (
        hidden(&detail.body, "csrf"),
        hidden(&detail.body, "expected_revision"),
        detail.body,
    )
}

fn first_task_id(body: &str) -> String {
    let marker = "id=\"task-";
    let start = body.find(marker).expect("no task block") + marker.len();
    let rest = &body[start..];
    let end = rest.find('"').expect("closing quote");
    rest[..end].to_string()
}

#[test]
fn owner_flows_tasks_transitions_decisions_export_and_delete() {
    let fixture = Fixture::start("flows");
    let cookie = signed_in(&fixture);
    let id = create_project(&fixture, &cookie, "Owner flows");

    let (csrf, rev, body) = page_state(&fixture, &cookie, &id);
    assert!(body.contains("draft"), "{body}");
    let transition = |csrf: &str,
                      command_id: &str,
                      expected_revision: &str,
                      operation: &str,
                      reason: &str,
                      note: &str,
                      evidence: &str| {
        form(&[
            ("csrf", csrf),
            ("command_id", command_id),
            ("expected_revision", expected_revision),
            ("operation", operation),
            ("reason", reason),
            ("completion_note", note),
            ("evidence", evidence),
        ])
    };

    // Activate through the adapter; the transition is still the kernel's.
    let activate = post(
        &fixture,
        &format!("/projects/{id}/transition"),
        Some(&cookie),
        None,
        &transition(
            &csrf,
            "cmd-flow-activate",
            &rev,
            "project.activate",
            "",
            "",
            "",
        ),
    );
    assert_eq!(activate.status, 303, "activate: {}", activate.body);

    let (csrf, rev, body) = page_state(&fixture, &cookie, &id);
    assert!(body.contains(">active<"), "{body}");

    // A transition the matrix forbids is refused and changes nothing.
    let refused = post(
        &fixture,
        &format!("/projects/{id}/transition"),
        Some(&cookie),
        None,
        &transition(&csrf, "cmd-flow-resume", &rev, "project.resume", "", "", ""),
    );
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert!(refused.body.contains("Refused"), "{}", refused.body);
    let (csrf, rev, body) = page_state(&fixture, &cookie, &id);
    assert!(body.contains(">active<"), "{body}");
    assert!(body.contains("revision 2"), "{body}");

    // Add a task, then edit its title and priority while it is proposed.
    let add = post(
        &fixture,
        &format!("/projects/{id}/tasks"),
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-flow-task-add"),
            ("expected_revision", &rev),
            ("title", "Write the tests"),
            ("description", "cover the adapter"),
            ("priority", "high"),
            ("dependency_ids", ""),
            ("due_at", ""),
        ]),
    );
    assert_eq!(add.status, 303, "add task: {}", add.body);
    let (csrf, rev, body) = page_state(&fixture, &cookie, &id);
    assert!(body.contains("Write the tests"), "{body}");
    let task_id = first_task_id(&body);

    let edit_task = post(
        &fixture,
        &format!("/projects/{id}/tasks/{task_id}/update"),
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-flow-task-edit"),
            ("expected_revision", &rev),
            ("title", "Write the tests first"),
            ("description", "cover the adapter"),
            ("priority", "urgent"),
            ("dependency_ids", ""),
            ("due_at", ""),
        ]),
    );
    assert_eq!(edit_task.status, 303, "edit task: {}", edit_task.body);
    let (mut csrf, mut rev, body) = page_state(&fixture, &cookie, &id);
    assert!(body.contains("Write the tests first"), "{body}");
    assert!(
        body.contains("urgent · revision"),
        "priority should have changed: {body}"
    );

    // Move the task through ready, start and complete.
    for (suffix, operation) in [
        ("ready", "task.ready"),
        ("start", "task.start"),
        ("complete", "task.complete"),
    ] {
        let reply = post(
            &fixture,
            &format!("/projects/{id}/tasks/{task_id}/transition"),
            Some(&cookie),
            None,
            &form(&[
                ("csrf", &csrf),
                ("command_id", &format!("cmd-flow-task-{suffix}")),
                ("expected_revision", &rev),
                ("operation", operation),
                ("reason", "flow"),
                ("completion_note", "done in flow test"),
            ]),
        );
        assert_eq!(reply.status, 303, "{operation}: {}", reply.body);
        let (next_csrf, next_rev, next_body) = page_state(&fixture, &cookie, &id);
        csrf = next_csrf;
        rev = next_rev;
        if operation == "task.complete" {
            assert!(next_body.contains("completed"), "{next_body}");
        }
    }

    // A task transition the current state forbids is refused.
    let repeat = post(
        &fixture,
        &format!("/projects/{id}/tasks/{task_id}/transition"),
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-flow-task-repeat"),
            ("expected_revision", &rev),
            ("operation", "task.ready"),
            ("reason", ""),
            ("completion_note", ""),
        ]),
    );
    assert_eq!(repeat.status, 403, "{}", repeat.body);

    // Record a decision.
    let decision = post(
        &fixture,
        &format!("/projects/{id}/decisions"),
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-flow-decision"),
            ("expected_revision", &rev),
            ("content", "Keep the ledger append-only."),
        ]),
    );
    assert_eq!(decision.status, 303, "decision: {}", decision.body);
    let (csrf, rev, body) = page_state(&fixture, &cookie, &id);
    assert!(body.contains("Keep the ledger append-only."), "{body}");

    // Export renders the kernel document escaped in a page.
    let markdown = get(
        &fixture,
        &format!("/projects/{id}/export?format=markdown"),
        Some(&cookie),
    );
    assert_eq!(markdown.status, 200, "{}", markdown.body);
    assert!(markdown.body.contains("Owner flows"), "{}", markdown.body);
    assert!(
        markdown.body.contains("Keep the ledger append-only."),
        "{}",
        markdown.body
    );
    let json = get(
        &fixture,
        &format!("/projects/{id}/export?format=json"),
        Some(&cookie),
    );
    assert_eq!(json.status, 200, "{}", json.body);
    assert!(
        json.body.contains("&quot;workflow_id&quot;"),
        "{}",
        json.body
    );

    // Complete the project with criterion evidence naming retained items.
    let evidence = format!("0: {task_id}\n1: {task_id}");
    let complete = post(
        &fixture,
        &format!("/projects/{id}/transition"),
        Some(&cookie),
        None,
        &transition(
            &csrf,
            "cmd-flow-complete",
            &rev,
            "project.complete",
            "",
            "everything is done",
            &evidence,
        ),
    );
    assert_eq!(complete.status, 303, "complete: {}", complete.body);
    let (csrf, rev, body) = page_state(&fixture, &cookie, &id);
    assert!(body.contains(">completed<"), "{body}");

    // Issue the single-use confirmation and delete with the ledger mirror.
    let approval = post(
        &fixture,
        &format!("/projects/{id}/approval"),
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-flow-approval"),
            ("expected_revision", &rev),
        ]),
    );
    assert_eq!(approval.status, 200, "approval: {}", approval.body);
    assert!(
        approval.body.contains("Confirm deletion"),
        "{}",
        approval.body
    );
    assert!(
        approval.body.contains("Permanently delete workflow"),
        "{}",
        approval.body
    );
    let confirmation_id = hidden(&approval.body, "confirmation_id");
    let csrf = hidden(&approval.body, "csrf");
    let expected = hidden(&approval.body, "expected_revision");

    let deleted = post(
        &fixture,
        &format!("/projects/{id}/delete"),
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-flow-delete"),
            ("expected_revision", &expected),
            ("confirmation_id", &confirmation_id),
        ]),
    );
    assert_eq!(deleted.status, 303, "delete: {}", deleted.body);
    assert_eq!(deleted.header("location"), Some("/?notice=deleted"));

    let home = get(&fixture, "/?notice=deleted", Some(&cookie));
    assert_eq!(home.status, 200);
    assert!(home.body.contains("Project deleted."), "{}", home.body);
    assert!(!home.body.contains("Owner flows"), "{}", home.body);
    let gone = get(&fixture, &format!("/projects/{id}"), Some(&cookie));
    assert_eq!(gone.status, 404);

    let mirrored = std::fs::read_to_string(&fixture.mirror).expect("mirror file");
    assert_eq!(mirrored.lines().count(), 2, "{mirrored}");
    assert!(
        mirrored.contains("\"kind\":\"intent\"") || mirrored.contains("intent"),
        "{mirrored}"
    );
    assert!(
        mirrored.contains("\"kind\":\"completion\"") || mirrored.contains("completion"),
        "{mirrored}"
    );
}

#[test]
fn deletion_without_a_mirror_fails_closed_in_the_interface() {
    let fixture = Fixture::start_without_mirror("no-mirror");
    let cookie = signed_in(&fixture);
    let id = create_project(&fixture, &cookie, "No mirror");
    let (csrf, rev, _) = page_state(&fixture, &cookie, &id);
    let approval = post(
        &fixture,
        &format!("/projects/{id}/approval"),
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-nomirror-approval"),
            ("expected_revision", &rev),
        ]),
    );
    assert_eq!(approval.status, 200, "{}", approval.body);
    let csrf = hidden(&approval.body, "csrf");
    let confirmation_id = hidden(&approval.body, "confirmation_id");
    let expected = hidden(&approval.body, "expected_revision");
    let deleted = post(
        &fixture,
        &format!("/projects/{id}/delete"),
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-nomirror-delete"),
            ("expected_revision", &expected),
            ("confirmation_id", &confirmation_id),
        ]),
    );
    assert_eq!(deleted.status, 503, "{}", deleted.body);
    assert!(
        deleted.body.contains("off-host deletion ledger mirror"),
        "{}",
        deleted.body
    );
    let (_, _, body) = page_state(&fixture, &cookie, &id);
    assert!(body.contains("No mirror"), "{body}");
    assert!(!fixture.mirror.exists());
}

#[test]
fn setup_login_csrf_escape_and_logout_round_trip() {
    let fixture = Fixture::start("round-trip");

    // First run: a weak passphrase is refused with the form again, then a
    // matching strong one bootstraps the owner once.
    let weak = post(
        &fixture,
        "/setup",
        None,
        None,
        &form(&[("passphrase", "short"), ("confirm", "short")]),
    );
    assert_eq!(weak.status, 422);
    assert!(weak.body.contains("15 characters"), "{}", weak.body);
    let mismatch = post(
        &fixture,
        "/setup",
        None,
        None,
        &form(&[
            ("passphrase", OLD_PASS),
            ("confirm", "something else entirely"),
        ]),
    );
    assert_eq!(mismatch.status, 422);

    let cookie = signed_in(&fixture);
    let second = post(
        &fixture,
        "/setup",
        None,
        None,
        &form(&[("passphrase", OLD_PASS), ("confirm", OLD_PASS)]),
    );
    assert_eq!(second.status, 403, "a second bootstrap is refused");

    let wrong = post(
        &fixture,
        "/login",
        None,
        None,
        &form(&[("passphrase", "not the owner passphrase")]),
    );
    assert_eq!(wrong.status, 401);

    let home = get(&fixture, "/", Some(&cookie));
    assert_eq!(home.status, 200);
    assert!(home.body.contains("No projects yet"), "{}", home.body);
    assert!(
        home.headers
            .iter()
            .any(|(name, value)| name == "content-security-policy"
                && value.contains("default-src 'none'")),
        "CSP missing: {:?}",
        home.headers
    );
    assert_eq!(
        home.header("cache-control"),
        Some("no-store"),
        "pages are never cached"
    );
    let csrf = hidden(&home.body, "csrf");

    // Every authenticated POST needs the form token: without it, or with a
    // stale one, nothing is created.
    let no_csrf = post(
        &fixture,
        "/projects",
        Some(&cookie),
        None,
        &form(&[("title", "No token")]),
    );
    assert_eq!(no_csrf.status, 403);
    let bad_csrf = post(
        &fixture,
        "/projects",
        Some(&cookie),
        None,
        &form(&[("csrf", "csrf_0000"), ("title", "Bad token")]),
    );
    assert_eq!(bad_csrf.status, 403);

    // A title that looks like markup is escaped on the detail page.
    let id = create_project(&fixture, &cookie, "<b>Bold</b> & \"quoted\"");
    let detail = get(&fixture, &format!("/projects/{id}"), Some(&cookie));
    assert_eq!(detail.status, 200);
    assert!(
        detail
            .body
            .contains("&lt;b&gt;Bold&lt;/b&gt; &amp; &quot;quoted&quot;"),
        "{}",
        detail.body
    );
    assert!(!detail.body.contains("<b>Bold</b>"), "raw markup leaked");

    // A missing title is refused by the kernel schema, not by the adapter.
    let invalid = post(
        &fixture,
        "/projects",
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("title", ""),
            ("objective", "x"),
            ("criteria", "x"),
            ("maximum_data_class", "D1"),
        ]),
    );
    assert_eq!(invalid.status, 422, "{}", invalid.body);
    assert!(
        invalid.body.contains("The command was refused"),
        "{}",
        invalid.body
    );

    // Logout requires the token and revokes the session immediately.
    let logout_no_csrf = post(&fixture, "/logout", Some(&cookie), None, "");
    assert_eq!(logout_no_csrf.status, 403);
    let logout = post(
        &fixture,
        "/logout",
        Some(&cookie),
        None,
        &form(&[("csrf", &csrf)]),
    );
    assert_eq!(logout.status, 303);
    assert!(
        logout
            .header("set-cookie")
            .is_some_and(|value| value.contains("Max-Age=0")),
        "cookie must be cleared"
    );
    let after = get(&fixture, "/", Some(&cookie));
    assert_eq!(after.status, 303, "the revoked cookie must not open a page");
}

#[test]
fn a_stale_edit_conflicts_and_an_identical_replay_is_idempotent() {
    let fixture = Fixture::start("conflict");
    let cookie = signed_in(&fixture);
    let id = create_project(&fixture, &cookie, "Original title");
    let detail = get(&fixture, &format!("/projects/{id}"), Some(&cookie));
    assert_eq!(detail.status, 200);
    let csrf = hidden(&detail.body, "csrf");
    let command_id = hidden(&detail.body, "command_id");
    let revision = hidden(&detail.body, "expected_revision");

    let edit = form(&[
        ("csrf", &csrf),
        ("command_id", &command_id),
        ("expected_revision", &revision),
        ("title", "Updated title"),
        ("objective", "ship the kernel"),
        ("criteria", "tests pass\nreview done"),
    ]);
    let first = post(
        &fixture,
        &format!("/projects/{id}/update"),
        Some(&cookie),
        Some(&format!("http://{}", fixture.host())),
        &edit,
    );
    assert_eq!(first.status, 303, "edit: {}", first.body);

    // The same form submitted twice replays one command instead of conflicting.
    let replay = post(
        &fixture,
        &format!("/projects/{id}/update"),
        Some(&cookie),
        None,
        &edit,
    );
    assert_eq!(replay.status, 303, "replay: {}", replay.body);

    // A new command built from the stale revision is a revision conflict.
    let stale = form(&[
        ("csrf", &csrf),
        ("command_id", "cmd-stale-one"),
        ("expected_revision", &revision),
        ("title", "Stale title"),
        ("objective", "ship the kernel"),
        ("criteria", "tests pass\nreview done"),
    ]);
    let conflict = post(
        &fixture,
        &format!("/projects/{id}/update"),
        Some(&cookie),
        None,
        &stale,
    );
    assert_eq!(conflict.status, 409, "{}", conflict.body);
    assert!(
        conflict.body.contains("The project changed"),
        "{}",
        conflict.body
    );

    let page = get(&fixture, &format!("/projects/{id}"), Some(&cookie));
    assert!(page.body.contains("Updated title"), "{}", page.body);
    assert!(!page.body.contains("Stale title"), "{}", page.body);
}

#[test]
fn host_origin_session_and_unknown_routes_fail_closed() {
    let fixture = Fixture::start("guards");

    let no_session = get(&fixture, "/", None);
    assert_eq!(no_session.status, 303);
    assert_eq!(no_session.header("location"), Some("/login"));

    let post_no_session = post(
        &fixture,
        "/projects",
        None,
        None,
        &form(&[("title", "No session")]),
    );
    assert_eq!(post_no_session.status, 401);
    assert!(post_no_session.body.contains("Not signed in"));

    let bad_host = send_raw(
        fixture.port,
        b"GET /login HTTP/1.1\r\nHost: evil.example:8787\r\n\r\n",
    );
    assert_eq!(bad_host.status, 400);

    let bad_origin = post(
        &fixture,
        "/login",
        None,
        Some("http://evil.example"),
        &form(&[("passphrase", OLD_PASS)]),
    );
    assert_eq!(bad_origin.status, 403);

    let garbage = send_raw(fixture.port, b"GET\r\n\r\n");
    assert_eq!(garbage.status, 400);
    assert!(
        garbage
            .headers
            .iter()
            .any(|(name, _)| name == "x-content-type-options"),
        "even an error response carries the baseline headers"
    );

    let cookie = signed_in(&fixture);
    let missing = get(&fixture, "/projects/wf-does-not-exist", Some(&cookie));
    assert_eq!(missing.status, 404);

    let unknown_route = get(&fixture, "/nope", Some(&cookie));
    assert_eq!(unknown_route.status, 404);

    let post_unknown = post(&fixture, "/projects/only-a-get", Some(&cookie), None, "");
    assert_eq!(post_unknown.status, 405, "only declared methods are routed");
}

#[test]
fn a_storage_failure_is_visible_as_503_and_changes_nothing() {
    let fixture = Fixture::start("storage");
    let cookie = signed_in(&fixture);
    let page = get(&fixture, "/", Some(&cookie));
    let csrf = hidden(&page.body, "csrf");

    // Hold the database write lock from a second connection. SQLite has no
    // busy wait here, so the next write fails immediately with storage
    // unavailable; nothing in the form may be applied.
    let blocker = rusqlite::Connection::open(&fixture.db).expect("second connection");
    blocker
        .execute_batch("BEGIN IMMEDIATE;")
        .expect("hold the write lock");

    let reply = post(
        &fixture,
        "/projects",
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-storage-fail"),
            ("title", "Cannot write"),
            ("objective", "x"),
            ("criteria", "x"),
            ("maximum_data_class", "D1"),
        ]),
    );
    blocker
        .execute_batch("ROLLBACK;")
        .expect("release the lock");

    assert_eq!(
        reply.status, 503,
        "expected storage failure page: {}",
        reply.body
    );
    assert!(
        reply.body.contains("Storage or dependency unavailable"),
        "{}",
        reply.body
    );
    let after = get(&fixture, "/", Some(&cookie));
    assert!(
        !after.body.contains("Cannot write"),
        "a failed write must leave no project: {}",
        after.body
    );

    // Once the lock is released, the same form succeeds.
    let retry = post(
        &fixture,
        "/projects",
        Some(&cookie),
        None,
        &form(&[
            ("csrf", &csrf),
            ("command_id", "cmd-storage-retry"),
            ("title", "Writes again"),
            ("objective", "x"),
            ("criteria", "x"),
            ("maximum_data_class", "D1"),
        ]),
    );
    assert_eq!(retry.status, 303, "{}", retry.body);
}
