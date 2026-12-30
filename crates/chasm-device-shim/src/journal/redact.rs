//! What a record may say. Every entry passes through [`entry`] on its way to
//! the file, so nothing that adds a record has to think of it.
//!
//! - What Chasm or the system named stays as it is, whatever was entered:
//!   IDs, actors, classes, processes, bundles, files, and the words of the
//!   format itself. No secret gets there, and a reader needs them.
//! - All other text comes from an app, from what was entered or from what an
//!   action was aimed at. Every secret in it is replaced.
//! - Text is cut to its bounds after that, never before.
//!
//! The entries are taken apart field by field, so that a new field doesn't
//! compile until it is decided which it is.

use chasm_device_protocol::journal::{ActionNote, Crash, Entry, LogLine};
use chasm_device_protocol::{
    ActionResult, Aim, Change, ElementRef, InputEvent, Node, Outside, Selector, Step, StepPart,
    Stop, Target, TreeDiff, UiTree, clip,
};

use super::Privacy;
use crate::secrets::{Known, REDACTED};

/// Enough of a crash report for the threads that matter.
const MAX_REPORT: usize = 256 << 10;

/// `entry` as it may be written.
pub(super) fn entry(known: &Known, entry: Entry, privacy: Privacy) -> Entry {
    let mut entry = match entry {
        Entry::Input { actor, action, .. } if privacy == Privacy::Secret => {
            Entry::SecureInput { actor, action }
        }
        other => other,
    };
    match &mut entry {
        Entry::Input {
            actor: _,
            action: _,
            event,
            error,
        } => {
            match event {
                InputEvent::Text { text } => known.hide(&mut text.0),
                InputEvent::Touch { .. }
                | InputEvent::Key { .. }
                | InputEvent::Button { .. }
                | InputEvent::Rotate { .. }
                | InputEvent::Fold { .. } => {}
            }
            if let Some(error) = error {
                known.hide(error);
                clip(error);
            }
        }
        Entry::ActionStarted {
            id: _,
            actor: _,
            action,
            step: _,
        } => hide_in_note(known, action),
        Entry::Aimed { action: _, aim } => {
            let Aim {
                element,
                frame: _,
                at: _,
                hold_ms: _,
            } = aim;
            if let Some(element) = element {
                hide_in_element(known, element);
                let ElementRef {
                    id: _,
                    class,
                    identifier,
                    label,
                } = element;
                clip(class);
                [identifier, label].into_iter().flatten().for_each(clip);
            }
        }
        Entry::Step(Step {
            id: _,
            actor: _,
            part,
        }) => {
            hide_in_step(known, part);
            part.clip();
        }
        Entry::ActionFinished { id: _, result } => {
            strip_diff(&mut result.diff);
            hide_in_result(known, result);
            result.bound();
        }
        Entry::Tree(tree) => clean_tree(known, tree),
        Entry::Log(line) => {
            let LogLine {
                level: _,
                process,
                subsystem,
                category,
                message,
            } = line;
            clip(process);
            for text in [subsystem, category, message] {
                known.hide(text);
                clip(text);
            }
        }
        Entry::Crash(crash) => {
            let Crash {
                process,
                bundle: _,
                reason,
                frames,
                file: _,
                report,
            } = crash;
            clip(process);
            for text in std::iter::once(reason).chain(frames) {
                known.hide(text);
                clip(text);
            }
            known.hide_in_json(report);
            report.truncate(report.floor_char_boundary(MAX_REPORT));
        }
        Entry::Header(_)
        | Entry::Lost { .. }
        | Entry::Ended { .. }
        | Entry::Device(_)
        | Entry::Control { .. }
        | Entry::SecureInput { .. }
        | Entry::LogsDropped { .. }
        | Entry::Media(_)
        | Entry::Paused { .. }
        | Entry::Unknown => {}
    }
    entry
}

/// Makes `tree` what may be written of it.
pub(super) fn clean_tree(known: &Known, tree: &mut UiTree) {
    let UiTree {
        app: _,
        nodes,
        truncated: _,
        unseen: _,
        closing: _,
    } = &mut *tree;
    for node in nodes {
        strip(node);
        hide_in_node(known, node);
    }
    tree.bound();
}

fn hide_in_note(known: &Known, note: &mut ActionNote) {
    let targets = match note {
        ActionNote::Tap { target } | ActionNote::Type { target } => [target.as_mut(), None],
        ActionNote::Drag { from, to } => [from.as_mut(), to.as_mut()],
        ActionNote::Wait { after } => {
            match after {
                Some(Outside::OpenedUrl { url }) => known.hide(url),
                Some(Outside::Launched { bundle: _ }) | None => {}
            }
            return;
        }
        ActionNote::Key {}
        | ActionNote::Button { .. }
        | ActionNote::Rotate { .. }
        | ActionNote::Fold { .. } => return,
    };
    for target in targets.into_iter().flatten() {
        match target {
            Target::Element(element) => hide_in_element(known, element),
            Target::Match(selector) => hide_in_selector(known, selector),
            Target::Point(_) => {}
        }
    }
}

