//! Draws the usage page.

use chasm_protocol::{ChatUsage, Harness, UsageReport};
use chasm_ui::menu::{MenuItem, MenuTrigger as _, anchored_menu, menu_panel};
use chasm_ui::scroll_edges::scroll_edges;
use chasm_ui::tip::Beside as _;
use chrono::{DateTime, Datelike as _, Local};
use gpui::{
    AnyElement, App, ClickEvent, Context, Div, ElementId, FontWeight, Rgba, SharedString, Stateful,
    Window, canvas, div, point, prelude::*, px, relative,
};

use super::figures::{Chat, ChatKey, Figures, Led, Opens, Series, Split, Sum, counted, scale};
use super::tip::{Figure, Section, UsageTip, figure};
use super::{
    Asked, Bar, Drawn, KEY_CONTEXT, Line, Machine, Menu, Range, UsageEvent, UsagePage, midnight,
};
use super::{Expand, FocusNext, FocusPrevious, NextTab, PreviousTab, WORKERS};
use crate::chat::{cost_amount, cost_in_words, ktok, usage_rows};
use crate::chooser::{Confirm, Dismiss, Next, Previous, key_hint};
use crate::dev_control::maybe_target;
use crate::harness;
use crate::icons::{Icon, icon};
use crate::settings::scroll_by;
use crate::sidebar::{self, text_width};
use crate::status_bar::{Pace, Standing, current_windows, is_gemini_group};
use crate::style::{self, Pressable as _, Typed as _};

/// Widths of the page, in design px, from which it shows more: the limits
/// beside each other, every column of the chats, and the chart beside its
/// table.
const CARDS: f32 = 600.;
const COLUMNS: f32 = 760.;
const BESIDE: f32 = 900.;
/// The widest its content gets.
const WIDEST: f32 = 1080.;

/// The chart's height without the labels under it, and the room for the
/// figures beside its lines.
const PLOT: f32 = 140.;
const AXIS: f32 = 44.;
/// Days a chart names each of; one with more names one a week.
const NAMED_DAYS: usize = 14;
/// The room that the name of a week needs, and a month's.
const WEEK_NAME: f32 = 44.;
const MONTH_NAME: f32 = 34.;
/// The page's margins, the space between the chart and its table where they
/// are beside each other, and the table's part of the width there.
const MARGIN: f32 = 16.;
const BETWEEN: f32 = 28.;
const TABLE: f32 = 0.46;

/// What fits at the page's width.
#[derive(Clone, Copy)]
struct Fits {
    cards: bool,
    columns: bool,
    beside: bool,
    /// The width of the chart's bars together.
    bars: f32,
}

type Now = DateTime<Local>;

pub(crate) fn at(ms: i64) -> Option<Now> {
    DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&Local))
}

/// A part of the limit, as an estimate.
fn points(p: f64) -> String {
    match p {
        ..=0. => "–".to_owned(),
        ..0.1 => "<0.1%".to_owned(),
        ..9.95 => format!("~{p:.1}%"),
        _ => format!("~{p:.0}%"),
    }
}

/// The cost in a column of them.
fn dollars(sum: &Sum) -> String {
    match sum.cost {
        None => "–".to_owned(),
        // As `cost_in_words`: free as far as is known says nothing.
        Some(..=0.) if sum.partial() => "–".to_owned(),
        Some(..0.005) if sum.partial() => "≥ <$0.01".to_owned(),
        Some(cost) if sum.partial() => format!("≥ {}", cost_amount(cost)),
        Some(..=0.) => "$0".to_owned(),
        Some(..0.005) => "<$0.01".to_owned(),
        Some(cost) => cost_amount(cost),
    }
}

/// What a tooltip says of a cost that is partly from the price list.
fn listed(sum: &Sum) -> Option<&'static str> {
    let shown = sum.listed && cost_in_words(&sum.usage()).is_some();
    shown.then_some(match sum.partial() {
        false => {
            "The agent doesn't say what all of it cost, so the rest is from models.dev's prices."
        }
        true => {
            "The agent doesn't say what all of it cost. Some of the rest has no known price, and \
             some is from models.dev's prices."
        }
    })
}

/// `sum` as the context meter's popover tells it.
fn usage_figures(sum: &Sum) -> Vec<Figure> {
    (usage_rows(&sum.usage()).into_iter())
        .map(|(label, value)| figure(label, value))
        .collect()
}

/// What a chat used in all, without a cost if part of its `sum` has a listed
/// one: the cost here is the agent's alone, which would seem to be less.
fn agents_own(whole: &ChatUsage, sum: &Sum) -> ChatUsage {
    ChatUsage {
        cost_usd: whole.cost_usd.filter(|_| !sum.listed),
        ..whole.clone()
    }
}

/// The time a report is of, after its range's name.
fn period(asked: Asked, report: &UsageReport) -> Option<String> {
    let from = at(report.from_ms)?;
    let to = at(report.to_ms - 1)?;
    let days = dates(from, to);
    Some(match asked.range {
        Range::Week => format!("since {}", from.format("%a %-d %b, %-H:%M")),
        Range::LastWeek => format!("{days}, reset to reset"),
        Range::SevenDays | Range::ThirtyDays | Range::NinetyDays => days,
        Range::All => format!("since {}", from.format("%-d %b %Y")),
    })
}

fn dates(from: Now, to: Now) -> String {
    match (from.year(), from.month()) == (to.year(), to.month()) {
        true if from.day() == to.day() => to.format("%-d %b").to_string(),
        true => format!("{}–{}", from.format("%-d"), to.format("%-d %b")),
        false => format!("{} – {}", from.format("%-d %b"), to.format("%-d %b")),
    }
}

/// What a bar that starts at `from` is of, up to the `next` one or `now`, or
/// the range's `end` if that is over. One that the range cuts off says so.
fn bar_title(bar: Bar, from: Now, next: Option<Now>, end: Option<Now>, now: Now) -> String {
    let whole = midnight(from.date_naive()) == Some(from.timestamp_millis());
    let day = |form: &str| from.format(form).to_string();
    match bar {
        Bar::Day => {
            let name = day("%a %-d %b");
            let on_it = |at: &Now| at.date_naive() == from.date_naive();
            let until = end
                .filter(on_it)
                .map(|end| end.format("until %-H:%M").to_string());
            match (whole, until) {
                (false, None) => format!("{name}, from {}", from.format("%-H:%M")),
                (false, Some(until)) => format!("{name}, from {} {until}", from.format("%-H:%M")),
                (true, Some(until)) => format!("{name}, {until}"),
                (true, None) if on_it(&now) => format!("{name}, until now"),
                (true, None) => name,
            }
        }
        Bar::Week => {
            let last = next.map_or(now, |next| next - chrono::Duration::milliseconds(1));
            let days = (last.date_naive() - from.date_naive()).num_days() + 1;
            match next {
                None => format!("{}, until now", dates(from, last)),
                Some(_) if days < 7 => {
                    format!("{}, {}", dates(from, last), counted(days as usize, "day"))
                }
                Some(_) => dates(from, last),
            }
        }
        Bar::Month => {
            let name = day("%B %Y");
            match (from.day() == 1, next) {
                (true, Some(_)) => name,
                (true, None) => format!("{name}, until now"),
                (false, Some(_)) => format!("{name}, from {}", day("%-d %b")),
                (false, None) => format!("{name}, from {} until now", day("%-d %b")),
            }
        }
    }
}

