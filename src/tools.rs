//! The read-only log tools: search, activity and read.
//!
//! The ask model and the public HTTP API under /api call these functions with
//! the same JSON schemas, so a change here changes both. Output is plain text
//! bounded by MAX_SEARCH_OUTPUT per call and MAX_DAYS_SCANNED days.

use std::collections::BTreeSet;

use serde_json::{Value, json};

use crate::AppState;
use crate::Channel;
use crate::logfiles::{channel_dates, read_log_file, resolve_log_path};
use crate::parser::{LogFormat, parse_line};

/// The input schemas of search, activity and read, in the Messages API's shape.
pub fn definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "search",
            "description": "Grep-like search through IRC logs. Returns matching lines with line numbers.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Case-insensitive regex pattern to search for"
                    },
                    "channel": {
                        "type": "string",
                        "description": "Channel path (e.g. \"OFTC/#bcachefs-dev\")"
                    },
                    "date": {
                        "type": "string",
                        "description": "Specific date YYYY-MM-DD to search"
                    },
                    "from_date": {
                        "type": "string",
                        "description": "Start of date range YYYY-MM-DD (inclusive)"
                    },
                    "to_date": {
                        "type": "string",
                        "description": "End of date range YYYY-MM-DD (inclusive)"
                    },
                    "order": {
                        "type": "string",
                        "enum": ["newest", "oldest"],
                        "description": "Search order: newest-first (default) or oldest-first"
                    },
                    "A": {
                        "type": "integer",
                        "description": "Lines of context after each match"
                    },
                    "B": {
                        "type": "integer",
                        "description": "Lines of context before each match"
                    },
                    "C": {
                        "type": "integer",
                        "description": "Lines of context before and after each match"
                    },
                    "n": {
                        "type": "boolean",
                        "description": "Count-only mode: return match count per date instead of lines"
                    },
                    "events": {
                        "type": "boolean",
                        "description": "Include joins, parts, quits, nick changes and server notices (default false: only messages and actions are searched)"
                    },
                    "c": {
                        "type": "integer",
                        "description": "Max number of matching lines to return (default 50)"
                    }
                },
                "required": ["pattern", "channel"]
            }
        }),
        json!({
            "name": "activity",
            "description": "Message count per day for a channel, newest day first. Days with logs but no messages (only joins, quits and notices) are counted in the summary line, not listed. Use it to find when a channel was active before reading or searching.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel path (e.g. \"OFTC/#bcachefs-dev\")"
                    },
                    "from_date": {
                        "type": "string",
                        "description": "Start of date range YYYY-MM-DD (inclusive)"
                    },
                    "to_date": {
                        "type": "string",
                        "description": "End of date range YYYY-MM-DD (inclusive)"
                    }
                },
                "required": ["channel"]
            }
        }),
        json!({
            "name": "read",
            "description": "Read one day of a channel's log in order, messages only, with line numbers. Long days come in pages: the result ends with the from_line to continue from, or with the end of the day.",
            "input_schema": {
                "type": "object",
                "properties": {
                    "channel": {
                        "type": "string",
                        "description": "Channel path (e.g. \"OFTC/#bcachefs-dev\")"
                    },
                    "date": {
                        "type": "string",
                        "description": "Date YYYY-MM-DD"
                    },
                    "from_line": {
                        "type": "integer",
                        "description": "Line number to start from (default 1)"
                    },
                    "events": {
                        "type": "boolean",
                        "description": "Include joins, parts, quits, nick changes and server notices (default false)"
                    }
                },
                "required": ["channel", "date"]
            }
        }),
    ]
}

