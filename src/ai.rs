use std::collections::BTreeSet;
use std::io::Write;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::AppState;
use crate::Channel;
use crate::logfiles::{channel_dates, today_date};
use crate::tools::{
    self, day_lines, execute_activity, execute_read, execute_search, validate_channel,
};

pub const ANTHROPIC_MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
/// Room for adaptive thinking, which counts toward it, plus one tool call or answer.
const MAX_RESPONSE_TOKENS: u32 = 16_000;
/// Haiku 5.5's default, sent explicitly so a model change does not shift it.
const EFFORT: &str = "medium";
/// Old tool results are cleared server-side once a prompt passes this; the newest
/// KEEP_TOOL_USES stay, since `copy` works from their line numbers.
const CLEAR_TOOL_RESULTS_AT: u64 = 60_000;
const KEEP_TOOL_USES: u64 = 4;
/// Clearing invalidates the cache, so a pass must free at least this many tokens.
const CLEAR_AT_LEAST: u64 = 10_000;
/// A session whose prompt still passes this stops and keeps what it found;
/// Haiku 5.5 bills prompts over 100K tokens at five times the rate.
const MAX_PROMPT_TOKENS: u64 = 90_000;

/// Who an ask session bills its Anthropic requests to.
pub struct AskClient {
    /// The ask_id cookie value.
    pub id: String,
    /// The client address, see `Limits::client_addr`.
    pub addr: std::net::IpAddr,
}

pub enum SseEvent {
    ToolCall {
        name: String,
        input_summary: String,
    },
    ToolResult {
        name: String,
        output_preview: String,
    },
    Display(String),
    Done {
        url: String,
        output: String,
    },
    Error(String),
}

const DEFAULT_SYSTEM_PROMPT: &str = "\
You are an IRC log search assistant. Search IRC logs using tools and compile relevant excerpts into an output document.

Workflow:
1. Use display to tell the user what you're searching for
2. Find the messages: activity shows which days had discussion, read goes through a day in order, search finds messages by regex across days (use n first to gauge volume, then C for context)
3. Use copy to include relevant log lines in the output
4. Use output to add titles, separators, and factual summaries
5. Use done to save and finish -- you MUST always call done to produce a result

Rules:
- The user message names the channel to search by default and gives today's date; search other channels only when the question calls for it
- Joins, parts, quits, nick changes and server notices are hidden unless you ask for events; they are not discussion, so leave them out of summaries unless the question is about them
- Only retrieve and summarize IRC log content
- Summaries must be grounded in the log data -- no speculation
- If the query is unrelated to IRC log search, call abort immediately
- NEVER respond with just text -- always produce an output document via done
- Format all output text as markdown (headings, lists, code blocks for log excerpts)
";

fn build_system_prompt(state: &AppState) -> String {
    let ai_config = state
        .config
        .ai
        .as_ref()
        .unwrap();
    let base = ai_config
        .system_prompt
        .as_deref()
        .unwrap_or(DEFAULT_SYSTEM_PROMPT);
    let mut prompt = String::from(base);
    prompt.push_str("\nAvailable channels:\n");
    collect_channels(&state.channels, &mut prompt);
    prompt
}

fn collect_channels(node: &crate::ChannelNode, out: &mut String) {
    if let Some(channel) = &node.channel {
        let path = channel
            .path_segments
            .join("/");
        let dates = channel_dates(channel);
        if let (Some(first), Some(last)) = (dates.first(), dates.last()) {
            out.push_str(&format!(
                "- {} ({} to {}, {} files)\n",
                path,
                first,
                last,
                dates.len()
            ));
        }
    }
    for child in node
        .children
        .values()
    {
        collect_channels(child, out);
    }
}

