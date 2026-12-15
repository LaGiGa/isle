// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian & contributors

//! Real-time web research tool for the Windows assistant:
//! - Live weather via wttr.in (Portuguese, auto-city or configured city)
//! - Live USD/EUR/BRL exchange rates via AwesomeAPI
//! - Live Crypto prices (BTC, ETH, SOL, XRP, ADA, DOGE) via CoinGecko
//! - General web & product price search via DuckDuckGo HTML + Instant Answer + Wikipedia PT fallback

use std::time::Duration;

use serde_json::Value;

const TIMEOUT: Duration = Duration::from_secs(12);
const MAX_RESULTS: usize = 6;

fn http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .new_agent()
}

/// Searches the web for `query`, automatically enriching with live weather, currency (USD/EUR),
/// and cryptocurrency data when relevant. `default_city` is used for weather if no city is in `query`.
pub fn search_with_city(query: &str, default_city: &str) -> String {
    let query = query.trim();
    if query.is_empty() {
        return "web_search: empty query.".into();
    }
    let lower = query.to_lowercase();
    let mut sections: Vec<String> = Vec::new();

    // 1) Live Weather
    if is_weather_query(&lower)
        && let Some(weather) = fetch_weather(query, default_city)
    {
        sections.push(weather);
    }

    // 2) Live Currency (USD / EUR / BRL)
    if is_currency_query(&lower)
        && let Some(fx) = fetch_currencies()
    {
        sections.push(fx);
    }

    // 3) Live Crypto (BTC / ETH / SOL / etc.)
    if is_crypto_query(&lower)
        && let Some(crypto) = fetch_crypto(&lower)
    {
        sections.push(crypto);
    }

    // 4) General Web Search (product prices, news, facts, comparisons)
    let web = fetch_web_results(query);
    if !web.is_empty() {
        sections.push(web);
    }

    if sections.is_empty() {
        format!("web_search: no results found for \"{query}\".")
    } else {
        sections.join("\n\n")
    }
}

/// Backwards-compatible entry point without a default city.
#[allow(dead_code)]
pub fn search(query: &str) -> String {
    search_with_city(query, "")
}

