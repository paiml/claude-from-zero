use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

/// Replays canned responses in order; no network.
struct Fake(RefCell<VecDeque<Result<Value, String>>>);

impl Fake {
    fn new(items: Vec<Result<Value, String>>) -> Self {
        Fake(RefCell::new(items.into()))
    }
}

impl Messages for Fake {
    fn create(&self, _body: &Value) -> Result<Value, String> {
        self.0
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| Err("no canned response".into()))
    }
}

fn tool_use(id: &str, path: &str) -> Value {
    json!({"stop_reason": "tool_use", "content": [
        {"type": "text", "text": "reading"},
        {"type": "tool_use", "id": id, "name": "read_file", "input": {"path": path}}
    ]})
}

fn end(text: &str) -> Value {
    json!({"stop_reason": "end_turn", "content": [{"type": "text", "text": text}]})
}

#[test]
fn happy_path_reads_notes_and_answers() {
    let api = Fake::new(vec![Ok(tool_use("t1", "notes.txt")), Ok(end("2026-12-10"))]);
    assert_eq!(run(&api, "m").unwrap(), "2026-12-10");
}

#[test]
fn verification_rejects_answer_not_in_tool_output() {
    let api = Fake::new(vec![Ok(tool_use("t1", "notes.txt")), Ok(end("1999-01-01"))]);
    assert!(run(&api, "m").unwrap_err().contains("verification failed"));
}

#[test]
fn verification_rejects_empty_answer() {
    let api = Fake::new(vec![Ok(tool_use("t1", "notes.txt")), Ok(end("   "))]);
    assert!(run(&api, "m").is_err());
    assert!(!verify("", &["x".to_string()]));
}

#[test]
fn turn_cap_stops_a_model_that_never_ends() {
    let items = (0..MAX_TURNS)
        .map(|i| Ok(tool_use(&format!("t{i}"), "notes.txt")))
        .collect();
    let api = Fake::new(items);
    assert!(run(&api, "m").unwrap_err().contains("turn cap"));
}

#[test]
fn unexpected_stop_reason_is_an_error() {
    let api = Fake::new(vec![Ok(
        json!({"stop_reason": "max_tokens", "content": []}),
    )]);
    assert!(run(&api, "m")
        .unwrap_err()
        .contains("unexpected stop_reason"));
}

#[test]
fn tool_use_without_tool_blocks_is_an_error() {
    let api = Fake::new(vec![Ok(json!({"stop_reason": "tool_use", "content": []}))]);
    assert!(run(&api, "m").unwrap_err().contains("no tool_use block"));
}

#[test]
fn tool_use_block_without_id_is_an_error() {
    let bad = json!({"stop_reason": "tool_use", "content": [
        {"type": "tool_use", "name": "read_file", "input": {"path": "notes.txt"}}]});
    let api = Fake::new(vec![Ok(bad)]);
    assert!(run(&api, "m").unwrap_err().contains("without id"));
}

#[test]
fn api_error_propagates() {
    let api = Fake::new(vec![Err("boom".into())]);
    assert_eq!(run(&api, "m").unwrap_err(), "boom");
}

#[test]
fn tool_results_match_tool_use_ids_and_assistant_turn_is_kept() {
    // The second request must carry the assistant content verbatim and a
    // tool_result whose tool_use_id equals the id in that content.
    struct Spy(RefCell<Vec<Value>>, RefCell<VecDeque<Value>>);
    impl Messages for Spy {
        fn create(&self, body: &Value) -> Result<Value, String> {
            self.0.borrow_mut().push(body.clone());
            Ok(self.1.borrow_mut().pop_front().unwrap())
        }
    }
    let spy = Spy(
        RefCell::new(vec![]),
        RefCell::new(vec![tool_use("toolu_9", "notes.txt"), end("2026-12-10")].into()),
    );
    run(&spy, "m").unwrap();
    let reqs = spy.0.borrow();
    let msgs = &reqs[1]["messages"];
    assert_eq!(
        msgs[1]["content"],
        tool_use("toolu_9", "notes.txt")["content"]
    );
    assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
    assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_9");
    assert_eq!(msgs[2]["content"][0]["is_error"], false);
    assert_eq!(reqs[0]["model"], "m");
    assert_eq!(reqs[0]["tools"][0]["name"], "read_file");
}

