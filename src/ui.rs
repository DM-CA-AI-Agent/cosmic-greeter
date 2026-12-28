// Copyright 2023 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

//! The pieces the greeter and the lock screen are drawn with, and the windows
//! they keep on every display.

use std::collections::HashMap;
use std::sync::Arc;

use cosmic_gpui::{CosmicTheme, TextInput, icon, lookup_icon, radius, rgba, spinner};
use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, Div, ElementId, Entity, Focusable as _,
    FontWeight, KeyBinding, MouseButton, ObjectFit, RenderImage, SharedString, Stateful,
    Subscription, Window, WindowHandle, WindowOptions, actions, deferred, div, img, prelude::*, px,
};
use uuid::Uuid;

use crate::common::Status;

pub const MAX_WIDTH: f32 = 866.;
const MENU_ITEM_HEIGHT: f32 = 36.;

actions!(cosmic_greeter, [FocusNext, FocusPrevious, Dismiss]);

/// Set on the root of every screen.
pub const CONTEXT: &str = "CosmicGreeter";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("tab", FocusNext, Some(CONTEXT)),
        KeyBinding::new("shift-tab", FocusPrevious, Some(CONTEXT)),
        KeyBinding::new("escape", Dismiss, Some(CONTEXT)),
    ]);
}

/// Picture behind, card in the upper part of the screen.
pub fn screen(picture: Option<Arc<RenderImage>>, card: impl IntoElement, cx: &App) -> Div {
    let theme = CosmicTheme::get(cx);
    div()
        .size_full()
        .relative()
        .font_family(CosmicTheme::font_family(cx))
        .text_size(px(14.0))
        .text_color(rgba(theme.background(false).on))
        .bg(rgba(theme.background(false).base))
        .key_context(CONTEXT)
        .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
        .on_action(|_: &FocusPrevious, window, cx| window.focus_prev(cx))
        .when_some(picture, |screen, picture| {
            screen.child(
                img(picture)
                    .absolute()
                    .size_full()
                    .object_fit(ObjectFit::Cover),
            )
        })
        .child(
            div()
                .absolute()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .child(div().h(gpui::relative(0.14)).flex_none())
                .child(card),
        )
}

/// The box holding the clock on the left and the login form on the right.
pub fn card(left: impl IntoElement, right: impl IntoElement, cx: &App) -> Div {
    let theme = CosmicTheme::get(cx);
    div()
        .w(px(MAX_WIDTH))
        .max_w_full()
        .p(px(16.0))
        .rounded(px(16.0))
        .bg(rgba(theme.background(false).base))
        .flex()
        .items_start()
        .child(div().flex_1().min_w_0().flex().flex_col().child(left))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .justify_center()
                .child(right),
        )
}

/// Date, time, network, battery and the buttons under them.
pub fn overview(status: &Status, military_time: bool, buttons: Div, cx: &App) -> Div {
    let theme = CosmicTheme::get(cx);
    let accent = rgba(theme.accent_text_color());
    let on = rgba(theme.background(false).on);
    let divider = || {
        div()
            .w(px(MAX_WIDTH / 2. - 32.))
            .max_w_full()
            .h(px(1.0))
            .bg(rgba(theme.background(false).divider))
    };
    let mut row = div().flex().items_center().p(px(16.0)).gap(px(12.0));
    if let Some(path) = &status.network_icon {
        row = row.child(icon(path.clone(), px(16.0), on));
    }
    if let Some((path, percent)) = &status.power {
        row = row.child(
            div()
                .flex()
                .items_center()
                .gap(px(4.0))
                .children(path.clone().map(|path| icon(path, px(16.0), on)))
                .child(format!("{percent:.0}%")),
        );
    }
    div()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .flex_col()
                .p(px(16.0))
                .gap(px(12.0))
                .text_color(accent)
                .child(
                    div()
                        .text_size(px(24.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(status.time.format_date()),
                )
                .child(
                    div()
                        .text_size(px(if military_time { 112. } else { 75. }))
                        .line_height(gpui::relative(1.1))
                        .whitespace_nowrap()
                        .child(status.time.format_time(military_time)),
                ),
        )
        .child(divider())
        .child(row)
        .child(divider())
        .child(buttons.pt(px(16.0)))
}

pub fn button_row() -> Div {
    div().flex().flex_wrap().gap(px(8.0))
}

type Click = Box<dyn Fn(&ClickEvent, &mut Window, &mut App)>;

struct Hint(SharedString);

impl Render for Hint {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = CosmicTheme::get(cx);
        let component = &theme.background(false).component;
        div()
            .font_family(CosmicTheme::font_family(cx))
            .text_size(px(12.0))
            .px(px(8.0))
            .py(px(4.0))
            .rounded(radius(theme.radius_s()))
            .bg(rgba(component.base))
            .text_color(rgba(component.on))
            .child(self.0.clone())
    }
}

