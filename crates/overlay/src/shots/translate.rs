// Image translation via an Ollama (OpenAI-compatible) vision model. One call
// does OCR + translation: send the screenshot, ask for English back.
//
// The endpoint is baked in at build time from `translate.env` (see build.rs).
// If it's absent, `configured()` is false and the Translate button is hidden.
use std::path::Path;
use std::time::Duration;

use base64::Engine;

const BASE_URL: Option<&str> = option_env!("MD_TRANSLATE_BASE_URL");
const MODEL: Option<&str> = option_env!("MD_TRANSLATE_MODEL");
const API_KEY: Option<&str> = option_env!("MD_TRANSLATE_API_KEY");
const THINKING: Option<&str> = option_env!("MD_TRANSLATE_THINKING");

const PROMPT: &str = "Read all text in this image and translate it into English. \
Output only the translation — no preamble, notes, or commentary. \
If there is no readable text, reply exactly: (no text found)";

/// True if a translation endpoint was configured at build time.
pub fn configured() -> bool {
    BASE_URL.is_some() && MODEL.is_some()
}

/// Blocking: send `path` to the vision model and return the English translation.
/// Run this off the render thread — a large model can take many seconds.
pub fn translate_image(path: &Path) -> Result<String, String> {
    let (Some(base), Some(model)) = (BASE_URL, MODEL) else {
        return Err("translation is not configured".into());
    };
    let key = API_KEY.unwrap_or("ollama");

    let bytes = std::fs::read(path).map_err(|e| format!("read image: {e}"))?;
    let data_url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(&bytes));

    let mut body = serde_json::json!({
        "model": model,
        "stream": false,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": PROMPT },
                { "type": "image_url", "image_url": { "url": data_url } }
            ]
        }]
    });
    // Thinking models (Qwen3.x) otherwise spend the whole budget reasoning and
    // return empty content; llama.cpp honours `chat_template_kwargs`. Some
    // models instead write their reasoning into the answer when told not to
    // think: `thinking=on` leaves the switch out, and the server keeps the
    // reasoning apart from the answer.
    if !matches!(THINKING.map(str::trim), Some("on" | "true" | "yes" | "1")) {
        body["chat_template_kwargs"] = serde_json::json!({ "enable_thinking": false });
    }

    let url = format!("{}/chat/completions", base.trim_end_matches('/'));
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(300))).build().into();
    let resp = agent
        .post(&url)
        .header("Authorization", &format!("Bearer {key}"))
        .send_json(&body)
        .map_err(|e| format!("request failed: {e}"))?;

    let v: serde_json::Value = resp.into_body().read_json().map_err(|e| format!("bad response: {e}"))?;
    let raw = v["choices"][0]["message"]["content"].as_str().ok_or("no content in response")?;
    // Strip any leaked <think>…</think> block.
    let text = match (raw.find("<think>"), raw.find("</think>")) {
        (Some(a), Some(b)) if b > a => format!("{}{}", &raw[..a], &raw[b + 8..]),
        _ => raw.to_string(),
    };
    let text = text.trim().to_string();
    if text.is_empty() {
        let reasoning = v["choices"][0]["message"]["reasoning_content"].as_str().unwrap_or("");
        return Err(if reasoning.is_empty() {
            "empty translation".into()
        } else {
            "model only produced reasoning (thinking mode?) — no translation".into()
        });
    }
    Ok(text)
}
