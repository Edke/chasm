//! The profile switcher: the sidebar's profile button, and the menu under
//! it that picks whose projects and sessions the window shows. Neither
//! shows with fewer than two profiles.

use chasm_protocol::{Availability, ProfileRow};
use chasm_ui::float::Floats as _;
use chasm_ui::in_view::in_view;
use chasm_ui::tip::Beside as _;
use gpui::{
    App, ClickEvent, Context, Div, EventEmitter, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    MouseButton, Pixels, Rgba, SharedString, Stateful, Window, div, prelude::*, px,
};

use crate::icons::{Icon, icon};
use crate::paths::tilde;
use crate::sidebar::SidebarModel;
use crate::style;
use crate::style::Typed as _;
use crate::titlebar;

/// The switcher's key context: while it has the keys, no shortcut runs.
pub const KEY_CONTEXT: &str = "ProfileSwitcher";

/// How tall a row is.
const ROW: f32 = 44.;

/// One profile as the switcher lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: String,
    pub label: String,
    /// `#rrggbb`.
    pub color: String,
    /// Its roots, `~` for the home directory.
    pub roots: Vec<String>,
    /// Its agents waiting on the user.
    pub needs: usize,
    /// Its agents not archived.
    pub live: usize,
    /// What its row's tooltip says.
    pub tip: String,
}

/// The profiles of `all`, every profile's rows, as the switcher lists
/// them.
pub fn entries(all: &SidebarModel) -> Vec<Entry> {
    (all.profiles.iter())
        .map(|p| {
            let (needs, live) = all.counts(&p.id);
            Entry {
                id: p.id.clone(),
                label: p.label.clone(),
                color: p.color.clone(),
                roots: p.roots.iter().map(|r| tilde(r)).collect(),
                needs,
                live,
                tip: tip(p),
            }
        })
        .collect()
}

/// Where profile `p`'s projects are, and the harnesses it can't start.
fn tip(p: &ProfileRow) -> String {
    let mut tip = match p.roots.as_slice() {
        [] => "Projects outside every other profile's directories.".to_owned(),
        roots => {
            let roots: Vec<_> = roots.iter().map(|r| tilde(r)).collect();
            format!("Projects under {}.", roots.join(", "))
        }
    };
    for h in &p.harnesses {
        match &h.availability {
            Availability::Unavailable { reason } => {
                tip.push_str(&format!(" {}: {reason}.", h.harness.display_name()));
            }
            Availability::SignedOut { .. } => {
                tip.push_str(&format!(" {}: not signed in.", h.harness.display_name()));
            }
            Availability::Ready {} | Availability::Missing { .. } => {}
        }
    }
    tip
}

/// Which row is highlighted, of `len` rows with `active`'s the current.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SwitcherState {
    len: usize,
    pub active: usize,
    pub highlighted: usize,
}

impl SwitcherState {
    /// The next profile highlighted first, so opening it and confirming
    /// flips between two.
    pub fn new(len: usize, active: usize) -> Self {
        let len = len.max(1);
        Self {
            len,
            active,
            highlighted: (active + 1) % len,
        }
    }

    /// None of `len` rows current, `highlighted`'s highlighted.
    pub fn asking(len: usize, highlighted: usize) -> Self {
        let len = len.max(1);
        Self {
            len,
            active: len,
            highlighted: highlighted % len,
        }
    }

    pub fn next(&mut self) {
        self.highlighted = (self.highlighted + 1) % self.len;
    }

    pub fn prev(&mut self) {
        self.highlighted = (self.highlighted + self.len - 1) % self.len;
    }

    pub fn hover(&mut self, at: usize) {
        if at < self.len {
            self.highlighted = at;
        }
    }
}

