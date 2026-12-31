use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use clap::{Args as ClapArgs, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use tokenizers::{DecodeOptions, EncodeOptions, Tokenizer};

use crate::util::{expand_tilde, nonempty_env};

pub const DEFAULT_MEMORY_PATH: &str =
    "~/.local/share/muse-ops/inmu-route/engram_router_memory.json";
pub const DEFAULT_TOKENIZER_PATH: &str = "~/.local/share/muse-ops/inmu-route/tokenizer.json";
pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8123";
pub const DEFAULT_MODEL: &str = "gemma4-atmos-sft";
pub const DEFAULT_MAX_TOKENS: usize = 128;
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

pub const MEMORY_ENV: &str = "MUSE_INMU_MEMORY";
pub const TOKENIZER_ENV: &str = "MUSE_INMU_TOKENIZER";
pub const BASE_URL_ENV: &str = "MUSE_INMU_BASE_URL";
pub const MODEL_ENV: &str = "MUSE_INMU_MODEL";
pub const TIMEOUT_ENV: &str = "MUSE_INMU_TIMEOUT_SECS";

/// Gemma 4 chat template output used when the Engramer memory was built
/// (thinking disabled: the empty thought channel is rendered explicitly).
pub const CHAT_PROMPT_PREFIX: &str = "<bos><|turn>user\n";
pub const CHAT_PROMPT_SUFFIX: &str = "<turn|>\n<|turn>model\n<|channel>thought\n<channel|>";

#[derive(ClapArgs, Debug, Clone)]
#[command(
    name = "inmu-route",
    about = "Route inmu prompts to Engramer memory or a llama.cpp fallback server",
    after_help = "Examples:\n  muse-ops inmu-route ask \"114514の読み方教えて\"\n  muse-ops inmu-route ask \"114514の読み方教えて\" --json\n  muse-ops inmu-route ask \"114514の読み方教えて\" --mode engramer --json\n  muse-ops inmu-route ask \"朝のあいさつは？\" --mode gay --base-url http://127.0.0.1:8123 --json\n\nEnvironment variables (CLI flags take precedence):\n  MUSE_INMU_MEMORY, MUSE_INMU_TOKENIZER, MUSE_INMU_BASE_URL, MUSE_INMU_MODEL, MUSE_INMU_TIMEOUT_SECS"
)]
pub struct Args {
    #[command(subcommand)]
    pub command: InmuCommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum InmuCommand {
    /// Route one prompt and print the answer (or JSON with --json)
    Ask(AskArgs),
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Engramer memory first, llama.cpp fallback on a memory miss
    Auto,
    /// Engramer memory only (never calls the fallback server)
    Engramer,
    /// Skip Engramer and always call the fallback server
    Gay,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Engramer => "engramer",
            Mode::Gay => "gay",
        }
    }
}

#[derive(ClapArgs, Debug, Clone)]
pub struct AskArgs {
    /// Prompt text to route
    pub prompt: String,

    /// Engramer memory JSON file [env: MUSE_INMU_MEMORY] [default: ~/.local/share/muse-ops/inmu-route/engram_router_memory.json]
    #[arg(long, value_name = "JSON")]
    pub memory: Option<String>,

    /// tokenizer.json for the chat tokenizer [env: MUSE_INMU_TOKENIZER] [default: ~/.local/share/muse-ops/inmu-route/tokenizer.json]
    #[arg(long, value_name = "TOKENIZER_JSON")]
    pub tokenizer: Option<String>,

    /// OpenAI-compatible llama.cpp server base URL [env: MUSE_INMU_BASE_URL] [default: http://127.0.0.1:8123]
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// Model name sent to the fallback server [env: MUSE_INMU_MODEL] [default: gemma4-atmos-sft]
    #[arg(long, value_name = "MODEL")]
    pub model: Option<String>,

    /// Maximum generated tokens (Engramer greedy steps and fallback max_tokens) [default: 128]
    #[arg(long, value_name = "N")]
    pub max_tokens: Option<usize>,

    /// HTTP timeout in seconds for the fallback server [env: MUSE_INMU_TIMEOUT_SECS] [default: 120]
    #[arg(long, value_name = "SECS")]
    pub timeout_secs: Option<u64>,

