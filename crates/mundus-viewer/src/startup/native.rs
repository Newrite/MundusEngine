use std::time::Instant;

use windows::{
    Win32::{
        Foundation::HWND,
        System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        UI::WindowsAndMessaging::{
            CW_USEDEFAULT, CreateWindowExW, DestroyWindow, DispatchMessageW, IsWindow, MSG,
            PM_REMOVE, PeekMessageW, SetWindowTextW, TranslateMessage, WS_CAPTION, WS_EX_APPWINDOW,
            WS_OVERLAPPED, WS_SYSMENU, WS_VISIBLE,
        },
    },
    core::{PCWSTR, w},
};

use super::{Stage, Timeline};

pub(super) struct LoadingShell {
    window: HWND,
    stage: Stage,
}

impl LoadingShell {
    pub(super) fn open(timeline: &Timeline) -> Option<Self> {
        // SAFETY: The built-in STATIC class needs no application callback or
        // borrowed data. The handle stays on this thread until destruction.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_APPWINDOW,
                w!("STATIC"),
                w!("Mundus · Resolving world content"),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                420,
                96,
                None,
                None,
                None,
                None,
            )
        }
        .ok()?;
        if timeline.detailed {
            eprintln!(
                "mundus_startup event=native_cover_created elapsed_us={} hwnd={:p}",
                timeline.elapsed_us(Instant::now()),
                window.0,
            );
        }
        Some(Self {
            window,
            stage: Stage::EffectiveContent,
        })
    }

    pub(super) fn update(&mut self, stage: Stage) -> bool {
        let mut message = MSG::default();
        // SAFETY: This thread owns the window and initializes each message
        // before dispatch. Window text is copied during SetWindowTextW.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if !IsWindow(Some(self.window)).as_bool() {
                return false;
            }
            if self.stage != stage {
                self.stage = stage;
                let caption = match stage {
                    Stage::TerrainPreparation => "Mundus · Preparing terrain",
                    Stage::FarGeometryPreparation => "Mundus · Preparing forest geometry",
                    Stage::PlacementPreparation => "Mundus · Preparing placements",
                    Stage::CacheValidation => "Mundus · Checking prepared data",
                    Stage::Generation => "Mundus · Preparing world data",
                    Stage::Publication => "Mundus · Publishing prepared world",
                    _ => "Mundus · Loading world",
                };
                let title: Vec<u16> = caption.encode_utf16().chain([0]).collect();
                let _ = SetWindowTextW(self.window, PCWSTR(title.as_ptr()));
            }
        }
        true
    }
}

impl Drop for LoadingShell {
    fn drop(&mut self) {
        // SAFETY: The window is created and dropped on the same thread.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

pub(super) fn clock_anchor(origin: Instant) {
    let mut frequency = 0;
    let mut counter = 0;
    let before = origin.elapsed().as_micros();
    // SAFETY: Both functions write to live aligned i64 values on this stack.
    let valid = unsafe {
        QueryPerformanceCounter(&mut counter).is_ok()
            && QueryPerformanceFrequency(&mut frequency).is_ok()
    };
    if valid {
        eprintln!(
            "mundus_startup event=clock_anchor qpc={counter} qpc_hz={frequency} before_us={before} after_us={}",
            origin.elapsed().as_micros(),
        );
    }
}
