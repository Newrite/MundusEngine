mod input;
mod native;
mod resident_mask;
use resident_mask::{MaskBinding, MaskVersion};
#[path = "../../src/texture/tail_image.rs"]
mod tail_image;

use bevy::{
    app::{AppExit, ScheduleRunnerPlugin},
    prelude::*,
    render::{
        Render, RenderApp, RenderPlugin, RenderSystems,
        render_asset::RenderAssets,
        renderer::{RenderDevice, RenderQueue},
        settings::{Backends, WgpuSettings},
        texture::GpuImage,
    },
    window::ExitCondition,
    winit::WinitPlugin,
};
use input::{Inputs, Result};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

#[derive(Resource)]
struct Work {
    mesh: mundus_world::MeshGeometry,
    faces: [u32; 6],
    normal: Vec3,
    witnesses: Vec<input::Witness>,
    cutoff: f32,
    imgs: [Handle<Image>; 2],
}
#[derive(Clone)]
enum Phase {
    Fine,
    PublishCoarse,
    Coarse,
    Finished(std::result::Result<(), String>),
}
#[derive(Resource, Clone)]
struct Done(Arc<Mutex<Phase>>, Instant);
#[derive(Resource)]
struct Pending {
    handle: Handle<Image>,
    image: Option<Image>,
}

fn main() -> Result<AppExit> {
    let mut args = std::env::args().skip(1);
    let pack = args
        .next()
        .ok_or("expected PACK [BASE_ID] [--inputs-only]")?;
    let id = args.next().unwrap_or_else(|| "coast-spruce-crown".into());
    let inputs = input::load(Path::new(&pack), &id)?;
    match args.next().as_deref() {
        Some("--inputs-only") if args.next().is_none() => return Ok(AppExit::Success),
        None => {}
        _ => return Err("unexpected argument".into()),
    }
    let Inputs {
        mesh,
        faces,
        normal,
        witnesses,
        tails,
        cutoff,
    } = inputs;
    let mut app = App::new();
    let plugins = DefaultPlugins
        .set(WindowPlugin {
            primary_window: None,
            exit_condition: ExitCondition::DontExit,
            ..default()
        })
        .set(RenderPlugin {
            render_creation: WgpuSettings {
                backends: Some(Backends::VULKAN),
                ..default()
            }
            .into(),
            ..default()
        })
        .disable::<WinitPlugin>();
    #[cfg(feature = "dlaa")]
    let plugins = plugins.disable::<bevy::anti_alias::dlss::DlssInitPlugin>();
    app.add_plugins((
        plugins,
        ScheduleRunnerPlugin::run_loop(Duration::from_millis(8)),
    ));
    let [mut fine, mut coarse] = tails.map(|t| tail_image::image_from_tail(t.layout, t.bytes));
    fine.texture_descriptor.label = Some("mask proof raster fine");
    coarse.texture_descriptor.label = Some("mask proof raster coarse");
    let mut assets = app.world_mut().resource_mut::<Assets<Image>>();
    let imgs = [assets.add(fine), assets.reserve_handle()];
    let done = Done(Arc::new(Mutex::new(Phase::Fine)), Instant::now());
    app.insert_resource(done.clone())
        .insert_resource(Pending {
            handle: imgs[1].clone(),
            image: Some(coarse),
        })
        .add_systems(Update, finish);
    app.sub_app_mut(RenderApp)
        .insert_resource(done)
        .insert_resource(Work {
            mesh,
            faces,
            normal,
            witnesses,
            cutoff,
            imgs,
        })
        .add_systems(Render, measure.in_set(RenderSystems::PrepareResources));
    Ok(app.run())
}
fn finish(
    done: Res<Done>,
    mut pending: ResMut<Pending>,
    mut images: ResMut<Assets<Image>>,
    mut exit: MessageWriter<AppExit>,
) {
    let mut phase = done.0.lock().unwrap();
    match &*phase {
        Phase::PublishCoarse => {
            let image = pending.image.take().expect("only one upload");
            let result = images.insert(pending.handle.id(), image);
            *phase = match result {
                Ok(_) => Phase::Coarse,
                Err(e) => Phase::Finished(Err(e.to_string())),
            };
        }
        Phase::Finished(r) => {
            if let Err(e) = r {
                eprintln!("{e}");
            }
            exit.write(if r.is_ok() {
                AppExit::Success
            } else {
                AppExit::error()
            });
        }
        _ if done.1.elapsed() > Duration::from_secs(60) => {
            eprintln!("timed out waiting for render-ready masks");
            exit.write(AppExit::error());
        }
        _ => {}
    }
}
fn measure(
    work: Res<Work>,
    d: Res<RenderDevice>,
    q: Res<RenderQueue>,
    images: Res<RenderAssets<GpuImage>>,
    done: Res<Done>,
    mut persistent: Local<Option<native::Fixture>>,
) {
    let phase = done.0.lock().unwrap().clone();
    let [fine, coarse] = work.imgs.each_ref().map(|h| images.get(h.id()));
    let device = d.wgpu_device();
    let version = |level: usize, revision| MaskVersion {
        image: work.imgs[level].id(),
        revision,
    };
    let check = |fixture: &native::Fixture,
                 name: &str,
                 bound_level,
                 bound_rev,
                 requested_level,
                 requested_rev|
     -> Result<()> {
        let binding = MaskBinding::resolve(
            &images,
            version(requested_level, requested_rev),
            version(bound_level, bound_rev),
        )
        .ok_or("bound mask image disappeared")?;
        fixture.measure(&work, device, &q, name, bound_level, binding)
    };
    let next = (|| -> Result<Option<Phase>> {
        match (phase, fine, coarse) {
            (Phase::Fine, Some(_), None) => {
                let fixture = native::Fixture::new(&work, device, &q)?;
                check(&fixture, "fine", 0, 1, 0, 1)?;
                check(&fixture, "coarse_pending", 0, 1, 1, 2)?;
                println!("pending requested_generation=2 render_asset_present=false");
                *persistent = Some(fixture);
                Ok(Some(Phase::PublishCoarse))
            }
            (Phase::Coarse, Some(fine), Some(coarse)) => {
                if fine.texture.id() == coarse.texture.id() {
                    return Err("mip replacement requires distinct GPU textures".into());
                }
                let fixture = persistent.as_ref().expect("fine phase built geometry");
                check(fixture, "coarse", 1, 2, 1, 2)?;
                check(fixture, "wrong_asset_same_revision", 0, 2, 1, 2)?;
                check(fixture, "same_asset_stale_revision", 1, 2, 1, 3)?;
                check(fixture, "return_pending", 1, 2, 0, 3)?;
                check(fixture, "fine_again", 0, 3, 0, 3)?;
                fixture.report(device);
                Ok(Some(Phase::Finished(Ok(()))))
            }
            (Phase::Fine, _, Some(_)) => {
                Err("coarse texture published before pending proof".into())
            }
            _ => Ok(None),
        }
    })();
    match next {
        Ok(Some(phase)) => *done.0.lock().unwrap() = phase,
        Err(e) => *done.0.lock().unwrap() = Phase::Finished(Err(e.to_string())),
        Ok(None) => {}
    }
}
