//! Optional offline ONNX cross-encoder reranker (M4A).
//!
//! Uses the same ONNX Runtime (`ort`) and `tokenizers` crates already bundled
//! for EmbeddingGemma 2 — zero extra dependencies, zero network access.
//! Compatible with multilingual sequence-classification rerankers exported to
//! ONNX (`BAAI/bge-reranker-v2-m3`, `Qwen3-Reranker-0.6B`, etc.) placed in a
//! local or intranet folder containing `model*.onnx` + `tokenizer.json`.
//!
//! When no reranker folder is configured or the toggle is off, nothing is
//! loaded and zero extra RAM is allocated.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, bail, Result};
use ort::session::Session;
use ort::value::Tensor;
use serde::Serialize;
use tokenizers::{Encoding, Tokenizer};

/// Maximum sequence length for cross-encoder (query + passage) scoring.
const MAX_SEQ_LEN: usize = 512;
/// Maximum passage characters passed into the tokenizer per candidate.
const MAX_PASSAGE_CHARS: usize = 1_600;
/// Default number of top BM25+vector candidates re-scored when reranking is on.
pub const DEFAULT_RERANK_TOP_K: usize = 20;

#[derive(Clone, Debug)]
pub struct RerankConfig {
    /// Directory or file path of `onnxruntime.dll` / `libonnxruntime.so`.
    pub runtime: PathBuf,
    /// Directory containing an ONNX reranker model (`model*.onnx`) and `tokenizer.json`.
    pub model_dir: PathBuf,
}

impl RerankConfig {
    pub fn library(&self) -> PathBuf {
        let name = if cfg!(windows) {
            "onnxruntime.dll"
        } else if cfg!(target_os = "macos") {
            "libonnxruntime.dylib"
        } else {
            "libonnxruntime.so"
        };
        if self.runtime.is_dir() {
            self.runtime.join(name)
        } else {
            self.runtime.clone()
        }
    }