/// One line per channel with logs: its path, first and last day, file count.
pub fn channel_list(channels: &crate::ChannelNode) -> String {
    let mut out = String::new();
    collect_channels(channels, &mut out);
    out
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

/// Why a tool call was refused; an answer such as "no matches" is not an error.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("{0} is required")]
    Missing(&'static str),
    #[error("invalid regex")]
    BadRegex(#[from] regex::Error),
    #[error("unknown channel: {0}")]
    UnknownChannel(String),
    #[error("not a channel: {0}")]
    NotAChannel(String),
}

impl ToolError {
    /// The message with its causes, such as the regex parser's position and
    /// reason under "invalid regex".
    pub fn report(&self) -> String {
        let mut out = self.to_string();
        let mut source = std::error::Error::source(self);
        while let Some(cause) = source {
            out.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        out
    }
}

pub fn validate_channel<'a>(
    channel_path: &str,
    channels: &'a crate::ChannelNode,
) -> Result<&'a Channel, ToolError> {
    let segments: Vec<&str> = channel_path
        .split('/')
        .collect();
    let mut node = channels;
    for seg in &segments {
        match node
            .children
            .get(*seg)
        {
            Some(child) => node = child,
            None => return Err(ToolError::UnknownChannel(channel_path.to_owned())),
        }
    }
    match &node.channel {
        Some(ch) => Ok(ch),
        None => Err(ToolError::NotAChannel(channel_path.to_owned())),
    }
}

/// The input's channel parameter and the channel it names.
fn channel_input<'a>(
    input: &'a Value,
    state: &'a AppState,
) -> Result<(&'a str, &'a Channel), ToolError> {
    let path = input["channel"]
        .as_str()
        .ok_or(ToolError::Missing("channel"))?;
    Ok((path, validate_channel(path, &state.channels)?))
}

pub fn execute_search(input: &Value, state: &AppState) -> Result<String, ToolError> {
    let pattern = input["pattern"]
        .as_str()
        .filter(|p| !p.is_empty())
        .ok_or(ToolError::Missing("pattern"))?;
    let (channel_path, channel) = channel_input(input, state)?;
    let re = regex::RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()?;

    let count_only = input["n"]
        .as_bool()
        .unwrap_or(false);
    let include_events = input["events"]
        .as_bool()
        .unwrap_or(false);
    let max_results = input["c"]
        .as_u64()
        .unwrap_or(50) as usize;
    let context_after = input["C"]
        .as_u64()
        .unwrap_or(0)
        .max(
            input["A"]
                .as_u64()
                .unwrap_or(0),
        ) as usize;
    let context_before = input["C"]
        .as_u64()
        .unwrap_or(0)
        .max(
            input["B"]
                .as_u64()
                .unwrap_or(0),
        ) as usize;

    let dates = match input["date"]
        .as_str()
        .filter(|d| d.len() == 10)
    {
        Some(date) => vec![date.to_string()],
        None => dates_in_range(channel, input),
    };

    let mut out = String::new();
    let mut total_matches = 0;
    let mut days_with_logs = 0;

    'dates: for date in &dates {
        if days_with_logs >= MAX_DAYS_SCANNED {
            out.push_str(&format!("\n[stopped: {MAX_DAYS_SCANNED} days scanned]\n"));
            break;
        }
        let Some((all_lines, format)) = day_lines(channel, date) else {
            continue;
        };
        days_with_logs += 1;

        let mut date_matches = 0;
        let mut emitted_lines: BTreeSet<usize> = BTreeSet::new();

        for (i, line) in all_lines
            .iter()
            .enumerate()
        {
            if is_shown(line, format, include_events) && re.is_match(line) {
                date_matches += 1;
                if !count_only {
                    let start = i.saturating_sub(context_before);
                    let end = (i + context_after + 1).min(all_lines.len());
                    for j in start..end {
                        emitted_lines.insert(j);
                    }
                }
            }
        }

        if date_matches == 0 {
            continue;
        }

        if count_only {
            out.push_str(&format!("{date}: {date_matches} matches\n"));
            total_matches += date_matches;
            continue;
        }

        total_matches += date_matches;
        out.push_str(&format!(
            "--- {channel_path} {date} ({date_matches} matches) ---\n"
        ));
        let mut prev_line: Option<usize> = None;
        for j in &emitted_lines {
            if !is_shown(&all_lines[*j], format, include_events) {
                continue;
            }
            if let Some(p) = prev_line {
                if *j > p + 1 {
                    out.push_str("--\n");
                }
            }
            let quoted = format!("{:>5}: {}\n", j + 1, quote_line(&all_lines[*j]));
            if out.len() + quoted.len() > MAX_SEARCH_OUTPUT {
                out.push_str("\n[stopped: output size limit]\n");
                break 'dates;
            }
            out.push_str(&quoted);
            prev_line = Some(*j);
        }

        if total_matches >= max_results {
            out.push_str(&format!("\n[stopped: {max_results} match limit reached]\n"));
            break;
        }
    }

    Ok(if total_matches == 0 {
        format!(
            "no messages matching \"{pattern}\" in {channel_path} ({days_with_logs} days with \
             logs searched)"
        )
    } else if count_only {
        format!("{out}total: {total_matches} matches across {days_with_logs} days with logs")
    } else {
        out
    })
}

