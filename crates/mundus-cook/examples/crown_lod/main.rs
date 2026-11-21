//! Generate a paired Coastal crown LOD overlay, retaining and checking all old tiers.
//! Run with DCC_DIR BASE_PACK MUNDUS_COOK_EXE NEW_OUTPUT_DIR.
mod cards;
mod raster;
use glam::DVec3;
use mundus_vfs::{Mount, Vfs, publish};
use mundus_world::{BaseAlpha, BaseGeometry, MeshAsset, MeshGeometry, WORLD_INDEX_KEY, WorldIndex};
use serde_json::{Value, json};
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
fn write(dir: &Path, key: &str, data: &[u8]) -> Result<()> {
    let p = dir.join(key);
    fs::create_dir_all(p.parent().ok_or("invalid output path")?)?;
    fs::write(p, data)?;
    Ok(())
}
fn hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}
fn mesh<'a>(index: &'a WorldIndex, id: &str) -> Result<&'a MeshAsset> {
    index
        .meshes
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(|| format!("missing mesh {id}").into())
}
fn tier(d: &MeshAsset, bytes: &[u8], level: usize) -> Result<MeshGeometry> {
    let r = d.range(level).ok_or("missing tier")?;
    Ok(d.decode_lod(level, &bytes[r.start as usize..r.end as usize])?)
}

// Independently sample vertices and face centroids in both directions. For a
// point outside the projected triangle the closest point lies on an edge.
fn squared_distance(p: DVec3, t: [DVec3; 3]) -> f64 {
    let [a, b, c] = t;
    let n = (b - a).cross(c - a);
    let edges = [(a, b), (b, c), (c, a)];
    if n.length_squared() > 0.0
        && edges
            .iter()
            .all(|&(u, v)| (v - u).cross(p - u).dot(n) >= 0.0)
    {
        return (p - a).dot(n).powi(2) / n.length_squared();
    }
    edges
        .into_iter()
        .map(|(u, v)| {
            let ab = v - u;
            let k = if ab.length_squared() == 0.0 {
                0.0
            } else {
                ((p - u).dot(ab) / ab.length_squared()).clamp(0.0, 1.0)
            };
            p.distance_squared(u + ab * k)
        })
        .fold(f64::INFINITY, f64::min)
}
struct Node {
    lo: DVec3,
    hi: DVec3,
    faces: std::ops::Range<usize>,
    children: Option<Box<[Node; 2]>>,
}
impl Node {
    fn build(tris: &mut [[DVec3; 3]], start: usize) -> Self {
        let lo = tris
            .iter()
            .flatten()
            .copied()
            .fold(DVec3::splat(f64::INFINITY), DVec3::min);
        let hi = tris
            .iter()
            .flatten()
            .copied()
            .fold(DVec3::splat(f64::NEG_INFINITY), DVec3::max);
        let faces = start..start + tris.len();
        let children = (tris.len() > 8).then(|| {
            let axis = (hi - lo).max_position();
            let metric = |t: &[DVec3; 3]| t[0][axis] + t[1][axis] + t[2][axis];
            let middle = tris.len() / 2;
            tris.select_nth_unstable_by(middle, |a, b| metric(a).total_cmp(&metric(b)));
            let (a, b) = tris.split_at_mut(middle);
            Box::new([Self::build(a, start), Self::build(b, start + middle)])
        });
        Self {
            lo,
            hi,
            faces,
            children,
        }
    }
    fn distance(&self, p: DVec3) -> f64 {
        p.distance_squared(p.clamp(self.lo, self.hi))
    }
    fn nearest(&self, tris: &[[DVec3; 3]], p: DVec3, best: &mut f64) {
        if self.distance(p) >= *best {
            return;
        }
        if let Some(kids) = &self.children {
            let first = usize::from(kids[0].distance(p) > kids[1].distance(p));
            kids[first].nearest(tris, p, best);
            kids[1 - first].nearest(tris, p, best);
        } else {
            for t in &tris[self.faces.clone()] {
                *best = best.min(squared_distance(p, *t));
            }
        }
    }
}
fn structural(reference: &MeshGeometry, lod: &MeshGeometry) -> f64 {
    fn faces(g: &MeshGeometry) -> Vec<[DVec3; 3]> {
        g.indices
            .as_chunks::<3>()
            .0
            .iter()
            .map(|t| t.map(|i| DVec3::from(g.vertices[i as usize].position.map(f64::from))))
            .collect()
    }
    fn directed(a: &[[DVec3; 3]], b: &mut [[DVec3; 3]]) -> f64 {
        let tree = Node::build(b, 0);
        a.iter()
            .flat_map(|&[a, b, c]| [a, b, c, (a + b + c) / 3.0])
            .map(|p| {
                let mut best = f64::INFINITY;
                tree.nearest(b, p, &mut best);
                best
            })
            .fold(0.0, f64::max)
            .sqrt()
    }
    let mut a = faces(reference);
    let mut b = faces(lod);
    directed(&a, &mut b).max(directed(&b, &mut a))
}