/// What the menu asks of the window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SwitcherEvent {
    /// Show profile `id`'s rows; the key that chose it, if a key did.
    Chose(String, Option<&'static str>),
    Dismissed(Option<&'static str>),
}

/// The open menu, which has the keys.
pub struct Switcher {
    focus: FocusHandle,
    entries: Vec<Entry>,
    state: SwitcherState,
    /// Its left edge: the profile button's.
    left: Pixels,
    /// The directory it chooses a profile for, `~` for the home
    /// directory, rather than the profile to show.
    asking: Option<String>,
    /// The machine whose profiles they are, as "on two-a", if there are
    /// several.
    machine: Option<String>,
}

impl Switcher {
    /// The menu with `active`'s row current; or, `asking` for a
    /// directory, with none current and `active`'s highlighted.
    pub fn new(
        entries: Vec<Entry>,
        active: &str,
        asking: Option<&str>,
        left: Pixels,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let at = entries.iter().position(|e| e.id == active).unwrap_or(0);
        let state = match asking {
            Some(_) => SwitcherState::asking(entries.len(), at),
            None => SwitcherState::new(entries.len(), at),
        };
        Self {
            focus,
            state,
            entries,
            left,
            asking: asking.map(tilde),
            machine: None,
        }
    }

    /// Says that the profiles are those `machine`, as "on two-a".
    pub fn on_machine(mut self, machine: Option<String>) -> Self {
        self.machine = machine;
        self
    }

    /// What the menu says above the profiles to show.
    fn heading(&self) -> Option<String> {
        let machine = self.machine.as_ref().filter(|_| self.asking.is_none())?;
        Some(format!("Profiles {machine}"))
    }

    /// Moves the highlight to the next profile, as ⌃P does while open.
    pub fn next(&mut self, cx: &mut Context<Self>) {
        self.state.next();
        cx.notify();
    }

    /// Lists `entries` instead, the same profile highlighted if it is
    /// still listed.
    pub fn set_entries(&mut self, entries: Vec<Entry>, cx: &mut Context<Self>) {
        if entries == self.entries {
            return;
        }
        let id = |at: usize| self.entries.get(at).map(|e| e.id.clone());
        let (active, highlighted) = (id(self.state.active), id(self.state.highlighted));
        let at = |id: Option<String>| entries.iter().position(|e| Some(&e.id) == id.as_ref());
        let mut state = match self.asking {
            Some(_) => SwitcherState::asking(entries.len(), 0),
            None => SwitcherState::new(entries.len(), at(active).unwrap_or(0)),
        };
        if let Some(h) = at(highlighted) {
            state.hover(h);
        }
        self.state = state;
        self.entries = entries;
        cx.notify();
    }

    fn choose(&mut self, at: usize, key: Option<&'static str>, cx: &mut Context<Self>) {
        if let Some(entry) = self.entries.get(at) {
            cx.emit(SwitcherEvent::Chose(entry.id.clone(), key));
        }
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let k = &event.keystroke;
        let m = k.modifiers;
        let plain = !m.control && !m.alt && !m.platform && !m.shift;
        match k.key.as_str() {
            "p" if m.control && !m.alt && !m.platform => self.next(cx),
            "n" if m.control && !m.alt && !m.platform => self.next(cx),
            "down" if plain => self.next(cx),
            "up" if plain => {
                self.state.prev();
                cx.notify();
            }
            "enter" if plain => self.choose(self.state.highlighted, Some("enter"), cx),
            "escape" => cx.emit(SwitcherEvent::Dismissed(Some("escape"))),
            _ => {}
        }
    }

    fn row(&self, at: usize, entry: &Entry, cx: &mut Context<Self>) -> Stateful<Div> {
        #[cfg(test)]
        tests::BUILT_ROWS.with(|n| n.set(n.get() + 1));
        let current = at == self.state.active;
        let highlighted = at == self.state.highlighted;
        let count = if self.asking.is_some() {
            div()
        } else if entry.needs > 0 {
            div()
                .flex()
                .items_center()
                .gap(style::r(5.))
                .text_color(style::wait())
                .child(dot(style::wait(), 6.))
                .child(SharedString::from(format!(
                    "{} need{} you",
                    entry.needs,
                    if entry.needs == 1 { "s" } else { "" }
                )))
        } else {
            div()
                .text_color(style::faint())
                .child(SharedString::from(format!("{} live", entry.live)))
        };
        let end = div()
            .flex_none()
            .w(style::r(20.))
            .flex()
            .justify_end()
            .when(current, |d| {
                d.child(icon(Icon::Check, style::icon::I12).text_color(style::muted()))
            })
            .when(!current && highlighted, |d| d.child(keycap("↵")));
        let tip = SharedString::from(entry.tip.clone());
        div()
            .id(("profile", at))
            .h(style::r(ROW))
            .flex_none()
            .flex()
            .items_center()
            .gap(style::r(10.))
            .pl(style::r(10.))
            .pr(style::r(8.))
            .rounded(style::radius::R6)
            .cursor_pointer()
            .when(highlighted, |d| d.bg(style::sel()))
            .tooltip_beside(move |_, cx| crate::tooltip::text(tip.clone(), cx))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if *hovered && this.state.highlighted != at {
                    this.state.hover(at);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.choose(at, None, cx)))
            .child(dot(color(&entry.color), 8.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .truncate()
                            .ty(style::ty::LABEL)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if current || highlighted {
                                style::text()
                            } else {
                                style::text2()
                            })
                            .child(SharedString::from(entry.label.clone())),
                    )
                    .when(!entry.roots.is_empty(), |d| {
                        d.child(
                            div()
                                .truncate()
                                .ty(style::ty::MICRO.mono())
                                .text_color(style::faint())
                                .child(SharedString::from(entry.roots.join("  "))),
                        )
                    }),
            )
            .child(count.flex_none().ty(style::ty::CAPTION).whitespace_nowrap())
            .child(end)
    }
}

