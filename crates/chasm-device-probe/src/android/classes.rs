//! Worktree declarations and layouts. Keep only parsed records between snapshots.
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use super::compose::{SourceLocation, package_hash};
use super::xml::Layout;
use crate::code::{MAX_FILE, without_text};
use chasm_protocol::DevicePlace;

#[derive(Default)]
pub(super) struct Cache {
    root: PathBuf,
    files: HashMap<String, (SystemTime, File)>,
}

enum File {
    Code(Code),
    Xml(Layout),
}

struct Code {
    hash: i32,
    line_ends: Vec<u32>,
    classes: Vec<(String, u32)>,
    functions: Vec<(String, u32)>,
}

type CodeFile<'a> = (&'a str, &'a Code);

#[derive(Default)]
pub(super) struct Index<'a> {
    classes: HashMap<&'a str, Option<DevicePlace>>,
    files: HashMap<(&'a str, i32), Option<CodeFile<'a>>>,
    pub layouts: HashMap<&'a str, Vec<(&'a str, &'a Layout)>>,
}

impl Cache {
    pub fn read(&mut self, root: &Path) -> Index<'_> {
        if self.root != root {
            self.files.clear();
            self.root = root.to_owned();
        }
        let mut old = std::mem::take(&mut self.files);
        for name in paths(root) {
            let path = Path::new(&name);
            let xml = path.extension().is_some_and(|ext| ext == "xml");
            if xml && !super::xml::is_layout(path) {
                continue;
            }
            let full = root.join(path);
            let Ok(meta) = full.symlink_metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() > MAX_FILE {
                continue;
            }
            let Ok(time) = meta.modified() else { continue };
            let file = if let Some((_, file)) = old.remove(&name).filter(|(t, _)| *t == time) {
                file
            } else {
                let Ok(text) = fs::read_to_string(full) else {
                    continue;
                };
                if xml {
                    let Some(layout) = Layout::parse(&text) else {
                        continue;
                    };
                    File::Xml(layout)
                } else {
                    File::Code(Code::parse(&text))
                }
            };
            self.files.insert(name, (time, file));
        }
        let mut index = Index::default();
        for (path, (_, file)) in &self.files {
            let name = path.rsplit('/').next().unwrap();
            match file {
                File::Xml(layout) => index
                    .layouts
                    .entry(name.trim_end_matches(".xml"))
                    .or_default()
                    .push((path, layout)),
                File::Code(code) => {
                    for hash in [code.hash, -1] {
                        index
                            .files
                            .entry((name, hash))
                            .and_modify(|v| *v = None)
                            .or_insert(Some((path, code)));
                    }
                    for (class, line) in &code.classes {
                        index
                            .classes
                            .entry(class)
                            .and_modify(|v| *v = None)
                            .or_insert_with(|| Some(place(path, *line)));
                    }
                }
            }
        }
        index
    }

    pub fn edited(&self, name: &str, built: SystemTime) -> bool {
        self.files.get(name).is_some_and(|(time, _)| *time > built)
    }
}

fn place(file: &str, line: u32) -> DevicePlace {
    DevicePlace {
        file: file.to_owned(),
        line: Some(line),
        ..Default::default()
    }
}

impl Index<'_> {
    pub fn class(&self, name: &str) -> Option<DevicePlace> {
        self.classes.get(name)?.clone()
    }

    pub fn call(&self, site: SourceLocation) -> Option<(DevicePlace, Option<DevicePlace>)> {
        let (file, code) = self.files.get(&(site.file, site.package_hash))?.as_ref()?;
        // A leading @offset has no previous line to inherit. Compiler
        // offsets count UTF-16 code units, including those in comments.
        let row = site.line.or_else(|| {
            let offset = site.offset?;
            let end = offset.checked_add(site.length.unwrap_or(0))?;
            (end <= *code.line_ends.last()?)
                .then(|| code.line_ends.partition_point(|&n| n <= offset) as u32 + 1)
        })?;
        let at = place(file, row);
        let declared = site.function.and_then(|name| {
            code.functions
                .iter()
                .rfind(|(f, line)| f == name && *line <= row)
                .map(|(_, line)| place(file, *line))
        });
        Some((at, declared))
    }
}