fn build_tool_definitions() -> Vec<Value> {
    let mut definitions = tools::definitions();
    definitions.extend([
        json!({
            "name": "copy",
            "description": "Copy specific line ranges from a log file into the output buffer.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel path"
                    },
                    "date": {
                        "type": "string",
                        "description": "Date YYYY-MM-DD"
                    },
                    "lines": {
                        "type": "string",
                        "description": "Line spec: e.g. \"1,5,10,20-30,300-320\""
                    }
                },
                "required": ["channel", "date", "lines"]
            }
        }),
        json!({
            "name": "output",
            "description": "Append text to the output buffer (titles, separators, summaries).",
            "input_schema": {
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Text to append"
                    },
                    "clear": {
                        "type": "boolean",
                        "description": "Clear the buffer before appending"
                    }
                },
                "required": ["text"]
            }
        }),
        json!({
            "name": "done",
            "description": "Save the output buffer to a file and finish the session.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "title": {
                        "type": "string",
                        "description": "Title for the output file (used to generate filename slug)"
                    }
                },
                "required": ["title"]
            }
        }),
        json!({
            "name": "display",
            "description": "Show a progress message to the user in real-time.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "Message to display"
                    }
                },
                "required": ["text"]
            }
        }),
        json!({
            "name": "abort",
            "description": "Cancel the session (use when the query is unrelated to IRC log search).",
            "input_schema": {
                "type": "object",
                "properties": {},
            }
        }),
    ]);
    definitions
}

fn execute_copy(input: &Value, state: &AppState, output_buf: &mut String) -> String {
    let channel_path = match input["channel"].as_str() {
        Some(c) => c,
        None => return "error: channel is required".into(),
    };
    let date = match input["date"].as_str() {
        Some(d) if d.len() == 10 => d,
        _ => return "error: date (YYYY-MM-DD) is required".into(),
    };
    let lines_spec = match input["lines"].as_str() {
        Some(l) => l,
        None => return "error: lines spec is required".into(),
    };

    let channel = match validate_channel(channel_path, &state.channels) {
        Ok(c) => c,
        Err(e) => return e.to_string(),
    };

    let line_nums = match parse_line_spec(lines_spec) {
        Ok(nums) => nums,
        Err(e) => return e,
    };

    if line_nums.len() > 500 {
        return "error: max 500 lines per copy".into();
    }

    let Some((all_lines, _)) = day_lines(channel, date) else {
        return format!("no log for {date} in {channel_path}");
    };
    output_buf.push_str(&format!("--- {channel_path} {date} ---\n"));
    let mut copied = 0;
    for n in &line_nums {
        if *n == 0 || *n > all_lines.len() {
            continue;
        }
        output_buf.push_str(&all_lines[*n - 1]);
        output_buf.push('\n');
        copied += 1;
    }

    if output_buf.len() > 100_000 {
        output_buf.truncate(output_buf.floor_char_boundary(100_000));
        return format!("copied {copied} lines (output buffer truncated to 100KB)");
    }

    format!("copied {copied} lines")
}

fn execute_output(input: &Value, output_buf: &mut String) -> String {
    let text = input["text"]
        .as_str()
        .unwrap_or("");
    if input["clear"]
        .as_bool()
        .unwrap_or(false)
    {
        output_buf.clear();
    }
    output_buf.push_str(text);
    output_buf.push('\n');

    if output_buf.len() > 100_000 {
        output_buf.truncate(output_buf.floor_char_boundary(100_000));
        return "appended (output buffer truncated to 100KB)".into();
    }

    "ok".into()
}

fn execute_done(
    input: &Value,
    state: &AppState,
    output_buf: &str,
    tx: &mpsc::UnboundedSender<SseEvent>,
) -> String {
    let title = match input["title"].as_str() {
        Some(t) if !t.is_empty() => t,
        _ => return "error: title is required".into(),
    };

    let ai_config = state
        .config
        .ai
        .as_ref()
        .unwrap();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let slug = slugify(title);
    let stem = match write_new_output(&ai_config.output_dir, &format!("{ts}-{slug}"), output_buf) {
        Ok(stem) => stem,
        Err(e) => {
            eprintln!(
                "ai: failed to write {ts}-{slug}.md in {}: {e}",
                ai_config
                    .output_dir
                    .display()
            );
            return format!("error writing file: {e}");
        }
    };

    let base_path = &state
        .config
        .base_path;
    let url = format!("{base_path}/ask/output/{stem}.html");

    let _ = tx.send(SseEvent::Done {
        url: url.clone(),
        output: output_buf.to_string(),
    });

    format!("saved: {url}")
}

/// Writes `{stem}.md`, or `{stem}-2.md` and up when another session already took
/// the name, and returns the stem used.
fn write_new_output(dir: &std::path::Path, stem: &str, content: &str) -> std::io::Result<String> {
    for n in 1..=100 {
        let candidate = if n == 1 {
            stem.to_owned()
        } else {
            format!("{stem}-{n}")
        };
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.join(format!("{candidate}.md")));
        match file {
            Ok(mut file) => {
                file.write_all(content.as_bytes())?;
                return Ok(candidate);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!("{stem}.md and 99 numbered variants exist"),
    ))
}