impl EventEmitter<SwitcherEvent> for Switcher {}

impl Focusable for Switcher {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Switcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = (0..self.entries.len())
            .map(|at| {
                let this = cx.entity();
                in_view(style::r(ROW), move |_, cx| {
                    div().children(this.update(cx, |this, cx| {
                        let entry = this.entries.get(at)?;
                        Some(this.row(at, entry, cx))
                    }))
                })
                .into_any_element()
            })
            .collect();
        // Under the profile button, which the top row centres.
        let top = px(titlebar::ROW_HEIGHT / 2.) + style::r(19.).to_pixels(window.rem_size());
        div()
            .id("profile-switcher-backdrop")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(SwitcherEvent::Dismissed(None))),
            )
            .child(
                div()
                    .id("profile-switcher")
                    .occlude()
                    .absolute()
                    .top(top)
                    .left(self.left)
                    .w(style::r(272.))
                    .flex()
                    .flex_col()
                    .bg(style::panel2())
                    .border_1()
                    .border_color(style::edge())
                    .rounded(style::radius::R9)
                    .shadow(switcher_shadows())
                    .floats()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .children(self.heading().map(|heading| {
                        div()
                            .px(style::r(13.))
                            .pt(style::r(9.))
                            .truncate()
                            .ty(style::ty::CAPTION)
                            .text_color(style::muted())
                            .child(SharedString::from(heading))
                    }))
                    .children(self.asking.as_ref().map(|path| {
                        let place = match &self.machine {
                            Some(machine) => format!("{path} {machine}"),
                            None => path.clone(),
                        };
                        div()
                            .px(style::r(13.))
                            .pt(style::r(10.))
                            .pb(style::r(4.))
                            .flex()
                            .flex_col()
                            .gap(style::r(2.))
                            .child(
                                div()
                                    .ty(style::ty::LABEL)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(style::text())
                                    .child("Which profile's accounts?"),
                            )
                            .child(
                                div()
                                    .ty(style::ty::CAPTION)
                                    .text_color(style::faint())
                                    .child(SharedString::from(format!(
                                        "No profile's directories hold {place}. Agents and \
                                         shells there will use the profile you choose."
                                    ))),
                            )
                    }))
                    .child(chasm_ui::scroll_edges::shaded(
                        div()
                            .id("profile-rows")
                            .p(style::r(5.))
                            .flex()
                            .flex_col()
                            .gap(style::r(2.))
                            .max_h(style::r(320.))
                            .overflow_y_scroll()
                            .children(rows),
                    ))
                    .child(
                        div()
                            .px(style::r(13.))
                            .py(style::r(7.))
                            .border_t_1()
                            .border_color(style::border())
                            .ty(style::ty::CAPTION)
                            .text_color(style::faint())
                            .whitespace_nowrap()
                            .child(chasm_editor::by_platform!(
                                "⌃P next   ↑ ↓ move   esc close",
                                "Ctrl+P next   ↑ ↓ move   esc close"
                            )),
                    ),
            )
    }
}

/// What the profile button shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ButtonState {
    pub label: String,
    /// `#rrggbb`.
    pub color: String,
    /// The other profiles with agents waiting on the user, and how many.
    pub away: Vec<(String, usize)>,
    /// Whether its menu is open.
    pub open: bool,
}

