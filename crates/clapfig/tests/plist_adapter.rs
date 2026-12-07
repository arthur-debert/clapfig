//! Plist adapter acceptance tests: the self-consistency loop (`config gen`
//! → parse → default-strict validation), the format-parity slice (the
//! same logical config in plist and TOML resolves identically and errors
//! identically), datetime mapping, and `config set` / `config unset`
//! against a commented plist file through the public API.

#![cfg(feature = "plist")]

use clapfig::error::ClapfigError;
use clapfig::runtime::{Field, Schema};
use clapfig::value::Value;
use clapfig::{Clapfig, ConfigAction, InputType, SearchPath};
use tempfile::TempDir;

fn parity_schema() -> Schema {
    Schema::object("App")
        .doc("Parity demo schema")
        .field("host", Field::string().doc("App host").default("localhost"))
        .field("port", Field::integer().doc("Port number").default(8080i64))
        .field("ratio", Field::float().default(0.5))
        .field("debug", Field::boolean().default(false))
        .field("level", Field::enum_of(["debug", "info"]).default("info"))
        .field("launched", Field::datetime().optional())
        .nested(
            "db",
            Schema::object("Db")
                .doc("Database settings")
                .field("url", Field::string().optional())
                .field("pool_size", Field::integer().default(5i64)),
        )
        .build()
}

fn builder(schema: Schema, dir: &TempDir, file_name: &str) -> clapfig::Builder {
    Clapfig::builder(schema)
        .app_name("parity-demo")
        .file_name(file_name)
        .search_paths(vec![SearchPath::Path(dir.path().to_path_buf())])
        .persist_scope("local", SearchPath::Path(dir.path().to_path_buf()))
        .no_env()
}

fn load(file_name: &str, content: &str) -> Result<clapfig::value::Map, ClapfigError> {
    let dir = TempDir::new().unwrap();
    std::fs::write(dir.path().join(file_name), content).unwrap();
    builder(parity_schema(), &dir, file_name).load()
}

fn plist(body: &str) -> String {
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\">\n{body}</plist>\n")
}

#[test]
fn generated_plist_template_resolves_green_under_default_strict() {
    let dir = TempDir::new().unwrap();
    let template = builder(parity_schema(), &dir, "app.plist")
        .handle_to_string(&ConfigAction::Gen {
            output: None,
            force: false,
        })
        .unwrap();
    assert!(
        template.contains("<!-- Parity demo schema -->"),
        "{template}"
    );
    assert!(template.contains("<key>pool_size</key>"), "{template}");
    std::fs::write(dir.path().join("app.plist"), &template).unwrap();
    let config = builder(parity_schema(), &dir, "app.plist").load().unwrap();
    assert_eq!(config["host"], Value::String("localhost".into()));
    assert_eq!(
        config["db"].as_map().unwrap()["pool_size"],
        Value::Integer(5)
    );
}

#[test]
fn same_logical_config_resolves_to_identical_tree() {
    let from_toml = load(
        "app.toml",
        r#"host = "example.com"
port = 9090
ratio = 0.25
debug = true
level = "debug"
launched = 2020-05-27T07:32:00Z

[db]
url = "pg://prod"
"#,
    )
    .unwrap();
    let from_plist = load(
        "app.plist",
        &plist(
            r#"<dict>
	<key>host</key>
	<string>example.com</string>
	<key>port</key>
	<integer>9090</integer>
	<key>ratio</key>
	<real>0.25</real>
	<key>debug</key>
	<true/>
	<key>level</key>
	<string>debug</string>
	<key>launched</key>
	<date>2020-05-27T07:32:00Z</date>
	<!-- comments are not config -->
	<key>db</key>
	<dict>
		<key>url</key>
		<string>pg://prod</string>
	</dict>
</dict>
"#,
        ),
    )
    .unwrap();
    assert_eq!(from_toml, from_plist);
    assert!(matches!(from_plist["launched"], Value::Datetime(_)));
}

#[test]
fn datetime_strings_coerce_like_toml_natives() {
    // Forms `<date>` cannot carry ride strings, as in YAML and JSON.
    let from_toml = load("app.toml", "launched = 2020-05-27T07:32:00-03:00\n").unwrap();
    let from_plist = load(
        "app.plist",
        &plist("<dict><key>launched</key><string>2020-05-27T07:32:00-03:00</string></dict>\n"),
    )
    .unwrap();
    assert_eq!(from_toml, from_plist);
}

