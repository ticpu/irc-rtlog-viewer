//! The read-only log tools over plain HTTP, for AI agents that bring their own
//! model, and the documents that let an agent find them: openapi.json, llms.txt
//! and the RFC 9727 api-catalog.
//!
//! Public and unauthenticated by design. Every route is a GET whose query
//! parameters are the tool's input_schema properties, so an agent with only a
//! fetch tool can call it, and the schemas come from tools::definitions so the
//! ask model and this API cannot drift apart.
//!
//! A missing, unknown or mistyped parameter and an invalid regex are 400, an
//! unknown channel 404; "no matches" and "no log for that date" are 200
//! answers. search and activity take a search slot and a per-address search
//! token, the same budget as the search page; read takes a slot only.
//!
//! Catalog hrefs are relative to base_path. RFC 8615 places well-known URIs at
//! the origin root, so with base_path set the reverse proxy has to forward
//! /.well-known/api-catalog to {base_path}/.well-known/api-catalog.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Map, Value, json};

use super::{check_query_len, off_runtime, take_search_budget, take_search_slot};
use crate::AppState;
use crate::tools::{self, ToolError};

const TEXT: &str = "text/plain; charset=utf-8";

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/api/channels", get(serve_channels))
        .route("/api/openapi.json", get(serve_openapi))
        .route("/api/{tool}", get(serve_tool))
        .route("/llms.txt", get(serve_llms_txt))
        .route("/.well-known/api-catalog", get(serve_api_catalog))
}

/// Top-level log directories whose channel URLs these routes can shadow.
pub const RESERVED_ROOTS: [&str; 2] = ["api", ".well-known"];

const RFC9727_PROFILE: &str = "https://www.rfc-editor.org/info/rfc9727";

/// The Link header value pointing at the api-catalog.
pub fn catalog_link(base_path: &str) -> String {
    format!("<{base_path}/.well-known/api-catalog>; rel=\"api-catalog\"")
}

/// GET returns the Linkset; HEAD, which axum answers from the same handler,
/// carries the Link header RFC 9727 asks of it.
async fn serve_api_catalog(State(state): State<Arc<AppState>>) -> Response {
    let base = &state
        .config
        .base_path;
    (
        [
            (
                header::CONTENT_TYPE,
                format!("application/linkset+json; profile=\"{RFC9727_PROFILE}\""),
            ),
            (header::LINK, catalog_link(base)),
        ],
        api_catalog(base).to_string(),
    )
        .into_response()
}

fn api_catalog(base_path: &str) -> Value {
    json!({ "linkset": [{
        "anchor": format!("{base_path}/api/"),
        "service-desc": [{
            "href": format!("{base_path}/api/openapi.json"),
            "type": "application/json",
        }],
        "service-doc": [{
            "href": format!("{base_path}/llms.txt"),
            "type": "text/markdown",
        }],
    }]})
}

async fn serve_llms_txt(State(state): State<Arc<AppState>>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/markdown; charset=utf-8")],
        llms_txt(
            &state
                .config
                .title,
            &state
                .config
                .base_path,
        ),
    )
        .into_response()
}