/// Days with logs, newest first unless `order` is "oldest", within the
/// optional `from_date` and `to_date` of a tool input.
fn dates_in_range(channel: &Channel, input: &Value) -> Vec<String> {
    let mut dates = channel_dates(channel);
    if let Some(from) = input["from_date"].as_str() {
        dates.retain(|date| date.as_str() >= from);
    }
    if let Some(to) = input["to_date"].as_str() {
        dates.retain(|date| date.as_str() <= to);
    }
    if input["order"].as_str() != Some("oldest") {
        dates.reverse();
    }
    dates
}

/// One day's lines with control characters stripped, or None when the day has
/// no log. Line N is index N-1: search, read and copy share this numbering.
pub fn day_lines(channel: &Channel, date: &str) -> Option<(Vec<String>, LogFormat)> {
    let (path, format) = resolve_log_path(channel, date)?;
    match read_log_file(&path) {
        Ok(content) => Some((
            content
                .lines()
                .map(strip_controls)
                .collect(),
            format,
        )),
        Err(e) => {
            eprintln!("ai: cannot read {}: {e}", path.display());
            None
        }
    }
}

/// Whether a line is shown to the model: not blank, and not a join, part, quit
/// or other notice unless events were asked for.
fn is_shown(line: &str, format: LogFormat, include_events: bool) -> bool {
    !line
        .trim()
        .is_empty()
        && (include_events || !parse_line(line, format).is_some_and(|parsed| parsed.is_event()))
}

pub fn execute_read(input: &Value, state: &AppState) -> Result<String, ToolError> {
    let (channel_path, channel) = channel_input(input, state)?;
    let date = input["date"]
        .as_str()
        .ok_or(ToolError::Missing("date (YYYY-MM-DD)"))?;
    let from_line = input["from_line"]
        .as_u64()
        .unwrap_or(1)
        .max(1) as usize;
    let include_events = input["events"]
        .as_bool()
        .unwrap_or(false);
    let Some((lines, format)) = day_lines(channel, date) else {
        return Ok(format!("no log for {date} in {channel_path}"));
    };

    let mut out = format!("--- {channel_path} {date} ---\n");
    let mut shown = 0;
    for (i, line) in lines
        .iter()
        .enumerate()
        .skip(from_line - 1)
    {
        if !is_shown(line, format, include_events) {
            continue;
        }
        let quoted = format!("{:>5}: {}\n", i + 1, quote_line(line));
        if out.len() + quoted.len() > MAX_SEARCH_OUTPUT {
            out.push_str(&format!("[more: read again with from_line={}]\n", i + 1));
            return Ok(out);
        }
        out.push_str(&quoted);
        shown += 1;
    }
    if shown == 0 {
        return Ok(format!(
            "no messages in {channel_path} on {date} from line {from_line}; the log has {} \
             lines, none of them messages",
            lines.len()
        ));
    }
    out.push_str(&format!("[end of {date}, {} lines]\n", lines.len()));
    Ok(out)
}

