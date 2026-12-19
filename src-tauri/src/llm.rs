use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::models::{CandidateDraft, NormalizedTranscript, TranscriptSegment};

#[derive(Debug, Clone, Copy)]
pub struct LlmGenerationConfig<'a> {
    pub model_name: Option<&'a str>,
    pub max_clips: usize,
    pub max_tokens: Option<u32>,
}

const MIN_AUTO_MAX_TOKENS: u32 = 8192;
const MAX_ALLOWED_TOKENS: u32 = 128_000;
const MIN_CLIPS: usize = 1;
const MAX_CLIPS: usize = 100;

fn clamp_max_clips(max_clips: usize) -> usize {
    max_clips.clamp(MIN_CLIPS, MAX_CLIPS)
}

/// Computes `max_tokens` dynamically from video duration and requested clip count,
/// or uses the user's explicit override when provided.
pub fn resolve_max_tokens(
    duration_sec: f64,
    max_clips: usize,
    user_max_tokens: Option<u32>,
) -> u32 {
    if let Some(tokens) = user_max_tokens.filter(|&t| t > 0) {
        return tokens.clamp(1024, MAX_ALLOWED_TOKENS);
    }

    let clips = clamp_max_clips(max_clips) as u32;
    let by_clips = clips.saturating_mul(280).saturating_add(2048);
    let by_duration = if duration_sec > 7200.0 {
        24576
    } else if duration_sec > 3600.0 {
        16384
    } else if duration_sec > 1800.0 {
        12288
    } else {
        MIN_AUTO_MAX_TOKENS
    };

    by_clips
        .max(by_duration)
        .max(MIN_AUTO_MAX_TOKENS)
        .min(65536)
}

fn build_viral_prompt(segments: &str, max_clips: usize) -> String {
    let target = clamp_max_clips(max_clips);
    format!(
        "You are an elite, world-class social media strategist with a track record of generating viral multi-million-view Shorts, TikToks, and Reels. \
Your sole objective is to identify the ABSOLUTE BEST, most highly-engaging, and trend-setting short-form clip candidates from the provided transcript. \
Do NOT pick random or mediocre segments. Be ruthless in your selection, but extract AS MANY highly viral moments as possible across the entire transcript from start to finish. \
Every candidate must have an insanely strong, curiosity-inducing hook in the first 3 seconds to stop the scroll. \
Clips should be 30-90 seconds long, completely self-contained, cut at clean boundaries, and deliver a massive payoff (a mind-blowing fact, hilarious joke, highly controversial opinion, or deep emotional insight). \
Return up to {target} candidates as JSON matching exactly this schema: \
{{\"candidates\":[{{\"start\":0.0,\"end\":0.0,\"score\":0.0,\"hook\":\"...\",\"rationale\":\"...\"}}]}}

Transcript:
{segments}"
    )
}

fn min_duration_for(transcript: &NormalizedTranscript) -> f64 {
    if transcript.duration < 60.0 {
        (transcript.duration * 0.5).max(5.0)
    } else {
        30.0
    }
}

#[derive(Debug, Deserialize)]
struct AnthropicMessage {
    content: Vec<AnthropicContent>,
}

#[derive(Debug, Deserialize)]
struct AnthropicContent {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatCompletionChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChoice {
    message: ChatCompletionMessage,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionMessage {
    content: String,
}

fn build_openai_compatible_body(
    model: &str,
    prompt: String,
    max_tokens: Option<u32>,
) -> serde_json::Value {
    let mut body = json!({
        "model": model,
        "messages": [
            {
                "role": "user",
                "content": prompt,
            }
        ],
        "temperature": 0.2,
        "response_format": {
            "type": "json_object"
        }
    });
    if let Some(tokens) = max_tokens.filter(|&t| t > 0) {
        body["max_tokens"] = json!(tokens.clamp(1024, MAX_ALLOWED_TOKENS));
    }
    body
}

async fn detect_candidates_openai_compatible(
    provider_name: &str,
    endpoint: &str,
    env_var: &str,
    default_model: &str,
    transcript: &NormalizedTranscript,
    api_key: &str,
    config: LlmGenerationConfig<'_>,
) -> Result<Vec<CandidateDraft>> {
    let segments = compact_segments(&transcript.segments);
    let max_clips = clamp_max_clips(config.max_clips);
    let prompt = build_viral_prompt(&segments, max_clips);
    let model = pick_model(config.model_name, env_var, default_model);

    let response = reqwest::Client::new()
        .post(endpoint)
        .header("Authorization", format!("Bearer {api_key}"))
        .json(&build_openai_compatible_body(&model, prompt, config.max_tokens))
        .send()
        .await
        .with_context(|| format!("calling {provider_name}"))?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow!(
            "{provider_name} request failed for model \"{model}\" ({status}): {body}"
        ));
    }