/// A button which shows `content`, with `hint` as its tooltip.
pub fn action_button(
    id: &'static str,
    hint: String,
    content: impl IntoElement,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Stateful<Div> {
    let theme = CosmicTheme::get(cx);
    let colors = &theme.text_button;
    let (hover, pressed) = (rgba(colors.hover), rgba(colors.pressed));
    let ring = rgba(theme.accent_color());
    let hint = SharedString::from(hint);
    div()
        .id(id)
        .tab_index(0)
        .flex()
        .items_center()
        .justify_center()
        .p(px(10.0))
        .rounded(radius(theme.radius_xl()))
        .border_2()
        .border_color(rgba(colors.base))
        .focus_visible(move |s| s.border_color(ring))
        .cursor_pointer()
        .hover(move |s| s.bg(hover))
        .active(move |s| s.bg(pressed))
        .tooltip(move |_, cx| {
            let hint = hint.clone();
            cx.new(|_| Hint(hint)).into()
        })
        .on_click(on_click)
        .child(content)
}

pub fn icon_button(
    id: &'static str,
    name: &str,
    hint: String,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    cx: &App,
) -> Stateful<Div> {
    let color = rgba(CosmicTheme::get(cx).background(false).on);
    let content: AnyElement = match lookup_icon(name) {
        Some(path) => icon(path, px(16.0), color),
        // Without an icon theme the button still says what it does.
        None => div().child(hint.clone()).into_any_element(),
    };
    action_button(id, hint, content, on_click, cx)
}

/// `button` with `menu` under it while the menu is open.
pub fn dropdown(button: impl IntoElement, menu: Option<AnyElement>) -> Div {
    div()
        .relative()
        .child(button)
        .when_some(menu, |dropdown, menu| {
            dropdown.child(deferred(
                div().absolute().top_full().left_0().mt(px(4.0)).child(menu),
            ))
        })
}

pub struct MenuItem {
    pub id: ElementId,
    pub label: SharedString,
    pub checked: bool,
    pub on_click: Click,
}

impl MenuItem {
    pub fn new(
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        checked: bool,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            checked,
            on_click: Box::new(on_click),
        }
    }
}

pub fn menu(items: Vec<MenuItem>, cx: &App) -> AnyElement {
    let theme = CosmicTheme::get(cx);
    let component = &theme.background(false).component;
    let (hover, ring) = (rgba(component.hover), rgba(theme.accent_color()));
    let on = rgba(component.on);
    let check = lookup_icon("object-select-symbolic");
    let items = items.into_iter().map(|item| {
        let mark = match (&check, item.checked) {
            (Some(path), true) => icon(path.clone(), px(16.0), on),
            (None, true) => div().w(px(16.0)).child("✓").into_any_element(),
            _ => div().w(px(16.0)).flex_none().into_any_element(),
        };
        div()
            .id(item.id)
            .tab_index(0)
            .flex()
            .flex_none()
            .items_center()
            .gap(px(8.0))
            .h(px(MENU_ITEM_HEIGHT))
            .px(px(8.0))
            .border_1()
            .border_color(rgba(component.base))
            .focus_visible(move |s| s.border_color(ring))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(item.on_click)
            .child(mark)
            .child(div().min_w_0().truncate().child(item.label))
    });
    div()
        .id("menu")
        .occlude()
        .flex()
        .flex_col()
        .w(px(240.0))
        .max_h(px(MENU_ITEM_HEIGHT * 7.0))
        .overflow_y_scroll()
        .rounded(radius(theme.radius_s()))
        .border_1()
        .border_color(rgba(component.divider))
        .bg(rgba(component.base))
        .text_color(on)
        .children(items)
        .into_any_element()
}

/// The form column: the user's picture and name, then `rest`.
pub fn form() -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(12.0))
        .w_full()
        .max_w(px(280.0))
}

pub fn avatar(picture: Option<Arc<RenderImage>>) -> Div {
    div()
        .size(px(78.0))
        .flex_none()
        .when_some(picture, |avatar, picture| {
            avatar.child(
                img(picture)
                    .size_full()
                    .rounded_full()
                    .object_fit(ObjectFit::Cover),
            )
        })
}

pub fn busy(text: String, cx: &App) -> Div {
    let color = rgba(CosmicTheme::get(cx).accent_text_color());
    div()
        .flex()
        .items_center()
        .gap(px(8.0))
        .child(spinner("busy", color))
        .child(text)
}

pub fn error_text(text: String, cx: &App) -> Div {
    div()
        .w_full()
        .text_center()
        .text_color(rgba(CosmicTheme::get(cx).destructive_text_color()))
        .child(text)
}

/// The input answering one question from PAM.
pub struct Field {
    pub input: Entity<TextInput>,
    secret: bool,
}