/// The words of a step are an agent's own: what it looks for may be a secret
/// only in part, or in other letters.
fn hide_in_step(known: &Known, part: &mut StepPart) {
    let quotes = matches!(part, StepPart::Ended { .. });
    for text in part.texts() {
        if quotes {
            let pieces = text.split('"').enumerate();
            let shown = pieces.map(|(n, piece)| match n % 2 == 1 && known.is_told_by(piece) {
                true => REDACTED,
                false => piece,
            });
            *text = shown.collect::<Vec<_>>().join("\"");
        } else if known.is_told_by(text) {
            *text = REDACTED.to_owned();
        }
        known.hide(text);
    }
}

fn hide_in_selector(known: &Known, selector: &mut Selector) {
    let Selector {
        identifier,
        label,
        class: _,
        text,
    } = selector;
    hide_in_all(known, [identifier, label, text]);
}

fn hide_in_element(known: &Known, element: &mut ElementRef) {
    let ElementRef {
        id: _,
        class: _,
        identifier,
        label,
    } = element;
    hide_in_all(known, [identifier, label]);
}

fn hide_in_node(known: &Known, node: &mut Node) {
    let Node {
        element,
        kind: _,
        parent: _,
        value,
        placeholder,
        frame: _,
        traits: _,
    } = node;
    hide_in_element(known, element);
    hide_in_all(known, [value, placeholder]);
}

fn hide_in_all<const N: usize>(known: &Known, texts: [&mut Option<String>; N]) {
    texts.into_iter().flatten().for_each(|t| known.hide(t));
}

fn hide_in_result(known: &Known, result: &mut ActionResult) {
    let ActionResult {
        stop,
        delivered: _,
        met: _,
        unanswered: _,
        typed: _,
        diff,
        unseen: _,
        noisy,
        errors,
    } = result;
    hide_in_stop(known, stop);
    let TreeDiff {
        added,
        removed,
        changed,
        moved,
        truncated: _,
    } = diff;
    let changed = changed
        .iter_mut()
        .flat_map(|Change { before, after }| [before, after]);
    let nodes = added.iter_mut().chain(removed).chain(changed);
    nodes.for_each(|n| hide_in_node(known, n));
    let named = moved.iter_mut().chain(noisy);
    named.for_each(|e| hide_in_element(known, e));
    errors.iter_mut().for_each(|e| known.hide(e));
}

fn hide_in_stop(known: &Known, stop: &mut Stop) {
    match stop {
        Stop::Stale { detail: text }
        | Stop::Unavailable { why: text }
        | Stop::Failed { error: text } => known.hide(text),
        Stop::TakenOver { by: _ }
        | Stop::Settled
        | Stop::StillBusy
        | Stop::LimitReached
        | Stop::Unreadable
        | Stop::Cancelled
        | Stop::NotFound
        | Stop::Ambiguous { .. }
        | Stop::Interrupted
        | Stop::DeviceLost => {}
    }
}

/// Hides secrets in the value of an element on its way to a client. Its
/// label stays, as part of what names the element.
pub(super) fn hide_in_answered_node(known: &Known, node: &mut Node) {
    node.value.iter_mut().for_each(|v| known.hide(v));
}

/// The same in a result.
pub(super) fn hide_in_answer(known: &Known, result: &mut ActionResult) {
    hide_in_stop(known, &mut result.stop);
    let diff = &mut result.diff;
    let changed = diff.changed.iter_mut();
    changed
        .flat_map(|c| [&mut c.before, &mut c.after])
        .chain(diff.added.iter_mut().chain(&mut diff.removed))
        .for_each(|n| hide_in_answered_node(known, n));
    result.errors.iter_mut().for_each(|e| known.hide(e));
}

fn strip_diff(diff: &mut TreeDiff) {
    diff.added.iter_mut().for_each(strip);
    diff.removed.iter_mut().for_each(strip);
    for change in &mut diff.changed {
        // A field that was secure on either side shows the same text on
        // both.
        if change.before.is_secure() || change.after.is_secure() {
            change.before.value = None;
            change.after.value = None;
        }
    }
}

/// A secure field's value is dots, which tell how long the text is, or the
/// text itself while the app shows it.
fn strip(node: &mut Node) {
    if node.is_secure() {
        node.value = None;
    }
}
