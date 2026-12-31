//! How markdown looks in replies, thoughts, prompts and review comments.

use crate::style::*;

/// Markdown in the chat: the body role's prose on the active colour
/// scheme, scaled by the text `zoom`. Without `syntax`, code stays
/// uncolored, as a block that is still streaming does.
pub fn chat_markup(syntax: bool, zoom: f32) -> chasm_markup_view::MarkupStyle {
    let body = ty::BODY;
    let mut s = chasm_markup_view::MarkupStyle::github(current().is_dark);
    s.explicit_link = Some(super::local_document_links(None, None));
    s.text_size = design_px(body.size);
    s.background = bg().into();
    s.line_height = body.line.0 / body.size.0;
    s.text_features = body.features();
    // h1 16 px and h2 15 px, no larger than the chat header's title; the
    // rest at the body's size, set apart from it by weight and colour, so
    // no heading reads smaller than its text.
    s.heading_scale = [16. / 14., 15. / 14., 1., 1., 1., 1.];
    s.heading_rule_max_level = 0;
    s.heading_line_height = 1.3;
    s.block_gap = design_px(space::S12);
    s.text_gap = design_px(space::S9);
    s.heading_gap = gpui::px(22.);
    s.heading_color = Some(strong().into());
    s.strong_color = Some(strong().into());
    s.tight_item_gap = design_px(space::S4);
    s.tight_block_gap = design_px(space::S8);
    // `padding-left: 21px` on the list and 2px on each item; the faint
    // marker sits in the space before, centred on the first line.
    s.list_indent = gpui::px(23.);
    s.bullet.size = gpui::px(4.5);
    s.bullet.left = gpui::px(9.);
    s.bullet.top = gpui::px(9.);
    s.marker_color = Some(faint().into());
    s.text_color = text().into();
    s.muted_color = muted().into();
    s.link_color = accent().into();
    s.border_color = border().into();
    s.heading_rule_color = border().into();
    s.inline_code.chip.background = panel2().into();
    s.inline_code.chip.radius = radius::R4;
    s.inline_code.color = Some(strong().into());
    s.code_background = panel().into();
    s.code_border = Some(border().into());
    s.code_inset = Some((design_px(space::S10), design_px(space::S14), gpui::px(11.)));
    s.code_header = Some(chasm_markup_view::CodeHeader {
        height: design_px(height::H26),
        padding_x: design_px(space::S14),
        text_size: design_px(ty::MICRO.size),
        color: faint().into(),
    });
    s.code_copy = Some(chasm_markup_view::CodeCopy {
        icon: crate::icons::Icon::Copy.path().into(),
        wrap_icon: crate::icons::Icon::Wrap.path().into(),
        copied_icon: crate::icons::Icon::Check.path().into(),
        icon_size: design_px(icon::I12),
        height: design_px(height::H20),
        radius: radius::R5,
        inset: design_px(space::S8),
        color: faint().into(),
        hover_color: text().into(),
        hover_background: hover().into(),
        copied_color: run().into(),
        copied_for: std::time::Duration::from_millis(1000),
    });
    s.quote_copy = true;
    s.mono_features = chasm_ui::tokens::font::code();
    s.inline_code.scale = 0.9;
    s.code_text_size = design_px(ty::CODE.size);
    s.code_line_height = ty::CODE.line.0 / ty::CODE.size.0;
    s.radius = radius::R8;
    s.quote_bar_width = border::RULE;
    s.quote_bar_color = edge().into();
    s.quote_text_color = muted().into();
    s.quote_padding = gpui::px(13.);
    s.table_stripe = panel().into();
    s.rule_color = border().into();
    s.checkbox_checked = markup::checkbox_checked().into();
    s.checkbox_check = markup::checkbox_check().into();
    s.checkbox_unchecked_background = markup::checkbox_unchecked_bg().into();
    s.checkbox_unchecked_border = markup::checkbox_unchecked_border().into();
    s.alert_colors = chasm_markup_view::AlertColors {
        note: markup::alert_note().into(),
        tip: markup::alert_tip().into(),
        important: markup::alert_important().into(),
        warning: markup::alert_warning().into(),
        caution: markup::alert_caution().into(),
    };
    s.syntax = syntax.then(|| syntax_colors(self::syntax()));
    s.diff_marks = syntax.then(|| chasm_markup_view::DiffMarks {
        removed: diff_removed_mark().into(),
        added: diff_added_mark().into(),
    });
    s.zoomed(zoom)
}

