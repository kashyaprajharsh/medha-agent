//! Search without a key: Parallel, then Exa, then DuckDuckGo; the first with results answers.

use super::*;
use std::time::{Duration, Instant};

const PARALLEL: &str = "https://search.parallel.ai/mcp";
const EXA: &str = "https://mcp.exa.ai/mcp";
const DDG_HTML: &str = "https://html.duckduckgo.com/html/";
const DDG_LITE: &str = "https://lite.duckduckgo.com/lite/";
/// Longest snippet kept per result, so a search stays a small part of the context.
const SNIPPET_CHARS: usize = 800;
/// How long DuckDuckGo is skipped once it answers with its bot check.
const DDG_PAUSE: Duration = Duration::from_secs(300);

/// Where a keyless search sends the query first.
pub(super) const FIRST: &str = PARALLEL;

static DDG_BLOCKED: Pause = Pause(Mutex::new(None));

pub(super) async fn search(
    client: &reqwest::Client,
    query: &str,
    max: usize,
) -> Result<Value, ToolError> {
    let mut failed = Vec::new();
    for engine in [Engine::Parallel, Engine::Exa, Engine::DuckDuckGo] {
        match engine.run(client, query, max).await {
            Ok(results) if !results.is_empty() => {
                let count = results.len();
                return Ok(
                    json!({ "query": query, "results": results, "count": count, "backend": engine.name() }),
                );
            }
            Ok(_) => failed.push(format!("{}: no results", engine.name())),
            Err(ToolError::Security(reason)) => return Err(ToolError::Security(reason)),
            Err(error) => failed.push(format!("{}: {error}", engine.name())),
        }
    }
    Err(ToolError::Failed(format!(
        "no keyless search engine answered ({})",
        failed.join("; ")
    )))
}

#[derive(Clone, Copy)]
enum Engine {
    Parallel,
    Exa,
    DuckDuckGo,
}

impl Engine {
    fn name(self) -> &'static str {
        match self {
            Engine::Parallel => "parallel",
            Engine::Exa => "exa",
            Engine::DuckDuckGo => "duckduckgo",
        }
    }

    async fn run(
        self,
        client: &reqwest::Client,
        query: &str,
        max: usize,
    ) -> Result<Vec<Value>, ToolError> {
        match self {
            Engine::Parallel => {
                let arguments = json!({ "objective": query, "search_queries": [query] });
                let result = mcp_call(client, PARALLEL, "web_search", query, arguments).await?;
                Ok(parallel_results(&result, max))
            }
            Engine::Exa => {
                let arguments = json!({ "query": query, "numResults": max });
                let result = mcp_call(client, EXA, "web_search_exa", query, arguments).await?;
                Ok(exa_results(&result, max))
            }
            Engine::DuckDuckGo => duckduckgo(client, query, max).await,
        }
    }
}

/// One tool call to a search service's MCP endpoint.
async fn mcp_call(
    client: &reqwest::Client,
    url: &str,
    tool: &str,
    query: &str,
    arguments: Value,
) -> Result<Value, ToolError> {
    kernel::egress::check(url, &json!({ "query": query })).map_err(ToolError::Security)?;
    let response = client
        .post(url)
        .header(
            reqwest::header::ACCEPT,
            "application/json, text/event-stream",
        )
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                       "params": { "name": tool, "arguments": arguments } }))
        .send()
        .await
        .map_err(request_failed)?;
    if !response.status().is_success() {
        return Err(ToolError::Failed(format!(
            "HTTP {}",
            response.status().as_u16()
        )));
    }
    let body = read_body_capped(response, 1024 * 1024).await?;
    mcp_result(&String::from_utf8_lossy(&body))
}

/// The `result` of a tool call, sent as plain JSON or as an event stream.
fn mcp_result(body: &str) -> Result<Value, ToolError> {
    let messages = std::iter::once(body.trim()).chain(
        body.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim),
    );
    for message in messages.filter_map(|text| serde_json::from_str::<Value>(text).ok()) {
        if let Some(error) = message.get("error") {
            let reason = error["message"]
                .as_str()
                .unwrap_or("the tool call was refused");
            return Err(ToolError::Failed(reason.to_owned()));
        }
        let Some(result) = message.get("result") else {
            continue;
        };
        if result["isError"] == true {
            return Err(ToolError::Failed(content_text(result)));
        }
        return Ok(result.clone());
    }
    Err(ToolError::Failed("the answer held no result".into()))
}

