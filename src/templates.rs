use std::ops::Range;

use jiff::Timestamp;
use maud::{DOCTYPE, Markup, PreEscaped, html};

use crate::parser::{LineKind, LogLine};
use crate::search::SearchResults;
use crate::server::{CSS_URL, ICON_URL, JS_URL, TOUCH_ICON_URL};
use crate::{Channel, ChannelNode};

fn nick_hue(nick: &str) -> u16 {
    let mut hash: u32 = 5381;
    for b in nick.bytes() {
        hash = hash
            .wrapping_mul(33)
            .wrapping_add(u32::from(b));
    }
    (hash % 360) as u16
}

fn nick_color_style(nick: &str) -> String {
    format!("color:hsl({},70%,65%)", nick_hue(nick))
}

/// A nick, coloured, carrying `data-nick` for the presence script.
fn nick_span(nick: &str) -> Markup {
    html! {
        span.nick data-nick=(nick) style=(nick_color_style(nick)) { (nick) }
    }
}

/// The byte ranges of the `http://` and `https://` URLs in `text`. A URL
/// runs to whitespace, `<`, `>` or `"`, then loses trailing sentence
/// punctuation and any `)` or `]` without an opening match, so
/// `<https://x/y>` and `(see https://x/y).` give `https://x/y` while
/// `https://w/Foo_(bar)` keeps its parenthesis. Every link a page shows
/// comes from here, so the embed check sees exactly the URLs a reader can
/// click.
pub fn urls(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut last = 0;
    text.match_indices("http")
        .filter_map(move |(i, _)| {
            if i < last {
                return None;
            }
            let rest = &text[i..];
            let scheme_end = if rest.starts_with("https://") {
                8
            } else if rest.starts_with("http://") {
                7
            } else {
                return None;
            };
            let raw_end = rest[scheme_end..]
                .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
                .map_or(rest.len(), |p| scheme_end + p);
            let url_end = trim_url_end(&rest[..raw_end]);
            if url_end <= scheme_end {
                return None;
            }
            last = i + raw_end;
            Some(i..i + url_end)
        })
}

/// The length of `url` without trailing punctuation and unbalanced closers.
fn trim_url_end(url: &str) -> usize {
    let mut end = url.len();
    loop {
        let Some(c) = url[..end]
            .chars()
            .next_back()
        else {
            return end;
        };
        let unbalanced = |open, close| {
            url[..end]
                .matches(close)
                .count()
                > url[..end]
                    .matches(open)
                    .count()
        };
        let trim = match c {
            '.' | ',' | ';' | ':' | '!' | '?' | '\'' => true,
            ')' => unbalanced('(', ')'),
            ']' => unbalanced('[', ']'),
            _ => false,
        };
        if !trim {
            return end;
        }
        end -= c.len_utf8();
    }
}

/// The URL of a Matrix bridge's long-message notice: a message ending in
/// `(full message at <URL>)`, the URL being one [`urls`] finds.
pub fn full_message_url(text: &str) -> Option<&str> {
    let start = text.rfind("(full message at <")? + "(full message at <".len();
    let rest = &text[start..];
    let end = rest.find(">)")?;
    if !rest[end + 2..]
        .trim()
        .is_empty()
    {
        return None;
    }
    let url = &rest[..end];
    urls(text)
        .any(|span| &text[span] == url)
        .then_some(url)
}

/// The part of a line that [`render_line`] passes through [`linkify`].
pub fn linked_text(kind: &LineKind) -> Option<&str> {
    match kind {
        LineKind::Message { text, .. } | LineKind::Action { text, .. } => Some(text),
        LineKind::Topic { topic, .. } => Some(topic),
        _ => None,
    }
}

pub fn linkify(text: &str) -> Markup {
    let mut result = String::new();
    let mut last = 0;

    for span in urls(text) {
        let url = &text[span.clone()];
        let before = &text[last..span.start];

        result.push_str(&maud::html! { (before) }.into_string());
        result.push_str(
            &maud::html! { a href=(url) target="_blank" rel="noopener" { (url) } }.into_string(),
        );
        last = span.end;
    }

    if last < text.len() {
        result.push_str(&maud::html! { (&text[last..]) }.into_string());
    }

    PreEscaped(result)
}