/// The llmstxt.org overview: what the site holds and how to call each tool.
fn llms_txt(title: &str, base_path: &str) -> String {
    let mut out = format!(
        "# {title}\n\n\
         > Public IRC logs with read-only, plain-text search over HTTP. Every operation is a \
         GET with query parameters and answers in plain text; no key is needed.\n\n\
         Channel paths contain `#` and often `/`: URL-encode them in query values, \
         `OFTC/#example` becomes `OFTC%2F%23example`.\n\n\
         ## Endpoints\n\n\
         - [Channels]({base_path}/api/channels): every channel with logs, its first and last \
         day; start here for the channel parameter\n\
         - [OpenAPI description]({base_path}/api/openapi.json): the operations below, for tool \
         importers\n"
    );
    for tool in Tool::ALL {
        let definition = tool.definition();
        let schema = &definition["input_schema"];
        let required = schema["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let name = tool.name();
        out.push_str(&format!(
            "\n## {name}\n\n`GET {base_path}/api/{name}?…`\n\n{}\n\n",
            definition["description"]
                .as_str()
                .unwrap_or("")
        ));
        let mut params: Vec<_> = schema["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(param, property)| {
                let is_required = required
                    .iter()
                    .any(|r| r == param.as_str());
                (is_required, param, property)
            })
            .collect();
        params.sort_by_key(|(is_required, _, _)| !is_required);
        for (is_required, param, property) in params {
            let kind = property["type"]
                .as_str()
                .unwrap_or("string");
            let need = if is_required { ", required" } else { "" };
            let description = property["description"]
                .as_str()
                .unwrap_or("");
            out.push_str(&format!("- `{param}` ({kind}{need}): {description}\n"));
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tool {
    Search,
    Activity,
    Read,
}

impl Tool {
    const ALL: [Tool; 3] = [Tool::Search, Tool::Activity, Tool::Read];

    fn name(self) -> &'static str {
        match self {
            Tool::Search => "search",
            Tool::Activity => "activity",
            Tool::Read => "read",
        }
    }

    fn definition(self) -> Value {
        tools::definitions()
            .into_iter()
            .find(|d| d["name"] == self.name())
            .expect("tools::definitions holds every Tool")
    }

    fn execute(self, input: &Value, state: &AppState) -> Result<String, ToolError> {
        match self {
            Tool::Search => tools::execute_search(input, state),
            Tool::Activity => tools::execute_activity(input, state),
            Tool::Read => tools::execute_read(input, state),
        }
    }
}

async fn serve_tool(
    Path(name): Path<String>,
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(params): Query<Vec<(String, String)>>,
) -> Response {
    let Some(tool) = Tool::ALL
        .into_iter()
        .find(|t| t.name() == name)
    else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let input = match tool_input(&tool.definition()["input_schema"], params) {
        Ok(input) => input,
        Err(e) => {
            return (StatusCode::BAD_REQUEST, [(header::CONTENT_TYPE, TEXT)], e).into_response();
        }
    };
    let addr = state
        .limits
        .client_addr(peer, &headers);
    let budget = match tool {
        Tool::Search => check_query_len(
            &state,
            input["pattern"]
                .as_str()
                .unwrap_or(""),
        )
        .and_then(|()| take_search_budget(&state, addr)),
        Tool::Activity => take_search_budget(&state, addr),
        Tool::Read => take_search_slot(&state),
    };
    let slot = match budget {
        Ok(slot) => slot,
        Err(refused) => return refused.into_response(),
    };
    off_runtime(move || {
        let result = tool.execute(&input, &state);
        drop(slot);
        tool_response(result)
    })
    .await
}

fn tool_response(result: Result<String, ToolError>) -> Response {
    match result {
        Ok(text) => ([(header::CONTENT_TYPE, TEXT)], text).into_response(),
        Err(e) => {
            let status = match e {
                ToolError::Missing(_) | ToolError::BadRegex(_) => StatusCode::BAD_REQUEST,
                ToolError::UnknownChannel(_) | ToolError::NotAChannel(_) => StatusCode::NOT_FOUND,
            };
            (status, [(header::CONTENT_TYPE, TEXT)], e.report()).into_response()
        }
    }
}

/// The query parameters as a tool input, each value parsed to its schema
/// type; an unknown, repeated or mistyped parameter is named in the error.
fn tool_input(schema: &Value, params: Vec<(String, String)>) -> Result<Value, String> {
    let mut input = Map::new();
    for (name, raw) in params {
        let Some(property) = schema["properties"].get(&name) else {
            return Err(format!("unknown parameter: {name}"));
        };
        let value = match property["type"].as_str() {
            Some("integer") => raw
                .parse::<u64>()
                .map(Value::from)
                .map_err(|_| format!("{name} must be a non-negative integer"))?,
            Some("boolean") => match raw.as_str() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err(format!("{name} must be true or false")),
            },
            _ => {
                if let Some(allowed) = property["enum"].as_array() {
                    if !allowed
                        .iter()
                        .any(|a| a == raw.as_str())
                    {
                        return Err(format!(
                            "{name} must be one of {}",
                            Value::from(allowed.clone())
                        ));
                    }
                }
                Value::String(raw)
            }
        };
        if input
            .insert(name.clone(), value)
            .is_some()
        {
            return Err(format!("{name} given more than once"));
        }
    }
    Ok(Value::Object(input))
}

async fn serve_channels(State(state): State<Arc<AppState>>) -> Response {
    off_runtime(move || {
        (
            [(header::CONTENT_TYPE, TEXT)],
            tools::channel_list(&state.channels),
        )
            .into_response()
    })
    .await
}

async fn serve_openapi(State(state): State<Arc<AppState>>) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        openapi(
            &state
                .config
                .title,
            &state
                .config
                .base_path,
        )
        .to_string(),
    )
        .into_response()
}

