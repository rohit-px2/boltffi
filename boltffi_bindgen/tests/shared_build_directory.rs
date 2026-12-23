use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use boltffi_bindgen::generate::Generation;
use boltffi_bindgen::target::Target;
use boltffi_binding::RecordStore;

const DECLARED_NAMES: &str = r#"
boltffi::scaffolding!();

pub mod geo {
    #[boltffi::data]
    #[derive(Clone, Copy)]
    pub struct Point {
        pub x: f64,
        pub y: f64,
    }
}

#[boltffi::export]
pub fn echo(point: geo::Point) -> geo::Point {
    point
}
"#;

const ALIASES: &str = r#"
boltffi::scaffolding!();

pub mod geo {
    #[boltffi::data]
    #[derive(Clone, Copy)]
    pub struct Point {
        pub x: f64,
        pub y: f64,
    }
}

type Coordinate = geo::Point;

#[boltffi::export]
pub fn echo(point: Coordinate) -> Coordinate {
    point
}
"#;

/// The marker that names the workspace of a records folder, and the lock of its writers.
const UNTRACKED: [&str; 2] = ["boltffi/records/0.json", "boltffi/records/lock"];

struct Project {
    root: PathBuf,
    build_directory: PathBuf,
}

impl Project {
    fn write(name: &str, source: &str, build_directory: &Path) -> Self {
        Self::at(scratch(name), name, source, build_directory.to_path_buf())
    }

    /// A checkout of the project `name` that builds in its own `target` folder.
    fn checkout(label: &str, name: &str, source: &str) -> Self {
        let root = scratch(label);
        let target = root.join("target");
        Self::at(root, name, source, target)
    }

    fn at(root: PathBuf, name: &str, source: &str, build_directory: PathBuf) -> Self {
        let boltffi = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("workspace root")
            .join("boltffi")
            .to_string_lossy()
            .replace('\\', "/");
        fs::create_dir_all(root.join("src")).expect("create project");
        fs::write(
            root.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\ncrate-type = [\"cdylib\", \"rlib\"]\n\n[dependencies]\nboltffi = {{ path = \"{boltffi}\" }}\n\n[workspace]\n"
            ),
        )
        .expect("write manifest");
        fs::write(root.join("src/lib.rs"), source).expect("write source");
        Self {
            root,
            build_directory,
        }
    }

    fn generate(&self) {
        Generation::new(self.root.join("Cargo.toml"))
            .cargo_environment([
                ("CARGO_TARGET_DIR", &self.build_directory),
                ("CARGO_BUILD_BUILD_DIR", &self.build_directory),
            ])
            .render(Target::C)
            .expect("generation succeeds");
    }

    /// Every file builds may track, by its name in the build directory.
    fn records(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        let mut folders = vec![self.build_directory.join(RecordStore::DIRECTORY)];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).expect("read the records folder") {
                let path = entry.expect("records entry").path();
                let name = path
                    .strip_prefix(&self.build_directory)
                    .expect("inside the build directory");
                if path.is_dir() {
                    folders.push(path);
                } else if !UNTRACKED.contains(&name.to_string_lossy().as_ref()) {
                    files.push((name.to_path_buf(), fs::read(&path).expect("read records")));
                }
            }
        }
        files.sort();
        files
    }

    /// What cargo and compiler caches know about the inputs of a built crate.
    fn dependencies(&self, name: &str) -> String {
        fs::read_dir(self.build_directory.join("debug/deps"))
            .expect("read the built artifacts")
            .map(|entry| entry.expect("artifact").path())
            .find(|path| {
                let file = path.file_name().unwrap_or_default().to_string_lossy();
                file.strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with(['-', '.']) && rest.ends_with(".d"))
            })
            .map(|path| fs::read_to_string(path).expect("read the dependency file"))
            .expect("the crate has a dependency file")
    }

    fn build(&self) -> Output {
        Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
            .args(["build", "--quiet", "--lib", "--manifest-path"])
            .arg(self.root.join("Cargo.toml"))
            .env("CARGO_TARGET_DIR", &self.build_directory)
            .env("CARGO_BUILD_BUILD_DIR", &self.build_directory)
            .env_remove("BOLTFFI_SOURCE_RECORDS")
            .output()
            .expect("cargo runs")
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// The path of a scratch folder that does not exist yet.
fn scratch(label: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "boltffi-shared-build-directory-{label}-{}",
        std::process::id()
    ));
    if directory.exists() {
        fs::remove_dir_all(&directory).expect("remove a stale scratch folder");
    }
    directory
}