pub fn execute_activity(input: &Value, state: &AppState) -> Result<String, ToolError> {
    let (_, channel) = channel_input(input, state)?;
    let mut out = String::new();
    let mut days_with_logs = 0;
    let mut days_with_messages = 0;
    for date in dates_in_range(channel, input)
        .iter()
        .take(MAX_DAYS_SCANNED)
    {
        let Some((lines, format)) = day_lines(channel, date) else {
            continue;
        };
        days_with_logs += 1;
        let messages = lines
            .iter()
            .filter(|line| is_shown(line, format, false))
            .count();
        if messages == 0 {
            continue;
        }
        days_with_messages += 1;
        let row = format!("{date}: {messages} messages\n");
        if out.len() + row.len() > MAX_SEARCH_OUTPUT {
            out.push_str("[stopped: output size limit, narrow the date range]\n");
            break;
        }
        out.push_str(&row);
    }
    Ok(format!(
        "{out}{days_with_logs} days with logs, {days_with_messages} of them with messages"
    ))
}

/// Most days with logs one search or activity call goes through.
const MAX_DAYS_SCANNED: usize = 365;
/// Bound on one search result, checked before each line is added.
const MAX_SEARCH_OUTPUT: usize = 8000;
/// Longest log line a search result quotes; the rest is elided with a count.
const MAX_QUOTED_LINE: usize = 500;

/// A log line without control characters other than tab. JSON escapes each as
/// six bytes, and a crash can leave a log ending in tens of KB of NULs.
fn strip_controls(line: &str) -> String {
    line.chars()
        .filter(|c| *c == '\t' || !c.is_control())
        .collect()
}

