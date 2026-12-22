//! Questions to the user.

use std::{cell::Cell, rc::Rc};

use drive_core::transfer::Choice;
use futures::channel::oneshot;
use gpui::{
    AnyElement, App, Entity, Focusable, SharedString, Subscription, Window, div, prelude::*, px,
};
use gpui_component::{
    WindowExt,
    checkbox::Checkbox,
    dialog::Dialog,
    input::{Input, InputEvent, InputState},
};

use crate::{
    theme::Colors,
    ui::{Look, button},
};

/// Quire's modal: a title, the content, and buttons on the right below a line.
pub fn frame(
    dialog: Dialog,
    title: impl Into<SharedString>,
    width: f32,
    body: impl IntoElement,
    buttons: Vec<AnyElement>,
    cx: &App,
) -> Dialog {
    let p = cx.colors();
    // Every dialog has its own button to close it. The corner one would take the focus, and Enter.
    let dialog = dialog.close_button(false);
    dialog
        .w(px(width))
        .p_0()
        .rounded(px(16.))
        .bg(p.float)
        .border_color(p.line_strong)
        .child(
            div()
                .flex()
                .flex_col()
                .text_color(p.fg)
                .text_size(px(13.))
                .line_height(px(18.))
                .child(
                    div()
                        .px_4()
                        .py_3()
                        .border_b_1()
                        .border_color(p.line)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(title.into()),
                )
                .child(body)
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .px_4()
                        .py_3()
                        .border_t_1()
                        .border_color(p.line)
                        .children(buttons),
                ),
        )
}

pub fn close(window: &mut Window, cx: &mut App) {
    window.close_dialog(cx);
}

/// Asks for a yes. Resolves to an error when the dialog is dismissed.
pub fn confirm(
    title: impl Into<SharedString>,
    text: impl Into<SharedString>,
    yes: impl Into<SharedString>,
    look: Look,
    window: &mut Window,
    cx: &mut App,
) -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    let tx = Rc::new(Cell::new(Some(tx)));
    let (title, text, yes) = (title.into(), text.into(), yes.into());
    window.open_dialog(cx, move |dialog, _, cx| {
        let accept = {
            let tx = tx.clone();
            move || tx.take().map(|tx| tx.send(()))
        };
        let on_ok = accept.clone();
        let body = div()
            .px_4()
            .py_4()
            .text_color(cx.colors().muted)
            .child(text.clone());
        let buttons = vec![
            button("no", "Cancel", Look::Plain, cx)
                .on_click(|_, window, cx| close(window, cx))
                .into_any_element(),
            button("yes", yes.clone(), look, cx)
                .on_click(move |_, window, cx| {
                    accept();
                    close(window, cx);
                })
                .into_any_element(),
        ];
        frame(dialog, title.clone(), 420., body, buttons, cx).on_ok(move |_, _, _| {
            on_ok();
            true
        })
    });
    rx
}

/// Asks for a name. `selected` characters are marked, ready to be typed over.
pub fn name(
    title: impl Into<SharedString>,
    value: &str,
    selected: usize,
    yes: &'static str,
    window: &mut Window,
    cx: &mut App,
    done: impl Fn(String, &mut Window, &mut App) + 'static,
) {
    let title = title.into();
    let input = cx.new(|cx| InputState::new(window, cx).default_value(value.to_string()));
    let done = Rc::new(
        move |input: &Entity<InputState>, window: &mut Window, cx: &mut App| {
            let value = input.read(cx).value().to_string();
            close(window, cx);
            done(value, window, cx);
        },
    );
    let enter: Subscription = window.subscribe(&input, cx, {
        let done = done.clone();
        move |input, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                done(&input, window, cx);
            }
        }
    });
    let first = Cell::new(true);
    window.open_dialog(cx, move |dialog, window, cx| {
        // Lives as long as the dialog.
        let _ = &enter;
        if first.replace(false) {
            input.focus_handle(cx).focus(window, cx);
            input.update(cx, |input, cx| {
                input.set_selected_range(0..selected, cx);
            });
        }
        let body = div().px_4().py_4().child(Input::new(&input));
        let (input, done) = (input.clone(), done.clone());
        let buttons = vec![
            button("no", "Cancel", Look::Plain, cx)
                .on_click(|_, window, cx| close(window, cx))
                .into_any_element(),
            button("yes", yes, Look::Primary, cx)
                .on_click(move |_, window, cx| done(&input, window, cx))
                .into_any_element(),
        ];
        frame(dialog, title.clone(), 400., body, buttons, cx)
    });
}

/// Asks what to do about a name that is taken; dismissing it cancels the copy.
pub fn conflict(
    name: &str,
    folder: bool,
    window: &mut Window,
    cx: &mut App,
) -> oneshot::Receiver<Option<(Choice, bool)>> {
    let (tx, rx) = oneshot::channel();
    let tx = Rc::new(Cell::new(Some(tx)));
    let all = Rc::new(Cell::new(false));
    let name = name.to_string();
    window.open_dialog(cx, move |dialog, _, cx| {
        let text = if folder {
            "Merging adds the files to the folder that is there. You are asked again about \
             files with the same name."
        } else {
            "Replacing it overwrites what is there now."
        };
        let checked = all.get();
        let body = div()
            .px_4()
            .py_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_color(cx.colors().muted).child(text))
            .child(
                Checkbox::new("all")
                    .label("Do this for all")
                    .checked(checked)
                    .on_click({
                        let all = all.clone();
                        move |on: &bool, window, _| {
                            all.set(*on);
                            window.refresh();
                        }
                    }),
            );
        let choice = |id: &'static str, label: &'static str, look, choice| {
            let (tx, all) = (tx.clone(), all.clone());
            button(id, label, look, cx)
                .on_click(move |_, window, cx| {
                    if let Some(tx) = tx.take() {
                        let _ = tx.send(Some((choice, all.get())));
                    }
                    close(window, cx);
                })
                .into_any_element()
        };
        let buttons = vec![
            choice("skip", "Skip", Look::Plain, Choice::Skip),
            choice("both", "Keep both", Look::Plain, Choice::KeepBoth),
            choice(
                "replace",
                if folder { "Merge" } else { "Replace" },
                Look::Primary,
                Choice::Replace,
            ),
        ];
        frame(
            dialog,
            format!("“{name}” already exists"),
            440.,
            body,
            buttons,
            cx,
        )
    });
    rx
}