impl Code {
    fn parse(text: &str) -> Self {
        let clean = without_text(text);
        let mut offset = 0;
        let line_ends = text
            .split_inclusive('\n')
            .map(|line| {
                offset += line.encode_utf16().count() as u32;
                offset
            })
            .collect();
        let mut package = "";
        let mut classes = Vec::new();
        let mut functions = Vec::new();
        let mut enclosing = Vec::new();
        let mut pending = None;
        let mut depth = 0usize;
        for (i, line) in clean.lines().enumerate() {
            let row = i as u32 + 1;
            if let Some(rest) = line
                .trim_start()
                .strip_prefix("package")
                .filter(|s| s.starts_with(char::is_whitespace))
            {
                package = rest
                    .trim_start()
                    .split([';', ' ', '\t'])
                    .next()
                    .unwrap_or("");
            }
            let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
            let mut rest = line;
            while !rest.is_empty() {
                let len = rest.find(|c| !word(c)).unwrap_or(rest.len());
                if len > 0 {
                    let token = &rest[..len];
                    rest = &rest[len..];
                    let after = rest.trim_start();
                    if matches!(token, "class" | "object" | "interface") {
                        let name = after.split(|c| !word(c)).next().unwrap_or("");
                        if !name.is_empty() {
                            let full = if let Some((_, outer)) = enclosing.last() {
                                format!("{outer}${name}")
                            } else if package.is_empty() {
                                name.to_owned()
                            } else {
                                format!("{package}.{name}")
                            };
                            classes.push((full.clone(), row));
                            pending = Some(full);
                        }
                    } else if token == "fun" {
                        pending = None;
                        if let Some((prefix, _)) = after.split_once('(')
                            && let Some(name) = prefix
                                .trim_end()
                                .rsplit(|c| !word(c))
                                .next()
                                .filter(|s| !s.is_empty())
                        {
                            functions.push((name.to_owned(), row));
                        }
                    }
                    continue;
                }
                match rest.as_bytes()[0] {
                    b'{' => {
                        depth += 1;
                        if let Some(name) = pending.take() {
                            enclosing.push((depth, name));
                        }
                    }
                    b'}' => {
                        pending = None;
                        if enclosing.last().is_some_and(|(d, _)| *d == depth) {
                            enclosing.pop();
                        }
                        depth = depth.saturating_sub(1);
                    }
                    _ => {}
                }
                rest = &rest[rest.chars().next().unwrap().len_utf8()..];
            }
        }
        Self {
            hash: package_hash(package),
            line_ends,
            classes,
            functions,
        }
    }
}

const LIMIT: usize = 200_000;
fn skip(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "build" | "target" | "node_modules" | "vendor" | "out")
}

fn paths(root: &Path) -> Vec<String> {
    if root.ancestors().any(|dir| dir.join(".git").exists())
        && let Ok(out) = Command::new("git")
            .current_dir(root)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
                "*.kt",
                "*.java",
                "*.xml",
            ])
            .output()
        && out.status.success()
    {
        return out
            .stdout
            .split(|b| *b == 0)
            .filter_map(|s| std::str::from_utf8(s).ok())
            .filter(|s| !s.is_empty() && !s.split('/').any(skip))
            .take(LIMIT)
            .map(str::to_owned)
            .collect();
    }
    let mut dirs = vec![root.to_owned()];
    let mut files = Vec::new();
    let mut remaining = LIMIT;
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            if remaining == 0 {
                return files;
            }
            remaining -= 1;
            let name = entry.file_name();
            let Some(name) = name.to_str().filter(|s| !skip(s)) else {
                continue;
            };
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                dirs.push(entry.path());
            } else if name.ends_with(".kt") || name.ends_with(".java") || name.ends_with(".xml") {
                files.push(
                    entry
                        .path()
                        .strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    files
}