/// When a line was written: its UTC instant and the zone its file time is in.
#[derive(Clone, Copy)]
pub struct LineTime<'a> {
    pub at: Timestamp,
    pub zone: &'a str,
}

/// A line's time link: file time as text and in the anchor, which shared
/// links depend on, after the URL of the line's day page so a link copied
/// from /today stays valid; the UTC instant in `data-at` for app.js to show
/// in the viewer's zone.
fn time_link(href: &str, line: &LogLine, time: Option<LineTime>) -> Markup {
    let hms = line
        .time
        .to_hms();
    html! {
        a.ts href=(href)
            data-at=[time.map(|t| t.at.to_string())]
            title=[time.map(|t| format!("file time {hms} {}", t.zone))] { (hms) }
    }
}

/// The `class` of a line's div; style.css and app.js hide `event` lines.
fn line_class(line: &LogLine) -> &'static str {
    if line.is_event() {
        "line event"
    } else {
        "line"
    }
}

/// A line of the day file whose page is at `day_url`.
pub fn render_line(line: &LogLine, time: Option<LineTime>, day_url: &str) -> Markup {
    let anchor = line
        .time
        .to_anchor();
    html! {
        div class=(line_class(line)) id=(&anchor) {
            (line_body(line, time, day_url))
        }
    }
}

/// A line's time link and content, shared by the day and search pages.
fn line_body(line: &LogLine, time: Option<LineTime>, day_url: &str) -> Markup {
    let anchor = line
        .time
        .to_anchor();
    html! {
            (time_link(&format!("{day_url}#{anchor}"), line, time))
            " "
            @match &line.kind {
                LineKind::Message { nick, text } => {
                    span.nick data-nick=(nick) style=(nick_color_style(nick)) { "<" (nick) ">" }
                    " "
                    span.msg data-full-message=[full_message_url(text)] { (linkify(text)) }
                },
                LineKind::Action { nick, text } => {
                    span.action {
                        "* "
                        (nick_span(nick))
                        " "
                        (linkify(text))
                    }
                },
                LineKind::Join { nick, userhost } => {
                    span.ev {
                        "→ "
                        (nick_span(nick))
                        " (" (userhost) ") joined"
                    }
                },
                LineKind::Quit { nick, userhost, reason } => {
                    span.ev {
                        "← "
                        (nick_span(nick))
                        " (" (userhost) ") quit"
                        @if !reason.is_empty() {
                            " (" (reason) ")"
                        }
                    }
                },
                LineKind::Part { nick, userhost, reason } => {
                    span.ev {
                        "← "
                        (nick_span(nick))
                        " (" (userhost) ") left"
                        @if !reason.is_empty() {
                            " (" (reason) ")"
                        }
                    }
                },
                LineKind::NickChange { old_nick, new_nick } => {
                    span.ev {
                        (nick_span(old_nick))
                        " → "
                        (nick_span(new_nick))
                    }
                },
                LineKind::Kick { nick, by, reason } => {
                    span.ev {
                        "⨯ "
                        (nick_span(nick))
                        " was kicked by "
                        (nick_span(by))
                        @if !reason.is_empty() {
                            " (" (reason) ")"
                        }
                    }
                },
                LineKind::Topic { nick, topic } => {
                    span.ev {
                        (nick_span(nick))
                        " changed the topic to: "
                        (linkify(topic))
                    }
                },
                LineKind::Mode { nick, modes, args } => {
                    span.ev {
                        (nick_span(nick))
                        " sets mode " (modes)
                        @for arg in args {
                            " " (arg)
                        }
                    }
                },
                LineKind::Notice { text } => {
                    span.ev { "*** " (text) }
                },
            }
    }
}

/// Starts unchecked over a log with class hide-events; app.js applies the
/// saved choice to both.
fn events_toggle() -> Markup {
    html! {
        label {
            input id="toggle-events" type="checkbox";
            " show events"
        }
    }
}