fn text_response(description: &str) -> Value {
    json!({
        "description": description,
        "content": { TEXT: { "schema": { "type": "string" } } }
    })
}

fn openapi(title: &str, base_path: &str) -> Value {
    let mut paths = Map::new();
    paths.insert(
        "/api/channels".into(),
        json!({ "get": {
            "operationId": "channels",
            "description": "Every channel with logs, one per line: its path, first and last day, and file count. Channel paths are the channel parameter of the other operations.",
            "responses": { "200": text_response("The channel list") }
        }}),
    );
    for tool in Tool::ALL {
        let definition = tool.definition();
        let schema = &definition["input_schema"];
        let required = schema["required"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let parameters: Vec<Value> = schema["properties"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, property)| {
                let mut param_schema = property.clone();
                let description = param_schema
                    .as_object_mut()
                    .and_then(|o| o.remove("description"))
                    .unwrap_or(Value::Null);
                json!({
                    "name": name,
                    "in": "query",
                    "required": required.iter().any(|r| r == name.as_str()),
                    "description": description,
                    "schema": param_schema,
                })
            })
            .collect();
        paths.insert(
            format!("/api/{}", tool.name()),
            json!({ "get": {
                "operationId": tool.name(),
                "description": definition["description"],
                "parameters": parameters,
                "responses": {
                    "200": text_response("The result, line-numbered and size-bounded"),
                    "400": text_response("A missing, unknown or mistyped parameter, or an invalid regex"),
                    "404": text_response("No such channel"),
                    "429": text_response("This address is out of searches; see Retry-After"),
                    "503": text_response("All search slots are busy; see Retry-After"),
                }
            }}),
        );
    }
    let server = if base_path.is_empty() { "/" } else { base_path };
    json!({
        "openapi": "3.1.0",
        "info": {
            "title": title,
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Read-only search over IRC logs. Every operation returns plain text.",
        },
        "servers": [{ "url": server }],
        "paths": paths,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{PEER, app, app_state, channel_with_logs, get};

    fn test_app(yaml: &str) -> (tempfile::TempDir, Arc<AppState>, Router) {
        let (root, channels) =
            channel_with_logs(&[("2026-01-01", "hello world"), ("2026-01-02", "second day")]);
        let state = Arc::new(app_state(channels, yaml));
        let router = app(Arc::clone(&state), PEER);
        (root, state, router)
    }

    #[tokio::test]
    async fn each_tool_route_returns_what_the_tool_returns() {
        let (_root, state, app) = test_app("logs_dirs: []");
        let cases = [
            (
                Tool::Search,
                "pattern=hello&channel=%23c&C=1",
                json!({"pattern": "hello", "channel": "#c", "C": 1}),
            ),
            (
                Tool::Activity,
                "channel=%23c&from_date=2026-01-02",
                json!({"channel": "#c", "from_date": "2026-01-02"}),
            ),
            (
                Tool::Read,
                "channel=%23c&date=2026-01-01&events=true",
                json!({"channel": "#c", "date": "2026-01-01", "events": true}),
            ),
        ];
        for (tool, query, input) in cases {
            let (status, headers, body) =
                get(&app, &format!("/api/{}?{query}", tool.name()), &[]).await;
            assert_eq!(status, StatusCode::OK, "{tool:?}: {body}");
            assert_eq!(headers[header::CONTENT_TYPE], TEXT);
            assert_eq!(
                body,
                tool.execute(&input, &state)
                    .unwrap(),
                "{tool:?}"
            );
        }
        let (status, _, body) = get(&app, "/api/channels", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "- #c (2026-01-01 to 2026-01-02, 2 files)\n");
    }

    #[tokio::test]
    async fn bad_requests_name_their_cause() {
        let (_root, _state, app) = test_app("logs_dirs: []");
        let cases = [
            (
                "/api/search?channel=%23c",
                StatusCode::BAD_REQUEST,
                "pattern is required",
            ),
            (
                "/api/search?pattern=x&channel=%23c&color=red",
                StatusCode::BAD_REQUEST,
                "unknown parameter: color",
            ),
            (
                "/api/search?pattern=x&channel=%23c&c=lots",
                StatusCode::BAD_REQUEST,
                "c must be a non-negative integer",
            ),
            (
                "/api/search?pattern=x&channel=%23c&n=yes",
                StatusCode::BAD_REQUEST,
                "n must be true or false",
            ),
            (
                "/api/search?pattern=x&channel=%23c&order=sideways",
                StatusCode::BAD_REQUEST,
                "order must be one of",
            ),
            (
                "/api/search?pattern=x&pattern=y&channel=%23c",
                StatusCode::BAD_REQUEST,
                "pattern given more than once",
            ),
            (
                "/api/search?pattern=(&channel=%23c",
                StatusCode::BAD_REQUEST,
                "invalid regex: ",
            ),
            (
                "/api/search?pattern=x&channel=%23nope",
                StatusCode::NOT_FOUND,
                "unknown channel: #nope",
            ),
            (
                "/api/read?channel=%23c",
                StatusCode::BAD_REQUEST,
                "date (YYYY-MM-DD) is required",
            ),
        ];
        for (uri, want_status, want_body) in cases {
            let (status, _, body) = get(&app, uri, &[]).await;
            assert_eq!(status, want_status, "{uri}: {body}");
            assert!(body.starts_with(want_body), "{uri}: {body}");
        }
        let (_, _, body) = get(&app, "/api/search?pattern=(&channel=%23c", &[]).await;
        assert!(body.contains("unclosed group"), "{body}");
    }

    #[tokio::test]
    async fn search_and_activity_share_the_search_budget_read_does_not() {
        let (_root, state, app) = test_app("logs_dirs: []\nsearch:\n  per_ip_per_minute: 1\n");
        let (status, _, _) = get(&app, "/api/search?pattern=x&channel=%23c", &[]).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, _) = get(&app, "/api/activity?channel=%23c", &[]).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(headers.contains_key(header::RETRY_AFTER));
        for _ in 0..2 {
            let (status, _, _) = get(&app, "/api/read?channel=%23c&date=2026-01-01", &[]).await;
            assert_eq!(status, StatusCode::OK);
        }

        let held = Arc::clone(
            &state
                .limits
                .search_slots,
        )
        .try_acquire_many_owned(
            state
                .config
                .search
                .max_concurrent
                .get() as u32,
        )
        .unwrap();
        let (status, _, _) = get(&app, "/api/read?channel=%23c&date=2026-01-01", &[]).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        drop(held);
    }

    #[tokio::test]
    async fn read_cannot_leave_the_channel_dir() {
        let (root, channels) = channel_with_logs(&[("2026-01-01", "public")]);
        let secret = root
            .path()
            .parent()
            .unwrap()
            .join(format!(
                "{}-secret.log",
                root.path()
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
            ));
        std::fs::write(&secret, "2026-01-01T00:00:00Z <a> SECRET\n").unwrap();
        let app = app(Arc::new(app_state(channels, "logs_dirs: []")), PEER);
        let name = secret
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap();
        let (_, _, body) = get(
            &app,
            &format!("/api/read?channel=%23c&date=..%2F{name}"),
            &[],
        )
        .await;
        std::fs::remove_file(&secret).unwrap();
        assert!(!body.contains("SECRET"), "{body}");
        let (_, _, control) = get(&app, "/api/read?channel=%23c&date=2026-01-01", &[]).await;
        assert!(control.contains("public"), "{control}");
    }

    #[tokio::test]
    async fn the_catalog_links_resolve_through_the_router() {
        let (_root, _state, app) = test_app("logs_dirs: []");
        let (status, headers, body) = get(&app, "/.well-known/api-catalog", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers[header::CONTENT_TYPE],
            format!("application/linkset+json; profile=\"{RFC9727_PROFILE}\"").as_str()
        );
        assert_eq!(headers[header::LINK], catalog_link("").as_str());
        let catalog: Value = serde_json::from_str(&body).unwrap();
        let api = &catalog["linkset"][0];
        for rel in ["service-desc", "service-doc"] {
            let href = api[rel][0]["href"]
                .as_str()
                .unwrap();
            let (status, headers, _) = get(&app, href, &[]).await;
            assert_eq!(status, StatusCode::OK, "{rel} {href}");
            let media_type = headers[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap();
            assert_eq!(media_type, api[rel][0]["type"], "{rel}");
        }

        let head = axum::http::Request::head("/.well-known/api-catalog")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = tower::ServiceExt::oneshot(app.clone(), head)
            .await
            .unwrap();
        assert_eq!(resp.headers()[header::LINK], catalog_link("").as_str());

        assert_eq!(
            api_catalog("/irc")["linkset"][0]["service-doc"][0]["href"],
            "/irc/llms.txt"
        );
    }

    #[tokio::test]
    async fn html_pages_point_agents_at_the_api() {
        let (_root, state, _) = test_app("logs_dirs: []\nbase_path: /irc\n");
        let app = Router::new()
            .nest("/irc", super::super::router("/irc"))
            .with_state(state)
            .layer(axum::extract::connect_info::MockConnectInfo(
                PEER.parse::<SocketAddr>()
                    .unwrap(),
            ));
        let (status, headers, body) = get(&app, "/irc", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::LINK], catalog_link("/irc").as_str());
        assert!(
            body.contains(r#"<link rel="api-catalog" href="/irc/.well-known/api-catalog">"#),
            "{body}"
        );
        assert!(body.contains(r#"<a href="/irc/llms.txt">"#), "{body}");
        let (_, headers, _) = get(&app, "/irc/api/channels", &[]).await;
        assert!(!headers.contains_key(header::LINK));
    }

    #[test]
    fn llms_txt_documents_every_parameter_of_every_tool() {
        let text = llms_txt("Logs", "/irc");
        assert!(text.contains("](/irc/api/channels)"), "{text}");
        for tool in Tool::ALL {
            assert!(
                text.contains(&format!("`GET /irc/api/{}?…`", tool.name())),
                "{tool:?}"
            );
            let definition = tool.definition();
            let section = text
                .split(&format!("\n## {}\n", tool.name()))
                .nth(1)
                .unwrap()
                .split("\n## ")
                .next()
                .unwrap();
            for param in definition["input_schema"]["properties"]
                .as_object()
                .unwrap()
                .keys()
            {
                assert!(
                    section.contains(&format!("- `{param}` (")),
                    "{tool:?} {param}"
                );
            }
        }
    }

    #[tokio::test]
    async fn openapi_describes_every_tool_from_its_schema() {
        let (_root, _state, app) = test_app("logs_dirs: []");
        let (status, _, body) = get(&app, "/api/openapi.json", &[]).await;
        assert_eq!(status, StatusCode::OK);
        let doc: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(doc["servers"][0]["url"], "/");
        let paths = doc["paths"]
            .as_object()
            .unwrap();
        assert_eq!(paths.len(), Tool::ALL.len() + 1);
        for tool in Tool::ALL {
            let schema = &tool.definition()["input_schema"];
            let op = &doc["paths"][format!("/api/{}", tool.name())]["get"];
            let params = op["parameters"]
                .as_array()
                .unwrap();
            let props = schema["properties"]
                .as_object()
                .unwrap();
            assert_eq!(params.len(), props.len(), "{tool:?}");
            for param in params {
                let name = param["name"]
                    .as_str()
                    .unwrap();
                let prop = &props[name];
                assert_eq!(param["description"], prop["description"], "{tool:?} {name}");
                assert_eq!(param["schema"]["type"], prop["type"], "{tool:?} {name}");
                let required = schema["required"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|r| r == name);
                assert_eq!(param["required"], required, "{tool:?} {name}");
            }
            let (status, _, _) = get(&app, &format!("/api/{}", tool.name()), &[]).await;
            assert_ne!(status, StatusCode::NOT_FOUND, "{tool:?} has no route");
        }
        assert_eq!(openapi("t", "/irc")["servers"][0]["url"], "/irc");
    }
}
