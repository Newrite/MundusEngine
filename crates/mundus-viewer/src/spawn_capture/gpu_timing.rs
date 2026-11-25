use bevy::diagnostic::DiagnosticsStore;

/// Latest finite GPU duration for a named render pass, in milliseconds.
pub(crate) fn gpu_pass_ms(store: &DiagnosticsStore, suffix: &str) -> Option<f64> {
    let sample = store
        .iter()
        .find(|diagnostic| diagnostic.path().as_str().ends_with(suffix))?
        .value()?;
    (sample.is_finite() && sample >= 0.0).then_some(sample)
}
