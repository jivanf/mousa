use gpui::{prelude::*, *};
use mousa::{
    theme::{border, color, font, layout, size, space, text},
    ui,
};

#[derive(Clone)]
struct Track {
    title: &'static str,
    artist: &'static str,
    duration: &'static str,
    unavailable: Option<&'static str>,
}

pub struct Preview {
    state: String,
    tracks: Vec<Track>,
    selected: Vec<usize>,
    playing: Option<usize>,
}

impl Preview {
    pub fn new(state: &str) -> Self {
        let tracks = if state == "empty" {
            Vec::new()
        } else {
            vec![
                Track {
                    title: "Erbarme dich, mein Gott",
                    artist: "Julia Hamari · Bach: St Matthew Passion",
                    duration: "6:42",
                    unavailable: None,
                },
                Track {
                    title: "Goldberg Variations, BWV 988: Aria",
                    artist: "Glenn Gould",
                    duration: "3:05",
                    unavailable: None,
                },
                Track {
                    title: "Cello Suite No. 1 in G Major: Prélude",
                    artist: "Yo-Yo Ma",
                    duration: "2:31",
                    unavailable: (state == "unavailable").then_some("UNAVAILABLE"),
                },
            ]
        };
        Self {
            state: state.into(),
            selected: if state == "selection" {
                vec![0, 1]
            } else {
                vec![]
            },
            playing: (state == "playing").then_some(0),
            tracks,
        }
    }
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let count = self.tracks.len();
        let mut table = div()
            .flex_1()
            .min_h_0()
            .border(border::strong())
            .border_color(color::ink())
            .flex()
            .flex_col();
        if !self.selected.is_empty() {
            let selected = self.selected.len();
            table = table.child(ui::selection_bar(
                selected,
                0,
                true,
                div().child(
                    ui::selection_action("queue-remove-selected", "REMOVE", "x", true).on_click(
                        cx.listener(|this, _, _, cx| {
                            let mut indices = this.selected.clone();
                            indices.sort_unstable_by(|a, b| b.cmp(a));
                            for index in indices {
                                this.tracks.remove(index);
                            }
                            this.selected.clear();
                            cx.notify();
                        }),
                    ),
                ),
                ui::selection_action("queue-clear-selection", "CLEAR", "x", false).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.selected.clear();
                        cx.notify();
                    }),
                ),
            ));
        }
        if self.tracks.is_empty() {
            table = table.child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap(space::lg())
                    .child(
                        div()
                            .text_size(text::track_title())
                            .font_weight(FontWeight::BOLD)
                            .child("The queue is yours to fill."),
                    )
                    .child("Open Search to find music and add it to a playlist."),
            );
        } else {
            for (index, track) in self.tracks.clone().into_iter().enumerate() {
                let unavailable = track.unavailable.is_some();
                let playing = self.playing == Some(index);
                let selected = self.selected.contains(&index);
                // Production queue rows are sized by the virtualized list. Keep
                // the static Workbench stack from flex-shrinking a row and its
                // one-pixel divider into a neighboring row.
                let row = ui::track_row(index, playing)
                    .flex_shrink_0()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.selected.contains(&index) {
                            this.selected.retain(|candidate| *candidate != index);
                        } else {
                            this.selected.push(index);
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(size::track_lead_face())
                            .flex_shrink_0()
                            .font_family(font::MONO)
                            .text_size(text::secondary())
                            .child(format!("{:02}", index + 1)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .font_weight(FontWeight::BOLD)
                                    .when(unavailable, |d| d.line_through())
                                    .child(track.title),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(text::secondary())
                                    .when(!unavailable, |d| d.text_color(color::muted()))
                                    .child(track.artist),
                            ),
                    )
                    .when_some(track.unavailable, |d, label| {
                        d.child(
                            div()
                                .h(size::availability_height())
                                .px(space::sm())
                                .flex()
                                .items_center()
                                .border(border::strong())
                                .border_color(color::ink())
                                .bg(color::canvas())
                                .font_family(font::MONO)
                                .text_size(text::label())
                                .font_weight(FontWeight::BOLD)
                                .child(label),
                        )
                    })
                    .when(!unavailable, |d| {
                        d.child(
                            div()
                                .min_w(layout::time_label())
                                .text_right()
                                .font_family(font::MONO)
                                .text_size(text::label())
                                .child(track.duration),
                        )
                    });
                table = table.child(ui::selectable_track_row(
                    row,
                    selected,
                    playing,
                    move |_, _, _| {},
                ));
            }
        }
        div()
            .size_full()
            .p(space::xl())
            .flex()
            .flex_col()
            .gap(space::lg())
            .child(div().text_size(text::page_title()).child("Queue"))
            .child(
                div()
                    .text_size(text::secondary())
                    .child(format!("{count} tracks · {} state", self.state)),
            )
            .child(table)
    }
}
