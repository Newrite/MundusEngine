/// Only valid inside one certified bin, between stock fallbacks.
pub(super) struct BoundBin<Id>(Option<(Id, Id)>);

pub(super) struct Changes {
    pub common: bool,
    pub model: bool,
    pub material: bool,
}

impl<Id: Copy + Eq> BoundBin<Id> {
    pub(super) fn new() -> Self {
        Self(None)
    }

    pub(super) fn stock(&mut self) {
        self.0 = None;
    }

    pub(super) fn accept(&mut self, model: Id, material: Id) -> Changes {
        let previous = self.0.replace((model, material));
        Changes {
            common: previous.is_none(),
            model: previous.is_none_or(|(m, _)| m != model),
            material: previous.is_none_or(|(_, m)| m != material),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_page_and_material_change_independently_before_their_draw() {
        let mut bin = BoundBin::new();
        let changes: Vec<_> = [(1, 6), (1, 6), (1, 7), (2, 7), (3, 8)]
            .into_iter()
            .map(|(model, material)| {
                let c = bin.accept(model, material);
                (c.common, c.model, c.material)
            })
            .collect();
        assert_eq!(
            changes,
            [
                (true, true, true),
                (false, false, false),
                (false, false, true),
                (false, true, false),
                (false, true, true)
            ]
        );
    }

    #[test]
    fn an_interleaved_stock_draw_rebinds_all_inputs_even_when_ids_match_the_previous_packet() {
        let mut bin = BoundBin::new();
        let mut events = Vec::new();
        for (ordinal, fast) in [true, true, false, true, false, false, true]
            .into_iter()
            .enumerate()
        {
            if fast {
                let c = bin.accept(3, 8);
                if c.common {
                    assert!(c.model && c.material);
                    events.push(("bind", ordinal));
                }
                events.push(("draw", ordinal));
            } else {
                events.push(("stock", ordinal));
                bin.stock();
            }
        }
        assert_eq!(
            events,
            [
                ("bind", 0),
                ("draw", 0),
                ("draw", 1),
                ("stock", 2),
                ("bind", 3),
                ("draw", 3),
                ("stock", 4),
                ("stock", 5),
                ("bind", 6),
                ("draw", 6)
            ]
        );
    }
}