#[test]
fn same_mistake_produces_identical_validation_error() {
    let toml_err = load("app.toml", "port = \"nope\"\n").unwrap_err();
    let plist_err = load(
        "app.plist",
        &plist("<dict>\n\t<key>port</key>\n\t<string>nope</string>\n</dict>\n"),
    )
    .unwrap_err();
    match (toml_err, plist_err) {
        (
            ClapfigError::InvalidValue {
                key: tk,
                reason: tr,
                origin: to,
            },
            ClapfigError::InvalidValue {
                key: pk,
                reason: pr,
                origin: po,
            },
        ) => {
            assert_eq!(tk, pk);
            assert_eq!(tr, pr);
            assert_eq!(po.input_type, Some(InputType::File));
            assert!(to.span.is_some(), "TOML value span");
            assert!(po.span.is_some(), "plist value span");
        }
        (t, p) => panic!("expected matching InvalidValue, got {t:?} vs {p:?}"),
    }
}

#[test]
fn unknown_keys_error_identically() {
    let toml_err = load("app.toml", "bogus = 1\n").unwrap_err();
    let plist_err = load(
        "app.plist",
        &plist("<dict><key>bogus</key><integer>1</integer></dict>\n"),
    )
    .unwrap_err();
    match (toml_err, plist_err) {
        (ClapfigError::UnknownKeys(t), ClapfigError::UnknownKeys(p)) => {
            let tk: Vec<_> = t.iter().map(|u| u.key.clone()).collect();
            let pk: Vec<_> = p.iter().map(|u| u.key.clone()).collect();
            assert_eq!(tk, pk);
            assert_eq!(pk, ["bogus"]);
        }
        (t, p) => panic!("expected matching UnknownKeys, got {t:?} vs {p:?}"),
    }
}

#[test]
fn binary_data_is_a_typed_parse_error() {
    let err = load(
        "app.plist",
        &plist("<dict><key>host</key><data>AAEC</data></dict>\n"),
    )
    .unwrap_err();
    let message = err.to_string();
    assert!(message.contains("<data> at 'host'"), "{message}");
}

#[test]
fn config_set_and_unset_keep_comments_and_layout() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("app.plist");
    let original = plist(
        r#"<!-- Managed by hand. -->
<dict>
	<!-- Where to listen. -->
	<key>port</key>
	<integer>8080</integer>

	<!-- Database settings. -->
	<key>db</key>
	<dict>
		<key>pool_size</key>
		<integer>5</integer>
	</dict>
</dict>
"#,
    );
    std::fs::write(&path, &original).unwrap();

    let run = |action: ConfigAction| {
        builder(parity_schema(), &dir, "app.plist")
            .handle(&action)
            .unwrap();
        std::fs::read_to_string(&path).unwrap()
    };

    let after_set = run(ConfigAction::Set {
        key: "port".into(),
        value: "9090".into(),
        scope: None,
    });
    assert_eq!(after_set, original.replace("8080", "9090"));

    let after_create = run(ConfigAction::Set {
        key: "db.url".into(),
        value: "pg://x".into(),
        scope: None,
    });
    assert_eq!(
        after_create,
        after_set.replace(
            "\t\t<integer>5</integer>\n",
            "\t\t<integer>5</integer>\n\t\t<key>url</key>\n\t\t<string>pg://x</string>\n"
        )
    );

    let after_unset = run(ConfigAction::Unset {
        key: "port".into(),
        scope: None,
    });
    assert_eq!(
        after_unset,
        after_create.replace("\t<key>port</key>\n\t<integer>9090</integer>\n", "")
    );
    assert!(after_unset.contains("<!-- Where to listen. -->"));

    let config = builder(parity_schema(), &dir, "app.plist").load().unwrap();
    assert_eq!(config["port"], Value::Integer(8080), "default after unset");
    assert_eq!(
        config["db"].as_map().unwrap()["url"],
        Value::String("pg://x".into())
    );
}

#[test]
fn config_set_seeds_a_missing_plist_from_the_template() {
    let dir = TempDir::new().unwrap();
    builder(parity_schema(), &dir, "app.plist")
        .handle(&ConfigAction::Set {
            key: "db.url".into(),
            value: "pg://seeded".into(),
            scope: None,
        })
        .unwrap();
    let written = std::fs::read_to_string(dir.path().join("app.plist")).unwrap();
    assert!(written.contains("<!-- Database settings -->"), "{written}");
    let config = builder(parity_schema(), &dir, "app.plist").load().unwrap();
    assert_eq!(
        config["db"].as_map().unwrap()["url"],
        Value::String("pg://seeded".into())
    );
}