fn process(
    species: &str,
    dcc: &Path,
    base: &Vfs,
    index: &WorldIndex,
    cook: &Path,
    stage: &Path,
) -> Result<(MeshAsset, Value)> {
    let name = format!("{species}-crown");
    let old = mesh(index, &name)?;
    let full = base.read(&old.key)?;
    let leaf = index
        .base_objects
        .iter()
        .find(|b| b.id == name)
        .ok_or("missing crown base object")?;
    let BaseAlpha::Mask { cutoff } = leaf.alpha else {
        return Err("crown requires alpha mask".into());
    };
    if !matches!(&leaf.geometry,BaseGeometry::Mesh{mesh} if mesh==&name) {
        return Err("unexpected crown binding".into());
    }
    let texture = index
        .textures
        .iter()
        .find(|t| Some(&t.id) == leaf.base_color_texture.as_ref())
        .ok_or("missing texture")?;
    let rgba = base.read(&texture.key)?;
    let alpha = raster::Alpha::new(texture, &rgba, cutoff)?;
    let stem_id = format!("{species}-trunk");
    let stem = mesh(index, &stem_id)?;
    let stem_base = index
        .base_objects
        .iter()
        .find(|b| b.id == stem_id)
        .ok_or("missing stem base")?;
    if !stem_base.alpha.is_opaque()
        || !matches!(&stem_base.geometry,BaseGeometry::Mesh{mesh} if mesh==&stem_id)
    {
        return Err("unexpected stem binding".into());
    }
    let stem_bytes = base.read(&stem.key)?;
    let src = fs::read(dcc.join("meshes").join(format!("{name}.json")))?;
    let mut document: Value = serde_json::from_slice(&src)?;
    if document["id"] != name
        || document["key"] != old.key
        || !document["lod_targets"]
            .as_array()
            .is_some_and(Vec::is_empty)
    {
        return Err("DCC source disagrees with mounted crown".into());
    }
    let detailed: MeshGeometry = serde_json::from_value(document["geometry"].clone())?;
    detailed.validate(&old.bounds)?;
    let (candidate, certified, max_normal_angle) = cards::flatten(&detailed)?;
    candidate.validate(&old.bounds)?;
    document["authored_lods"]
        .as_array_mut()
        .ok_or("missing authored tiers")?
        .insert(0, json!({"geometry":candidate,"error":certified}));
    let source = stage.join(format!("{name}.json"));
    fs::write(&source, serde_json::to_vec(&document)?)?;
    let cooked = stage.join(&name);
    if !Command::new(cook)
        .arg("mesh")
        .arg(&source)
        .arg(&cooked)
        .status()?
        .success()
    {
        return Err("mundus-cook mesh failed".into());
    }
    let new: MeshAsset = serde_json::from_slice(&fs::read(cooked.join("mesh.json"))?)?;
    new.validate()?;
    let payload = fs::read(cooked.join("payload").join(&new.key))?;
    if new.bounds != old.bounds
        || new.id != old.id
        || new.key != old.key
        || new.skin != old.skin
        || new.lods.len() != old.lods.len() + 1
        || new.byte_len() != Some(payload.len() as u64)
    {
        return Err("cooked product changed frozen descriptor contract".into());
    }
    let mut hashes = Vec::new();
    for (i, d) in old.lods.iter().enumerate() {
        let j = if i == 0 { 0 } else { i + 1 };
        let r = old.range(i).unwrap();
        let s = new.range(j).unwrap();
        let original = &full[r.start as usize..r.end as usize];
        let recooked = &payload[s.start as usize..s.end as usize];
        if d != &new.lods[j] || original != recooked {
            return Err(format!("{name}: changed old tier {i}").into());
        }
        hashes.push(json!({"old":i,"new":j,"size":original.len(),"blake3":hash(original)}));
    }
    let reference = tier(old, &full, 0)?;
    let previous = tier(old, &full, 1)?;
    let new_geom = tier(&new, &payload, 1)?;
    let measured_old = structural(&reference, &previous);
    let measured_new = structural(&reference, &new_geom);
    if !(measured_new <= f64::from(certified) && f64::from(certified) < measured_old) {
        return Err("candidate has no demonstrated structural error reduction".into());
    }
    let (s0, s1) = (tier(stem, &stem_bytes, 0)?, tier(stem, &stem_bytes, 1)?);
    raster::gallery(
        [&reference, &previous, &new_geom],
        [&s0, &s1],
        &alpha,
        &stage.join(format!("{name}-silhouettes.png")),
    )?;
    let observations = raster::audit([&reference, &previous, &new_geom], [&s0, &s1], &alpha);
    raster::regressions(
        [&reference, &previous, &new_geom],
        [&s0, &s1],
        &alpha,
        &observations,
        &stage.join(format!("{name}-weaker-views.png")),
    )?;
    let mut summary = Vec::new();
    for pixels in [4, 8, 16, 32] {
        for sampling in ["mip0", "trilinear"] {
            let mut score = Vec::new();
            for lod in ["old_lod1", "new_lod1"] {
                let rows: Vec<_> = observations
                    .iter()
                    .filter(|r| r.sampling == sampling && r.pixels == pixels && r.lod == lod)
                    .collect();
                let aggregate = |f: fn(&raster::Observation) -> raster::Mask| {
                    let mut t = raster::Mask::default();
                    let mut worst = 1.0_f64;
                    let mut defined = 0;
                    for row in &rows {
                        let s = f(row);
                        t.intersection += s.intersection;
                        t.union += s.union;
                        t.reference_samples += s.reference_samples;
                        t.compared_samples += s.compared_samples;
                        if let Some(iou) = s.iou() {
                            worst = worst.min(iou);
                            defined += 1;
                        }
                    }
                    json!({"iou":t.iou(),"worst_view_iou":(defined>0).then_some(worst),"nonempty_view_pairs":defined,
                    "reference_coverage_px":t.reference_samples as f64/(raster::SS*raster::SS) as f64,
                    "compared_coverage_px":t.compared_samples as f64/(raster::SS*raster::SS) as f64})
                };
                let solid_reference = rows
                    .iter()
                    .map(|r| r.solid_reference_samples)
                    .sum::<usize>();
                let solid_compared = rows.iter().map(|r| r.solid_compared_samples).sum::<usize>();
                let flat_ratio =
                    |covered: u64, solid: usize| (solid > 0).then(|| covered as f64 / solid as f64);
                score.push(json!({"lod":lod,"reference_alpha_fraction_of_solid_cards":flat_ratio(rows.iter().map(|r|r.crown.reference_samples).sum(),solid_reference),
                    "compared_alpha_fraction_of_solid_cards":flat_ratio(rows.iter().map(|r|r.crown.compared_samples).sum(),solid_compared),"crown":aggregate(|r|r.crown),"tree_lod0_stem":aggregate(|r|r.tree_lod0_stem),
                "tree_lod1_stem":aggregate(|r|r.tree_lod1_stem),"visible_lod0_stem":aggregate(|r|r.visible_lod0_stem),
                "visible_lod1_stem":aggregate(|r|r.visible_lod1_stem)}));
            }
            summary.push(json!({"pixels":pixels,"sampling":sampling,"comparison":score}));
        }
    }
    write(&stage.join("A"), &old.key, &full)?;
    write(&stage.join("B"), &new.key, &payload)?;
    let report = json!({"species":species,"input_dcc_blake3":hash(&src),"stem_blake3":hash(&stem_bytes),"texture_blake3":hash(&rgba),
        "max_front_normal_change_deg":max_normal_angle,"max_corner_displacement_m":0.0,"source_alpha_cutoff":cutoff,"atlas_occupancy_by_mip":alpha.flat_occupancy(),"source_cards":detailed.indices.len()/24,
        "old_descriptor":old,"new_descriptor":new,"frozen_tiers":hashes,"baseline_payload_blake3":hash(&full),"candidate_payload_blake3":hash(&payload),
        "local_meters":{"old_descriptor":old.lods[1].error,"new_certified_equal_uv":certified,"old_sampled_surface_distance":measured_old,"new_sampled_surface_distance":measured_new},
        "summary":summary,"observations":observations});
    Ok((new, report))
}