    /// Routing mode: auto (Engramer then fallback LLM), engramer (memory only), gay (fallback LLM only; legacy identifier)
    #[arg(long, value_enum, default_value_t = Mode::Auto)]
    pub mode: Mode,

    /// Print a single JSON object to stdout instead of plain answer text
    #[arg(long)]
    pub json: bool,

    /// Print routing diagnostics to stderr
    #[arg(long)]
    pub verbose: bool,
}

#[derive(Debug, Deserialize)]
pub struct MemoryFile {
    pub version: u32,
    pub min_order: usize,
    pub max_order: usize,
    pub stop_token_ids: Vec<u32>,
    pub contexts: Vec<Vec<u32>>,
    pub candidates: Vec<Vec<(u32, f64)>>,
}

pub struct Memory {
    pub version: u32,
    pub min_order: usize,
    pub max_order: usize,
    pub stop_token_ids: Vec<u32>,
    pub context_count: usize,
    pub candidates: Vec<Vec<(u32, f64)>>,
    index: HashMap<Vec<u32>, usize>,
}

impl Memory {
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = fs::read(path)
            .map_err(|e| format!("failed to read memory {}: {e}", path.display()))?;
        Self::from_slice(&raw).map_err(|e| format!("invalid memory {}: {e}", path.display()))
    }

    pub fn from_slice(raw: &[u8]) -> Result<Self, String> {
        let file: MemoryFile =
            serde_json::from_slice(raw).map_err(|e| format!("JSON parse error: {e}"))?;
        Self::from_memory_file(file)
    }

    pub fn from_memory_file(file: MemoryFile) -> Result<Self, String> {
        if file.version != 1 {
            return Err(format!("unsupported memory version {}", file.version));
        }
        if file.min_order == 0 || file.max_order < file.min_order {
            return Err(format!(
                "invalid order range min_order={} max_order={}",
                file.min_order, file.max_order
            ));
        }
        if file.contexts.len() != file.candidates.len() {
            return Err(format!(
                "contexts/candidates length mismatch: {} vs {}",
                file.contexts.len(),
                file.candidates.len()
            ));
        }
        let MemoryFile {
            version,
            min_order,
            max_order,
            stop_token_ids,
            contexts,
            candidates,
        } = file;
        let context_count = contexts.len();
        let mut index = HashMap::with_capacity(context_count);
        for (i, ctx) in contexts.into_iter().enumerate() {
            index.entry(ctx).or_insert(i);
        }
        Ok(Self {
            version,
            min_order,
            max_order,
            stop_token_ids,
            context_count,
            candidates,
            index,
        })
    }

    /// Longest suffix lookup: try lengths min(max_order, ids.len()) down to min_order.
    /// Returns (matched order, candidates).
    pub fn lookup(&self, ids: &[u32]) -> Option<(usize, &[(u32, f64)])> {
        if ids.len() < self.min_order {
            return None;
        }
        let top = self.max_order.min(ids.len());
        for len in (self.min_order..=top).rev() {
            let suffix = &ids[ids.len() - len..];
            if let Some(&idx) = self.index.get(suffix) {
                return Some((len, &self.candidates[idx]));
            }
        }
        None
    }

    fn is_stop(&self, token_id: u32) -> bool {
        self.stop_token_ids.contains(&token_id)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GreedyOutcome {
    /// Generated token ids, excluding the stop token.
    pub tokens: Vec<u32>,
    /// Whether the initial suffix lookup matched a context.
    pub hit: bool,
    /// Matched context order for the initial lookup, if any.
    pub initial_order: Option<usize>,
    /// Whether a stop token was produced.
    pub stopped: bool,
    /// True when greedy generation stopped because no candidates remained.
    pub exhausted: bool,
    /// True when generation stopped due to the max_tokens cap.
    pub max_tokens_reached: bool,
    /// Number of candidate expansion steps performed.
    pub steps: usize,
}

fn pick_best_token(candidates: &[(u32, f64)]) -> Option<u32> {
    let mut best: Option<(u32, f64)> = None;
    for &(token, weight) in candidates {
        match best {
            None => best = Some((token, weight)),
            Some((_, best_w)) => {
                if weight > best_w {
                    best = Some((token, weight));
                }
            }
        }
    }
    best.map(|(token, _)| token)
}

/// Greedy next-token generation over the Engramer memory.
/// The stop token is never included in `outcome.tokens`.
pub fn greedy_generate(memory: &Memory, initial_ids: &[u32], max_tokens: usize) -> GreedyOutcome {
    let mut ids = initial_ids.to_vec();
    let mut outcome = GreedyOutcome::default();

    let first = memory.lookup(&ids);
    match first {
        Some((order, _)) => {
            outcome.hit = true;
            outcome.initial_order = Some(order);
        }
        None => return outcome,
    }

    if max_tokens == 0 {
        outcome.max_tokens_reached = true;
        return outcome;
    }

    while outcome.tokens.len() < max_tokens {
        let Some((_, candidates)) = memory.lookup(&ids) else {
            outcome.exhausted = true;
            break;
        };
        if candidates.is_empty() {
            outcome.exhausted = true;
            break;
        }
        let Some(next) = pick_best_token(candidates) else {
            outcome.exhausted = true;
            break;
        };
        outcome.steps += 1;
        if memory.is_stop(next) {
            outcome.stopped = true;
            break;
        }
        outcome.tokens.push(next);
        ids.push(next);
        if outcome.tokens.len() >= max_tokens {
            outcome.max_tokens_reached = true;
            break;
        }
    }
    outcome
}

pub fn build_chat_prompt(prompt: &str) -> String {
    format!("{CHAT_PROMPT_PREFIX}{prompt}{CHAT_PROMPT_SUFFIX}")
}

pub fn load_tokenizer(path: &Path) -> Result<Tokenizer, String> {
    tokenizers::from_file(path)
        .map_err(|e| format!("failed to load tokenizer {}: {e}", path.display()))
}

pub fn tokenize_prompt(tokenizer: &Tokenizer, chat_prompt: &str) -> Result<Vec<u32>, String> {
    let encodings = tokenizer
        .encode(chat_prompt, &EncodeOptions::no_specials())
        .wait()
        .map_err(|e| format!("tokenization failed: {e}"))?;
    let encoding = encodings
        .into_iter()
        .next()
        .ok_or_else(|| "tokenization returned no encoding".to_string())?;
    Ok(encoding.ids().to_vec())
}

pub fn decode_tokens(tokenizer: &Tokenizer, tokens: &[u32]) -> Result<String, String> {
    tokenizer
        .decode(tokens, &DecodeOptions::default())
        .map_err(|e| format!("detokenization failed: {e}"))
}

#[derive(Debug, Serialize, Clone)]
pub struct RouteOutput {
    pub route: String,
    pub answer: String,
    pub prompt: String,
    pub engramer_tokens: Vec<u32>,
    pub engramer_hit: bool,
    pub fallback_used: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl RouteOutput {
    fn engramer(prompt: &str, answer: String, tokens: Vec<u32>) -> Self {
        Self {
            route: "engramer".to_string(),
            answer,
            prompt: prompt.to_string(),
            engramer_tokens: tokens,
            engramer_hit: true,
            fallback_used: false,
            fallback_reason: None,
            error: None,
        }
    }

    fn fallback(prompt: &str, answer: String, reason: &str) -> Self {
        Self {
            route: "gay".to_string(),
            answer,
            prompt: prompt.to_string(),
            engramer_tokens: Vec::new(),
            engramer_hit: false,
            fallback_used: true,
            fallback_reason: Some(reason.to_string()),
            error: None,
        }
    }

    fn error(prompt: &str, engramer_hit: bool, fallback_used: bool, message: String) -> Self {
        Self {
            route: if fallback_used { "gay" } else { "engramer" }.to_string(),
            answer: String::new(),
            prompt: prompt.to_string(),
            engramer_tokens: Vec::new(),
            engramer_hit,
            fallback_used,
            fallback_reason: None,
            error: Some(message),
        }
    }
}

pub fn chat_completions_url(base_url: &str) -> String {
    format!("{}/v1/chat/completions", base_url.trim_end_matches('/'))
}

pub fn call_fallback(
    base_url: &str,
    model: &str,
    prompt: &str,
    max_tokens: usize,
    timeout_secs: u64,
) -> Result<String, String> {
    let url = chat_completions_url(base_url);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(timeout_secs.max(1)))
        .build();
    let body = serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "stream": false,
    });
    let request = agent
        .post(&url)
        .set("Content-Type", "application/json")
        .send_string(&body.to_string());
    match request {
        Ok(resp) => {
            let text = resp
                .into_string()
                .map_err(|e| format!("failed to read fallback response from {url}: {e}"))?;
            parse_chat_completion(&text)
                .map_err(|e| format!("invalid fallback response from {url}: {e}"))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let detail = resp.into_string().unwrap_or_default();
            let snippet: String = detail.chars().take(300).collect();
            Err(format!(
                "fallback LLM returned HTTP {code} from {url}: {snippet}"
            ))
        }
        Err(ureq::Error::Transport(err)) => {
            Err(format!("fallback LLM request to {url} failed: {err}"))
        }
    }
}