    let res_body: ChatCompletionResponse = response
        .json()
        .await
        .with_context(|| format!("parsing {provider_name} response"))?;
    let text = res_body
        .choices
        .first()
        .map(|c| c.message.content.clone())
        .ok_or_else(|| anyhow!("{provider_name} response did not include choices content"))?;

    parse_candidate_json(&text, min_duration_for(transcript), max_clips)
}

pub async fn detect_candidates_with_deepseek(
    transcript: &NormalizedTranscript,
    api_key: &str,
    config: LlmGenerationConfig<'_>,
) -> Result<Vec<CandidateDraft>> {
    // `deepseek-chat` was retired on 2026-07-24 and now returns 400 (issue #33).
    detect_candidates_openai_compatible(
        "DeepSeek",
        "https://api.deepseek.com/chat/completions",
        "DEEPSEEK_MODEL",
        "deepseek-v4-flash",
        transcript,
        api_key,
        config,
    )
    .await
}

#[derive(Debug, Deserialize)]
struct GeminiResponse {
    candidates: Vec<GeminiCandidate>,
}

#[derive(Debug, Deserialize)]
struct GeminiCandidate {
    content: GeminiContent,
}

#[derive(Debug, Deserialize)]
struct GeminiContent {
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Deserialize)]
struct GeminiPart {
    text: Option<String>,
}

pub async fn detect_candidates_with_gemini(
    transcript: &NormalizedTranscript,
    api_key: &str,
    config: LlmGenerationConfig<'_>,
) -> Result<Vec<CandidateDraft>> {
    let segments = compact_segments(&transcript.segments);
    let max_clips = clamp_max_clips(config.max_clips);
    let prompt = build_viral_prompt(&segments, max_clips);

    // `gemini-flash-latest` is Google's alias for the current Flash model, so the
    // default keeps working when older versions are shut down (issue #46).
    let model = pick_model(config.model_name, "GEMINI_MODEL", "gemini-flash-latest");
    let model = model.trim_start_matches("models/").to_string();
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{}:generateContent",
        model
    );

    let mut generation_config = json!({
        "responseMimeType": "application/json",
        "temperature": 0.2
    });
    if let Some(tokens) = config.max_tokens.filter(|&t| t > 0) {
        generation_config["maxOutputTokens"] = json!(tokens.clamp(1024, MAX_ALLOWED_TOKENS));
    }

    let response = reqwest::Client::new()
        .post(&url)
        .header("x-goog-api-key", api_key)
        .json(&json!({
            "contents": [
                {
                    "parts": [
                        {
                            "text": prompt
                        }
                    ]
                }
            ],
            "generationConfig": generation_config
        }))
        .send()
        .await
        .context("calling Gemini")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow!("Gemini request failed for model \"{model}\" ({status}): {body}"));
    }

    let res_body: GeminiResponse = response.json().await.context("parsing Gemini response")?;
    let text = res_body
        .candidates
        .first()
        .and_then(|c| c.content.parts.first())
        .and_then(|p| p.text.clone())
        .ok_or_else(|| anyhow!("Gemini response did not include content text"))?;

    parse_candidate_json(&text, min_duration_for(transcript), max_clips)
}

pub async fn detect_candidates_with_openai(
    transcript: &NormalizedTranscript,
    api_key: &str,
    config: LlmGenerationConfig<'_>,
) -> Result<Vec<CandidateDraft>> {
    detect_candidates_openai_compatible(
        "OpenAI",
        "https://api.openai.com/v1/chat/completions",
        "OPENAI_MODEL",
        "gpt-4o-mini",
        transcript,
        api_key,
        config,
    )
    .await
}

