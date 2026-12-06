use bevy::{
    camera::{RenderTarget, visibility::RenderLayers},
    ecs::schedule::ScheduleLabel,
    prelude::*,
    render::render_resource::TextureFormat,
    window::{
        Monitor, MonitorSelection, PresentMode, PrimaryWindow, WindowCloseRequested,
        WindowPosition, WindowRef, WindowResizeConstraints, WindowResolution,
    },
};
use bevy_egui::{EguiContext, EguiInputSet, EguiSchedule, PrimaryEguiContext, egui};

use super::Tab;
use crate::main_view::MainViewOutput;

#[derive(ScheduleLabel, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RecordsContextPass;

#[derive(Component)]
pub(crate) struct RecordsContext;

#[derive(Debug, Clone, Copy)]
pub(in crate::editor) enum RecordsWindowCommand {
    Detach,
    Attach,
    Focus,
}

#[derive(Resource, Default)]
pub(crate) struct RecordsWindow {
    entities: Option<(Entity, Entity)>,
    command: Option<RecordsWindowCommand>,
    position: Option<IVec2>,
    size: Option<UVec2>,
}

impl RecordsWindow {
    pub(in crate::editor) fn detached(&self) -> bool {
        self.entities.is_some()
    }

    pub(in crate::editor) fn request(&mut self, command: RecordsWindowCommand) {
        self.command = Some(command);
    }

    pub(in crate::editor) fn window(&self) -> Option<Entity> {
        self.entities.map(|(window, _)| window)
    }
}

pub(crate) fn install(app: &mut App) {
    app.init_resource::<RecordsWindow>()
        .add_systems(PreUpdate, maintain.before(EguiInputSet::InitReading));
}

fn maintain(
    mut commands: Commands,
    mut state: ResMut<RecordsWindow>,
    mut tab: ResMut<Tab>,
    mut windows: ParamSet<(Query<&mut Window, With<PrimaryWindow>>, Query<&mut Window>)>,
    monitors: Query<&Monitor>,
    mut removed_monitors: RemovedComponents<Monitor>,
    mut close: MessageReader<WindowCloseRequested>,
    mut primary_context: Query<&mut EguiContext, With<PrimaryEguiContext>>,
    output: Option<Res<MainViewOutput>>,
    mut images: ResMut<Assets<Image>>,
) {
    let mut action = state.command.take();
    let mut closed = false;
    for event in close.read() {
        if Some(event.window) == state.window() {
            closed = true;
        }
    }
    let monitor_removed = removed_monitors.read().count() > 0;
    if let Some((window, camera)) = state.entities {
        let mut all_windows = windows.p1();
        if let Ok(mut live) = all_windows.get_mut(window) {
            if let WindowPosition::At(position) = live.position {
                state.position = Some(position);
                if monitor_removed
                    && !position_accessible(position, live.physical_width(), monitors.iter())
                {
                    live.position = WindowPosition::Centered(MonitorSelection::Primary);
                    state.position = None;
                }
            }
            state.size = Some(live.size().as_uvec2());
            if matches!(action, Some(RecordsWindowCommand::Focus)) {
                live.focused = true;
            }
        } else {
            closed = true;
        }
        if closed {
            action = Some(RecordsWindowCommand::Attach);
        }
        if matches!(action, Some(RecordsWindowCommand::Attach)) {
            commands.entity(camera).try_despawn();
            commands.entity(window).try_despawn();
            state.entities = None;
            *tab = Tab::Records;
            if let Ok(mut main) = windows.p0().single_mut() {
                main.focused = true;
            }
        }
        return;
    }
    if !matches!(action, Some(RecordsWindowCommand::Detach)) {
        return;
    }
    if let Ok(mut primary) = primary_context.single_mut() {
        let context = primary.get_mut();
        egui::Popup::close_all(context);
        context.memory_mut(|memory| {
            if let Some(id) = memory.focused() {
                memory.surrender_focus(id);
            }
        });
    }
    let size = state.size.unwrap_or(UVec2::new(1180, 760));
    let position = state
        .position
        .filter(|position| position_accessible(*position, size.x, monitors.iter()))
        .map_or(
            WindowPosition::Centered(MonitorSelection::Primary),
            WindowPosition::At,
        );
    let window = commands
        .spawn(Window {
            title: "Mundus · Records".into(),
            resolution: WindowResolution::new(size.x, size.y),
            resize_constraints: WindowResizeConstraints {
                min_width: 640.,
                min_height: 420.,
                ..default()
            },
            position,
            present_mode: PresentMode::AutoVsync,
            ..default()
        })
        .id();
    let target = if matches!(output.as_deref(), Some(MainViewOutput::Image { .. })) {
        // The installed headless proof runs the same window and workspace lifecycle
        // without creating a native surface.
        let image = Image::new_target_texture(size.x, size.y, TextureFormat::Rgba8UnormSrgb, None);
        RenderTarget::Image(images.add(image).into())
    } else {
        RenderTarget::Window(WindowRef::Entity(window))
    };
    let camera = commands
        .spawn((
            Camera2d,
            Camera {
                clear_color: Color::srgb_u8(26, 30, 33).into(),
                ..default()
            },
            target,
            RenderLayers::none(),
            Msaa::Off,
            RecordsContext,
            EguiSchedule::new(RecordsContextPass),
        ))
        .id();
    state.entities = Some((window, camera));
    if *tab == Tab::Records {
        *tab = Tab::World;
    }
}