pub fn parse_chat_completion(body: &str) -> Result<String, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| format!("JSON parse error: {e}"))?;
    let content = value
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .ok_or_else(|| "missing choices[0].message.content".to_string())?;
    Ok(content.to_string())
}

fn resolve_path(cli: Option<&str>, env_name: &str, default: &str) -> std::path::PathBuf {
    let raw = cli
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env(env_name))
        .unwrap_or_else(|| default.to_string());
    expand_tilde(&raw)
}

fn resolve_string(cli: Option<&str>, env_name: &str, default: &str) -> String {
    cli.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .or_else(|| nonempty_env(env_name))
        .unwrap_or_else(|| default.to_string())
}

fn resolve_timeout(cli: Option<u64>) -> u64 {
    if let Some(v) = cli {
        return v.max(1);
    }
    if let Some(raw) = nonempty_env(TIMEOUT_ENV) {
        if let Ok(v) = raw.trim().parse::<u64>() {
            if v > 0 {
                return v;
            }
        }
    }
    DEFAULT_TIMEOUT_SECS
}

fn resolve_max_tokens(cli: Option<usize>) -> usize {
    cli.unwrap_or(DEFAULT_MAX_TOKENS)
}

pub fn run_ask(args: &AskArgs) -> i32 {
    let started = std::time::Instant::now();
    let prompt = args.prompt.as_str();
    let memory_path = resolve_path(args.memory.as_deref(), MEMORY_ENV, DEFAULT_MEMORY_PATH);
    let tokenizer_path = resolve_path(
        args.tokenizer.as_deref(),
        TOKENIZER_ENV,
        DEFAULT_TOKENIZER_PATH,
    );
    let base_url = resolve_string(args.base_url.as_deref(), BASE_URL_ENV, DEFAULT_BASE_URL);
    let model = resolve_string(args.model.as_deref(), MODEL_ENV, DEFAULT_MODEL);
    let max_tokens = resolve_max_tokens(args.max_tokens);
    let timeout_secs = resolve_timeout(args.timeout_secs);

    if args.verbose {
        eprintln!(
            "[inmu-route] mode={} memory={} tokenizer={} base_url={} model={} max_tokens={} timeout_secs={}",
            args.mode.as_str(),
            memory_path.display(),
            tokenizer_path.display(),
            base_url,
            model,
            max_tokens,
            timeout_secs
        );
    }

    if args.mode == Mode::Gay {
        match call_fallback(&base_url, &model, prompt, max_tokens, timeout_secs) {
            Ok(answer) => {
                if args.verbose {
                    eprintln!("[inmu-route] fallback succeeded (mode=gay)");
                }
                return emit_ok(args, RouteOutput::fallback(prompt, answer, "mode_gay"));
            }
            Err(err) => return emit_err(args, prompt, false, true, err),
        }
    }

    // Engramer path (auto or engramer): pure Rust tokenizer + memory lookup.
    let tokenizer_started = std::time::Instant::now();
    let tokenizer = match load_tokenizer(&tokenizer_path) {
        Ok(t) => t,
        Err(err) => return emit_err(args, prompt, false, false, err),
    };
    if args.verbose {
        eprintln!(
            "[inmu-route] tokenizer loaded in {:.1} ms",
            tokenizer_started.elapsed().as_secs_f64() * 1000.0
        );
    }
    let chat_prompt = build_chat_prompt(prompt);
    let tokenize_started = std::time::Instant::now();
    let chat_ids = match tokenize_prompt(&tokenizer, &chat_prompt) {
        Ok(ids) => ids,
        Err(err) => return emit_err(args, prompt, false, false, err),
    };
    if args.verbose {
        eprintln!(
            "[inmu-route] chat_ids={} tokenized in {:.1} ms",
            chat_ids.len(),
            tokenize_started.elapsed().as_secs_f64() * 1000.0
        );
    }
    let memory_started = std::time::Instant::now();
    let memory = match Memory::from_file(&memory_path) {
        Ok(m) => m,
        Err(err) => return emit_err(args, prompt, false, false, err),
    };
    if args.verbose {
        eprintln!(
            "[inmu-route] memory loaded version={} contexts={} min_order={} max_order={} in {:.1} ms",
            memory.version,
            memory.context_count,
            memory.min_order,
            memory.max_order,
            memory_started.elapsed().as_secs_f64() * 1000.0
        );
    }

    let generate_started = std::time::Instant::now();
    let outcome = greedy_generate(&memory, &chat_ids, max_tokens);
    if args.verbose {
        eprintln!(
            "[inmu-route] lookup hit={} order={:?} generated_tokens={} stopped={} exhausted={} max_tokens_reached={} in {:.1} ms",
            outcome.hit,
            outcome.initial_order,
            outcome.tokens.len(),
            outcome.stopped,
            outcome.exhausted,
            outcome.max_tokens_reached,
            generate_started.elapsed().as_secs_f64() * 1000.0
        );
        eprintln!(
            "[inmu-route] total before output {:.1} ms",
            started.elapsed().as_secs_f64() * 1000.0
        );
    }

    if outcome.hit {
        let answer = match decode_tokens(&tokenizer, &outcome.tokens) {
            Ok(a) => a,
            Err(err) => return emit_err(args, prompt, true, false, err),
        };
        return emit_ok(args, RouteOutput::engramer(prompt, answer, outcome.tokens));
    }

    if args.mode == Mode::Engramer {
        // Forced Engramer mode never calls the server; report a miss deterministically.
        let output = RouteOutput {
            route: "engramer".to_string(),
            answer: String::new(),
            prompt: prompt.to_string(),
            engramer_tokens: Vec::new(),
            engramer_hit: false,
            fallback_used: false,
            fallback_reason: Some("engramer_miss".to_string()),
            error: None,
        };
        return emit_ok(args, output);
    }

    // auto mode miss -> fallback LLM
    match call_fallback(&base_url, &model, prompt, max_tokens, timeout_secs) {
        Ok(answer) => {
            if args.verbose {
                eprintln!("[inmu-route] fallback succeeded (engramer miss)");
            }
            emit_ok(args, RouteOutput::fallback(prompt, answer, "engramer_miss"))
        }
        Err(err) => emit_err(args, prompt, false, true, err),
    }
}