impl ButtonState {
    /// The button over `all`'s profiles with `active`'s shown, if there
    /// are profiles to switch between.
    pub fn of(all: &SidebarModel, active: Option<&str>, open: bool) -> Option<Self> {
        if !all.multi() {
            return None;
        }
        let shown = all.profile(active?)?;
        let away = (all.profiles.iter())
            .filter(|p| p.id != shown.id)
            .map(|p| (p.label.clone(), all.counts(&p.id).0))
            .filter(|(_, needs)| *needs > 0)
            .collect();
        Some(Self {
            label: shown.label.clone(),
            color: shown.color.clone(),
            away,
            open,
        })
    }

    fn tip(&self) -> String {
        let mut tip = "Switch profile".to_owned();
        if !self.away.is_empty() {
            let needs: usize = self.away.iter().map(|(_, n)| n).sum();
            let labels: Vec<_> = self.away.iter().map(|(l, _)| l.as_str()).collect();
            tip.push_str(&format!(
                " · {needs} need{} you in {}",
                if needs == 1 { "s" } else { "" },
                labels.join(", ")
            ));
        }
        tip
    }
}

/// The sidebar's profile button, which opens the switcher on `on_click`;
/// an amber badge says another profile has an agent waiting.
pub fn button(
    state: &ButtonState,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let tip = SharedString::from(state.tip());
    let open = state.open;
    // gpui paints a div's border after its children, so the badge is a
    // sibling of the bordered box rather than its child: drawn last, its
    // ring cuts the border's corner instead of the border crossing it.
    let frame = div()
        .min_w_0()
        .max_w_full()
        .h(style::r(26.))
        .pl(style::r(9.))
        .pr(style::r(7.))
        .flex()
        .items_center()
        .gap(style::r(7.))
        .border_1()
        .rounded(style::radius::R6)
        .when(open, |d| d.bg(style::sel()).border_color(style::edge()))
        .when(!open, |d| {
            d.border_color(style::border())
                .group_hover("profile-button", |s| {
                    s.bg(style::hover()).border_color(style::edge())
                })
        })
        .child(dot(color(&state.color), 7.))
        .child(
            div()
                .min_w_0()
                .truncate()
                .ty(style::ty::LABEL)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(style::text())
                .child(SharedString::from(state.label.clone())),
        )
        .child(
            icon(Icon::ChevronDown, style::icon::I10)
                .flex_none()
                .text_color(if open { style::muted() } else { style::faint() })
                .when(!open, |i| {
                    i.group_hover("profile-button", |s| s.text_color(style::muted()))
                }),
        );
    div()
        .id("profile-button")
        .debug_selector(|| "profile-button".to_owned())
        .group("profile-button")
        .relative()
        .flex_none()
        .min_w_0()
        .max_w(style::r(150.))
        .flex()
        .cursor_pointer()
        .tooltip_beside(move |_, cx| {
            crate::tooltip::command(tip.clone(), crate::prefix::Cmd::SwitchProfile, cx)
        })
        .map(crate::titlebar::in_drag_area)
        // A press here isn't a move of the window, nor a right click on
        // the top row that opens the desktop's window menu.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, window, cx| on_click(window, cx))
        .child(frame)
        .when(!state.away.is_empty(), |d| {
            d.child(
                // An 8px dot on a 12px disc of the sidebar's colour, so
                // the disc's antialiased edge blends into the sidebar,
                // its centre on the frame's border at the corner.
                div()
                    .absolute()
                    .top(style::r(-5.))
                    .right(style::r(-5.))
                    .size(style::r(12.))
                    .rounded_full()
                    .bg(style::panel())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(div().size(style::r(8.)).rounded_full().bg(style::wait())),
            )
        })
}

/// The dot and label of `profile`, for a row of a profile other than
/// the one `shown`; `None` for the shown profile's, an unknown one's, or
/// with fewer than two profiles.
pub fn mark(all: &SidebarModel, shown: Option<&str>, profile: Option<&str>) -> Option<Div> {
    let profile = all
        .profile(profile?)
        .filter(|p| all.multi() && Some(p.id.as_str()) != shown)?;
    Some(
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(style::r(4.))
            .child(dot(color(&profile.color), 6.))
            .child(SharedString::from(profile.label.clone())),
    )
}

