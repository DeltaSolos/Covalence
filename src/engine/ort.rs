use std::ffi::CString;
use std::fs;
use std::os::raw::{c_char, c_int};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

#[repr(C)]
struct CovOrtSession {
    _private: [u8; 0],
}

extern "C" {
    fn cov_ort_session_new(model_path: *const c_char, intra_threads: c_int) -> *mut CovOrtSession;
    fn cov_ort_session_input_shape(
        s: *const CovOrtSession,
        dims_out: *mut i64,
        max_rank: usize,
    ) -> usize;
    fn cov_ort_session_run_f32(
        s: *mut CovOrtSession,
        input_data: *const f32,
        input_len: usize,
        input_shape: *const i64,
        input_rank: usize,
        out_data: *mut *mut f32,
        out_len: *mut usize,
        out_shape: *mut i64,
        out_rank: *mut usize,
    ) -> c_int;
    fn cov_ort_free_f32(p: *mut f32);
    fn cov_ort_session_destroy(s: *mut CovOrtSession);
}

/// Safe RAII wrapper around a native C `OrtSession` (ONNX Runtime).
/// Dropping immediately releases all session weights and CPU arena memory.
pub struct OrtSession {
    raw: *mut CovOrtSession,
}

unsafe impl Send for OrtSession {}

impl OrtSession {
    pub fn open(model_path: &Path, intra_threads: usize) -> Result<Self, String> {
        let path_str = model_path
            .to_str()
            .ok_or_else(|| "Non-UTF8 ONNX model path".to_string())?;
        let c_path =
            CString::new(path_str).map_err(|_| "Interior NUL in model path".to_string())?;
        let raw =
            unsafe { cov_ort_session_new(c_path.as_ptr(), intra_threads.clamp(1, 8) as c_int) };
        if raw.is_null() {
            Err(format!("Failed to create ONNX Runtime session for {}", path_str))
        } else {
            Ok(Self { raw })
        }
    }

    pub fn input_shape(&self) -> Vec<i64> {
        let mut dims = [0i64; 8];
        let rank = unsafe { cov_ort_session_input_shape(self.raw, dims.as_mut_ptr(), dims.len()) };
        dims[..rank.min(dims.len())].to_vec()
    }

    pub fn run_f32(
        &mut self,
        input: &[f32],
        input_shape: &[i64],
    ) -> Result<(Vec<f32>, Vec<i64>), String> {
        let mut out_ptr: *mut f32 = std::ptr::null_mut();
        let mut out_len: usize = 0;
        let mut out_shape = [0i64; 8];
        let mut out_rank: usize = 0;
        let rc = unsafe {
            cov_ort_session_run_f32(
                self.raw,
                input.as_ptr(),
                input.len(),
                input_shape.as_ptr(),
                input_shape.len(),
                &mut out_ptr,
                &mut out_len,
                out_shape.as_mut_ptr(),
                &mut out_rank,
            )
        };
        if rc != 0 || out_ptr.is_null() {
            return Err(format!("ONNX Runtime inference failed (code {rc})"));
        }
        let slice = unsafe { std::slice::from_raw_parts(out_ptr, out_len) };
        let data = slice.to_vec();
        unsafe { cov_ort_free_f32(out_ptr) };
        let shape = out_shape[..out_rank.min(out_shape.len())].to_vec();
        Ok((data, shape))
    }
}

impl Drop for OrtSession {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { cov_ort_session_destroy(self.raw) };
            self.raw = std::ptr::null_mut();
        }
    }
}

/// One decoded character from CTC output along with its top-2 neural alternatives and probabilities.
#[derive(Clone, Debug)]
pub struct CtcChar {
    pub ch: String,
    pub prob: f32,
    pub alt: Option<String>,
    pub alt_prob: f32,
    /// Number of consecutive CTC blank timesteps immediately preceding this emitted character
    /// (strong signal for narrow handwritten spaces between merged words like `love you`).
    pub blank_gap_before: u16,
}