// Keep enough of the title bar on one connected monitor to grab the window.
// Virtual-desktop coordinates are physical and can be negative.
fn position_accessible<'a>(
    position: IVec2,
    width: u32,
    monitors: impl Iterator<Item = &'a Monitor>,
) -> bool {
    monitors.into_iter().any(|monitor| {
        let min = monitor.physical_position;
        let max = min + monitor.physical_size().as_ivec2();
        let grab = (96. * monitor.scale_factor) as i32;
        let title = (24. * monitor.scale_factor) as i32;
        let overlap = (position.x + width as i32).min(max.x) - position.x.max(min.x);
        overlap >= grab && position.y >= min.y && position.y + title <= max.y
    })
}

#[cfg(test)]
mod tests {
    use bevy::window::{PrimaryMonitor, WindowPlugin};

    use super::*;
    use crate::render::MainEye;

    fn monitor(position: IVec2, scale: f64) -> Monitor {
        Monitor {
            name: None,
            physical_height: 1080,
            physical_width: 1920,
            physical_position: position,
            refresh_rate_millihertz: None,
            scale_factor: scale,
            video_modes: Vec::new(),
        }
    }

    #[test]
    fn detach_reuses_the_world_view_and_recovers_when_a_monitor_disappears() {
        let mut app = App::new();
        app.add_plugins(WindowPlugin::default())
            .init_resource::<Tab>()
            .init_resource::<Assets<Image>>();
        install(&mut app);
        let world = app.world_mut();
        let eye = world.spawn((MainEye, Camera3d::default())).id();
        world.spawn((PrimaryMonitor, monitor(IVec2::ZERO, 1.)));
        let secondary = world.spawn(monitor(IVec2::new(-1920, 0), 1.5)).id();
        let position = IVec2::new(-1680, 120);
        let mut window = world.resource_mut::<RecordsWindow>();
        window.position = Some(position);
        window.request(RecordsWindowCommand::Detach);
        *world.resource_mut::<Tab>() = Tab::Records;
        app.update();
        let world = app.world_mut();
        assert_eq!(*world.resource::<Tab>(), Tab::World);
        let (window, camera) = world.resource::<RecordsWindow>().entities.unwrap();
        assert!(world.get::<Camera2d>(camera).is_some());
        assert!(
            matches!(world.get::<RenderTarget>(camera), Some(RenderTarget::Window(WindowRef::Entity(target))) if *target == window)
        );
        assert_eq!(
            world.get::<Window>(window).unwrap().position,
            WindowPosition::At(position)
        );
        world.despawn(secondary);
        app.update();
        let world = app.world_mut();
        assert_eq!(
            world.get::<Window>(window).unwrap().position,
            WindowPosition::Centered(MonitorSelection::Primary)
        );
        world.write_message(WindowCloseRequested { window });
        app.update();
        let world = app.world_mut();
        assert_eq!(*world.resource::<Tab>(), Tab::Records);
        assert!(world.get_entity(window).is_err());
        assert!(world.get_entity(camera).is_err());
        assert_eq!(
            world
                .query_filtered::<Entity, With<Camera3d>>()
                .single(world)
                .unwrap(),
            eye
        );
        assert!(world.get::<MainEye>(eye).is_some());
    }

