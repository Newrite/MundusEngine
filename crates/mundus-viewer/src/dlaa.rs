use bevy::{
    anti_alias::dlss::{Dlss, DlssFeature, DlssPerfQualityMode, DlssProjectId},
    asset::uuid::uuid,
    camera::MainPassResolutionOverride,
    prelude::*,
    render::{Render, RenderApp, RenderSystems, view::ExtractedView},
};

pub fn project_id() -> DlssProjectId {
    DlssProjectId(uuid!("e0faeb88-e50f-49eb-a404-8b853defa08b"))
}

pub fn native<F: DlssFeature>() -> Dlss<F> {
    Dlss {
        perf_quality_mode: DlssPerfQualityMode::Dlaa,
        reset: true,
        ..default()
    }
}

pub fn observe_resolution<F: DlssFeature>(app: &mut App) {
    app.sub_app_mut(RenderApp).add_systems(
        Render,
        report_resolution::<F>.after(RenderSystems::PrepareViews),
    );
}

pub fn gpu_pass_ms(store: &bevy::diagnostic::DiagnosticsStore, suffix: &str) -> Option<f64> {
    store
        .iter()
        .find(|d| d.path().as_str().ends_with(suffix))?
        .value()
}

// Bevy publishes this override from the initialized NGX context. The viewport keeps
// the physical output size. Log the pair again after a resize.
fn report_resolution<F: DlssFeature>(
    views: Query<(&ExtractedView, &MainPassResolutionOverride), With<Dlss<F>>>,
    mut last: Local<Option<(UVec2, UVec2)>>,
) {
    for (view, resolution) in &views {
        let sizes = (resolution.0, view.viewport.zw());
        if *last != Some(sizes) {
            *last = Some(sizes);
            info!(
                "NGX context {} mode=DLAA render={}x{} output={}x{}",
                std::any::type_name::<F>(),
                sizes.0.x,
                sizes.0.y,
                sizes.1.x,
                sizes.1.y,
            );
            assert_eq!(
                sizes.0, sizes.1,
                "NGX returned a non-native DLAA resolution"
            );
        }
    }
}