fn content_text(result: &Value) -> String {
    result["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| item["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parallel_results(result: &Value, max: usize) -> Vec<Value> {
    result["structuredContent"]["results"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let url = item["url"].as_str()?;
            let excerpts: Vec<&str> = item["excerpts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            Some(json!({
                "title": snippet(item["title"].as_str().unwrap_or_default()),
                "url": url,
                "snippet": snippet(&excerpts.join(" ")),
            }))
        })
        .take(max)
        .collect()
}

/// Exa answers in text: one `Title:`/`URL:` block per result, blocks split by `---`.
fn exa_results(result: &Value, max: usize) -> Vec<Value> {
    content_text(result)
        .split("\n\n---\n\n")
        .filter_map(|block| {
            let field = |name: &str| {
                block
                    .lines()
                    .find_map(|line| line.strip_prefix(name))
                    .map(str::trim)
            };
            let url = field("URL:")?;
            let body = ["\nHighlights:", "\nText:"]
                .iter()
                .find_map(|marker| block.split_once(marker).map(|(_, rest)| rest))
                .unwrap_or_default();
            Some(json!({
                "title": field("Title:").unwrap_or_default(),
                "url": url,
                "snippet": snippet(body),
            }))
        })
        .take(max)
        .collect()
}

/// `text` on one line, cut to [`SNIPPET_CHARS`].
fn snippet(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(SNIPPET_CHARS) {
        Some((cut, _)) => format!("{}…", &flat[..cut]),
        None => flat,
    }
}

/// Parses a DuckDuckGo results page (`html` string, `max` cap) into result values.
type DdgParser = fn(&str, usize) -> Vec<Value>;

async fn duckduckgo(
    client: &reqwest::Client,
    query: &str,
    max: usize,
) -> Result<Vec<Value>, ToolError> {
    if let Some(left) = DDG_BLOCKED.remaining() {
        return Err(ToolError::Failed(format!(
            "skipped for {} s: it is rate-limiting this machine",
            left.as_secs()
        )));
    }
    let mut last = String::from("no results");
    let pages: [(&str, DdgParser); 2] = [(DDG_HTML, parse_ddg), (DDG_LITE, parse_ddg_lite)];
    for (url, parse) in pages {
        kernel::egress::check(url, &json!({ "query": query })).map_err(ToolError::Security)?;
        let response = client
            .post(url)
            .header(reqwest::header::ACCEPT_LANGUAGE, "en-US,en;q=0.9")
            .header(reqwest::header::REFERER, "https://duckduckgo.com/")
            .form(&[("q", query)])
            .send()
            .await;
        let response = match response {
            Ok(response) => response,
            Err(error) => {
                last = request_failed(error).to_string();
                continue;
            }
        };
        // Its bot check answers 202; every page of it is blocked for this address alike.
        if response.status() == reqwest::StatusCode::ACCEPTED {
            DDG_BLOCKED.start();
            return Err(ToolError::Failed(
                "it is rate-limiting this machine (bot check); skipped for 5 minutes".into(),
            ));
        }
        let html = match response.text().await {
            Ok(html) => html,
            Err(error) => {
                last = error.to_string();
                continue;
            }
        };
        let results = parse(&html, max); // sync: scraper DOM never crosses an await
        if !results.is_empty() {
            return Ok(results);
        }
    }
    Err(ToolError::Failed(last))
}

#[derive(Default)]
struct Pause(Mutex<Option<Instant>>);

impl Pause {
    fn start(&self) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
    }

    fn remaining(&self) -> Option<Duration> {
        let since = (*self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))?;
        DDG_PAUSE.checked_sub(since.elapsed())
    }
}

#[cfg(test)]
#[path = "keyless_search_tests.rs"]
mod tests;