/// Detailed CTC decode result preserving per-character probabilities & runner-up hypotheses.
#[derive(Clone, Debug, Default)]
pub struct CtcDecoded {
    pub text: String,
    pub avg_conf: f32, // 0..100
    pub min_conf: f32, // 0..100
    pub chars: Vec<CtcChar>,
}

/// Parses a PaddleOCR character dictionary from either plain `dict.txt` (one char per line)
/// or an official PaddleOCR `inference.yml` (`PostProcess -> character_dict:`).
pub fn load_paddle_charset(path: &Path) -> Result<Vec<String>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let is_yml = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("yml") || e.eq_ignore_ascii_case("yaml"));
    if !is_yml {
        let chars: Vec<String> = text
            .lines()
            .map(|l| l.trim_end_matches('\r').to_string())
            .filter(|l| !l.is_empty())
            .collect();
        return Ok(chars);
    }

    let mut chars = Vec::with_capacity(20_000);
    let mut in_dict = false;
    for line in text.lines() {
        let trimmed = line.trim_end_matches('\r');
        if !in_dict {
            if trimmed.trim() == "character_dict:" {
                in_dict = true;
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("  - ") {
            chars.push(parse_yaml_scalar(rest));
        } else if !trimmed.starts_with(' ') && !trimmed.is_empty() {
            break;
        }
    }
    if chars.is_empty() {
        return Err(format!("No character_dict entries found in {}", path.display()));
    }
    Ok(chars)
}

fn parse_yaml_scalar(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].replace("''", "'");
    }
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut it = inner.chars();
        while let Some(c) = it.next() {
            if c == '\\' {
                match it.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(' ') => out.push(' '),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    raw.to_string()
}

#[inline]
fn paddle_token(idx: usize, charset: &[String]) -> Option<&str> {
    if idx == 0 {
        None
    } else if idx - 1 < charset.len() {
        Some(charset[idx - 1].as_str())
    } else if idx - 1 == charset.len() {
        Some(" ")
    } else {
        None
    }
}

#[inline]
fn to_prob(v: f32) -> f32 {
    if (0.0..=1.001).contains(&v) {
        v.clamp(0.0, 1.0)
    } else {
        1.0 / (1.0 + (-v).exp())
    }
}

/// Decodes PaddleOCR CTC output tensor `[1, T, C]` with blank at index 0, keeping per-character
/// top-1 & top-2 probabilities for neural-guided dictionary/ensemble fusion.
pub fn decode_paddle_ctc_detailed(
    output: &[f32],
    timesteps: usize,
    num_classes: usize,
    charset: &[String],
) -> CtcDecoded {
    let mut chars: Vec<CtcChar> = Vec::with_capacity(timesteps / 2 + 1);
    let mut prev_idx: usize = 0;
    let mut blanks_since_char: u16 = 0;

    for t in 0..timesteps {
        let row = &output[t * num_classes..(t + 1) * num_classes];
        let mut best_i = 0usize;
        let mut best_v = f32::NEG_INFINITY;
        let mut second_i = 0usize;
        let mut second_v = f32::NEG_INFINITY;
        for (i, &v) in row.iter().enumerate() {
            if v > best_v {
                if best_i != 0 {
                    second_i = best_i;
                    second_v = best_v;
                }
                best_i = i;
                best_v = v;
            } else if i != 0 && v > second_v {
                second_i = i;
                second_v = v;
            }
        }
        if best_i == 0 {
            blanks_since_char = blanks_since_char.saturating_add(1);
        } else if best_i != prev_idx {
            if let Some(tok) = paddle_token(best_i, charset) {
                let p1 = to_prob(best_v);
                let (alt, p2) = if second_i != 0 && second_i != best_i {
                    let sp = to_prob(second_v);
                    if sp >= 0.04 {
                        (paddle_token(second_i, charset).map(|s| s.to_string()), sp)
                    } else {
                        (None, 0.0)
                    }
                } else {
                    (None, 0.0)
                };
                chars.push(CtcChar {
                    ch: tok.to_string(),
                    prob: p1,
                    alt,
                    alt_prob: p2,
                    blank_gap_before: blanks_since_char,
                });
                blanks_since_char = 0;
            }
        }
        prev_idx = best_i;
    }

    // Trim leading/trailing whitespace characters consistently from `chars`
    while chars.first().is_some_and(|c| c.ch.trim().is_empty()) {
        chars.remove(0);
    }
    while chars.last().is_some_and(|c| c.ch.trim().is_empty()) {
        chars.pop();
    }

    let mut text = String::with_capacity(chars.len());
    let mut sum = 0.0_f32;
    let mut min_p = 1.0_f32;
    for c in &chars {
        text.push_str(&c.ch);
        sum += c.prob;
        min_p = min_p.min(c.prob);
    }
    let avg_conf = if chars.is_empty() {
        0.0
    } else {
        (sum / chars.len() as f32) * 100.0
    };
    let min_conf = if chars.is_empty() { 0.0 } else { min_p * 100.0 };
    CtcDecoded {
        text,
        avg_conf,
        min_conf,
        chars,
    }
}

/// Decodes PaddleOCR CTC output tensor `[1, T, C]` returning `(decoded_text, avg_confidence_0_to_100)`.
pub fn decode_paddle_ctc(
    output: &[f32],
    timesteps: usize,
    num_classes: usize,
    charset: &[String],
) -> (String, f32) {
    let d = decode_paddle_ctc_detailed(output, timesteps, num_classes, charset);
    (d.text, d.avg_conf)
}

/// Decodes OnlineHTR CTC output tensor `[T, 1, C]` (log-probabilities) where blank is the LAST class (`C - 1`).
pub fn decode_online_htr_ctc(
    output: &[f32],
    timesteps: usize,
    num_classes: usize,
    charset: &[String],
) -> (String, f32) {
    let blank_idx = num_classes.saturating_sub(1);
    let mut out = String::new();
    let mut prev_idx = blank_idx;
    let mut conf_sum = 0.0_f32;
    let mut conf_cnt = 0usize;

    for t in 0..timesteps {
        let row = &output[t * num_classes..(t + 1) * num_classes];
        let mut best_i = blank_idx;
        let mut best_v = f32::NEG_INFINITY;
        for (i, &v) in row.iter().enumerate() {
            if v > best_v {
                best_v = v;
                best_i = i;
            }
        }
        if best_i != blank_idx && best_i != prev_idx {
            if let Some(tok) = charset.get(best_i) {
                out.push_str(tok);
                conf_sum += best_v.exp().clamp(0.0, 1.0);
                conf_cnt += 1;
            }
        }
        prev_idx = best_i;
    }

    let avg_conf = if conf_cnt > 0 {
        (conf_sum / conf_cnt as f32) * 100.0
    } else {
        0.0
    };
    (out.trim().to_string(), avg_conf)
}

/// Lazily loaded neural handwriting recognition bundle (`PP-OCRv5_mobile_det` 4.7 MB +
/// `en_PP-OCRv5_mobile_rec` 7.5 MB + `latin_PP-OCRv5_mobile_rec` 7.5 MB = 19.7 MB fast primary,
/// plus an on-demand lazy `PP-OCRv5_server_rec` 81 MB cascade loaded ONLY when a line has low
/// confidence or unresolved OOV words). Never loaded at startup!
pub struct NeuralHtrBundle {
    pub det: Option<OrtSession>,
    pub en_rec: Option<(OrtSession, Vec<String>)>,
    pub latin_rec: Option<(OrtSession, Vec<String>)>,
    server_rec_paths: Option<(PathBuf, PathBuf)>,
    server_rec_loaded: bool,
    server_rec: Option<(OrtSession, Vec<String>)>,
    threads: usize,
}

fn find_htr_model_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("COVALENCE_HTR_MODEL_DIR") {
        let p = PathBuf::from(dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    if let Some(data_dir) = dirs::data_dir() {
        let p = data_dir.join("covalence").join("models");
        if p.is_dir() {
            return Some(p);
        }
    }
    let dev_bench = PathBuf::from(".agents/handwriting_bench/models");
    if dev_bench.is_dir() {
        return Some(dev_bench);
    }
    None
}

impl NeuralHtrBundle {
    fn load() -> Option<Self> {
        let dir = find_htr_model_dir()?;
        let threads = std::thread::available_parallelism()
            .map(|n| n.get().min(4))
            .unwrap_or(4);

        // Support both flat Nix layout (`det_v5.onnx`, `en_rec_v5.onnx`, `en_dict.txt`, ...)
        // and nested bench layout (`det_v5/inference.onnx`, `en_v5/rec.onnx`, ...)
        let det_path = [
            dir.join("det_v5.onnx"),
            dir.join("det_v5/inference.onnx"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        let en_model = [dir.join("en_rec_v5.onnx"), dir.join("en_v5/rec.onnx")]
            .into_iter()
            .find(|p| p.is_file());
        let en_dict = [dir.join("en_dict.txt"), dir.join("en_v5/dict.txt")]
            .into_iter()
            .find(|p| p.is_file());
        let lat_model = [
            dir.join("latin_rec_v5.onnx"),
            dir.join("latin_v5/rec.onnx"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        let lat_dict = [dir.join("latin_dict.txt"), dir.join("latin_v5/dict.txt")]
            .into_iter()
            .find(|p| p.is_file());
        let srv_model = [
            dir.join("server_rec_v5.onnx"),
            dir.join("server_v5/inference.onnx"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        let srv_dict = [
            dir.join("server_dict.yml"),
            dir.join("server_v5/inference.yml"),
        ]
        .into_iter()
        .find(|p| p.is_file());
        let server_rec_paths = srv_model.zip(srv_dict);

        let det = det_path.and_then(|p| OrtSession::open(&p, threads).ok());
        let en_rec = match (en_model, en_dict) {
            (Some(m), Some(d)) => {
                match (OrtSession::open(&m, threads), load_paddle_charset(&d)) {
                    (Ok(s), Ok(c)) => Some((s, c)),
                    _ => None,
                }
            }
            _ => None,
        };
        let latin_rec = match (lat_model, lat_dict) {
            (Some(m), Some(d)) => {
                match (OrtSession::open(&m, threads), load_paddle_charset(&d)) {
                    (Ok(s), Ok(c)) => Some((s, c)),
                    _ => None,
                }
            }
            _ => None,
        };

        if en_rec.is_none() && latin_rec.is_none() {
            return None;
        }
        Some(Self {
            det,
            en_rec,
            latin_rec,
            server_rec_paths,
            server_rec_loaded: false,
            server_rec: None,
            threads,
        })
    }

    /// Lazily opens the 81 MB `PP-OCRv5_server_rec` session ONLY when the fast mobile models
    /// encounter low confidence or unresolved OOV words. Zero RAM cost for clean handwriting!
    pub fn ensure_server_rec(&mut self) -> Option<&mut (OrtSession, Vec<String>)> {
        if !self.server_rec_loaded {
            self.server_rec_loaded = true;
            if let Some((m, d)) = &self.server_rec_paths {
                if let (Ok(sess), Ok(dict)) = (OrtSession::open(m, self.threads), load_paddle_charset(d)) {
                    self.server_rec = Some((sess, dict));
                }
            }
        }
        self.server_rec.as_mut()
    }
}

static HTR_BUNDLE: OnceLock<Mutex<Option<NeuralHtrBundle>>> = OnceLock::new();

/// Runs a closure with exclusive access to the lazily initialized `NeuralHtrBundle` (if available).
pub fn with_neural_htr<R>(f: impl FnOnce(&mut NeuralHtrBundle) -> R) -> Option<R> {
    let lock = HTR_BUNDLE.get_or_init(|| Mutex::new(NeuralHtrBundle::load()));
    let mut guard = lock.lock().ok()?;
    let bundle = guard.as_mut()?;
    Some(f(bundle))
}
