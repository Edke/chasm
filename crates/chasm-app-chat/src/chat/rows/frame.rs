use super::*;

/// The name of a hover group of `row`, `what` it is: unique among those on
/// screen, as a fade needs, which a name shared by every row isn't.
pub(in crate::chat::rows) fn group_name(what: &str, row: &RowKey) -> SharedString {
    format!("{what}-{row:?}").into()
}

pub(in crate::chat::rows) fn is_call(row: &TimelineRow) -> bool {
    matches!(row.item.body, ItemBody::ToolCall { .. })
}

pub(in crate::chat::rows) fn is_thought(row: &TimelineRow) -> bool {
    matches!(row.item.body, ItemBody::Reasoning { .. })
}

/// What separates a call's status from its time.
pub(in crate::chat) const DOT: &str = " · ";

/// `ms` in whole seconds, as `9s` or `3m 05s`; under half a second, `<1s`.
pub(in crate::chat) fn whole_secs(ms: i64) -> String {
    match (ms.max(0) + 500) / 1000 {
        0 => "<1s".to_owned(),
        secs => crate::chat::dock::duration(secs),
    }
}

/// `label` of the time since `since_ms`, gray, kept current each second.
pub(in crate::chat) fn ticking(
    id: ElementId,
    as_of: AsOf,
    since_ms: i64,
    label: impl Fn(i64) -> String + 'static,
) -> Div {
    let el = div().flex_none().text_color(style::faint());
    div().child(ui::timed(id, as_of, el, move |el, now| {
        el.child(label(now - since_ms))
    }))
}

/// "Running", with for how long from two seconds after `since_ms`.
pub(in crate::chat) fn running_for(id: String, as_of: AsOf, since_ms: i64) -> Div {
    let what = if as_of.lost() { WAS_RUNNING } else { "Running" };
    ticking(ElementId::Name(id.into()), as_of, since_ms, move |ms| {
        match ms {
            ..2000 => what.to_owned(),
            // Whole seconds gone by, as the dock's strip counts them.
            _ => format!("{what}{DOT}{}", crate::chat::dock::duration(ms / 1000)),
        }
    })
}

/// What a command was doing when the connection to its machine was lost.
pub(in crate::chat) const WAS_RUNNING: &str = "Was running";

/// `body` with the caret under it while `item` streams, unless `caret` is
/// unset because the text draws it, or a note if it was cut off.
pub(in crate::chat::rows) fn text_end(mut body: Div, status: ItemStatus, caret: bool) -> Div {
    if caret && status == ItemStatus::Streaming {
        body = body.child(div().mt(style::space::S4).child(ui::caret()));
    }
    if status == ItemStatus::Interrupted {
        body = body.child(
            div()
                .mt(style::r(4.))
                .ty(style::ty::CAPTION)
                .text_color(style::wait())
                .child("The reply was cut off when the turn ended."),
        );
    }
    body
}

/// The handler that opens or closes `key`.
pub(in crate::chat) fn toggle(
    key: &RowKey,
) -> impl Fn(&mut ChatView, &ClickEvent, &mut Window, &mut Context<ChatView>) + 'static {
    let key = key.clone();
    move |this, _, _, cx| {
        if !this.dragged(cx) && !this.toggle_turn_fold(&key, cx) {
            this.toggle(key.clone(), cx)
        }
    }
}

/// The space a row keeps above its content, inside the row.
pub(in crate::chat) fn row_gap(gap: Gap) -> gpui::Rems {
    match gap {
        Gap::None => gpui::Rems::ZERO,
        Gap::Top => style::space::S16 + style::space::S8,
        Gap::Tight => style::space::S6,
        Gap::Normal => style::space::S14,
        // `.col > * + .uwrap { margin-top: 10px }` on the column's gap.
        Gap::Turn => style::space::S14 + style::space::S10,
    }
}

/// A row placed in the centered column, indented under its subagents.
pub(in crate::chat::rows) fn frame(row: &Row, content: AnyElement) -> AnyElement {
    let gap = row_gap(row.gap);
    let mut inner = column();
    // Inside a subagent the gap is part of the indent, so its rule runs on.
    inner = if row.depth > 0 {
        inner.child(
            div()
                .ml(style::r(7. + 16. * f32::from(row.depth - 1)))
                .pl(style::r(14.))
                .pt(gap)
                .border_l_1()
                .border_color(style::border())
                .child(content),
        )
    } else {
        inner.pt(gap).child(content)
    };
    let calls = matches!(row.key, RowKey::Run(..) | RowKey::Live(..));
    centered(inner)
        .id(row_id(&row.key))
        .when(calls, |d| d.debug_selector(|| "calls-row".to_owned()))
        .into_any_element()
}

/// The readable column a transcript's rows share: as wide as its pane
/// allows, up to the cap. Place it with [`centered`].
pub(in crate::chat) fn column() -> Div {
    // The viewport and cap determine the width. An automatic flex minimum
    // would also measure the entire row at its min-content width.
    div().w_full().min_w_0().max_w(style::column::MAX_WIDTH)
}

/// `column` centered in its pane, inside the gutters.
pub(in crate::chat) fn centered(column: impl IntoElement) -> Div {
    div()
        .w_full()
        .flex()
        .justify_center()
        .px(style::column::GUTTER)
        .child(column)
}

