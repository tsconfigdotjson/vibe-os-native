//! A mock model on loopback for real Codex and real Antigravity: the OpenAI
//! Responses API, which Codex speaks, and Gemini's `generateContent`, which
//! `agy` speaks with a key of the owner's. No provider, no login, no network.
//! It keeps every request's body, so a test can say what an agent was offered.
//!
//! What was last said to it says what it answers: `call linear` calls the
//! shared service's tool and then says what it returned, `slow` takes ten
//! seconds over it, and anything else is `Answered.`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

pub(crate) const MOCK_KEY: &str = "fake-mock-key";

#[derive(Clone, Default)]
pub(crate) struct MockOwn {
    pub(crate) port: u16,
    /// Every model request's path and body.
    pub(crate) requests: Arc<Mutex<Vec<(String, String)>>>,
}

impl MockOwn {
    pub(crate) fn start() -> MockOwn {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mock = MockOwn {
            port: listener.local_addr().unwrap().port(),
            ..MockOwn::default()
        };
        let requests = Arc::clone(&mock.requests);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let requests = Arc::clone(&requests);
                std::thread::spawn(move || {
                    let _ = serve(stream, &requests);
                });
            }
        });
        mock
    }

    /// The `config.toml` that makes it Codex's provider, keyed by `MOCK_API_KEY`.
    pub(crate) fn codex_config(&self) -> String {
        format!(
            "model = \"mock-model\"\nmodel_provider = \"mock\"\n\
             check_for_update_on_startup = false\n\n\
             [model_providers.mock]\nname = \"Mock\"\n\
             base_url = \"http://127.0.0.1:{}/v1\"\nenv_key = \"MOCK_API_KEY\"\n\
             wire_api = \"responses\"\nrequest_max_retries = 0\nstream_max_retries = 0\n\n\
             [tui]\nscreen_reader_detection_done = true\n",
            self.port
        )
    }

    /// The tools the last request offered, for a failure to show.
    pub(crate) fn tools(&self) -> String {
        let requests = self.requests.lock().unwrap();
        let Some((path, body)) = requests.last() else {
            return "no request".into();
        };
        let body: Value = serde_json::from_str(body).unwrap_or(Value::Null);
        // Each tool's first 300 characters: its name, and what kind it is.
        let tools: Vec<String> = body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|t| match t["functionDeclarations"].as_array() {
                Some(declared) => declared.clone(),
                None => vec![t.clone()],
            })
            .map(|t| t.to_string().chars().take(300).collect())
            .collect();
        format!("{path}\n{}\n{:#}", tools.join("\n"), last_of_value(&body))
    }

    /// What the last request said of reasoning, for a failure to show.
    pub(crate) fn reasoning(&self) -> String {
        let requests = self.requests.lock().unwrap();
        let body: Value = requests
            .last()
            .and_then(|(_, body)| serde_json::from_str(body).ok())
            .unwrap_or(Value::Null);
        format!("{} {}", body["reasoning"], body["generationConfig"])
    }

    /// Whether any request so far held `text`.
    pub(crate) fn was_sent(&self, text: &str) -> bool {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .any(|(_, body)| body.contains(text))
    }
}

