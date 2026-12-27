//! Optional offline 1.5B–2B local LLM sidecar (`llama-server`, M4B).
//!
//! Zero external network access, zero extra Cargo crates: manages a loopback-only
//! (`127.0.0.1:<ephemeral>`) `llama-server` subprocess pointed at a user-chosen
//! `.gguf` file on local disk or an intranet share (e.g. `ufakzeka-2` 1.51B or
//! `Qwen3-1.7B` Q4_K_M). When unconfigured, no subprocess is ever spawned and
//! zero extra RAM is used.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

/// Hard-coded loopback host — local LLM requests NEVER leave the workstation.
const LOOPBACK_HOST: &str = "127.0.0.1";
/// Maximum total context characters sent to a 1.5B–2B model per call.
const MAX_PROMPT_CHARS: usize = 7_500;
/// Cold-start wait budget for `llama-server` to load a 1–2 GB GGUF on CPU.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(45);
/// Per-completion read timeout on CPU-only corporate PCs.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfig {
    /// Path to `llama-server.exe` (or `llama-server` on Linux/macOS).
    pub server_path: Option<String>,
    /// Path to a local or intranet `.gguf` model file.
    pub model_path: Option<String>,
}

impl LlmConfig {
    pub fn is_configured(&self) -> bool {
        self.server_path.as_deref().is_some_and(|s| !s.trim().is_empty())
            && self.model_path.as_deref().is_some_and(|s| !s.trim().is_empty())
    }