/// The names under bars that start at `starts` in `width` for them all, as
/// many as fit. January goes by its year.
fn bar_names(bar: Bar, starts: &[Option<Now>], width: f32, wide: bool) -> Vec<Option<String>> {
    let count = starts.len();
    // Every how many of them have a name of `room`.
    let step = |room: f32| (room * count as f32 / width.max(1.)).ceil().max(1.) as usize;
    let form = |n: usize, at: &Now| match bar {
        Bar::Day if count <= NAMED_DAYS => Some(if wide { "%a %-d" } else { "%a" }),
        Bar::Day => (count - 1 - n).is_multiple_of(7).then_some("%-d %b"),
        Bar::Week => ((count - 1 - n).is_multiple_of(step(WEEK_NAME))).then_some("%-d %b"),
        Bar::Month => {
            // So many that the same months have one each year.
            let step = [1, 2, 3, 4, 6].into_iter().find(|s| *s >= step(MONTH_NAME));
            let named = (at.month0() as usize).is_multiple_of(step.unwrap_or(12));
            named.then_some(if at.month() == 1 { "%Y" } else { "%b" })
        }
    };
    (starts.iter().enumerate())
        .map(|(n, at)| at.and_then(|at| Some(at.format(form(n, &at)?).to_string())))
        .collect()
}

fn heading(text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .ty(style::ty::LABEL)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(style::strong())
        .child(text.into())
}

fn note(text: impl Into<SharedString>) -> Div {
    div()
        .px(style::space::S12)
        .py(style::space::S9)
        .rounded(style::radius::R8)
        .border_1()
        .border_color(style::border())
        .ty(style::ty::LABEL)
        .text_color(style::muted())
        .child(text.into())
}

/// Text on the right of a column `width` wide.
fn cell(width: f32, color: Rgba, text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .w(style::r(width))
        .flex()
        .justify_end()
        .whitespace_nowrap()
        .text_color(color)
        .child(text.into())
}

/// The mark of how much of a window has passed.
fn tick() -> Div {
    div()
        .w(style::r(2.))
        .rounded(style::radius::R1)
        .bg(style::strong())
}

/// One of a few choices side by side.
fn segment(id: impl Into<ElementId>, on: bool) -> Stateful<Div> {
    div()
        .id(id)
        .relative()
        .h(style::r(22.))
        .px(style::r(8.))
        .flex()
        .flex_none()
        .items_center()
        .gap(style::space::S6)
        .rounded(style::radius::R5)
        .ty(style::ty::LABEL)
        .whitespace_nowrap()
        .text_color(if on { style::text() } else { style::faint() })
        .when(on, |d| d.bg(style::panel2()))
        .when(!on, |d| d.hover(|s| s.text_color(style::text())))
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(|s| s.bg(style::sel()))
}

fn segments() -> Div {
    div()
        .flex()
        .flex_none()
        .p(px(2.))
        .rounded(style::radius::R6)
        .border_1()
        .border_color(style::border())
}

impl UsagePage {
    fn fits(&self, window: &Window) -> Fits {
        let width = match self.width.get() {
            // Not drawn yet: the window less a sidebar of the usual width.
            0. => window.viewport_size().width / px(1.) - 336.,
            width => width,
        };
        let beside = width >= BESIDE;
        let content = (width - 2. * MARGIN).min(WIDEST);
        let chart = match beside {
            true => content * (1. - TABLE) - BETWEEN,
            false => content,
        };
        Fits {
            cards: width >= CARDS,
            columns: width >= COLUMNS,
            beside,
            bars: chart - AXIS,
        }
    }

    fn chip(&self, which: Menu, label: &'static str, cx: &Context<Self>) -> Div {
        let open = self.menu == Some(which);
        let item = |label: &str, on: bool, pick: Pick| {
            MenuItem::action(label.to_owned(), pick).checked(on)
        };
        let items: Vec<MenuItem<Pick>> = match which {
            Menu::Range => {
                let past = (self.drawn.as_ref()).is_some_and(|d| d.report.last_week);
                let weeks: &[Range] = match self.tab {
                    Some(Harness::Claude) if past || self.range == Range::LastWeek => {
                        &[Range::Week, Range::LastWeek]
                    }
                    Some(Harness::Claude) => &[Range::Week],
                    _ => &[Range::SevenDays],
                };
                (weeks.iter())
                    .chain(&[Range::ThirtyDays, Range::NinetyDays, Range::All])
                    .map(|r| item(r.label(), self.range == *r, Pick::Range(*r)))
                    .collect()
            }
            Menu::Workers => [true, false]
                .map(|with| {
                    item(
                        workers_label(with),
                        self.workers_with_lead == with,
                        Pick::Workers(with),
                    )
                })
                .into(),
        };
        let this = cx.entity().downgrade();
        let dismiss = this.clone();
        let owner = cx.entity_id();
        let menu = open.then(|| {
            let panel = menu_panel(
                &items,
                move |pick: Pick, window, cx| {
                    let _ = this.update(cx, |this, cx| {
                        window.focus(&this.focus, cx);
                        match pick {
                            Pick::Range(range) => this.pick_range(range, cx),
                            Pick::Workers(with) => this.pick_workers(with, cx),
                        }
                    });
                },
                move |window, cx| {
                    let _ = dismiss.update(cx, |this, cx| {
                        window.focus(&this.focus, cx);
                        this.menu = None;
                        cx.notify();
                    });
                },
            );
            anchored_menu(panel.owner((owner, which)))
                .anchor(gpui::Anchor::TopLeft)
                .offset_y(style::r(4.))
        });
        let id = SharedString::from(format!("usage-{which:?}").to_lowercase());
        div()
            .relative()
            .flex_none()
            .child(
                div()
                    .id(id.clone())
                    .relative()
                    .children(maybe_target(|| id))
                    .h(style::height::H24)
                    .px(style::r(9.))
                    .flex()
                    .items_center()
                    .gap(style::space::S7)
                    .rounded(style::radius::R6)
                    .border_1()
                    .border_color(style::border())
                    .ty(style::ty::LABEL)
                    .text_color(style::text2())
                    .cursor_pointer()
                    .tinted()
                    .tab_index(0)
                    .focus_visible(|s| s.border_color(style::accent()))
                    .on_menu_click(
                        (owner, which),
                        cx.listener(move |this, _, _, cx| {
                            this.menu = match this.menu {
                                Some(open) if open == which => None,
                                _ => Some(which),
                            };
                            cx.notify();
                        }),
                    )
                    .child(label)
                    .child(icon(Icon::ChevronDown, style::icon::I11).text_color(style::faint())),
            )
            .children(menu.map(|m| div().absolute().bottom_0().left_0().child(m)))
    }

