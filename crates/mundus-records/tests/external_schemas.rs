use mundus_records::{
    PackageId, RecordType, Registry, parse_schema_file, parse_schemas, render_schema_file,
};
use serde_json::json;

const CORE: &str = r#"
record "tests.core.definition" 1 extensions=#true {
    field 1 "caption" "text"
    field 2 "enabled" "bool" optional=#true default=#true
    field 3 "ratio" "f32" min=-1 max=1 optional=#true default=0.1
    field 4 "formation" "enum" optional=#true default="row" {
        case "row"
        case "column"
    }
    field 5 "locale" "text" optional=#true default="start\u{200e}end"
    component "tests.core.stats" required=#true
}
component "tests.core.stats" 1 {
    applies-to "tests.core.definition"
    field 1 "count" "u32" min=1
}
"#;

const MOD: &str = r#"
component "tests.mod.extension" 2 {
    applies-to "tests.core.definition"
    field 1 "links" "list" min=1 max=3 {
        item "struct" {
            field 1 "target" "ref" target="tests.core.definition"
            field 2 "weight" "u16" max=96
        }
    }
}
"#;

#[test]
fn external_components_keep_presence_and_link_types() -> Result<(), Box<dyn std::error::Error>> {
    let core: PackageId = "tests.core".parse()?;
    let addon: PackageId = "tests.mod".parse()?;
    let mut registry = Registry::new();
    for schema in parse_schemas(&core, CORE)?
        .into_iter()
        .chain(parse_schemas(&addon, MOD)?)
    {
        registry.register(schema)?;
    }
    registry.validate_links()?;
    let id = "tests.core.definition";
    let schema = registry.get(id).expect("known");
    let body = json!({
        "caption": "南",
        "$components": {
            "tests.core.stats": { "count": 1 },
            "tests.mod.extension": {
                "links": [{ "target": "tests.core:0xa", "weight": 96 }],
            },
        },
    });
    let edges = registry.references(id, 1, &body)?;
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].target.to_string(), "tests.core:0xa");
    assert_eq!(edges[0].target_schema.as_str(), id);
    assert!(
        edges[0]
            .path
            .ends_with("tests.mod.extension.links[0].target")
    );

    let enabled = schema.field(2).expect("known");
    assert!(!body.as_object().unwrap().contains_key("enabled"));
    assert_eq!(enabled.value(body.as_object().unwrap()), Some(&json!(true)));
    let mut explicit = body.clone();
    explicit["enabled"] = json!(false);
    assert_eq!(
        enabled.value(explicit.as_object().unwrap()),
        Some(&json!(false))
    );
    explicit["ratio"] = json!(0.1);
    assert_eq!(registry.normalize_body(id, 1, &mut explicit)?, edges);
    assert_eq!(explicit["ratio"].as_f64(), Some(f64::from(0.1f32)));
    assert!(explicit.get("formation").is_none());
    explicit["ratio"] = json!(-0.0);
    registry.normalize_body(id, 1, &mut explicit)?;
    assert_eq!(
        explicit["ratio"].as_f64().unwrap().to_bits(),
        0.0f64.to_bits()
    );
    explicit["enabled"] = json!(null);
    assert!(registry.references(id, 1, &explicit).is_err());

    let mut invalid = body.clone();
    invalid["$components"]["tests.mod.extension"]["links"][0]["weight"] = json!(97);
    assert!(
        registry
            .references(id, 1, &invalid)
            .unwrap_err()
            .to_string()
            .contains("links[0].weight")
    );
    invalid["$components"]
        .as_object_mut()
        .unwrap()
        .remove("tests.core.stats");
    assert!(
        registry
            .references(id, 1, &invalid)
            .unwrap_err()
            .to_string()
            .contains("requires component")
    );
    Ok(())
}

#[test]
fn canonical_export_preserves_import_fingerprints_and_defaults()
-> Result<(), Box<dyn std::error::Error>> {
    let core: PackageId = "tests.core".parse()?;
    let addon: PackageId = "tests.mod".parse()?;
    let core_schemas = parse_schemas(&core, CORE)?;
    let addon_schemas = parse_schemas(&addon, MOD)?;
    let import = core_schemas[0].import();
    let source = render_schema_file(&addon_schemas, std::slice::from_ref(&import));
    let decoded = parse_schema_file(&addon, &source)?;
    assert_eq!(decoded, (addon_schemas, vec![import.clone()]));
    assert_eq!(
        parse_schemas(&core, &render_schema_file(&core_schemas, &[]))?,
        core_schemas
    );

    let mut registry = Registry::new();
    assert!(registry.validate_import(&import).is_err());
    for schema in core_schemas {
        registry.register(schema)?;
    }
    registry.validate_import(&import)?;
    let mut wrong = import;
    wrong.fingerprint[0] ^= 1;
    assert!(
        registry
            .validate_import(&wrong)
            .unwrap_err()
            .to_string()
            .contains("fingerprint")
    );
    Ok(())
}

#[test]
fn bad_schema_sources_fail_contextually() -> Result<(), Box<dyn std::error::Error>> {
    let owner: PackageId = "tests.core".parse()?;
    for (source, error) in [
        (
            r#"record "tests.core.r" 1 { field 1 "e" "bool" default=#true; }"#,
            "invalid default",
        ),
        (
            r#"record "tests.core.r" 1 { field 1 "e" "f32" min=5 max=1; }"#,
            "invalid f32 range",
        ),
        (
            r#"record "tests.core.r" 1 { field 1 "e" "u16" min=65536; }"#,
            "integer in range",
        ),
        (
            r#"record "tests.core.r" 1 { field 1 "e" "text"; field 1 "f" "text"; }"#,
            "duplicate field",
        ),
        (
            r#"record "tests.core.r" 1 extensions=#true extensions=#false {}"#,
            "duplicate property",
        ),
        (
            r#"record "tests.core.r" 1 { field 1 "e" "struct" { field 1 "$components" "bool"; }; }"#,
            "invalid or duplicate field",
        ),
    ] {
        let result = parse_schemas(&owner, source).unwrap_err().to_string();
        assert!(result.contains(error), "{result}");
    }
    Ok(())
}

struct GameBinding;

impl RecordType for GameBinding {
    const SCHEMA: &'static str = "tests.core.definition";
    const VERSION: u32 = 1;
    const OWNER: Option<&'static str> = Some("tests.core");
}

#[test]
fn typed_projections_require_the_supported_owner_and_version()
-> Result<(), Box<dyn std::error::Error>> {
    let core: PackageId = "tests.core".parse()?;
    let counterfeit: PackageId = "tests.foreign".parse()?;
    let current = r#"record "tests.core.definition" 1"#;
    let future = r#"record "tests.core.definition" 2"#;
    let registry = |owner, source| {
        let mut registry = Registry::new();
        registry.register(parse_schemas(owner, source)?.pop().unwrap())?;
        Ok::<_, mundus_records::Error>(registry)
    };

    let accepted = registry(&core, current)?;
    assert_eq!(accepted.require_binding::<GameBinding>()?.owner, core);
    let incompatible = registry(&core, future)?;
    let wrong_version = incompatible.require_binding::<GameBinding>().unwrap_err();
    assert!(wrong_version.to_string().contains("available version is 2"));
    let counterfeit = registry(&counterfeit, current)?;
    let wrong_owner = counterfeit.require_binding::<GameBinding>().unwrap_err();
    assert!(
        wrong_owner
            .to_string()
            .contains("expects owner tests.core, found tests.foreign")
    );
    Ok(())
}
