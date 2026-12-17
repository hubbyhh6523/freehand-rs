mod backend;

use backend::{Backend, Project};
use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, Window, WindowBounds, WindowOptions,
};
use gpui_platform::application;

enum Load {
    Loading,
    Failed(String),
    Ready(Vec<Project>),
}

struct Root {
    load: Load,
}

impl Root {
    fn new(cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async { Backend::connect().and_then(|b| b.projects()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.load = match result {
                    Ok(projects) => Load::Ready(projects),
                    Err(message) => Load::Failed(message),
                };
                cx.notify();
            });
        })
        .detach();
        Root {
            load: Load::Loading,
        }
    }

    fn sidebar(&self) -> impl IntoElement {
        let mut list = div()
            .id("sidebar")
            .flex()
            .flex_col()
            .gap_1()
            .w(px(280.0))
            .h_full()
            .p_3()
            .overflow_y_scroll()
            .bg(rgb(0x252526));
        match &self.load {
            Load::Loading => {
                list = list.child(div().text_color(rgb(0x9d9d9d)).child("Connecting..."));
            }
            Load::Failed(message) => {
                list = list.child(div().text_color(rgb(0xf14c4c)).child(message.clone()));
            }
            Load::Ready(projects) if projects.is_empty() => {
                list = list.child(div().text_color(rgb(0x9d9d9d)).child("No sessions yet"));
            }
            Load::Ready(projects) => {
                for project in projects {
                    list = list.child(
                        div()
                            .mt_2()
                            .text_color(rgb(0xcccccc))
                            .child(format!("{} ({})", project.name, project.count)),
                    );
                    for session in &project.sessions {
                        let title = if session.title.is_empty() {
                            "(untitled)".to_string()
                        } else {
                            session.title.clone()
                        };
                        let mark = match (session.busy, session.pinned) {
                            (true, _) => "* ",
                            (false, true) => "^ ",
                            _ => "",
                        };
                        list = list.child(
                            div()
                                .pl_3()
                                .text_sm()
                                .text_color(rgb(0x9d9d9d))
                                .child(format!("{mark}{title}")),
                        );
                    }
                }
            }
        }
        list
    }
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .text_color(rgb(0xffffff))
            .child(self.sidebar())
            .child(
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(0x6e6e6e))
                    .child("Select a session"),
            )
    }
}

fn main() {
    application().run(|cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(1100.0), px(720.0)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(Root::new),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}