    fn toolbar(&self, fits: Fits, empty: bool, cx: &Context<Self>) -> Div {
        let tabs = (self.tabs().into_iter().map(Some))
            .chain([None])
            .map(|tab| {
                let on = self.tab == tab;
                let name = tab.map_or("All", harness::short_name);
                let id = SharedString::from(format!("usage-tab-{}", name.to_lowercase()));
                segment(id.clone(), on)
                    .children(maybe_target(|| id))
                    .on_click(
                        cx.listener(move |this, _: &ClickEvent, _, cx| this.pick_tab(tab, cx)),
                    )
                    .children(tab.map(|h| harness::mark(h, style::icon::I14, style::muted(), 1.)))
                    .when(fits.cards || on || tab.is_none(), |d| d.child(name))
                    .when(!fits.cards && !on && tab.is_some(), |d| {
                        d.tooltip_beside(move |_, cx| crate::tooltip::text(name, cx))
                    })
            });
        let splits: &[Split] = match self.tab {
            Some(_) => &[Split::Project, Split::Model],
            None => &[Split::Agent, Split::Project, Split::Model],
        };
        let splits = splits.iter().map(|&split| {
            let id = SharedString::from(format!("usage-by-{}", split.label().to_lowercase()));
            segment(id.clone(), self.split == split)
                .children(maybe_target(|| id))
                .on_click(
                    cx.listener(move |this, _: &ClickEvent, _, cx| this.pick_split(split, cx)),
                )
                .child(split.label())
        });
        let asked = Asked {
            tab: self.tab,
            range: self.range,
        };
        let period = (self.drawn.as_ref())
            .filter(|d| d.asked == asked)
            // Without any, all time starts nowhere.
            .filter(|d| asked.range != Range::All || !d.report.uses.is_empty())
            .and_then(|d| period(asked, &d.report));
        div()
            .flex_none()
            .px(style::space::S16)
            .pt(style::space::S12)
            .pb(style::space::S10)
            .flex()
            .flex_col()
            .gap(style::space::S10)
            .border_b_1()
            .border_color(style::border())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(style::space::S12)
                    .child(
                        div()
                            .flex_none()
                            .ty(style::ty::TITLE)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(style::strong())
                            .child("Usage"),
                    )
                    .children(self.machine.as_ref().map(|machine| {
                        div()
                            .relative()
                            .debug_selector(|| "usage-machine".to_owned())
                            .min_w_0()
                            .truncate()
                            .ty(style::ty::LABEL)
                            .text_color(style::faint())
                            .child(machine.name.clone())
                    }))
                    .child(div().flex_none().flex().child(segments().children(tabs)))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("usage-close")
                            .relative()
                            .children(maybe_target(|| "usage-close"))
                            .flex_none()
                            .cursor_pointer()
                            .ty(style::ty::CAPTION)
                            .text_color(style::faint())
                            .on_click(
                                cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(UsageEvent::Close)),
                            )
                            .child(key_hint(&["esc"], "close")),
                    ),
            )
            .when(!empty, |d| {
                d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(style::space::S8)
                        .child(self.chip(Menu::Range, self.range.label(), cx))
                        .children(period.map(|period| {
                            div()
                                .text_color(style::faint())
                                .whitespace_nowrap()
                                .child(period)
                                .beside(style::ty::CAPTION, style::ty::LABEL)
                        }))
                        .child(
                            div()
                                .flex_none()
                                .ml_auto()
                                .flex()
                                .items_center()
                                .gap(style::space::S8)
                                .when(fits.cards, |d| {
                                    d.child(
                                        div()
                                            .text_color(style::faint())
                                            .child("Split by")
                                            .beside(style::ty::CAPTION, style::ty::LABEL),
                                    )
                                })
                                .child(segments().children(splits)),
                        ),
                )
            })
    }

    /// The limit over the figures, and what there is to say about it.
    fn limits_of(&self, drawn: &Drawn, fits: Fits, now: Now) -> Vec<AnyElement> {
        let report = &*drawn.report;
        let mut out: Vec<AnyElement> = Vec::new();
        let Some(harness) = drawn.asked.tab else {
            let cards = self.cards(now);
            if !cards.is_empty() {
                let row = div().flex().gap(style::r(20.));
                let row = if fits.cards { row } else { row.flex_col() };
                out.push(row.children(cards).into_any_element());
            }
            return out;
        };
        if !drawn.asked.range.is_week() {
            return out;
        }
        let name = harness::short_name(harness);
        if harness == Harness::Claude {
            let Some(limit) = &report.limit else {
                let why = match report.last_week || self.weekly(harness, now).next().is_some() {
                    true => {
                        "Nothing was reported about this week's limit yet, so it can't be split."
                    }
                    false => {
                        "Claude hasn't said how much of a weekly limit is used, so this is the \
                         last 7 days."
                    }
                };
                out.push(note(why).into_any_element());
                return out;
            };
            let past = drawn.asked.range == Range::LastWeek;
            let standing = (self.weekly(harness, now).next()).filter(|_| !past);
            let reset = at(limit.resets_at_ms).map(|t| t.format("%a %-d %b %-H:%M").to_string());
            let (title, foot, gone) = match (past, standing) {
                (true, _) => (
                    format!("{name}'s limit last week"),
                    reset.map(|r| caption(format!("Reset {r}"))),
                    None,
                ),
                (false, Some((_, s))) => (format!("{name}'s weekly limit"), s.foot(), s.gone),
                (false, None) => (
                    format!("{name}'s weekly limit"),
                    reset.map(|r| caption(format!("Resets {r}"))),
                    None,
                ),
            };
            let parts = (drawn.figures.series.iter())
                .filter(|s| s.sum.limit.unwrap_or(0.) >= 0.05)
                .map(|s| self.limit_part(s, &drawn.figures))
                .collect();
            let used = u32::from(limit.used_pct);
            out.push(
                limit_bar(title, used, Pace::Within, gone, foot, parts, fits).into_any_element(),
            );
            return out;
        }
        let mut any = false;
        for (group, standing) in self.weekly(harness, now) {
            any = true;
            let title = match group {
                Some(group) => format!("{name}'s weekly limit, {group}"),
                None => format!("{name}'s weekly limit"),
            };
            let fill = div()
                .h_full()
                .flex_none()
                .w(relative(standing.used.min(100) as f32 / 100.))
                .rounded(style::radius::R3)
                .bg(standing.pace.fill())
                .into_any_element();
            out.push(
                limit_bar(
                    title,
                    standing.used,
                    standing.pace,
                    standing.gone,
                    standing.foot(),
                    vec![fill],
                    fits,
                )
                .into_any_element(),
            );
        }
        let why = match harness {
            Harness::Codex if any => Some(
                "Codex's limit can't be split between chats: how far it moves doesn't follow the \
                 tokens that Codex reports closely enough. The lists below go by tokens.",
            ),
            Harness::Agy if any => Some(
                "Antigravity gives its limit per group of models and only now and then, so it \
                 can't be split between chats. The lists below go by tokens.",
            ),
            Harness::Pi | Harness::OpenCode => None,
            _ => return out,
        };
        out.push(
            match why {
                Some(why) => note(why),
                None => note(format!(
                    "{name} reports no plan limit. It uses the API keys and accounts you gave it, \
                     so its tokens may count towards another agent's limit."
                )),
            }
            .into_any_element(),
        );
        out
    }

    /// `harness`'s weekly limits, and the models each is for.
    fn weekly(
        &self,
        harness: Harness,
        now: Now,
    ) -> impl Iterator<Item = (Option<String>, Standing)> + use<'_> {
        (self.limits.iter())
            .filter(move |u| u.harness == harness)
            .flat_map(move |u| {
                current_windows(u, now.timestamp_millis())
                    .filter(|w| w.span == chasm_model::PlanSpan::SevenDays)
                    .map(move |w| (w.group.clone(), Standing::of(w, u.usage.at_ms, now)))
            })
    }

    /// Each agent's weekly limit, small.
    fn cards(&self, now: Now) -> Vec<Div> {
        let fullest = |h: Harness| {
            let weekly: Vec<_> = self.weekly(h, now).collect();
            let gemini_only =
                h == Harness::Agy && weekly.iter().any(|(g, _)| is_gemini_group(g.as_deref()));
            weekly
                .into_iter()
                .filter(|(g, _)| !gemini_only || is_gemini_group(g.as_deref()))
                .max_by_key(|(_, s)| s.used)
        };
        (super::TABS.into_iter())
            .filter_map(|h| fullest(h).map(|w| (h, w)))
            .map(|(h, (group, standing))| {
                let name = match group {
                    Some(group) => format!("{} · Weekly, {group}", harness::short_name(h)),
                    None => format!("{} · Weekly", harness::short_name(h)),
                };
                let level = match standing.pace {
                    Pace::Within => style::text(),
                    off => off.color(),
                };
                div()
                    .flex_1()
                    .min_w_0()
                    .ty(style::ty::LABEL)
                    .text_color(style::muted())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(style::space::S8)
                            .child(harness::mark(h, style::icon::I14, style::muted(), 1.))
                            .child(div().flex_1().min_w_0().truncate().child(name))
                            .child(
                                div()
                                    .flex_none()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(level)
                                    .child(format!("{}%", standing.used)),
                            ),
                    )
                    .child(
                        div()
                            .relative()
                            .h(style::r(5.))
                            .my(style::space::S5)
                            .rounded(style::radius::R3)
                            .bg(style::wash())
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .bottom_0()
                                    .left_0()
                                    .w(relative(standing.used.min(100) as f32 / 100.))
                                    .rounded(style::radius::R3)
                                    .bg(standing.pace.fill()),
                            )
                            .children(standing.gone.map(|gone| {
                                tick()
                                    .absolute()
                                    .top(style::r(-3.))
                                    .h(style::r(11.))
                                    .left(relative(gone as f32 / 100.))
                                    .ml(px(-1.))
                            })),
                    )
                    .children(standing.foot())
            })
            .collect()
    }

    /// A series' part of the limit's bar.
    fn limit_part(&self, series: &Series, figures: &Figures) -> AnyElement {
        let part = series.sum.limit.unwrap_or(0.);
        let all = figures.total.limit.unwrap_or(part).max(part);
        let tip = UsageTip {
            title: series.name.clone().into(),
            sections: vec![Section {
                heading: None,
                figures: vec![
                    figure("Weekly limit", points(part)),
                    figure("Of what was used", format!("{:.0}%", part / all * 100.)),
                    figure("New tokens", ktok(series.sum.new_tokens())),
                ],
            }],
            ..UsageTip::default()
        };
        div()
            .id(SharedString::from(format!("usage-limit-{}", series.name)))
            .h_full()
            .flex_none()
            .w(relative(part as f32 / 100.))
            .pr(px(2.))
            .tooltip_beside(move |_, cx| tip.view(cx))
            .child(
                div()
                    .size_full()
                    .rounded(px(2.))
                    .bg(self.slots.color(&series.of)),
            )
            .into_any_element()
    }

    fn chart(&self, drawn: &Drawn, fits: Fits, now: Now, window: &Window) -> Div {
        let (report, figures) = (&*drawn.report, &*drawn.figures);
        let most = (figures.days.iter()).map(Sum::new_tokens).max();
        let (step, lines) = scale(most.unwrap_or(0));
        let top = step * lines;
        let height = |tokens: u64| PLOT * (tokens as f64 / top as f64) as f32;
        let lines = (0..=lines).map(|n| {
            let y = PLOT - height(n * step);
            let line = match n {
                0 => style::edge(),
                _ => style::border(),
            };
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(style::r(y))
                .child(
                    div()
                        .absolute()
                        .left(style::r(AXIS))
                        .right_0()
                        .h(style::border::HAIRLINE)
                        .bg(line),
                )
                .child(
                    div()
                        .absolute()
                        .left_0()
                        .top(style::r(-8.))
                        .w(style::r(AXIS - 8.))
                        .flex()
                        .justify_end()
                        .ty(style::ty::CAPTION)
                        .text_color(style::faint())
                        .child(ktok(n * step)),
                )
        });
        // A week of the limit shows to its end.
        let mut days: Vec<Option<Now>> = report.days.iter().map(|ms| at(*ms)).collect();
        if drawn.asked.range == Range::Week
            && let (Some(limit), Some(last)) = (&report.limit, days.last().copied().flatten())
        {
            let mut day = last.date_naive();
            while let Some(next) = day.succ_opt()
                && let Some(ms) = midnight(next)
                && ms < limit.resets_at_ms
            {
                days.push(at(ms));
                day = next;
            }
        }
        let bar = drawn.asked.range.bar();
        let widest = match bar {
            Bar::Day => 24.,
            Bar::Week | Bar::Month => 40.,
        };
        let names = bar_names(bar, &days, fits.bars, fits.cards);
        let nexts: Vec<Option<Now>> = days.iter().skip(1).copied().chain([None]).collect();
        let end = (at(report.to_ms)).filter(|_| drawn.asked.range == Range::LastWeek);
        // Under the middle of its bar, the name of one of the last may stick
        // out of the chart.
        let count = days.len();
        let width = fits.bars / count.max(1) as f32;
        let sticks_out = |n: usize, name: &str| {
            let room = text_width(window, name, style::ty::CAPTION, FontWeight::NORMAL);
            width * ((count - n) as f32 - 0.5) < room / 2.
        };
        let bars = days.into_iter().zip(nexts).zip(names).enumerate();
        let columns = bars.map(|(n, ((day, next), label))| {
            let used = figures.days.get(n);
            let shown: Vec<&Series> = (figures.series.iter())
                .filter(|s| s.days.get(n).is_some_and(|d| d.new_tokens() > 0))
                .collect();
            let last = shown.len().saturating_sub(1);
            let bars = shown.iter().enumerate().filter_map(|(at, series)| {
                let full = height(series.days[n].new_tokens());
                // One too thin to see would leave a gap in its place.
                if full < 1. && at != last {
                    return None;
                }
                let tall = if at == last {
                    full.max(1.)
                } else {
                    (full - 2.).max(1.)
                };
                Some(
                    div()
                        .flex_none()
                        .w_full()
                        .h(style::r(tall))
                        .when(at != last, |d| d.mt(style::r(full - tall)))
                        .when(at == last, |d| d.rounded_t(px(tall.min(4.))))
                        .bg(self.slots.color(&series.of)),
                )
            });
            let title = day.map_or_else(String::new, |day| bar_title(bar, day, next, end, now));
            let tip = match used {
                None => UsageTip {
                    title: title.into(),
                    foot: Some("Still to come".into()),
                    ..UsageTip::default()
                },
                Some(used) => {
                    let of = (shown.iter())
                        .map(|s| Figure {
                            color: Some(self.slots.color(&s.of)),
                            ..figure(s.name.clone(), ktok(s.days[n].new_tokens()))
                        })
                        .collect();
                    let mut all = vec![
                        figure("New tokens", ktok(used.new_tokens())),
                        figure("Cached", ktok(used.cached)),
                    ];
                    all.extend(cost_in_words(&used.usage()).map(|cost| figure("Cost", cost)));
                    if let Some(part) = used.limit.filter(|_| figures.split_limit) {
                        all.push(figure("Weekly limit", points(part)));
                    }
                    let section = |figures| Section {
                        heading: None,
                        figures,
                    };
                    UsageTip {
                        title: title.into(),
                        sections: [section(of), section(all)]
                            .into_iter()
                            .filter(|s: &Section| !s.figures.is_empty())
                            .collect(),
                        foot: listed(used).map(Into::into),
                        ..UsageTip::default()
                    }
                }
            };
            div()
                .id(("usage-day", n))
                .relative()
                .children(maybe_target(|| format!("usage-day-{n}")))
                .flex_1()
                .min_w_0()
                .h(style::r(PLOT + 20.))
                .hover(|s| s.bg(style::wash()))
                .tooltip_beside(move |_, cx| tip.view(cx))
                .child(
                    div()
                        .h(style::r(PLOT))
                        .flex()
                        .justify_center()
                        .items_end()
                        .child(
                            div()
                                .w(relative(0.62))
                                .max_w(style::r(widest))
                                .min_w(style::r(4.))
                                .h_full()
                                .flex()
                                .flex_col_reverse()
                                .children(bars),
                        ),
                )
                .child(
                    div()
                        .h(style::r(20.))
                        .pt(style::space::S4)
                        .flex()
                        .map(
                            |d| match label.as_ref().is_some_and(|name| sticks_out(n, name)) {
                                true => d.justify_end(),
                                false => d.justify_center(),
                            },
                        )
                        .ty(style::ty::CAPTION)
                        .text_color(style::faint())
                        .whitespace_nowrap()
                        .children(label.map(|label| {
                            div()
                                .flex_none()
                                .debug_selector(|| format!("usage-bar-name-{n}"))
                                .child(label)
                        })),
                )
        });
        div()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap_x(style::space::S12)
                    .child(heading(match bar {
                        Bar::Day => "New tokens per day",
                        Bar::Week => "New tokens per week",
                        Bar::Month => "New tokens per month",
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(style::faint())
                            .child(format!(
                                "{}, and {} cached{}",
                                ktok(figures.total.new_tokens()),
                                ktok(figures.total.cached),
                                cost_in_words(&figures.total.usage())
                                    .map_or_else(String::new, |cost| format!(", for {cost}"))
                            ))
                            .beside(style::ty::CAPTION, style::ty::LABEL),
                    ),
            )
            .child(
                div()
                    .relative()
                    .mt(style::r(12.))
                    .h(style::r(PLOT + 20.))
                    .debug_selector(|| "usage-chart".to_owned())
                    .children(lines)
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(style::r(AXIS))
                            .right_0()
                            .flex()
                            .children(columns),
                    ),
            )
    }

    fn breakdown(&self, drawn: &Drawn, fits: Fits) -> Div {
        let figures = &*drawn.figures;
        let limit = figures.split_limit;
        const TOKENS: f32 = 48.;
        // The names need the room more.
        let cached = fits.cards || !limit;
        let row = || {
            div()
                .flex()
                .items_center()
                .gap(style::space::S10)
                .ty(style::ty::LABEL)
        };
        div()
            .flex()
            .flex_col()
            .child(
                row()
                    .h(style::r(22.))
                    .border_b_1()
                    .border_color(style::border())
                    .ty(style::ty::CAPTION)
                    .child(div().flex_none().w(style::r(9.)))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_color(style::faint())
                            .child(drawn.split.label()),
                    )
                    .when(limit, |d| d.child(cell(LIMIT, style::faint(), "Of limit")))
                    .child(cell(TOKENS, style::faint(), "New"))
                    .when(cached, |d| d.child(cell(TOKENS, style::faint(), "Cached")))
                    .child(cell(COST, style::faint(), "Est. cost")),
            )
            .children(figures.series.iter().map(|series| {
                let chats = match series.at_most {
                    true => format!("up to {}", series.chats),
                    false => series.chats.to_string(),
                };
                let tip = UsageTip {
                    title: series.name.clone().into(),
                    sections: vec![Section {
                        heading: None,
                        figures: std::iter::once(figure("Chats", chats))
                            .chain(usage_figures(&series.sum))
                            .collect(),
                    }],
                    foot: listed(&series.sum).map(Into::into),
                    ..UsageTip::default()
                };
                row()
                    .id(SharedString::from(format!("usage-series-{}", series.name)))
                    .h(style::height::H28)
                    .tooltip_beside(move |_, cx| tip.view(cx))
                    .child(
                        div()
                            .flex_none()
                            .size(style::r(9.))
                            .rounded(px(2.5))
                            .bg(self.slots.color(&series.of)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(style::text())
                            .child(series.name.clone()),
                    )
                    .when(limit, |d| {
                        let part = points(series.sum.limit.unwrap_or(0.));
                        d.child(cell(LIMIT, style::strong(), part))
                    })
                    .child(cell(TOKENS, style::text(), ktok(series.sum.new_tokens())))
                    .when(cached, |d| {
                        d.child(cell(TOKENS, style::muted(), ktok(series.sum.cached)))
                    })
                    .child(cell(COST, style::muted(), dollars(&series.sum)))
            }))
    }

    fn chat_list(&self, drawn: &Drawn, fits: Fits, cx: &Context<Self>) -> Div {
        let figures = &*drawn.figures;
        let limit = figures.split_limit;
        let total = figures.chats.iter().map(|c| c.chat.count).sum();
        let with_workers = figures.chats.iter().any(|c| !c.workers.is_empty());
        let head = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(style::space::S12)
            .gap_y(style::space::S6)
            .mb(style::space::S6)
            .child(heading(match limit {
                true => "Chats that used the most of it",
                false => "Chats that used the most",
            }))
            .when(fits.columns, |d| {
                d.child(
                    div()
                        .text_color(style::faint())
                        .child(match with_workers {
                            true => format!("{}, with their workers", counted(total, "chat")),
                            false => counted(total, "chat"),
                        })
                        .beside(style::ty::CAPTION, style::ty::LABEL),
                )
            })
            .child(
                self.chip(Menu::Workers, workers_label(self.workers_with_lead), cx)
                    .ml_auto(),
            );
        let columns = line(false)
            .h(style::height::H24)
            .border_b_1()
            .border_color(style::border())
            .ty(style::ty::CAPTION)
            .text_color(style::faint())
            .child(div().flex_none().w(style::r(16.)))
            .child(div().flex_none().w(style::icon::I14))
            .child(div().flex_1().min_w_0().child("Chat"))
            .when(limit, |d| {
                let width = if fits.columns {
                    LIMIT + BAR + 8.
                } else {
                    LIMIT
                };
                d.child(cell(width, style::faint(), "Of limit"))
            })
            .child(cell(NEW, style::faint(), "New"))
            .when(fits.columns, |d| {
                d.child(cell(CACHED, style::faint(), "Cached"))
                    .child(cell(COST, style::faint(), "Est. cost"))
                    .child(cell(LAST, style::faint(), "Last"))
            });
        let most = (figures.chats.iter())
            .filter(|c| c.chat.opens != Opens::Together)
            .map(|c| c.sum.score(limit))
            .fold(0., f64::max);
        let now_ms = sidebar::now_ms();
        let rows = Rows {
            page: self,
            limit,
            most,
            fits,
            now_ms,
        };
        let mut out: Vec<AnyElement> = Vec::new();
        for led in figures.chats.iter().take(self.chats) {
            out.push(rows.lead(led, cx));
            let Some(all) = (self.open.get(&led.chat.key)).filter(|_| !led.workers.is_empty())
            else {
                continue;
            };
            let key = &led.chat.key;
            if !led.chat.sum.is_empty() {
                out.push(rows.own(led, cx));
            }
            let shown = if *all { led.workers.len() } else { WORKERS };
            for worker in led.workers.iter().take(shown) {
                out.push(rows.worker(key, worker, cx));
            }
            if led.workers.len() > shown {
                let left = led.workers[shown..].iter().map(|w| w.count).sum();
                let left = counted(left, "more worker");
                out.push(rows.more(Line::MoreWorkers(key.clone()), left, true, cx));
            }
        }
        if figures.chats.len() > self.chats {
            out.push(rows.more(Line::MoreChats, "Show more".to_owned(), false, cx));
        }
        div()
            .flex()
            .flex_col()
            .child(head)
            .child(columns)
            .children(out)
    }

    /// The page under its toolbar.
    fn content(&self, drawn: &Drawn, fits: Fits, window: &Window, cx: &Context<Self>) -> Div {
        let now = sidebar::local_now();
        let report = &*drawn.report;
        let page = div()
            .w_full()
            .max_w(style::r(WIDEST))
            .mx_auto()
            .flex()
            .flex_col()
            .gap(style::space::S20)
            .children(report.reading.map(|reading| {
                note(format!(
                    "Reading older sessions: {} of {}. Figures grow until it is done.",
                    reading.done, reading.total
                ))
            }))
            .children(self.limits_of(drawn, fits, now));
        if drawn.figures.chats.is_empty() {
            return page.child(
                div()
                    .py(style::r(48.))
                    .flex()
                    .justify_center()
                    .ty(style::ty::LABEL)
                    .text_color(style::faint())
                    .child("Nothing used in this time."),
            );
        }
        let two = match fits.beside {
            true => div()
                .flex()
                .gap(style::r(BETWEEN))
                .child(self.chart(drawn, fits, now, window).flex_1().min_w_0())
                .child(self.breakdown(drawn, fits).flex_none().w(relative(TABLE))),
            false => div()
                .flex()
                .flex_col()
                .gap(style::space::S20)
                .child(self.chart(drawn, fits, now, window))
                .child(self.breakdown(drawn, fits)),
        };
        page.child(two)
            .child(self.chat_list(drawn, fits, cx))
            .child(
                div()
                    .ty(style::ty::CAPTION)
                    .text_color(style::faint())
                    .child(explained(drawn.figures.split_limit)),
            )
    }
}