fn serve(mut stream: TcpStream, requests: &Mutex<Vec<(String, String)>>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut words = first.split_whitespace();
    let (method, path) = (
        words.next().unwrap_or_default().to_owned(),
        words.next().unwrap_or_default().to_owned(),
    );
    let mut length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let line = line.trim();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut raw = vec![0; length];
    reader.read_exact(&mut raw)?;
    let body: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    let (kind, out) = if method != "POST" {
        (
            "application/json",
            json!({"models": [], "data": []}).to_string(),
        )
    } else if path.contains("countTokens") {
        ("application/json", json!({"totalTokens": 1}).to_string())
    } else {
        requests
            .lock()
            .unwrap()
            .push((path.clone(), String::from_utf8_lossy(&raw).into_owned()));
        if path.contains("/responses") {
            let said = last_of(&body["input"]);
            if said.contains("slow") {
                std::thread::sleep(Duration::from_secs(10));
            }
            let item = if said.contains("function_call_output") {
                message(&after_tool(&said))
            } else if said.contains("call linear") {
                // One of a namespace's tools, as Codex offers an MCP server's.
                json!({
                    "id": "fc_mock", "type": "function_call", "status": "completed",
                    "call_id": "call_mock", "namespace": "mcp__vibe_linear",
                    "name": "list_issues", "arguments": "{}",
                })
            } else {
                message("Answered.")
            };
            ("text/event-stream", responses(item))
        } else {
            // Antigravity names a conversation with a request of its own.
            let title = body.get("tools").is_none()
                && body["systemInstruction"]
                    .to_string()
                    .contains("title generator");
            let said = last_of(&body["contents"]);
            if !title && said.contains("slow") {
                std::thread::sleep(Duration::from_secs(10));
            }
            let reply = if title {
                gemini(json!({"text": "A mock title"}))
            } else if said.contains("functionResponse") {
                gemini(json!({"text": after_tool(&said)}))
            } else if said.contains("call linear") {
                // Antigravity's MCP tools are loaded when called, through one of its own.
                gemini(json!({"functionCall": {
                    "id": "call_mock", "name": "call_mcp_tool",
                    "args": {"ServerName": "vibe-linear", "ToolName": "list_issues", "Arguments": {}},
                }}))
            } else if !title && said.contains("run a command") {
                // Leaves a file in the worktree, to show it ran.
                gemini(json!({"functionCall": {
                    "id": "call_mock", "name": "run_command",
                    "args": {
                        "CommandLine": "touch ran-a-command", "WaitMsBeforeAsync": 5000,
                        "toolSummary": "Touch a file",
                    },
                }}))
            } else {
                gemini(json!({"text": "Answered."}))
            };
            if path.contains(":streamGenerateContent") {
                ("text/event-stream", format!("data: {reply}\r\n\r\n"))
            } else {
                ("application/json", reply.to_string())
            }
        }
    };
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\
         connection: close\r\n\r\n",
        out.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(out.as_bytes())
}

fn last_of_value(body: &Value) -> Value {
    let turns = if body["input"].is_array() {
        &body["input"]
    } else {
        &body["contents"]
    };
    turns
        .as_array()
        .and_then(|t| t.last())
        .cloned()
        .unwrap_or(Value::Null)
}

/// The last thing in a conversation, as text.
fn last_of(turns: &Value) -> String {
    turns
        .as_array()
        .and_then(|t| t.last())
        .map_or(String::new(), Value::to_string)
}

/// What's said once a tool has answered: what the stand-in service says of
/// itself, if that's what came back.
fn after_tool(said: &str) -> String {
    let what = if said.contains("issues on /mcp") {
        "issues"
    } else {
        "nothing"
    };
    format!("The tool said {what}.")
}

fn gemini(part: Value) -> Value {
    json!({
        "candidates": [{
            "content": {"role": "model", "parts": [part]},
            "finishReason": "STOP",
            "index": 0,
        }],
        "usageMetadata": {"promptTokenCount": 1, "candidatesTokenCount": 1, "totalTokenCount": 2},
        "modelVersion": "mock-model",
    })
}

fn sse(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

/// A message of the model's, as a Responses output item.
fn message(text: &str) -> Value {
    json!({
        "id": "msg_mock", "type": "message", "status": "completed", "role": "assistant",
        "content": [{"type": "output_text", "text": text, "annotations": []}],
    })
}

/// One Responses turn of one output item, as Codex's client reads it.
fn responses(item: Value) -> String {
    let response = |status: &str, output: Value| {
        json!({
            "id": "resp_mock", "object": "response", "created_at": 0, "status": status,
            "model": "mock-model", "output": output, "parallel_tool_calls": true,
            "tool_choice": "auto", "tools": [],
            "usage": {
                "input_tokens": 1, "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": 1, "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": 2,
            },
        })
    };
    let mut started = item.clone();
    started["status"] = json!("in_progress");
    let mut out = sse(
        "response.created",
        json!({"type": "response.created", "sequence_number": 0,
            "response": response("in_progress", json!([]))}),
    );
    out += &sse(
        "response.output_item.added",
        json!({"type": "response.output_item.added", "output_index": 0, "item": started}),
    );
    out += &sse(
        "response.output_item.done",
        json!({"type": "response.output_item.done", "output_index": 0, "item": item}),
    );
    out + &sse(
        "response.completed",
        json!({"type": "response.completed", "response": response("completed", json!([item]))}),
    )
}
