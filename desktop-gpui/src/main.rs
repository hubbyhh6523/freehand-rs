mod backend;

use backend::{Backend, Entry, Kind, Project};
use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, Window, WindowBounds, WindowOptions,
};
use gpui_platform::application;

enum Load {
    Loading,
    Failed(String),
    Ready(Vec<Project>),
}

enum Chat {
    None,
    Loading,
    Failed(String),
    Ready(Vec<Entry>),
}

struct Root {
    load: Load,
    backend: Option<Backend>,
    selected: Option<String>,
    chat: Chat,
}

impl Root {
    fn new(cx: &mut Context<Self>) -> Self {
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async {
                    let backend = Backend::connect()?;
                    let projects = backend.projects()?;
                    Ok::<_, String>((backend, projects))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((backend, projects)) => {
                        this.backend = Some(backend);
                        this.load = Load::Ready(projects);
                    }
                    Err(message) => this.load = Load::Failed(message),
                }
                cx.notify();
            });
        })
        .detach();
        Root {
            load: Load::Loading,
            backend: None,
            selected: None,
            chat: Chat::None,
        }
    }

    fn open(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.selected = Some(id.clone());
        self.chat = Chat::Loading;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let wanted = id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { backend.history(&wanted) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.selected.as_deref() != Some(id.as_str()) {
                    return;
                }
                this.chat = match result {
                    Ok(entries) => Chat::Ready(entries),
                    Err(message) => Chat::Failed(message),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div()
            .id("sidebar")
            .flex()
            .flex_col()
            .flex_none()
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
                        let active = self.selected.as_deref() == Some(session.id.as_str());
                        let id = session.id.clone();
                        list = list.child(
                            div()
                                .id(session.id.clone())
                                .pl_3()
                                .py_1()
                                .text_sm()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_color(if active { rgb(0xffffff) } else { rgb(0x9d9d9d) })
                                .bg(if active { rgb(0x37373d) } else { rgb(0x252526) })
                                .hover(|style| style.bg(rgb(0x2a2d2e)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open(id.clone(), cx);
                                }))
                                .child(format!("{mark}{title}")),
                        );
                    }
                }
            }
        }
        list
    }

    fn messages(&self) -> impl IntoElement {
        let pane = div().id("messages").flex().flex_col().flex_1().h_full();
        let hint = |text: String, color: u32| {
            pane.clone()
                .items_center()
                .justify_center()
                .text_color(rgb(color))
                .child(text)
        };
        match &self.chat {
            Chat::None => hint("Select a session".into(), 0x6e6e6e),
            Chat::Loading => hint("Loading...".into(), 0x6e6e6e),
            Chat::Failed(message) => hint(message.clone(), 0xf14c4c),
            Chat::Ready(entries) if entries.is_empty() => hint("Empty session".into(), 0x6e6e6e),
            Chat::Ready(entries) => {
                let mut column = pane.overflow_y_scroll().p_4().gap_3();
                for entry in entries {
                    column = column.child(bubble(entry));
                }
                column
            }
        }
    }
}

fn bubble(entry: &Entry) -> gpui::Div {
    let (label, color, background) = match entry.kind {
        Kind::User => ("You", 0xffffff, 0x2f3b4c),
        Kind::Assistant => ("freehand", 0xdddddd, 0x252526),
        Kind::Thought => ("thinking", 0x8a8a8a, 0x1e1e1e),
        Kind::Tool => ("tool", 0xc9b26b, 0x2a2a24),
        Kind::Note => ("note", 0x8a8a8a, 0x1e1e1e),
    };
    div()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .rounded_md()
        .bg(rgb(background))
        .text_color(rgb(color))
        .child(div().text_xs().text_color(rgb(0x7a7a7a)).child(label))
        .child(entry.text.clone())
}

impl Render for Root {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .text_color(rgb(0xffffff))
            .child(self.sidebar(cx))
            .child(self.messages())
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
