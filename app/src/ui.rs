//! Shared studio surfaces and accents. Static styling keeps the render cache
//! and the independently animated player clock intact.
use gpui_kit::component::Theme;
use gpui_kit::{prelude::*, *};

#[derive(Clone, Copy)]
pub struct Palette {
    pub canvas: Hsla,
    pub sidebar: Hsla,
    pub panel: Hsla,
    pub raised: Hsla,
    pub line: Hsla,
    pub soft_line: Hsla,
    pub muted: Hsla,
    pub accent: Hsla,
    pub accent_wash: Hsla,
    pub amber: Hsla,
    pub wave: Hsla,
    pub waveform_unplayed: Hsla,
    pub played_wave: Hsla,
}
pub fn palette(light: bool) -> Palette {
    let color = |day, night| Hsla::from(rgb(if light { day } else { night }));
    Palette {
        canvas: color(0xf1f3f0, 0x171b20),
        sidebar: color(0xe7ece6, 0x1c2228),
        panel: color(0xfafbf8, 0x232a30),
        raised: color(0xffffff, 0x2d353d),
        line: color(0xc4cec5, 0x414c55),
        soft_line: color(0xdde4dc, 0x303940),
        muted: color(0x637168, 0x9daab0),
        accent: color(0x456751, 0xb1c9b0),
        accent_wash: color(0xdce8dc, 0x344339),
        amber: color(0x846538, 0xc9b18a),
        wave: color(0x617c70, 0x87a39b),
        waveform_unplayed: color(0x78847b, 0x929ba0),
        played_wave: color(0x94702f, 0xd8b75f),
    }
}

/// A compact audio mark, used as brand and transport artwork, never sample data.
pub fn studio_mark(edge: f32, _light: bool) -> impl IntoElement {
    let background = Hsla::from(rgb(0x20282e));
    let page = Hsla::from(rgb(0x456751));
    let folded_corner = Hsla::from(rgb(0x78977d));
    let well = Hsla::from(rgb(0x263239));
    let outline = Hsla::from(rgb(0x78977d));
    let pale_wave = Hsla::from(rgb(0xdce8dc));
    let gold_wave = Hsla::from(rgb(0xd8b75f));
    let bar = |x: f32, height: f32, tone: Hsla| {
        div()
            .absolute()
            .left(px(edge * x))
            .top(px(edge * (0.60 - height * 0.5)))
            .w(px(edge * 0.05))
            .h(px(edge * height))
            .rounded_full()
            .bg(tone)
    };
    div()
        .relative()
        .size(px(edge))
        .flex_shrink_0()
        .rounded_lg()
        .bg(background)
        .border_1()
        .border_color(Hsla::from(rgb(0x44554f)))
        .child(
            div()
                .absolute()
                .left(px(edge * 0.18))
                .top(px(edge * 0.17))
                .w(px(edge * 0.64))
                .h(px(edge * 0.68))
                .rounded_md()
                .bg(page),
        )
        .child(
            div()
                .absolute()
                .left(px(edge * 0.49))
                .top(px(edge * 0.18))
                .w(px(edge * 0.20))
                .h(px(edge * 0.17))
                .rounded_sm()
                .bg(folded_corner),
        )
        .child(
            div()
                .absolute()
                .left(px(edge * 0.23))
                .top(px(edge * 0.45))
                .w(px(edge * 0.54))
                .h(px(edge * 0.29))
                .rounded_md()
                .bg(well)
                .border_1()
                .border_color(outline),
        )
        .children([
            bar(0.30, 0.09, pale_wave),
            bar(0.38, 0.16, pale_wave),
            bar(0.46, 0.22, pale_wave),
            bar(0.54, 0.13, gold_wave),
            bar(0.62, 0.20, pale_wave),
            bar(0.70, 0.10, pale_wave),
        ])
}

pub fn chip(text: impl Into<SharedString>, light: bool) -> impl IntoElement {
    let p = palette(light);
    div()
        .flex_shrink_0()
        .px_2()
        .py(px(2.))
        .rounded_md()
        .bg(p.raised)
        .border_1()
        .border_color(p.soft_line)
        .font_family("Bahnschrift")
        .text_size(px(11.))
        .text_color(p.muted)
        .child(text.into())
}

pub fn apply_theme(light: bool, cx: &mut App) {
    Theme::update(cx, |theme| {
        theme.font_family = "Microsoft YaHei UI".into();
        theme.font_size = px(16.);
        macro_rules! tone {
            ($field:ident, $day:expr, $night:expr) => {{
                let color = Hsla::from(rgb(if light { $day } else { $night }));
                theme.colors.$field = color;
                theme.tokens.$field = color.into();
            }};
        }
        tone!(background, 0xf1f3f0, 0x171b20);
        tone!(foreground, 0x27352d, 0xe9eeeb);
        tone!(border, 0xc4cec5, 0x414c55);
        tone!(input, 0xb1bfb4, 0x51616c);
        tone!(muted, 0xe8eee7, 0x2d353d);
        tone!(muted_foreground, 0x637168, 0x9daab0);
        tone!(secondary, 0xe8eee7, 0x2d353d);
        tone!(secondary_foreground, 0x35463b, 0xe1e8e4);
        tone!(secondary_hover, 0xe3ece2, 0x3a454e);
        tone!(secondary_active, 0xdce8dc, 0x344339);
        tone!(primary, 0x456751, 0xb1c9b0);
        tone!(primary_foreground, 0xffffff, 0x1b2b20);
        tone!(primary_hover, 0x567b63, 0xc0d7bf);
        tone!(primary_active, 0x36543f, 0x98b597);
        tone!(button_primary, 0x456751, 0xb1c9b0);
        tone!(button_primary_foreground, 0xffffff, 0x1b2b20);
        tone!(button_primary_hover, 0x567b63, 0xc0d7bf);
        tone!(button_primary_active, 0x36543f, 0x98b597);
        tone!(button, 0xffffff, 0x2d353d);
        tone!(button_foreground, 0x35463b, 0xe1e8e4);
        tone!(button_hover, 0xe3ece2, 0x3a454e);
        tone!(button_active, 0xdce8dc, 0x344339);
        tone!(popover, 0xfafbf8, 0x252e35);
        tone!(popover_foreground, 0x27352d, 0xe9eeeb);
        tone!(list_hover, 0xe3ece2, 0x303b43);
        tone!(list_active, 0xdce8dc, 0x344339);
        tone!(list_active_border, 0x456751, 0xb1c9b0);
        tone!(table, 0xfafbf8, 0x232a30);
        tone!(table_even, 0xf2f5f0, 0x262e35);
        tone!(table_head, 0xe9eee7, 0x2c353d);
        tone!(table_head_foreground, 0x526459, 0xc2cfc7);
        tone!(table_row_border, 0xe3e8e0, 0x323c43);
        tone!(table_hover, 0xe8f0e6, 0x303c43);
        tone!(table_active, 0xdce8dc, 0x344339);
        tone!(table_active_border, 0x456751, 0xb1c9b0);
        tone!(selection, 0xdce8dc, 0x344339);
        tone!(ring, 0x456751, 0xb1c9b0);
        tone!(slider_bar, 0x456751, 0xb1c9b0);
        tone!(slider_thumb, 0xffffff, 0xe0eadf);
        tone!(title_bar, 0xe7ece6, 0x1c2228);
        tone!(title_bar_border, 0xc4cec5, 0x303940);
    });
}
