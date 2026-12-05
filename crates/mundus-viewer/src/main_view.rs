use bevy::{
    camera::RenderTarget,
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

/// Full main-eye viewport before Bevy updates camera target information.
/// Windowed apps need the window's current physical size during resize.
#[derive(SystemParam)]
pub(crate) struct MainViewport<'w, 's> {
    output: Option<Res<'w, MainViewOutput>>,
    window: Query<'w, 's, &'static Window, With<PrimaryWindow>>,
}

impl MainViewport<'_, '_> {
    pub(crate) fn size(&self) -> Option<UVec2> {
        match self.output.as_deref() {
            Some(MainViewOutput::Image { size, .. }) => Some(*size),
            _ => self.window.single().ok().map(Window::physical_size),
        }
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