pub async fn detect_candidates_with_openrouter(
    transcript: &NormalizedTranscript,
    api_key: &str,
    config: LlmGenerationConfig<'_>,
) -> Result<Vec<CandidateDraft>> {
    detect_candidates_openai_compatible(
        "OpenRouter",
        "https://openrouter.ai/api/v1/chat/completions",
        "OPENROUTER_MODEL",
        "google/gemini-2.5-flash",
        transcript,
        api_key,
        config,
    )
    .await
}

pub async fn detect_candidates_with_groq(
    transcript: &NormalizedTranscript,
    api_key: &str,
    config: LlmGenerationConfig<'_>,
) -> Result<Vec<CandidateDraft>> {
    // Groq shut down llama-3.3-70b-versatile on 2026-08-16; this is its recommended replacement.
    detect_candidates_openai_compatible(
        "Groq",
        "https://api.groq.com/openai/v1/chat/completions",
        "GROQ_MODEL",
        "openai/gpt-oss-120b",
        transcript,
        api_key,
        config,
    )
    .await
}

#[derive(Debug, Serialize)]
struct ClaudeMessage<'a> {
    role: &'a str,
    content: String,
}

fn build_claude_request_body(model: &str, prompt: String, max_tokens: u32) -> serde_json::Value {
    json!({
        "model": model,
        // Up to 25+ candidates with hooks and rationales needs dynamic token
        // capacity; a cut-off reply is invalid JSON.
        "max_tokens": max_tokens,
        "messages": [
            ClaudeMessage {
                role: "user",
                content: prompt,
            }
        ]
    })
}

pub async fn detect_candidates_with_claude(
    transcript: &NormalizedTranscript,
    api_key: &str,
    config: LlmGenerationConfig<'_>,
) -> Result<Vec<CandidateDraft>> {
    let segments = compact_segments(&transcript.segments);
    let max_clips = clamp_max_clips(config.max_clips);
    let prompt = build_viral_prompt(&segments, max_clips);

    // The old default (claude-3-5-sonnet-latest) has been retired (issue #58).
    let model = pick_model(config.model_name, "ANTHROPIC_MODEL", "claude-sonnet-5-5");
    let max_tokens = resolve_max_tokens(transcript.duration, max_clips, config.max_tokens);

    let response = reqwest::Client::new()
        .post("https://api.anthropic.com/v1/messages")
        .header("x-api-key", api_key)
        .header("anthropic-version", "2023-06-01")
        .json(&build_claude_request_body(&model, prompt, max_tokens))
        .send()
        .await
        .context("calling Claude")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow!("Claude request failed for model \"{model}\" ({status}): {body}"));
    }

    let message: AnthropicMessage = response.json().await.context("parsing Claude response")?;
    let text = message
        .content
        .into_iter()
        .find_map(|content| content.text)
        .ok_or_else(|| anyhow!("Claude response did not include text content"))?;

    parse_candidate_json(&text, min_duration_for(transcript), max_clips)
}

#[derive(Debug, Deserialize)]
struct OllamaMessage {
    content: String,
}

#[derive(Debug, Deserialize)]
struct OllamaResponse {
    message: OllamaMessage,
}