    pub fn model_name(&self) -> Option<String> {
        self.model_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .and_then(|p| Path::new(p).file_name())
            .map(|n| n.to_string_lossy().into_owned())
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmStatus {
    pub configured: bool,
    pub ready: bool,
    pub running: bool,
    pub server_path: Option<String>,
    pub model_path: Option<String>,
    pub model_name: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmSourceChunk {
    pub path: String,
    pub file_name: String,
    pub page: usize,
    pub text: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmCitation {
    pub path: String,
    pub file_name: String,
    pub page: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmAnswer {
    pub text: String,
    pub citations: Vec<LlmCitation>,
    pub model: String,
    pub took_ms: u64,
    pub not_found: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryTranslation {
    pub query: String,
    pub raw: String,
    pub model: String,
    pub took_ms: u64,
}

struct RunningServer {
    child: Child,
    port: u16,
    server_path: PathBuf,
    model_path: PathBuf,
}

impl Drop for RunningServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Thread-safe manager for the optional loopback `llama-server` subprocess.
pub struct LlmManager {
    state: parking_lot::Mutex<ManagerState>,
}

struct ManagerState {
    config: LlmConfig,
    running: Option<RunningServer>,
    /// Test-only override pointing directly at an already-running loopback mock port.
    override_port: Option<u16>,
}

impl LlmManager {
    pub fn new(config: LlmConfig) -> Self {
        Self {
            state: parking_lot::Mutex::new(ManagerState {
                config,
                running: None,
                override_port: None,
            }),
        }
    }

    #[cfg(test)]
    pub fn with_mock_loopback(port: u16, model_name: &str) -> Self {
        Self {
            state: parking_lot::Mutex::new(ManagerState {
                config: LlmConfig {
                    server_path: Some("mock-llama-server".into()),
                    model_path: Some(model_name.into()),
                },
                running: None,
                override_port: Some(port),
            }),
        }
    }

    pub fn config(&self) -> LlmConfig {
        self.state.lock().config.clone()
    }

    pub fn configure(&self, config: LlmConfig) -> LlmStatus {
        let mut state = self.state.lock();
        if state.config != config {
            state.running = None;
            state.config = config;
        }
        drop(state);
        self.status()
    }

    pub fn stop(&self) {
        self.state.lock().running = None;
    }

    pub fn status(&self) -> LlmStatus {
        let mut state = self.state.lock();
        // Clean up exited process if it died on its own.
        if let Some(running) = state.running.as_mut() {
            if running.child.try_wait().ok().flatten().is_some() {
                state.running = None;
            }
        }
        let cfg = state.config.clone();
        let model_name = cfg.model_name();
        if let Some(port) = state.override_port {
            return LlmStatus {
                configured: true,
                ready: true,
                running: true,
                server_path: cfg.server_path,
                model_path: cfg.model_path,
                model_name,
                detail: format!("Loopback test server on 127.0.0.1:{port}"),
            };
        }
        if !cfg.is_configured() {
            return LlmStatus {
                configured: false,
                ready: false,
                running: false,
                server_path: cfg.server_path,
                model_path: cfg.model_path,
                model_name,
                detail: "Local AI model is not configured".into(),
            };
        }
        let server_ok = cfg.server_path.as_deref().is_some_and(|p| Path::new(p).is_file());
        let model_ok = cfg.model_path.as_deref().is_some_and(|p| Path::new(p).is_file());
        let running = state.running.is_some();
        let detail = if !server_ok {
            format!("llama-server binary not found: {}", cfg.server_path.as_deref().unwrap_or(""))
        } else if !model_ok {
            format!("GGUF model file not found: {}", cfg.model_path.as_deref().unwrap_or(""))
        } else if running {
            format!("Running ({})", model_name.as_deref().unwrap_or("GGUF"))
        } else {
            format!("Ready on demand ({})", model_name.as_deref().unwrap_or("GGUF"))
        };
        LlmStatus {
            configured: true,
            ready: server_ok && model_ok,
            running,
            server_path: cfg.server_path,
            model_path: cfg.model_path,
            model_name,
            detail,
        }
    }

    /// Ensures the loopback `llama-server` is running and returns `(port, model_name)`.
    fn ensure_running(&self) -> Result<(u16, String)> {
        let mut state = self.state.lock();
        let model_name = state.config.model_name().unwrap_or_else(|| "local-gguf".into());
        if let Some(port) = state.override_port {
            return Ok((port, model_name));
        }
        let server_path = PathBuf::from(
            state
                .config
                .server_path
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| anyhow!("llama-server path is not configured"))?,
        );
        let model_path = PathBuf::from(
            state
                .config
                .model_path
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| anyhow!("GGUF model path is not configured"))?,
        );
        if !server_path.is_file() {
            bail!("llama-server binary not found: {}", server_path.display());
        }
        if !model_path.is_file() {
            bail!("GGUF model file not found: {}", model_path.display());
        }

        if let Some(running) = state.running.as_mut() {
            if running.server_path == server_path
                && running.model_path == model_path
                && running.child.try_wait()?.is_none()
                && loopback_health(running.port)
            {
                return Ok((running.port, model_name));
            }
            state.running = None;
        }

        let port = pick_ephemeral_port()?;
        let logical = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let threads = (logical / 2).clamp(1, 8);
        let gpu_layers = std::env::var("ARSIV_LLM_GPU_LAYERS")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "0".into());
        let mut cmd = Command::new(&server_path);
        cmd.arg("--host")
            .arg(LOOPBACK_HOST)
            .arg("--port")
            .arg(port.to_string())
            .arg("--model")
            .arg(&model_path)
            .arg("--ctx-size")
            .arg("4096")
            .arg("--threads")
            .arg(threads.to_string())
            .arg("--n-gpu-layers")
            .arg(gpu_layers)
            .arg("--no-webui")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
            cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {}", server_path.display()))?;

        let deadline = Instant::now() + STARTUP_TIMEOUT;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                bail!("llama-server exited early with status {status}");
            }
            if loopback_health(port) {
                state.running = Some(RunningServer { child, port, server_path, model_path });
                return Ok((port, model_name));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = child.kill();
        let _ = child.wait();
        bail!("llama-server did not become healthy within {}s", STARTUP_TIMEOUT.as_secs())
    }

    /// Summarizes a single document in 3–5 concise bullets with `[Sayfa X]` citations.
    pub fn summarize_document(
        &self,
        path: &str,
        file_name: &str,
        pages: &[(usize, String)],
        lang: &str,
    ) -> Result<LlmAnswer> {
        let started = Instant::now();
        let (port, model) = self.ensure_running()?;
        let mut context = String::new();
        let mut used_pages = Vec::new();
        for (page, text) in pages {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let header = format!("\n--- [Sayfa {}] ---\n", page + 1);
            let remaining = MAX_PROMPT_CHARS.saturating_sub(context.len() + header.len());
            if remaining < 80 {
                break;
            }
            context.push_str(&header);
            let snippet: String = trimmed.chars().take(remaining).collect();
            context.push_str(&snippet);
            used_pages.push(*page);
        }
        if used_pages.is_empty() {
            bail!("document has no readable text to summarize");
        }
        let system = if lang.starts_with("en") {
            "You are an offline corporate document assistant. Summarize ONLY the provided document in 3 to 5 short bullet points. Highlight dates, amounts, parties, and key obligations. Cite page numbers as [Page N]. Never invent facts not present in the text."
        } else {
            "Sen çevrimdışı çalışan kurumsal bir belge asistanısın. YALNIZCA verilen belgeyi 3 ila 5 kısa maddede Türkçe özetle. Varsa tarih, tutar, taraflar ve ana yükümlülükleri vurgula. Her maddeye [Sayfa N] atfı ekle. Metinde olmayan hiçbir bilgi uydurma."
        };
        let user = format!("Belge: {file_name}\n{context}");
        let raw = chat_completion(port, system, &user, 512, 0.1)?;
        let text = strip_think_blocks(&raw);
        let citations = used_pages
            .into_iter()
            .map(|page| LlmCitation {
                path: path.to_string(),
                file_name: file_name.to_string(),
                page,
            })
            .collect();
        Ok(LlmAnswer {
            text,
            citations,
            model,
            took_ms: started.elapsed().as_millis() as u64,
            not_found: false,
        })
    }

    /// Grounded QA over 1–5 selected documents: strictly refuses unsupported answers.
    pub fn ask_documents(
        &self,
        chunks: &[LlmSourceChunk],
        question: &str,
        lang: &str,
    ) -> Result<LlmAnswer> {
        let started = Instant::now();
        if chunks.is_empty() {
            bail!("no document excerpts available");
        }
        let (port, model) = self.ensure_running()?;
        let mut context = String::new();
        let mut citations = Vec::new();
        for chunk in chunks {
            let trimmed = chunk.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let header = format!("\n--- [{}, Sayfa {}] ---\n", chunk.file_name, chunk.page + 1);
            let remaining = MAX_PROMPT_CHARS.saturating_sub(context.len() + header.len());
            if remaining < 80 {
                break;
            }
            context.push_str(&header);
            let snippet: String = trimmed.chars().take(remaining).collect();
            context.push_str(&snippet);
            if !citations.iter().any(|c: &LlmCitation| c.path == chunk.path && c.page == chunk.page) {
                citations.push(LlmCitation {
                    path: chunk.path.clone(),
                    file_name: chunk.file_name.clone(),
                    page: chunk.page,
                });
            }
        }
        let system = if lang.starts_with("en") {
            "You are a strict offline corporate archive QA assistant. Answer the question using ONLY the provided document excerpts. Every claim MUST include a citation like [File Name, Page N]. If the answer is not explicitly supported by the excerpts, respond ONLY with: \"This information was not found in the selected documents.\""
        } else {
            "Sen katı kurallı, çevrimdışı kurumsal arşiv soru-cevap asistanısın. Soruyu YALNIZCA verilen belge parçalarına dayanarak Türkçe yanıtla. Her bilgi mutlaka [Belge Adı, Sayfa N] atfı taşımalıdır. Cevap verilen parçalarda açıkça yoksa, başka hiçbir şey yazmadan YALNIZCA şu cümleyi yaz: \"Seçili belgelerde bu bilgi bulunamadı.\""
        };
        let user = format!("Belgeler:\n{context}\n\nSoru: {question}");
        let raw = chat_completion(port, system, &user, 512, 0.05)?;
        let text = strip_think_blocks(&raw);
        let lower = crate::turkish::ascii_fold(&text);
        let not_found = lower.contains("belgelerde bu bilgi bulunamadi")
            || lower.contains("belgelerde yer almiyor")
            || lower.contains("belgelerde bulunmamaktadir")
            || lower.contains("belgelerde bulunmuyor")
            || lower.contains("not found in the selected documents");
        Ok(LlmAnswer {
            text,
            citations: if not_found { Vec::new() } else { citations },
            model,
            took_ms: started.elapsed().as_millis() as u64,
            not_found,
        })
    }

    /// Translates a natural-language user request into Zoria Arşiv operator syntax.
    pub fn translate_natural_query(&self, natural_prompt: &str) -> Result<QueryTranslation> {
        let started = Instant::now();
        let (port, model) = self.ensure_running()?;
        let system = "Sen Zoria Arşiv sorgu çeviricisisin. Doğal dil isteğini TEK SATIR operatörlü arama sorgusuna çevir.\nOperatörler: VE, VEYA, DEĞİL, tür:pdf|word|excel|sunum|resim|eposta|eyp|arşiv|metin, klasör:<ad>, tarih:YYYY|AA.YYYY|GG.AA.YYYY..GG.AA.YYYY, yazar:<ad>, konu:<metin>.\nÖrnekler:\nGirdi: 2024 yılında muhasebeden gelen kira PDF dosyaları\nÇıktı: kira tür:pdf klasör:muhasebe tarih:2024\nGirdi: taslak olmayan kira veya depozito sözleşmeleri\nÇıktı: (kira VEYA depozito) DEĞİL taslak\nGirdi: Ayşe'nin yazdığı 2023 ihale excel tabloları\nÇıktı: ihale tür:excel yazar:ayşe tarih:2023\nYalnızca Çıktı satırını yaz, başka açıklama ekleme.";
        let raw = chat_completion(port, system, &format!("Girdi: {natural_prompt}\nÇıktı:"), 128, 0.0)?;
        let cleaned = clean_translated_query(&strip_think_blocks(&raw));
        Ok(QueryTranslation {
            query: cleaned,
            raw,
            model,
            took_ms: started.elapsed().as_millis() as u64,
        })
    }
}

fn pick_ephemeral_port() -> Result<u16> {
    let listener = TcpListener::bind((LOOPBACK_HOST, 0))?;
    Ok(listener.local_addr()?.port())
}

fn loopback_health(port: u16) -> bool {
    let addr: SocketAddr = format!("{LOOPBACK_HOST}:{port}").parse().expect("valid loopback");
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(500)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = format!("GET /health HTTP/1.1\r\nHost: {LOOPBACK_HOST}:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 256];
    let n = stream.read(&mut buf).unwrap_or(0);
    let head = String::from_utf8_lossy(&buf[..n]);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

fn chat_completion(
    port: u16,
    system: &str,
    user: &str,
    max_tokens: u32,
    temperature: f32,
) -> Result<String> {
    let body = serde_json::json!({
        "model": "local",
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ],
        "temperature": temperature,
        "max_tokens": max_tokens,
        "stream": false
    })
    .to_string();
    let (status, resp_body) = http_post_loopback(port, "/v1/chat/completions", &body)?;
    if status != 200 {
        bail!("llama-server returned HTTP {status}: {}", resp_body.chars().take(200).collect::<String>());
    }
    let parsed: serde_json::Value = serde_json::from_str(&resp_body).context("invalid llama-server JSON")?;
    let content = parsed["choices"][0]["message"]["content"]
        .as_str()
        .ok_or_else(|| anyhow!("missing choices[0].message.content in llama-server response"))?;
    Ok(content.trim().to_string())
}

fn http_post_loopback(port: u16, path: &str, json_body: &str) -> Result<(u16, String)> {
    let addr: SocketAddr = format!("{LOOPBACK_HOST}:{port}").parse().expect("valid loopback");
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("could not connect to local LLM on {addr}"))?;
    stream.set_read_timeout(Some(REQUEST_TIMEOUT))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {LOOPBACK_HOST}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json_body.len(),
        json_body
    );
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from llama-server"))?;
    let header_text = String::from_utf8_lossy(&raw[..split]);
    let status: u16 = header_text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| anyhow!("missing HTTP status code"))?;
    let chunked = header_text
        .lines()
        .any(|line| line.to_ascii_lowercase().starts_with("transfer-encoding:") && line.to_ascii_lowercase().contains("chunked"));
    let body_bytes = if chunked {
        decode_chunked(&raw[split + 4..])?
    } else {
        raw[split + 4..].to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body_bytes).into_owned()))
}