fn main() -> Result<()> {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [dcc, pack, cook, out] = args.as_slice() else {
        return Err("usage: crown_lod DCC_DIR BASE_PACK MUNDUS_COOK_EXE NEW_OUTPUT_DIR".into());
    };
    if out.exists() {
        return Err("output exists; choose a fresh evidence directory".into());
    }
    let parent = out.parent().ok_or("missing output parent")?;
    fs::create_dir_all(parent)?;
    let stage = tempfile::tempdir_in(parent)?;
    let dir = stage.path();
    let base_mount = Mount::packed(pack)?;
    let base = Vfs::new(vec![base_mount.clone()]);
    let raw = base.read(WORLD_INDEX_KEY)?;
    let old = WorldIndex::from_bytes(&raw)?;
    let mut index = old.clone();
    let mut reports = Vec::new();
    for species in ["valley-oak", "coast-spruce"] {
        let (d, r) = process(species, dcc, &base, &old, cook, dir)?;
        let slot = index
            .meshes
            .iter()
            .position(|m| m.id == d.id)
            .ok_or("missing slot")?;
        index.meshes[slot] = d;
        reports.push(r);
    }
    write(&dir.join("A"), WORLD_INDEX_KEY, &raw)?;
    write(
        &dir.join("B"),
        WORLD_INDEX_KEY,
        &serde_json::to_vec(&index)?,
    )?;
    for (label, expected) in [("A", &old), ("B", &index)] {
        let loose = dir.join(label);
        let pack = dir.join(format!("{label}-pack"));
        publish(&Vfs::new(vec![Mount::loose(&loose)?]), &pack)?;
        let mounts = Vfs::new(vec![base_mount.clone(), Mount::packed(&pack)?]);
        if WorldIndex::from_bytes(&mounts.read(WORLD_INDEX_KEY)?)? != *expected {
            return Err("remounted index mismatch".into());
        }
        for id in ["valley-oak-crown", "coast-spruce-crown"] {
            let d = mesh(expected, id)?;
            let bytes = mounts.read(&d.key)?;
            if bytes != fs::read(loose.join(&d.key))? {
                return Err("remounted mesh mismatch".into());
            }
            for i in 0..d.lods.len() {
                tier(d, &bytes, i)?;
            }
        }
    }
    fs::write(
        dir.join("report.json"),
        serde_json::to_vec_pretty(
            &json!({"base_active_index_blake3":hash(&fs::read(pack.join("active.idx"))?),"base_world_index_blake3":hash(&raw),"assets":reports}),
        )?,
    )?;
    fs::rename(dir, out)?;
    Ok(())
}