#[test]
fn read_file_allows_only_notes() {
    let ok = run_tool("read_file", &json!({"path": "notes.txt"}));
    assert!(!ok.1);
    assert!(ok.0.contains("release_date: 2026-12-10"));
    let missing = read_notes("/nonexistent/dir/notes.txt");
    assert!(missing.1 && missing.0.starts_with("error: cannot read notes.txt"));
    let denied = run_tool("read_file", &json!({"path": "/etc/passwd"}));
    assert!(denied.1 && denied.0.contains("not allowed"));
    let unknown = run_tool("rm", &json!({}));
    assert!(unknown.1 && unknown.0.contains("unknown tool"));
}

#[test]
fn text_of_joins_only_text_blocks() {
    let c = json!([{"type": "text", "text": "a"}, {"type": "tool_use", "text": "x"}, {"type": "text", "text": "b"}]);
    assert_eq!(text_of(&c), "ab");
    assert_eq!(text_of(&json!(null)), "");
}

#[test]
fn model_defaults_and_overrides() {
    assert_eq!(model_from(None), "claude-haiku-5-5");
    assert_eq!(model_from(Some(String::new())), "claude-haiku-5-5");
    assert_eq!(model_from(Some("claude-x".into())), "claude-x");
}

/// One-shot HTTP server on localhost; returns the URL it serves.
fn serve(responses: Vec<(&'static str, String)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/messages", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for (status, body) in responses {
            let (mut s, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut sink = vec![0u8; len];
            reader.read_exact(&mut sink).unwrap();
            write!(
                s,
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    url
}

fn serve_once(status: &'static str, body: &'static str) -> String {
    serve(vec![(status, body.to_string())])
}

#[test]
fn main_runs_end_to_end_against_local_server() {
    std::env::remove_var("ANTHROPIC_API_KEY");
    assert_eq!(main(), ExitCode::FAILURE); // missing key is refused
    let first = tool_use("toolu_m", "notes.txt").to_string();
    let second = end("2026-12-10").to_string();
    std::env::set_var("ANTHROPIC_API_KEY", "test-key");
    std::env::set_var(
        "M1_LOOP_API_URL",
        serve(vec![("200 OK", first), ("200 OK", second)]),
    );
    assert_eq!(main(), ExitCode::SUCCESS);
    std::env::set_var(
        "M1_LOOP_API_URL",
        serve_once("500 Internal Server Error", "{}"),
    );
    assert_eq!(main(), ExitCode::FAILURE);
    std::env::remove_var("M1_LOOP_API_URL");
    std::env::remove_var("ANTHROPIC_API_KEY");
}

#[test]
fn http_client_parses_a_200_response() {
    let url = serve_once("200 OK", r#"{"stop_reason":"end_turn","content":[]}"#);
    let api = Http {
        key: "k".into(),
        url,
    };
    let v = api.create(&json!({"model": "m"})).unwrap();
    assert_eq!(v["stop_reason"], "end_turn");
}

#[test]
fn http_client_reports_error_status_and_bad_json() {
    let url = serve_once("500 Internal Server Error", r#"{"error":"x"}"#);
    let err = Http {
        key: "k".into(),
        url,
    }
    .create(&json!({}))
    .unwrap_err();
    assert!(err.starts_with("HTTP 500"), "{err}");
    let url = serve_once("200 OK", "not json");
    assert!(Http {
        key: "k".into(),
        url
    }
    .create(&json!({}))
    .is_err());
}

#[test]
fn http_client_reports_transport_failure() {
    // Bind then drop, so the port is closed when the client connects.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let api = Http {
        key: "k".into(),
        url: format!("http://127.0.0.1:{port}/v1/messages"),
    };
    assert!(api.create(&json!({})).is_err());
}
