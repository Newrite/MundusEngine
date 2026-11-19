use mundus_world::Pose;
use std::{fs, path::Path};

const WINDOW: usize = 6;

#[derive(Clone, Copy)]
pub(super) struct Frame {
    /// One-based data row, excluding the header.
    pub row: usize,
    pub rotation_row: usize,
    pub pose: Pose,
}

fn nearest(track: &[Frame], x: f32) -> usize {
    track
        .iter()
        .enumerate()
        .min_by(|(_, a), (_, b)| {
            (a.pose.translation[0] - x)
                .abs()
                .total_cmp(&(b.pose.translation[0] - x).abs())
        })
        .unwrap()
        .0
}

pub(super) fn segments(file: &Path) -> Vec<(String, Vec<Frame>)> {
    let data = fs::read_to_string(file).unwrap();
    let mut lines = data.lines();
    let header: Vec<_> = lines.next().unwrap().split(',').collect();
    let col = |name: &str| header.iter().position(|h| *h == name).unwrap();
    let position = ["actual_x", "actual_y", "actual_z"].map(col);
    let rotation = ["actual_qx", "actual_qy", "actual_qz", "actual_qw"].map(col);
    let [before, guard, direction, space, ready] =
        ["before_x", "guard", "direction", "space", "room_ready"].map(col);
    let mut tracks: [Vec<Frame>; 2] = Default::default();
    for (i, line) in lines.enumerate() {
        let f: Vec<_> = line.split(',').collect();
        if f[guard] != "accepted" {
            continue;
        }
        assert_eq!(f[space], "exterior-stress");
        assert_eq!(f[ready], "true");
        let value = |column: usize| f[column].parse::<f32>().unwrap();
        let pose = Pose {
            translation: position.map(value),
            rotation: rotation.map(value),
        };
        let dx = pose.translation[0] - value(before);
        let leg = match f[direction] {
            "east" if dx > 0.0 => 0,
            "west" if dx < 0.0 => 1,
            _ => continue,
        };
        tracks[leg].push(Frame {
            row: i + 1,
            rotation_row: i + 1,
            pose,
        });
    }
    assert_eq!(tracks.iter().map(Vec::len).sum::<usize>(), 5947);
    let mut result = Vec::new();
    for (leg, tracks_here) in tracks.iter().enumerate() {
        let other = &tracks[1 - leg];
        let direction = ["east", "west"][leg];
        for (slice, x) in [
            ("low240", 240.),
            ("low420", 420.),
            ("low600", 600.),
            ("mid1024", 1024.),
            ("band1515", 1515.),
            ("band1843", 1843.),
            ("turn1907", 1907.),
            ("turn1921", 1921.),
            ("turn1935", 1935.),
        ] {
            let start = nearest(tracks_here, x).min(tracks_here.len() - WINDOW);
            let frames = tracks_here[start..start + WINDOW].to_vec();
            // The midpoint's stationary readback rows can interrupt accepted updates.
            // Reset experimental state at each segment; flags/rows record skipped Updates.
            let flipped = frames
                .iter()
                .map(|f| {
                    let source = other[nearest(other, f.pose.translation[0])];
                    Frame {
                        rotation_row: source.row,
                        pose: Pose {
                            rotation: source.pose.rotation,
                            ..f.pose
                        },
                        ..*f
                    }
                })
                .collect();
            result.push((format!("{direction}-{slice}-actual"), frames));
            result.push((format!("{direction}-{slice}-opposite"), flipped));
        }
    }
    result
}