/// What the figures are and aren't.
fn explained(split_limit: bool) -> String {
    let split = match split_limit {
        true => {
            "Shares of the limit are estimates. Each time Claude reported a higher percentage, \
             the rise is split between the chats that ran since the last report, by their cost, or \
             their new tokens where that isn't known. Claude used elsewhere, such as on claude.ai or another computer, is counted \
             in with them. "
        }
        false => "",
    };
    format!(
        "{split}New tokens are input that wasn't read from the cache, and output. Cost is an \
         estimate at API prices, not what a subscription charges: the agent's own where it gives \
         one, otherwise from models.dev's price list, which a chat's context meter leaves out. \
         “≥” means that some of it isn't known."
    )
}

fn caption(text: String) -> Div {
    div()
        .ty(style::ty::CAPTION)
        .text_color(style::faint())
        .child(text)
}

fn workers_label(with_lead: bool) -> &'static str {
    match with_lead {
        true => "Workers with their lead",
        false => "Every chat by itself",
    }
}

#[derive(Clone, Copy)]
enum Pick {
    Range(Range),
    Workers(bool),
}

/// A limit across the page, `parts` filling its bar from the left.
fn limit_bar(
    title: String,
    used: u32,
    pace: Pace,
    gone: Option<u32>,
    foot: Option<Div>,
    parts: Vec<AnyElement>,
    fits: Fits,
) -> Div {
    let color = match used {
        90.. => style::fail(),
        _ if matches!(pace, Pace::Within) => style::strong(),
        _ => pace.color(),
    };
    div()
        .flex()
        .flex_col()
        .gap(style::space::S8)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(heading(title))
                .child(
                    div()
                        .flex_none()
                        .ty(style::ty::TITLE)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(format!("{used}% used")),
                ),
        )
        .child(
            div()
                .relative()
                .h(style::r(10.))
                .flex()
                .rounded(style::radius::R3)
                .bg(style::wash())
                .children(parts)
                .children(gone.filter(|g| *g < 100).map(|gone| {
                    tick()
                        .absolute()
                        .top(style::r(-3.))
                        .h(style::r(16.))
                        .left(relative(gone as f32 / 100.))
                        .ml(px(-1.))
                })),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().children(foot))
                .when(fits.cards && gone.is_some_and(|g| g < 100), |d| {
                    d.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(style::space::S7)
                            .ty(style::ty::CAPTION)
                            .text_color(style::faint())
                            .child(tick().h(style::r(9.)))
                            .child("time passed in the week"),
                    )
                }),
        )
}