    pub fn model_file(&self) -> Option<PathBuf> {
        for name in [
            "model_q4.onnx",
            "model_int8.onnx",
            "model_quantized.onnx",
            "model_fp16.onnx",
            "model.onnx",
        ] {
            let p = self.model_dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
        // Fallback: first `.onnx` file in `model_dir` or `model_dir/onnx/`.
        for dir in [self.model_dir.clone(), self.model_dir.join("onnx")] {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                let mut onnx_files: Vec<PathBuf> = entries
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_file() && p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("onnx")))
                    .collect();
                onnx_files.sort();
                if let Some(first) = onnx_files.into_iter().next() {
                    return Some(first);
                }
            }
        }
        None
    }

    pub fn tokenizer_file(&self) -> PathBuf {
        self.model_dir.join("tokenizer.json")
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RerankStatus {
    pub configured: bool,
    pub enabled: bool,
    pub ready: bool,
    pub model_dir: Option<String>,
    pub detail: String,
}

/// Abstract scorer so ranking tests run deterministically without a 500 MB ONNX file.
pub trait RerankScorer: Send + Sync {
    /// Returns one relevance score in `[0.0, 1.0]` per passage, aligned with `passages`.
    fn score(&self, query: &str, passages: &[String]) -> Result<Vec<f32>>;
}

struct LoadedReranker {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    uses_token_type_ids: bool,
    model_name: String,
}

/// Lazily-loaded, thread-safe ONNX cross-encoder reranker.
pub struct Reranker {
    runtime: PathBuf,
    state: parking_lot::Mutex<RerankerState>,
}

struct RerankerState {
    model_dir: Option<PathBuf>,
    enabled: bool,
    loaded: Option<Result<LoadedReranker, String>>,
}

impl Reranker {
    pub fn new(runtime: PathBuf, model_dir: Option<PathBuf>, enabled: bool) -> Self {
        Self {
            runtime,
            state: parking_lot::Mutex::new(RerankerState {
                model_dir,
                enabled,
                loaded: None,
            }),
        }
    }

    pub fn configure(&self, model_dir: Option<PathBuf>, enabled: bool) {
        let mut state = self.state.lock();
        let dir_changed = state.model_dir != model_dir;
        state.model_dir = model_dir;
        state.enabled = enabled;
        if dir_changed || !enabled {
            state.loaded = None;
        }
    }

    pub fn is_enabled(&self) -> bool {
        let state = self.state.lock();
        state.enabled && state.model_dir.is_some()
    }

    pub fn status(&self) -> RerankStatus {
        let mut state = self.state.lock();
        let model_dir_str = state.model_dir.as_ref().map(|p| p.to_string_lossy().into_owned());
        let Some(dir) = state.model_dir.clone() else {
            return RerankStatus {
                configured: false,
                enabled: false,
                ready: false,
                model_dir: None,
                detail: "Reranker model folder is not configured".into(),
            };
        };
        let cfg = RerankConfig { runtime: self.runtime.clone(), model_dir: dir };
        let lib = cfg.library();
        if !lib.is_file() {
            return RerankStatus {
                configured: true,
                enabled: state.enabled,
                ready: false,
                model_dir: model_dir_str,
                detail: format!("ONNX Runtime not found: {}", lib.display()),
            };
        }
        let Some(model) = cfg.model_file() else {
            return RerankStatus {
                configured: true,
                enabled: state.enabled,
                ready: false,
                model_dir: model_dir_str,
                detail: format!("No .onnx model file found in {}", cfg.model_dir.display()),
            };
        };
        if !cfg.tokenizer_file().is_file() {
            return RerankStatus {
                configured: true,
                enabled: state.enabled,
                ready: false,
                model_dir: model_dir_str,
                detail: format!("tokenizer.json not found in {}", cfg.model_dir.display()),
            };
        }
        if !state.enabled {
            return RerankStatus {
                configured: true,
                enabled: false,
                ready: true,
                model_dir: model_dir_str,
                detail: format!(
                    "Ready ({}), disabled in settings",
                    model.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                ),
            };
        }
        match Self::ensure_loaded_locked(&self.runtime, &mut state) {
            Ok(loaded) => RerankStatus {
                configured: true,
                enabled: true,
                ready: true,
                model_dir: model_dir_str,
                detail: format!("Active ({})", loaded.model_name),
            },
            Err(detail) => RerankStatus {
                configured: true,
                enabled: true,
                ready: false,
                model_dir: model_dir_str,
                detail,
            },
        }
    }

    fn ensure_loaded_locked<'a>(
        runtime: &Path,
        state: &'a mut RerankerState,
    ) -> Result<&'a LoadedReranker, String> {
        if state.loaded.is_none() {
            let dir = state
                .model_dir
                .clone()
                .ok_or_else(|| "Reranker model folder is not configured".to_string())?;
            let cfg = RerankConfig { runtime: runtime.to_path_buf(), model_dir: dir };
            state.loaded = Some(load_onnx_reranker(&cfg));
        }
        state.loaded.as_ref().expect("set above").as_ref().map_err(Clone::clone)
    }
}

impl RerankScorer for Reranker {
    fn score(&self, query: &str, passages: &[String]) -> Result<Vec<f32>> {
        if passages.is_empty() {
            return Ok(Vec::new());
        }
        let mut state = self.state.lock();
        if !state.enabled || state.model_dir.is_none() {
            bail!("reranker is disabled or unconfigured");
        }
        let loaded = Self::ensure_loaded_locked(&self.runtime, &mut state).map_err(|e| anyhow!("{e}"))?;
        let mut scores = Vec::with_capacity(passages.len());
        let mut session = loaded.session.lock().map_err(|_| anyhow!("reranker session poisoned"))?;
        for passage in passages {
            let trimmed: String = passage.chars().take(MAX_PASSAGE_CHARS).collect();
            let encoding = loaded
                .tokenizer
                .encode((query, trimmed.as_str()), true)
                .map_err(|e| anyhow!("reranker tokenize failed: {e}"))?;
            let score = score_single_encoding(&mut session, &encoding, loaded.uses_token_type_ids)?;
            scores.push(score);
        }
        Ok(scores)
    }
}