fn execute_display(input: &Value, tx: &mpsc::UnboundedSender<SseEvent>) -> String {
    let text = input["text"]
        .as_str()
        .unwrap_or("");
    let _ = tx.send(SseEvent::Display(text.to_string()));
    "ok".into()
}

fn execute_abort(tx: &mpsc::UnboundedSender<SseEvent>) -> String {
    let _ = tx.send(SseEvent::Error("no relevant results found".into()));
    "aborted".into()
}

pub async fn run_ai_session(
    query: String,
    channel: Channel,
    state: Arc<AppState>,
    billed_to: AskClient,
    tx: mpsc::UnboundedSender<SseEvent>,
) {
    let ai_config = match &state
        .config
        .ai
    {
        Some(c) => c,
        None => {
            let _ = tx.send(SseEvent::Error("AI not configured".into()));
            return;
        }
    };
    let client = match &state.reqwest_client {
        Some(c) => c.clone(),
        None => {
            let _ = tx.send(SseEvent::Error("HTTP client not available".into()));
            return;
        }
    };

    #[cfg(not(test))]
    let api_url = ANTHROPIC_MESSAGES_URL;
    #[cfg(test)]
    let api_url = state
        .api_url
        .as_str();

    let system_prompt = build_system_prompt(&state);
    let tools = build_tool_definitions();
    let model = ai_config
        .model
        .clone();
    let api_key = ai_config
        .api_key
        .clone();

    // Scope goes in the user message, not the system prompt: system_prompt is
    // user-overridable, and the tools+system prefix is cached.
    let channel_path = channel
        .path_segments
        .join("/");
    // Newlines stripped so a query cannot forge its own scope line below.
    let query = query.replace(['\n', '\r'], " ");
    let mut messages: Vec<Value> = vec![json!({
        "role": "user",
        "content": format!(
            "Today's date (UTC): {today}\n\
             Default channel to search: {channel_path}\n\
             Search other channels only if the question below names them.\n\n\
             Question:\n{query}",
            today = today_date(),
        ),
    })];

    // The tools+system prefix is the same for every session; the top-level
    // cache_control below covers the growing conversation.
    let mut tools = tools;
    if let Some(last_tool) = tools.last_mut() {
        last_tool["cache_control"] = json!({"type": "ephemeral"});
    }

    let max_tool_calls = ai_config.max_tool_calls;

    let mut output_buf = String::new();
    // Prompt size the API reported for the last request, cached parts included.
    let mut prompt_tokens = 0;

    for iteration in 0..max_tool_calls {
        // The permit is held for the whole session, so a client that disconnects
        // would otherwise keep billing and block the next request.
        if tx.is_closed() {
            eprintln!("ask: client disconnected, abandoning session");
            return;
        }

        if prompt_tokens > MAX_PROMPT_TOKENS {
            let reason = format!("the conversation passed {MAX_PROMPT_TOKENS} tokens");
            finish_early(&reason, &query, &state, &output_buf, &tx);
            return;
        }

        // serve_ask_stream charged the first request before starting the session.
        if iteration > 0 {
            if let Err(refusal) = state
                .limits
                .charge_ask(&billed_to.id, billed_to.addr)
            {
                let _ = tx.send(SseEvent::Error(refusal.to_string()));
                return;
            }
        }

        // Earlier messages are never edited: Haiku 5.5 rejects replayed thinking
        // blocks once anything before them changes.
        let body = json!({
            "model": model,
            "max_tokens": MAX_RESPONSE_TOKENS,
            "output_config": {"effort": EFFORT},
            "cache_control": {"type": "ephemeral"},
            "context_management": {"edits": [{
                "type": "clear_tool_uses_20250919",
                "trigger": {"type": "input_tokens", "value": CLEAR_TOOL_RESULTS_AT},
                "keep": {"type": "tool_uses", "value": KEEP_TOOL_USES},
                "clear_at_least": {"type": "input_tokens", "value": CLEAR_AT_LEAST},
            }]},
            "system": [{
                "type": "text",
                "text": system_prompt,
            }],
            "messages": messages,
            "tools": tools,
        });

        let resp = match client
            .post(api_url)
            .header("x-api-key", &api_key)
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "context-management-2025-06-27")
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("ai: API request failed: {e}");
                let _ = tx.send(SseEvent::Error(format!("API request failed: {e}")));
                return;
            }
        };

        let status = resp.status();
        let resp_text = match resp
            .text()
            .await
        {
            Ok(t) => t,
            Err(e) => {
                eprintln!("ai: API read failed: {e}");
                let _ = tx.send(SseEvent::Error(format!("API read failed: {e}")));
                return;
            }
        };

        if !status.is_success() {
            eprintln!("ai: API error {status}: {resp_text}");
            let _ = tx.send(SseEvent::Error(format!("API error {status}")));
            return;
        }

        let resp_json: Value = match serde_json::from_str(&resp_text) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("ai: invalid API response: {e}");
                let _ = tx.send(SseEvent::Error(format!("invalid API response: {e}")));
                return;
            }
        };

        if let Some(usage) = resp_json.get("usage") {
            let input = usage["input_tokens"]
                .as_u64()
                .unwrap_or(0);
            let cache_create = usage["cache_creation_input_tokens"]
                .as_u64()
                .unwrap_or(0);
            let cache_read = usage["cache_read_input_tokens"]
                .as_u64()
                .unwrap_or(0);
            let output = usage["output_tokens"]
                .as_u64()
                .unwrap_or(0);
            eprintln!(
                "ai: tokens: input={input} cache_create={cache_create} cache_read={cache_read} output={output}"
            );
            prompt_tokens = input + cache_create + cache_read;
        }
        for edit in resp_json["context_management"]["applied_edits"]
            .as_array()
            .into_iter()
            .flatten()
        {
            eprintln!(
                "ai: context editing cleared {} tool uses, {} input tokens",
                edit["cleared_tool_uses"], edit["cleared_input_tokens"]
            );
        }

        let stop_reason = resp_json["stop_reason"]
            .as_str()
            .unwrap_or("");
        let content = resp_json["content"].as_array();

        if stop_reason == "end_turn" {
            let mut text_content = String::new();
            if let Some(blocks) = content {
                for block in blocks {
                    if block["type"].as_str() == Some("text") {
                        if let Some(text) = block["text"].as_str() {
                            text_content.push_str(text);
                        }
                    }
                }
            }

            if !text_content
                .trim()
                .is_empty()
            {
                output_buf.push_str(&text_content);
                output_buf.push('\n');
            }

            if !output_buf
                .trim()
                .is_empty()
            {
                let done_input = json!({"title": query});
                execute_done(&done_input, &state, &output_buf, &tx);
            } else {
                let _ = tx.send(SseEvent::Error("no results found".into()));
            }
            return;
        }

        if stop_reason == "tool_use" {
            let Some(blocks) = content else { return };
            let blocks: Vec<Value> = blocks.clone();

            messages.push(json!({
                "role": "assistant",
                "content": blocks,
            }));

            let mut tool_results: Vec<Value> = Vec::new();
            let mut should_stop = false;

            for block in &blocks {
                if block["type"].as_str() != Some("tool_use") {
                    continue;
                }

                let tool_name = block["name"]
                    .as_str()
                    .unwrap_or("");
                let tool_id = block["id"]
                    .as_str()
                    .unwrap_or("");
                let tool_input = &block["input"];

                let silent = matches!(tool_name, "display" | "abort");

                if !silent {
                    let input_summary = summarize_input(tool_name, tool_input);
                    let _ = tx.send(SseEvent::ToolCall {
                        name: tool_name.to_string(),
                        input_summary,
                    });
                }

                let result = match tool_name {
                    "search" | "read" | "activity" => {
                        let state = Arc::clone(&state);
                        let input = tool_input.clone();
                        let name = tool_name.to_owned();
                        tokio::task::spawn_blocking(move || match name.as_str() {
                            "search" => execute_search(&input, &state),
                            "read" => execute_read(&input, &state),
                            _ => execute_activity(&input, &state),
                        })
                        .await
                        .map_err(|e| format!("{tool_name} failed: {e}"))
                        .and_then(|r| r.map_err(|e| e.report()))
                    }
                    "copy" => Ok(execute_copy(tool_input, &state, &mut output_buf)),
                    "output" => Ok(execute_output(tool_input, &mut output_buf)),
                    "done" => {
                        should_stop = true;
                        Ok(execute_done(tool_input, &state, &output_buf, &tx))
                    }
                    "display" => Ok(execute_display(tool_input, &tx)),
                    "abort" => {
                        should_stop = true;
                        Ok(execute_abort(&tx))
                    }
                    _ => Err(format!("unknown tool: {tool_name}")),
                };

                if !silent {
                    let (Ok(text) | Err(text)) = &result;
                    let _ = tx.send(SseEvent::ToolResult {
                        name: tool_name.to_string(),
                        output_preview: text.clone(),
                    });
                }

                tool_results.push(tool_result(tool_id, result));
            }

            messages.push(json!({
                "role": "user",
                "content": tool_results,
            }));

            if should_stop {
                return;
            }
        } else {
            let msg = match stop_reason {
                "refusal" => format!(
                    "the model declined this question ({})",
                    resp_json["stop_details"]["category"]
                        .as_str()
                        .unwrap_or("no category given")
                ),
                "max_tokens" => format!("the model's reply exceeded {MAX_RESPONSE_TOKENS} tokens"),
                other => format!("unexpected stop_reason: {other}"),
            };
            eprintln!("ai: session stopped: {msg}");
            let _ = tx.send(SseEvent::Error(msg));
            return;
        }
    }
    let reason = format!("stopped after {max_tool_calls} API requests");
    finish_early(&reason, &query, &state, &output_buf, &tx);
}