    #[test]
    fn egui_uses_each_native_target_scale_and_routes_text_to_its_window() {
        use bevy::{
            input::{
                ButtonState, InputPlugin,
                keyboard::{Key, KeyboardInput},
            },
            render::{camera::camera_system, texture::ManualTextureViews},
            shader::Shader,
            time::TimePlugin,
        };
        use bevy_egui::{
            EguiGlobalSettings, EguiPlugin, EguiPrimaryContextPass, input::EguiInputEvent,
        };

        let mut app = App::new();
        app.init_resource::<Tab>()
            .init_resource::<Assets<Image>>()
            .init_resource::<Assets<Shader>>()
            .init_resource::<ManualTextureViews>()
            .add_message::<AssetEvent<Image>>()
            .add_plugins((
                TimePlugin,
                WindowPlugin::default(),
                InputPlugin,
                EguiPlugin::default(),
            ))
            .add_systems(Update, camera_system)
            .add_systems(EguiPrimaryContextPass, || {})
            .add_systems(RecordsContextPass, || {});
        install(&mut app);
        let world = app.world_mut();
        world
            .resource_mut::<EguiGlobalSettings>()
            .auto_create_primary_context = false;
        let main = world
            .spawn((Camera2d, RenderTarget::default(), PrimaryEguiContext))
            .id();
        world
            .resource_mut::<RecordsWindow>()
            .request(RecordsWindowCommand::Detach);
        app.update();

        let world = app.world_mut();
        let (window, camera) = world.resource::<RecordsWindow>().entities.unwrap();
        world
            .get_mut::<Window>(window)
            .unwrap()
            .resolution
            .set_scale_factor(1.5);
        world.write_message(bevy::window::WindowScaleFactorChanged {
            window,
            scale_factor: 1.5,
        });
        let primary = world
            .query_filtered::<Entity, With<PrimaryWindow>>()
            .single(world)
            .unwrap();
        world.get_mut::<Window>(primary).unwrap().focused = false;
        app.update();
        assert_eq!(
            app.world()
                .get::<Camera>(main)
                .unwrap()
                .target_scaling_factor(),
            Some(1.)
        );
        assert_eq!(
            app.world()
                .get::<Camera>(camera)
                .unwrap()
                .target_scaling_factor(),
            Some(1.5)
        );

        let key = KeyboardInput {
            key_code: KeyCode::KeyW,
            logical_key: Key::Character("w".into()),
            text: Some("w".into()),
            state: ButtonState::Pressed,
            repeat: false,
            window,
        };
        app.world_mut().write_message(key.clone());
        app.world_mut()
            .write_message(bevy::window::WindowEvent::from(key));
        app.update();
        let input = app.world().resource::<Messages<EguiInputEvent>>();
        let text = input.iter_current_update_messages().filter_map(|event| {
            matches!(&event.event, egui::Event::Text(value) if value == "w")
                .then_some(event.context)
        });
        assert_eq!(text.collect::<Vec<_>>(), vec![camera]);
    }
}
