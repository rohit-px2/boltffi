//! Where the record stores of a build directory live, and which workspace each belongs to.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use boltffi_ast::PackageInfo;
use serde::{Deserialize, Serialize};

use super::{CoveredPackage, RawSourceRecord, RecordStore};

/// The record stores in one build directory, one numbered folder per workspace.
///
/// A workspace takes the first free number and keeps it, so a workspace that has its build
/// directory to itself always writes to the same place. Beside each folder a marker file
/// names the workspace. No crate tracks the marker, and the stores name the crates inside
/// the workspace relative to it, so two checkouts of one commit keep equal stores under
/// equal names while workspaces that share a build directory stay apart.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordDirectory {
    path: PathBuf,
}

/// The records folder of one workspace, with one store file per package.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceRecords {
    folder: PathBuf,
    workspace: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Marker {
    workspace: PathBuf,
}

impl RecordDirectory {
    const LOCK_FILE: &'static str = "lock";

    /// The record stores that builds in `build_directory` read.
    pub fn new(build_directory: &Path) -> Self {
        Self {
            path: build_directory.join(RecordStore::DIRECTORY),
        }
    }

    /// The build directory's records when `generate` has written any.
    pub fn existing(build_directory: &Path) -> Option<Self> {
        Some(Self::new(build_directory)).filter(|directory| directory.path.is_dir())
    }

    /// The records of every workspace that builds here.
    pub fn workspaces(&self) -> Vec<WorkspaceRecords> {
        (0..)
            .map(|number| self.marker_file(number))
            .take_while(|marker| marker.exists())
            .filter_map(|marker| WorkspaceRecords::read(&marker))
            .collect()
    }

    /// Writes the stores of `packages` for the workspace whose canonical root is `workspace`.
    ///
    /// The lock covers the choice of the folder and the writing, so two workspaces that
    /// generate at the same time never take the same one. The marker comes last, so it only
    /// ever stands beside complete stores. A file that already holds its
    /// text is left alone, because a build tracks it by modification time.
    pub fn write(
        &self,
        workspace: &Path,
        records: &[RawSourceRecord],
        packages: &[CoveredPackage],
    ) -> io::Result<()> {
        fs::create_dir_all(&self.path)?;
        let lock = File::create(self.path.join(Self::LOCK_FILE))?;
        lock.lock()?;
        let marker = self.marker_of(workspace);
        let owned = WorkspaceRecords {
            folder: marker.with_extension(""),
            workspace: workspace.to_path_buf(),
        };
        owned.write(records, packages)?;
        replace(
            &marker,
            &serde_json::to_string(&Marker {
                workspace: owned.workspace,
            })?,
        )
    }

    /// The marker that names `workspace`, or the first one that does not exist yet.
    fn marker_of(&self, workspace: &Path) -> PathBuf {
        let mut number = 0;
        loop {
            let marker = self.marker_file(number);
            let free = !marker.exists();
            if free || WorkspaceRecords::read(&marker).is_some_and(|it| it.workspace == workspace) {
                return marker;
            }
            number += 1;
        }
    }

    fn marker_file(&self, number: usize) -> PathBuf {
        self.path.join(format!("{number}.json"))
    }
}

impl WorkspaceRecords {
    /// The canonical root of the workspace, which the store's relative crates start from.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The store file of `package`.
    pub fn store_file(&self, package: &PackageInfo) -> PathBuf {
        let version = package.version.as_deref().unwrap_or_default();
        self.folder.join(format!("{}-{version}.json", package.name))
    }

    fn read(marker: &Path) -> Option<Self> {
        let Marker { workspace } = serde_json::from_slice(&fs::read(marker).ok()?).ok()?;
        Some(Self {
            folder: marker.with_extension(""),
            workspace,
        })
    }

    /// Writes each package's store and removes the files of packages that left the
    /// workspace, which makes cargo compile a crate that tracked one again.
    fn write(&self, records: &[RawSourceRecord], packages: &[CoveredPackage]) -> io::Result<()> {
        fs::create_dir_all(&self.folder)?;
        let mut written = Vec::new();
        for (package, store) in RecordStore::per_package(records, packages) {
            let file = self.store_file(&package);
            replace(&file, &store.relative_to(&self.workspace).to_json()?)?;
            written.push(file);
        }
        written.sort();
        for entry in fs::read_dir(&self.folder)? {
            let file = entry?.path();
            if written.binary_search(&file).is_err() {
                fs::remove_file(file)?;
            }
        }
        Ok(())
    }
}

