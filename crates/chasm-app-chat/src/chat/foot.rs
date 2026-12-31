//! How the composer's foot fits a narrow pane. Its pills give up text in
//! a set order, each step with those before it, until the row holds
//! them: first the notes on what the next turn takes, then a speed pill
//! that says only "Standard", then the effort's and the mode's labels,
//! each for a short one, then the effort pill with any other speed pill,
//! and the mode pill, unless it
//! bypasses permissions, which always shows. Past the last step the model's name
//! is cut short; its mark and chevron stay.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{App, Bounds, EntityId, FontWeight, IntoElement, Pixels, Window, canvas, prelude::*};

use super::ChatView;
use crate::pickers::PillText;
use crate::pickers::model::DEFAULT_MODEL;
use crate::style;

/// What the foot's pills give up, in order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Squeeze {
    /// Everything shows.
    #[default]
    None,
    /// The "→ … from the next turn" notes go.
    Notes,
    /// A speed pill that says only "Standard" goes.
    Standard,
    /// The effort pill says "High", not "High effort".
    Effort,
    /// The mode pill says "Plan", not "Plan mode".
    Mode,
    /// The effort pill goes, and any speed pill.
    NoEffort,
    /// The mode pill goes.
    NoMode,
}

const STEPS: [Squeeze; 6] = [
    Squeeze::Notes,
    Squeeze::Standard,
    Squeeze::Effort,
    Squeeze::Mode,
    Squeeze::NoEffort,
    Squeeze::NoMode,
];

/// A setting pill's chevron, and its gap, in design px.
const SETTING_CHEVRON: f32 = 5. + 10.;
/// The pills' sides, chevron and gap, in design px.
const SETTING_CHROME: f32 = 6. + 6. + SETTING_CHEVRON;
/// The model pill's sides, less its negative margin, mark and gap.
const MODEL_CHROME: f32 = 6. + 6. - 6. + 14. + 5.;
/// The model pill's chevron, and its gap, when it opens a menu.
const MODEL_MENU: f32 = 5. + 10.;
/// The narrowest the model pill gets, its name cut away: its mark and,
/// with a menu, its chevron.
pub(super) fn model_min(menu: bool) -> f32 {
    MODEL_CHROME + if menu { MODEL_MENU } else { 0. }
}

/// Between a pill and its note, and between pills.
const NOTE_GAP: f32 = 6.;
const PILL_GAP: f32 = 4.;

/// The least squeeze that fits pills `need` design px wide in `room`,
/// `savings` being what each step gives back, in order. The last step
/// when none fits: what is left, the model's name gives up.
pub(super) fn squeeze(room: f32, need: f32, savings: [f32; 6]) -> Squeeze {
    if need <= room {
        return Squeeze::None;
    }
    let mut need = need;
    for (step, saving) in STEPS.into_iter().zip(savings) {
        need -= saving;
        if need <= room {
            return step;
        }
    }
    Squeeze::NoMode
}

impl PillText {
    /// Its label as `squeeze` leaves it, for the pill of `step`.
    pub(super) fn shown(&self, squeeze: Squeeze, step: Squeeze) -> &str {
        if squeeze >= step {
            &self.short
        } else {
            &self.label
        }
    }

    /// Its note, unless `squeeze` drops notes.
    pub(super) fn note(&self, squeeze: Squeeze) -> Option<&str> {
        self.note.as_deref().filter(|_| squeeze < Squeeze::Notes)
    }
}

/// The foot row's room for its pills, in design px, as last laid out.
#[derive(Clone, Default)]
pub(super) struct Room(Rc<Cell<Option<f32>>>);

impl Room {
    /// Records the row's room as it is laid out, drawing `view` again
    /// when it changed.
    pub fn track(&self, view: EntityId) -> impl IntoElement {
        let room = self.0.clone();
        canvas(
            move |bounds: Bounds<Pixels>, window: &mut Window, _: &mut App| {
                let zoom = window.rem_size() / chasm_ui::tokens::REM;
                let width = f32::from(bounds.size.width) / zoom;
                if room.replace(Some(width)) != Some(width) {
                    window.on_next_frame(move |_, cx| cx.notify(view));
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
    }
}

impl ChatView {
    /// How much the foot's pills give up to fit the room they had last
    /// frame; nothing before the foot is laid out.
    pub(super) fn foot_squeeze(&self, window: &Window, cx: &App) -> Squeeze {
        let Some(room) = self.foot_room.0.get() else {
            return Squeeze::None;
        };
        let width = |text: &str, size| {
            crate::window::text_width(window, text, size, FontWeight::NORMAL).ceil()
        };
        let mut need = 0.;
        let mut pills: usize = 0;
        let mut savings = [0.; 6];
        let mut note = |note: Option<&str>, need: &mut f32| {
            if let Some(note) = note {
                let w = NOTE_GAP + width(note, style::ty::CAPTION);
                *need += w;
                savings[0] += w;
            }
        };
        if let Some((view, menu)) = self.model_view(cx) {
            pills += 1;
            let name = match self.model_listing(cx) {
                true => super::meta::LISTING_MODEL,
                false => view.now.as_deref().unwrap_or(DEFAULT_MODEL),
            };
            need += MODEL_CHROME + width(name, style::ty::LABEL);
            if menu {
                need += MODEL_MENU;
            }
        }
        // An effort pill without efforts to choose, before the agent lists
        // them, has neither bars nor a chevron.
        let effort_chrome = match self.efforts(cx) {
            Some(e) => SETTING_CHROME + super::settings::effort_bars_width(e.len()),
            None => SETTING_CHROME - SETTING_CHEVRON,
        };
        // Each with the step that shortens it and the one that hides it.
        let settings = [
            (2, Some(4), self.effort_text(cx), effort_chrome),
            (
                3,
                (!self.bypasses(cx)).then_some(5),
                self.mode_text(cx),
                SETTING_CHROME,
            ),
        ];
        let mut shorter = [0.; 6];
        for (step, hide, text, chrome) in settings {
            let Some(text) = text else { continue };
            pills += 1;
            let label = width(&text.label, style::ty::LABEL);
            let short = width(&text.short, style::ty::LABEL);
            need += chrome + label;
            shorter[step] = label - short;
            if let Some(hide) = hide {
                shorter[hide] = PILL_GAP + chrome + short;
            }
            note(text.note.as_deref(), &mut need);
        }
        if let Some((label, standard)) = self.speed_label(cx) {
            pills += 1;
            let speed = SETTING_CHROME + width(&label, style::ty::LABEL);
            need += speed;
            savings[if standard { 1 } else { 4 }] += speed + PILL_GAP;
        }
        for (saving, more) in savings.iter_mut().zip(shorter) {
            *saving += more;
        }
        need += PILL_GAP * pills.saturating_sub(1) as f32;
        squeeze(room, need, savings)
    }
}
