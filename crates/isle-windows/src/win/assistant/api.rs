// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 zickrian & contributors

//! OpenAI-compatible HTTP API engine (Groq, xAI Grok, OpenAI, OpenRouter, Gemini OpenAI endpoint, Ollama, etc.).
//! Maintains the conversation history in memory and calls `{base_url}/chat/completions` via `ureq`.

use std::sync::OnceLock;
use std::time::Duration;

use isle_assistant::answer::{self, Answer};
use isle_assistant::provider::Provider;
use serde_json::{Value, json};

use super::Request;
use super::engine::{Engine, Out};

/// Maximum history messages kept in memory (excluding system prompt) to stay within context limits.
const MAX_HISTORY: usize = 30;
/// HTTP timeout for a single LLM completion.
const HTTP_TIMEOUT: Duration = Duration::from_secs(90);

/// Persistent HTTP agent with TLS Keep-Alive for fast LLM turns.
static API_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

fn api_agent() -> &'static ureq::Agent {
    API_AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(HTTP_TIMEOUT))
            .http_status_as_error(false)
            .build()
            .new_agent()
    })
}

/// Configuration for an OpenAI-compatible endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ApiConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

pub struct Api {
    config: ApiConfig,
    messages: Vec<Value>,
}

impl Api {
    pub fn start(request: &Request) -> Result<Self, String> {
        let base_url = request.api.base_url.trim().trim_end_matches('/').to_owned();
        if base_url.is_empty() {
            return Err("API URL is empty. Set it in Settings → Assistant.".into());
        }
        let model = if request.model.trim().is_empty() {
            request.api.model.trim().to_owned()
        } else {
            request.model.trim().to_owned()
        };
        if model.is_empty() {
            return Err("API model is empty. Set it in Settings → Assistant.".into());
        }
        let is_local = base_url.starts_with("http://localhost")
            || base_url.starts_with("http://127.0.0.1")
            || base_url.starts_with("http://[::1]");
        if request.api.api_key.trim().is_empty() && !is_local {
            return Err("API key is missing. Set it in Settings → Assistant.".into());
        }
        let mut messages = Vec::new();
        if !request.instructions.trim().is_empty() {
            messages.push(json!({
                "role": "system",
                "content": request.instructions,
            }));
        }
        Ok(Self {
            config: ApiConfig {
                base_url,
                api_key: request.api.api_key.trim().to_owned(),
                model,
            },
            messages,
        })
    }

    fn endpoint(&self) -> String {
        if self.config.base_url.ends_with("/chat/completions") {
            self.config.base_url.clone()
        } else {
            format!("{}/chat/completions", self.config.base_url)
        }
    }

    fn call_api(&self, force_json: bool) -> Result<String, (u16, String)> {
        let endpoint = self.endpoint();
        let mut body = json!({
            "model": self.config.model,
            "messages": self.messages,
            "temperature": 0.4,
        });
        // Disable slow thinking tokens on Gemini 2.5 Flash so voice replies stay fast (~400-700ms).
        if self
            .config
            .base_url
            .contains("generativelanguage.googleapis.com")
        {
            body["reasoning_effort"] = json!("none");
        }
        if force_json {
            body["response_format"] = json!({ "type": "json_object" });
        }

        let mut req = api_agent()
            .post(&endpoint)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json");
        if !self.config.api_key.is_empty() {
            req = req.header("Authorization", &format!("Bearer {}", self.config.api_key));
        }

        let mut resp = req
            .send_json(&body)
            .map_err(|err| (0u16, format!("Request failed: {err}")))?;

        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|err| (status, format!("Could not read response: {err}")))?;

        if !(200..300).contains(&status) {
            let msg = serde_json::from_str::<Value>(&text)
                .ok()
                .and_then(|v| {
                    v["error"]["message"]
                        .as_str()
                        .or_else(|| v["message"].as_str())
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| {
                    let snippet: String = text.chars().take(240).collect();
                    format!("HTTP {status}: {snippet}")
                });
            return Err((status, msg));
        }

        let parsed: Value = serde_json::from_str(&text)
            .map_err(|err| (status, format!("Invalid JSON from API: {err}")))?;

        let content = parsed["choices"][0]["message"]["content"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| (status, "API returned no message content".to_owned()))?;

        Ok(content)
    }

    fn trim_history(&mut self) {
        // Keep system prompt at index 0, trim oldest user/assistant pairs.
        if self.messages.len() > MAX_HISTORY + 1 {
            let excess = self.messages.len() - (MAX_HISTORY + 1);
            self.messages.drain(1..=excess);
        }
    }
}