pub async fn detect_candidates_with_local_llm(
    transcript: &NormalizedTranscript,
    model_name: &str,
    max_clips: usize,
    user_max_tokens: Option<u32>,
) -> Result<Vec<CandidateDraft>> {
    let segments = compact_segments(&transcript.segments);
    let max_clips = clamp_max_clips(max_clips);

    let system_instructions = format!(
        "You are an elite, world-class social media strategist with a track record of generating viral multi-million-view Shorts, TikToks, and Reels. \
Your sole objective is to identify the ABSOLUTE BEST, most highly-engaging, and trend-setting short-form clip candidates from the provided transcript. \
Do NOT pick random or mediocre segments. Be ruthless in your selection. \
Every candidate must have an insanely strong, curiosity-inducing hook in the first 3 seconds to stop the scroll. \
CRITICAL: Each clip candidate MUST have a duration between 30 and 90 seconds (i.e. 'end' minus 'start' must be between 30.0 and 90.0). \
Do NOT return short clips of less than 30 seconds. Combine multiple adjacent sentences to build a meaningful segment of 30-90 seconds. \
Favor highly shareable content: concrete stories, strong opinions, emotional turns, surprising or counter-intuitive claims, clear payoffs, and high-energy/dramatic peaks. \
Identify and return up to {max_clips} candidates (at least 3 when the transcript has enough content) spread across the entire transcript. Do not return an empty candidates list. \
Ensure the 'start' and 'end' values correspond to actual timestamps in the transcript. Do not output 0.0 for start and end times."
    );

    let user_content = format!("Transcript:\n{}", segments);

    let mut options = json!({
        "temperature": 0.2
    });
    if let Some(tokens) = user_max_tokens.filter(|&t| t > 0) {
        options["num_predict"] = json!(tokens.clamp(1024, MAX_ALLOWED_TOKENS));
    }

    let response = reqwest::Client::new()
        .post("http://localhost:11434/api/chat")
        .json(&json!({
            "model": model_name,
            "messages": [
                {
                    "role": "system",
                    "content": system_instructions,
                },
                {
                    "role": "user",
                    "content": user_content,
                }
            ],
            "stream": false,
            "options": options,
            "format": {
                "type": "object",
                "properties": {
                    "candidates": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "start": { "type": "number" },
                                "end": { "type": "number" },
                                "score": { "type": "number" },
                                "hook": { "type": "string" },
                                "rationale": { "type": "string" }
                            },
                            "required": ["start", "end", "score", "hook", "rationale"]
                        }
                    }
                },
                "required": ["candidates"]
            }
        }))
        .send()
        .await
        .context("calling local Ollama")?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        return Err(anyhow!("Local Ollama request failed ({status}): {body}"));
    }

    let res_body: OllamaResponse = response
        .json()
        .await
        .context("parsing local Ollama response")?;
    parse_candidate_json(&res_body.message.content, min_duration_for(transcript), max_clips)
}

/// The model chosen in API Settings, else the provider's environment variable,
/// else `default`. Providers retire models often (issues #33, #46, #58), so the
/// user can always switch without waiting for a new release.
fn pick_model(model_name: Option<&str>, env_var: &str, default: &str) -> String {
    model_name
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_string)
        .or_else(|| {
            std::env::var(env_var)
                .ok()
                .map(|model| model.trim().to_string())
                .filter(|model| !model.is_empty())
        })
        .unwrap_or_else(|| default.to_string())
}