impl Field {
    pub fn new<T: 'static>(
        question: String,
        secret: bool,
        cx: &mut Context<T>,
        on_submit: fn(&mut T, &mut Context<T>),
    ) -> (Self, Subscription) {
        let input = cx.new(|cx| {
            if secret {
                TextInput::password(question, cx)
            } else {
                TextInput::new(question, cx)
            }
        });
        let subscription = cx.subscribe(&input, move |this, _, event, cx| {
            if *event == cosmic_gpui::TextInputEvent::Submitted {
                on_submit(this, cx);
            }
        });
        (Self { input, secret }, subscription)
    }

    /// The field, with a button to show a secret.
    pub fn view(&self, cx: &App) -> Div {
        let input = self.input.clone();
        let row = div()
            .flex()
            .items_center()
            .w_full()
            .gap(px(4.0))
            .child(div().flex_1().min_w_0().child(self.input.clone()));
        if !self.secret {
            return row;
        }
        let revealed = self.input.read(cx).is_revealed();
        let hint = if revealed {
            crate::fl!("hide-password")
        } else {
            crate::fl!("show-password")
        };
        row.child(icon_button(
            "reveal",
            // The Cosmic icon theme has this one eye for both.
            "image-red-eye-symbolic",
            hint,
            move |_, _, cx| input.update(cx, |input, cx| input.set_revealed(!revealed, cx)),
            cx,
        ))
    }
}

/// Keeps a screen's focus on the input it is asking with.
#[derive(Default)]
pub struct InputFocus(Option<gpui::EntityId>);

impl InputFocus {
    /// Focuses a newly shown input once.
    pub fn follow(&mut self, input: Option<&Entity<TextInput>>, window: &mut Window, cx: &mut App) {
        let id = input.map(Entity::entity_id);
        if id != self.0 {
            self.0 = id;
            if let Some(input) = input {
                window.focus(&input.focus_handle(cx), cx);
            }
        }
    }

    /// Gives the focus back to the input when the background is clicked.
    pub fn restore_on_click(screen: Div, input: Option<Entity<TextInput>>) -> Div {
        screen.on_mouse_down(MouseButton::Left, move |_, window, cx| {
            if let Some(input) = &input {
                window.focus(&input.focus_handle(cx), cx);
            }
        })
    }
}

/// One window on each display.
#[derive(Default)]
pub struct Screens {
    open: HashMap<gpui::DisplayId, Screen>,
    next: u64,
}

struct Screen {
    display: Option<Uuid>,
    /// Which request for a window this is.
    request: u64,
    window: Option<gpui::AnyWindowHandle>,
}

impl Screens {
    pub fn close(&mut self, cx: &mut App) {
        for (_, screen) in self.open.drain() {
            close(screen.window, cx);
        }
    }

    /// Opens windows on new displays and closes those of displays which went.
    pub fn sync<T: 'static, V: Render>(
        &mut self,
        options: impl Fn(gpui::DisplayId) -> WindowOptions,
        build: fn(Entity<T>, gpui::DisplayId, &mut Window, &mut Context<V>) -> V,
        screens: fn(&mut T) -> &mut Screens,
        cx: &mut Context<T>,
    ) {
        let displays: HashMap<_, _> = cx
            .displays()
            .iter()
            .map(|display| (display.id(), display.uuid().ok()))
            .collect();
        let gone: Vec<_> = self
            .open
            .iter()
            .filter(|(id, screen)| displays.get(id) != Some(&screen.display))
            .map(|(id, _)| *id)
            .collect();
        for id in gone {
            if let Some(screen) = self.open.remove(&id) {
                close(screen.window, cx);
            }
        }

        for (id, display) in displays {
            if self.open.contains_key(&id) {
                continue;
            }
            self.next += 1;
            let request = self.next;
            self.open.insert(
                id,
                Screen {
                    display,
                    request,
                    window: None,
                },
            );
            let owner = cx.entity();
            let opening = cx.open_window(options(id), move |window, cx| {
                cx.new(|cx| build(owner, id, window, cx))
            });
            cx.spawn(async move |owner, cx| {
                let window: WindowHandle<V> = match opening.await {
                    Ok(window) => window,
                    Err(err) => {
                        tracing::error!("failed to open a window: {err:#}");
                        return;
                    }
                };
                let wanted = owner.update(cx, |owner, _| {
                    screens(owner)
                        .open
                        .get_mut(&id)
                        .filter(|screen| screen.request == request)
                        .map(|screen| screen.window = Some(window.into()))
                        .is_some()
                });
                // The display went, or the screens were closed, while it opened.
                if !wanted.unwrap_or(false) {
                    cx.update(|cx| close(Some(window.into()), cx));
                }
            })
            .detach();
        }
    }
}

fn close(window: Option<gpui::AnyWindowHandle>, cx: &mut App) {
    if let Some(window) = window {
        cx.defer(move |cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .ok();
        });
    }
}