fn assert_builds(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_project_ignores_the_records_another_project_generated() {
    let build_directory = scratch("ignores");
    let first = Project::write("first", DECLARED_NAMES, &build_directory);
    let second = Project::write("second", DECLARED_NAMES, &build_directory);

    first.generate();
    let built = second.build();

    assert_builds(&built);
    let _ = fs::remove_dir_all(&build_directory);
}

#[test]
fn projects_sharing_a_build_directory_keep_their_own_records() {
    let build_directory = scratch("keeps");
    let first = Project::write("north", ALIASES, &build_directory);
    let second = Project::write("south", ALIASES, &build_directory);

    first.generate();
    second.generate();
    let first_built = first.build();
    let second_built = second.build();

    assert_builds(&first_built);
    assert_builds(&second_built);
    let _ = fs::remove_dir_all(&build_directory);
}

#[test]
fn two_checkouts_of_one_project_keep_equal_records_under_equal_names() {
    let first = Project::checkout("checkout-a", "east", ALIASES);
    let second = Project::checkout("checkout-b", "east", ALIASES);

    first.generate();
    second.generate();

    assert!(!first.records().is_empty(), "generation keeps records");
    assert_eq!(first.records(), second.records());
    assert_builds(&first.build());
    assert_builds(&second.build());
}

/// A crate with a store, one without and one of a records build expand differently from equal
/// sources, so each has to name what sets it apart.
#[test]
fn a_crate_names_what_decided_its_expansion() {
    let project = Project::checkout("inputs", "center", DECLARED_NAMES);
    assert_builds(&project.build());
    let without_store = project.dependencies("center");
    project.generate();
    fs::remove_dir_all(project.build_directory.join("debug")).expect("start the build over");
    assert_builds(&project.build());
    let with_store = project.dependencies("center");

    for dependencies in [&without_store, &with_store] {
        assert!(
            dependencies.contains("env-dep:BOLTFFI_SOURCE_RECORDS"),
            "{dependencies}"
        );
    }
    assert!(with_store.contains("boltffi/records/"), "{with_store}");
    assert!(
        without_store
            .lines()
            .filter_map(|line| line.strip_suffix(':'))
            .any(
                |file| Path::new(file).is_absolute() && !Path::new(file).starts_with(&project.root)
            ),
        "without a store the crate names a file outside its workspace: {without_store}"
    );
}

/// cargo writes each compile-time variable a crate read into its dependency file. The build
/// directory's path there would make the macro library differ between checkouts.
#[test]
fn the_macro_library_does_not_depend_on_where_it_was_built() {
    let project = Project::checkout("location", "west", DECLARED_NAMES);
    assert_builds(&project.build());

    let dependencies = project.dependencies("boltffi_macros");

    assert!(!dependencies.contains("env-dep:OUT_DIR"), "{dependencies}");
}

#[cfg(unix)]
#[test]
fn checkouts_whose_target_folders_link_to_one_place_keep_their_own_records() {
    const RETARGETED: &str = r#"
boltffi::scaffolding!();

pub mod geo {
    #[boltffi::data]
    #[derive(Clone, Copy)]
    pub struct Pair {
        pub left: u32,
        pub right: u32,
    }
}

type Coordinate = geo::Pair;

#[boltffi::export]
pub fn echo(point: Coordinate) -> Coordinate {
    point
}
"#;
    let shared = scratch("linked");
    fs::create_dir_all(&shared).expect("create the shared build directory");
    let first = Project::checkout("linked-a", "south", ALIASES);
    let second = Project::checkout("linked-b", "south", RETARGETED);
    for project in [&first, &second] {
        std::os::unix::fs::symlink(&shared, &project.build_directory).expect("link the target");
    }

    first.generate();
    second.generate();
    let built = [first.build(), second.build()];

    let _ = fs::remove_dir_all(&shared);
    built.iter().for_each(assert_builds);
}
