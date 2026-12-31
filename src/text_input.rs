use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementInputHandler, EntityInputHandler,
    EventEmitter, FocusHandle, Focusable, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Point,
    SharedString, UTF16Selection, Window, div, prelude::*, px,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::theme;

#[derive(Clone, Debug)]
pub enum TextInputEvent {
    Submit(String),
    Cancel,
}

pub struct TextInput {
    pub focus_handle: FocusHandle,
    pub content: SharedString,
    placeholder: SharedString,
    selected_range: Range<usize>,
    marked_range: Option<Range<usize>>,
    clear_on_submit: bool,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl TextInput {
    pub fn new(cx: &mut Context<Self>, placeholder: impl Into<SharedString>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            content: "".into(),
            placeholder: placeholder.into(),
            selected_range: 0..0,
            marked_range: None,
            clear_on_submit: true,
        }
    }

    pub fn new_field(cx: &mut Context<Self>, placeholder: impl Into<SharedString>) -> Self {
        let mut input = Self::new(cx, placeholder);
        input.clear_on_submit = false;
        input
    }

    pub fn text(&self) -> &str {
        self.content.as_ref()
    }

    pub fn set_text(&mut self, text: impl Into<SharedString>, cx: &mut Context<Self>) {
        let text: SharedString = text.into();
        let len = text.len();
        self.content = text;
        self.selected_range = len..len;
        self.marked_range = None;
        cx.notify();
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty() && self.marked_range.is_none()
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.content = "".into();
        self.selected_range = 0..0;
        self.marked_range = None;
        cx.notify();
    }

    pub fn take_committed(&mut self, cx: &mut Context<Self>) -> String {
        if self.marked_range.is_some() {
            return String::new();
        }
        let text = self.content.to_string();
        self.clear(cx);
        text
    }

    fn clamp_range(&self, range: Range<usize>) -> Range<usize> {
        let len = self.content.len();
        let start = range.start.min(len);
        let end = range.end.min(len).max(start);
        start..end
    }