impl Engine for Api {
    fn ask(&mut self, prompt: &str, out: &Out) -> Result<Answer, String> {
        let content_prompt = if crate::i18n::portuguese() {
            format!("[Responda SEMPRE em Português do Brasil (PT-BR), nunca em inglês]\n{prompt}")
        } else {
            prompt.to_owned()
        };
        self.messages.push(json!({
            "role": "user",
            "content": content_prompt,
        }));
        self.trim_history();

        out.activity("Thinking\u{2026}");

        // Try with JSON object response_format first; if the provider rejects response_format (HTTP 400),
        // retry once without it since the system prompt already instructs JSON output.
        let content = match self.call_api(true) {
            Ok(content) => content,
            Err((400, ref msg))
                if msg.to_lowercase().contains("response_format")
                    || msg.to_lowercase().contains("json") =>
            {
                self.call_api(false).map_err(|(_, e)| e)?
            }
            Err((_, e)) => {
                // Remove the failed user turn so a retry starts cleanly.
                self.messages.pop();
                return Err(e);
            }
        };

        self.messages.push(json!({
            "role": "assistant",
            "content": content,
        }));
        self.trim_history();

        let mut answer = answer::from_text(&content);
        normalize_actions(&mut answer.actions);
        if !answer.say.trim().is_empty() {
            out.draft(&answer.say);
        }
        Ok(answer)
    }

    fn provider(&self) -> Provider {
        Provider::Api
    }

    fn model(&self) -> &str {
        &self.config.model
    }
}

/// Normalizes common LLM action JSON shorthands into Isle's canonical `{"type": "<kind>", ...}` shape.
/// For example, Gemini 3 Flash sometimes emits `{"open_url": "https://..."}` or `{"open_app": {"app": "Chrome"}}`
/// or `{"action": "web_search", "query": "..."}` instead of `{"type": "open_url", "url": "..."}`.
fn normalize_actions(actions: &mut [Value]) {
    for action in actions.iter_mut() {
        let Some(obj) = action.as_object_mut() else {
            continue;
        };
        if obj
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
        {
            continue;
        }
        // Case 1: {"action": "open_url", ...} / {"name": "..."} / {"tool": "..."}
        for alias in ["action", "name", "tool", "kind"] {
            if let Some(kind) = obj.get(alias).and_then(Value::as_str).map(str::to_owned)
                && !kind.is_empty()
            {
                obj.insert("type".into(), Value::String(kind));
                break;
            }
        }
        if obj.contains_key("type") {
            continue;
        }
        // Case 2: single-key shorthand {"open_url": "https://..."} or {"open_app": {"app": "Chrome"}}
        if obj.len() == 1
            && let Some((key, val)) = obj.iter().next().map(|(k, v)| (k.clone(), v.clone()))
        {
            let mut normalized = serde_json::Map::new();
            normalized.insert("type".into(), Value::String(key.clone()));
            match val {
                Value::Object(inner) => {
                    for (ik, iv) in inner {
                        normalized.insert(ik, iv);
                    }
                }
                other => {
                    let field = match key.as_str() {
                        "open_url" => "url",
                        "open_app" | "close_app" => "app",
                        "web_search" | "play_music" => "query",
                        "check" | "terminal" | "run" | "run_powershell" | "media" | "focus"
                        | "window" => "command",
                        "add_task" | "add_event" | "remind" => "text",
                        "save_memory" => "fact",
                        "forget_memory" => "query",
                        "read_skill" | "kill_process" => "name",
                        "open_folder" | "open_file" | "reveal_file" | "list_folder"
                        | "create_folder" => "path",
                        "settings" => "panel",
                        "find_apps" | "find_files" => "terms",
                        "volume" | "brightness" => "level",
                        "dark_mode" | "wifi" | "bluetooth" => "on",
                        _ => "value",
                    };
                    normalized.insert(field.into(), other);
                }
            }
            *action = Value::Object(normalized);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_shorthand_and_alias_actions() {
        let mut actions = vec![
            json!({"open_url": "https://drive.google.com"}),
            json!({"open_app": {"app": "Google Chrome"}}),
            json!({"action": "web_search", "query": "dolar hoje"}),
            json!({"type": "volume", "level": 40}),
        ];
        normalize_actions(&mut actions);
        assert_eq!(
            actions[0],
            json!({"type": "open_url", "url": "https://drive.google.com"})
        );
        assert_eq!(
            actions[1],
            json!({"type": "open_app", "app": "Google Chrome"})
        );
        assert_eq!(actions[2]["type"], json!("web_search"));
        assert_eq!(actions[2]["query"], json!("dolar hoje"));
        assert_eq!(actions[3], json!({"type": "volume", "level": 40}));
    }
}