/// Markdown in a thought: [`chat_markup`] at the label role's size in
/// the muted tone, with tight gaps. Bold, which Codex's summaries are
/// made of, and headings keep the full text colour, so a thought's
/// titles stand out of its prose.
pub fn thought_markup(syntax: bool, zoom: f32) -> chasm_markup_view::MarkupStyle {
    let label = ty::LABEL;
    let mut s = chat_markup(syntax, 1.);
    s.text_size = design_px(label.size);
    s.line_height = label.line.0 / label.size.0;
    s.text_features = label.features();
    s.text_color = muted().into();
    s.strong_color = Some(text().into());
    s.heading_color = Some(text().into());
    s.marker_color = Some(faint().into());
    s.block_gap = design_px(space::S8);
    s.text_gap = design_px(space::S6);
    s.tight_block_gap = design_px(space::S6);
    s.heading_gap = design_px(space::S8);
    s.code_header = None;
    s.code_copy = None;
    s.code_inset = Some((
        design_px(space::S6),
        design_px(space::S10),
        design_px(space::S6),
    ));
    s.code_text_size = design_px(ty::CAPTION.size);
    s.code_line_height = ty::CAPTION.line.0 / ty::CAPTION.size.0;
    s.zoomed(zoom)
}

/// The layout and controls of the tables of a chat's replies, which
/// `tables` keeps the room and the user's choices of, at `zoom`.
pub fn table_tools(tables: chasm_markup_view::Tables, zoom: f32) -> chasm_markup_view::TableTools {
    use crate::icons::Icon;
    chasm_markup_view::TableTools {
        tables,
        cards_icon: Icon::Cards.path().into(),
        table_icon: Icon::Table.path().into(),
        widen_icon: Icon::Widen.path().into(),
        narrow_icon: Icon::Narrow.path().into(),
        icon_size: design_px(icon::I12) * zoom,
        height: design_px(height::H20) * zoom,
        radius: radius::R5,
        color: faint().into(),
        hover_color: text().into(),
        hover_background: hover().into(),
    }
}

/// Markdown in a prompt's bubble: [`chat_markup`] on the bubble's fill,
/// with code set off from it, tighter gaps, and no language strip over
/// code, as the text was typed rather than written as a document.
pub fn prompt_markup(zoom: f32) -> chasm_markup_view::MarkupStyle {
    let mut s = chat_markup(true, 1.);
    s.explicit_link = None;
    s.background = panel2().into();
    s.block_gap = design_px(space::S8);
    s.text_gap = design_px(space::S8);
    s.tight_block_gap = design_px(space::S6);
    s.inline_code.chip.background = bg().into();
    s.code_background = bg().into();
    s.code_header = None;
    s.code_inset = Some((
        design_px(space::S8),
        design_px(space::S10),
        design_px(space::S8),
    ));
    s.radius = radius::R6;
    s.quote_padding = design_px(space::S10);
    s.zoomed(zoom)
}

/// Markdown in the card of a review comment: [`prompt_markup`] in the size
/// of the user's own comments, with the language over code.
pub fn review_markup(zoom: f32) -> chasm_markup_view::MarkupStyle {
    let (body, code) = (ty::UI, ty::CAPTION);
    let mut s = prompt_markup(1.);
    s.text_size = design_px(body.size);
    s.line_height = body.line.0 / body.size.0;
    s.text_features = body.features();
    s.text_color = text2().into();
    s.code_header = chat_markup(true, 1.).code_header;
    s.code_text_size = design_px(code.size);
    s.code_line_height = code.line.0 / code.size.0;
    s.zoomed(zoom)
}
