//! Which crates cargo compiles again after `boltffi generate` ran on changed declarations.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use boltffi_bindgen::generate::Generation;
use boltffi_bindgen::target::Target;

const SHAPES: &str = r#"
boltffi::scaffolding!();

#[boltffi::data]
#[derive(Clone, Copy)]
pub struct Corner {
    pub angle: f64,
}
"#;

const UNITS: &str = r#"
boltffi::scaffolding!();

#[boltffi::data]
#[derive(Clone, Copy)]
pub struct Length {
    pub meters: f64,
}

#[boltffi::data]
#[derive(Clone, Copy)]
pub struct Feet {
    pub feet: f64,
}

pub type Distance = Length;
"#;

const APP: &str = r#"
boltffi::scaffolding!();

#[boltffi::data]
#[derive(Clone, Copy)]
pub struct Point {
    pub x: f64,
}

#[boltffi::export]
pub fn far(distance: units::Distance, _at: Point, _corner: shapes::Corner) -> units::Distance {
    distance
}
"#;

const LABEL: &str = r#"
#[boltffi::data]
#[derive(Clone)]
pub struct Label {
    pub text: String,
}
"#;

struct Workspace {
    root: PathBuf,
}

impl Workspace {
    fn write(label: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "boltffi-record-tracking-{label}-{}",
            std::process::id()
        ));
        if root.exists() {
            fs::remove_dir_all(&root).expect("remove stale workspace");
        }
        let boltffi = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .join("boltffi")
            .to_string_lossy()
            .replace('\\', "/");
        let workspace = Self { root };
        workspace.file(
            "Cargo.toml",
            &format!(
                "[workspace]\nmembers = [\"app\", \"shapes\", \"units\"]\nresolver = \"2\"\n\n[workspace.dependencies]\nboltffi = {{ path = \"{boltffi}\" }}\n"
            ),
        );
        let package = |name: &str, rest: &str| {
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{rest}\n[dependencies]\nboltffi.workspace = true\n"
            )
        };
        let library = "\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n";
        workspace.file("shapes/Cargo.toml", &package("shapes", ""));
        workspace.file("shapes/src/lib.rs", SHAPES);
        workspace.file("units/Cargo.toml", &package("units", ""));
        workspace.file("units/src/lib.rs", UNITS);
        workspace.file(
            "app/Cargo.toml",
            &(package("app", library)
                + "shapes = { path = \"../shapes\" }\nunits = { path = \"../units\" }\n"),
        );
        workspace.file("app/src/lib.rs", APP);
        workspace
    }

    fn file(&self, path: &str, contents: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().expect("fixture file parent")).expect("create directory");
        fs::write(path, contents).expect("write fixture file");
    }

    fn target(&self) -> PathBuf {
        self.root.join("target")
    }

    fn generate(&self) {
        Generation::new(self.root.join("app/Cargo.toml"))
            .cargo_environment([
                ("CARGO_TARGET_DIR", self.target()),
                ("CARGO_BUILD_BUILD_DIR", self.target()),
            ])
            .render(Target::C)
            .expect("generation succeeds");
    }

    fn cargo_build(&self) -> Output {
        Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args(["build", "--lib", "--message-format=json", "--manifest-path"])
            .arg(self.root.join("app/Cargo.toml"))
            .env("CARGO_TARGET_DIR", self.target())
            .env("CARGO_BUILD_BUILD_DIR", self.target())
            .env_remove("BOLTFFI_SOURCE_RECORDS")
            .output()
            .expect("cargo runs")
    }

    /// Builds the app and returns which of the workspace's crates cargo compiled.
    fn compiled(&self) -> Vec<String> {
        let output = self.cargo_build();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        let mut crates = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|message| message["reason"] == "compiler-artifact" && message["fresh"] == false)
            .filter_map(|message| Some(message["target"]["name"].as_str()?.to_owned()))
            .filter(|name| ["app", "shapes", "units"].contains(&name.as_str()))
            .collect::<Vec<_>>();
        crates.sort();
        crates
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn a_changed_type_compiles_only_the_crates_that_can_read_it() {
    let workspace = Workspace::write("unrelated");
    workspace.generate();
    workspace.compiled();

    workspace.generate();
    assert_eq!(workspace.compiled(), [""; 0], "nothing changed");

    let widened = APP.replace("pub x: f64,", "pub x: f64,\n    pub y: f64,");
    workspace.file("app/src/lib.rs", &widened);
    workspace.generate();
    assert_eq!(workspace.compiled(), ["app"], "a type of the app alone");

    let precise = UNITS.replace("pub meters: f64,", "pub meters: f64,\n    pub error: f64,");
    workspace.file("units/src/lib.rs", &precise);
    workspace.generate();
    assert_eq!(
        workspace.compiled(),
        ["app", "units"],
        "a type the app names through an alias of its crate"
    );
}

/// The crate compiled after its edit and before `boltffi generate`, so cargo sees no source
/// change afterwards: only the crate's store tells it that the expansion differs.
#[test]
fn a_crate_compiled_before_generation_is_compiled_again_after_it() {
    let workspace = Workspace::write("before-generation");
    workspace.generate();
    workspace.compiled();

    let declared = format!("{APP}{LABEL}");
    let edits = [
        ("a type appears", declared.clone()),
        (
            "a type changes",
            declared.replace("pub text: String,", "pub text: Vec<String>,"),
        ),
        ("a type disappears", APP.to_owned()),
    ];
    for (label, source) in edits {
        workspace.file("app/src/lib.rs", &source);
        assert_eq!(workspace.compiled(), ["app"], "{label}, by source");
        workspace.generate();
        assert_eq!(workspace.compiled(), ["app"], "{label}, by its store");
    }

    workspace.file("shapes/src/lib.rs", &format!("{SHAPES}{LABEL}"));
    workspace.compiled();
    workspace.generate();
    assert!(
        workspace.compiled().contains(&"shapes".to_owned()),
        "a type appears in a dependency"
    );
}

#[test]
fn an_alias_retargeted_in_another_crate_expands_its_users_again() {
    let workspace = Workspace::write("alias");
    workspace.generate();
    workspace.compiled();

    let retargeted = UNITS.replace("Distance = Length", "Distance = Feet");
    workspace.file("units/src/lib.rs", &retargeted);
    let stale = workspace.cargo_build();
    assert!(!stale.status.success(), "the store names the old target");
    workspace.generate();

    assert_eq!(
        workspace.compiled(),
        ["app"],
        "the units crate was compiled already"
    );
}