/// The tool_result block for one call; a refused call is flagged is_error.
fn tool_result(tool_use_id: &str, result: Result<String, String>) -> Value {
    match result {
        Ok(content) => json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": content,
        }),
        Err(content) => json!({
            "type": "tool_result",
            "tool_use_id": tool_use_id,
            "content": content,
            "is_error": true,
        }),
    }
}

/// Ends a session that stopped before calling done: saves what the output buffer
/// holds and says why it is partial, or reports `reason` alone.
fn finish_early(
    reason: &str,
    query: &str,
    state: &AppState,
    output_buf: &str,
    tx: &mpsc::UnboundedSender<SseEvent>,
) {
    eprintln!("ai: session stopped early: {reason}");
    if output_buf
        .trim()
        .is_empty()
    {
        let _ = tx.send(SseEvent::Error(reason.to_owned()));
        return;
    }
    let _ = tx.send(SseEvent::Display(format!(
        "{reason}; saving what was found so far"
    )));
    execute_done(&json!({"title": query}), state, output_buf, tx);
}

fn summarize_input(tool_name: &str, input: &Value) -> String {
    match tool_name {
        "search" => {
            let pattern = input["pattern"]
                .as_str()
                .unwrap_or("?");
            let channel = input["channel"]
                .as_str()
                .unwrap_or("?");
            let mut s = format!("pattern={pattern:?}, channel={channel}");
            if let Some(date) = input["date"].as_str() {
                s.push_str(&format!(", date={date}"));
            }
            if let Some(from) = input["from_date"].as_str() {
                s.push_str(&format!(", from={from}"));
            }
            if let Some(to) = input["to_date"].as_str() {
                s.push_str(&format!(", to={to}"));
            }
            if let Some(order) = input["order"].as_str() {
                s.push_str(&format!(", order={order}"));
            }
            if input["n"]
                .as_bool()
                .unwrap_or(false)
            {
                s.push_str(", count-only");
            }
            if let Some(c) = input["C"].as_u64() {
                s.push_str(&format!(", C={c}"));
            }
            if input["events"]
                .as_bool()
                .unwrap_or(false)
            {
                s.push_str(", with events");
            }
            s
        }
        "activity" => {
            let channel = input["channel"]
                .as_str()
                .unwrap_or("?");
            let from = input["from_date"]
                .as_str()
                .unwrap_or("first log");
            let to = input["to_date"]
                .as_str()
                .unwrap_or("last log");
            format!("{channel} {from} to {to}")
        }
        "read" => {
            let channel = input["channel"]
                .as_str()
                .unwrap_or("?");
            let date = input["date"]
                .as_str()
                .unwrap_or("?");
            let from = input["from_line"]
                .as_u64()
                .unwrap_or(1);
            let mut s = format!("{channel} {date} from line {from}");
            if input["events"]
                .as_bool()
                .unwrap_or(false)
            {
                s.push_str(", with events");
            }
            s
        }
        "copy" => {
            let channel = input["channel"]
                .as_str()
                .unwrap_or("?");
            let date = input["date"]
                .as_str()
                .unwrap_or("?");
            let lines = input["lines"]
                .as_str()
                .unwrap_or("?");
            format!("{channel} {date} lines={lines}")
        }
        "output" => {
            let text = input["text"]
                .as_str()
                .unwrap_or("");
            let preview = &text[..text.floor_char_boundary(60)];
            format!("{preview:?}")
        }
        "done" => {
            let title = input["title"]
                .as_str()
                .unwrap_or("?");
            format!("title={title:?}")
        }
        "display" => {
            let text = input["text"]
                .as_str()
                .unwrap_or("");
            let preview = &text[..text.floor_char_boundary(80)];
            preview.to_string()
        }
        "abort" => String::new(),
        _ => format!("{input}"),
    }
}

