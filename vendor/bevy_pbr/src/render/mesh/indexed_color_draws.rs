//! Optional ledger of successful direct indexed DrawMesh commands for one eye.

use super::{AssetId, Entity, MainEntity, Mesh, Resource};
use std::sync::Mutex;

pub struct IndexedColorDraw {
    pub representative: MainEntity,
    pub source: AssetId<Mesh>,
    pub mesh: AssetId<Mesh>,
    /// Opaque/mask pairs in early prepass, deferred, then forward order.
    pub phase: usize,
    pub count: u32,
    pub instances: u32,
    pub triangle_list: bool,
}

#[derive(Default, Resource)]
pub struct IndexedColorDraws {
    eye: Option<Entity>,
    draws: Mutex<Vec<IndexedColorDraw>>,
}

impl IndexedColorDraws {
    pub fn begin(&mut self, eye: Option<Entity>) {
        self.eye = eye;
        self.draws.get_mut().unwrap().clear();
    }

    pub fn eye(&self) -> Option<Entity> {
        self.eye
    }

    pub(super) fn record(&self, draw: IndexedColorDraw) {
        self.draws.lock().unwrap().push(draw);
    }

    pub fn finish(&mut self) -> Vec<IndexedColorDraw> {
        self.eye = None;
        std::mem::take(self.draws.get_mut().unwrap())
    }
}
