//! Which build directory the running macros belong to, found without compiling its path in.
//!
//! A path from `env!` would make the macro library, and with it every crate that uses the
//! macros, differ between two checkouts of the same sources.

use std::path::{Path, PathBuf};

use boltffi_binding::RecordDirectory;

/// The record stores of the build directory this expansion belongs to.
///
/// rustc's own output folder comes first, because cargo passes it as the build directory is
/// written in the build, symlinks included. A process that is no compile, such as
/// rust-analyzer's proc-macro server, has none and falls back to [`beside_macros`].
pub fn records() -> Option<RecordDirectory> {
    [output_folder(std::env::args_os()), beside_macros()]
        .into_iter()
        .flatten()
        .find_map(|inside| inside.ancestors().find_map(RecordDirectory::existing))
}

/// The absolute `--out-dir` among rustc's arguments.
fn output_folder(arguments: impl Iterator<Item = std::ffi::OsString>) -> Option<PathBuf> {
    let mut arguments = arguments;
    while let Some(argument) = arguments.next() {
        if argument == "--out-dir" {
            return std::path::absolute(arguments.next()?).ok();
        }
        if let Some(folder) = argument
            .to_str()
            .and_then(|argument| argument.strip_prefix("--out-dir="))
        {
            return std::path::absolute(folder).ok();
        }
    }
    None
}

/// The file this macro library was loaded from, which cargo built in the build directory.
#[cfg(unix)]
fn beside_macros() -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr, c_char, c_int, c_void};
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    struct LoadedSymbol {
        file: *const c_char,
        base: *mut c_void,
        name: *const c_char,
        address: *mut c_void,
    }

    unsafe extern "C" {
        fn dladdr(address: *const c_void, symbol: *mut LoadedSymbol) -> c_int;
    }

    let mut symbol = LoadedSymbol {
        file: std::ptr::null(),
        base: std::ptr::null_mut(),
        name: std::ptr::null(),
        address: std::ptr::null_mut(),
    };
    let own_address = records as fn() -> Option<RecordDirectory> as *const c_void;
    // SAFETY: `symbol` has the layout of the C library's `Dl_info`, and `dladdr` only
    // writes to it.
    let found = unsafe { dladdr(own_address, &mut symbol) };
    if found == 0 || symbol.file.is_null() {
        return None;
    }
    // SAFETY: a successful `dladdr` leaves the loader's own string here, which lives as long
    // as the library stays loaded, and this function is part of that library.
    let file = unsafe { CStr::from_ptr(symbol.file) };
    std::path::absolute(Path::new(OsStr::from_bytes(file.to_bytes()))).ok()
}

/// The default target folder of the crate's workspace, because rust-analyzer loads a copy of
/// the macro library from a temporary folder here.
#[cfg(not(unix))]
fn beside_macros() -> Option<PathBuf> {
    Path::new(&std::env::var_os("CARGO_MANIFEST_DIR")?)
        .ancestors()
        .map(|folder| folder.join("target"))
        .find(|target| RecordDirectory::existing(target).is_some())
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::output_folder;

    #[test]
    fn the_output_folder_is_read_in_both_spellings() {
        let cases: [&[&str]; 2] = [
            &["rustc", "--crate-name", "app", "--out-dir", "/b/debug/deps"],
            &["rustc", "--out-dir=/b/debug/deps", "src/lib.rs"],
        ];
        for arguments in cases {
            let found = output_folder(arguments.iter().map(Into::into));
            assert_eq!(found.as_deref(), Some(Path::new("/b/debug/deps")));
        }
        assert_eq!(output_folder(["server"].iter().map(Into::into)), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_running_library_is_found_without_compiler_arguments() {
        let own = std::env::current_exe().expect("the test program has a path");
        let found = super::beside_macros().expect("the loader names the library");

        assert_eq!(
            found.canonicalize().expect("the library exists"),
            own.canonicalize().expect("the test program exists")
        );
    }
}
