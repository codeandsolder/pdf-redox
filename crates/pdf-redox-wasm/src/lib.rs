use js_sys::{JSON, Object, Reflect, Uint8Array};
use pdf_redox::{
    Config, Error, HiddenTextPolicy, PrivacyLevel, VerifiedAnalysis, analyze_pdf, optimize_pdf,
    optimize_pdf_with_analysis,
};
use serde::Serialize;
use std::cell::RefCell;
use wasm_bindgen::prelude::*;

thread_local! {
    static LAST_ANALYSIS: RefCell<Option<VerifiedAnalysis>> = const { RefCell::new(None) };
}

fn json_to_js<T: Serialize>(value: &T) -> Result<JsValue, JsValue> {
    let json = serde_json::to_string(value).map_err(|e| JsValue::from_str(&e.to_string()))?;
    JSON::parse(&json)
}

fn hidden_text_from_js(value: &JsValue) -> Result<HiddenTextPolicy, JsValue> {
    let json = JSON::stringify(value)?
        .as_string()
        .ok_or_else(|| JsValue::from_str("hidden-text policy is not JSON serializable"))?;
    serde_json::from_str(&json)
        .map_err(|e| JsValue::from_str(&format!("invalid hidden-text policy: {e}")))
}

#[wasm_bindgen(start)]
pub fn start() {
    console_error_panic_hook::set_once();
}

/// Analyze a PDF and serialize the report for JavaScript.
///
/// # Errors
///
/// Returns a JavaScript error value when PDF analysis or report serialization fails.
#[wasm_bindgen]
pub fn analyze(bytes: &[u8]) -> Result<JsValue, JsValue> {
    let report = analyze_pdf(bytes).map_err(|e| JsValue::from_str(&e.to_string()))?;
    let value = json_to_js(&report)?;
    LAST_ANALYSIS.with(|slot| *slot.borrow_mut() = Some(report));
    Ok(value)
}

fn config(profile: &str, privacy: &str) -> Result<Config, JsValue> {
    let mut cfg = match profile {
        "perceptual" => Config::perceptual(),
        "print" => Config::print(),
        "optimize" => Config::optimize_only(),
        _ => {
            return Err(JsValue::from_str(&format!(
                "unknown optimization profile: {profile}"
            )));
        }
    };
    cfg.privacy.level = match privacy {
        "metadata" => PrivacyLevel::Metadata,
        "best-effort" => PrivacyLevel::BestEffort,
        "none" => PrivacyLevel::None,
        _ => {
            return Err(JsValue::from_str(&format!(
                "unknown privacy mode: {privacy}"
            )));
        }
    };
    if cfg.privacy.level != PrivacyLevel::None {
        cfg.privacy.strip_jpeg_metadata = true;
    }
    Ok(cfg)
}

fn run(bytes: &[u8], cfg: &Config) -> Result<JsValue, JsValue> {
    // Share an immutable evidence handle, not a deep copy of its report, and
    // release the RefCell borrow before optimization. A stale input is the
    // only reason to recompute; all actual optimizer failures propagate.
    let cached = LAST_ANALYSIS.with(|slot| slot.borrow().clone());
    let optimized = match cached {
        Some(analysis) => match optimize_pdf_with_analysis(bytes, cfg, &analysis) {
            Err(Error::AnalysisInputMismatch) => optimize_pdf(bytes, cfg),
            result => result,
        },
        None => optimize_pdf(bytes, cfg),
    };
    let (pdf, report) = optimized.map_err(|e| JsValue::from_str(&e.to_string()))?;
    LAST_ANALYSIS.with(|slot| *slot.borrow_mut() = Some(report.before.clone()));
    let result = Object::new();
    let pdf = Uint8Array::from(pdf.as_slice());
    if !Reflect::set(&result, &JsValue::from_str("pdf"), &pdf)?
        || !Reflect::set(&result, &JsValue::from_str("report"), &json_to_js(&report)?)?
    {
        return Err(JsValue::from_str("cannot construct optimization result"));
    }
    Ok(result.into())
}

/// Optimize a PDF using the named profile and privacy mode.
///
/// # Errors
///
/// Returns a JavaScript error value when the profile or privacy mode is unknown,
/// optimization fails, or result serialization fails.
#[wasm_bindgen]
pub fn optimize(bytes: &[u8], profile: &str, privacy: &str) -> Result<JsValue, JsValue> {
    run(bytes, &config(profile, privacy)?)
}

/// Optimize a PDF with an explicit hidden-text policy supplied by JavaScript.
///
/// # Errors
///
/// Returns a JavaScript error value when the profile, privacy mode, or hidden-text
/// policy is invalid, optimization fails, or result serialization fails.
#[wasm_bindgen]
pub fn optimize_with_hidden_text(
    bytes: &[u8],
    profile: &str,
    privacy: &str,
    hidden_text_policy: &JsValue,
) -> Result<JsValue, JsValue> {
    let mut cfg = config(profile, privacy)?;
    cfg.hidden_text = if hidden_text_policy.is_null() || hidden_text_policy.is_undefined() {
        HiddenTextPolicy::default()
    } else {
        hidden_text_from_js(hidden_text_policy)?
    };
    run(bytes, &cfg)
}
