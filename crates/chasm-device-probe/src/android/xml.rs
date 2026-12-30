//! An included hierarchy reports its own layout resource, starting a new
//! tree even though its root has a parent in the containing layout.
use super::{RawView, classes::Index};
use crate::code::short;
use chasm_protocol::{DevicePlace, SourceCertainty};
use roxmltree::Document;
use std::collections::HashMap;
use std::path::Path;

pub(super) fn is_layout(path: &Path) -> bool {
    let Some(dir) = path.parent() else {
        return false;
    };
    dir.parent().is_some_and(|p| p.ends_with("res"))
        && dir
            .file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s == "layout" || s.starts_with("layout-"))
}

pub(super) struct Layout(Vec<Element>);
struct Element {
    line: u32,
    tag: String,
    id: Option<String>,
    parent: Option<usize>,
    sibling: usize,
}

impl Layout {
    pub fn parse(text: &str) -> Option<Self> {
        let doc = Document::parse(text).ok()?;
        let mut elements = Vec::new();
        let mut indices = HashMap::new();
        let mut counts = HashMap::new();
        for node in doc.descendants().filter(|n| n.is_element()) {
            let parent = node.parent().and_then(|p| indices.get(&p.id()).copied());
            let sibling = counts.entry(parent).or_insert(0);
            let id = node
                .attribute(("http://schemas.android.com/apk/res/android", "id"))
                .and_then(|s| s.strip_prefix("@+id/").or_else(|| s.strip_prefix("@id/")));
            indices.insert(node.id(), elements.len());
            elements.push(Element {
                line: doc.text_pos_at(node.range().start).row,
                tag: node
                    .attribute("class")
                    .unwrap_or(node.tag_name().name())
                    .to_owned(),
                id: id.map(str::to_owned),
                parent,
                sibling: *sibling,
            });
            *sibling += 1;
        }
        Some(Self(elements))
    }
}

fn unique<T>(mut iter: impl Iterator<Item = T>) -> Option<T> {
    let first = iter.next()?;
    iter.next().is_none().then_some(first)
}

#[derive(Default)]
pub(super) struct Matching<'a> {
    matched: Vec<Option<(&'a str, usize)>>,
    counts: HashMap<Option<u32>, usize>,
}

impl<'a> Matching<'a> {
    pub fn next(
        &mut self,
        index: &Index<'a>,
        view: &RawView,
    ) -> Option<(DevicePlace, SourceCertainty)> {
        let sibling = self.counts.entry(view.parent).or_default();
        let position = *sibling;
        *sibling += 1;
        let parent = view
            .parent
            .and_then(|i| self.matched.get(i as usize))
            .copied()
            .flatten();
        self.matched.push(None);
        let layouts = index.layouts.get(view.layout.as_deref()?)?;
        // A qualifier can introduce IDs absent from the default layout.
        let with_id = view.id.as_ref().and_then(|id| {
            unique(
                layouts
                    .iter()
                    .filter(|(_, layout)| layout.0.iter().any(|e| e.id.as_ref() == Some(id))),
            )
        });
        let (file, layout) = with_id
            .or_else(|| {
                unique(
                    layouts
                        .iter()
                        .filter(|(file, _)| file.contains("res/layout/")),
                )
            })
            .or_else(|| unique(layouts.iter()))?;
        let parent = parent.filter(|(f, _)| f == file).map(|(_, i)| i);
        let elements = || layout.0.iter().enumerate();
        let by_id = view
            .id
            .as_ref()
            .and_then(|id| unique(elements().filter(|(_, e)| e.id.as_ref() == Some(id))));
        let found =
            by_id.or_else(|| {
                let tag = short(&view.class);
                let candidates = elements().filter(|(_, e)| {
                    let name = short(&e.tag);
                    (e.id.is_none() || e.id == view.id)
                        && (e.tag == view.class
                            || name == tag
                            || tag.strip_prefix("AppCompat") == Some(name)
                            || tag.strip_prefix("Material") == Some(name))
                });
                unique(candidates.clone().filter(|(_, e)| {
                    e.parent == parent && (parent.is_none() || e.sibling == position)
                }))
                .or_else(|| unique(candidates))
            });
        let mut at = DevicePlace {
            file: (*file).to_owned(),
            ..Default::default()
        };
        if let Some((i, element)) = found {
            *self.matched.last_mut().unwrap() = Some((file, i));
            at.line = Some(element.line);
            Some((at, SourceCertainty::Line))
        } else {
            Some((at, SourceCertainty::File))
        }
    }
}
