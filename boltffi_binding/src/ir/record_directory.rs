//! Where the record stores of a build directory live, and which workspace each belongs to.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::RecordStore;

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

/// The records folder of one workspace.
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

    /// Writes the store of the workspace whose canonical root is `workspace`.
    ///
    /// The lock covers the choice of the folder and the writing, so two workspaces that
    /// generate at the same time never take the same one. A file that already holds its
    /// text is left alone, because a build tracks it by modification time.
    pub fn write(&self, workspace: &Path, store: RecordStore) -> io::Result<()> {
        fs::create_dir_all(&self.path)?;
        let lock = File::create(self.path.join(Self::LOCK_FILE))?;
        lock.lock()?;
        self.claim(workspace)?.write(store)
    }

    fn claim(&self, workspace: &Path) -> io::Result<WorkspaceRecords> {
        let mut number = 0;
        loop {
            let marker = self.marker_file(number);
            if !marker.exists() {
                let text = serde_json::to_string(&Marker {
                    workspace: workspace.to_path_buf(),
                })?;
                replace(&marker, &text)?;
            }
            match WorkspaceRecords::read(&marker) {
                Some(records) if records.workspace == workspace => return Ok(records),
                _ => number += 1,
            }
        }
    }

    fn marker_file(&self, number: usize) -> PathBuf {
        self.path.join(format!("{number}.json"))
    }
}

impl WorkspaceRecords {
    const STORE_FILE: &'static str = "store.json";

    /// The canonical root of the workspace, which the store's relative crates start from.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// The workspace's store file.
    pub fn store_file(&self) -> PathBuf {
        self.folder.join(Self::STORE_FILE)
    }

    fn read(marker: &Path) -> Option<Self> {
        let Marker { workspace } = serde_json::from_slice(&fs::read(marker).ok()?).ok()?;
        Some(Self {
            folder: marker.with_extension(""),
            workspace,
        })
    }

    fn write(&self, store: RecordStore) -> io::Result<()> {
        fs::create_dir_all(&self.folder)?;
        let text = store.relative_to(&self.workspace).to_json()?;
        replace(&self.store_file(), &text)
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

    fn store(workspace: &str) -> RecordStore {
        RecordStore::new(&[], [Path::new(workspace).join("app")])
    }

    #[test]
    fn checkouts_with_their_own_build_directories_keep_equal_files_under_equal_names() {
        let scratch = Scratch::new("equal");
        let written = ["/work/first", "/elsewhere/second"].map(|workspace| {
            let build = scratch.0.join(workspace.trim_start_matches('/'));
            let directory = RecordDirectory::new(&build);
            directory
                .write(Path::new(workspace), store(workspace))
                .expect("the store is written");
            let file = directory.workspaces()[0].store_file();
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
            directory
                .write(Path::new(name), store(name))
                .expect("the store is written");
        }

        let workspaces = directory.workspaces();
        let roots = workspaces
            .iter()
            .map(|records| records.workspace().to_path_buf())
            .collect::<Vec<_>>();
        assert_eq!(roots, [Path::new("/work/first"), Path::new("/work/second")]);
        assert_ne!(workspaces[0].store_file(), workspaces[1].store_file());
    }

    #[test]
    fn a_marker_that_cannot_be_read_hides_no_other_workspace() {
        let scratch = Scratch::new("damaged");
        let directory = RecordDirectory::new(&scratch.0);
        for name in ["/work/first", "/work/second"] {
            directory
                .write(Path::new(name), store(name))
                .expect("the store is written");
        }

        fs::write(directory.marker_file(0), "{").expect("the marker is damaged");
        directory
            .write(Path::new("/work/third"), store("/work/third"))
            .expect("the store is written");

        let roots = directory
            .workspaces()
            .iter()
            .map(|records| records.workspace().to_path_buf())
            .collect::<Vec<_>>();
        assert_eq!(roots, [Path::new("/work/second"), Path::new("/work/third")]);
    }
}
