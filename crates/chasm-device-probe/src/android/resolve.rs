use super::{
    RawAndroidScreen, RawView,
    classes::{Cache, Index},
    compose, xml,
};
use crate::{
    Shown,
    code::short,
    plain,
    views::{CALLERS, holds},
};
use chasm_protocol::{DevicePart, DevicePlace, DeviceSource, SourceCertainty};
use std::path::Path;
use std::time::SystemTime;

#[derive(Default)]
pub struct AndroidResolver {
    cache: Cache,
}

impl AndroidResolver {
    pub fn resolve(
        &mut self,
        worktree: &Path,
        raw: &RawAndroidScreen,
        shown: &[Shown],
        built_at: Option<SystemTime>,
        scrub: impl Fn(&str) -> String,
    ) -> (Vec<DevicePart>, Vec<String>) {
        let index = self.cache.read(worktree);
        let mut parts = Vec::new();
        let mut notes = Vec::new();
        let mut empty = false;
        let density = if raw.density > 0. { raw.density } else { 1. };
        let scale = |frame: [i32; 4]| frame.map(|px| px as f32 / density);
        for window in &raw.windows {
            let mut matching = xml::Matching::default();
            let mut views = Vec::new();
            for view in &window.views {
                let parent = view.parent.and_then(|i| views.get(i as usize)).copied();
                let host = parts.len() as u32;
                views.push(host);
                let frame = scale(view.frame);
                let source = view_source(&index, view, matching.next(&index, view));
                parts.push(DevicePart {
                    parent,
                    frame,
                    draws: view.draws,
                    name: short(&view.class).to_owned(),
                    text: view.text.clone(),
                    identifier: view.id.clone(),
                    source,
                });
                if short(&view.class) == "AndroidComposeView" && view.compose.is_empty() {
                    empty = true;
                    for item in shown.iter().filter(|s| holds(&frame, &s.frame)) {
                        parts.push(DevicePart {
                            parent: Some(host),
                            frame: item.frame,
                            name: item.kind.clone(),
                            text: item.text.clone(),
                            identifier: item.identifier.clone(),
                            draws: true,
                            source: parts[host as usize].source.clone(),
                        });
                    }
                }
                let mut parents = Vec::new();
                for (raw, group) in view.compose.iter().zip(compose::groups(&view.compose)) {
                    let parent = raw
                        .parent
                        .and_then(|i| parents.get(i as usize))
                        .copied()
                        .unwrap_or(host);
                    let outer = parts[parent as usize].source.as_ref();
                    let source = group
                        .site
                        .and_then(|site| {
                            let (at, declared) = index.call(site)?;
                            let callers = outer
                                .into_iter()
                                .filter(|s| s.certainty != SourceCertainty::File)
                                .flat_map(|s| std::iter::once(&s.at).chain(&s.callers))
                                .filter(|p| **p != at)
                                .take(CALLERS)
                                .cloned()
                                .collect();
                            Some(DeviceSource {
                                at,
                                declared,
                                callers,
                                certainty: SourceCertainty::Line,
                                view: site.function.map(str::to_owned),
                                uses: Vec::new(),
                                edited: false,
                            })
                        })
                        .or_else(|| outer.cloned());
                    let Some(bounds) = group.frame else {
                        parents.push(parent);
                        continue;
                    };
                    parents.push(parts.len() as u32);
                    parts.push(DevicePart {
                        parent: Some(parent),
                        frame: scale(bounds),
                        name: group.name.unwrap_or("Compose").to_owned(),
                        text: raw.text.clone(),
                        draws: raw.draws,
                        source,
                        identifier: None,
                    });
                }
            }
        }
        let clean = |s: &str| plain(&scrub(s));
        let optional =
            |s: &mut Option<String>| *s = s.as_deref().map(clean).filter(|s| !s.is_empty());
        for part in &mut parts {
            part.name = clean(&part.name);
            optional(&mut part.text);
            optional(&mut part.identifier);
            if let Some(source) = &mut part.source {
                optional(&mut source.view);
                source.edited =
                    built_at.is_some_and(|built| self.cache.edited(&source.at.file, built));
            }
        }
        if empty {
            notes.push("Launch the app with Chasm to inspect Compose source locations.".to_owned());
        }
        if parts.iter().all(|p| p.source.is_none()) {
            notes.push("No Android sources matched this worktree. Check that the app is a debug build of this project.".to_owned());
        }
        (parts, notes)
    }
}

fn view_source(
    index: &Index,
    view: &RawView,
    xml: Option<(DevicePlace, SourceCertainty)>,
) -> Option<DeviceSource> {
    let custom = index.class(&view.class);
    let mut owners = [view.fragment.as_deref(), view.activity.as_deref()]
        .into_iter()
        .flatten()
        .filter_map(|name| Some((name, index.class(name)?)))
        .peekable();
    let name = if custom.is_some() {
        Some(view.class.as_str())
    } else {
        owners.peek().map(|(name, _)| *name)
    };
    let (at, certainty, declared) = if let Some((at, certainty)) = xml {
        (at, certainty, custom)
    } else {
        (
            custom.or_else(|| owners.next().map(|(_, at)| at))?,
            SourceCertainty::File,
            None,
        )
    };
    Some(DeviceSource {
        at,
        certainty,
        declared,
        view: name.map(|n| short(n).to_owned()),
        callers: owners.map(|(_, at)| at).collect(),
        uses: Vec::new(),
        edited: false,
    })
}
