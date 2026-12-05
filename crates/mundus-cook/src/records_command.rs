use std::{
    env,
    error::Error,
    fs, io,
    path::{Path, PathBuf},
};

use mundus_cook::placement_input::PlacementSectionMount;
use mundus_cook::records::installation::{
    DEFAULT_PROFILE, GameRoot, InstalledProfile, MANIFEST, MANIFEST_VERSION, PROFILE_VERSION,
    PackageManifest, PackedInputs, Profile, at, atomic_write, descriptor_registry, read,
    write_json,
};
use mundus_cook::terrain_input::{SECTION_KEY as TERRAIN_SECTION_KEY, TerrainSectionMount};
use mundus_records::{
    Registry, Schema, SchemaImport, authoring, mrec, parse_schema_file, render_schema_file,
    storage::{
        InstalledInput, PackageDocument, RecordStore, StorageError,
        check_packed_publication_history, publish_package_file,
    },
};

use mundus_vfs::{Mount, ResourceFingerprint};
use mundus_world::records_native::spatial::{SpatialDefinitions, WORLD_SCHEMA};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub(super) fn handles(command: &Path) -> bool {
    matches!(
        command.to_str(),
        Some(
            "records-install"
                | "records-cook"
                | "records-compile"
                | "records-inspect"
                | "records-verify"
                | "records-schemas"
                | "records-export"
        )
    )
}

pub(super) fn run(command: &Path, args: &[PathBuf]) -> Result<()> {
    match (command.to_str().unwrap_or_default(), args) {
        ("records-cook", [root, source]) => recook(root, source, None),
        ("records-cook", [root, source, layer]) => recook(root, source, Some(layer)),
        ("records-install", [root, source]) => install(root, source, None),
        ("records-install", [root, source, example_mod]) => install(root, source, Some(example_mod)),
        ("records-compile", [root, package, source]) => {
            let root = GameRoot::resolve(Some(root))?;
            let source = kdl_path(&root, source)?;
            let document = authoring::parse(&fs::read_to_string(&source)?)
                .map_err(|error| at(&source, error))?;
            compile(&root, package, document)
        }
        ("records-inspect", [root, package]) => read_package(root, package, PackageAction::Inspect),
        ("records-verify", [root, package]) => read_package(root, package, PackageAction::Verify),
        ("records-export", [root, package, output]) => {
            read_package(root, package, PackageAction::Export(output))
        }
        ("records-schemas", [root, package, output]) => {
            read_package(root, package, PackageAction::Schemas(output))
        }
        _ => Err(concat!(
            "usage: mundus-cook records-install <GameRoot> <PortalLabAuthoringDir> [ExampleModAuthoringDir]\n",
            "       mundus-cook records-cook <GameRoot> <PortalLabAuthoringDir> [UserWorldLayer]\n",
            "       mundus-cook records-compile <GameRoot> <PackageDir> <Source.kdl>\n",
            "       mundus-cook records-inspect|records-verify <GameRoot> <PackageDir>\n",
            "       mundus-cook records-export|records-schemas <GameRoot> <PackageDir> <Output.kdl>",
        ).into()),
    }
}