fn render_channel_tree(node: &ChannelNode, parent_path: &str, base_path: &str) -> Markup {
    html! {
        ul {
            @for (name, child) in &node.children {
                li {
                    @let child_path = if parent_path.is_empty() {
                        name.clone()
                    } else {
                        format!("{parent_path}/{name}")
                    };
                    @if let Some(channel) = &child.channel {
                        a href=(format!("{base_path}/{}/today", channel.url_path())) { (&channel.name) }
                    } @else {
                        span.tree-label { (name) }
                    }
                    @if !child.children.is_empty() {
                        (render_channel_tree(child, &child_path, base_path))
                    }
                }
            }
        }
    }
}

/// PNG only, no favicon.ico: the viewer may sit under a base path, where the
/// root /favicon.ico a browser probes without these links is not its own.
fn icon_links(base_path: &str) -> Markup {
    html! {
        link rel="icon" type="image/png" sizes="32x32" href=(format!("{base_path}{}", *ICON_URL));
        link rel="apple-touch-icon" href=(format!("{base_path}{}", *TOUCH_ICON_URL));
    }
}

/// Visible text, since a fetch tool hands an agent the body and not the head
/// or the headers.
fn agent_hint(base_path: &str) -> Markup {
    html! {
        p.agent-hint {
            "AI agents and scripts: plain-text search at "
            code { (base_path) "/api/search?channel=NETWORK%2F%23channel&pattern=regex" }
            ", documented in "
            a href=(format!("{base_path}/llms.txt")) { (base_path) "/llms.txt" }
            "."
        }
    }
}

pub fn page(title: &str, tree: &ChannelNode, base_path: &str, content: Markup) -> Markup {
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) }
                (icon_links(base_path))
                link rel="stylesheet" href=(format!("{base_path}{}", *CSS_URL));
                link rel="api-catalog" href=(format!("{base_path}/.well-known/api-catalog"));
                script src=(format!("{base_path}{}", *JS_URL)) defer {}
            }
            body {
                button id="sidebar-toggle" { "☰" }
                nav id="sidebar" {
                    h2 { (title) }
                    (render_channel_tree(tree, "", base_path))
                    (agent_hint(base_path))
                }
                main {
                    (content)
                }
            }
        }
    }
}

/// Lines of another day file shown on a page, with the zone of their file times.
pub struct CarriedDay {
    pub date: String,
    pub lines: Vec<(LogLine, Option<Timestamp>)>,
    pub zone: String,
}

pub struct LogPageContext<'a> {
    pub title: &'a str,
    pub tree: &'a ChannelNode,
    pub channel: &'a Channel,
    pub date: &'a str,
    /// The day's lines with their UTC stamps, `None` where unknown.
    pub lines: &'a [(LogLine, Option<Timestamp>)],
    /// Zone the day file's times are in.
    pub zone: &'a str,
    pub prev_date: Option<&'a str>,
    pub next_date: Option<&'a str>,
    /// Whether `date` is the channel's newest day file, which the live tail extends.
    pub is_today: bool,
    /// Served as /today: app.js reloads when the tail reaches a newer day.
    pub follow: bool,
    /// The end of the previous day file, shown before `lines` on /today.
    pub carried: Option<&'a CarriedDay>,
    pub ai_enabled: bool,
    pub base_path: &'a str,
    pub search_max_len: usize,
    /// Whether the presence endpoint is served, which app.js then polls.
    pub presence: bool,
    /// Whether the embed endpoint serves OpenGraph cards.
    pub embeds: bool,
    /// Lines shown of an expanded long message, `None` when they are not expanded.
    pub full_message_lines: Option<usize>,
}