fn decode_chunked(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let Some(crlf) = input.windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let len_str = std::str::from_utf8(&input[..crlf])?.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(len_str, 16)?;
        input = &input[crlf + 2..];
        if size == 0 {
            break;
        }
        if input.len() < size {
            bail!("truncated chunked HTTP body");
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size..];
        if input.starts_with(b"\r\n") {
            input = &input[2..];
        }
    }
    Ok(out)
}

/// Removes `<think>...</think>` chain-of-thought blocks (Qwen3 / ufakzeka-2)
/// so the user sees only the clean grounded answer.
pub fn strip_think_blocks(input: &str) -> String {
    let mut text = input.to_string();
    while let Some(start) = text.find("<think>") {
        if let Some(rel_end) = text[start..].find("</think>") {
            text.replace_range(start..start + rel_end + "</think>".len(), "");
        } else {
            text.truncate(start);
            break;
        }
    }
    text.trim().to_string()
}

fn clean_translated_query(input: &str) -> String {
    let trimmed = input.trim();
    let without_fence = trimmed
        .strip_prefix("```")
        .and_then(|rest| rest.find('\n').map(|nl| &rest[nl + 1..]))
        .and_then(|rest| rest.strip_suffix("```"))
        .unwrap_or(trimmed);
    let line = without_fence
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim_matches('`')
        .trim();
    line.strip_prefix("Çıktı:")
        .or_else(|| line.strip_prefix("Cikti:"))
        .unwrap_or(line)
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spawn_mock_llm(reply: &'static str, chunked: bool) -> u16 {
        let listener = TcpListener::bind((LOOPBACK_HOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 8192];
                let _ = stream.read(&mut buf);
                let json = serde_json::json!({
                    "choices": [{ "message": { "role": "assistant", "content": reply } }]
                })
                .to_string();
                if chunked {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{}\r\n0\r\n\r\n",
                        json.len(),
                        json
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        json.len(),
                        json
                    );
                    let _ = stream.write_all(resp.as_bytes());
                }
            }
        });
        port
    }

    #[test]
    fn unconfigured_manager_reports_idle_without_spawning() {
        let mgr = LlmManager::new(LlmConfig::default());
        let st = mgr.status();
        assert!(!st.configured);
        assert!(!st.ready);
        assert!(!st.running);
    }

    #[test]
    fn strip_think_blocks_removes_reasoning_tags() {
        assert_eq!(strip_think_blocks("<think>ic dusunce</think>\n- Madde 1 [Sayfa 1]"), "- Madde 1 [Sayfa 1]");
    }

    #[test]
    fn summarize_and_chunked_response_work_over_loopback() {
        let port = spawn_mock_llm("<think>plan</think>\n- Kira bedeli 18.500 TL [Sayfa 1]", true);
        let mgr = LlmManager::with_mock_loopback(port, "ufakzeka-2-q4.gguf");
        let ans = mgr
            .summarize_document("C:\\Arsiv\\kira.pdf", "kira.pdf", &[(0, "Kira bedeli 18.500 TL".into())], "tr")
            .unwrap();
        assert_eq!(ans.text, "- Kira bedeli 18.500 TL [Sayfa 1]");
        assert_eq!(ans.citations.len(), 1);
        assert_eq!(ans.citations[0].page, 0);
        assert!(!ans.not_found);
    }

    #[test]
    fn ask_documents_detects_grounded_answer_and_refusal() {
        let port1 = spawn_mock_llm("Aylik bedel 18.500 TL'dir [kira.pdf, Sayfa 1].", false);
        let mgr1 = LlmManager::with_mock_loopback(port1, "qwen3-1.7b.gguf");
        let chunks = vec![LlmSourceChunk {
            path: "C:\\kira.pdf".into(),
            file_name: "kira.pdf".into(),
            page: 0,
            text: "Aylik kira bedeli 18.500 TL".into(),
        }];
        let ans = mgr1.ask_documents(&chunks, "Kira bedeli ne kadar?", "tr").unwrap();
        assert!(!ans.not_found);
        assert_eq!(ans.citations.len(), 1);

        let port2 = spawn_mock_llm("Seçili belgelerde bu bilgi bulunamadı.", false);
        let mgr2 = LlmManager::with_mock_loopback(port2, "qwen3-1.7b.gguf");
        let refused = mgr2.ask_documents(&chunks, "Sirketin plaka numarasi nedir?", "tr").unwrap();
        assert!(refused.not_found);
        assert!(refused.citations.is_empty());
    }

    #[test]
    fn translate_natural_query_cleans_markdown_fences() {
        let port = spawn_mock_llm("```\nkira tür:pdf klasör:muhasebe tarih:2024\n```", false);
        let mgr = LlmManager::with_mock_loopback(port, "ufakzeka-2-q4.gguf");
        let translated = mgr.translate_natural_query("2024'te muhasebeden gelen kira PDF'leri").unwrap();
        assert_eq!(translated.query, "kira tür:pdf klasör:muhasebe tarih:2024");
    }
}