/// The toggle that adds the other profiles' rows to a list of the shown
/// profile's, accented while on.
pub fn all_profiles_toggle(
    id: &'static str,
    on: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .h(style::r(24.))
        .px(style::r(8.))
        .flex()
        .items_center()
        .rounded(style::radius::R6)
        .border_1()
        .ty(style::ty::LABEL)
        .cursor_pointer()
        .when(on, |d| {
            d.bg(style::alpha(style::accent(), 0.14))
                .border_color(style::alpha(style::accent(), 0.4))
                .text_color(style::accent())
        })
        .when(!on, |d| {
            d.border_color(style::border())
                .text_color(style::muted())
                .hover(|s| s.bg(style::hover()).text_color(style::text()))
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_: &ClickEvent, window, cx| on_click(window, cx))
        .child("All profiles")
}

fn dot(color: Rgba, size: f32) -> Div {
    div()
        .flex_none()
        .size(style::r(size))
        .rounded_full()
        .bg(color)
}

fn keycap(key: &'static str) -> Div {
    div()
        .min_w(style::r(17.))
        .px(style::r(4.))
        .flex()
        .justify_center()
        .rounded(style::radius::R4)
        .border_1()
        .border_color(style::edge())
        .bg(style::panel2())
        .ty(style::ty::MICRO)
        .font_weight(FontWeight::MEDIUM)
        .text_color(style::muted())
        .child(key)
}

/// The profile switcher's drop shadows, matching GPUI's `shadow_lg` geometry
/// while following the active colour scheme.
fn switcher_shadows() -> Vec<gpui::BoxShadow> {
    chasm_ui::shadow_lg()
}

/// A profile's `#rrggbb`, or the accent if it can't be read.
fn color(hex: &str) -> Rgba {
    hex.strip_prefix('#')
        .filter(|h| h.len() == 6)
        .and_then(|h| u32::from_str_radix(h, 16).ok())
        .map_or_else(style::accent, gpui::rgb)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Top(std::rc::Rc<std::cell::Cell<bool>>);

    impl Render for Top {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            let state = ButtonState {
                label: "WORK".into(),
                color: "#7aa2f7".into(),
                away: Vec::new(),
                open: false,
            };
            let reached = self.0.clone();
            div()
                .size_full()
                .flex()
                .items_start()
                // As the top row's drag area opens the window menu.
                .on_mouse_down(MouseButton::Right, move |_, _, _| reached.set(true))
                .child(button(&state, |_, _| {}))
        }
    }

    thread_local! {
        pub(super) static BUILT_ROWS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    #[gpui::test]
    fn a_long_profile_list_builds_only_visible_rows(cx: &mut gpui::TestAppContext) {
        let entries: Vec<Entry> = (0..40)
            .map(|i| Entry {
                id: format!("p{i}"),
                label: format!("Profile {i}"),
                color: "#7aa2f7".into(),
                roots: Vec::new(),
                needs: 0,
                live: i,
                tip: format!("Profile {i}"),
            })
            .collect();
        BUILT_ROWS.with(|n| n.set(0));
        let (_, cx) = cx
            .add_window_view(|window, cx| Switcher::new(entries, "p0", None, px(12.), window, cx));
        cx.run_until_parked_with_frame();
        let built = BUILT_ROWS.with(std::cell::Cell::get);
        assert!(
            built > 0 && built < 20,
            "expected only visible rows to be built out of 40, got {built}"
        );
    }

    #[gpui::test]
    fn a_right_press_on_the_button_stays_with_it(cx: &mut gpui::TestAppContext) {
        let reached = std::rc::Rc::new(std::cell::Cell::new(false));
        let (_, mut cx) = cx.add_window_view({
            let reached = reached.clone();
            |_, _| Top(reached)
        });
        let cx = &mut cx;
        cx.run_until_parked_with_frame();
        let at = cx.debug_bounds("profile-button").unwrap().center();
        cx.simulate_mouse_down(at, MouseButton::Right, gpui::Modifiers::none());
        cx.simulate_mouse_up(at, MouseButton::Right, gpui::Modifiers::none());
        assert!(!reached.get());
    }
}