fn compact_segments(segments: &[TranscriptSegment]) -> String {
    segments
        .iter()
        .map(|segment| {
            let speaker = segment.speaker.as_deref().unwrap_or("Speaker");
            format!(
                "[{:.2}-{:.2}] {}: {}",
                segment.start, segment.end, speaker, segment.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_candidate_json(text: &str, min_duration: f64, max_clips: usize) -> Result<Vec<CandidateDraft>> {
    let trimmed = text
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    let val: serde_json::Value = serde_json::from_str(trimmed).context("parsing candidate JSON")?;

    let candidates_arr = if val.is_array() {
        val.as_array().cloned()
    } else if val.is_object() {
        let mut found_arr = None;
        for key in &[
            "candidates",
            "Candidates",
            "moments",
            "clips",
            "segments",
            "results",
        ] {
            if let Some(arr) = val.get(*key).and_then(|v| v.as_array()) {
                found_arr = Some(arr.clone());
                break;
            }
        }
        if found_arr.is_none() {
            if let Some(obj) = val.as_object() {
                for (_key, value) in obj {
                    if let Some(arr) = value.as_array() {
                        found_arr = Some(arr.clone());
                        break;
                    }
                }
            }
        }
        if found_arr.is_some() {
            found_arr
        } else if val.get("start").is_some() && val.get("end").is_some() {
            Some(vec![val.clone()])
        } else {
            None
        }
    } else {
        None
    };

    let concrete_arr = candidates_arr.ok_or_else(|| {
        anyhow!(
            "Ollama output does not contain a candidates array. Raw output: {}",
            trimmed
        )
    })?;

    let mut drafts = Vec::new();
    for item in &concrete_arr {
        let start = match item.get("start") {
            Some(v) => {
                if let Some(f) = v.as_f64() {
                    f
                } else if let Some(s) = v.as_str() {
                    s.parse::<f64>().unwrap_or(0.0)
                } else if let Some(i) = v.as_i64() {
                    i as f64
                } else {
                    0.0
                }
            }
            None => 0.0,
        };

        let end = match item.get("end") {
            Some(v) => {
                if let Some(f) = v.as_f64() {
                    f
                } else if let Some(s) = v.as_str() {
                    s.parse::<f64>().unwrap_or(0.0)
                } else if let Some(i) = v.as_i64() {
                    i as f64
                } else {
                    0.0
                }
            }
            None => 0.0,
        };

        let mut score = match item.get("score") {
            Some(v) => {
                if let Some(f) = v.as_f64() {
                    f
                } else if let Some(s) = v.as_str() {
                    s.parse::<f64>().unwrap_or(0.8)
                } else if let Some(i) = v.as_i64() {
                    i as f64
                } else {
                    0.8
                }
            }
            None => 0.8,
        };

        if score > 1.0 && score <= 10.0 {
            score /= 10.0;
        } else if score > 10.0 && score <= 100.0 {
            score /= 100.0;
        } else if score > 100.0 {
            score = 1.0;
        } else if score < 0.0 {
            score = 0.0;
        }

        let hook = item
            .get("hook")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let rationale = item
            .get("rationale")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        drafts.push(CandidateDraft {
            start,
            end,
            score,
            hook,
            rationale,
        });
    }

    let mut candidates = drafts
        .clone()
        .into_iter()
        .filter(|candidate| {
            (candidate.end - candidate.start) >= min_duration && !candidate.hook.trim().is_empty()
        })
        .collect::<Vec<_>>();

    if candidates.is_empty() {
        candidates = drafts
            .into_iter()
            .filter(|candidate| {
                (candidate.end - candidate.start) >= 5.0 && !candidate.hook.trim().is_empty()
            })
            .collect::<Vec<_>>();
    }

    candidates.sort_by(|a, b| b.score.total_cmp(&a.score));
    candidates.truncate(clamp_max_clips(max_clips));
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_model_prefers_the_settings_value_then_the_default() {
        const UNSET: &str = "AUTOSHORTS_TEST_MODEL_NEVER_SET";
        assert_eq!(pick_model(Some("  deepseek-v4-pro "), UNSET, "fallback"), "deepseek-v4-pro");
        assert_eq!(pick_model(Some("   "), UNSET, "fallback"), "fallback");
        assert_eq!(pick_model(None, UNSET, "fallback"), "fallback");
    }

    #[test]
    fn claude_request_omits_deprecated_temperature() {
        let body = build_claude_request_body("claude-sonnet-5-5", "hello".to_string(), 16384);
        assert_eq!(body.get("model").and_then(|v| v.as_str()), Some("claude-sonnet-5-5"));
        assert!(body.get("temperature").is_none());
        assert_eq!(body.get("max_tokens").and_then(|v| v.as_u64()), Some(16384));
    }

    #[test]
    fn resolve_max_tokens_scales_with_duration_and_respects_override() {
        assert_eq!(resolve_max_tokens(600.0, 10, None), 8192);
        assert_eq!(resolve_max_tokens(2400.0, 10, None), 12288);
        assert_eq!(resolve_max_tokens(4800.0, 20, None), 16384);
        assert_eq!(resolve_max_tokens(8000.0, 30, None), 24576);
        assert_eq!(resolve_max_tokens(600.0, 10, Some(32768)), 32768);
        assert_eq!(resolve_max_tokens(600.0, 10, Some(0)), 8192);
    }

    #[test]
    fn parse_candidate_json_supports_more_than_ten_clips() {
        let items: Vec<String> = (0..18)
            .map(|i| {
                let start = (i * 60) as f64;
                let end = start + 45.0;
                format!(
                    "{{\"start\":{start},\"end\":{end},\"score\":0.9,\"hook\":\"Hook {i}\",\"rationale\":\"Great moment\"}}"
                )
            })
            .collect();
        let raw = format!("{{\"candidates\":[{}]}}", items.join(","));
        let parsed = parse_candidate_json(&raw, 30.0, 15).expect("parse 15 clips");
        assert_eq!(parsed.len(), 15);
    }
}