pub fn log_page(ctx: &LogPageContext) -> Markup {
    let title = ctx.title;
    let tree = ctx.tree;
    let channel = ctx.channel;
    let date = ctx.date;
    let lines = ctx.lines;
    let prev_date = ctx.prev_date;
    let next_date = ctx.next_date;
    let is_today = ctx.is_today;
    let ai_enabled = ctx.ai_enabled;
    let bp = ctx.base_path;
    let encoded = channel.url_path();
    let day_url = format!("{bp}/{encoded}/{date}");
    page(
        title,
        tree,
        bp,
        html! {
            header id="log-header" {
                h1 { (&channel.name) " — " (date) }
                @if ctx.presence {
                    p id="topic" hidden {}
                }
                div.nav-links {
                    @if let Some(prev) = prev_date {
                        a href=(format!("{bp}/{encoded}/{prev}")) { "← " (prev) }
                    }
                    " "
                    input id="date-picker" type="date" value=(date);
                    " "
                    @if let Some(next) = next_date {
                        a href=(format!("{bp}/{encoded}/{next}")) { (next) " →" }
                    }
                    " | "
                    a href=(format!("{bp}/{encoded}/today")) { "today" }
                    " | "
                    a href=(format!("{bp}/{encoded}/{date}/raw")) { "raw" }
                }
                div.controls {
                    label title="Shows whether each nick is online now, not at the time of the line." {
                        input id="toggle-live" type="checkbox" checked;
                        " live status"
                    }
                    " "
                    (events_toggle())
                    " "
                    label title="Loads images, videos and YouTube players from the linked sites, which then see your address." {
                        input id="toggle-embeds" type="checkbox";
                        " show embeds"
                    }
                    " "
                    select id="tz-select" title="Time zone the log times and nick hovers are shown in; links keep the log file's time" {
                        option value="" { "browser time zone" }
                    }
                    " "
                    form.search-form action=(format!("{bp}/{encoded}/search")) method="get" {
                        input type="text" name="q" placeholder="search…" maxlength=(ctx.search_max_len);
                        button type="submit" { "go" }
                    }
                    @if ai_enabled {
                        " "
                        a href=(format!("{bp}/{encoded}/ask"))
                            title="Ask an AI to search the logs and compile an answer" { "ask AI" }
                    }
                }
            }
            div id="log" class="hide-events" data-date=(date)
                data-latest=[is_today.then(|| format!("{bp}/{encoded}/latest"))]
                data-follow=[ctx.follow.then_some("")]
                data-presence=[ctx.presence.then(|| format!("{bp}/{encoded}/presence"))]
                data-embed=[ctx.embeds.then(|| format!("{bp}/{encoded}/{date}/embed"))]
                data-full-message=[ctx.full_message_lines.map(|_| format!("{bp}/{encoded}/{date}/fullmsg"))]
                data-fold=[ctx.full_message_lines] {
                @if let Some(carried) = ctx.carried {
                    @let carried_url = format!("{bp}/{encoded}/{}", carried.date);
                    div.carried data-date=(&carried.date)
                        data-embed=[ctx.embeds.then(|| format!("{carried_url}/embed"))]
                        data-full-message=[ctx.full_message_lines.map(|_| format!("{carried_url}/fullmsg"))] {
                        @for (line, at) in &carried.lines {
                            (render_line(line, at.map(|at| LineTime { at, zone: &carried.zone }), &carried_url))
                        }
                    }
                    div.day-separator { a href=(&day_url) { (date) } }
                }
                @for (line, at) in lines {
                    (render_line(line, at.map(|at| LineTime { at, zone: ctx.zone }), &day_url))
                }
            }
        },
    )
}