const LIMIT: f32 = 44.;
const BAR: f32 = 60.;
const NEW: f32 = 60.;
const CACHED: f32 = 60.;
const COST: f32 = 74.;
const LAST: f32 = 34.;

/// A line of the chats, whose columns are the same in every one.
fn line(clicks: bool) -> Div {
    div()
        .flex()
        .items_center()
        .gap(style::space::S10)
        .when(clicks, |d| {
            // Its tint reaches past the text's edges.
            d.h(style::height::H32)
                .px(style::space::S8)
                .mx(style::r(-8.))
                .rounded(style::radius::R6)
        })
}

struct Rows<'a> {
    page: &'a UsagePage,
    limit: bool,
    /// What the chat that used the most did.
    most: f64,
    fits: Fits,
    now_ms: i64,
}

/// What a row shows of its chat.
struct Shown<'a> {
    line: Line,
    chat: &'a Chat,
    title: SharedString,
    sum: &'a Sum,
    last_ms: i64,
    workers: usize,
    /// Under its lead.
    under: bool,
}

impl Rows<'_> {
    fn lead(&self, led: &Led, cx: &Context<UsagePage>) -> AnyElement {
        self.row(
            Shown {
                line: Line::Chat(led.chat.key.clone()),
                chat: &led.chat,
                title: led.chat.title.clone().into(),
                sum: &led.sum,
                last_ms: led.last_ms,
                workers: led.worker_count(),
                under: false,
            },
            cx,
        )
    }

    fn own(&self, led: &Led, cx: &Context<UsagePage>) -> AnyElement {
        self.row(
            Shown {
                line: Line::Own(led.chat.key.clone()),
                chat: &led.chat,
                title: "The lead itself".into(),
                sum: &led.chat.sum,
                last_ms: led.chat.last_ms,
                workers: 0,
                under: true,
            },
            cx,
        )
    }

    fn worker(&self, lead: &ChatKey, chat: &Chat, cx: &Context<UsagePage>) -> AnyElement {
        self.row(
            Shown {
                line: Line::Worker(lead.clone(), chat.key.clone()),
                chat,
                title: chat.title.clone().into(),
                sum: &chat.sum,
                last_ms: chat.last_ms,
                workers: 0,
                under: true,
            },
            cx,
        )
    }

    fn row(&self, shown: Shown, cx: &Context<UsagePage>) -> AnyElement {
        let Shown {
            line: of,
            chat,
            title,
            sum,
            last_ms,
            workers,
            under,
        } = shown;
        let tip = self.tip(chat, sum, workers);
        let open = self.page.open.contains_key(&chat.key);
        let (toggled, clicked) = (of.clone(), of.clone());
        let name = row_name(&of);
        let chevron = match workers {
            0 => div().flex_none().w(style::r(16.)).into_any_element(),
            _ => {
                let glyph = if open {
                    Icon::ChevronDown
                } else {
                    Icon::ChevronRight
                };
                let id = format!("{name}-workers");
                div()
                    .id(SharedString::from(id.clone()))
                    .relative()
                    .children(maybe_target(|| id))
                    .flex_none()
                    .w(style::r(16.))
                    .h(style::height::H20)
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(style::radius::R4)
                    .hover(|s| s.bg(style::wash()))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.toggle(&toggled, cx);
                    }))
                    .child(icon(glyph, style::icon::I11).text_color(style::faint()))
                    .into_any_element()
            }
        };
        let share = (sum.score(self.limit) / self.most.max(f64::MIN_POSITIVE)) as f32;
        let selected = self.page.selected.as_ref() == Some(&of);
        line(true)
            .id(SharedString::from(name.clone()))
            .relative()
            .children(maybe_target(|| name))
            .when(selected, |d| d.bg(style::sel()).child(self.revealing()))
            .when(chat.opens == Opens::Yes, |d| {
                d.cursor_pointer().tinted().on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| {
                        this.act(clicked.clone(), cx);
                    },
                ))
            })
            .ty(if under {
                style::ty::LABEL
            } else {
                style::ty::UI
            })
            .tooltip_beside(move |_, cx| tip.view(cx))
            .child(chevron)
            .child(harness::mark(
                chat.harness,
                style::icon::I14,
                style::muted(),
                1.,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(style::space::S8)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(match (chat.opens, under) {
                                (Opens::Deleted | Opens::Together, _) => style::muted(),
                                (_, true) => style::text2(),
                                (_, false) => style::strong(),
                            })
                            .child(title),
                    )
                    // Its lead may have others from several projects.
                    .when(
                        self.fits.columns && (!under || chat.opens == Opens::Together),
                        |d| {
                            d.child(
                                div()
                                    .flex_none()
                                    .text_color(style::faint())
                                    .child(chat.project.clone())
                                    .beside(style::ty::CAPTION, style::ty::UI),
                            )
                        },
                    )
                    .when(workers > 0, |d| {
                        d.child(
                            div()
                                .flex_none()
                                .text_color(style::faint())
                                .child(format!("+ {}", counted(workers, "worker")))
                                .beside(style::ty::CAPTION, style::ty::UI),
                        )
                    }),
            )
            .when(self.limit, |d| {
                d.when(self.fits.columns, |d| {
                    d.child(
                        div()
                            .flex_none()
                            .w(style::r(BAR))
                            .mr(style::r(-2.))
                            .h(style::r(4.))
                            .rounded(px(2.))
                            .bg(style::wash())
                            .child(
                                div()
                                    .h_full()
                                    .w(relative(share.clamp(0.02, 1.)))
                                    .rounded(px(2.))
                                    .bg(style::muted()),
                            )
                            // Several together don't compare to one.
                            .when(chat.opens == Opens::Together, |d| d.invisible()),
                    )
                })
                .child(cell(
                    LIMIT,
                    style::strong(),
                    points(sum.limit.unwrap_or(0.)),
                ))
            })
            .child(cell(NEW, style::text(), ktok(sum.new_tokens())))
            .when(self.fits.columns, |d| {
                d.child(cell(CACHED, style::muted(), ktok(sum.cached)))
                    .child(cell(COST, style::muted(), dollars(sum)))
                    .child(
                        cell(LAST, style::faint(), sidebar::ago(last_ms, self.now_ms))
                            .ty(style::ty::CAPTION),
                    )
            })
            .into_any_element()
    }

    fn tip(&self, chat: &Chat, sum: &Sum, workers: usize) -> UsageTip {
        let mut place = vec![
            harness::short_name(chat.harness).to_owned(),
            chat.project.clone(),
        ];
        place.extend(chat.models.iter().take(2).cloned());
        let mut used = usage_figures(sum);
        if self.limit {
            used.push(figure("Weekly limit", points(sum.limit.unwrap_or(0.))));
        }
        let whole = chat.whole.as_ref().filter(|_| workers == 0);
        let heading = match (workers, whole) {
            _ if chat.count > 1 => "Used by these together",
            (0, None) => "Used by this chat",
            (0, Some(_)) => "Used by this chat in this time",
            _ => "Used by this chat and its workers",
        };
        let mut sections = vec![Section {
            heading: Some(heading.into()),
            figures: used,
        }];
        sections.extend(whole.map(|whole| {
            Section {
                heading: Some(match chat.harness {
                    // As its context meter has it.
                    Harness::Agy => "In all, without any subagents".into(),
                    _ => "Used by this chat in all".into(),
                }),
                figures: (usage_rows(&agents_own(whole, sum)).into_iter())
                    .map(|(label, value)| figure(label, value))
                    .collect(),
            }
        }));
        UsageTip {
            title: chat.title.clone().into(),
            place: Some(place.join(" · ").into()),
            sections,
            foot: Some(foot(chat, sum).into()),
        }
    }

    /// A line that shows more of the list.
    fn more(&self, of: Line, text: String, under: bool, cx: &Context<UsagePage>) -> AnyElement {
        let selected = self.page.selected.as_ref() == Some(&of);
        let name = row_name(&of);
        line(true)
            .id(SharedString::from(name.clone()))
            .relative()
            .children(maybe_target(|| name))
            .when(selected, |d| d.bg(style::sel()).child(self.revealing()))
            .cursor_pointer()
            .tinted()
            .ty(style::ty::LABEL)
            .text_color(style::muted())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.act(of.clone(), cx)))
            .when(under, |d| {
                d.child(div().flex_none().w(style::r(16. + 10. + 14.)))
            })
            .child(text)
            .into_any_element()
    }

    /// Scrolls the line it is in into view once the keyboard gets there.
    fn revealing(&self) -> impl IntoElement + use<> {
        let reveal = self.page.reveal.clone();
        let scroll = self.page.scroll.clone();
        canvas(
            move |bounds, window, _| {
                if !reveal.replace(false) {
                    return;
                }
                let margin = style::r(24.).to_pixels(window.rem_size());
                let by = scroll_by(bounds, scroll.bounds(), margin);
                if by != px(0.) {
                    let at = scroll.offset();
                    let y = (at.y + by).clamp(-scroll.max_offset().y, px(0.));
                    scroll.set_offset(point(at.x, y));
                    window.request_animation_frame();
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

/// What a chat's tooltip says of its figures, where they aren't those of its
/// context meter, and of opening it.
fn foot(chat: &Chat, sum: &Sum) -> String {
    let metered = matches!(chat.key, ChatKey::Chasm(_)) && chat.opens == Opens::Yes;
    let mut out = Vec::new();
    if matches!(chat.key, ChatKey::Outside(..)) {
        out.push("Ran outside Chasm.");
    } else {
        if let Some(why) = listed(sum) {
            out.push(why);
            out.extend(metered.then_some("Its context meter leaves that out."));
        }
    }
    if metered && chat.harness == Harness::Agy {
        out.push("Subagents it ran are counted here, but not in its context meter.");
    }
    out.push(match (chat.opens, &chat.key) {
        (Opens::Yes, ChatKey::Outside(..)) => "Opens in History",
        (Opens::Yes, _) => "Opens the chat",
        (Opens::Deleted, _) => "You deleted it, so only what it used is kept.",
        (Opens::Gone, _) => "Its log is gone, so it can't be opened.",
        (Opens::Together, _) => "Only those that used the most are listed by themselves.",
    });
    out.join(" ")
}

/// What a line is called among the page's elements.
fn row_name(line: &Line) -> String {
    let key = |key: &ChatKey| match key {
        ChatKey::Chasm(id) => id.to_string(),
        ChatKey::Outside(harness, id) => format!("{}-{id}", harness.as_str()),
        ChatKey::Together(at) => format!("others-{at}"),
    };
    match line {
        Line::Chat(of) => format!("usage-chat-{}", key(of)),
        Line::Own(of) => format!("usage-own-{}", key(of)),
        Line::Worker(_, of) => format!("usage-worker-{}", key(of)),
        Line::MoreWorkers(of) => format!("usage-more-{}", key(of)),
        Line::MoreChats => "usage-more".to_owned(),
    }
}

impl Render for UsagePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let fits = self.fits(window);
        let empty =
            (self.drawn.as_ref()).is_some_and(|d| d.report.nothing && d.report.reading.is_none());
        let plain = |title: Option<&'static str>, text: SharedString| {
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(style::space::S4)
                .p(style::r(24.))
                .children(
                    title.map(|t| div().ty(style::ty::UI).text_color(style::strong()).child(t)),
                )
                .child(
                    div()
                        .max_w(style::r(360.))
                        .text_center()
                        .ty(style::ty::LABEL)
                        .text_color(style::faint())
                        .child(text),
                )
                .into_any_element()
        };
        let body = match (&self.drawn, &self.error) {
            (Some(_), _) if empty => plain(
                Some("No usage yet"),
                "What your agents use shows up here after their first turn, by day, project and \
                 chat."
                    .into(),
            ),
            (Some(drawn), _) => div()
                .relative()
                .flex_1()
                .min_h_0()
                .children(maybe_target(|| "usage-shown"))
                .child(
                    div()
                        .id("usage-scroll")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&self.scroll)
                        .px(style::r(MARGIN))
                        .pt(style::space::S16)
                        .pb(style::r(24.))
                        .child(self.content(drawn, fits, window, cx)),
                )
                .child(scroll_edges("usage-edges", &self.scroll))
                .into_any_element(),
            (None, Some(why)) => plain(None, format!("Usage couldn't be read: {why}").into()),
            (None, None) => match &self.machine {
                Some(Machine {
                    name,
                    connected: false,
                }) => plain(None, format!("{name} isn't connected.").into()),
                _ => plain(None, "Adding up…".into()),
            },
        };
        div()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &Next, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &Previous, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &NextTab, _, cx| this.step_tab(1, cx)))
            .on_action(cx.listener(|this, _: &PreviousTab, _, cx| this.step_tab(-1, cx)))
            .on_action(cx.listener(|this, _: &Confirm, window, cx| this.confirm(window, cx)))
            .on_action(cx.listener(|this, _: &Expand, window, cx| this.expand(window, cx)))
            .on_action(cx.listener(|this, _: &Dismiss, _, cx| this.dismiss(cx)))
            .on_action(cx.listener(|_, _: &FocusNext, window, cx| window.focus_next(cx)))
            .on_action(cx.listener(|_, _: &FocusPrevious, window, cx| window.focus_prev(cx)))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .ty(style::ty::UI)
            .text_color(style::text())
            .child(self.measure(cx))
            .child(self.toolbar(fits, empty, cx))
            .child(body)
    }
}

impl UsagePage {
    /// Notes the page's width, drawing it again when another layout fits.
    fn measure(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let width = self.width.clone();
        let this = cx.entity().downgrade();
        canvas(
            move |bounds, window, cx: &mut App| {
                let now = bounds.size.width / style::r(1.).to_pixels(window.rem_size());
                if width.replace(now) != now {
                    let this = this.clone();
                    cx.defer(move |cx| {
                        let _ = this.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}
