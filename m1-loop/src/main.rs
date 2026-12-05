//! m1-loop: the smallest honest agent loop against the Claude Messages API.
//!
//! Provable contract: tiny-loop-v1 (contracts/tiny-loop-v1.yaml).
//! The loop ends on `end_turn`, runs tools on `tool_use`, stops after
//! MAX_TURNS, and exits non-zero unless the final answer appears in a
//! tool output.

use serde_json::{json, Value};
use std::process::ExitCode;

#[cfg(test)]
mod tests;

// ===== Model =====
const API_URL: &str = "https://api.anthropic.com/v1/messages";
const API_VERSION: &str = "2026-10-21";
const DEFAULT_MODEL: &str = "claude-haiku-5-5";
const MAX_TOKENS: u32 = 1024;
const MAX_TURNS: usize = 5;

/// The model comes from ANTHROPIC_MODEL, or the default.
fn model_from(env: Option<String>) -> String {
    env.filter(|m| !m.is_empty())
        .unwrap_or_else(|| DEFAULT_MODEL.to_string())
}

/// Anything that can answer one Messages API request. Tests use a fake.
pub trait Messages {
    fn create(&self, body: &Value) -> Result<Value, String>;
}

/// The real HTTP client. The key is sent in a header and never printed.
struct Http {
    key: String,
    url: String,
}

impl Messages for Http {
    fn create(&self, body: &Value) -> Result<Value, String> {
        let resp = ureq::post(&self.url)
            .set("x-api-key", &self.key)
            .set("anthropic-version", API_VERSION)
            .set("content-type", "application/json")
            .send_string(&body.to_string());
        match resp {
            // An unreadable body becomes "" and then fails JSON parsing.
            Ok(r) => serde_json::from_str(&r.into_string().unwrap_or_default())
                .map_err(|e| e.to_string()),
            Err(ureq::Error::Status(code, r)) => Err(format!(
                "HTTP {code}: {}",
                r.into_string().unwrap_or_default()
            )),
            Err(e) => Err(e.to_string()),
        }
    }
}

// ===== Context =====
const SYSTEM: &str =
    "Answer using only the read_file tool on notes.txt. Reply with the value only.";
const QUESTION: &str = "What is the release_date in notes.txt?";

fn initial_messages() -> Vec<Value> {
    vec![json!({"role": "user", "content": QUESTION})]
}

// ===== Tools =====
/// The only file the tool may open, resolved from the crate directory.
const NOTES_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/notes.txt");

/// Reads a file at run time. A read error becomes a tool error result.
fn read_notes(path: &str) -> (String, bool) {
    match std::fs::read_to_string(path) {
        Ok(text) => (text, false),
        Err(e) => (format!("error: cannot read notes.txt: {e}"), true),
    }
}

fn tool_defs() -> Value {
    json!([{
        "name": "read_file",
        "description": "Read a file. Only notes.txt is allowed.",
        "input_schema": {
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"]
        }
    }])
}

/// Returns (output, is_error). Anything but notes.txt is refused.
fn run_tool(name: &str, input: &Value) -> (String, bool) {
    let path = input["path"].as_str().unwrap_or("");
    match (name, path) {
        ("read_file", "notes.txt") => read_notes(NOTES_PATH),
        ("read_file", _) => (format!("error: path not allowed: {path}"), true),
        _ => (format!("error: unknown tool: {name}"), true),
    }
}

// ===== Loop =====
struct Outcome {
    answer: String,
    tool_outputs: Vec<String>,
}

/// Concatenates the text blocks of an assistant content array.
fn text_of(content: &Value) -> String {
    content
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|b| b["text"].as_str().filter(|_| b["type"] == "text"))
        .collect::<Vec<_>>()
        .join("")
}

/// Runs every tool_use block of an assistant turn and returns the tool_result blocks.
fn run_tool_calls(content: &Value, tool_outputs: &mut Vec<String>) -> Result<Vec<Value>, String> {
    let mut results = Vec::new();
    for block in content
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "tool_use")
    {
        let id = block["id"].as_str().ok_or("tool_use block without id")?;
        let name = block["name"].as_str().unwrap_or("");
        let (out, is_error) = run_tool(name, &block["input"]);
        tool_outputs.push(out.clone());
        results.push(json!({
            "type": "tool_result", "tool_use_id": id,
            "content": out, "is_error": is_error,
        }));
    }
    if results.is_empty() {
        return Err("tool_use with no tool_use block".into());
    }
    Ok(results)
}

fn agent_loop(api: &dyn Messages, model: &str, msgs: &mut Vec<Value>) -> Result<Outcome, String> {
    let mut tool_outputs = Vec::new();
    for turn in 1..=MAX_TURNS {
        let body = json!({
            "model": model, "max_tokens": MAX_TOKENS, "system": SYSTEM,
            "tools": tool_defs(), "messages": msgs,
        });
        let resp = api.create(&body)?;
        let content = resp["content"].clone(); // appended unchanged
        msgs.push(json!({"role": "assistant", "content": content}));
        match resp["stop_reason"].as_str().unwrap_or("") {
            "end_turn" => {
                let answer = text_of(&content);
                println!(
                    "turn {turn}: stop_reason=end_turn answer_chars={}",
                    answer.len()
                );
                return Ok(Outcome {
                    answer,
                    tool_outputs,
                });
            }
            "tool_use" => {
                let results = run_tool_calls(&content, &mut tool_outputs)
                    .map_err(|e| format!("turn {turn}: {e}"))?;
                println!(
                    "turn {turn}: stop_reason=tool_use tool_calls={}",
                    results.len()
                );
                msgs.push(json!({"role": "user", "content": results}));
            }
            other => return Err(format!("turn {turn}: unexpected stop_reason {other:?}")),
        }
    }
    Err(format!("turn cap of {MAX_TURNS} reached without end_turn"))
}

// ===== Verification =====
/// The final answer must be non-empty and appear verbatim in a tool output.
fn verify(answer: &str, tool_outputs: &[String]) -> bool {
    let a = answer.trim();
    !a.is_empty() && tool_outputs.iter().any(|o| o.contains(a))
}

// ===== Harness =====
fn run(api: &dyn Messages, model: &str) -> Result<String, String> {
    let mut msgs = initial_messages();
    let out = agent_loop(api, model, &mut msgs)?;
    if !verify(&out.answer, &out.tool_outputs) {
        return Err("verification failed: final answer not found in tool output".into());
    }
    Ok(out.answer)
}

fn main() -> ExitCode {
    let key = match std::env::var("ANTHROPIC_API_KEY") {
        Ok(k) if !k.is_empty() => k,
        _ => {
            eprintln!("error: ANTHROPIC_API_KEY is not set");
            return ExitCode::FAILURE;
        }
    };
    // M1_LOOP_API_URL exists so tests can point the harness at a local server.
    let url = std::env::var("M1_LOOP_API_URL").unwrap_or(API_URL.into());
    let api = Http { key, url };
    match run(&api, &model_from(std::env::var("ANTHROPIC_MODEL").ok())) {
        Ok(answer) => {
            println!("answer: {}", answer.trim());
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
