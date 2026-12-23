//! Per-invocation source records read back from a compiled artifact.
//!
//! Each `#[data]`/`#[export]` invocation emits one framed record into a dedicated link
//! section. The frame constants here mirror `boltffi_core::capture` byte for byte; the
//! two crates cannot share them without a dependency cycle, so `boltffi_tests` pins the
//! round-trip between the const writer and this reader.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use boltffi_ast::PackageInfo;
use serde::{Deserialize, Serialize};

use super::{SourceFragment, TypeNode};

/// Frame marker for one per-invocation source record.
pub const SOURCE_RECORD_MAGIC: &[u8; 8] = b"BFFISRC1";

/// Mach-O section name carrying source records, without the segment.
pub const SOURCE_SECTION_MACH_O_NAME: &str = "__boltffisrc";

/// ELF/COFF/wasm section name carrying source records.
pub const SOURCE_SECTION_OBJECT_NAME: &str = ".boltffisrc";

/// Returns whether a section name carries per-invocation source records.
pub fn is_source_record_section(name: &str) -> bool {
    name == SOURCE_SECTION_MACH_O_NAME || name == SOURCE_SECTION_OBJECT_NAME
}

/// One per-invocation source record, frame-decoded but not yet interpreted.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct RawSourceRecord {
    /// Cargo package that compiled the emitting invocation.
    pub package: PackageInfo,
    /// `module_path!()` at the emitting invocation.
    pub module: String,
    /// Slot descriptors, resolved by rustc at each referenced type's definition site.
    pub slots: Vec<String>,
    /// JSON payload describing the invocation's declaration.
    pub json: Vec<u8>,
}

impl RawSourceRecord {
    /// The crate that compiled the emitting invocation.
    pub fn crate_name(&self) -> &str {
        self.module.split("::").next().unwrap_or(&self.module)
    }

    /// The canonical id of the declaration the record describes.
    pub fn declared_id(&self) -> Option<String> {
        serde_json::from_slice::<SourceFragment>(&self.json)
            .ok()?
            .declared_id(self.crate_name())
    }

    /// The ids of the declarations the record's slots name. A slot that does not parse names
    /// none here; aggregation and expansion both report it.
    fn referenced_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for slot in &self.slots {
            if let Ok(node) = serde_json::from_str::<TypeNode>(slot) {
                node.declarations(&mut |id, _| ids.push(id.to_owned()));
            }
        }
        ids
    }
}

/// Bytes read from a compiled artifact's source-record section.
///
/// A section holds one record per macro invocation; records are length-prefixed so
/// concatenated statics remain parseable after the linker merges them.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SourceRecordSectionBytes<'bytes> {
    bytes: &'bytes [u8],
}

impl<'bytes> SourceRecordSectionBytes<'bytes> {
    /// Stores the raw section bytes.
    pub const fn new(bytes: &'bytes [u8]) -> Self {
        Self { bytes }
    }

    /// Decodes every source record in section order.
    pub fn records(self) -> Result<Vec<RawSourceRecord>, SourceRecordError> {
        let mut offset = 0;
        std::iter::from_fn(|| {
            (offset < self.bytes.len()).then(|| {
                let record = self.record_at(offset);
                offset = record.as_ref().map_or(self.bytes.len(), |(_, next)| *next);
                record.map(|(record, _)| record)
            })
        })
        .collect()
    }

    fn record_at(self, offset: usize) -> Result<(RawSourceRecord, usize), SourceRecordError> {
        let mut cursor = Cursor {
            bytes: self.bytes,
            at: offset,
            record: offset,
        };
        let magic = cursor.take(SOURCE_RECORD_MAGIC.len())?;
        if magic != SOURCE_RECORD_MAGIC {
            return Err(SourceRecordError::InvalidMagic { offset });
        }
        let payload_length = cursor.length_u64()?;
        let payload_end = cursor
            .at
            .checked_add(payload_length)
            .filter(|end| *end <= self.bytes.len())
            .ok_or(SourceRecordError::Truncated { offset })?;

        let name = cursor.string_u16()?;
        let version = cursor.string_u16()?;
        let module = cursor.string_u16()?;
        let slot_count = cursor.value_u16()?;
        let slots = (0..slot_count)
            .map(|_| cursor.string_u16())
            .collect::<Result<Vec<_>, _>>()?;
        let json_length = cursor.value_u32()?;
        let json = cursor.take(json_length)?.to_vec();

        if cursor.at != payload_end {
            return Err(SourceRecordError::PayloadLengthMismatch { offset });
        }

        let record = RawSourceRecord {
            package: PackageInfo::new(name, Some(version).filter(|value| !value.is_empty())),
            module,
            slots,
            json,
        };
        Ok((record, payload_end))
    }
}