/// `line` cut to MAX_QUOTED_LINE characters, saying how many were left out.
fn quote_line(line: &str) -> String {
    let total = line
        .chars()
        .count();
    if total <= MAX_QUOTED_LINE {
        return line.to_owned();
    }
    let kept: String = line
        .chars()
        .take(MAX_QUOTED_LINE)
        .collect();
    format!("{kept} [+{} chars]", total - MAX_QUOTED_LINE)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::test_support::{add_channel, app_state, tempdir};
    use crate::{ChannelDir, ChannelNode};

    #[test]
    fn search_results_stay_small_and_free_of_control_characters() {
        let root = tempdir();
        let dir = root
            .path()
            .join("#c");
        std::fs::create_dir(&dir).unwrap();
        let long = "x".repeat(2000);
        let nuls = "\0".repeat(70_000);
        std::fs::write(
            dir.join("2026-01-01.log"),
            format!("2026-01-01T00:00:00Z <a> {long}\n2026-01-01T00:00:01Z <b> hi\n{nuls}"),
        )
        .unwrap();
        let many: String = (0..2000)
            .map(|i| format!("2026-01-02T00:00:00Z <a> line {i}\n"))
            .collect();
        std::fs::write(dir.join("2026-01-02.log"), many).unwrap();
        let mut channels = ChannelNode::default();
        let dirs = vec![ChannelDir {
            path: dir,
            format: LogFormat::Iso8601,
        }];
        add_channel(&mut channels, &["#c"], dirs);
        let state = app_state(channels, "logs_dirs: []");

        let one_day = execute_search(
            &json!({"pattern": ".", "channel": "#c", "date": "2026-01-01"}),
            &state,
        )
        .unwrap();
        assert!(!one_day.contains('\0'), "NULs reached the model");
        assert!(one_day.contains("[+1525 chars]"), "{one_day}");
        assert!(one_day.contains("(2 matches)"), "{one_day}");

        let big_day = execute_search(
            &json!({"pattern": "line", "channel": "#c", "date": "2026-01-02", "c": 5000}),
            &state,
        )
        .unwrap();
        assert!(
            big_day.len() <= MAX_SEARCH_OUTPUT + 40,
            "{} bytes",
            big_day.len()
        );
        assert!(
            big_day.ends_with("[stopped: output size limit]\n"),
            "{big_day}"
        );
    }

    /// A ZNC-format `#c` channel: a mixed day, a day of joins only, a long day.
    pub(crate) fn state_with_days(root: &std::path::Path) -> AppState {
        let dir = root.join("#c");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join("2026-01-01.log"),
            "[00:00:01] *** Joins: a (~a@host)\n\
             [00:00:02] *** Server sets mode: +nt \n\
             [00:00:03] <a> first message\n\
             [00:00:04] *** Quits: b (~b@host) (bye)\n\
             [00:00:05] * a waves\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("2026-01-02.log"),
            "[00:00:01] *** Joins: a (~a@host)\n[00:00:02] *** Quits: a (~a@host) (bye)\n",
        )
        .unwrap();
        let long: String = (1..=400)
            .map(|i| format!("[00:00:00] <a> message number {i}\n"))
            .collect();
        std::fs::write(dir.join("2026-01-03.log"), long).unwrap();
        let mut channels = ChannelNode::default();
        add_channel(
            &mut channels,
            &["#c"],
            vec![ChannelDir {
                path: dir,
                format: LogFormat::Znc,
            }],
        );
        app_state(channels, "logs_dirs: []")
    }

    #[test]
    fn activity_lists_days_with_messages_only() {
        let root = tempdir();
        let state = state_with_days(root.path());
        let out = execute_activity(&json!({"channel": "#c"}), &state).unwrap();
        assert_eq!(
            out,
            "2026-01-03: 400 messages\n2026-01-01: 2 messages\n3 days with logs, 2 of them with \
             messages"
        );
    }

    #[test]
    fn read_shows_messages_in_order_and_pages_long_days() {
        let root = tempdir();
        let state = state_with_days(root.path());

        let mixed = execute_read(&json!({"channel": "#c", "date": "2026-01-01"}), &state).unwrap();
        assert_eq!(
            mixed,
            "--- #c 2026-01-01 ---\n    3: [00:00:03] <a> first message\n    5: [00:00:05] * a \
             waves\n[end of 2026-01-01, 5 lines]\n"
        );

        let quiet = execute_read(&json!({"channel": "#c", "date": "2026-01-02"}), &state).unwrap();
        assert!(quiet.contains("2 lines, none of them messages"), "{quiet}");
        let with_events = execute_read(
            &json!({"channel": "#c", "date": "2026-01-02", "events": true}),
            &state,
        )
        .unwrap();
        assert!(with_events.contains("*** Joins: a"), "{with_events}");

        let mut from = 1;
        let mut seen = 0;
        loop {
            let page = execute_read(
                &json!({"channel": "#c", "date": "2026-01-03", "from_line": from}),
                &state,
            )
            .unwrap();
            assert!(page.len() <= MAX_SEARCH_OUTPUT + 60, "{} bytes", page.len());
            seen += page
                .matches("message number")
                .count();
            if page.ends_with("[end of 2026-01-03, 400 lines]\n") {
                break;
            }
            let next = page
                .rsplit("from_line=")
                .next()
                .unwrap()
                .trim_end_matches("]\n")
                .parse::<u64>()
                .unwrap();
            assert!(
                page.contains(&format!("message number {}\n", next - 1)),
                "page ends before {next}"
            );
            from = next;
        }
        assert_eq!(seen, 400, "every line is read exactly once across pages");
    }

    #[test]
    fn search_without_matches_says_how_much_it_searched() {
        let root = tempdir();
        let state = state_with_days(root.path());
        let out = execute_search(&json!({"pattern": "nothing", "channel": "#c"}), &state).unwrap();
        assert_eq!(
            out,
            "no messages matching \"nothing\" in #c (3 days with logs searched)"
        );
    }

    #[test]
    fn refused_calls_are_errors_that_keep_their_cause() {
        let root = tempdir();
        let state = state_with_days(root.path());
        let err = |input: Value| execute_search(&input, &state).unwrap_err();
        assert!(matches!(
            err(json!({"pattern": "x", "channel": "#nope"})),
            ToolError::UnknownChannel(_)
        ));
        assert!(matches!(
            err(json!({"pattern": "x"})),
            ToolError::Missing("channel")
        ));
        let bad = err(json!({"pattern": "(", "channel": "#c"}));
        assert!(matches!(bad, ToolError::BadRegex(_)));
        assert!(
            bad.report()
                .contains("unclosed group"),
            "{}",
            bad.report()
        );
        assert!(execute_read(&json!({"channel": "#c"}), &state).is_err());
        assert!(execute_activity(&json!({}), &state).is_err());
    }
}
