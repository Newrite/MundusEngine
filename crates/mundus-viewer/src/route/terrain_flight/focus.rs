use super::*;
use bevy::{
    ecs::system::SystemParam,
    window::PrimaryWindow,
    winit::{UpdateMode, WinitSettings},
};

#[derive(SystemParam)]
pub(crate) struct WindowState<'w, 's> {
    windows: Query<'w, 's, (&'static Window, Has<PrimaryWindow>)>,
    settings: Option<Res<'w, WinitSettings>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    primary_focused: Option<bool>,
    app_focused: bool,
    update_mode: Option<UpdateMode>,
    foreground_pid: Option<u32>,
}

impl WindowState<'_, '_> {
    fn sample(&self) -> Sample {
        let mut primary_focused = None;
        let mut app_focused = false;
        for (window, primary) in &self.windows {
            if primary {
                primary_focused = Some(window.focused);
            }
            app_focused |= window.focused;
        }
        Sample {
            primary_focused,
            app_focused,
            update_mode: self
                .settings
                .as_ref()
                .map(|settings| settings.update_mode(app_focused)),
            foreground_pid: primary_focused.and_then(|_| foreground_pid()),
        }
    }
}

pub(super) struct Trace {
    file: BufWriter<File>,
    previous: Option<Sample>,
}

impl Trace {
    pub(super) fn new(directory: &Path) -> io::Result<Self> {
        let mut file = BufWriter::new(File::create(directory.join("window_focus.csv"))?);
        writeln!(
            file,
            "elapsed_ms,flight_row,primary_focused,app_focused,update_mode,wait_ns,react_to_device_events,react_to_user_events,react_to_window_events,foreground_pid"
        )?;
        Ok(Self {
            file,
            previous: None,
        })
    }

    pub(super) fn record(&mut self, state: &WindowState, elapsed: f64, row: u64) -> io::Result<()> {
        self.write_sample(state.sample(), elapsed, row)
    }

    fn write_sample(&mut self, sample: Sample, elapsed: f64, row: u64) -> io::Result<()> {
        if self.previous == Some(sample) {
            return Ok(());
        }
        write!(self.file, "{elapsed:.3},{row},")?;
        if let Some(focused) = sample.primary_focused {
            write!(self.file, "{focused}")?;
        }
        write!(self.file, ",{},", sample.app_focused)?;
        match sample.update_mode {
            Some(UpdateMode::Continuous) => write!(self.file, "continuous,,,,,")?,
            Some(UpdateMode::Reactive {
                wait,
                react_to_device_events,
                react_to_user_events,
                react_to_window_events,
            }) => {
                write!(
                    self.file,
                    "reactive,{},{react_to_device_events},{react_to_user_events},{react_to_window_events},",
                    wait.as_nanos()
                )?;
            }
            None => write!(self.file, ",,,,,")?,
        }
        if let Some(pid) = sample.foreground_pid {
            write!(self.file, "{pid}")?;
        }
        writeln!(self.file)?;
        self.file.flush()?;
        self.previous = Some(sample);
        Ok(())
    }

    pub(super) fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(windows)]
fn foreground_pid() -> Option<u32> {
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

    let mut pid = 0;
    // SAFETY: The foreground handle is only passed back to the OS, which can
    // reject it if the window has closed. The optional output points to a live u32.
    unsafe {
        let window = GetForegroundWindow();
        if !window.0.is_null() && GetWindowThreadProcessId(window, Some(&mut pid)) != 0 {
            return Some(pid);
        }
    }
    None
}

#[cfg(not(windows))]
fn foreground_pid() -> Option<u32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::ecs::system::SystemState;

    #[test]
    fn records_focus_and_pacing_together_even_when_the_foreground_pid_is_unchanged() {
        let mut world = World::new();
        world.insert_resource(WinitSettings::game());
        let primary = world
            .spawn((
                Window {
                    focused: true,
                    ..default()
                },
                PrimaryWindow,
            ))
            .id();
        let mut state = SystemState::<WindowState>::new(&mut world);
        let focused = state.get(&world).unwrap().sample();
        assert_eq!(focused.primary_focused, Some(true));
        assert_eq!(focused.update_mode, Some(UpdateMode::Continuous));

        world.get_mut::<Window>(primary).unwrap().focused = false;
        let unfocused = state.get(&world).unwrap().sample();
        assert_eq!(unfocused.primary_focused, Some(false));
        assert_eq!(
            unfocused.update_mode,
            Some(UpdateMode::reactive_low_power(Duration::from_secs_f64(
                1. / 60.
            )))
        );

        let directory = tempfile::tempdir().unwrap();
        let mut trace = Trace::new(directory.path()).unwrap();
        for (row, state) in [(1, focused), (2, focused), (3, unfocused)] {
            trace
                .write_sample(
                    Sample {
                        foreground_pid: Some(789),
                        ..state
                    },
                    row as f64,
                    row,
                )
                .unwrap();
        }
        trace.flush().unwrap();
        let csv = fs::read_to_string(directory.path().join("window_focus.csv")).unwrap();
        let rows: Vec<_> = csv.lines().skip(1).collect();
        let wait = Duration::from_secs_f64(1. / 60.).as_nanos();
        let changed = format!("3.000,3,false,false,reactive,{wait},false,true,true,789");
        assert_eq!(
            rows,
            ["1.000,1,true,true,continuous,,,,,789", changed.as_str()]
        );
    }
}