pub fn search_page(
    title: &str,
    tree: &ChannelNode,
    channel: &Channel,
    query: &str,
    results: &SearchResults,
    base_path: &str,
    max_query_len: usize,
) -> Markup {
    let encoded = channel.url_path();
    page(
        title,
        tree,
        base_path,
        html! {
            header id="log-header" {
                h1 { (&channel.name) " — search" }
                div.controls {
                    (events_toggle())
                    " "
                    form.search-form action=(format!("{base_path}/{encoded}/search")) method="get" {
                        input type="text" name="q" value=(query) placeholder="search…" maxlength=(max_query_len);
                        button type="submit" { "go" }
                    }
                }
            }
            div id="log" class="hide-events" {
                @if let Some(days) = results.stopped_at_days {
                    p.search-note { "Searched the newest " (days) " days; older logs were not searched." }
                }
                @if results.lines.is_empty() {
                    p { "no results for \"" (query) "\"" }
                } @else if results.lines.iter().all(|found| found.line.is_event()) {
                    p.search-note.events-only { "Only events matched; tick show events to see them." }
                }
                @for found in &results.lines {
                    @let date = &found.date;
                    @let line = &found.line;
                    @let day_url = format!("{base_path}/{encoded}/{date}");
                    div class=(line_class(line)) data-date=(date) {
                        a.date href=(format!("{day_url}#{}", line.time.to_anchor())) {
                            (date)
                        }
                        " "
                        (line_body(line, found.at.map(|at| LineTime { at, zone: &found.zone }), &day_url))
                    }
                }
            }
        },
    )
}

pub fn ask_page(
    title: &str,
    tree: &ChannelNode,
    channel: &Channel,
    base_path: &str,
    max_query_len: usize,
) -> Markup {
    let encoded = channel.url_path();
    page(
        title,
        tree,
        base_path,
        html! {
            header id="log-header" {
                h1 { (&channel.name) " — ask AI" }
                div.nav-links {
                    a href=(format!("{base_path}/{encoded}/today")) { "back to logs" }
                }
            }
            div id="ask-container" {
                p.ask-intro {
                    "Ask a question in plain language and an AI will search the logs and compile an answer. It searches "
                    strong { (&channel.name) }
                    " by default, and can search other channels if you name them in your question."
                }
                form id="ask-form" method="post" action=(format!("{base_path}/{encoded}/ask")) {
                    input type="text" name="q"
                        placeholder="e.g. what was decided about the router config?"
                        maxlength=(max_query_len) autocomplete="off";
                    button type="submit" { "ask AI" }
                }
                div id="ask-links" hidden {}
                iframe id="ask-result" sandbox="" hidden {}
                div id="ask-log" {}
            }
        },
    )
}

/// Parses markdown, demoting raw HTML to visible text.
///
/// Ask documents embed verbatim IRC lines, so anyone in a logged channel can
/// plant markup; nothing here has a reason to emit HTML of its own.
fn markdown_events(content: &str) -> impl Iterator<Item = pulldown_cmark::Event<'_>> {
    use pulldown_cmark::Event;

    pulldown_cmark::Parser::new(content).map(|event| match event {
        Event::Html(html) | Event::InlineHtml(html) => Event::Text(html),
        other => other,
    })
}