    fn prev_grapheme(&self, offset: usize) -> usize {
        self.content[..offset.min(self.content.len())]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0)
    }

    fn next_grapheme(&self, offset: usize) -> usize {
        let offset = offset.min(self.content.len());
        self.content[offset..]
            .grapheme_indices(true)
            .nth(1)
            .map(|(idx, _)| offset + idx)
            .unwrap_or(self.content.len())
    }

    fn replace_utf8_range(&mut self, range: Range<usize>, new_text: &str, cx: &mut Context<Self>) {
        let range = self.clamp_range(range);
        let mut updated = String::with_capacity(self.content.len() - range.len() + new_text.len());
        updated.push_str(&self.content[..range.start]);
        updated.push_str(new_text);
        updated.push_str(&self.content[range.end..]);
        let cursor = range.start + new_text.len();
        self.content = updated.into();
        self.selected_range = cursor..cursor;
        self.marked_range = None;
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        if self.marked_range.is_some() {
            return;
        }

        if mods.platform {
            match key {
                "a" => {
                    self.selected_range = 0..self.content.len();
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "c" => {
                    let range = self.clamp_range(self.selected_range.clone());
                    if !range.is_empty() {
                        let text = self.content[range].to_string();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    cx.stop_propagation();
                    return;
                }
                "x" => {
                    let range = self.clamp_range(self.selected_range.clone());
                    if !range.is_empty() {
                        let text = self.content[range.clone()].to_string();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        self.replace_utf8_range(range, "", cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "v" => {
                    if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                        let cleaned = text.replace(['\r', '\n'], " ");
                        self.replace_utf8_range(self.selected_range.clone(), &cleaned, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                "left" => {
                    self.selected_range = 0..0;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "right" => {
                    let len = self.content.len();
                    self.selected_range = len..len;
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                _ => return,
            }
        }

        match key {
            "enter" => {
                let text = if self.clear_on_submit {
                    self.take_committed(cx)
                } else if self.marked_range.is_some() {
                    String::new()
                } else {
                    self.content.to_string()
                };
                if !text.is_empty() {
                    cx.emit(TextInputEvent::Submit(text));
                }
                cx.stop_propagation();
            }
            "escape" => {
                cx.emit(TextInputEvent::Cancel);
                cx.stop_propagation();
            }
            "backspace" => {
                let range = self.clamp_range(self.selected_range.clone());
                if !range.is_empty() {
                    self.replace_utf8_range(range, "", cx);
                } else if range.start > 0 {
                    let prev = self.prev_grapheme(range.start);
                    self.replace_utf8_range(prev..range.start, "", cx);
                }
                cx.stop_propagation();
            }
            "delete" => {
                let range = self.clamp_range(self.selected_range.clone());
                if !range.is_empty() {
                    self.replace_utf8_range(range, "", cx);
                } else if range.end < self.content.len() {
                    let next = self.next_grapheme(range.end);
                    self.replace_utf8_range(range.end..next, "", cx);
                }
                cx.stop_propagation();
            }
            "left" => {
                let range = self.clamp_range(self.selected_range.clone());
                let pos = if !range.is_empty() {
                    range.start
                } else {
                    self.prev_grapheme(range.start)
                };
                self.selected_range = pos..pos;
                cx.notify();
                cx.stop_propagation();
            }
            "right" => {
                let range = self.clamp_range(self.selected_range.clone());
                let pos = if !range.is_empty() {
                    range.end
                } else {
                    self.next_grapheme(range.end)
                };
                self.selected_range = pos..pos;
                cx.notify();
                cx.stop_propagation();
            }
            "home" => {
                self.selected_range = 0..0;
                cx.notify();
                cx.stop_propagation();
            }
            "end" => {
                let len = self.content.len();
                self.selected_range = len..len;
                cx.notify();
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.content.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.content.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_from_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range.start)..self.offset_from_utf16(range.end)
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.clamp_range(self.range_from_utf16(&range_utf16));
        actual_range.replace(self.range_to_utf16(&range));
        Some(self.content[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = self.clamp_range(self.selected_range.clone());
        Some(UTF16Selection {
            range: self.range_to_utf16(&range),
            reversed: false,
        })
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.clamp_range(self.range_from_utf16(&range_utf16));
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|r| self.range_to_utf16(r))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        self.replace_utf8_range(range, new_text, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.clamp_range(
            range_utf16
                .as_ref()
                .map(|r| self.range_from_utf16(r))
                .or(self.marked_range.clone())
                .unwrap_or(self.selected_range.clone()),
        );
        self.content =
            (self.content[0..range.start].to_owned() + new_text + &self.content[range.end..])
                .into();
        self.marked_range = if new_text.is_empty() {
            None
        } else {
            Some(range.start..range.start + new_text.len())
        };
        let insertion_start = self.offset_to_utf16(range.start);
        let inserted = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                self.range_from_utf16(
                    &(insertion_start + selected.start.min(inserted)
                        ..insertion_start + selected.end.min(inserted)),
                )
            })
            .unwrap_or_else(|| range.start + new_text.len()..range.start + new_text.len());
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(bounds)
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.content.encode_utf16().count())
    }
}

impl gpui::Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let empty = self.is_empty();
        let focus = self.focus_handle.clone();
        let entity = cx.entity();

        let content_el = if empty {
            div()
                .flex()
                .items_center()
                .when(focused, |el| {
                    el.child(div().w(px(1.5)).h(px(14.)).mr(px(1.)).bg(theme::accent()))
                })
                .child(
                    div()
                        .text_color(theme::text_muted())
                        .child(self.placeholder.clone()),
                )
                .into_any_element()
        } else if let Some(marked) = self.marked_range.clone() {
            let marked = self.clamp_range(marked);
            let before = self.content[..marked.start].to_string();
            let mid = self.content[marked.start..marked.end].to_string();
            let after = self.content[marked.end..].to_string();
            div()
                .flex()
                .items_center()
                .whitespace_nowrap()
                .when(!before.is_empty(), |el| el.child(before))
                .child(
                    div()
                        .border_b_1()
                        .border_color(theme::accent())
                        .text_color(theme::text_primary())
                        .child(mid),
                )
                .when(!after.is_empty(), |el| el.child(after))
                .into_any_element()
        } else {
            let sel = self.clamp_range(self.selected_range.clone());
            let before = self.content[..sel.start].to_string();
            let selected = self.content[sel.start..sel.end].to_string();
            let after = self.content[sel.end..].to_string();
            div()
                .flex()
                .items_center()
                .whitespace_nowrap()
                .when(!before.is_empty(), |el| el.child(before))
                .when(!selected.is_empty(), |el| {
                    el.child(
                        div()
                            .rounded(px(2.))
                            .bg(theme::accent_soft())
                            .text_color(theme::text_primary())
                            .child(selected),
                    )
                })
                .when(focused && sel.is_empty(), |el| {
                    el.child(div().w(px(1.5)).h(px(14.)).bg(theme::accent()))
                })
                .when(!after.is_empty(), |el| el.child(after))
                .into_any_element()
        };

        div()
            .id(SharedString::from(format!(
                "text-input-{}",
                cx.entity_id().as_u64()
            )))
            .flex_1()
            .h(px(30.))
            .px(px(10.))
            .relative()
            .overflow_hidden()
            .flex()
            .items_center()
            .rounded(px(7.))
            .bg(theme::bg_track())
            .border_1()
            .border_color(if focused {
                theme::accent_border()
            } else {
                theme::border_default()
            })
            .text_size(px(12.5))
            .text_color(theme::text_primary())
            .cursor(CursorStyle::IBeam)
            .track_focus(&focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    let len = this.content.len();
                    this.selected_range = len..len;
                    cx.notify();
                }),
            )
            .child(content_el)
            .child(
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        window.handle_input(
                            &focus,
                            ElementInputHandler::new(bounds, entity.clone()),
                            cx,
                        );
                    },
                )
                .absolute()
                .size_full(),
            )
    }
}