fn is_weather_query(lower: &str) -> bool {
    [
        "clima",
        "tempo",
        "previsão",
        "previsao",
        "temperatura",
        "chuva",
        "chover",
        "weather",
        "forecast",
        "graus",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_currency_query(lower: &str) -> bool {
    [
        "dólar",
        "dolar",
        "usd",
        "euro",
        "eur",
        "cotação",
        "cotacao",
        "câmbio",
        "cambio",
        "moeda",
        "dollar",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

fn is_crypto_query(lower: &str) -> bool {
    [
        "cripto", "crypto", "bitcoin", "btc", "ethereum", "eth", "solana", "sol", "xrp", "ripple",
        "cardano", "ada", "doge", "usdt",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Fetches live weather from `wttr.in` in JSON format (`lang=pt`).
pub fn fetch_weather(query: &str, default_city: &str) -> Option<String> {
    // Extract a city if the query has "em <City>" or "in <City>", otherwise use default_city (or IP auto-detect).
    let city = extract_city_from_query(query)
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| default_city.trim().to_owned());
    let path = if city.is_empty() {
        String::new()
    } else {
        url_encode(&city)
    };
    let url = format!("https://wttr.in/{path}?format=j1&lang=pt");
    let mut resp = http_agent()
        .get(&url)
        .header("User-Agent", "curl/8.5.0")
        .call()
        .ok()?;
    if !(200..300).contains(&resp.status().as_u16()) {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    let json: Value = serde_json::from_str(&body).ok()?;
    let cur = &json["current_condition"][0];
    let temp = cur["temp_C"].as_str()?;
    let feels = cur["FeelsLikeC"].as_str().unwrap_or(temp);
    let humidity = cur["humidity"].as_str().unwrap_or("?");
    let desc = cur["lang_pt"][0]["value"]
        .as_str()
        .or_else(|| cur["weatherDesc"][0]["value"].as_str())
        .unwrap_or("Desconhecido");
    let area = json["nearest_area"][0]["areaName"][0]["value"]
        .as_str()
        .unwrap_or(if city.is_empty() {
            "Sua região"
        } else {
            &city
        });
    let today = &json["weather"][0];
    let min_c = today["mintempC"].as_str().unwrap_or("?");
    let max_c = today["maxtempC"].as_str().unwrap_or("?");
    let rain = today["hourly"][4]["chanceofrain"].as_str().unwrap_or("0");

    Some(format!(
        "[CLIMA AO VIVO — {area}]\nAtual: {temp}°C (sensação {feels}°C), {desc}, umidade {humidity}%.\nHoje: mínima {min_c}°C, máxima {max_c}°C, chance de chuva {rain}%."
    ))
}

fn extract_city_from_query(query: &str) -> Option<String> {
    let lower = query.to_lowercase();
    for prep in [" em ", " de ", " para ", " in "] {
        if let Some(pos) = lower.rfind(prep) {
            let after = query[pos + prep.len()..]
                .trim()
                .trim_end_matches(['?', '.', '!', ','])
                .trim();
            // Skip time words like "hoje", "amanhã", "agora".
            let cleaned: Vec<&str> = after
                .split_whitespace()
                .take_while(|w| {
                    !matches!(
                        w.to_lowercase().as_str(),
                        "hoje" | "amanhã" | "amanha" | "agora" | "today" | "tomorrow" | "now"
                    )
                })
                .collect();
            if !cleaned.is_empty() {
                return Some(cleaned.join(" "));
            }
        }
    }
    None
}

/// Fetches live USD-BRL, EUR-BRL and BTC-BRL from AwesomeAPI (free, no key).
pub fn fetch_currencies() -> Option<String> {
    let url = "https://economia.awesomeapi.com.br/json/last/USD-BRL,EUR-BRL,BTC-BRL";
    let mut resp = http_agent().get(url).call().ok()?;
    if !(200..300).contains(&resp.status().as_u16()) {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    let json: Value = serde_json::from_str(&body).ok()?;
    let mut lines = vec!["[COTAÇÕES AO VIVO — AwesomeAPI]".to_owned()];
    for (key, label) in [
        ("USDBRL", "Dólar (USD/BRL)"),
        ("EURBRL", "Euro (EUR/BRL)"),
        ("BTCBRL", "Bitcoin (BTC/BRL)"),
    ] {
        if let Some(bid) = json[key]["bid"].as_str() {
            let pct = json[key]["pctChange"].as_str().unwrap_or("0");
            lines.push(format!("- {label}: R$ {bid} ({pct}% hoje)"));
        }
    }
    (lines.len() > 1).then(|| lines.join("\n"))
}

/// Fetches live cryptocurrency prices in BRL and USD from CoinGecko (free, no key).
pub fn fetch_crypto(lower_query: &str) -> Option<String> {
    let mut ids = vec!["bitcoin", "ethereum", "solana"];
    if lower_query.contains("xrp") || lower_query.contains("ripple") {
        ids.push("ripple");
    }
    if lower_query.contains("cardano") || lower_query.contains("ada") {
        ids.push("cardano");
    }
    if lower_query.contains("doge") {
        ids.push("dogecoin");
    }
    let url = format!(
        "https://api.coingecko.com/api/v3/simple/price?ids={}&vs_currencies=brl,usd&include_24hr_change=true",
        ids.join(",")
    );
    let mut resp = http_agent()
        .get(&url)
        .header("Accept", "application/json")
        .call()
        .ok()?;
    if !(200..300).contains(&resp.status().as_u16()) {
        return None;
    }
    let body = resp.body_mut().read_to_string().ok()?;
    let json: Value = serde_json::from_str(&body).ok()?;
    let mut lines = vec!["[CRIPTOMOEDAS AO VIVO — CoinGecko]".to_owned()];
    for id in ids {
        if let Some(obj) = json.get(id)
            && let Some(brl) = obj["brl"].as_f64()
        {
            let usd = obj["usd"].as_f64().unwrap_or(0.0);
            let chg = obj["brl_24h_change"].as_f64().unwrap_or(0.0);
            lines.push(format!(
                "- {}: R$ {:.2} / US$ {:.2} ({:+.2}% 24h)",
                id.to_uppercase(),
                brl,
                usd,
                chg
            ));
        }
    }
    (lines.len() > 1).then(|| lines.join("\n"))
}

fn fetch_web_results(query: &str) -> String {
    let encoded = url_encode(query);
    let agent = http_agent();

    // Primary: DuckDuckGo HTML lite endpoint (great for product prices, news & general search).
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
            let mut out = format!("[RESULTADOS WEB para \"{query}\"]\n");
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

    // Fallback 1: DuckDuckGo Instant Answer JSON API.
    let api_url =
        format!("https://api.duckduckgo.com/?q={encoded}&format=json&no_html=1&skip_disambig=1");
    if let Ok(mut resp) = agent.get(&api_url).call()
        && let Ok(body) = resp.body_mut().read_to_string()
        && let Ok(json) = serde_json::from_str::<Value>(&body)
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
            return format!("[RESULTADOS WEB para \"{query}\"]\n{}", lines.join("\n"));
        }
    }

    // Fallback 2: Wikipedia PT search API (reliable factual fallback).
    let wiki_url = format!(
        "https://pt.wikipedia.org/w/api.php?action=query&list=search&srsearch={encoded}&format=json&srlimit=3"
    );
    if let Ok(mut resp) = agent
        .get(&wiki_url)
        .header("User-Agent", "IsleAssistant/1.8 (Windows)")
        .call()
        && let Ok(body) = resp.body_mut().read_to_string()
        && let Ok(json) = serde_json::from_str::<Value>(&body)
        && let Some(items) = json["query"]["search"].as_array()
        && !items.is_empty()
    {
        let mut out = format!("[WIKIPEDIA PT para \"{query}\"]\n");
        for item in items {
            let title = item["title"].as_str().unwrap_or("");
            let snippet = clean_html(item["snippet"].as_str().unwrap_or(""));
            if !title.is_empty() {
                out.push_str(&format!("- {title}: {snippet}\n"));
            }
        }
        return out;
    }

    String::new()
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
