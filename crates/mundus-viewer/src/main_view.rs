use crate::editor::workbench::EditorViewport;

use bevy::{
    camera::{RenderTarget, Viewport},
    ecs::{system::SystemParam, world::EntityWorldMut},
    prelude::*,
    render::{
        render_resource::{Extent3d, TextureDimension, TextureFormat, TextureUsages},
        renderer::RenderDevice,
        view::screenshot::Screenshot,
    },
    window::PrimaryWindow,
};

/// The endpoint of the main eye's final color pass, shared by every capture route.
#[derive(Resource, Default)]
pub(crate) enum MainViewOutput {
    #[default]
    Window,
    Image {
        target: Handle<Image>,
        size: UVec2,
    },
}

impl MainViewOutput {
    pub(crate) fn new(world: &mut World, headless: bool, size: UVec2) -> Result<Self, String> {
        if !headless {
            return Ok(Self::Window);
        }
        let limit = world
            .get_resource::<RenderDevice>()
            .ok_or("could not initialize a GPU device for --headless")?
            .limits()
            .max_texture_dimension_2d;
        if size.min_element() == 0 || size.max_element() > limit {
            return Err(format!(
                "GPU device cannot render to the requested headless resolution {size} (limit {limit})"
            ));
        }
        let mut image = Image::new_uninit(
            Extent3d {
                width: size.x,
                height: size.y,
                depth_or_array_layers: 1,
            },
            TextureDimension::D2,
            // Match the portable LDR format Bevy uses internally for window targets.
            TextureFormat::Rgba8UnormSrgb,
            default(),
        );
        image.texture_descriptor.label = Some("mundus.main_view.output");
        image.texture_descriptor.usage =
            TextureUsages::RENDER_ATTACHMENT | TextureUsages::TEXTURE_BINDING;
        Ok(Self::Image {
            target: world.resource_mut::<Assets<Image>>().add(image),
            size,
        })
    }

    pub(crate) fn target(&self) -> RenderTarget {
        match self {
            Self::Window => RenderTarget::default(),
            Self::Image { target, .. } => RenderTarget::Image(target.clone().into()),
        }
    }

    pub(crate) fn screenshot(&self) -> Screenshot {
        Screenshot(self.target())
    }
}

/// Defer the target lookup with the other screenshot commands so captures can
/// attach their existing observers without passing the output through route state.
pub(crate) fn screenshot<'a>(commands: &'a mut Commands) -> bevy::ecs::system::EntityCommands<'a> {
    let mut entity = commands.spawn_empty();
    entity.queue(|mut entity: EntityWorldMut| {
        let screenshot = entity.world().resource::<MainViewOutput>().screenshot();
        entity.insert(screenshot);
    });
    entity
}

pub(crate) fn output_size(
    output: Option<&MainViewOutput>,
    window: Option<&Window>,
) -> Option<UVec2> {
    match output {
        Some(MainViewOutput::Image { size, .. }) => Some(*size),
        _ => window.map(Window::physical_size),
    }
}

/// Main-eye viewport before Bevy updates camera target information.
/// Installed Editor layout and its consumers use the same physical bounds.
#[derive(SystemParam)]
pub(crate) struct MainViewport<'w, 's> {
    output: Option<Res<'w, MainViewOutput>>,
    window: Query<'w, 's, (Entity, &'static Window), With<PrimaryWindow>>,
    workbench: Option<Res<'w, EditorViewport>>,
}

impl MainViewport<'_, '_> {
    pub(crate) fn output_size(&self) -> Option<UVec2> {
        output_size(
            self.output.as_deref(),
            self.window.single().ok().map(|(_, window)| window),
        )
    }

    pub(crate) fn size(&self) -> Option<UVec2> {
        self.editor_rect()
            .map(|rect| rect.size())
            .or_else(|| self.output_size())
    }

    pub(crate) fn editor_rect(&self) -> Option<URect> {
        self.workbench.as_ref()?.rect
    }

    pub(crate) fn editor_viewport(&self) -> Option<Viewport> {
        let rect = self.editor_rect()?;
        Some(Viewport {
            physical_position: rect.min,
            physical_size: rect.size(),
            ..default()
        })
    }

    pub(crate) fn editor_window(&self) -> Option<(Entity, &Window)> {
        self.workbench.as_ref()?;
        self.window.single().ok()
    }