fn load_onnx_reranker(cfg: &RerankConfig) -> Result<LoadedReranker, String> {
    let library = cfg.library();
    if !library.is_file() {
        return Err(format!("ONNX Runtime library not found: {}", library.display()));
    }
    let Some(model) = cfg.model_file() else {
        return Err(format!("No .onnx model file found in {}", cfg.model_dir.display()));
    };
    let tokenizer_path = cfg.tokenizer_file();
    if !tokenizer_path.is_file() {
        return Err(format!("Tokenizer not found: {}", tokenizer_path.display()));
    }
    let build = (|| -> Result<LoadedReranker> {
        let env = ort::init_from(&library)
            .map_err(|e| anyhow!("{e}"))?
            .build()
            .map_err(|e| anyhow!("{e}"))?;
        let logical = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
        let threads = (logical / 2).clamp(1, 8);
        let session = Session::builder(&env)
            .map_err(|e| anyhow!("{e}"))?
            .with_intra_threads(threads)
            .map_err(|e| anyhow!("{e}"))?
            .commit_from_file(&model)
            .map_err(|e| anyhow!("{e}"))?;
        let uses_token_type_ids = session.inputs().iter().any(|i| i.name() == "token_type_ids");
        let tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| anyhow!("tokenizer.json: {e}"))?;
        let model_name = model
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "reranker.onnx".into());
        Ok(LoadedReranker {
            session: Mutex::new(session),
            tokenizer,
            uses_token_type_ids,
            model_name,
        })
    })();
    build.map_err(|e| format!("Reranker could not be loaded: {e:#}"))
}

fn score_single_encoding(
    session: &mut Session,
    encoding: &Encoding,
    uses_token_type_ids: bool,
) -> Result<f32> {
    let len = encoding.len().min(MAX_SEQ_LEN);
    if len == 0 {
        return Ok(0.0);
    }
    let ids: Vec<i64> = encoding.get_ids()[..len].iter().map(|&x| x as i64).collect();
    let mask: Vec<i64> = encoding.get_attention_mask()[..len].iter().map(|&x| x as i64).collect();
    let outputs = if uses_token_type_ids {
        let types: Vec<i64> = encoding.get_type_ids()[..len].iter().map(|&x| x as i64).collect();
        let inputs = ort::inputs![
            "input_ids" => Tensor::from_array((vec![1, len], ids))?,
            "attention_mask" => Tensor::from_array((vec![1, len], mask))?,
            "token_type_ids" => Tensor::from_array((vec![1, len], types))?,
        ];
        Session::run(session, inputs)?
    } else {
        let inputs = ort::inputs![
            "input_ids" => Tensor::from_array((vec![1, len], ids))?,
            "attention_mask" => Tensor::from_array((vec![1, len], mask))?,
        ];
        Session::run(session, inputs)?
    };
    let (_, value) = outputs.iter().next().ok_or_else(|| anyhow!("reranker produced no output"))?;
    let array = value.try_extract_array::<f32>()?;
    let flat: Vec<f32> = array.iter().copied().collect();
    Ok(logit_to_score(&flat))
}

/// Converts raw cross-encoder logits (1-class or 2-class) into a `[0, 1]` score.
pub fn logit_to_score(logits: &[f32]) -> f32 {
    let raw = match logits {
        [] => return 0.0,
        [single] => *single,
        [neg, pos, ..] => *pos - *neg,
    };
    sigmoid(raw)
}

#[inline]
pub fn sigmoid(x: f32) -> f32 {
    if x >= 0.0 {
        let z = (-x).exp();
        1.0 / (1.0 + z)
    } else {
        let z = x.exp();
        z / (1.0 + z)
    }
}