struct Cursor<'bytes> {
    bytes: &'bytes [u8],
    at: usize,
    record: usize,
}

impl<'bytes> Cursor<'bytes> {
    fn take(&mut self, length: usize) -> Result<&'bytes [u8], SourceRecordError> {
        let end = self
            .at
            .checked_add(length)
            .ok_or(SourceRecordError::Truncated {
                offset: self.record,
            })?;
        let bytes = self
            .bytes
            .get(self.at..end)
            .ok_or(SourceRecordError::Truncated {
                offset: self.record,
            })?;
        self.at = end;
        Ok(bytes)
    }

    fn value_u16(&mut self) -> Result<usize, SourceRecordError> {
        let bytes = self.take(size_of::<u16>())?;
        Ok(u16::from_le_bytes(bytes.try_into().expect("u16 width")) as usize)
    }

    fn value_u32(&mut self) -> Result<usize, SourceRecordError> {
        let bytes = self.take(size_of::<u32>())?;
        let value = u32::from_le_bytes(bytes.try_into().expect("u32 width"));
        usize::try_from(value).map_err(|_| SourceRecordError::Truncated {
            offset: self.record,
        })
    }

    fn length_u64(&mut self) -> Result<usize, SourceRecordError> {
        let bytes = self.take(size_of::<u64>())?;
        let value = u64::from_le_bytes(bytes.try_into().expect("u64 width"));
        usize::try_from(value).map_err(|_| SourceRecordError::TooLarge {
            offset: self.record,
            length: value,
        })
    }

    fn string_u16(&mut self) -> Result<String, SourceRecordError> {
        let length = self.value_u16()?;
        let bytes = self.take(length)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| SourceRecordError::InvalidUtf8 {
            offset: self.record,
        })
    }
}

/// Source-record frame decoding failure.
#[derive(Debug)]
pub enum SourceRecordError {
    /// A record does not start with the source-record marker.
    InvalidMagic {
        /// Byte offset of the invalid record.
        offset: usize,
    },
    /// A record ended before its header or payload was complete.
    Truncated {
        /// Byte offset of the truncated record.
        offset: usize,
    },
    /// A record length cannot be represented on this platform.
    TooLarge {
        /// Byte offset of the record.
        offset: usize,
        /// Payload length written in the record header.
        length: u64,
    },
    /// The declared payload length disagrees with the decoded fields.
    PayloadLengthMismatch {
        /// Byte offset of the record.
        offset: usize,
    },
    /// A record string field is not UTF-8.
    InvalidUtf8 {
        /// Byte offset of the record.
        offset: usize,
    },
}

impl std::fmt::Display for SourceRecordError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidMagic { offset } => {
                write!(formatter, "source record at {offset} has an invalid marker")
            }
            Self::Truncated { offset } => {
                write!(formatter, "source record at {offset} is truncated")
            }
            Self::TooLarge { offset, length } => write!(
                formatter,
                "source record at {offset} declares an unrepresentable length {length}"
            ),
            Self::PayloadLengthMismatch { offset } => write!(
                formatter,
                "source record at {offset} declares a payload length its fields disagree with"
            ),
            Self::InvalidUtf8 { offset } => write!(
                formatter,
                "source record at {offset} holds a non-UTF-8 string field"
            ),
        }
    }
}

impl std::error::Error for SourceRecordError {}

/// A package of a records build and the canonical directory of its manifest.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoveredPackage {
    /// The package, as its records name it.
    pub package: PackageInfo,
    /// The canonical directory of its manifest.
    pub directory: PathBuf,
}

/// Source records of a workspace's last records build, kept for the builds after it.
///
/// `boltffi generate` writes one store per package after its records build, into the build
/// directory that ordinary builds of the workspace use. Later builds read them so an
/// invocation learns which declaration every type it names resolves to, as rustc resolved it,
/// whatever spelling the signature uses. A crate tracks its own package's store and reads no
/// other, so a changed declaration recompiles the crates that reach it and no others.
///
/// Workspaces that share a build directory keep their stores apart (see
/// [`RecordDirectory`](super::RecordDirectory)), and a store lists the crates it covers, so a
/// crate never reads the records of another workspace.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RecordStore {
    version: u32,
    crates: Vec<PathBuf>,
    records: Vec<StoredRecord>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
