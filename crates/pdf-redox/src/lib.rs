#![doc = include_str!("../../../README.md")]
#![deny(missing_docs)]

mod analyze;
mod bilevel;
mod cff_cid;
mod clock;
mod compression_corpus;
mod config;
pub mod config_schema;
mod content;
mod content_scopes;
pub(crate) mod content_stream;
mod cos_fingerprint;
pub mod cos_inspection;
mod dead_paint;
mod dedup;
mod digest;
mod direct_object;
mod error;
mod ext_gstate;
mod flate;
mod font;
mod font_bitmap;
mod font_subset;
pub(crate) mod geometry;
mod glyph_catalog;
mod glyph_labels;
pub(crate) mod hidden_text;
mod icc_alternate;
pub(crate) mod images;
mod inline_images;
mod inline_jpeg_scrub;
#[cfg(feature = "interpret")]
pub mod inspection;
mod jpeg;
mod jpeg_optimize;
mod microstroke;
mod ocr_overlay;
mod optimize;
mod owned_containers;
mod page_representation;
mod paint_batch;
mod paper_indexed;
mod polyline_simplify;
mod preservation;
mod print;
mod prune;
mod raster_layout;
mod repeated_clip;
mod repeated_page_objects;
mod report;
mod scrub;
pub(crate) mod source;
pub(crate) mod stream_codec;
mod structure_compact;
#[cfg(test)]
pub(crate) mod test_support;
mod vector_compact;
pub(crate) mod writer;

pub use analyze::{VerifiedAnalysis, analyze_pdf, analyze_pdf_hidden_text, analyze_pdf_preflight};
pub use compression_corpus::{
    CompressionSampleCandidate, CompressionSampleKind, CompressionSampleScanStats,
    compression_baseline_sizes, visit_compression_sample_candidates,
};
pub(crate) use config::FlateLevel;
pub use config::{
    AnnotationPolicy, Config, HiddenTextPolicy, ImagePolicy, OptimizationGoal, PreservationConfig,
    PrivacyConfig, PrivacyLevel, RasterLayoutConfig,
};
pub use error::{Error, Result, SourceLoadError};
pub use glyph_catalog::{
    GlyphCatalog, GlyphLabelOverride, GlyphLabelReport, GlyphLabels, GlyphOccurrence, GlyphTemplate,
};
pub use glyph_labels::apply_glyph_labels;
/// PDF interpretation using the same parser revision as the optimizer.
#[cfg(feature = "interpret")]
pub use hayro_interpret;
/// PDF syntax types shared with the optimizer.
pub use hayro_syntax;
pub use microstroke::MicrostrokeRasterStats;
pub use ocr_overlay::{
    OcrDocument, OcrLine, OcrOverlayOptions, OcrOverlayReport, OcrPage, apply_ocr_overlay,
};
pub use optimize::{
    analyze_microstroke_rasterization, optimize_pdf, optimize_pdf_with_analysis,
    optimize_pdf_with_glyph_catalog,
};
pub use report::{
    DocumentRepresentation, HiddenTextAction, HiddenTextBoundsKind, HiddenTextCategory,
    HiddenTextFinding, HiddenTextMechanism, OptimizationReport, PageRect, PageRepresentation,
    PdfAnalysis, PreservationStats, RiskFinding, RiskKind,
};
pub use source::{
    EditDocument, ExistingObjectChange, NewObjectId, ObjectHandle, ObjectId, ObjectOverlay,
    OwnedArray, OwnedDictionary, OwnedObject, SourcePdf, StreamData,
};