    pub(crate) fn target(&self) -> RenderTarget {
        self.output
            .as_deref()
            .map_or_else(default, MainViewOutput::target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::RunSystemOnce;

    #[test]
    fn editor_viewport_aligns_dock_edges_to_output_pixels_at_fractional_scale() {
        use crate::editor::workbench::{DockSide, scene_rect};
        let resized = scene_rect(
            UVec2::new(1281, 841),
            1.25,
            Some((DockSide::Left, Some(325.))),
        );
        assert_eq!(resized.min, UVec2::new(406, 88));
        assert_eq!(resized.max, UVec2::new(1281, 841));
        let reversed = scene_rect(
            UVec2::new(1281, 841),
            1.25,
            Some((DockSide::Right, Some(325.))),
        );
        assert_eq!(reversed.min, UVec2::new(0, 88));
        assert_eq!(reversed.max, UVec2::new(875, 841));
        let hidden = scene_rect(UVec2::new(1281, 841), 1.25, None);
        assert_eq!(hidden.min, UVec2::new(0, 88));
        assert_eq!(hidden.max, UVec2::new(1281, 841));
        assert_eq!(
            scene_rect(UVec2::ONE, 2., Some((DockSide::Left, None))).size(),
            UVec2::ONE
        );
    }

    #[test]
    fn editor_authored_pixels_are_not_scaled_again_by_camera_update() {
        use bevy::{
            camera::PhysicalViewport,
            render::{camera::camera_system, texture::ManualTextureViews},
            window::{WindowCreated, WindowResized, WindowResolution, WindowScaleFactorChanged},
        };

        let mut app = App::new();
        app.add_message::<WindowCreated>()
            .add_message::<WindowResized>()
            .add_message::<WindowScaleFactorChanged>()
            .add_message::<AssetEvent<Image>>()
            .init_resource::<Assets<Image>>()
            .init_resource::<ManualTextureViews>()
            .add_systems(Update, camera_system);
        let world = app.world_mut();
        let window = world
            .spawn((
                Window {
                    resolution: WindowResolution::new(1000, 720),
                    ..default()
                },
                PrimaryWindow,
            ))
            .id();
        let first = Viewport {
            physical_position: UVec2::new(0, 70),
            physical_size: UVec2::new(700, 650),
            ..default()
        };
        let installed = world
            .spawn((
                Camera {
                    viewport: Some(first.clone()),
                    ..default()
                },
                RenderTarget::default(),
                Projection::default(),
                PhysicalViewport,
            ))
            .id();
        let ordinary = world
            .spawn((
                Camera {
                    viewport: Some(first),
                    ..default()
                },
                RenderTarget::default(),
                Projection::default(),
            ))
            .id();
        app.update();

        let world = app.world_mut();
        let mut window_entity = world.entity_mut(window);
        let mut window_settings = window_entity.get_mut::<Window>().unwrap();
        window_settings.resolution.set_scale_factor(1.25);
        window_settings
            .resolution
            .set_physical_resolution(1281, 841);
        let expected = crate::editor::workbench::scene_rect(
            UVec2::new(1281, 841),
            1.25,
            Some((crate::editor::workbench::DockSide::Left, Some(325.))),
        );
        world.get_mut::<Camera>(installed).unwrap().viewport = Some(Viewport {
            physical_position: expected.min,
            physical_size: expected.size(),
            ..default()
        });
        world.write_message(WindowScaleFactorChanged {
            window,
            scale_factor: 1.25,
        });
        app.update();

        let world = app.world();
        let camera = world.get::<Camera>(installed).unwrap();
        assert_eq!(camera.target_scaling_factor(), Some(1.25));
        assert_eq!(camera.physical_viewport_rect(), Some(expected));
        assert_eq!(
            world
                .get::<Camera>(ordinary)
                .unwrap()
                .physical_viewport_rect(),
            Some(
                URect::from_corners(UVec2::new(0, 87), UVec2::new(875, 899))
                    .intersect(URect::from_corners(UVec2::ZERO, UVec2::new(1281, 841)))
            )
        );
    }

    #[test]
    fn image_capture_uses_the_main_target_without_a_window() {
        let mut world = World::new();
        world.init_resource::<Assets<Image>>();
        let output = MainViewOutput::Image {
            target: world.resource::<Assets<Image>>().reserve_handle(),
            size: UVec2::new(960, 600),
        };
        world.insert_resource(output);
        world
            .run_system_once(|mut commands: Commands, viewport: MainViewport| {
                assert_eq!(viewport.size(), Some(UVec2::new(960, 600)));
                screenshot(&mut commands);
            })
            .unwrap();
        let image = world.resource::<MainViewOutput>().target();
        let mut screenshots = world.query::<&Screenshot>();
        assert_eq!(
            screenshots.single(&world).unwrap().0.as_image().unwrap(),
            image.as_image().unwrap(),
        );
        assert_eq!(world.query::<&Window>().iter(&world).count(), 0);
    }
}