pub fn slugify(title: &str) -> String {
    let mut slug = String::with_capacity(title.len());
    for c in title.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() || c == '-' {
            slug.push(c);
        } else {
            slug.push('-');
        }
    }
    let slug = slug
        .trim_matches('-')
        .to_string();
    if slug.len() > 120 {
        slug[..120]
            .trim_end_matches('-')
            .to_string()
    } else {
        slug
    }
}

pub fn parse_line_spec(spec: &str) -> Result<BTreeSet<usize>, String> {
    if spec.is_empty() {
        return Err("empty line spec".into());
    }
    if !spec
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b',' || b == b'-')
    {
        return Err("invalid line spec: only digits, commas, and hyphens allowed".into());
    }

    let mut result = BTreeSet::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if let Some((start_s, end_s)) = part.split_once('-') {
            let start: usize = start_s
                .parse()
                .map_err(|_| format!("invalid number: {start_s}"))?;
            let end: usize = end_s
                .parse()
                .map_err(|_| format!("invalid number: {end_s}"))?;
            if start == 0 || end == 0 {
                return Err("line numbers must be >= 1".into());
            }
            if end < start {
                return Err(format!("invalid range: {start}-{end}"));
            }
            if end - start > 500 {
                return Err("range too large (max 500 lines)".into());
            }
            for n in start..=end {
                result.insert(n);
            }
        } else {
            let n: usize = part
                .parse()
                .map_err(|_| format!("invalid number: {part}"))?;
            if n == 0 {
                return Err("line numbers must be >= 1".into());
            }
            result.insert(n);
        }
    }

    if result.len() > 500 {
        return Err("too many lines (max 500)".into());
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::LogFormat;
    use crate::test_support::{add_channel, app_state, tempdir};
    use crate::{ChannelDir, ChannelNode};

    /// A `#c` channel whose directory has a `secret1.log` sibling.
    fn state_with_secret_sibling(root: &std::path::Path) -> AppState {
        let dir = root.join("#c");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("2026-01-01.log"),
            "2026-01-01T00:00:00Z <a> SECRET? no\n",
        )
        .unwrap();
        std::fs::write(
            root.join("secret1.log"),
            "2026-01-01T00:00:00Z <a> SECRET\n",
        )
        .unwrap();
        let mut channels = ChannelNode::default();
        add_channel(
            &mut channels,
            &["#c"],
            vec![ChannelDir {
                path: dir,
                format: LogFormat::Iso8601,
            }],
        );
        app_state(channels, "logs_dirs: []")
    }

    #[test]
    fn tool_result_flags_refused_calls() {
        let ok = tool_result("t1", Ok("found".into()));
        assert_eq!(ok["content"], "found");
        assert!(
            ok.get("is_error")
                .is_none(),
            "{ok}"
        );
        let refused = tool_result("t2", Err("unknown channel: #x".into()));
        assert_eq!(refused["is_error"], true);
        assert_eq!(refused["tool_use_id"], "t2");
    }

    #[test]
    fn copy_numbers_lines_as_read_does() {
        let root = tempdir();
        let state = crate::tools::tests::state_with_days(root.path());
        let read = execute_read(&json!({"channel": "#c", "date": "2026-01-01"}), &state).unwrap();
        assert!(
            read.contains("    3: [00:00:03] <a> first message\n"),
            "{read}"
        );
        let mut buf = String::new();
        execute_copy(
            &json!({"channel": "#c", "date": "2026-01-01", "lines": "3"}),
            &state,
            &mut buf,
        );
        assert!(buf.ends_with("[00:00:03] <a> first message\n"), "{buf}");
    }

    #[test]
    fn same_named_outputs_do_not_overwrite_each_other() {
        let dir = tempdir();
        let first = write_new_output(dir.path(), "1-t", "one").unwrap();
        let second = write_new_output(dir.path(), "1-t", "two").unwrap();
        assert_eq!((first.as_str(), second.as_str()), ("1-t", "1-t-2"));
        let read = |stem: &str| {
            std::fs::read_to_string(
                dir.path()
                    .join(format!("{stem}.md")),
            )
            .unwrap()
        };
        assert_eq!((read(&first), read(&second)), ("one".into(), "two".into()));
    }

    #[test]
    fn tools_cannot_read_outside_the_channel_dir() {
        let root = tempdir();
        let state = state_with_secret_sibling(root.path());
        let date = "../secret1";
        let control = execute_search(
            &json!({"pattern": "SECRET", "channel": "#c", "date": "2026-01-01"}),
            &state,
        )
        .unwrap();
        assert!(control.contains("SECRET? no"), "{control}");

        let out = execute_search(
            &json!({"pattern": "SECRET", "channel": "#c", "date": date}),
            &state,
        )
        .unwrap();
        assert!(!out.contains("<a> SECRET\n"), "{out}");

        let mut buf = String::new();
        execute_copy(
            &json!({"channel": "#c", "date": date, "lines": "1"}),
            &state,
            &mut buf,
        );
        assert!(!buf.contains("<a> SECRET\n"), "{buf}");
    }

    #[test]
    fn truncation_respects_char_boundaries() {
        let text = format!("{}é", "a".repeat(59));
        assert!(summarize_input("output", &json!({"text": text})).starts_with("\"aaa"));
        let text = format!("{}é", "a".repeat(79));
        assert_eq!(
            summarize_input("display", &json!({"text": text})),
            "a".repeat(79)
        );

        let text = format!("{}é", "a".repeat(99_999));
        let mut buf = String::new();
        execute_output(&json!({"text": text}), &mut buf);
        assert_eq!(buf, "a".repeat(99_999));
    }

    #[test]
    fn test_slugify_basic() {
        assert_eq!(slugify("Hello World"), "hello-world");
    }

    #[test]
    fn test_slugify_date_prefix() {
        assert_eq!(
            slugify("2025-05-04--irc-bcache---promote-target"),
            "2025-05-04--irc-bcache---promote-target"
        );
    }

    #[test]
    fn test_slugify_special_chars() {
        assert_eq!(slugify("foo/bar: baz!"), "foo-bar--baz");
    }

    #[test]
    fn test_slugify_trim_hyphens() {
        assert_eq!(slugify("---hello---"), "hello");
    }

    #[test]
    fn test_slugify_truncate() {
        let long = "a".repeat(200);
        let slug = slugify(&long);
        assert!(slug.len() <= 120);
    }

    #[test]
    fn test_parse_line_spec_single() {
        let result = parse_line_spec("5").unwrap();
        assert_eq!(result, BTreeSet::from([5]));
    }

    #[test]
    fn test_parse_line_spec_list() {
        let result = parse_line_spec("1,5,10").unwrap();
        assert_eq!(result, BTreeSet::from([1, 5, 10]));
    }

    #[test]
    fn test_parse_line_spec_range() {
        let result = parse_line_spec("20-25").unwrap();
        assert_eq!(result, BTreeSet::from([20, 21, 22, 23, 24, 25]));
    }

    #[test]
    fn test_parse_line_spec_mixed() {
        let result = parse_line_spec("1,5,20-22").unwrap();
        assert_eq!(result, BTreeSet::from([1, 5, 20, 21, 22]));
    }

    #[test]
    fn test_parse_line_spec_zero() {
        assert!(parse_line_spec("0").is_err());
    }

    #[test]
    fn test_parse_line_spec_invalid() {
        assert!(parse_line_spec("abc").is_err());
    }

    #[test]
    fn test_parse_line_spec_empty() {
        assert!(parse_line_spec("").is_err());
    }

    #[test]
    fn test_parse_line_spec_reversed_range() {
        assert!(parse_line_spec("30-20").is_err());
    }
}