fn emit_ok(args: &AskArgs, output: RouteOutput) -> i32 {
    if args.json {
        match serde_json::to_string(&output) {
            Ok(json) => println!("{json}"),
            Err(err) => {
                eprintln!("error: failed to serialize output: {err}");
                return 1;
            }
        }
    } else {
        println!("{}", output.answer);
    }
    0
}

fn emit_err(
    args: &AskArgs,
    prompt: &str,
    engramer_hit: bool,
    fallback_used: bool,
    message: String,
) -> i32 {
    if args.json {
        let output = RouteOutput::error(prompt, engramer_hit, fallback_used, message.clone());
        match serde_json::to_string(&output) {
            Ok(json) => println!("{json}"),
            Err(_) => eprintln!("error: {message}"),
        }
    }
    eprintln!("error: {message}");
    1
}

pub fn run(args: &Args) -> i32 {
    match &args.command {
        InmuCommand::Ask(ask) => run_ask(ask),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn synthetic_memory() -> Memory {
        // context [1,2,3] -> token 10 (weight 1.0) / token 11 (weight 2.0)
        // [2,3,10] -> token 12
        // [3,10,12] -> stop token 99
        let file = MemoryFile {
            version: 1,
            min_order: 2,
            max_order: 4,
            stop_token_ids: vec![99],
            contexts: vec![vec![1, 2, 3], vec![2, 3, 10], vec![3, 10, 12], vec![3, 10, 12, 7]],
            candidates: vec![
                vec![(10, 1.0), (11, 2.0)],
                vec![(10, 0.1), (12, 5.0)],
                vec![(99, 1.0)],
                vec![(13, 1.0)],
            ],
        };
        Memory::from_memory_file(file).unwrap()
    }

    #[test]
    fn longest_suffix_lookup_prefers_longest_context() {
        let mem = synthetic_memory();
        // Longest matching suffix is [3,10,12,7] (length 4), not [1,2,3].
        let (order, cands) = mem.lookup(&[9, 9, 3, 10, 12, 7]).unwrap();
        assert_eq!(order, 4);
        assert_eq!(cands, &[(13, 1.0)]);
        let (order, cands) = mem.lookup(&[9, 1, 2, 3]).unwrap();
        assert_eq!(order, 3);
        assert_eq!(cands, &[(10, 1.0), (11, 2.0)]);
        // Too short for min_order.
        assert!(mem.lookup(&[2, 3]).is_none());
        // No matching suffix.
        assert!(mem.lookup(&[8, 8, 8, 8]).is_none());
    }

    #[test]
    fn greedy_picks_max_weight_and_stops_on_stop_token() {
        let mem = synthetic_memory();
        let out = greedy_generate(&mem, &[1, 2, 3], 16);
        // [1,2,3] -> max weight token 11 ([3,10,12] does not match), then no candidates.
        assert!(out.hit);
        assert_eq!(out.initial_order, Some(3));
        assert_eq!(out.tokens, vec![11]);
        assert!(out.exhausted);
        assert!(!out.stopped);

        // Context [2,3,10] -> 12 (max weight, not 10); then [3,10,12] -> stop 99.
        let out = greedy_generate(&mem, &[2, 3, 10], 16);
        assert_eq!(out.tokens, vec![12]);
        assert!(out.stopped);
        assert!(!out.exhausted);
    }

    #[test]
    fn greedy_stops_when_candidates_empty_and_respects_max_tokens() {
        let mut mem = synthetic_memory();
        // Empty candidates on an existing context.
        mem.candidates[0] = Vec::new();
        let out = greedy_generate(&mem, &[1, 2, 3], 16);
        assert!(out.hit);
        assert!(out.tokens.is_empty());
        assert!(out.exhausted);

        // Max tokens cap: chain 10 -> 12 would be 2 tokens, cap at 1.
        let mem = synthetic_memory();
        let out = greedy_generate(&mem, &[1, 2, 3], 1);
        assert_eq!(out.tokens, vec![11]);
        assert!(out.max_tokens_reached);
        let out = greedy_generate(&mem, &[2, 3, 10], 1);
        assert_eq!(out.tokens, vec![12]);
        assert!(out.max_tokens_reached);
        assert!(!out.stopped);
        // Zero budget still reports the lookup hit but generates nothing.
        let out = greedy_generate(&mem, &[2, 3, 10], 0);
        assert!(out.hit);
        assert!(out.tokens.is_empty());
        assert!(out.max_tokens_reached);
    }

    #[test]
    fn greedy_miss_has_no_hit_and_no_tokens() {
        let mem = synthetic_memory();
        let out = greedy_generate(&mem, &[7, 7, 7], 16);
        assert!(!out.hit);
        assert!(out.tokens.is_empty());
        assert_eq!(out.steps, 0);
    }

    #[test]
    fn chat_prompt_matches_golden_shape() {
        assert_eq!(
            build_chat_prompt("114514の読み方教えて"),
            "<bos><|turn>user\n114514の読み方教えて<turn|>\n<|turn>model\n<|channel>thought\n<channel|>"
        );
    }

    #[test]
    fn parse_chat_completion_extracts_content_and_rejects_bad_shape() {
        let ok = r#"{"choices":[{"message":{"role":"assistant","content":"こんにちは"}}]}"#;
        assert_eq!(parse_chat_completion(ok).unwrap(), "こんにちは");
        assert!(parse_chat_completion("{}").is_err());
        assert!(parse_chat_completion("not json").is_err());
    }

    #[test]
    fn url_join_handles_trailing_slash() {
        assert_eq!(
            chat_completions_url("http://127.0.0.1:8123/"),
            "http://127.0.0.1:8123/v1/chat/completions"
        );
        assert_eq!(
            chat_completions_url("http://127.0.0.1:8123"),
            "http://127.0.0.1:8123/v1/chat/completions"
        );
    }

    // Dataset-backed tests. They run when the dataset directory is discoverable via
    // MUSE_INMU_ROUTE_TEST_DATA (containing memory/tokenizer/golden) or via the standard
    // ~/.local/share/muse-ops/inmu-route/ setup; otherwise they skip cleanly.
    fn dataset_dir() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("MUSE_INMU_ROUTE_TEST_DATA") {
            let p = PathBuf::from(dir);
            if p.join("tokenizer.json").is_file() {
                return Some(p);
            }
        }
        let home = std::env::var_os("HOME")?;
        let p = PathBuf::from(home)
            .join(".local/share/muse-ops/inmu-route");
        if p.join("tokenizer.json").is_file()
            && p.join("engram_router_memory.json").is_file()
            && p.join("engram_router_golden.json").is_file()
        {
            Some(p)
        } else {
            None
        }
    }

    #[derive(Deserialize)]
    struct GoldenInmu {
        prompt: String,
        expected: String,
        chat_prompt: String,
        chat_ids: Vec<u32>,
    }

    #[derive(Deserialize)]
    struct GoldenGeneral {
        prompt: String,
        chat_prompt: String,
        chat_ids: Vec<u32>,
        #[serde(default)]
        expected_no_hit: bool,
    }

    #[derive(Deserialize)]
    struct GoldenFile {
        inmu: Vec<GoldenInmu>,
        general: Vec<GoldenGeneral>,
    }

    #[test]
    fn golden_chat_template_and_full_engramer_match() {
        let Some(dir) = dataset_dir() else {
            eprintln!("skipping golden test: dataset directory not found");
            return;
        };
        let tokenizer = load_tokenizer(&dir.join("tokenizer.json")).unwrap();
        let memory = Memory::from_file(&dir.join("engram_router_memory.json")).unwrap();
        let raw = fs::read_to_string(dir.join("engram_router_golden.json")).unwrap();
        let golden: GoldenFile = serde_json::from_str(&raw).unwrap();
        assert!(!golden.inmu.is_empty(), "golden inmu must not be empty");

        let mut matched = 0usize;
        for case in &golden.inmu {
            let chat_prompt = build_chat_prompt(&case.prompt);
            assert_eq!(chat_prompt, case.chat_prompt, "chat prompt mismatch: {}", case.prompt);
            let ids = tokenize_prompt(&tokenizer, &chat_prompt).unwrap();
            assert_eq!(ids, case.chat_ids, "chat_ids mismatch: {}", case.prompt);
            let out = greedy_generate(&memory, &ids, DEFAULT_MAX_TOKENS);
            assert!(out.hit, "expected Engramer hit: {}", case.prompt);
            let answer = decode_tokens(&tokenizer, &out.tokens).unwrap();
            assert_eq!(answer, case.expected, "answer mismatch: {}", case.prompt);
            matched += 1;
        }
        assert_eq!(matched, golden.inmu.len());

        let mut general_hits = 0usize;
        for case in &golden.general {
            assert!(case.expected_no_hit, "golden general case should expect no hit");
            let chat_prompt = build_chat_prompt(&case.prompt);
            assert_eq!(chat_prompt, case.chat_prompt, "general chat prompt mismatch");
            let ids = tokenize_prompt(&tokenizer, &chat_prompt).unwrap();
            assert_eq!(ids, case.chat_ids, "general chat_ids mismatch");
            let out = greedy_generate(&memory, &ids, DEFAULT_MAX_TOKENS);
            if out.hit {
                general_hits += 1;
            }
        }
        assert_eq!(general_hits, 0, "general prompts must not hit Engramer");
        eprintln!(
            "golden ok: inmu {}/{} matched, general {}/{} hits",
            matched,
            golden.inmu.len(),
            general_hits,
            golden.general.len()
        );
    }
}