/// Puts `text` in `path` in one step, unless the file already holds it, so a build that
/// reads at the same time never sees half a file.
fn replace(path: &Path, text: &str) -> io::Result<()> {
    if fs::read(path).is_ok_and(|kept| kept == text.as_bytes()) {
        return Ok(());
    }
    let unfinished = path.with_extension("new");
    fs::write(&unfinished, text)?;
    fs::rename(&unfinished, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "boltffi-record-directory-{label}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("the scratch folder is created");
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn package(name: &str) -> PackageInfo {
        PackageInfo::new(name, Some("1.0.0".to_owned()))
    }

    fn write(directory: &RecordDirectory, workspace: &str, packages: &[&str]) {
        let packages = packages.iter().map(|name| CoveredPackage {
            package: package(name),
            directory: Path::new(workspace).join(name),
        });
        directory
            .write(Path::new(workspace), &[], &packages.collect::<Vec<_>>())
            .expect("the stores are written");
    }

    #[test]
    fn checkouts_with_their_own_build_directories_keep_equal_files_under_equal_names() {
        let scratch = Scratch::new("equal");
        let written = ["/work/first", "/elsewhere/second"].map(|workspace| {
            let build = scratch.0.join(workspace.trim_start_matches('/'));
            let directory = RecordDirectory::new(&build);
            write(&directory, workspace, &["app"]);
            let file = directory.workspaces()[0].store_file(&package("app"));
            let text = fs::read_to_string(&file).expect("the store is read");
            let name = file.strip_prefix(&build).expect("inside").to_path_buf();
            (name, text)
        });

        assert_eq!(written[0], written[1]);
    }

    #[test]
    fn workspaces_that_share_a_build_directory_keep_their_own_folders() {
        let scratch = Scratch::new("shared");
        let directory = RecordDirectory::new(&scratch.0);
        let names = ["/work/first", "/work/second", "/work/first"];
        for name in names {
            write(&directory, name, &["app"]);
        }

        let workspaces = directory.workspaces();
        let roots = workspaces
            .iter()
            .map(|records| records.workspace().to_path_buf())
            .collect::<Vec<_>>();
        assert_eq!(roots, [Path::new("/work/first"), Path::new("/work/second")]);
        let app = package("app");
        assert_ne!(
            workspaces[0].store_file(&app),
            workspaces[1].store_file(&app)
        );
    }

    #[test]
    fn a_marker_that_cannot_be_read_hides_no_other_workspace() {
        let scratch = Scratch::new("damaged");
        let directory = RecordDirectory::new(&scratch.0);
        for name in ["/work/first", "/work/second"] {
            write(&directory, name, &["app"]);
        }

        fs::write(directory.marker_file(0), "{").expect("the marker is damaged");
        write(&directory, "/work/third", &["app"]);

        let roots = directory
            .workspaces()
            .iter()
            .map(|records| records.workspace().to_path_buf())
            .collect::<Vec<_>>();
        assert_eq!(roots, [Path::new("/work/second"), Path::new("/work/third")]);
    }

    #[test]
    fn stores_that_could_not_be_written_completely_have_no_marker() {
        let scratch = Scratch::new("incomplete");
        let directory = RecordDirectory::new(&scratch.0);
        let blocked = directory.path.join("0");
        fs::create_dir_all(blocked.join("a-folder")).expect("a folder blocks the clean-up");

        let app = CoveredPackage {
            package: package("app"),
            directory: PathBuf::from("/work/app"),
        };
        let packages = [app];
        assert!(directory.write(Path::new("/work"), &[], &packages).is_err());
        assert!(directory.workspaces().is_empty());

        fs::remove_dir(blocked.join("a-folder")).expect("the folder is removed");
        write(&directory, "/work", &["app"]);
        assert!(
            directory.workspaces()[0]
                .store_file(&package("app"))
                .is_file()
        );
    }

    #[test]
    fn a_package_keeps_a_store_until_it_leaves_the_workspace() {
        let scratch = Scratch::new("leaves");
        let directory = RecordDirectory::new(&scratch.0);
        let present = |name| {
            directory.workspaces()[0]
                .store_file(&package(name))
                .is_file()
        };

        write(&directory, "/work", &["app", "units"]);
        assert!(present("app") && present("units"), "without any record");
        write(&directory, "/work", &["app"]);
        assert!(present("app") && !present("units"));
    }
}