/// Re-orders the top `max_rerank` items of `candidates` using `scorer`,
/// blending cross-encoder score (0.85) with a small normalized prior from the
/// original rank (0.15) so ties and near-ties stay stable. Items beyond
/// `max_rerank` remain in their original order.
pub fn rerank_candidates<T, F>(
    candidates: &mut [T],
    query: &str,
    max_rerank: usize,
    scorer: &dyn RerankScorer,
    mut passage_of: F,
) -> Result<usize>
where
    F: FnMut(&T) -> String,
{
    let k = candidates.len().min(max_rerank);
    if k <= 1 {
        return Ok(0);
    }
    let passages: Vec<String> = candidates[..k].iter().map(&mut passage_of).collect();
    let scores = scorer.score(query, &passages)?;
    if scores.len() != k {
        bail!("reranker returned {} scores for {} passages", scores.len(), k);
    }
    let mut order: Vec<(usize, f32)> = scores
        .into_iter()
        .enumerate()
        .map(|(idx, ce)| {
            let prior = 1.0 - (idx as f32 / k as f32);
            let combined = 0.85 * ce.clamp(0.0, 1.0) + 0.15 * prior;
            (idx, combined)
        })
        .collect();
    order.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    // Permute `candidates[..k]` in place via cycle-safe swap table.
    let mut pos: Vec<usize> = (0..k).collect();
    let mut inv: Vec<usize> = (0..k).collect();
    for (target_slot, &(orig_idx, _)) in order.iter().enumerate() {
        let current_slot = inv[orig_idx];
        if current_slot != target_slot {
            candidates.swap(target_slot, current_slot);
            let displaced = pos[target_slot];
            pos.swap(target_slot, current_slot);
            inv[orig_idx] = target_slot;
            inv[displaced] = current_slot;
        }
    }
    Ok(k)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeScorer;
    impl RerankScorer for FakeScorer {
        fn score(&self, query: &str, passages: &[String]) -> Result<Vec<f32>> {
            Ok(passages
                .iter()
                .map(|p| if p.contains(query) { 0.95 } else { 0.10 })
                .collect())
        }
    }

    #[test]
    fn rerank_candidates_promotes_best_match_and_keeps_tail() {
        let mut items = vec![
            ("doc-0", "alakasiz belge"),
            ("doc-1", "genel yazi"),
            ("doc-2", "kira sozlesmesi fesih maddesi"),
            ("doc-3", "tail-1"),
            ("doc-4", "tail-2"),
        ];
        let count = rerank_candidates(&mut items, "fesih", 3, &FakeScorer, |x| x.1.to_string()).unwrap();
        assert_eq!(count, 3);
        assert_eq!(items[0].0, "doc-2", "matching doc promoted to rank 0");
        assert_eq!(items[3].0, "doc-3", "tail untouched");
        assert_eq!(items[4].0, "doc-4", "tail untouched");
    }

    #[test]
    fn logit_to_score_handles_single_and_binary_logits() {
        assert!((logit_to_score(&[0.0]) - 0.5).abs() < 1e-6);
        assert!(logit_to_score(&[5.0]) > 0.99);
        assert!(logit_to_score(&[-5.0]) < 0.01);
        assert!(logit_to_score(&[-1.0, 2.0]) > 0.9);
        assert!(logit_to_score(&[2.0, -1.0]) < 0.1);
        assert_eq!(logit_to_score(&[]), 0.0);
    }

    #[test]
    fn unconfigured_reranker_stays_idle_with_zero_load() {
        let reranker = Reranker::new(PathBuf::from("/nonexistent"), None, false);
        assert!(!reranker.is_enabled());
        let st = reranker.status();
        assert!(!st.configured);
        assert!(!st.ready);
        assert!(reranker.score("q", &["text".into()]).is_err());
    }
}