struct StoredRecord {
    package: String,
    package_version: Option<String>,
    module: String,
    slots: Vec<String>,
    json: String,
}

impl RecordStore {
    /// The directory of stores, one per workspace, relative to Cargo's build directory.
    pub const DIRECTORY: &'static str = "boltffi/records";

    /// The file name of a portable store inside a copied crate folder.
    pub const PORTABLE_FILE: &'static str = "boltffi-records.json";

    /// The environment variable that names a portable store file for a build.
    ///
    /// A build of a copied crate has no store in its build directory, so a packager
    /// ships a portable store with the crate and names it here.
    pub const PORTABLE_ENV: &'static str = "BOLTFFI_RECORD_STORE";

    const VERSION: u32 = 2;

    /// Keeps the records of one records build for the crates whose canonical manifest
    /// directories `crates` lists.
    ///
    /// The records are sorted, because cargo reports artifacts in the order it finished them
    /// and every covered crate is rebuilt when the bytes of its store change.
    pub fn new(records: &[RawSourceRecord], crates: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut crates = crates.into_iter().collect::<Vec<_>>();
        crates.sort();
        crates.dedup();
        let mut records = records
            .iter()
            .map(|record| StoredRecord {
                package: record.package.name.clone(),
                package_version: record.package.version.clone(),
                module: record.module.clone(),
                slots: record.slots.clone(),
                json: String::from_utf8_lossy(&record.json).into_owned(),
            })
            .collect::<Vec<_>>();
        records.sort();
        Self {
            version: Self::VERSION,
            crates,
            records,
        }
    }