pub fn ask_output_page(title: &str, md_filename: &str, content: &str, base_path: &str) -> Markup {
    let mut html_output = String::new();
    pulldown_cmark::html::push_html(&mut html_output, markdown_events(content));

    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (title) " — " (md_filename) }
                (icon_links(base_path))
                link rel="stylesheet" href=(format!("{base_path}{}", *CSS_URL));
            }
            body {
                main.standalone {
                    div.nav-links {
                        a href=(format!("{base_path}/ask/output/{md_filename}")) { "raw" }
                    }
                    div.ask-output { (PreEscaped(html_output)) }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::Time;

    #[test]
    fn test_linkify_plain() {
        let out = linkify("hello world").into_string();
        assert_eq!(out, "hello world");
    }

    #[test]
    fn test_linkify_url() {
        let out = linkify("see https://example.com/ here").into_string();
        assert!(out.contains(r#"<a href="https://example.com/""#));
        assert!(out.contains("see "));
        assert!(out.contains(" here"));
    }

    #[test]
    fn urls_stop_before_brackets_quotes_and_trailing_punctuation() {
        let cases = [
            // A Matrix bridge's long-message notice.
            (
                "... (full message at <https://bridge.example/media/download/AbC_d-9>)",
                vec!["https://bridge.example/media/download/AbC_d-9"],
            ),
            ("see https://x.org/a.", vec!["https://x.org/a"]),
            ("(https://x.org/a), and", vec!["https://x.org/a"]),
            (
                "https://w.org/Foo_(bar) ok",
                vec!["https://w.org/Foo_(bar)"],
            ),
            ("[https://w.org/a]", vec!["https://w.org/a"]),
            ("https://w.org/a?q='x'!", vec!["https://w.org/a?q='x"]),
            ("href=\"https://x.org/q\"", vec!["https://x.org/q"]),
            (
                "https://x.org/a%7e,https://y.org/b",
                vec!["https://x.org/a%7e,https://y.org/b"],
            ),
            ("nothing after https://. here", vec![]),
        ];
        for (text, want) in cases {
            let got: Vec<&str> = urls(text)
                .map(|r| &text[r])
                .collect();
            assert_eq!(got, want, "{text}");
        }
        assert_eq!(
            linkify("at <https://x.org/a>)").into_string(),
            r#"at &lt;<a href="https://x.org/a" target="_blank" rel="noopener">https://x.org/a</a>&gt;)"#
        );
    }

    #[test]
    fn urls_are_exactly_the_links_linkify_makes() {
        let text = "a https://x.org/p?q=1 b http://y c httpx://no e\thttp://z/ahttp://w";
        let found: Vec<&str> = urls(text)
            .map(|r| &text[r])
            .collect();
        assert_eq!(
            found,
            ["https://x.org/p?q=1", "http://y", "http://z/ahttp://w"]
        );
        let html = linkify(text).into_string();
        let hrefs: Vec<&str> = html
            .split(r#"href=""#)
            .skip(1)
            .filter_map(|s| {
                s.split('"')
                    .next()
            })
            .collect();
        assert_eq!(hrefs, found);
    }

    #[test]
    fn test_linkify_url_containing_http() {
        let out = linkify("x http://ahttp://b y").into_string();
        assert_eq!(
            out,
            r#"x <a href="http://ahttp://b" target="_blank" rel="noopener">http://ahttp://b</a> y"#
        );
    }

    #[test]
    fn test_linkify_escapes_html() {
        let out = linkify("<script>alert(1)</script>").into_string();
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    #[test]
    fn test_render_topic_links_and_escapes() {
        let line = LogLine {
            time: Time {
                hour: 19,
                minute: 30,
                second: 47,
            },
            kind: LineKind::Topic {
                nick: "py1hon".into(),
                topic: "see https://poc.bcachefs.org/paper.pdf <script>alert(1)</script>".into(),
            },
        };
        let out = render_line(&line, None, "/c/2026-01-01").into_string();
        assert!(out.contains(r#"<a href="https://poc.bcachefs.org/paper.pdf""#));
        assert!(out.contains(" changed the topic to: "));
        assert!(out.contains(r#"class="line event""#));
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    fn render_markdown(content: &str) -> String {
        let mut out = String::new();
        pulldown_cmark::html::push_html(&mut out, markdown_events(content));
        out
    }

    #[test]
    fn test_markdown_escapes_block_html() {
        let out = render_markdown("<script>alert(1)</script>");
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    #[test]
    fn test_markdown_escapes_inline_html() {
        // The shape an IRC message would take inside a copied log excerpt.
        let out = render_markdown("[12:00] <nick> hi <img src=x onerror=alert(1)>");
        // The payload stays visible as text; what matters is that no tag is emitted.
        assert!(!out.contains("<img"));
        assert!(out.contains("&lt;img"));
        assert!(out.contains("&lt;nick&gt;"));
    }

    #[test]
    fn test_markdown_keeps_formatting() {
        let out = render_markdown("# Title\n\n- **bold** item\n");
        assert!(out.contains("<h1>"));
        assert!(out.contains("<strong>bold</strong>"));
        assert!(out.contains("<li>"));
    }

    #[test]
    fn test_nick_color_deterministic() {
        let h1 = nick_hue("py1hon");
        let h2 = nick_hue("py1hon");
        assert_eq!(h1, h2);
        assert_ne!(nick_hue("py1hon"), nick_hue("TiCPU"));
    }
}
