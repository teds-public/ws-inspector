//! Loading `.proto` sources from disk and compiling them into a descriptor pool.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use prost_reflect::DescriptorPool;
use protox::Compiler;
use protox::file::{ChainFileResolver, File, FileResolver, GoogleFileResolver};

use crate::opcode::{self, OpcodeRegistry};

/// Files that sit next to schemas in common trees (Unity, Node) and are not schemas.
const IGNORED_EXTENSIONS: &[&str] = &["meta", "import", "js", "json", "txt"];
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_FILES: usize = 5_000;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoadReport {
    pub loaded: usize,
    pub skipped: usize,
    pub problems: Vec<String>,
}

impl LoadReport {
    pub fn summary(&self) -> String {
        let mut s = format!("{} .proto file(s) read", self.loaded);
        if self.skipped > 0 {
            s.push_str(&format!(", {} non-schema file(s) skipped", self.skipped));
        }
        if !self.problems.is_empty() {
            s.push_str(&format!(", {} problem(s)", self.problems.len()));
        }
        s
    }
}

/// The user's schema sources, keyed by import name, and what they compiled to.
#[derive(Default)]
pub struct SchemaSet {
    sources: BTreeMap<String, String>,
    pool: Option<DescriptorPool>,
    types: Vec<String>,
    opcodes: OpcodeRegistry,
    problems: Vec<String>,
}

impl SchemaSet {
    pub fn pool(&self) -> Option<&DescriptorPool> {
        self.pool.as_ref()
    }

    /// Message types that can be a decode root, sorted. Map entries are excluded.
    pub fn types(&self) -> &[String] {
        &self.types
    }

    pub fn opcodes(&self) -> &OpcodeRegistry {
        &self.opcodes
    }

    /// Compile errors and unresolved opcode types from the last compile.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    pub fn file_names(&self) -> impl Iterator<Item = &str> {
        self.sources.keys().map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }

    pub fn clear(&mut self) {
        *self = SchemaSet::default();
    }

    /// Reads a `.proto` file (named by its bare file name) or a folder (each file named
    /// by its path relative to the folder), merges it into the set and recompiles.
    pub fn load_path(&mut self, path: &Path) -> LoadReport {
        let mut report = LoadReport::default();
        let mut found = Vec::new();
        if path.is_dir() {
            collect_dir(path, path, &mut found, &mut report);
        } else if path.is_file() {
            match path.file_name().and_then(|n| n.to_str()) {
                Some(name) => found.push((name.to_string(), path.to_path_buf())),
                None => report
                    .problems
                    .push(format!("{}: unusable file name", path.display())),
            }
        } else {
            report
                .problems
                .push(format!("{}: not found", path.display()));
        }
        for (name, file) in found {
            match read_source(&file) {
                Ok(text) => {
                    self.sources.insert(name, text);
                    report.loaded += 1;
                }
                Err(e) => report.problems.push(format!("{}: {e}", file.display())),
            }
        }
        self.compile();
        report
    }

    /// Adds sources given as text. Used by tests and anything that already holds them.
    pub fn add_sources<I, N, S>(&mut self, files: I)
    where
        I: IntoIterator<Item = (N, S)>,
        N: Into<String>,
        S: Into<String>,
    {
        for (name, text) in files {
            self.sources.insert(name.into(), text.into());
        }
        self.compile();
    }

    fn compile(&mut self) {
        self.problems.clear();
        self.pool = None;
        self.types.clear();
        self.opcodes = OpcodeRegistry::default();
        if self.sources.is_empty() {
            return;
        }
        let mut chain = ChainFileResolver::new();
        chain.add(SourceResolver(self.sources.clone()));
        chain.add(GoogleFileResolver::new());
        let mut compiler = Compiler::with_file_resolver(chain);
        compiler.include_source_info(true).include_imports(true);
        // One file failing must not hide every other schema, so each is opened on its own.
        let mut opened = 0;
        for name in self.sources.keys() {
            match compiler.open_file(name) {
                Ok(_) => opened += 1,
                Err(e) => self.problems.push(format!("{name}: {e}")),
            }
        }
        if opened == 0 {
            return;
        }
        let pool = compiler.descriptor_pool();
        self.types = pool
            .all_messages()
            .filter(|m| !m.is_map_entry())
            .map(|m| m.full_name().to_string())
            .collect();
        self.types.sort();
        let (opcodes, unresolved) = opcode::read_registry(&pool);
        self.problems.extend(unresolved);
        self.opcodes = opcodes;
        self.pool = Some(pool);
    }
}

struct SourceResolver(BTreeMap<String, String>);

impl FileResolver for SourceResolver {
    fn open_file(&self, name: &str) -> Result<File, protox::Error> {
        match self.0.get(name) {
            Some(text) => File::from_source(name, text),
            None => Err(protox::Error::file_not_found(name)),
        }
    }
}

fn read_source(path: &Path) -> Result<String, String> {
    let meta = fs::metadata(path).map_err(|e| e.to_string())?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("larger than {} MiB", MAX_FILE_BYTES / 1024 / 1024));
    }
    fs::read_to_string(path).map_err(|e| e.to_string())
}

fn collect_dir(
    root: &Path,
    dir: &Path,
    found: &mut Vec<(String, PathBuf)>,
    report: &mut LoadReport,
) {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            report.problems.push(format!("{}: {e}", dir.display()));
            return;
        }
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name.starts_with('.') {
            report.skipped += 1;
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            collect_dir(root, &path, found, report);
            continue;
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if ext == "proto" {
            if found.len() >= MAX_FILES {
                report.problems.push(format!(
                    "more than {MAX_FILES} .proto files; the rest were not read"
                ));
                return;
            }
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            found.push((relative, path));
        } else if IGNORED_EXTENSIONS.contains(&ext.as_str()) {
            report.skipped += 1;
        } else {
            report
                .problems
                .push(format!("{}: not a .proto file", path.display()));
        }
    }
}