enum PackageAction<'a> {
    Inspect,
    Verify,
    Export(&'a Path),
    Schemas(&'a Path),
}

type SchemaFile = (Vec<Schema>, Vec<SchemaImport>);

fn sidecars(dir: &Path, manifest: &PackageManifest) -> Result<SchemaFile> {
    let mut schemas = Vec::new();
    let mut imports = Vec::new();
    for path in &manifest.schemas {
        let path = manifest.schema_path(dir, path)?;
        let (new_schemas, new_imports) =
            parse_schema_file(&manifest.id, &fs::read_to_string(&path)?)
                .map_err(|error| at(&path, error))?;
        schemas.extend(new_schemas);
        imports.extend(new_imports);
    }
    schemas.sort_by(|left, right| left.id.cmp(&right.id));
    imports.sort_by(|left, right| left.id.cmp(&right.id));
    // Multiple schema files can share the same exact import.
    imports.dedup();
    Ok((schemas, imports))
}

fn read_package(root: &Path, package: &Path, action: PackageAction<'_>) -> Result<()> {
    let root = GameRoot::resolve(Some(root))?;
    let package = root.package_dir(package)?;
    let manifest = PackageManifest::read(&package)?;
    let path = manifest.records_path(&package)?;
    let bytes = read(&path)?;
    let metadata = mrec::inspect(&bytes).map_err(|error| at(&path, error))?;
    manifest.validate_packed(&metadata)?;
    match action {
        PackageAction::Verify => {
            let (schemas, imports) = sidecars(&package, &manifest)?;
            let mut observed = metadata.schemas.clone();
            observed.sort_by(|left, right| left.id.cmp(&right.id));
            let mut deps = root
                .read_profile(DEFAULT_PROFILE)?
                .packed_inputs(Some(&package))?;
            deps.push(InstalledInput::Records(
                path.display().to_string(),
                bytes.clone(),
            ));
            let registry = descriptor_registry(&deps)?;
            let mut declared = imports;
            add_imports(
                &mut declared,
                &schemas,
                &metadata.decode(&registry)?,
                &registry,
            )?;
            let mut packed_imports = metadata.imports.clone();
            packed_imports.sort_by(|left, right| left.id.cmp(&right.id));
            if schemas != observed || declared != packed_imports {
                return Err(at(
                    &path,
                    "sidecar descriptors or imports differ from packed definitions",
                )
                .into());
            }
            println!(
                "{}: {} schema descriptors and {} exact imports verified.",
                manifest.id,
                schemas.len(),
                declared.len()
            );
        }
        PackageAction::Schemas(output) => {
            atomic_write(
                &kdl_path(&root, output)?,
                render_schema_file(&metadata.schemas, &metadata.imports).as_bytes(),
            )?;
        }
        PackageAction::Export(output) => {
            let mut deps = root
                .read_profile(DEFAULT_PROFILE)?
                .packed_inputs(Some(&package))?;
            deps.push(InstalledInput::Records(
                path.display().to_string(),
                bytes.clone(),
            ));
            let registry = descriptor_registry(&deps)?;
            let document = metadata.decode(&registry)?;
            atomic_write(
                &kdl_path(&root, output)?,
                authoring::render(&document).as_bytes(),
            )?;
        }
        PackageAction::Inspect => {
            println!(
                "{} release {} · {} bytes · {}",
                manifest.id,
                manifest.release,
                bytes.len(),
                path.display()
            );
            for (id, release) in &metadata.requires {
                println!("depends {id} release {release}");
            }
            print!(
                "{}",
                render_schema_file(&metadata.schemas, &metadata.imports)
            );
            let mut deps = root
                .read_profile(DEFAULT_PROFILE)?
                .packed_inputs(Some(&package))?;
            deps.push(InstalledInput::Records(
                path.display().to_string(),
                bytes.clone(),
            ));
            let registry = descriptor_registry(&deps)?;
            let document = metadata.decode(&registry)?;
            print!("{}", authoring::render(&document));
        }
    }
    Ok(())
}

fn compile(root: &GameRoot, package: &Path, document: PackageDocument) -> Result<()> {
    let package = root.package_dir(package)?;
    let manifest = PackageManifest::read(&package)?;
    let path = manifest.records_path(&package)?;
    let predecessor = match read(&path) {
        Ok(previous) => {
            let metadata = mrec::inspect(&previous).map_err(|error| at(&path, error))?;
            if metadata.id != document.id || metadata.release > document.release {
                return Err(at(
                    &path,
                    "cannot change package identity or decrease a published release",
                )
                .into());
            }
            check_packed_publication_history(&metadata, &document)?;
            Some(ResourceFingerprint::from_bytes(&previous))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let profile = root.read_profile(DEFAULT_PROFILE)?;
    let mut dependencies = profile.packed_inputs(Some(&package))?;
    let receipts = package_receipts(&dependencies);
    let bytes = compile_bytes(&package, &manifest, &document, &dependencies)?;
    let position = profile
        .profile
        .packages
        .iter()
        .position(|folder| {
            root.package_dir(folder)
                .is_ok_and(|folder| folder == package)
        })
        .unwrap_or(dependencies.len());
    dependencies.insert(
        position,
        InstalledInput::Records(path.display().to_string(), bytes.clone()),
    );
    let accepted = RecordStore::from_installed_checked(dependencies, false, |_, _| Ok(()))?;
    // Both endpoints and the spawn must agree in the complete candidate
    // generation before publishing new spatial definitions.
    SpatialDefinitions::read(&accepted)?;
    let _writer = PackageManifest::lock_writer(&package)?;
    publish_package_file(&path, predecessor, &bytes, || {
        let changed = |error: io::Error| StorageError::Invalid(error.to_string());
        let current_manifest = PackageManifest::read(&package).map_err(changed)?;
        if current_manifest != manifest {
            return Err(StorageError::Invalid(
                "package manifest changed during compile".into(),
            ));
        }
        let current_profile = root.read_profile(DEFAULT_PROFILE).map_err(changed)?;
        let current_dependencies = current_profile
            .packed_inputs(Some(&package))
            .map_err(changed)?;
        if current_profile.profile != profile.profile
            || package_receipts(&current_dependencies) != receipts
        {
            return Err(StorageError::Invalid(
                "installed profile changed during compile".into(),
            ));
        }
        Ok(())
    })?;
    println!(
        "Published {} ({} bytes); profile accepts {} packages.",
        document.id,
        bytes.len(),
        accepted.snapshot().load_order().len()
    );
    Ok(())
}

fn package_receipts(inputs: &PackedInputs) -> Vec<(String, ResourceFingerprint)> {
    inputs
        .iter()
        .map(|input| match input {
            InstalledInput::Records(name, bytes) => {
                (name.clone(), ResourceFingerprint::from_bytes(bytes))
            }
            InstalledInput::Assets(package) => (package.id.to_string(), package.manifest),
        })
        .collect()
}

fn compile_bytes(
    directory: &Path,
    manifest: &PackageManifest,
    document: &PackageDocument,
    dependencies: &PackedInputs,
) -> Result<Vec<u8>> {
    let (schemas, mut imports) = sidecars(directory, manifest)?;
    let mut registry = descriptor_registry(dependencies)?;
    for schema in &schemas {
        registry.register(schema.clone())?;
    }
    registry.validate_links()?;
    add_imports(&mut imports, &schemas, document, &registry)?;
    for import in &imports {
        if !document.requires.contains_key(&import.owner) {
            return Err(format!(
                "{}: schema {} requires a direct dependency on {}",
                document.id, import.id, import.owner
            )
            .into());
        }
        registry.validate_import(import)?;
    }
    let bytes = mrec::encode(document, &schemas, &imports, &registry)?;
    manifest.validate_packed(&mrec::inspect(&bytes)?)?;
    Ok(bytes)
}

fn add_imports(
    imports: &mut Vec<SchemaImport>,
    schemas: &[Schema],
    document: &PackageDocument,
    registry: &Registry,
) -> Result<()> {
    let mut add = |id: &str| -> Result<()> {
        let schema = registry
            .get(id)
            .ok_or_else(|| format!("{}: missing schema {id}", document.id))?;
        if schema.owner != document.id && imports.iter().all(|entry| entry.id != schema.id) {
            imports.push(schema.import());
        }
        Ok(())
    };
    for schema in schemas {
        for id in schema.referenced_types() {
            add(id.as_str())?;
        }
    }
    for record in &document.records {
        registry.require(record.schema.as_str(), record.version)?;
        add(record.schema.as_str())?;
        if let Some(components) = record
            .value
            .as_ref()
            .and_then(|value| value.get("$components"))
            .and_then(serde_json::Value::as_object)
        {
            for id in components.keys() {
                add(id)?;
            }
        }
    }
    imports.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(())
}
fn install(root: &Path, source: &Path, example_mod: Option<&Path>) -> Result<()> {
    let source = source.canonicalize()?;
    fs::create_dir_all(root)?;
    let root = GameRoot::resolve(Some(root))?;
    if root.path().starts_with(&source) || source.starts_with(root.path()) {
        return Err("select a GameRoot separate from the Portal Lab authoring tree".into());
    }
    let profile_path = root.checked_path(Path::new("Profiles/Default/Profile.json"))?;
    if profile_path.exists() {
        return Err(at(&profile_path, "installation already has a Default profile").into());
    }
    let core_dir = root.package_dir(Path::new("Data/Core"))?;
    let game_dir = root.package_dir(Path::new("Data/Game"))?;
    let core = PackageDocument::empty("mundus.core".parse()?);
    let game = read_authoring(&source.join("records/package.kdl"))?;
    // This installer cooks one source header. Later launches select it through
    // the profile, which may also point at a world supplied by a mod.
    let mut worlds = game.records.iter().filter(|row| {
        row.schema.as_str() == WORLD_SCHEMA
            && row
                .value
                .as_ref()
                .and_then(|value| value["header"].as_str())
                == Some(mundus_world::WORLD_INDEX_KEY)
    });
    let selected = worlds
        .next()
        .ok_or("installation source requires a World record naming its source header")?;
    if worlds.next().is_some() {
        return Err("installation source has more than one World for its default header".into());
    }
    let world = selected.key.clone().into();
    let core_manifest = install_manifest(&core, "Core.mrec", Some("Schemas/core.kdl"), Vec::new());
    let mut game_manifest = install_manifest(
        &game,
        "Game.mrec",
        Some("Schemas/game.kdl"),
        vec!["Assets".into()],
    );
    let spatial_source = "records/placements.json";
    if source.join(spatial_source).try_exists()? {
        game_manifest.placements.push(PlacementSectionMount {
            mount: 0,
            key: spatial_source.to_owned(),
        });
    }
    if source.join(TERRAIN_SECTION_KEY).try_exists()? {
        game_manifest.terrain.push(TerrainSectionMount {
            mount: 0,
            key: TERRAIN_SECTION_KEY.to_owned(),
        });
    }
    for (folder, schema) in [(&core_dir, "core.kdl"), (&game_dir, "game.kdl")] {
        let sidecar = Path::new("Schemas").join(schema);
        atomic_write(
            &root.checked_path(&folder.join(&sidecar))?,
            &read(&source.join("schemas").join(schema))?,
        )?;
    }
    let mut mounted = vec![install_package(
        &core_dir,
        &core_manifest,
        &core,
        &Vec::new(),
    )?];
    mounted.push(install_package(&game_dir, &game_manifest, &game, &mounted)?);
    let mut packages = vec!["Data/Core".into(), "Data/Game".into()];
    if let Some(example_mod) = example_mod {
        let mod_path = Path::new("Data/Mods/ExampleWeapons");
        let mod_dir = root.package_dir(mod_path)?;
        let document = read_authoring(&example_mod.join("records/package.kdl"))?;
        let manifest = install_manifest(&document, "ExampleWeapons.mrec", None, Vec::new());
        install_package(&mod_dir, &manifest, &document, &mounted)?;
        packages.push(mod_path.into());
    }
    let tools = root.checked_path(Path::new("Tools"))?;
    let viewer = env::current_exe()?.with_file_name(exe("mundus-viewer"));
    if !viewer.is_file() {
        return Err(at(
            &viewer,
            "build mundus-viewer alongside mundus-cook before installing",
        )
        .into());
    }
    let config = PathBuf::from("Profiles/Default/Viewer.json");
    let profile = InstalledProfile {
        root: root.clone(),
        name: DEFAULT_PROFILE.into(),
        profile: Profile {
            version: PROFILE_VERSION,
            world,
            packages,
            config: Some(config.clone()),
        },
    };
    cook_installed_world(&profile, source, None)?;
    fs::create_dir_all(&tools)?;
    fs::copy(&viewer, root.checked_path(Path::new(&exe("Game")))?)
        .map_err(|error| at(&viewer, error))?;
    let tool = tools.join(exe("mundus-cook"));
    let own_exe = env::current_exe()?;
    if !tool.is_file() || tool.canonicalize()? != own_exe.canonicalize()? {
        fs::copy(own_exe, tool)?;
    }
    atomic_write(
        &root.checked_path(&config)?,
        include_bytes!("../../../config/viewer.json"),
    )?;
    write_json(&profile_path, &profile.profile)?;
    println!("Installed Portal Lab at {}.", root.path().display());
    Ok(())
}

fn recook(root: &Path, source: &Path, layer: Option<&Path>) -> Result<()> {
    let source = source.canonicalize()?;
    let root = GameRoot::resolve(Some(root))?;
    cook_installed_world(&root.read_profile(DEFAULT_PROFILE)?, source, layer)
}

fn cook_installed_world(
    profile: &InstalledProfile,
    source: PathBuf,
    layer: Option<&Path>,
) -> Result<()> {
    let root = &profile.root;
    let assets = root.checked_path(Path::new("Data/Game/Assets"))?;
    let cache = root.checked_path(Path::new("Cache/Cook"))?;
    let prepared = profile.open_with_asset_override(None, &assets, Mount::loose(&source)?)?;
    let spatial = SpatialDefinitions::read(&prepared.records)?;
    if !spatial.worlds.contains_key(&profile.profile.world) {
        return Err(format!(
            "selected World {} is missing or removed",
            profile.profile.world
        )
        .into());
    }
    let mut args = vec!["--placement-pages".into(), source, assets.clone()];
    if let Some(layer) = layer {
        args.push(root.checked_path(layer)?);
    }
    let authored_sections = prepared
        .placement_receipts
        .into_iter()
        .map(|section| (section.mount, section.key, section.fingerprint))
        .chain(
            prepared
                .terrain_receipts
                .into_iter()
                .map(|section| (section.mount, section.key, section.fingerprint)),
        )
        .filter(|(mount, _, _)| prepared.asset_paths[*mount] == assets)
        .map(|(_, key, fingerprint)| (key, fingerprint))
        .collect();
    let catalog = super::InstalledCatalog {
        terrain_materials: prepared.terrain.material_roots(|space| {
            spatial
                .spaces
                .get(space)
                .is_some_and(|s| s.world == profile.profile.world)
        }),
        records: prepared.records,
        authored_sections,
        asset_paths: prepared.asset_paths,
        asset_mounts: prepared.asset_mounts,
        asset_owners: prepared.asset_owners,
    };
    super::run_world(&args, Some(&cache), Some(catalog))
}

fn install_manifest(
    document: &PackageDocument,
    records: &str,
    schema: Option<&str>,
    assets: Vec<PathBuf>,
) -> PackageManifest {
    PackageManifest {
        version: MANIFEST_VERSION,
        id: document.id.clone(),
        release: document.release,
        records: Some(records.into()),
        requires: Some(document.requires.clone()),
        imports: None,
        schemas: schema.into_iter().map(PathBuf::from).collect(),
        placements: Vec::new(),
        terrain: Vec::new(),
        assets,
    }
}

fn install_package(
    dir: &Path,
    manifest: &PackageManifest,
    document: &PackageDocument,
    dependencies: &PackedInputs,
) -> Result<InstalledInput> {
    let path = manifest.records_path(dir)?;
    let bytes = compile_bytes(dir, manifest, document, dependencies)?;
    atomic_write(&path, &bytes)?;
    write_json(&dir.join(MANIFEST), manifest)?;
    Ok(InstalledInput::Records(path.display().to_string(), bytes))
}

fn read_authoring(path: &Path) -> Result<PackageDocument> {
    Ok(authoring::parse(&fs::read_to_string(path)?).map_err(|error| at(path, error))?)
}

fn kdl_path(root: &GameRoot, path: &Path) -> io::Result<PathBuf> {
    if path.extension().and_then(|extension| extension.to_str()) != Some("kdl") {
        return Err(at(path, "Records authoring files must use .kdl"));
    }
    root.checked_path(path)
}

fn exe(stem: &str) -> String {
    format!("{stem}{}", env::consts::EXE_SUFFIX)
}
