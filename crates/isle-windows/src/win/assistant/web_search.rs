// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian & contributors

//! Lightweight web search tool for the Windows assistant (DuckDuckGo HTML + Instant Answer fallback).
//! Requires no external API key and returns concise, clean results back to the AI agent loop.

use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_RESULTS: usize = 6;

/// Searches the web for `query` and formats the top results for the AI.
pub fn search(query: &str) -> String {
    let query = query.trim();
    if query.is_empty() {
        return "web_search: empty query.".into();
    }
    let encoded = url_encode(query);
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent();

    // Primary: DuckDuckGo HTML lite endpoint (fast, no JS required).
    let url = format!("https://html.duckduckgo.com/html/?q={encoded}");
    if let Ok(mut resp) = agent
        .get(&url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .header("Accept-Language", "pt-BR,pt;q=0.9,en-US;q=0.8,en;q=0.7")
        .call()
        && let Ok(html) = resp.body_mut().read_to_string()
    {
        let results = parse_ddg_html(&html);
        if !results.is_empty() {
            let mut out = format!("Web search results for \"{query}\":\n");
            for (i, (title, snippet, link)) in results.into_iter().take(MAX_RESULTS).enumerate() {
                out.push_str(&format!("{}. {}", i + 1, title));
                if !snippet.is_empty() {
                    out.push_str(&format!(" — {snippet}"));
                }
                if !link.is_empty() {
                    out.push_str(&format!(" ({link})"));
                }
                out.push('\n');
            }
            return out;
        }
    }

    // Fallback: DuckDuckGo Instant Answer JSON API.
    let api_url =
        format!("https://api.duckduckgo.com/?q={encoded}&format=json&no_html=1&skip_disambig=1");
    if let Ok(mut resp) = agent.get(&api_url).call()
        && let Ok(body) = resp.body_mut().read_to_string()
        && let Ok(json) = serde_json::from_str::<serde_json::Value>(&body)
    {
        let mut lines = Vec::new();
        if let Some(abstract_text) = json["AbstractText"].as_str().filter(|s| !s.is_empty()) {
            lines.push(abstract_text.to_owned());
        }
        if let Some(answer) = json["Answer"].as_str().filter(|s| !s.is_empty()) {
            lines.push(answer.to_owned());
        }
        if let Some(topics) = json["RelatedTopics"].as_array() {
            for topic in topics.iter().take(MAX_RESULTS) {
                if let Some(text) = topic["Text"].as_str().filter(|s| !s.is_empty()) {
                    lines.push(format!("- {text}"));
                }
            }
        }
        if !lines.is_empty() {
            return format!("Web search results for \"{query}\":\n{}", lines.join("\n"));
        }
    }

    format!("web_search: no results found for \"{query}\".")
}

/// Extracts `(title, snippet, url)` tuples from DuckDuckGo HTML search results.
fn parse_ddg_html(html: &str) -> Vec<(String, String, String)> {
    let mut results = Vec::new();
    let mut rest = html;
    while let Some(pos) = rest.find("class=\"result__a\"") {
        rest = &rest[pos + "class=\"result__a\"".len()..];
        let link = extract_attr(rest, "href").unwrap_or_default();
        let Some(gt) = rest.find('>') else {
            break;
        };
        rest = &rest[gt + 1..];
        let Some(end_a) = rest.find("</a>") else {
            break;
        };
        let title = clean_html(&rest[..end_a]);
        rest = &rest[end_a + 4..];

        // Look ahead for result__snippet before the next result__a.
        let next_result = rest.find("class=\"result__a\"").unwrap_or(rest.len());
        let block = &rest[..next_result];
        let snippet = if let Some(spos) = block.find("class=\"result__snippet\"") {
            let srest = &block[spos..];
            if let Some(sgt) = srest.find('>') {
                let after = &srest[sgt + 1..];
                let send = after
                    .find("</a>")
                    .or_else(|| after.find("</div>"))
                    .unwrap_or(0);
                clean_html(&after[..send])
            } else {
                String::new()
            }
        } else {
            String::new()
        };

        if !title.is_empty() {
            results.push((title, snippet, decode_ddg_redirect(&link)));
        }
        if results.len() >= MAX_RESULTS {
            break;
        }
    }
    results
}

fn extract_attr(tag_rest: &str, attr: &str) -> Option<String> {
    let end = tag_rest.find('>')?;
    let head = &tag_rest[..end];
    let needle = format!("{attr}=\"");
    let start = head.find(&needle)? + needle.len();
    let tail = &head[start..];
    let close = tail.find('"')?;
    Some(html_unescape(&tail[..close]))
}

fn decode_ddg_redirect(link: &str) -> String {
    if let Some(pos) = link.find("uddg=") {
        let rest = &link[pos + 5..];
        let end = rest.find('&').unwrap_or(rest.len());
        return url_decode(&rest[..end]);
    }
    link.to_owned()
}

fn clean_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    html_unescape(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn html_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&nbsp;", " ")
}

pub fn url_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 3);
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex, 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