    /// One store for each of `packages`, also for those without records, so that a crate has
    /// a store to track before its first declaration appears.
    ///
    /// A store holds the package's own records and every declaration they reach through
    /// their slots. Of declarations that share an id it takes the last in record order, the
    /// one a store of all records resolves the id to.
    pub fn per_package(
        records: &[RawSourceRecord],
        packages: &[CoveredPackage],
    ) -> Vec<(PackageInfo, Self)> {
        let sorted = Self::new(records, []).records();
        let declared = sorted
            .iter()
            .enumerate()
            .filter_map(|(index, record)| Some((record.declared_id()?, index)))
            .collect::<HashMap<_, _>>();
        let references = sorted
            .iter()
            .map(|record| {
                record
                    .referenced_ids()
                    .iter()
                    .filter_map(|id| declared.get(id).copied())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let mut by_identity = packages.iter().collect::<Vec<_>>();
        by_identity.sort_by(|left, right| identity(&left.package).cmp(&identity(&right.package)));
        by_identity
            .chunk_by(|left, right| left.package == right.package)
            .map(|same| {
                let package = &same[0].package;
                let own = (0..sorted.len()).filter(|index| sorted[*index].package == *package);
                let kept = reached(own.collect(), &references)
                    .into_iter()
                    .map(|index| sorted[index].clone())
                    .collect::<Vec<_>>();
                let crates = same.iter().map(|covered| covered.directory.clone());
                (package.clone(), Self::new(&kept, crates))
            })
            .collect()
    }

    /// Returns whether the store holds the records of the crate whose canonical manifest
    /// directory is `manifest_directory`.
    pub fn covers(&self, manifest_directory: &Path) -> bool {
        self.crates
            .binary_search_by(|covered| covered.as_path().cmp(manifest_directory))
            .is_ok()
    }

    /// Reads a store, or returns `None` when the text is not a store of this version.
    pub fn from_json(text: &str) -> Option<Self> {
        serde_json::from_str::<Self>(text)
            .ok()
            .filter(|store| store.version == Self::VERSION)
    }

    /// Returns the store as JSON.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string(self)
    }

    /// Returns the stored records.
    pub fn records(&self) -> Vec<RawSourceRecord> {
        self.records
            .iter()
            .map(|record| RawSourceRecord {
                package: PackageInfo::new(record.package.clone(), record.package_version.clone()),
                module: record.module.clone(),
                slots: record.slots.clone(),
                json: record.json.clone().into_bytes(),
            })
            .collect()
    }

    /// The store for a copy of the crate folder at `root`.
    ///
    /// The store keeps every record. It keeps only the covered crates inside `root`, as
    /// paths relative to `root`, so the store names no folder of the packing machine.
    pub fn portable(mut self, root: &Path) -> Self {
        self.crates = self
            .crates
            .iter()
            .filter_map(|covered| relative(root, covered))
            .collect();
        self
    }

    /// The store with each covered crate inside `root` as a path relative to it. A crate
    /// elsewhere, such as one from a registry, stays absolute.
    pub fn relative_to(mut self, root: &Path) -> Self {
        for covered in &mut self.crates {
            if let Some(inside) = relative(root, covered) {
                *covered = inside;
            }
        }
        self.crates.sort();
        self
    }

    /// The store with each relative covered crate resolved against `base`.
    ///
    /// A portable store lists its crates relative to the copied crate folder, and a store in
    /// a build directory relative to its workspace. An absolute entry stays as it is.
    pub fn resolved_against(mut self, base: &Path) -> Self {
        for covered in &mut self.crates {
            if covered.is_relative() {
                let joined = base.join(&*covered);
                *covered = joined.canonicalize().unwrap_or(joined);
            }
        }
        self.crates.sort();
        self.crates.dedup();
        self
    }
}

fn identity(package: &PackageInfo) -> (&str, Option<&str>) {
    (&package.name, package.version.as_deref())
}

/// `start` and every record it leads to through `references`, in order.
fn reached(start: Vec<usize>, references: &[Vec<usize>]) -> Vec<usize> {
    let mut seen = vec![false; references.len()];
    let mut pending = start;
    while let Some(index) = pending.pop() {
        if !std::mem::replace(&mut seen[index], true) {
            pending.extend(&references[index]);
        }
    }
    (0..seen.len()).filter(|index| seen[*index]).collect()
}

/// `path` relative to `root`, or `None` when it lies elsewhere. The parts are joined with
/// `/`, so a store written on Windows reads on other hosts.
fn relative(root: &Path, path: &Path) -> Option<PathBuf> {
    let inside = path.strip_prefix(root).ok()?;
    let parts: Vec<_> = inside.iter().map(|part| part.to_string_lossy()).collect();
    Some(PathBuf::from(parts.join("/")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_keeps_its_records_exactly() {
        let records = vec![RawSourceRecord {
            package: PackageInfo::new("demo-app", Some("1.2.3".to_owned())),
            module: "demo_app::geometry".to_owned(),
            slots: vec![r#"{"id":"demo_app::geometry::Point","fingerprint":"0a1b"}"#.to_owned()],
            json: br#"{"function":{"id":"$self::norm"}}"#.to_vec(),
        }];

        let store = RecordStore::new(&records, [PathBuf::from("/work/demo-app")]);
        let read = RecordStore::from_json(&store.to_json().expect("store serializes"))
            .expect("a store of this version reads back");

        assert_eq!(read.records(), records);
    }

    #[test]
    fn the_order_records_were_read_in_does_not_change_the_store() {
        let record = |package: &str, module: &str, name: &str| RawSourceRecord {
            package: PackageInfo::new(package, None),
            module: module.to_owned(),
            slots: Vec::new(),
            json: format!(r#"{{"record":{{"id":"$self::{name}"}}}}"#).into_bytes(),
        };
        let mut records = vec![
            record("units", "units::length", "Metre"),
            record("app", "app::shapes", "Point"),
            record("app", "app::shapes", "Line"),
        ];
        let store = |records: &[RawSourceRecord]| {
            RecordStore::new(records, [PathBuf::from("/work/app")])
                .to_json()
                .expect("the store serializes")
        };

        let first = store(&records);
        records.rotate_left(1);
        assert_eq!(store(&records), first);
        records.reverse();
        assert_eq!(store(&records), first);
    }

    fn declared(krate: &str, name: &str, fields: &str, slots: &[&str]) -> RawSourceRecord {
        RawSourceRecord {
            package: PackageInfo::new(krate, None),
            module: krate.to_owned(),
            slots: slots.iter().map(|slot| (*slot).to_owned()).collect(),
            json: format!(
                r#"{{"interned_string_pool":{{"id":"$self::{name}","values":[{fields}]}}}}"#
            )
            .into_bytes(),
        }
    }

    /// `app::Route` holds `app::Leg`s, whose slots name `units::Length` as some spelling
    /// resolved it. `maps` declares nothing yet.
    fn workspace_records() -> Vec<RawSourceRecord> {
        let leg = r#"{"shape":"Vec","args":[{"id":"app::Leg","fingerprint":"1"}]}"#;
        vec![
            declared("units", "Length", "", &[]),
            declared("units", "Mass", "", &[]),
            declared(
                "app",
                "Leg",
                "",
                &[r#"{"id":"units::si::Length","fingerprint":"1"}"#],
            ),
            declared("app", "Route", "", &[leg]),
        ]
    }

    fn stores(records: &[RawSourceRecord]) -> Vec<(PackageInfo, RecordStore)> {
        let packages = ["app", "maps", "units"].map(|name| CoveredPackage {
            package: PackageInfo::new(name, None),
            directory: Path::new("/work").join(name),
        });
        RecordStore::per_package(records, &packages)
    }

    #[test]
    fn a_change_reaches_the_stores_of_the_packages_that_can_read_it_and_no_others() {
        let changed = |index: usize, record: RawSourceRecord| {
            let mut records = workspace_records();
            records[index] = record;
            records
        };
        let with = |record: RawSourceRecord| {
            let mut records = workspace_records();
            records.push(record);
            records
        };
        let without = |index: usize| {
            let mut records = workspace_records();
            records.remove(index);
            records
        };
        let new_slot = r#"{"id":"units::si::Length","fingerprint":"2"}"#;
        let retargeted = r#"{"id":"units::Mass","fingerprint":"1"}"#;
        let cases: [(&str, Vec<RawSourceRecord>, &[&str]); 9] = [
            ("nothing", workspace_records(), &[]),
            (
                "own type",
                changed(3, declared("app", "Route", "\"x\"", &[])),
                &["app"],
            ),
            (
                "type reached through another record of another crate",
                changed(0, declared("units", "Length", "\"x\"", &[])),
                &["app", "units"],
            ),
            (
                "type no other package reaches",
                changed(1, declared("units", "Mass", "\"x\"", &[])),
                &["units"],
            ),
            (
                "only a slot",
                changed(2, declared("app", "Leg", "", &[new_slot])),
                &["app"],
            ),
            (
                "alias target",
                changed(2, declared("app", "Leg", "", &[retargeted])),
                &["app"],
            ),
            (
                "first type of a package",
                with(declared("maps", "Tile", "", &[])),
                &["maps"],
            ),
            ("type removed", without(3), &["app"]),
            ("referenced type removed", without(0), &["app", "units"]),
        ];

        let before = stores(&workspace_records());
        for (label, records, expected) in cases {
            let changed = stores(&records)
                .into_iter()
                .zip(&before)
                .filter(|(after, before)| after != *before)
                .map(|((package, _), _)| package.name)
                .collect::<Vec<_>>();
            assert_eq!(changed, expected, "{label}");
        }
    }

    #[test]
    fn a_packages_store_resolves_what_it_reaches_to_the_same_record_as_the_whole_store() {
        let mut records = workspace_records();
        records.push(RawSourceRecord {
            package: PackageInfo::new("units", Some("2.0.0".to_owned())),
            ..declared("units", "Length", "\"newer\"", &[])
        });
        let last = |records: &[RawSourceRecord]| {
            records
                .iter()
                .rfind(|record| record.declared_id().as_deref() == Some("units::Length"))
                .cloned()
        };

        let whole = RecordStore::new(&records, []).records();
        let (_, app) = &stores(&records)[0];
        assert!(last(&whole).is_some());
        assert_eq!(last(&app.records()), last(&whole));
    }

    #[test]
    fn a_store_of_another_version_is_not_read() {
        let text = r#"{"version":1,"records":[]}"#;

        assert!(RecordStore::from_json(text).is_none());
    }

    #[test]
    fn a_store_covers_only_the_crates_it_lists() {
        let store = RecordStore::new(
            &[],
            [
                PathBuf::from("/work/app"),
                PathBuf::from("/work/units"),
                PathBuf::from("/work/app"),
            ],
        );

        assert!(store.covers(Path::new("/work/app")));
        assert!(store.covers(Path::new("/work/units")));
        assert!(!store.covers(Path::new("/elsewhere/app")));
    }

    #[test]
    fn a_portable_store_keeps_only_the_crates_inside_the_copy_and_covers_them_after_the_move() {
        let store = RecordStore::new(
            &[],
            [
                PathBuf::from("/work/app"),
                PathBuf::from("/work/app/units"),
                PathBuf::from("/home/me/.cargo/registry/src/dep-1.0.0"),
            ],
        );

        let portable = store.portable(Path::new("/work/app"));
        let text = portable.to_json().expect("the store serializes");
        assert!(!text.contains("/home/me"), "{text}");
        assert!(!text.contains("/work/app"), "{text}");

        let moved = RecordStore::from_json(&text)
            .expect("the portable store reads back")
            .resolved_against(Path::new("/gems/app/crate"));
        assert!(moved.covers(Path::new("/gems/app/crate")));
        assert!(moved.covers(Path::new("/gems/app/crate/units")));
        assert!(!moved.covers(Path::new("/work/app")));
    }

    #[test]
    fn a_store_relative_to_its_workspace_still_covers_every_crate() {
        let crates = ["/work/app", "/work/app/units", "/registry/dep-1.0.0"].map(PathBuf::from);
        let store = RecordStore::new(&[], crates.clone()).relative_to(Path::new("/work/app"));

        let text = store.to_json().expect("the store serializes");
        assert!(!text.contains("/work"), "{text}");
        let read = store.resolved_against(Path::new("/work/app"));
        for covered in &crates {
            assert!(read.covers(covered), "{}", covered.display());
        }
    }

    fn frame(package: &str, version: &str, module: &str, slots: &[&str], json: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        for field in [package, version, module] {
            payload.extend_from_slice(&(field.len() as u16).to_le_bytes());
            payload.extend_from_slice(field.as_bytes());
        }
        payload.extend_from_slice(&(slots.len() as u16).to_le_bytes());
        for slot in slots {
            payload.extend_from_slice(&(slot.len() as u16).to_le_bytes());
            payload.extend_from_slice(slot.as_bytes());
        }
        payload.extend_from_slice(&(json.len() as u32).to_le_bytes());
        payload.extend_from_slice(json);

        let mut bytes = SOURCE_RECORD_MAGIC.to_vec();
        bytes.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&payload);
        bytes
    }

    #[test]
    fn decodes_concatenated_records_in_section_order() {
        let mut bytes = frame(
            "demo",
            "1.0.0",
            "demo::geometry",
            &[r#"{"id":"demo::Point"}"#],
            br#"{"kind":"record"}"#,
        );
        bytes.extend_from_slice(&frame("demo", "", "demo", &[], br#"{"kind":"function"}"#));

        let records = SourceRecordSectionBytes::new(&bytes)
            .records()
            .expect("both records decode");
        assert_eq!(records.len(), 2, "section holds one record per invocation");
        assert_eq!(
            records[0].package,
            PackageInfo::new("demo", Some("1.0.0".into()))
        );
        assert_eq!(records[0].module, "demo::geometry");
        assert_eq!(records[0].slots, vec![r#"{"id":"demo::Point"}"#.to_owned()]);
        assert_eq!(records[0].json, br#"{"kind":"record"}"#);
        assert_eq!(
            records[1].package,
            PackageInfo::new("demo", None),
            "an empty version decodes as no version"
        );
        assert!(records[1].slots.is_empty(), "records may carry no slots");
    }

    #[test]
    fn rejects_a_wrong_marker() {
        let mut bytes = frame("demo", "", "demo", &[], b"{}");
        bytes[0] = b'X';
        let error = SourceRecordSectionBytes::new(&bytes)
            .records()
            .expect_err("marker mismatch fails");
        assert!(
            matches!(error, SourceRecordError::InvalidMagic { offset: 0 }),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn rejects_a_truncated_record() {
        let bytes = frame("demo", "", "demo", &[], b"{}");
        let error = SourceRecordSectionBytes::new(&bytes[..bytes.len() - 1])
            .records()
            .expect_err("short section fails");
        assert!(
            matches!(
                error,
                SourceRecordError::Truncated { offset: 0 }
                    | SourceRecordError::PayloadLengthMismatch { offset: 0 }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn rejects_a_payload_length_that_disagrees_with_fields() {
        let mut bytes = frame("demo", "", "demo", &[], b"{}");
        let length = u64::from_le_bytes(bytes[8..16].try_into().expect("u64 width"));
        bytes[8..16].copy_from_slice(&(length + 4).to_le_bytes());
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        let error = SourceRecordSectionBytes::new(&bytes)
            .records()
            .expect_err("padding after fields fails");
        assert!(
            matches!(
                error,
                SourceRecordError::PayloadLengthMismatch { offset: 0 }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn matches_only_the_source_sections() {
        assert!(is_source_record_section("__boltffisrc"));
        assert!(is_source_record_section(".boltffisrc"));
        assert!(!is_source_record_section("__boltffi"));
        assert!(!is_source_record_section(".boltffi"));
    }
}