/// The status row's line: one height whatever it shows, so the rows
/// above stay where they are as it changes.
pub(in crate::chat::rows) fn status_row() -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .h(style::height::H24)
        .pl(style::space::S2)
        .ty(style::ty::LABEL)
        .text_color(style::muted())
}

/// What the running turn is doing, with how long it has run, or what it was
/// doing when the connection to its machine was lost.
pub(in crate::chat::rows) fn working_line(as_of: AsOf, since_ms: i64, prior_ms: i64) -> Div {
    let el = div().flex_none().text_color(style::faint());
    let elapsed = ui::timed("working-for", as_of, el, move |el, now| {
        let ran = crate::chat::dock::duration((prior_ms + (now - since_ms).max(0)) / 1000);
        let said = match as_of {
            AsOf::Now => format!("Working for {ran}"),
            AsOf::Lost(_) => format!("{ran} when the connection was lost"),
        };
        el.child(
            div()
                .child(said)
                .beside(style::ty::CAPTION, style::ty::LABEL),
        )
    });
    let what = match as_of {
        AsOf::Now => ui::shimmer("Working"),
        AsOf::Lost(_) => div().child("Was working").into_any_element(),
    };
    status_row()
        .debug_selector(move || {
            if as_of.lost() {
                "was-working"
            } else {
                "working"
            }
            .to_owned()
        })
        .child(ui::working(style::icon::I11, as_of))
        .child(what)
        .child(div().flex_1())
        .child(elapsed)
}

/// How a turn ended, after `ms` of work if known.
pub(in crate::chat::rows) fn ended_text(outcome: Outcome, ms: Option<i64>) -> String {
    let what = match outcome {
        Outcome::Completed => "Worked",
        Outcome::Interrupted => "Stopped",
        Outcome::Failed => "Failed",
    };
    match (ms, outcome) {
        (None, _) => what.to_owned(),
        (Some(ms), Outcome::Completed) => {
            format!("{what} for {}", crate::chat::dock::duration(ms / 1000))
        }
        (Some(ms), _) => format!("{what} after {}", crate::chat::dock::duration(ms / 1000)),
    }
}

/// The id that scopes a row's element state, the same wherever it moves.
pub(in crate::chat::rows) fn row_id(key: &RowKey) -> ElementId {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut h);
    ElementId::NamedInteger("row".into(), h.finish())
}

pub(in crate::chat::rows) fn faint_line(text: impl Into<SharedString>) -> Div {
    div()
        .flex()
        .justify_center()
        .h(style::r(24.))
        .items_center()
        .ty(style::ty::CAPTION)
        .text_color(style::faint())
        .child(text.into())
}

/// A one-line row of the transcript's column (`.tfold`): a 12 px glyph
/// at 2 px, then what the caller adds.
pub(in crate::chat::rows) fn fold_row(glyph: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .min_h(style::height::H24)
        .pl(style::space::S2)
        .max_w_full()
        .ty(style::ty::LABEL)
        .text_color(style::muted())
        .child(glyph)
}

/// A one-line clickable row: chevron, then what the caller adds.
pub fn fold_header(
    open: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    foldable(fold_row(ui::chevron(open, style::icon::I12)), on_click)
}

/// `row` as a header that folds what it heads on a click.
pub(in crate::chat::rows) fn foldable(
    row: Div,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    row.id("fold")
        .cursor_pointer()
        .hover(|s| s.text_color(style::text()))
        .on_click(on_click)
}

pub fn ellipsis(text: impl Into<SharedString>) -> Div {
    div()
        .min_w_0()
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
        .child(text.into())
}

/// Tool text in code type, selectable as `select`.
pub(in crate::chat::rows) fn pre(text: impl Into<SharedString>, select: Select) -> Div {
    div()
        .ty(style::ty::CAPTION.code())
        .child(plain(text).selectable(Some(select)))
}

/// `text` as one paragraph in the surrounding style.
pub(in crate::chat) fn plain(text: impl Into<SharedString>) -> InlineText {
    InlineText::new(vec![Segment {
        text: text.into(),
        ..Segment::default()
    }])
}

/// The last `n` lines of `text`, and how many came before them.
pub(in crate::chat::rows) fn last_lines(text: &str, n: usize) -> (usize, String) {
    let lines: Vec<&str> = text.trim_end_matches('\n').lines().collect();
    let cut = lines.len().saturating_sub(n);
    (cut, lines[cut..].join("\n"))
}

/// `piece` of a header after a `·`, both in `color`, the dot as far from
/// what comes before it as from `piece`.
pub(in crate::chat::rows) fn dotted(piece: impl IntoElement, color: Rgba) -> Div {
    div()
        .ml(style::space::S4)
        .flex()
        .items_center()
        .gap(style::space::S4)
        .text_color(color)
        .child(div().flex_none().child("·"))
        .child(piece)
}

/// `text` with its first letter lower case, to follow other words.
pub(in crate::chat::rows) fn lowercase_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The id of the body of part `part` of `item`'s markdown, by the item's
/// ID or its row's key. It is the item's own, so that the body's tables keep how the user chose to see
/// them while the item is out of view.
pub(in crate::chat::rows) fn body_id(
    name: &'static str,
    item: &impl std::hash::Hash,
    part: usize,
) -> ElementId {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (item, part).hash(&mut hasher);
    ElementId::NamedInteger(name.into(), hasher.finish())
}
