#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod attention;
mod backend;
mod filedialog;
mod input;
mod lines;
mod markdown;
mod winstate;

use backend::{Backend, Credential, Entry, Event, Kind, OutgoingImage, Project};
use gpui::{
    div, prelude::*, px, rgb, size, App, Bounds, Context, Entity, FontStyle, FontWeight,
    HighlightStyle, KeyBinding, ScrollHandle, SharedString, StyledText, UnderlineStyle, Window,
    WindowBounds, WindowOptions,
};
use gpui_platform::application;
use input::{Submitted, TextInput};
use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

gpui::actions!(
    root,
    [
        NewSession,
        FocusSearch,
        OpenAccounts,
        StopTurn,
        CopySelection
    ]
);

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

/// The models the open session's service offers.
enum ModelState {
    Loading,
    Ready(backend::ModelList),
    Failed(String),
}

/// The sidebar's list: the projects, or one of the lists that sit beside them.
enum SideView {
    Projects,
    Archived {
        project: String,
        path: Option<String>,
        rows: Option<Result<Vec<backend::Session>, String>>,
    },
    Trash(Option<Result<Vec<backend::TrashItem>, String>>),
}

/// The settings page, shown in place of the conversation.
struct Settings {
    /// A GitHub Copilot sign-in in progress.
    copilot: Option<backend::CopilotStep>,
    /// Preferences tab instead of accounts.
    prefs_tab: bool,
    prefs: backend::Prefs,
    /// The MCP form is open.
    mcp_form: bool,
    /// The saved model services, the active one marked.
    connections: Vec<backend::Conn>,
    /// The custom model service form is open.
    custom: bool,
    /// The form talks Anthropic Messages instead of the OpenAI chat protocol.
    anthropic: bool,
    credentials: Vec<Credential>,
    /// The service whose API key is being typed.
    key_for: Option<String>,
    /// The add-skill form is open.
    skill_form: bool,
    /// The saved connection whose Delete button was pressed once.
    confirm_conn: Option<String>,
    /// The saved connection the custom form is editing.
    editing_conn: Option<String>,
    /// The edit form asks for the saved key to be removed.
    clear_key: bool,
    /// The skill whose Remove button was pressed once.
    confirm_skill: Option<String>,
    message: Option<String>,
}

/// An image picked for the next message.
struct Attachment {
    /// The file's name, sent along with the message.
    name: String,
    /// Base64 of the file's bytes, the form the server takes.
    data: String,
    /// The local file, for the preview.
    path: std::path::PathBuf,
}

/// A message sent from this window whose user event has not come back yet. Its pictures
/// show from the local files until a history read carries the stored ones.
struct PendingSend {
    id: u64,
    session: String,
    text: String,
    images: Vec<Attachment>,
}

/// The largest picture the server accepts: 4 MB.
const MAX_IMAGE_BYTES: usize = 4_000_000;
/// The most pictures one message takes.
const MAX_IMAGES: usize = 8;

/// A piece of chat text that can be selected with the mouse, in document order.
#[derive(Clone)]
struct TextBlock {
    entry: usize,
    block: usize,
    text: String,
    layout: gpui::TextLayout,
}

/// A place in the chat text: the entry, the block inside it, and a UTF-8 byte offset.
#[derive(Clone, Copy, PartialEq, Eq)]
struct BlockPos {
    entry: usize,
    block: usize,
    offset: usize,
}

/// A selection in the chat text, from where the drag started to where it is now.
#[derive(Clone, Copy, PartialEq, Eq)]
struct TextSelection {
    anchor: BlockPos,
    focus: BlockPos,
}

/// What a right-click context menu is for.
#[derive(Clone)]
enum ContextMenuKind {
    /// The conversation text; `block` is the paragraph or code block clicked.
    ChatText { block: (usize, usize) },
    /// A text field.
    Input { target: Entity<TextInput> },
}

/// A right-click menu and where the mouse was.
#[derive(Clone)]
struct ContextMenu {
    at: gpui::Point<gpui::Pixels>,
    kind: ContextMenuKind,
}

struct Root {
    load: Load,
    backend: Option<Backend>,
    selected: Option<String>,
    chat: Chat,
    busy: bool,
    notice: Option<String>,
    /// A folder waiting for the person to say whether they trust it.
    trust_ask: Option<String>,
    /// Sessions made in this window that the server does not list yet (no message).
    fresh: Vec<backend::Fresh>,
    /// Pinned sessions of every project, listed above the projects.
    pinned: Vec<backend::Session>,
    /// Projects folded shut in the sidebar (by path, or "" for the loose ones).
    folded: std::collections::HashSet<String>,
    /// Which extra list replaces the projects: archived ones of a project, or the trash.
    side_view: SideView,
    settings: Option<Settings>,
    models: ModelState,
    model_menu: bool,
    /// When a menu was closed by a press outside it: the release of that same press also lands
    /// on the toggle chip, which must not open the menu again.
    menu_dismissed: Option<std::time::Instant>,
    effort: backend::EffortInfo,
    effort_menu: bool,
    key_input: Entity<TextInput>,
    custom_name: Entity<TextInput>,
    custom_base: Entity<TextInput>,
    custom_model: Entity<TextInput>,
    custom_key: Entity<TextInput>,
    custom_agent: Entity<TextInput>,
    mcp_name: Entity<TextInput>,
    mcp_target: Entity<TextInput>,
    mcp_pairs: Entity<TextInput>,
    input: Entity<TextInput>,
    scroll: ScrollHandle,
    stream_gen: u64,
    /// The event stream is down and being retried.
    reconnecting: bool,
    /// The title being typed for the open session, when renaming.
    renaming: bool,
    rename_input: Entity<TextInput>,
    /// The delete button was pressed once: the next press deletes.
    confirm_delete: bool,
    /// The session's own actions row is open.
    session_menu: bool,
    /// A right-clicked session row's menu: the session and where the mouse was.
    row_menu: Option<(String, gpui::Point<gpui::Pixels>)>,
    /// A right-click menu for conversation text or a text field, and where it opened.
    context_menu: Option<ContextMenu>,
    /// Tool calls (by place in the chat) whose output is shown in full.
    expanded_tools: std::collections::HashSet<usize>,
    /// Pictures picked for the message being written.
    attachments: Vec<Attachment>,
    /// Sent messages whose pictures are not in the history yet.
    pending_sent: Vec<PendingSend>,
    /// Numbers sends, so a failed one takes its own pictures back.
    send_gen: u64,
    /// Stored pictures copied to local files for display: (session, picture name) -> file.
    pictures: std::collections::HashMap<(String, String), std::path::PathBuf>,
    /// Pictures being fetched now.
    pictures_loading: std::collections::HashSet<(String, String)>,
    search_input: Entity<TextInput>,
    skill_name: Entity<TextInput>,
    skill_text: Entity<TextInput>,
    /// The trash entry whose permanent-delete button was pressed once.
    confirm_purge: Option<String>,
    /// A mouse selection in the conversation, and whether the mouse is dragging it.
    selection: Option<TextSelection>,
    selecting: bool,
    /// Where the selectable text blocks were laid out this frame; rebuilt every render.
    text_blocks: Rc<RefCell<Vec<TextBlock>>>,
    /// Focus for the conversation while text is selected, so Ctrl+C reaches Root.
    chat_focus: gpui::FocusHandle,
    /// A weak handle to this view, used by the window-level mouse listeners.
    weak_self: gpui::WeakEntity<Root>,
    /// Search results for the text in the search box; None when the box is empty.
    search: Option<Vec<backend::Hit>>,
    search_gen: u64,
    /// Counts window moves/resizes, so only the last one in a burst is saved.
    bounds_gen: u64,
    /// Turns that ended while the window was behind, for the taskbar flash.
    unseen: attention::Unseen,
    /// A turn just ended; the next render (which has the window) decides about flashing.
    turn_done: bool,
}

impl Root {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| TextInput::message("Message freehand...", cx));
        let key_input = cx.new(|cx| TextInput::secret("Paste the API key, then press Enter", cx));
        cx.subscribe(&key_input, |this, _, event: &Submitted, cx| {
            this.save_key(event.0.clone(), cx);
        })
        .detach();
        cx.subscribe(&input, |this, _, event: &Submitted, cx| {
            this.send(event.0.clone(), cx);
        })
        .detach();
        let rename_input = cx.new(|cx| TextInput::new("New title, then Enter", cx));
        cx.subscribe(&rename_input, |this, _, event: &Submitted, cx| {
            this.rename(event.0.clone(), cx);
        })
        .detach();
        cx.subscribe_in(
            &rename_input,
            window,
            |this, _, _: &input::Cancelled, window, cx| {
                if this.context_menu.is_some() {
                    this.dismiss(cx);
                    return;
                }
                this.renaming = false;
                let handle = this.input.read(cx).focus_handle_clone();
                window.focus(&handle, cx);
                cx.notify();
            },
        )
        .detach();
        let search_input = cx.new(|cx| TextInput::new("Search sessions", cx));
        cx.subscribe_in(
            &search_input,
            window,
            |this, _, _: &input::Cancelled, window, cx| {
                if this.context_menu.is_some() {
                    this.dismiss(cx);
                    return;
                }
                this.search_input
                    .update(cx, |input, cx| input.set_text("", window, cx));
                cx.notify();
            },
        )
        .detach();
        let skill_name = cx.new(|cx| TextInput::field("Skill name, e.g. review", false, cx));
        let skill_text =
            cx.new(|cx| TextInput::area(
                "SKILL.md text (frontmatter and instructions). Enter adds a line, Ctrl+Enter saves.",
                cx,
            ));
        let custom_name = cx.new(|cx| TextInput::field("Name, e.g. My gateway", false, cx));
        let custom_base = cx.new(|cx| TextInput::field("Address, e.g. https://host/v1", false, cx));
        let custom_model = cx.new(|cx| TextInput::field("Model ID, e.g. gpt-4o", false, cx));
        let custom_key = cx.new(|cx| TextInput::field("API key (leave empty if none)", true, cx));
        let custom_agent = cx.new(|cx| {
            TextInput::field(
                "User-Agent (optional, default freehand/<version>)",
                false,
                cx,
            )
        });
        let mcp_name = cx.new(|cx| TextInput::field("Name, e.g. docs", false, cx));
        let mcp_target =
            cx.new(|cx| TextInput::field("Command (npx -y pkg) or https:// address", false, cx));
        let mcp_pairs = cx.new(|cx| {
            TextInput::field(
                "Env or headers, NAME=VALUE (optional; may hold a key)",
                true,
                cx,
            )
        });
        for field in [&mcp_name, &mcp_target, &mcp_pairs] {
            cx.subscribe_in(field, window, |this, _, _: &Submitted, _, cx| {
                this.add_mcp(cx)
            })
            .detach();
        }
        // Fields without a cancel of their own keep Esc behaving the way Root always
        // did: close the panel, or stop the turn.
        for field in [
            &input,
            &key_input,
            &skill_name,
            &skill_text,
            &custom_name,
            &custom_base,
            &custom_model,
            &custom_key,
            &custom_agent,
            &mcp_name,
            &mcp_target,
            &mcp_pairs,
        ] {
            cx.subscribe(field, |this, _, _: &input::Cancelled, cx| this.dismiss(cx))
                .detach();
        }
        for field in [&skill_name, &skill_text] {
            cx.subscribe_in(field, window, |this, _, _: &Submitted, window, cx| {
                this.add_skill(window, cx)
            })
            .detach();
        }
        for field in [
            &custom_name,
            &custom_base,
            &custom_model,
            &custom_key,
            &custom_agent,
        ] {
            cx.subscribe_in(field, window, |this, _, _: &Submitted, window, cx| {
                this.save_custom(window, cx)
            })
            .detach();
        }
        cx.subscribe(&search_input, |this, _, event: &input::Changed, cx| {
            this.run_search(event.0.clone(), cx);
        })
        .detach();
        for field in [
            &input,
            &key_input,
            &rename_input,
            &search_input,
            &skill_name,
            &skill_text,
            &custom_name,
            &custom_base,
            &custom_model,
            &custom_key,
            &custom_agent,
            &mcp_name,
            &mcp_target,
            &mcp_pairs,
        ] {
            cx.subscribe(field, |this, field, event: &input::MenuRequested, cx| {
                this.context_menu = Some(ContextMenu {
                    at: event.0,
                    kind: ContextMenuKind::Input {
                        target: field.clone(),
                    },
                });
                this.row_menu = None;
                this.session_menu = false;
                this.model_menu = false;
                this.effort_menu = false;
                cx.notify();
            })
            .detach();
        }
        window.focus(&input.read(cx).focus_handle_clone(), cx);
        // Coming back to the window ends the blinking of its taskbar button.
        cx.observe_window_activation(window, |this, window, _cx| {
            if window.is_window_active() {
                if let Some(what) = this.unseen.came_back() {
                    attention::flash(window, what);
                }
            }
        })
        .detach();
        // Remember where the window is: after the person stops moving or resizing it.
        cx.observe_window_bounds(window, |this, window, cx| {
            this.bounds_gen += 1;
            let generation = this.bounds_gen;
            let wb = window.window_bounds();
            let saved = {
                let b = wb.get_bounds();
                winstate::Saved {
                    x: b.origin.x.as_f32(),
                    y: b.origin.y.as_f32(),
                    w: b.size.width.as_f32(),
                    h: b.size.height.as_f32(),
                    maximized: matches!(wb, WindowBounds::Maximized(_)),
                }
            };
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(600))
                    .await;
                let current = this
                    .update(cx, |this, _| this.bounds_gen == generation)
                    .unwrap_or(false);
                if current {
                    cx.background_executor()
                        .spawn(async move { winstate::save(&saved) })
                        .await;
                }
            })
            .detach();
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async {
                    let backend = Backend::connect()?;
                    let (projects, pinned) = backend.sidebar()?;
                    Ok::<_, String>((backend, projects, pinned))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok((backend, projects, pinned)) => {
                        this.backend = Some(backend);
                        this.load = Load::Ready(projects);
                        this.pinned = pinned;
                    }
                    Err(message) => this.load = Load::Failed(message),
                }
                cx.notify();
            });
        })
        .detach();
        let chat_focus = cx.focus_handle();
        let weak_self = cx.weak_entity();
        Root {
            load: Load::Loading,
            backend: None,
            selected: None,
            chat: Chat::None,
            busy: false,
            notice: None,
            trust_ask: None,
            fresh: Vec::new(),
            pinned: Vec::new(),
            folded: std::collections::HashSet::new(),
            side_view: SideView::Projects,
            settings: None,
            models: ModelState::Loading,
            model_menu: false,
            menu_dismissed: None,
            effort: backend::EffortInfo::default(),
            effort_menu: false,
            key_input,
            custom_name,
            custom_base,
            custom_model,
            custom_key,
            custom_agent,
            mcp_name,
            mcp_target,
            mcp_pairs,
            input,
            scroll: ScrollHandle::new(),
            stream_gen: 0,
            reconnecting: false,
            renaming: false,
            rename_input,
            confirm_delete: false,
            session_menu: false,
            row_menu: None,
            context_menu: None,
            expanded_tools: std::collections::HashSet::new(),
            attachments: Vec::new(),
            pending_sent: Vec::new(),
            send_gen: 0,
            pictures: std::collections::HashMap::new(),
            pictures_loading: std::collections::HashSet::new(),
            search_input,
            skill_name,
            skill_text,
            confirm_purge: None,
            search: None,
            search_gen: 0,
            bounds_gen: 0,
            unseen: attention::Unseen::default(),
            turn_done: false,
            selection: None,
            selecting: false,
            text_blocks: Rc::new(RefCell::new(Vec::new())),
            chat_focus,
            weak_self,
        }
    }

    /// Runs `work` on a worker thread; on failure shows its message, then refreshes the
    /// sidebar (what the server holds is the truth, whether it worked or not).
    fn change_session(
        &mut self,
        cx: &mut Context<Self>,
        work: impl FnOnce(Backend) -> Result<(), String> + Send + 'static,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { work(backend) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(message) = result {
                    this.notice = Some(message);
                }
                this.refresh_sidebar(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn rename(&mut self, title: String, cx: &mut Context<Self>) {
        self.renaming = false;
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.set_title_everywhere(&id, &title);
        self.change_session(cx, move |b| b.rename(&id, &title));
        cx.notify();
    }

    /// Shows a new title at once, in the list and in any search results.
    fn set_title_everywhere(&mut self, id: &str, title: &str) {
        let clean = title.split_whitespace().collect::<Vec<_>>().join(" ");
        if let Load::Ready(projects) = &mut self.load {
            for session in projects.iter_mut().flat_map(|p| p.sessions.iter_mut()) {
                if session.id == id {
                    session.title = clean.clone();
                }
            }
        }
        if let Some(hits) = &mut self.search {
            for hit in hits.iter_mut().filter(|h| h.session.id == id) {
                hit.session.title = clean.clone();
            }
        }
    }

    fn flag(&mut self, id: String, name: &'static str, on: bool, cx: &mut Context<Self>) {
        self.change_session(cx, move |b| b.flag(&id, name, on));
    }

    fn delete_selected(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.selected.clone() {
            self.delete_session(id, cx);
        }
    }

    /// The first press asks; the second moves the session to the trash.
    fn delete_session(&mut self, id: String, cx: &mut Context<Self>) {
        if !self.confirm_delete {
            self.confirm_delete = true;
            cx.notify();
            return;
        }
        self.confirm_delete = false;
        if self.selected.as_deref() == Some(id.as_str()) {
            self.selected = None;
            self.chat = Chat::None;
            self.busy = false;
            self.selection = None;
            self.selecting = false;
            self.context_menu = None;
            self.stream_gen += 1; // stops following the stream of the removed session
        }
        self.fresh.retain(|f| f.id != id);
        self.change_session(cx, move |b| b.delete(&id));
        cx.notify();
    }

    fn toggle_fold(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.folded.remove(&key) {
            self.folded.insert(key);
        }
        cx.notify();
    }

    fn show_archived(&mut self, project: String, path: Option<String>, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.side_view = SideView::Archived {
            project,
            path: path.clone(),
            rows: None,
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let asked = path.clone();
            let result = cx
                .background_executor()
                .spawn(async move { backend.archived(asked.as_deref()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let SideView::Archived {
                    path: now, rows, ..
                } = &mut this.side_view
                {
                    if *now == path {
                        *rows = Some(result);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn show_trash(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.side_view = SideView::Trash(None);
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.trash() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let SideView::Trash(rows) = &mut this.side_view {
                    *rows = Some(result);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn back_to_projects(&mut self, cx: &mut Context<Self>) {
        self.side_view = SideView::Projects;
        self.refresh_sidebar(cx);
        cx.notify();
    }

    fn unarchive(
        &mut self,
        id: String,
        project: String,
        path: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.flag(&id, "archived", false) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(message) = result {
                    this.notice = Some(message);
                }
                this.show_archived(project, path, cx);
            });
        })
        .detach();
    }

    fn restore_session(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.restore(&id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(message) = result {
                    this.notice = Some(message);
                }
                this.show_trash(cx);
            });
        })
        .detach();
    }

    fn remove_project(&mut self, path: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.remove_project(&path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(message) = result {
                    this.notice = Some(message);
                }
                this.refresh_sidebar(cx);
            });
        })
        .detach();
    }

    fn run_search(&mut self, text: String, cx: &mut Context<Self>) {
        self.search_gen += 1;
        let generation = self.search_gen;
        if text.trim().is_empty() {
            self.search = None;
            cx.notify();
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            // A short wait, so a burst of keys makes one search.
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let current = this
                .update(cx, |this, _| this.search_gen == generation)
                .unwrap_or(false);
            if !current {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move { backend.search(&text) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.search_gen != generation {
                    return;
                }
                match result {
                    Ok(hits) => this.search = Some(hits),
                    Err(message) => this.notice = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn refresh_sidebar(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.sidebar() })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok((mut projects, pinned)) = result {
                    let caught_up = backend::merge_fresh(&mut projects, &this.fresh);
                    this.fresh.retain(|f| !caught_up.contains(&f.id));
                    this.load = Load::Ready(projects);
                    this.pinned = pinned;
                    // A menu whose session left the list closes rather than stay set, unseen.
                    let gone = this
                        .row_menu
                        .as_ref()
                        .is_some_and(|(id, _)| this.find_session(id).is_none());
                    if gone {
                        this.row_menu = None;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn open(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.selected = Some(id.clone());
        self.chat = Chat::Loading;
        self.busy = false;
        self.reconnecting = false;
        self.renaming = false;
        self.confirm_delete = false;
        self.session_menu = false;
        self.row_menu = None;
        self.expanded_tools.clear();
        self.attachments.clear();
        self.pending_sent.clear();
        self.notice = None;
        self.stream_gen += 1;
        self.selection = None;
        self.selecting = false;
        self.context_menu = None;
        let generation = self.stream_gen;
        cx.notify();
        self.load_models(id.clone(), cx);
        {
            let backend = backend.clone();
            let id = id.clone();
            cx.spawn(async move |this, cx| {
                let wanted = id.clone();
                let asked = wanted.clone();
                let result = cx
                    .background_executor()
                    .spawn(async move { backend.history(&asked) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.stream_gen != generation {
                        return;
                    }
                    this.chat = match result {
                        Ok(entries) => Chat::Ready(entries),
                        Err(message) => Chat::Failed(message),
                    };
                    if let Chat::Ready(entries) = &this.chat {
                        let names: Vec<String> = entries
                            .iter()
                            .flat_map(|entry| entry.pictures.iter().cloned())
                            .collect();
                        this.fetch_pictures(&wanted, names, cx);
                    }
                    this.scroll.scroll_to_bottom();
                    cx.notify();
                });
            })
            .detach();
        }
        self.listen(backend, id, generation, cx);
    }

    /// Follows the session's event stream on a worker thread and applies each event here.
    /// When the connection drops it tries again, asking the server for what it missed.
    fn listen(&mut self, backend: Backend, id: String, generation: u64, cx: &mut Context<Self>) {
        enum Msg {
            Event(Event),
            /// The connection is down; trying again.
            Down,
            /// The connection is back.
            Up,
            /// What was missed could not be replayed: read the history again.
            Reload,
            /// The server came back at another address (it ends when idle, and starts
            /// again with a new port and token).
            Moved(Backend),
        }
        let (tx, rx) = mpsc::channel::<Msg>();
        let alive = Arc::new(AtomicBool::new(true));
        let worker_alive = Arc::clone(&alive);
        std::thread::spawn(move || {
            let mut backend = backend;
            let mut last_seq: Option<i64> = None;
            let mut attempt = 0u32;
            let mut was_down = false;
            while worker_alive.load(Ordering::Relaxed) {
                let asked = last_seq;
                let mut first = true;
                let tx_events = tx.clone();
                let result = backend.stream(&id, asked, |seen| {
                    if first {
                        first = false;
                        attempt = 0;
                        if was_down {
                            let _ = tx_events.send(Msg::Up);
                            was_down = false;
                        }
                        if backend::catch_up(asked, seen.resumed.unwrap_or(false))
                            == backend::Catch::Reload
                        {
                            let _ = tx_events.send(Msg::Reload);
                        }
                    }
                    if let Some(seq) = seen.seq {
                        last_seq = Some(seq);
                    }
                    tx_events.send(Msg::Event(seen.event)).is_ok()
                        && worker_alive.load(Ordering::Relaxed)
                });
                if !worker_alive.load(Ordering::Relaxed) || result.is_ok() {
                    return;
                }
                if !was_down {
                    was_down = true;
                    if tx.send(Msg::Down).is_err() {
                        return;
                    }
                }
                std::thread::sleep(backend::backoff(attempt));
                attempt = attempt.saturating_add(1);
                if let Some(moved) = backend.rediscover() {
                    // A new server has none of the old one's sequence numbers.
                    last_seq = None;
                    backend = moved.clone();
                    if tx.send(Msg::Moved(moved)).is_err() {
                        return;
                    }
                }
            }
        });
        cx.spawn(async move |this, cx| {
            // Stops the worker when this task ends, however it ends.
            struct Stop(Arc<AtomicBool>);
            impl Drop for Stop {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::Relaxed);
                }
            }
            let _stop = Stop(alive);
            loop {
                let mut batch = Vec::new();
                while let Ok(msg) = rx.try_recv() {
                    batch.push(msg);
                }
                let disconnected = matches!(rx.try_recv(), Err(mpsc::TryRecvError::Disconnected));
                let current = this
                    .update(cx, |this, cx| {
                        if this.stream_gen != generation {
                            return false;
                        }
                        if batch.is_empty() {
                            return true;
                        }
                        let mut finished = false;
                        let mut reload = false;
                        for msg in batch {
                            match msg {
                                Msg::Event(event) => finished |= this.apply(event),
                                Msg::Down => this.reconnecting = true,
                                Msg::Up => this.reconnecting = false,
                                Msg::Reload => reload = true,
                                Msg::Moved(backend) => {
                                    this.backend = Some(backend);
                                    // The new server's sequence numbers start over, so
                                    // what is on screen may not match it.
                                    reload = true;
                                }
                            }
                        }
                        if reload {
                            this.reload_history(generation, cx);
                        } else {
                            this.scroll.scroll_to_bottom();
                        }
                        cx.notify();
                        if finished {
                            this.turn_done = true;
                            this.refresh_sidebar(cx);
                        }
                        true
                    })
                    .unwrap_or(false);
                if !current || disconnected {
                    return;
                }
                cx.background_executor()
                    .timer(Duration::from_millis(60))
                    .await;
            }
        })
        .detach();
    }

    /// Reads the whole history again, for when events were missed that cannot be replayed.
    /// Someone who had scrolled up keeps looking at what they were reading; someone at the
    /// bottom stays at the bottom.
    fn reload_history(&mut self, generation: u64, cx: &mut Context<Self>) {
        let (Some(backend), Some(id)) = (self.backend.clone(), self.selected.clone()) else {
            return;
        };
        let follow = self.at_bottom();
        let offset = self.scroll.offset();
        cx.spawn(async move |this, cx| {
            let asked = id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { backend.history(&asked) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.stream_gen != generation {
                    return;
                }
                if let Ok(entries) = result {
                    this.pending_sent.retain(|send| send.session != id);
                    this.chat = Chat::Ready(entries);
                    this.selection = None;
                    this.selecting = false;
                    this.context_menu = None;
                    if let Chat::Ready(entries) = &this.chat {
                        let names: Vec<String> = entries
                            .iter()
                            .flat_map(|entry| entry.pictures.iter().cloned())
                            .collect();
                        this.fetch_pictures(&id, names, cx);
                    }
                    if follow {
                        this.scroll.scroll_to_bottom();
                    } else {
                        this.scroll.set_offset(offset);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Whether the conversation is scrolled to (or within a few pixels of) its bottom.
    fn at_bottom(&self) -> bool {
        let offset = self.scroll.offset().y;
        let max = self.scroll.max_offset().y;
        -offset >= max - px(8.0)
    }

    /// Returns true when the turn finished.
    fn apply(&mut self, event: Event) -> bool {
        let Chat::Ready(entries) = &mut self.chat else {
            return matches!(event, Event::Idle { .. });
        };
        let append = |entries: &mut Vec<Entry>, kind: Kind, delta: String| match entries.last_mut()
        {
            Some(last) if last.kind == kind => last.text.push_str(&delta),
            _ => entries.push(Entry::plain(kind, delta)),
        };
        match event {
            Event::Hello { busy } => self.busy = busy,
            Event::User(text) => {
                // A live user event carries no picture names; the ones sent from
                // this window show straight from their local files.
                let found = self.selected.clone().and_then(|session| {
                    let wanted = if text.trim().is_empty() {
                        "(see the image)"
                    } else {
                        text.trim()
                    };
                    self.pending_sent
                        .iter()
                        .position(|send| send.session == session && send.text == wanted)
                });
                let duplicate = entries.last().map(|e| (e.kind, e.text.as_str()))
                    == Some((Kind::User, text.as_str()));
                if !duplicate || found.is_some() {
                    let mut entry = Entry::plain(Kind::User, text.clone());
                    if let (Some(pos), Some(session)) = (found, self.selected.clone()) {
                        let pending = self.pending_sent.remove(pos);
                        for (i, image) in pending.images.into_iter().enumerate() {
                            let name = format!("sent-{}-{i}", pending.id);
                            self.pictures
                                .insert((session.clone(), name.clone()), image.path);
                            entry.pictures.push(name);
                        }
                    }
                    entries.push(entry);
                }
                self.busy = true;
            }
            Event::Text(delta) => append(entries, Kind::Assistant, delta),
            Event::Reasoning(delta) => append(entries, Kind::Thought, delta),
            Event::ToolStart { name, command } => entries.push(Entry::tool_started(name, command)),
            Event::ToolEnd { output, ok, status } => {
                if let Some(last) = entries
                    .iter_mut()
                    .rev()
                    .find(|e| e.tool.as_ref().is_some_and(|t| !t.done))
                {
                    last.tool_ended(&output, ok, status);
                }
            }
            Event::Idle { problem } => {
                self.busy = false;
                if let Some(problem) = problem {
                    self.notice = Some(problem);
                }
                return true;
            }
        }
        false
    }

    fn send(&mut self, text: String, cx: &mut Context<Self>) {
        self.send_as(text, "steer", cx);
    }

    /// Sends the message box's text to run after the current turn, as a turn of its own.
    fn queue_message(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).text();
        if text.trim().is_empty() && self.attachments.is_empty() {
            return;
        }
        self.input
            .update(cx, |input, cx| input.set_text("", window, cx));
        self.send_as(text, "queue", cx);
    }

    fn send_as(&mut self, text: String, mode: &'static str, cx: &mut Context<Self>) {
        let (Some(backend), Some(id)) = (self.backend.clone(), self.selected.clone()) else {
            self.notice = Some("Select a session first".into());
            cx.notify();
            return;
        };
        if text.trim().is_empty() && self.attachments.is_empty() {
            return;
        }
        let images: Vec<OutgoingImage> = self
            .attachments
            .iter()
            .map(|image| OutgoingImage {
                name: image.name.clone(),
                data: image.data.clone(),
            })
            .collect();
        let shown = std::mem::take(&mut self.attachments);
        self.send_gen += 1;
        let send_id = self.send_gen;
        if !shown.is_empty() {
            self.pending_sent.push(PendingSend {
                id: send_id,
                session: id.clone(),
                text: if text.trim().is_empty() {
                    "(see the image)".to_string()
                } else {
                    text.trim().to_string()
                },
                images: shown,
            });
        }
        self.notice = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.send_mode(&id, &text, &images, mode) })
                .await;
            if let Err(message) = result {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(message);
                    // The message was not taken: its pictures go back to the box.
                    if let Some(pos) = this.pending_sent.iter().position(|send| send.id == send_id)
                    {
                        let pending = this.pending_sent.remove(pos);
                        if this.selected.as_deref() == Some(pending.session.as_str()) {
                            let mut restored = pending.images;
                            restored.append(&mut this.attachments);
                            this.attachments = restored;
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Opens the file picker and puts the chosen pictures into the message being written.
    fn attach_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let owner = filedialog::owner_handle(window);
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("freehand-image-picker".into())
            .spawn(move || {
                let _ = sender.send(filedialog::pick_images(owner));
            });
        if let Err(error) = spawned {
            self.notice = Some(format!("Could not open the image picker: {error}"));
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let picked = cx
                .background_executor()
                .spawn(async move { receiver.recv().ok() })
                .await;
            let paths = match picked {
                Some(Ok(Some(paths))) => paths,
                Some(Ok(None)) | None => return,
                Some(Err(error)) => {
                    let _ = this.update(cx, |this, cx| {
                        this.notice = Some(error);
                        cx.notify();
                    });
                    return;
                }
            };
            let loaded = cx
                .background_executor()
                .spawn(async move {
                    let mut loaded = Vec::new();
                    let mut problems = Vec::new();
                    for path in paths {
                        let name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "image".to_string());
                        let extension = path
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .map(|ext| ext.to_ascii_lowercase())
                            .unwrap_or_default();
                        if !matches!(extension.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp") {
                            problems.push(format!("{name} is not a PNG, JPEG, GIF or WebP image."));
                            continue;
                        }
                        match std::fs::read(&path) {
                            Ok(bytes) if bytes.len() > MAX_IMAGE_BYTES => {
                                problems.push(format!("{name} is larger than 4 MB."));
                            }
                            Ok(bytes) => {
                                if !picture_matches(&extension, &bytes) {
                                    problems.push(format!(
                                        "{name} does not look like a {} image.",
                                        extension.to_uppercase()
                                    ));
                                } else {
                                    loaded.push((name, base64_encode(&bytes), path));
                                }
                            }
                            Err(error) => problems.push(format!("{name}: {error}")),
                        }
                    }
                    (loaded, problems)
                })
                .await;
            let (loaded, mut problems) = loaded;
            let _ = this.update(cx, |this, cx| {
                for (name, data, path) in loaded {
                    if this.attachments.len() >= MAX_IMAGES {
                        problems.push(format!("A message can carry at most {MAX_IMAGES} images."));
                        break;
                    }
                    this.attachments.push(Attachment { name, data, path });
                }
                if !problems.is_empty() {
                    this.notice = Some(problems.join("\n"));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Copies a session's stored pictures to local files so the renderer can show them.
    fn fetch_pictures(&mut self, session: &str, names: Vec<String>, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        for name in names {
            if !safe_picture_name(&name) {
                continue;
            }
            let key = (session.to_string(), name.clone());
            if self.pictures.contains_key(&key) || !self.pictures_loading.insert(key.clone()) {
                continue;
            }
            let backend = backend.clone();
            let session = session.to_string();
            cx.spawn(async move |this, cx| {
                let loaded = cx
                    .background_executor()
                    .spawn(async move {
                        let bytes = backend.image(&session, &name)?;
                        let folder = std::env::temp_dir()
                            .join("freehand-desktop-pictures")
                            .join(&session);
                        std::fs::create_dir_all(&folder)
                            .map_err(|error| format!("pictures folder: {error}"))?;
                        let path = folder.join(&name);
                        let partial = folder.join(format!("{name}.part"));
                        std::fs::write(&partial, &bytes)
                            .map_err(|error| format!("picture {name}: {error}"))?;
                        // On Windows rename does not replace an existing file; a picture
                        // fetched in an earlier run may still be there.
                        if path.exists() {
                            std::fs::remove_file(&path)
                                .map_err(|error| format!("picture {name}: {error}"))?;
                        }
                        std::fs::rename(&partial, &path)
                            .map_err(|error| format!("picture {name}: {error}"))?;
                        Ok::<_, String>(path)
                    })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.pictures_loading.remove(&key);
                    if let Ok(path) = loaded {
                        this.pictures.insert(key, path);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// The folder for a new session: the open session's project, else the first one with a path.
    fn current_folder(&self) -> Option<String> {
        let Load::Ready(projects) = &self.load else {
            return None;
        };
        let of_selected = self.selected.as_ref().and_then(|id| {
            projects
                .iter()
                .find(|p| p.sessions.iter().any(|s| &s.id == id))
                .and_then(|p| p.path.clone())
        });
        of_selected.or_else(|| projects.iter().find_map(|p| p.path.clone()))
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.is_some() {
            self.context_menu = None;
            cx.notify();
        } else if self.settings.is_some() {
            self.settings = None;
            cx.notify();
        } else if self.row_menu.is_some()
            || self.session_menu
            || self.model_menu
            || self.effort_menu
            || self.renaming
        {
            self.row_menu = None;
            self.session_menu = false;
            self.model_menu = false;
            self.effort_menu = false;
            self.renaming = false;
            self.confirm_delete = false;
            cx.notify();
        } else {
            self.interrupt(cx);
        }
    }

    fn interrupt(&mut self, cx: &mut Context<Self>) {
        let (Some(backend), Some(id)) = (self.backend.clone(), self.selected.clone()) else {
            return;
        };
        if !self.busy {
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.interrupt(&id) })
                .await;
            if let Err(message) = result {
                let _ = this.update(cx, |this, cx| {
                    this.notice = Some(message);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn new_session(&mut self, folder: String, trust_first: bool, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.notice = None;
        self.trust_ask = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let ask = folder.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    if trust_first {
                        backend.trust(&ask).map_err(backend::Refusal::Other)?;
                    }
                    backend.create_session(&ask)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(id) => {
                        this.fresh.push(backend::Fresh {
                            id: id.clone(),
                            folder: folder.clone(),
                        });
                        this.refresh_sidebar(cx);
                        this.open(id, cx);
                    }
                    Err(backend::Refusal::NeedsTrust) => this.trust_ask = Some(folder),
                    Err(backend::Refusal::Other(message)) => this.notice = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn load_models(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.models = ModelState::Loading;
        self.model_menu = false;
        self.effort_menu = false;
        let effort_backend = backend.clone();
        let effort_id = id.clone();
        cx.spawn(async move |this, cx| {
            let asked = effort_id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { effort_backend.effort(&asked) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.selected.as_deref() == Some(effort_id.as_str()) {
                    this.effort = result.unwrap_or_default();
                    cx.notify();
                }
            });
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let asked = id.clone();
            let result = cx
                .background_executor()
                .spawn(async move { backend.session_models(&asked) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.selected.as_deref() != Some(id.as_str()) {
                    return;
                }
                this.models = match result {
                    Ok(list) => ModelState::Ready(list),
                    Err(message) => ModelState::Failed(message),
                };
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_effort(&mut self, effort: String, cx: &mut Context<Self>) {
        let (Some(backend), Some(id)) = (self.backend.clone(), self.selected.clone()) else {
            return;
        };
        self.effort_menu = false;
        self.effort.current = effort.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let id = id.clone();
                    async move { backend.set_effort(&id, &effort) }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(message) = result {
                    this.notice = Some(message);
                    this.load_models(id, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_model(&mut self, model: String, cx: &mut Context<Self>) {
        let (Some(backend), Some(id)) = (self.backend.clone(), self.selected.clone()) else {
            return;
        };
        self.model_menu = false;
        if let ModelState::Ready(list) = &mut self.models {
            list.current = model.clone();
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn({
                    let id = id.clone();
                    async move { backend.set_model(&id, &model) }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(message) = result {
                    this.notice = Some(message);
                    this.load_models(id, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn use_connection(&mut self, id: String, name: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.activate_connection(&id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(settings) = this.settings.as_mut() {
                    settings.message = Some(match result {
                        Ok(()) => format!("Now using \"{name}\". New sessions use it."),
                        Err(message) => message,
                    });
                }
                this.reload_credentials(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn open_settings(&mut self, cx: &mut Context<Self>) {
        self.settings = Some(Settings {
            copilot: None,
            prefs_tab: false,
            prefs: backend::Prefs::default(),
            mcp_form: false,
            connections: Vec::new(),
            custom: false,
            anthropic: false,
            credentials: Vec::new(),
            key_for: None,
            skill_form: false,
            confirm_conn: None,
            editing_conn: None,
            clear_key: false,
            confirm_skill: None,
            message: None,
        });
        self.reload_credentials(cx);
        cx.notify();
    }

    fn reload_credentials(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let (rows, fresh) = match backend.credentials() {
                        Ok(rows) => (rows, None),
                        Err(first) => match backend.rediscover() {
                            Some(fresh) => (fresh.credentials()?, Some(fresh)),
                            None => return Err(first),
                        },
                    };
                    let conns = fresh
                        .as_ref()
                        .unwrap_or(&backend)
                        .connections()
                        .unwrap_or_default();
                    let prefs = fresh
                        .as_ref()
                        .unwrap_or(&backend)
                        .prefs()
                        .unwrap_or_default();
                    Ok::<_, String>((rows, conns, prefs, fresh))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Ok((_, _, _, Some(fresh))) = &result {
                    this.backend = Some(fresh.clone());
                }
                let result = result.map(|(rows, conns, prefs, _)| (rows, conns, prefs));
                if let Some(settings) = this.settings.as_mut() {
                    match result {
                        Ok((rows, conns, prefs)) => {
                            settings.credentials = rows;
                            settings.connections = conns;
                            settings.prefs = prefs;
                        }
                        Err(message) => settings.message = Some(message),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn set_pref(&mut self, key: &'static str, value: serde_json::Value, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        // Show it at once; the reload below puts the truth back if it was refused.
        if let Some(settings) = self.settings.as_mut() {
            settings.prefs.values.insert(key.to_string(), value.clone());
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.set_pref(key, value) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let (Err(message), Some(settings)) = (result, this.settings.as_mut()) {
                    settings.message = Some(message);
                }
                this.reload_credentials(cx);
            });
        })
        .detach();
    }

    fn add_mcp(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let name = self.mcp_name.read(cx).text();
        let target = self.mcp_target.read(cx).text();
        let pairs = self.mcp_pairs.read(cx).text();
        if name.is_empty() || target.is_empty() {
            if let Some(settings) = self.settings.as_mut() {
                settings.message =
                    Some("Give the server a name and its command or address.".into());
            }
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.add_mcp(&name, &target, &pairs) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let saved = result.is_ok();
                if let Some(settings) = this.settings.as_mut() {
                    settings.message = Some(match result {
                        Ok(()) => "MCP server saved. New sessions load it.".to_string(),
                        Err(message) => message,
                    });
                    if saved {
                        settings.mcp_form = false;
                    }
                }
                this.reload_credentials(cx);
            });
        })
        .detach();
    }

    fn remove_mcp(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.remove_mcp(&name) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let (Err(message), Some(settings)) = (result, this.settings.as_mut()) {
                    settings.message = Some(message);
                }
                this.reload_credentials(cx);
            });
        })
        .detach();
    }

    fn save_key(&mut self, key: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(service) = self.settings.as_mut().and_then(|s| s.key_for.take()) else {
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.save_key(&service, &key) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(settings) = this.settings.as_mut() {
                    settings.message = Some(match result {
                        Ok(()) => "Key saved.".to_string(),
                        Err(message) => message,
                    });
                }
                this.reload_credentials(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn save_custom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        let name = self.custom_name.read(cx).text();
        let base = self.custom_base.read(cx).text();
        let model = self.custom_model.read(cx).text();
        let key = self.custom_key.read(cx).text();
        let user_agent = self.custom_agent.read(cx).text().trim().to_string();
        let editing_saved = settings.editing_conn.is_some();
        // A saved connection whose address was left empty keeps the service's own one.
        if name.is_empty() || model.is_empty() || (base.is_empty() && !editing_saved) {
            settings.message = Some(
                if editing_saved {
                    "Fill in the name and model ID."
                } else {
                    "Fill in the name, address and model ID."
                }
                .into(),
            );
            cx.notify();
            return;
        }
        let provider = if settings.anthropic {
            "anthropic"
        } else {
            "openai-chat"
        };
        // An edit starts from the saved connection, so what the form leaves out is kept.
        let editing = settings
            .editing_conn
            .as_ref()
            .and_then(|id| settings.connections.iter().find(|c| &c.id == id))
            .cloned()
            .map(|mut conn| {
                conn.config.insert(
                    "provider".into(),
                    serde_json::Value::String(provider.into()),
                );
                conn
            });
        if settings.editing_conn.is_some() && editing.is_none() {
            settings.message = Some("That connection is gone; reopen Settings.".into());
            cx.notify();
            return;
        }
        settings.message = Some("Saving...".into());
        cx.notify();
        let saved_text = match &editing {
            Some(conn) if !conn.active => "Saved.",
            _ => "Saved. New sessions use this model.",
        };
        let clear_key = settings.clear_key && key.is_empty();
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    match &editing {
                        Some(conn) => backend.update_connection(
                            conn,
                            &name,
                            &base,
                            &model,
                            &key,
                            &user_agent,
                            clear_key,
                        ),
                        None => backend.save_connection(
                            &name,
                            provider,
                            &base,
                            &model,
                            &key,
                            &user_agent,
                        ),
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let saved = result.is_ok();
                if let Some(settings) = this.settings.as_mut() {
                    settings.message = Some(match result {
                        Ok(()) => saved_text.to_string(),
                        Err(message) => message,
                    });
                    if saved {
                        settings.custom = false;
                        settings.editing_conn = None;
                        settings.clear_key = false;
                    }
                }
                if saved {
                    this.reload_credentials(cx);
                    for field in [
                        &this.custom_name,
                        &this.custom_base,
                        &this.custom_model,
                        &this.custom_key,
                        &this.custom_agent,
                    ] {
                        field.update(cx, |f, cx| f.set_text("", window, cx));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn delete_connection(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        if settings.confirm_conn.as_deref() != Some(id.as_str()) {
            settings.confirm_conn = Some(id);
            cx.notify();
            return;
        }
        settings.confirm_conn = None;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.delete_connection(&id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let (Err(message), Some(settings)) = (result, this.settings.as_mut()) {
                    settings.message = Some(message);
                }
                this.reload_credentials(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the model service form on a saved connection, its fields filled in.
    fn edit_connection(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conn) = self
            .settings
            .as_ref()
            .and_then(|s| s.connections.iter().find(|c| c.id == id).cloned())
            .filter(backend::Conn::editable)
        else {
            return;
        };
        if let Some(settings) = self.settings.as_mut() {
            settings.custom = true;
            settings.editing_conn = Some(id);
            settings.anthropic = conn.provider == "anthropic";
            settings.confirm_conn = None;
            settings.clear_key = false;
        }
        self.custom_name
            .update(cx, |f, cx| f.set_text(&conn.name, window, cx));
        self.custom_base
            .update(cx, |f, cx| f.set_text(&conn.base, window, cx));
        self.custom_model
            .update(cx, |f, cx| f.set_text(&conn.model, window, cx));
        self.custom_agent
            .update(cx, |f, cx| f.set_text(&conn.user_agent, window, cx));
        self.custom_key.update(cx, |f, cx| {
            f.set_text("", window, cx);
            f.set_placeholder("API key (leave empty to keep the saved one)", cx);
        });
        let handle = self.custom_name.read(cx).focus_handle_clone();
        window.focus(&handle, cx);
        cx.notify();
    }

    fn add_skill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let name = self.skill_name.read(cx).text();
        let text = self.skill_text.read(cx).text();
        if name.is_empty() || text.is_empty() {
            if let Some(settings) = self.settings.as_mut() {
                settings.message = Some("Give the skill a name and its text.".into());
            }
            cx.notify();
            return;
        }
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.save_skill(&name, &text) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let saved = result.is_ok();
                if let Some(settings) = this.settings.as_mut() {
                    settings.message = Some(match result {
                        Ok(()) => "Skill saved.".to_string(),
                        Err(message) => message,
                    });
                    if saved {
                        settings.skill_form = false;
                    }
                }
                if saved {
                    this.reload_credentials(cx);
                    this.skill_name
                        .update(cx, |f, cx| f.set_text("", window, cx));
                    this.skill_text
                        .update(cx, |f, cx| f.set_text("", window, cx));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_skill(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(settings) = self.settings.as_mut() else {
            return;
        };
        if settings.confirm_skill.as_deref() != Some(name.as_str()) {
            settings.confirm_skill = Some(name);
            cx.notify();
            return;
        }
        settings.confirm_skill = None;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.remove_skill(&name) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let (Err(message), Some(settings)) = (result, this.settings.as_mut()) {
                    settings.message = Some(message);
                }
                this.reload_credentials(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn purge_session(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if self.confirm_purge.as_deref() != Some(id.as_str()) {
            self.confirm_purge = Some(id);
            cx.notify();
            return;
        }
        self.confirm_purge = None;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.purge(&id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Err(message) = result {
                    this.notice = Some(message);
                }
                this.show_trash(cx);
            });
        })
        .detach();
    }

    fn sign_out(&mut self, service: String, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.sign_out(&service) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let (Err(message), Some(settings)) = (result, this.settings.as_mut()) {
                    settings.message = Some(message);
                }
                this.reload_credentials(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn sign_in_chatgpt(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if let Some(settings) = self.settings.as_mut() {
            settings.message = Some("Opening the sign-in page in your browser...".into());
        }
        cx.notify();
        cx.spawn(async move |this, cx| {
            let poll = backend.clone();
            let started = cx
                .background_executor()
                .spawn(async move { backend.start_chatgpt_signin() })
                .await;
            let url = match started {
                Ok(url) => url,
                Err(message) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(settings) = this.settings.as_mut() {
                            settings.message = Some(message);
                        }
                        cx.notify();
                    });
                    return;
                }
            };
            cx.update(|cx| cx.open_url(&url));
            // The sign-in finishes in the server: look for the account for a few minutes.
            for _ in 0..100 {
                cx.background_executor()
                    .timer(Duration::from_secs(3))
                    .await;
                let poll = poll.clone();
                let rows = cx
                    .background_executor()
                    .spawn(async move { poll.credentials() })
                    .await;
                let done = matches!(&rows, Ok(rows) if rows.iter().any(|c| c.id == "chatgpt" && c.present));
                let alive = this
                    .update(cx, |this, cx| {
                        let Some(settings) = this.settings.as_mut() else {
                            return false;
                        };
                        if let Ok(rows) = rows {
                            settings.credentials = rows;
                        }
                        if done {
                            settings.message = Some("Signed in to ChatGPT.".into());
                        }
                        cx.notify();
                        !done
                    })
                    .unwrap_or(false);
                if !alive {
                    return;
                }
            }
        })
        .detach();
    }

    /// First asks the server where the Copilot sign-in would be kept (nothing starts yet);
    /// the person agrees in the panel, then `copilot_go` starts it.
    fn copilot_ask(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { backend.start_copilot_signin(false) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(settings) = this.settings.as_mut() {
                    match result {
                        Ok(step) => settings.copilot = Some(step),
                        Err(message) => settings.message = Some(message),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Agreed: the server issues a device code; the page opens, and the window waits for the
    /// person to type the code there.
    fn copilot_go(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let poll = backend.clone();
            let started = cx
                .background_executor()
                .spawn(async move { backend.start_copilot_signin(true) })
                .await;
            let mut step = match started {
                Ok(step) => step,
                Err(message) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(settings) = this.settings.as_mut() {
                            settings.copilot = None;
                            settings.message = Some(message);
                        }
                        cx.notify();
                    });
                    return;
                }
            };
            let mut opened = false;
            // The code can take a moment to arrive, then the person has a few minutes.
            for _ in 0..200 {
                if let (Some(url), false) = (step.url.clone(), opened) {
                    opened = true;
                    cx.update(|cx| cx.open_url(&url));
                }
                let finished = step.done || step.error.is_some();
                let shown = step.clone();
                let alive = this
                    .update(cx, |this, cx| {
                        let Some(settings) = this.settings.as_mut() else {
                            return false;
                        };
                        if shown.done {
                            settings.copilot = None;
                            settings.message = Some("Signed in to GitHub Copilot.".into());
                        } else if let Some(error) = &shown.error {
                            settings.copilot = None;
                            settings.message = Some(error.clone());
                        } else {
                            settings.copilot = Some(shown);
                        }
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if finished || !alive {
                    let _ = this.update(cx, |this, cx| this.reload_credentials(cx));
                    return;
                }
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let poll = poll.clone();
                if let Ok(next) = cx
                    .background_executor()
                    .spawn(async move { poll.copilot_progress() })
                    .await
                {
                    step = next;
                }
            }
        })
        .detach();
    }

    fn add_project(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Add project folder".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let folder = folder.to_string_lossy().into_owned();
            let asked = folder.clone();
            let result = cx
                .background_executor()
                .spawn(async move { backend.add_project(&asked) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.refresh_sidebar(cx),
                    Err(message) => this.notice = Some(message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn prefs_view(
        &self,
        page: gpui::Stateful<gpui::Div>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let Some(settings) = &self.settings else {
            return page;
        };
        let mut page = page;
        let prefs = &settings.prefs;
        let current = |key: &str| {
            prefs
                .values
                .get(key)
                .cloned()
                .unwrap_or(serde_json::Value::Null)
        };
        // One row per knob: a label and a button per choice, the current one lit.
        let choice_row = |label: &'static str,
                          key: &'static str,
                          choices: Vec<(&'static str, serde_json::Value)>,
                          cx: &mut Context<Self>| {
            let now = current(key);
            let mut buttons = div().flex().flex_wrap().gap_1();
            for (index, (name, value)) in choices.into_iter().enumerate() {
                let lit = value == now;
                let set = value.clone();
                buttons = buttons.child(
                    button_text((key, index), name.to_string())
                        .bg(if lit { rgb(0x0e639c) } else { rgb(0x37373d) })
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.set_pref(key, set.clone(), cx)),
                        ),
                );
            }
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .p_3()
                .rounded_md()
                .bg(rgb(0x252526))
                .child(div().text_sm().child(label))
                .child(buttons)
        };
        use serde_json::json;
        let on_off = |default_on: bool| {
            vec![
                (
                    if default_on {
                        "Default (on)"
                    } else {
                        "Default (off)"
                    },
                    serde_json::Value::Null,
                ),
                ("On", json!(true)),
                ("Off", json!(false)),
            ]
        };
        page = page
            .child(choice_row(
                "Show thinking",
                "show_thinking",
                vec![
                    ("Default", serde_json::Value::Null),
                    ("Titles", json!("titles")),
                    ("Full", json!("full")),
                    ("Off", json!("off")),
                ],
                cx,
            ))
            .child(choice_row(
                "Notify when a turn ends",
                "notify",
                vec![
                    ("Default", serde_json::Value::Null),
                    ("Bell", json!("bell")),
                    ("System", json!("system")),
                    ("Off", json!("off")),
                ],
                cx,
            ))
            .child(choice_row(
                "Progress updates",
                "progress_updates",
                on_off(true),
                cx,
            ))
            .child(choice_row(
                "Suggest a next question",
                "next_question",
                on_off(false),
                cx,
            ))
            .child(choice_row(
                "Subagents",
                "subagents_enabled",
                on_off(true),
                cx,
            ))
            .child(choice_row(
                "Subagent max total",
                "subagent_max_total",
                vec![
                    ("Default", serde_json::Value::Null),
                    ("2", json!(2)),
                    ("4", json!(4)),
                    ("8", json!(8)),
                    ("16", json!(16)),
                ],
                cx,
            ))
            .child(choice_row(
                "Subagent max concurrent",
                "subagent_max_concurrent",
                vec![
                    ("Default", serde_json::Value::Null),
                    ("2", json!(2)),
                    ("4", json!(4)),
                    ("8", json!(8)),
                ],
                cx,
            ))
            .child(choice_row(
                "Context compaction",
                "compaction",
                vec![
                    ("Default (off)", serde_json::Value::Null),
                    ("128k", json!({"enabled": true, "threshold_tokens": 128000})),
                    ("256k", json!({"enabled": true, "threshold_tokens": 256000})),
                    ("Model window", json!({"enabled": true})),
                ],
                cx,
            ));
        let sub_now = current("subagent_model");
        let mut sub_buttons = div().flex().flex_wrap().gap_1();
        let default_lit = !sub_now.as_str().is_some_and(|m| !m.is_empty());
        sub_buttons = sub_buttons.child(
            button_text(("subagent_model", 0usize), "Default".to_string())
                .bg(if default_lit {
                    rgb(0x0e639c)
                } else {
                    rgb(0x37373d)
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    this.set_pref("subagent_model", serde_json::Value::Null, cx)
                })),
        );
        for (index, model) in prefs.subagent_models.iter().enumerate() {
            let lit = sub_now.as_str() == Some(model.as_str());
            let set = json!(model);
            sub_buttons = sub_buttons.child(
                button_text(("subagent_model", index + 1), short_model(model))
                    .bg(if lit { rgb(0x0e639c) } else { rgb(0x37373d) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.set_pref("subagent_model", set.clone(), cx)
                    })),
            );
        }
        page = page.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .p_3()
                .rounded_md()
                .bg(rgb(0x252526))
                .child(div().text_sm().child("Subagent model"))
                .child(sub_buttons),
        );
        page = page.child(
            div()
                .mt_2()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_sm()
                        .text_color(rgb(0x9d9d9d))
                        .child("MCP servers"),
                )
                .child(
                    button(
                        "mcp-open",
                        if settings.mcp_form {
                            "Close form"
                        } else {
                            "Add MCP server"
                        },
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(s) = this.settings.as_mut() {
                            s.mcp_form = !s.mcp_form;
                        }
                        let handle = this.mcp_name.read(cx).focus_handle_clone();
                        window.focus(&handle, cx);
                        cx.notify();
                    })),
                ),
        );
        if settings.mcp_form {
            let field = |input: &Entity<TextInput>| {
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(rgb(0x1e1e1e))
                    .child(input.clone())
            };
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x252526))
                    .child(field(&self.mcp_name))
                    .child(field(&self.mcp_target))
                    .child(field(&self.mcp_pairs))
                    .child(
                        button("mcp-save", "Save")
                            .on_click(cx.listener(|this, _, _, cx| this.add_mcp(cx))),
                    ),
            );
        }
        if prefs.mcp.is_empty() && !settings.mcp_form {
            page = page.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x6e6e6e))
                    .child("None configured."),
            );
        }
        for (index, (name, target)) in prefs.mcp.iter().enumerate() {
            let gone = name.clone();
            page = page.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x252526))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(div().child(name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x7a7a7a))
                                    .child(target.clone()),
                            ),
                    )
                    .child(button(("mcp-del", index), "Remove").on_click(
                        cx.listener(move |this, _, _, cx| this.remove_mcp(gone.clone(), cx)),
                    )),
            );
        }
        page = page.child(
            div()
                .mt_2()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_sm().text_color(rgb(0x9d9d9d)).child(format!(
                    "Skills ({}) - folders with a SKILL.md under ~/.freehand/skills",
                    prefs.skills.len()
                )))
                .child(
                    button(
                        "skill-open",
                        if settings.skill_form {
                            "Close form"
                        } else {
                            "Add skill"
                        },
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        if let Some(s) = this.settings.as_mut() {
                            s.skill_form = !s.skill_form;
                        }
                        let handle = this.skill_name.read(cx).focus_handle_clone();
                        window.focus(&handle, cx);
                        cx.notify();
                    })),
                ),
        );
        if settings.skill_form {
            let field = |input: &Entity<TextInput>| {
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(rgb(0x1e1e1e))
                    .child(input.clone())
            };
            page =
                page.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .rounded_md()
                        .bg(rgb(0x252526))
                        .child(field(&self.skill_name))
                        .child(field(&self.skill_text))
                        .child(button("skill-save", "Save").on_click(
                            cx.listener(|this, _, window, cx| this.add_skill(window, cx)),
                        )),
                );
        }
        for (index, skill) in prefs.skills.iter().enumerate() {
            let (name, description) = (&skill.name, &skill.description);
            let gone = name.clone();
            let sure = settings.confirm_skill.as_deref() == Some(name.as_str());
            let remove = skill.removable.then(|| {
                button(
                    ("skill-del", index),
                    if sure {
                        "Click again to remove"
                    } else {
                        "Remove"
                    },
                )
                .bg(if sure { rgb(0x8a2f2f) } else { rgb(0x37373d) })
                .on_click(cx.listener(move |this, _, _, cx| this.remove_skill(gone.clone(), cx)))
            });
            page = page.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x252526))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(div().child(name.clone()))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(rgb(0x7a7a7a))
                                    .child(description.clone()),
                            ),
                    )
                    .children(remove),
            );
        }
        page.child(
            div()
                .mt_2()
                .text_xs()
                .text_color(rgb(0x6e6e6e))
                .child(format!(
                    "freehand {} - {}",
                    prefs.version, prefs.config_path
                )),
        )
    }

    fn settings_view(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut page = div()
            .id("settings-page")
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_3()
            .p_6()
            .overflow_y_scroll();
        let Some(settings) = &self.settings else {
            return page;
        };
        page = page
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(20.0)).child(if settings.prefs_tab {
                        "Preferences"
                    } else {
                        "Accounts"
                    }))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                button(
                                    "tab-switch",
                                    if settings.prefs_tab {
                                        "Go to Accounts"
                                    } else {
                                        "Go to Preferences"
                                    },
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if let Some(s) = this.settings.as_mut() {
                                            s.prefs_tab = !s.prefs_tab;
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(button("settings-close", "Close").on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.settings = None;
                                    cx.notify();
                                },
                            ))),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(rgb(0x9d9d9d))
                    .child("Sign in once; the terminal and this window share it."),
            );
        if let Some(message) = &settings.message {
            page = page.child(
                div()
                    .text_sm()
                    .text_color(rgb(0xe5c07b))
                    .child(message.clone()),
            );
        }
        if settings.prefs_tab {
            return self.prefs_view(page, cx);
        }
        if settings.custom {
            // Only a key-signed OpenAI-compatible service can drop its key here.
            let can_clear_key = settings.editing_conn.as_ref().is_some_and(|id| {
                settings.connections.iter().any(|c| {
                    &c.id == id
                        && c.provider == "openai-chat"
                        && c.config.get("auth").and_then(|v| v.as_str()) == Some("api_key")
                })
            });
            let clear_key_button = can_clear_key.then(|| {
                button(
                    "custom-clear-key",
                    if settings.clear_key {
                        "Saved key will be removed (click to undo)"
                    } else {
                        "Remove saved key"
                    },
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(s) = this.settings.as_mut() {
                        s.clear_key = !s.clear_key;
                    }
                    cx.notify();
                }))
            });
            let field = |input: &Entity<TextInput>| {
                div()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .bg(rgb(0x1e1e1e))
                    .child(input.clone())
            };
            let anthropic = settings.anthropic;
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x252526))
                    .child(div().text_sm().child(if settings.editing_conn.is_some() {
                        "Edit model service"
                    } else {
                        "Custom model service"
                    }))
                    .child(field(&self.custom_name))
                    .child(field(&self.custom_base))
                    .child(field(&self.custom_model))
                    .child(field(&self.custom_key))
                    .child(field(&self.custom_agent))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                button(
                                    "custom-proto",
                                    if anthropic {
                                        "Protocol: Anthropic Messages"
                                    } else {
                                        "Protocol: OpenAI compatible"
                                    },
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if let Some(s) = this.settings.as_mut() {
                                            s.anthropic = !s.anthropic;
                                        }
                                        cx.notify();
                                    },
                                )),
                            )
                            .children(clear_key_button)
                            .child(button("custom-save", "Save").on_click(
                                cx.listener(|this, _, window, cx| this.save_custom(window, cx)),
                            ))
                            .child(button("custom-cancel", "Cancel").on_click(cx.listener(
                                |this, _, _, cx| {
                                    if let Some(s) = this.settings.as_mut() {
                                        s.custom = false;
                                        s.editing_conn = None;
                                        s.clear_key = false;
                                    }
                                    cx.notify();
                                },
                            ))),
                    ),
            );
        } else {
            page = page.child(button("custom-open", "Add custom model service").on_click(
                cx.listener(|this, _, window, cx| {
                    if let Some(s) = this.settings.as_mut() {
                        s.custom = true;
                        s.editing_conn = None;
                        s.clear_key = false;
                    }
                    for field in [
                        &this.custom_name,
                        &this.custom_base,
                        &this.custom_model,
                        &this.custom_key,
                        &this.custom_agent,
                    ] {
                        field.update(cx, |f, cx| f.set_text("", window, cx));
                    }
                    this.custom_key.update(cx, |f, cx| {
                        f.set_placeholder("API key (leave empty if none)", cx)
                    });
                    let handle = this.custom_name.read(cx).focus_handle_clone();
                    window.focus(&handle, cx);
                    cx.notify();
                }),
            ));
        }
        if let Some(step) = settings.copilot.clone() {
            let mut panel = div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_md()
                .bg(rgb(0x252526))
                .child(div().text_sm().child("GitHub Copilot sign-in"));
            if let Some(path) = step.consent.clone() {
                panel = panel
                    .child(div().text_xs().text_color(rgb(0x9d9d9d)).child(format!(
                        "The sign-in is kept in a file at {path}, because the system keychain is not used. Continue?"
                    )))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(button("copilot-agree", "Agree and sign in").on_click(
                                cx.listener(|this, _, _, cx| this.copilot_go(cx)),
                            ))
                            .child(button("copilot-cancel", "Cancel").on_click(cx.listener(
                                |this, _, _, cx| {
                                    if let Some(s) = this.settings.as_mut() {
                                        s.copilot = None;
                                    }
                                    cx.notify();
                                },
                            ))),
                    );
            } else if let Some(code) = step.code.clone() {
                let copied = code.clone();
                panel = panel
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x9d9d9d))
                            .child("GitHub opened in your browser. Type this code there:"),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .font_family("Consolas")
                                    .text_size(px(22.0))
                                    .child(code),
                            )
                            .child(button("copilot-copy", "Copy code").on_click(
                                move |_, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        copied.clone(),
                                    ));
                                },
                            )),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x7a7a7a))
                            .child("Waiting for you to confirm on GitHub..."),
                    );
            } else {
                panel = panel.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x9d9d9d))
                        .child("Asking GitHub for a code..."),
                );
            }
            page = page.child(panel);
        }
        if settings.credentials.is_empty() {
            page = page.child(div().text_color(rgb(0x6e6e6e)).child("Loading..."));
        }
        if !settings.connections.is_empty() {
            page = page.child(
                div()
                    .mt_2()
                    .text_sm()
                    .text_color(rgb(0x9d9d9d))
                    .child("Saved model services"),
            );
        }
        for (index, conn) in settings.connections.iter().enumerate() {
            let (use_id, use_name) = (conn.id.clone(), conn.name.clone());
            let detail = [conn.model.as_str(), conn.base.as_str()]
                .iter()
                .filter(|s| !s.is_empty())
                .copied()
                .collect::<Vec<_>>()
                .join(" - ");
            let row = div()
                .flex()
                .items_center()
                .justify_between()
                .p_3()
                .rounded_md()
                .bg(rgb(0x252526))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(div().child(if conn.active {
                            format!("{} (in use)", conn.name)
                        } else {
                            conn.name.clone()
                        }))
                        .child(div().text_xs().text_color(rgb(0x7a7a7a)).child(detail)),
                );
            let edit_id = conn.id.clone();
            let del_id = conn.id.clone();
            let sure = settings.confirm_conn.as_deref() == Some(conn.id.as_str());
            let mut actions = div().flex().flex_wrap().gap_2();
            if !conn.active {
                actions = actions
                    .child(button(("use-conn", index), "Use").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.use_connection(use_id.clone(), use_name.clone(), cx)
                        },
                    )))
                    .child(
                        button(
                            ("del-conn", index),
                            if sure { "Click again" } else { "Delete" },
                        )
                        .bg(if sure { rgb(0x8a2f2f) } else { rgb(0x37373d) })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.delete_connection(del_id.clone(), cx)
                        })),
                    );
            }
            if conn.editable() {
                actions = actions.child(button(("edit-conn", index), "Edit").on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.edit_connection(edit_id.clone(), window, cx)
                    }),
                ));
            }
            page = page.child(row.child(actions));
        }
        for (index, credential) in settings.credentials.iter().enumerate() {
            let id = credential.id.clone();
            let row = div()
                .flex()
                .items_center()
                .justify_between()
                .p_3()
                .rounded_md()
                .bg(rgb(0x252526))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .child(div().child(credential.label.clone()))
                        .child(
                            div()
                                .text_xs()
                                .text_color(if credential.present {
                                    rgb(0x6cc070)
                                } else {
                                    rgb(0x7a7a7a)
                                })
                                .child(if credential.present {
                                    if credential.detail.is_empty() {
                                        "Signed in".to_string()
                                    } else {
                                        format!("Signed in - {}", credential.detail)
                                    }
                                } else {
                                    "Not signed in".to_string()
                                }),
                        ),
                );
            let mut actions = div().flex().gap_2();
            if credential.present {
                let out = id.clone();
                actions =
                    actions.child(button(("out", index), "Sign out").on_click(
                        cx.listener(move |this, _, _, cx| this.sign_out(out.clone(), cx)),
                    ));
            } else if id == "chatgpt" {
                actions = actions.child(
                    button(("in", index), "Sign in")
                        .on_click(cx.listener(|this, _, _, cx| this.sign_in_chatgpt(cx))),
                );
            } else if id == "copilot" {
                actions = actions.child(
                    button(("in", index), "Sign in")
                        .on_click(cx.listener(|this, _, _, cx| this.copilot_ask(cx))),
                );
            } else {
                let key_for = id.clone();
                actions = actions.child(button(("key", index), "Add key").on_click(cx.listener(
                    move |this, _, window, cx| {
                        if let Some(settings) = this.settings.as_mut() {
                            settings.key_for = Some(key_for.clone());
                        }
                        let handle = this.key_input.read(cx).focus_handle_clone();
                        window.focus(&handle, cx);
                        cx.notify();
                    },
                )));
            }
            page = page.child(row.child(actions));
        }
        if let Some(service) = &settings.key_for {
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_3()
                    .rounded_md()
                    .bg(rgb(0x252526))
                    .child(div().text_sm().child(format!("API key for {service}")))
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(rgb(0x1e1e1e))
                            .child(self.key_input.clone()),
                    ),
            );
        }
        page
    }

    fn session_row(
        &self,
        session: &backend::Session,
        subtitle: Option<String>,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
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
        let menu_id = session.id.clone();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let when = backend::ago(session.updated, now);
        let mut row = div()
            .id(SharedString::from(format!("row-{}", session.id)))
            .flex()
            .flex_col()
            .pl_3()
            .pr_2()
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
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    // A row whose session is not known gets no menu, so nothing stale is left
                    // for Esc to swallow.
                    if this.find_session(&menu_id).is_none() {
                        return;
                    }
                    this.context_menu = None;
                    this.row_menu = Some((menu_id.clone(), event.position));
                    this.confirm_delete = false;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(format!("{mark}{title}")),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(0x6e6e6e))
                            .child(when),
                    ),
            );
        if !session.branch.is_empty() {
            row = row.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x6e6e6e))
                    .child(format!("branch {}", session.branch)),
            );
        }
        if let Some(subtitle) = subtitle.filter(|s| !s.is_empty()) {
            row = row.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x6e6e6e))
                    .max_h(px(32.0))
                    .overflow_hidden()
                    .child(subtitle),
            );
        }
        row
    }

    fn sidebar(&self, cx: &mut Context<Self>) -> gpui::Div {
        let mut list = div()
            .id("sidebar-list")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap_1()
            .p_3()
            .overflow_y_scroll();
        if let Some(hits) = &self.search {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x7a7a7a))
                    .child(format!("{} found", hits.len())),
            );
            for hit in hits {
                let subtitle = if hit.line.is_empty() {
                    hit.project.clone()
                } else {
                    format!("{} - {}", hit.project, hit.line)
                };
                list = list.child(self.session_row(&hit.session, Some(subtitle), cx));
            }
            return self.sidebar_frame(list, cx);
        }
        match &self.side_view {
            SideView::Archived {
                project,
                path,
                rows,
            } => {
                let (name, folder) = (project.clone(), path.clone());
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_color(rgb(0xcccccc))
                                .child(format!("Archived - {project}")),
                        )
                        .child(
                            button("archived-back", "Back")
                                .on_click(cx.listener(|this, _, _, cx| this.back_to_projects(cx))),
                        ),
                );
                match rows {
                    None => {
                        list = list.child(div().text_color(rgb(0x9d9d9d)).child("Loading..."));
                    }
                    Some(Err(message)) => {
                        list = list.child(div().text_color(rgb(0xf14c4c)).child(message.clone()));
                    }
                    Some(Ok(rows)) if rows.is_empty() => {
                        list =
                            list.child(div().text_color(rgb(0x9d9d9d)).child("Nothing archived."));
                    }
                    Some(Ok(rows)) => {
                        for (index, session) in rows.iter().enumerate() {
                            let (id, name, folder) =
                                (session.id.clone(), name.clone(), folder.clone());
                            list = list.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(self.session_row(session, None, cx).flex_1().min_w_0())
                                    .child(button(("unarchive", index), "Restore").on_click(
                                        cx.listener(move |this, _, _, cx| {
                                            this.unarchive(
                                                id.clone(),
                                                name.clone(),
                                                folder.clone(),
                                                cx,
                                            )
                                        }),
                                    )),
                            );
                        }
                    }
                }
                return self.sidebar_frame(list, cx);
            }
            SideView::Trash(rows) => {
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_color(rgb(0xcccccc)).child("Deleted sessions"))
                        .child(
                            button("trash-back", "Back")
                                .on_click(cx.listener(|this, _, _, cx| this.back_to_projects(cx))),
                        ),
                );
                match rows {
                    None => {
                        list = list.child(div().text_color(rgb(0x9d9d9d)).child("Loading..."));
                    }
                    Some(Err(message)) => {
                        list = list.child(div().text_color(rgb(0xf14c4c)).child(message.clone()));
                    }
                    Some(Ok(rows)) if rows.is_empty() => {
                        list = list
                            .child(div().text_color(rgb(0x9d9d9d)).child("The trash is empty."));
                    }
                    Some(Ok(rows)) => {
                        for (index, item) in rows.iter().enumerate() {
                            let id = item.id.clone();
                            let purge_id = item.id.clone();
                            let sure = self.confirm_purge.as_deref() == Some(item.id.as_str());
                            list = list.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .p_2()
                                    .rounded_sm()
                                    .bg(rgb(0x2a2a2c))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .text_sm()
                                            .text_color(rgb(0x9d9d9d))
                                            .child(if item.title.is_empty() {
                                                "(untitled)".to_string()
                                            } else {
                                                item.title.clone()
                                            }),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .gap_1()
                                            .child(button(("restore", index), "Restore").on_click(
                                                cx.listener(move |this, _, _, cx| {
                                                    this.restore_session(id.clone(), cx)
                                                }),
                                            ))
                                            .child(
                                                button(
                                                    ("purge", index),
                                                    if sure {
                                                        "Click again"
                                                    } else {
                                                        "Delete forever"
                                                    },
                                                )
                                                .bg(if sure {
                                                    rgb(0x8a2f2f)
                                                } else {
                                                    rgb(0x37373d)
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.purge_session(purge_id.clone(), cx)
                                                })),
                                            ),
                                    ),
                            );
                        }
                    }
                }
                return self.sidebar_frame(list, cx);
            }
            SideView::Projects => {}
        }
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
                if !self.pinned.is_empty() {
                    list = list.child(
                        div()
                            .mt_1()
                            .text_xs()
                            .text_color(rgb(0x7a7a7a))
                            .child("PINNED"),
                    );
                    for session in &self.pinned {
                        let from = session.project.clone();
                        list = list.child(self.session_row(session, Some(from), cx));
                    }
                }
                for (index, project) in projects.iter().enumerate() {
                    let key = project.path.clone().unwrap_or_default();
                    let folded = self.folded.contains(&key);
                    let fold_key = key.clone();
                    let mut header = div()
                        .mt_2()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .text_color(rgb(0xcccccc))
                        .child(
                            div()
                                .id(("fold", index))
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_fold(fold_key.clone(), cx)
                                }))
                                .child(format!(
                                    "{} {} ({}){}",
                                    if folded { ">" } else { "v" },
                                    project.name,
                                    project.count,
                                    if project.missing {
                                        " - folder missing"
                                    } else {
                                        ""
                                    },
                                )),
                        );
                    if project.archived > 0 {
                        let (name, folder) = (project.name.clone(), project.path.clone());
                        header = header.child(
                            div()
                                .id(("archived", index))
                                .px_2()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_xs()
                                .text_color(rgb(0x7a7a7a))
                                .hover(|style| style.bg(rgb(0x37373d)).text_color(rgb(0xffffff)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.show_archived(name.clone(), folder.clone(), cx)
                                }))
                                .child(format!("{} archived", project.archived)),
                        );
                    }
                    if let Some(path) = project.path.clone() {
                        let new_path = path.clone();
                        header = header.child(
                            div()
                                .id(("new-session", index))
                                .px_2()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_color(rgb(0x9d9d9d))
                                .hover(|style| style.bg(rgb(0x37373d)).text_color(rgb(0xffffff)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.new_session(new_path.clone(), false, cx);
                                }))
                                .child("+"),
                        );
                        if project.count == 0 || project.missing {
                            header = header.child(
                                div()
                                    .id(("remove-project", index))
                                    .px_2()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .text_color(rgb(0x7a7a7a))
                                    .hover(|style| {
                                        style.bg(rgb(0x5a2f2f)).text_color(rgb(0xffffff))
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.remove_project(path.clone(), cx)
                                    }))
                                    .child("x"),
                            );
                        }
                    }
                    list = list.child(header);
                    if folded {
                        continue;
                    }
                    for session in &project.sessions {
                        list = list.child(self.session_row(session, None, cx));
                    }
                }
            }
        }
        self.sidebar_frame(list, cx)
    }

    /// The sidebar around a list: the search box above, the buttons below.
    fn sidebar_frame(&self, list: gpui::Stateful<gpui::Div>, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(280.0))
            .h_full()
            .bg(rgb(0x252526))
            .child(
                div().px_3().pt_3().child(
                    div()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(0x1e1e1e))
                        .child(self.search_input.clone()),
                ),
            )
            .child(list)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .p_3()
                    .border_t_1()
                    .border_color(rgb(0x333333))
                    .child(
                        button("add-project", "Add project")
                            .on_click(cx.listener(|this, _, _, cx| this.add_project(cx))),
                    )
                    .child(
                        button("open-settings", "Accounts")
                            .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx))),
                    )
                    .child(button("open-prefs", "Preferences").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.open_settings(cx);
                            if let Some(s) = this.settings.as_mut() {
                                s.prefs_tab = true;
                            }
                        },
                    )))
                    .child(
                        button("open-trash", "Deleted")
                            .on_click(cx.listener(|this, _, _, cx| this.show_trash(cx))),
                    ),
            )
    }

    /// The bar over the open session: its title and what can be done to it.
    fn session_bar(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let id = self.selected.clone()?;
        let session = match &self.load {
            Load::Ready(projects) => projects
                .iter()
                .flat_map(|p| p.sessions.iter())
                .find(|s| s.id == id)
                .cloned(),
            _ => None,
        };
        let (title, pinned) = session
            .as_ref()
            .map(|s| (s.title.clone(), s.pinned))
            .unwrap_or_default();
        let mut bar = div()
            .flex()
            .items_center()
            .gap_2()
            .flex_none()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(rgb(0x333333));
        if self.renaming {
            return Some(
                bar.child(
                    div()
                        .flex_1()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(0x1e1e1e))
                        .child(self.rename_input.clone()),
                )
                .child(button("rename-cancel", "Cancel").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.renaming = false;
                        cx.notify();
                    },
                ))),
            );
        }
        bar = bar.child(
            div()
                .flex_1()
                .min_w(px(60.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_color(rgb(0xcccccc))
                .child(if title.is_empty() {
                    "(untitled)".to_string()
                } else {
                    title.clone()
                }),
        );
        let rename_from = title;
        bar = bar.child(
            button("more", if self.session_menu { "Close" } else { "..." }).on_click(cx.listener(
                |this, _, _, cx| {
                    this.session_menu = !this.session_menu;
                    this.confirm_delete = false;
                    cx.notify();
                },
            )),
        );
        if !self.session_menu {
            return Some(bar);
        }
        let mut menu = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .flex_none()
            .px_4()
            .py_2()
            .w_full()
            .border_b_1()
            .border_color(rgb(0x333333))
            .bg(rgb(0x252526));
        menu = menu.child(button("rename", "Rename").on_click(cx.listener(
            move |this, _, window, cx| {
                this.renaming = true;
                this.session_menu = false;
                this.confirm_delete = false;
                let text = rename_from.clone();
                this.rename_input
                    .update(cx, |input, cx| input.set_text(&text, window, cx));
                let handle = this.rename_input.read(cx).focus_handle_clone();
                window.focus(&handle, cx);
                cx.notify();
            },
        )));
        let pin_id = id.clone();
        menu = menu.child(
            button("pin", if pinned { "Unpin" } else { "Pin" }).on_click(cx.listener(
                move |this, _, _, cx| {
                    this.session_menu = false;
                    this.flag(pin_id.clone(), "pinned", !pinned, cx)
                },
            )),
        );
        let archive_id = id.clone();
        menu = menu.child(button("archive", "Archive").on_click(cx.listener(
            move |this, _, _, cx| {
                this.session_menu = false;
                this.flag(archive_id.clone(), "archived", true, cx);
                // An archived session leaves the list: close it here as well.
                this.selected = None;
                this.chat = Chat::None;
                this.stream_gen += 1;
                cx.notify();
            },
        )));
        let sure = self.confirm_delete;
        menu = menu.child(
            button(
                "delete",
                if sure {
                    "Click again to delete"
                } else {
                    "Delete"
                },
            )
            .bg(if sure { rgb(0x8a2f2f) } else { rgb(0x37373d) })
            .on_click(cx.listener(|this, _, _, cx| {
                if this.confirm_delete {
                    this.session_menu = false;
                }
                this.delete_selected(cx)
            })),
        );
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .w_full()
                .child(bar)
                .child(menu),
        )
    }

    /// What a session row is known as, wherever it is listed: the projects, the archived view,
    /// the pinned list and the search results.
    fn find_session(&self, id: &str) -> Option<backend::Session> {
        let listed = match &self.load {
            Load::Ready(projects) => projects
                .iter()
                .flat_map(|p| p.sessions.iter())
                .find(|s| s.id == id),
            _ => None,
        };
        let archived = match &self.side_view {
            SideView::Archived {
                rows: Some(Ok(rows)),
                ..
            } => rows.iter().find(|s| s.id == id),
            _ => None,
        };
        listed
            .or(archived)
            .or_else(|| self.pinned.iter().find(|s| s.id == id))
            .or_else(|| {
                self.search
                    .iter()
                    .flatten()
                    .map(|h| &h.session)
                    .find(|s| s.id == id)
            })
            .cloned()
    }

    /// The menu a right-click on a session row opens, at the mouse. A press outside closes it.
    fn row_menu_view(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let (id, at) = self.row_menu.clone()?;
        let session = self.find_session(&id)?;
        let pinned = session.pinned;
        let item = |key: &'static str, label: &'static str| {
            div()
                .id(key)
                .px_3()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x094771)))
                .child(label)
        };
        let open_id = id.clone();
        let rename_id = id.clone();
        let rename_from = session.title.clone();
        let pin_id = id.clone();
        let archive_id = id.clone();
        let delete_id = id;
        let sure = self.confirm_delete;
        let menu = div()
            .id("row-menu")
            .occlude()
            .flex()
            .flex_col()
            .min_w(px(160.0))
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(0x454545))
            .bg(rgb(0x252526))
            .text_sm()
            .text_color(rgb(0xcccccc))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.row_menu = None;
                this.confirm_delete = false;
                cx.notify();
            }))
            .child(
                item("row-open", "Open").on_click(cx.listener(move |this, _, _, cx| {
                    this.row_menu = None;
                    this.open(open_id.clone(), cx);
                })),
            )
            .child(item("row-rename", "Rename").on_click(cx.listener(
                move |this, _, window, cx| {
                    this.row_menu = None;
                    if this.selected.as_deref() != Some(rename_id.as_str()) {
                        this.open(rename_id.clone(), cx);
                    }
                    this.renaming = true;
                    let text = rename_from.clone();
                    this.rename_input
                        .update(cx, |input, cx| input.set_text(&text, window, cx));
                    let handle = this.rename_input.read(cx).focus_handle_clone();
                    window.focus(&handle, cx);
                    cx.notify();
                },
            )))
            .child(
                item("row-pin", if pinned { "Unpin" } else { "Pin" }).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.row_menu = None;
                        this.flag(pin_id.clone(), "pinned", !pinned, cx);
                    },
                )),
            )
            .child(
                item("row-archive", "Archive").on_click(cx.listener(move |this, _, _, cx| {
                    this.row_menu = None;
                    this.flag(archive_id.clone(), "archived", true, cx);
                    if this.selected.as_deref() == Some(archive_id.as_str()) {
                        // An archived session leaves the list: close it here as well.
                        this.selected = None;
                        this.chat = Chat::None;
                        this.stream_gen += 1;
                    }
                    cx.notify();
                })),
            )
            .child(
                item(
                    "row-delete",
                    if sure {
                        "Click again to delete"
                    } else {
                        "Delete"
                    },
                )
                .text_color(if sure { rgb(0xf48771) } else { rgb(0xcccccc) })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.confirm_delete {
                        this.row_menu = None;
                    }
                    this.delete_session(delete_id.clone(), cx);
                })),
            );
        Some(
            gpui::deferred(gpui::anchored().position(at).snap_to_window().child(menu))
                .with_priority(1),
        )
    }

    fn effort_menu_view(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        if !self.effort_menu || self.effort.offered.is_empty() {
            return None;
        }
        let mut menu = div()
            .id("effort-menu")
            .occlude()
            .flex()
            .flex_row()
            .flex_wrap()
            .flex_none()
            .gap_1()
            .p_2()
            .border_t_1()
            .border_color(rgb(0x333333))
            .bg(rgb(0x252526))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.model_menu = false;
                this.effort_menu = false;
                this.menu_dismissed = Some(std::time::Instant::now());
                cx.notify();
            }));
        for (index, effort) in self.effort.offered.iter().enumerate() {
            let chosen = *effort == self.effort.current;
            let pick = effort.clone();
            menu = menu.child(
                div()
                    .id(("effort-row", index))
                    .px_3()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_sm()
                    .text_color(if chosen { rgb(0xffffff) } else { rgb(0xcccccc) })
                    .bg(if chosen { rgb(0x37373d) } else { rgb(0x252526) })
                    .hover(|style| style.bg(rgb(0x2a2d2e)))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_effort(pick.clone(), cx)))
                    .child(effort.clone()),
            );
        }
        Some(menu)
    }

    fn model_menu_view(&self, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        if !self.model_menu {
            return None;
        }
        let mut menu = div()
            .id("model-menu")
            .occlude()
            .flex()
            .flex_col()
            .flex_none()
            .max_h(px(220.0))
            .overflow_y_scroll()
            .gap_1()
            .p_2()
            .border_b_1()
            .border_color(rgb(0x333333))
            .bg(rgb(0x252526))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.model_menu = false;
                this.effort_menu = false;
                this.menu_dismissed = Some(std::time::Instant::now());
                cx.notify();
            }));
        match &self.models {
            ModelState::Loading => {
                menu = menu.child(div().text_color(rgb(0x9d9d9d)).child("Loading models..."));
            }
            ModelState::Failed(message) => {
                menu = menu.child(div().text_color(rgb(0xf14c4c)).child(message.clone()));
            }
            ModelState::Ready(list) if list.models.is_empty() => {
                menu = menu.child(div().text_color(rgb(0x9d9d9d)).child(
                    "This service lists no models. Add the model ID in Accounts > Add custom model service.",
                ));
            }
            ModelState::Ready(list) => {
                for (index, model) in list.models.iter().enumerate() {
                    let chosen = *model == list.current;
                    let pick = model.clone();
                    menu =
                        menu.child(
                            div()
                                .id(("model-row", index))
                                .px_2()
                                .py_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_sm()
                                .text_color(if chosen { rgb(0xffffff) } else { rgb(0xcccccc) })
                                .bg(if chosen { rgb(0x37373d) } else { rgb(0x252526) })
                                .hover(|style| style.bg(rgb(0x2a2d2e)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.pick_model(pick.clone(), cx)
                                }))
                                .child(model.clone()),
                        );
                }
            }
        }
        Some(menu)
    }

    fn text_block_at(
        &self,
        position: gpui::Point<gpui::Pixels>,
        nearest: bool,
    ) -> Option<BlockPos> {
        let blocks = self.text_blocks.borrow();
        let mut best: Option<(f32, usize)> = None;
        for (index, block) in blocks.iter().enumerate() {
            let bounds = block.layout.bounds();
            if bounds.contains(&position) {
                let offset = block
                    .layout
                    .index_for_position(position)
                    .unwrap_or_else(|ix| ix);
                return Some(BlockPos {
                    entry: block.entry,
                    block: block.block,
                    offset: clamp_offset(&block.text, offset),
                });
            }
            if nearest {
                let top = bounds.top().as_f32();
                let bottom = bounds.bottom().as_f32();
                let y = position.y.as_f32();
                let distance = if y < top {
                    top - y
                } else if y > bottom {
                    y - bottom
                } else {
                    0.0
                };
                if best.is_none_or(|(d, _)| distance < d) {
                    best = Some((distance, index));
                }
            }
        }
        if let Some((_, index)) = best {
            let block = &blocks[index];
            let offset = block
                .layout
                .index_for_position(position)
                .unwrap_or_else(|ix| ix);
            return Some(BlockPos {
                entry: block.entry,
                block: block.block,
                offset: clamp_offset(&block.text, offset),
            });
        }
        None
    }

    fn text_mouse_down(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A click on a menu is handled by the menu; letting it select text underneath or
        // clear the selection would break the menu's Copy item.
        if self.context_menu.is_some() {
            return;
        }
        if let Some(pos) = self.text_block_at(position, false) {
            self.selection = Some(TextSelection {
                anchor: pos,
                focus: pos,
            });
            self.selecting = true;
            window.focus(&self.chat_focus, cx);
            cx.notify();
        } else if self.selection.is_some() || self.selecting {
            self.selection = None;
            self.selecting = false;
            cx.notify();
        }
    }

    fn text_mouse_move(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        pressed: Option<gpui::MouseButton>,
        cx: &mut Context<Self>,
    ) {
        if !self.selecting {
            return;
        }
        if pressed != Some(gpui::MouseButton::Left) {
            self.selecting = false;
            cx.notify();
            return;
        }
        if let Some(focus) = self.text_block_at(position, true) {
            if let Some(selection) = self.selection.as_mut() {
                if selection.focus != focus {
                    selection.focus = focus;
                    cx.notify();
                }
            }
        }
    }

    fn text_mouse_up(&mut self, cx: &mut Context<Self>) {
        if !self.selecting {
            return;
        }
        self.selecting = false;
        if self
            .selection
            .is_some_and(|selection| selection.anchor == selection.focus)
        {
            self.selection = None;
        }
        cx.notify();
    }

    fn copy_selection(&mut self, cx: &mut Context<Self>) {
        self.context_menu = None;
        if let Some(text) = self.selected_chat_text() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
        cx.notify();
    }

    /// The selected chat text, if the selection holds any characters.
    fn selected_chat_text(&self) -> Option<String> {
        let selection = self.selection?;
        let blocks = self.text_blocks.borrow();
        let parts: Vec<&str> = blocks
            .iter()
            .filter_map(|block| {
                selection_range_for(Some(&selection), block.entry, block.block, &block.text)
                    .map(|range| &block.text[range])
            })
            .collect();
        let text = parts.join("\n");
        (!text.is_empty()).then_some(text)
    }

    /// Opens the context menu for the chat paragraph or code block under `position`.
    fn open_chat_menu(
        &mut self,
        position: gpui::Point<gpui::Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let menu = self.text_block_at(position, false).map(|pos| ContextMenu {
            at: position,
            kind: ContextMenuKind::ChatText {
                block: (pos.entry, pos.block),
            },
        });
        let changed = menu.is_some() || self.context_menu.is_some();
        self.context_menu = menu;
        if self.context_menu.is_some() {
            self.row_menu = None;
            self.session_menu = false;
            self.model_menu = false;
            self.effort_menu = false;
            window.focus(&self.chat_focus, cx);
        }
        if changed {
            cx.notify();
        }
    }

    /// Copies one paragraph or code block of the conversation.
    fn copy_chat_block(&mut self, block: (usize, usize), cx: &mut Context<Self>) {
        let text = self
            .text_blocks
            .borrow()
            .iter()
            .find(|item| (item.entry, item.block) == block)
            .map(|item| item.text.trim_end().to_string());
        self.context_menu = None;
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        }
        cx.notify();
    }

    /// Selects every selectable block of the conversation.
    fn select_all_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let range = {
            let blocks = self.text_blocks.borrow();
            let Some(first) = blocks.first() else {
                return;
            };
            let Some(last) = blocks.last() else {
                return;
            };
            (
                BlockPos {
                    entry: first.entry,
                    block: first.block,
                    offset: 0,
                },
                BlockPos {
                    entry: last.entry,
                    block: last.block,
                    offset: last.text.len(),
                },
            )
        };
        self.context_menu = None;
        self.selecting = false;
        self.selection = Some(TextSelection {
            anchor: range.0,
            focus: range.1,
        });
        window.focus(&self.chat_focus, cx);
        cx.notify();
    }

    /// The right-click menu for chat text or a text field.
    fn context_menu_view(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let menu = self.context_menu.clone()?;
        let item = |key: &'static str, label: &'static str| {
            div()
                .id(key)
                .px_3()
                .py_1()
                .rounded_sm()
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x094771)))
                .child(label)
        };
        let mut column = div()
            .id("context-menu")
            .occlude()
            .flex()
            .flex_col()
            .min_w(px(160.0))
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(0x454545))
            .bg(rgb(0x252526))
            .text_sm()
            .text_color(rgb(0xcccccc))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.context_menu = None;
                cx.notify();
            }));
        match menu.kind {
            ContextMenuKind::ChatText { block } => {
                if self.selected_chat_text().is_some() {
                    column = column.child(item("ctx-chat-copy", "Copy").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.copy_selection(cx);
                        },
                    )));
                }
                column =
                    column.child(item("ctx-chat-copy-block", "Copy paragraph").on_click(
                        cx.listener(move |this, _, _, cx| this.copy_chat_block(block, cx)),
                    ));
                if !self.text_blocks.borrow().is_empty() {
                    column = column.child(item("ctx-chat-select-all", "Select all").on_click(
                        cx.listener(|this, _, window, cx| this.select_all_chat(window, cx)),
                    ));
                }
            }
            ContextMenuKind::Input { target } => {
                let (masked, has_selection) = {
                    let input = target.read(cx);
                    (input.is_masked(), input.has_selection())
                };
                if !masked && has_selection {
                    let cut_target = target.clone();
                    column = column.child(item("ctx-input-cut", "Cut").on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.context_menu = None;
                            let target = cut_target.clone();
                            target.update(cx, |input, cx| input.cut_selection_text(window, cx));
                            cx.notify();
                        },
                    )));
                    let copy_target = target.clone();
                    column = column.child(item("ctx-input-copy", "Copy").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.context_menu = None;
                            let target = copy_target.clone();
                            target.update(cx, |input, cx| {
                                input.copy_selection_text(cx);
                            });
                            cx.notify();
                        },
                    )));
                }
                let paste_target = target.clone();
                column = column.child(item("ctx-input-paste", "Paste").on_click(cx.listener(
                    move |this, _, window, cx| {
                        this.context_menu = None;
                        let target = paste_target.clone();
                        target.update(cx, |input, cx| input.paste_text(window, cx));
                        cx.notify();
                    },
                )));
                let all_target = target.clone();
                column = column.child(item("ctx-input-select-all", "Select all").on_click(
                    cx.listener(move |this, _, window, cx| {
                        this.context_menu = None;
                        let target = all_target.clone();
                        target.update(cx, |input, cx| input.select_all_text(window, cx));
                        cx.notify();
                    }),
                ));
            }
        }
        Some(
            gpui::deferred(
                gpui::anchored()
                    .position(menu.at)
                    .snap_to_window()
                    .child(column),
            )
            .with_priority(1),
        )
    }

    fn messages(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let pane = || div().id("messages").flex().flex_col().flex_1().min_h_0();
        let hint = |text: String, color: u32| {
            pane()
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
                let mut column = pane()
                    .track_scroll(&self.scroll)
                    .overflow_y_scroll()
                    .p_4()
                    .gap_3()
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        cx.listener(|this, event: &gpui::MouseDownEvent, window, cx| {
                            this.open_chat_menu(event.position, window, cx);
                        }),
                    );
                for (index, entry) in entries.iter().enumerate() {
                    column = column.child(bubble(
                        index,
                        entry,
                        self.expanded_tools.contains(&index),
                        self.selected.as_deref(),
                        &self.pictures,
                        self.selection.as_ref(),
                        &self.text_blocks,
                        cx,
                    ));
                }
                column
            }
        }
    }

    /// Whether a press outside a menu just closed it (that press's click on a toggle chip
    /// should not reopen it).
    fn dismissed_just_now(&mut self) -> bool {
        match self.menu_dismissed.take() {
            Some(at) => at.elapsed() < Duration::from_millis(500),
            None => false,
        }
    }

    fn input_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let status = match (&self.notice, self.reconnecting, self.busy) {
            (Some(notice), _, _) => Some((notice.clone(), 0xf14c4c)),
            (None, true, _) => Some(("Connection lost - reconnecting...".to_string(), 0xe5c07b)),
            (None, false, true) => Some(("freehand is working...".to_string(), 0x9d9d9d)),
            _ => None,
        };
        let mut bar = div()
            .flex()
            .flex_col()
            .flex_none()
            .gap_1()
            .p_3()
            .border_t_1()
            .border_color(rgb(0x333333))
            .bg(rgb(0x252526));
        if let Some(folder) = self.trust_ask.clone() {
            let trust_folder = folder.clone();
            bar = bar.child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x3a3320))
                    .text_sm()
                    .text_color(rgb(0xe5c07b))
                    .child(format!("Do you trust the files in {folder}?"))
                    .child(button("trust-yes", "Trust and start").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.new_session(trust_folder.clone(), true, cx);
                        },
                    )))
                    .child(
                        button("trust-no", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                            this.trust_ask = None;
                            cx.notify();
                        })),
                    ),
            );
        }
        let mut line = div().flex().items_center().gap_2();
        if let Some((text, color)) = status {
            // A server message can run to several lines (the sign-in choices): its own
            // block, wrapped and capped, so it never runs under the Stop button.
            let multi = text.contains('\n');
            let mut note = div()
                .id("status")
                .flex_1()
                .min_w_0()
                .max_h(px(110.0))
                .overflow_y_scroll()
                .text_xs()
                .text_color(rgb(color));
            if multi {
                note = note
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x2c1f1f))
                    .font_family("Consolas")
                    .flex()
                    .flex_col();
                for row in text.lines() {
                    note = note.child(div().whitespace_normal().child(row.to_string()));
                }
            } else {
                note = note.child(text);
            }
            line = line.child(note);
        }
        bar = bar.child(line);
        let model_label = match &self.models {
            ModelState::Loading => "Model...".to_string(),
            ModelState::Failed(_) => "Model ?".to_string(),
            ModelState::Ready(list) if list.current.is_empty() => "Model".to_string(),
            ModelState::Ready(list) => short_model(&list.current),
        };
        let effort_label = if self.effort.current.is_empty() {
            "effort".to_string()
        } else {
            self.effort.current.clone()
        };
        let has_session = self.selected.is_some();
        let chip = |id: &'static str, label: String| {
            div()
                .id(id)
                .px_2()
                .py_1()
                .rounded_md()
                .text_xs()
                .cursor_pointer()
                .text_color(rgb(0xb4b4b4))
                .hover(|style| style.bg(rgb(0x2e2e30)).text_color(rgb(0xffffff)))
                .flex_none()
                .whitespace_nowrap()
                .child(label)
        };
        let send_button = if self.busy {
            div()
                .id("send")
                .flex_none()
                .w(px(30.0))
                .h(px(30.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .cursor_pointer()
                .bg(rgb(0x8a2f2f))
                .text_color(rgb(0xffffff))
                .on_click(cx.listener(|this, _, _, cx| this.interrupt(cx)))
                .child("■")
        } else {
            div()
                .id("send")
                .flex_none()
                .w(px(30.0))
                .h(px(30.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .cursor_pointer()
                .bg(rgb(0xe6e6e6))
                .text_color(rgb(0x1e1e1e))
                .hover(|style| style.bg(rgb(0xffffff)))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.input
                        .update(cx, |input, cx| input.submit_now(window, cx));
                }))
                .child("↑")
        };
        let mut tools =
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    chip("chip-model", model_label).on_click(cx.listener(|this, _, _, cx| {
                        if this.dismissed_just_now() {
                            cx.notify();
                            return;
                        }
                        this.model_menu = !this.model_menu;
                        this.effort_menu = false;
                        cx.notify();
                    })),
                );
        if has_session {
            tools = tools.child(
                chip("chip-attach", "Attach".to_string())
                    .on_click(cx.listener(|this, _, window, cx| this.attach_images(window, cx))),
            );
        }
        if has_session && !self.effort.offered.is_empty() {
            tools = tools.child(chip("chip-effort", effort_label).on_click(cx.listener(
                |this, _, _, cx| {
                    if this.dismissed_just_now() {
                        cx.notify();
                        return;
                    }
                    this.effort_menu = !this.effort_menu;
                    this.model_menu = false;
                    cx.notify();
                },
            )));
        }
        if self.busy {
            tools = tools.child(
                chip("chip-queue", "Queue after".to_string())
                    .on_click(cx.listener(|this, _, window, cx| this.queue_message(window, cx))),
            );
        }
        let mut card = div()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .pt_3()
            .pb_2()
            .rounded_xl()
            .border_1()
            .border_color(rgb(0x3c3c3c))
            .bg(rgb(0x1e1e1e))
            .child(div().min_h(px(28.0)).child(self.input.clone()));
        if !self.attachments.is_empty() {
            let mut row = div().flex().flex_wrap().items_center().gap_2();
            for (index, image) in self.attachments.iter().enumerate() {
                row = row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .p_1()
                        .rounded_md()
                        .bg(rgb(0x2a2a2a))
                        .child(
                            gpui::img(image.path.clone())
                                .w(px(44.0))
                                .h(px(44.0))
                                .rounded_sm()
                                .object_fit(gpui::ObjectFit::Cover),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0xb4b4b4))
                                .max_w(px(120.0))
                                .overflow_hidden()
                                .child(image.name.clone()),
                        )
                        .child(
                            div()
                                .id(("remove-attachment", index))
                                .px_1()
                                .rounded_sm()
                                .cursor_pointer()
                                .text_color(rgb(0x9d9d9d))
                                .hover(|style| style.bg(rgb(0x37373d)).text_color(rgb(0xffffff)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.attachments.remove(index);
                                    cx.notify();
                                }))
                                .child("×"),
                        ),
                );
            }
            card = card.child(row);
        }
        bar.child(
            card.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(tools)
                    .child(send_button),
            ),
        )
    }
}

/// Whether the stored picture name is safe to use as a file name here.
fn safe_picture_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Whether the bytes start like the image kind the extension promises.
fn picture_matches(extension: &str, bytes: &[u8]) -> bool {
    match extension {
        "png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
        "gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "webp" => bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

/// Base64, standard alphabet with padding: what the server's image field takes.
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = *chunk.get(1).unwrap_or(&0);
        let b2 = *chunk.get(2).unwrap_or(&0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// A model name that fits a button: the part after the last `/` when it is long.
fn short_model(name: &str) -> String {
    if name.chars().count() <= 24 {
        return name.to_string();
    }
    let tail = name.rsplit('/').next().unwrap_or(name);
    if tail.chars().count() <= 24 {
        return tail.to_string();
    }
    let keep: String = tail
        .chars()
        .rev()
        .take(23)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("…{keep}")
}

fn button(id: impl Into<gpui::ElementId>, label: &'static str) -> gpui::Stateful<gpui::Div> {
    button_text(id, label.to_string())
}

fn button_text(id: impl Into<gpui::ElementId>, label: String) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_sm()
        .text_xs()
        .cursor_pointer()
        .bg(rgb(0x37373d))
        .text_color(rgb(0xffffff))
        .hover(|style| style.bg(rgb(0x45454d)))
        .flex_none()
        .whitespace_nowrap()
        .child(label)
}

fn selection_color() -> gpui::Hsla {
    gpui::rgba(0x3f7fd9c0).into()
}

fn clamp_offset(text: &str, offset: usize) -> usize {
    let mut ix = offset.min(text.len());
    while ix > 0 && !text.is_char_boundary(ix) {
        ix -= 1;
    }
    ix
}

/// The part of `text` selected by `selection`, if any.
fn selection_range_for(
    selection: Option<&TextSelection>,
    entry: usize,
    block: usize,
    text: &str,
) -> Option<Range<usize>> {
    let selection = selection?;
    let anchor = selection.anchor;
    let focus = selection.focus;
    let (start, end) = if (anchor.entry, anchor.block, anchor.offset)
        <= (focus.entry, focus.block, focus.offset)
    {
        (anchor, focus)
    } else {
        (focus, anchor)
    };
    let key = (entry, block);
    let start_key = (start.entry, start.block);
    let end_key = (end.entry, end.block);
    if key < start_key || key > end_key {
        return None;
    }
    let from = if key == start_key {
        clamp_offset(text, start.offset)
    } else {
        0
    };
    let to = if key == end_key {
        clamp_offset(text, end.offset)
    } else {
        text.len()
    };
    (from < to).then_some(from..to)
}

fn mark_style(mark: &markdown::Mark) -> HighlightStyle {
    match mark {
        markdown::Mark::Bold => HighlightStyle {
            font_weight: Some(FontWeight::BOLD),
            ..Default::default()
        },
        markdown::Mark::Italic => HighlightStyle {
            font_style: Some(FontStyle::Italic),
            ..Default::default()
        },
        markdown::Mark::Code => HighlightStyle {
            color: Some(rgb(0xce9178).into()),
            background_color: Some(rgb(0x333333).into()),
            ..Default::default()
        },
        markdown::Mark::Link(_) => HighlightStyle {
            color: Some(rgb(0x4fa6ff).into()),
            underline: Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(rgb(0x4fa6ff).into()),
                wavy: false,
            }),
            ..Default::default()
        },
        markdown::Mark::Strike => HighlightStyle {
            strikethrough: Some(gpui::StrikethroughStyle {
                thickness: px(1.0),
                color: None,
            }),
            ..Default::default()
        },
    }
}

/// Sorted, non-overlapping highlight ranges: the markdown marks plus the selection.
fn styled_highlights(
    inline: &markdown::Inline,
    selection: Option<Range<usize>>,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let spans: Vec<(Range<usize>, HighlightStyle)> = inline
        .spans
        .iter()
        .map(|span| (span.range.clone(), mark_style(&span.mark)))
        .collect();
    let mut boundaries = vec![0, inline.text.len()];
    for (range, _) in &spans {
        boundaries.push(range.start.min(inline.text.len()));
        boundaries.push(range.end.min(inline.text.len()));
    }
    if let Some(range) = &selection {
        boundaries.push(range.start);
        boundaries.push(range.end);
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut out = Vec::new();
    for pair in boundaries.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        if start >= end {
            continue;
        }
        let mut style = HighlightStyle::default();
        let mut any = false;
        for (range, mark) in &spans {
            if range.start <= start && end <= range.end {
                style = style.highlight(*mark);
                any = true;
            }
        }
        if let Some(range) = &selection {
            if range.start <= start && end <= range.end {
                style.background_color = Some(selection_color());
                any = true;
            }
        }
        if any {
            out.push((start..end, style));
        }
    }
    out
}

fn plain_highlights(selection: Option<Range<usize>>) -> Vec<(Range<usize>, HighlightStyle)> {
    match selection {
        Some(range) if range.start < range.end => vec![(
            range,
            HighlightStyle {
                background_color: Some(selection_color()),
                ..Default::default()
            },
        )],
        _ => Vec::new(),
    }
}

fn plain_block(
    entry: usize,
    block: usize,
    text: &str,
    selection: Option<&TextSelection>,
    blocks: &Rc<RefCell<Vec<TextBlock>>>,
) -> StyledText {
    let range = selection_range_for(selection, entry, block, text);
    let styled = StyledText::new(SharedString::from(text.to_string()))
        .with_highlights(plain_highlights(range));
    blocks.borrow_mut().push(TextBlock {
        entry,
        block,
        text: text.to_string(),
        layout: styled.layout().clone(),
    });
    styled
}

fn inline_text(
    id: impl Into<gpui::ElementId>,
    inline: &markdown::Inline,
    selection: Option<Range<usize>>,
    entry: usize,
    block: usize,
    blocks: &Rc<RefCell<Vec<TextBlock>>>,
) -> gpui::InteractiveText {
    let highlights = styled_highlights(inline, selection);
    let links: Vec<(Range<usize>, String)> = inline
        .spans
        .iter()
        .filter_map(|span| match &span.mark {
            markdown::Mark::Link(url) => Some((span.range.clone(), url.clone())),
            _ => None,
        })
        .collect();
    let ranges = links.iter().map(|(range, _)| range.clone()).collect();
    let styled =
        StyledText::new(SharedString::from(inline.text.clone())).with_highlights(highlights);
    blocks.borrow_mut().push(TextBlock {
        entry,
        block,
        text: inline.text.clone(),
        layout: styled.layout().clone(),
    });
    gpui::InteractiveText::new(id, styled).on_click(ranges, move |index, _, cx| {
        if let Some(url) = links
            .get(index)
            .and_then(|(_, url)| markdown::safe_url(url))
        {
            cx.open_url(url);
        }
    })
}

fn markdown_view(
    key: usize,
    source: &str,
    entry: usize,
    selection: Option<&TextSelection>,
    blocks: &Rc<RefCell<Vec<TextBlock>>>,
) -> gpui::Div {
    let mut column = div().flex().flex_col().gap_2();
    for (n, block) in markdown::parse(source).into_iter().enumerate() {
        let id = (SharedString::from(format!("md-{key}")), n);
        column = column.child(match block {
            markdown::Block::Paragraph(p) => {
                let range = selection_range_for(selection, entry, n, &p.text);
                div().child(inline_text(id, &p, range, entry, n, blocks))
            }
            markdown::Block::Heading(level, h) => {
                let range = selection_range_for(selection, entry, n, &h.text);
                div()
                    .font_weight(FontWeight::BOLD)
                    .text_size(match level {
                        1 => px(22.0),
                        2 => px(19.0),
                        _ => px(16.5),
                    })
                    .child(inline_text(id, &h, range, entry, n, blocks))
            }
            markdown::Block::Code { lang, text } => {
                let copied = text.clone();
                let range = selection_range_for(selection, entry, n, &text);
                let styled = StyledText::new(SharedString::from(text.clone()))
                    .with_highlights(plain_highlights(range));
                blocks.borrow_mut().push(TextBlock {
                    entry,
                    block: n,
                    text: text.clone(),
                    layout: styled.layout().clone(),
                });
                let mut block = div()
                    .flex()
                    .flex_col()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x1a1a1a))
                    .font_family("Consolas")
                    .text_size(px(13.0))
                    .text_color(rgb(0xd4d4d4));
                block = block.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(div().text_xs().text_color(rgb(0x6e6e6e)).child(lang))
                        .child(
                            div()
                                .id(("copy-code", key * 1000 + n))
                                .px_2()
                                .rounded_sm()
                                .text_xs()
                                .cursor_pointer()
                                .text_color(rgb(0x7a7a7a))
                                .hover(|style| style.bg(rgb(0x37373d)).text_color(rgb(0xffffff)))
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        copied.trim_end().to_string(),
                                    ));
                                })
                                .child("Copy code"),
                        ),
                );
                block.child(styled)
            }
            markdown::Block::Item {
                marker,
                depth,
                body,
            } => {
                let range = selection_range_for(selection, entry, n, &body.text);
                div()
                    .flex()
                    .gap_2()
                    .pl(px(14.0 * depth as f32))
                    .child(div().flex_none().text_color(rgb(0x9d9d9d)).child(marker))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(inline_text(id, &body, range, entry, n, blocks)),
                    )
            }
            markdown::Block::Quote(q) => {
                let range = selection_range_for(selection, entry, n, &q.text);
                div()
                    .pl_3()
                    .border_l_2()
                    .border_color(rgb(0x555555))
                    .text_color(rgb(0xa0a0a0))
                    .child(inline_text(id, &q, range, entry, n, blocks))
            }
            markdown::Block::Rule => div().h(px(1.0)).bg(rgb(0x444444)),
        });
    }
    column
}

/// How many lines of a tool's output show before it is folded.
const OUTPUT_PREVIEW_LINES: usize = 12;

/// The first `max` lines of `text`, and how many lines were left out.
fn preview(text: &str, max: usize) -> (String, usize) {
    let total = text.lines().count();
    if total <= max {
        return (text.to_string(), 0);
    }
    (
        text.lines().take(max).collect::<Vec<_>>().join("\n"),
        total - max,
    )
}

/// A message bubble.
#[allow(clippy::too_many_arguments)]
fn bubble(
    index: usize,
    entry: &Entry,
    expanded: bool,
    session: Option<&str>,
    pictures: &std::collections::HashMap<(String, String), std::path::PathBuf>,
    selection: Option<&TextSelection>,
    blocks: &Rc<RefCell<Vec<TextBlock>>>,
    cx: &mut Context<Root>,
) -> gpui::Div {
    let (label, color, background) = match entry.kind {
        Kind::User => ("You", 0xffffff, 0x2f3b4c),
        Kind::Assistant => ("freehand", 0xdddddd, 0x252526),
        Kind::Thought => ("thinking", 0x8a8a8a, 0x1e1e1e),
        Kind::Tool => ("tool", 0xc9b26b, 0x2a2a24),
        Kind::Note => ("note", 0x8a8a8a, 0x1e1e1e),
    };
    let text = entry.text.clone();
    let copy = div()
        .id(("copy", index))
        .px_2()
        .rounded_sm()
        .text_xs()
        .cursor_pointer()
        .text_color(rgb(0x7a7a7a))
        .hover(|style| style.bg(rgb(0x37373d)).text_color(rgb(0xffffff)))
        .on_click(move |_, _, cx| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.clone()));
        })
        .child("Copy");
    if let Some(tool) = &entry.tool {
        return tool_bubble(index, tool, expanded, copy, cx);
    }
    let body = if entry.kind == Kind::Assistant {
        markdown_view(index, &entry.text, index, selection, blocks)
    } else {
        div().child(plain_block(index, 0, &entry.text, selection, blocks))
    };
    let mut card = div()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .rounded_md()
        .bg(rgb(background))
        .text_color(rgb(color))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(div().text_xs().text_color(rgb(0x7a7a7a)).child(label))
                .child(copy),
        )
        .child(body);
    if !entry.pictures.is_empty() {
        let mut row = div().flex().flex_wrap().gap_2();
        let mut shown = false;
        for name in &entry.pictures {
            let Some(path) =
                session.and_then(|session| pictures.get(&(session.to_string(), name.clone())))
            else {
                continue;
            };
            shown = true;
            row = row.child(
                gpui::img(path.clone())
                    .w(px(180.0))
                    .h(px(140.0))
                    .rounded_md()
                    .border_1()
                    .border_color(rgb(0x3c3c3c))
                    .bg(rgb(0x161616))
                    .object_fit(gpui::ObjectFit::Contain),
            );
        }
        if shown {
            card = card.child(row);
        }
    }
    card
}

/// A tool call: a dot for how it is going (amber while it runs, green done, red failed),
/// the command in monospace, and its output folded past a dozen lines.
fn tool_bubble(
    index: usize,
    tool: &backend::ToolInfo,
    expanded: bool,
    copy: gpui::Stateful<gpui::Div>,
    cx: &mut Context<Root>,
) -> gpui::Div {
    let (dot, state) = if !tool.done {
        (0xe5c07b, "running".to_string())
    } else if tool.ok {
        (0x6cc070, tool.status.clone())
    } else if tool.status.is_empty() {
        (0xf14c4c, "failed".to_string())
    } else {
        (0xf14c4c, tool.status.clone())
    };
    let title = if tool.command.is_empty() {
        tool.name.clone()
    } else {
        format!("{} {}", tool.name, tool.command)
    };
    let mut bubble = div()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .rounded_md()
        .bg(rgb(0x2a2a24))
        .text_color(rgb(0xc9b26b))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .flex_none()
                                .w(px(8.0))
                                .h(px(8.0))
                                .rounded_full()
                                .bg(rgb(dot)),
                        )
                        .child(div().text_xs().text_color(rgb(0x7a7a7a)).child("tool"))
                        .child(div().text_xs().text_color(rgb(dot)).child(state)),
                )
                .child(copy),
        )
        .child(
            div()
                .font_family("Consolas")
                .text_size(px(13.0))
                .text_color(rgb(0xe6d9a8))
                .child(title),
        );
    if tool.output.is_empty() {
        return bubble;
    }
    let shown = if expanded {
        (tool.output.clone(), 0)
    } else {
        preview(&tool.output, OUTPUT_PREVIEW_LINES)
    };
    let hidden = shown.1;
    bubble = bubble.child(
        div()
            .p_2()
            .rounded_md()
            .bg(rgb(0x1a1a1a))
            .font_family("Consolas")
            .text_size(px(12.5))
            .text_color(if tool.ok {
                rgb(0xc8c8c8)
            } else {
                rgb(0xe8a0a0)
            })
            .child(shown.0),
    );
    if hidden > 0 || expanded {
        bubble = bubble.child(
            div()
                .id(("fold-output", index))
                .text_xs()
                .cursor_pointer()
                .text_color(rgb(0x7a9fd4))
                .hover(|style| style.text_color(rgb(0xffffff)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if !this.expanded_tools.remove(&index) {
                        this.expanded_tools.insert(index);
                    }
                    cx.notify();
                }))
                .child(if expanded {
                    "Show less".to_string()
                } else {
                    format!("Show {hidden} more lines")
                }),
        );
    }
    bubble
}

/// The window's own title bar, drawn in the app's colours instead of the system's white one.
/// The middle drags the window; the three buttons are the platform's own regions, so the
/// system handles their clicks (and snap layouts on the maximise button).
fn title_bar(maximized: bool) -> gpui::Div {
    use gpui::WindowControlArea;
    let control = |area: WindowControlArea, glyph: &'static str, hover: u32| {
        div()
            .flex()
            .items_center()
            .justify_center()
            .w(px(46.0))
            .h_full()
            .text_sm()
            .text_color(rgb(0xcccccc))
            .hover(move |style| style.bg(rgb(hover)).text_color(rgb(0xffffff)))
            .window_control_area(area)
            .child(glyph)
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .flex_none()
        .w_full()
        .h(px(32.0))
        .bg(rgb(0x1a1a1a))
        .child(
            div()
                .flex_1()
                .h_full()
                .flex()
                .items_center()
                .px_3()
                .text_xs()
                .text_color(rgb(0x9d9d9d))
                .window_control_area(WindowControlArea::Drag)
                .child("freehand"),
        )
        .child(
            div()
                .flex()
                .h_full()
                .child(control(WindowControlArea::Min, "\u{2013}", 0x333333))
                .child(control(
                    WindowControlArea::Max,
                    if maximized { "\u{2750}" } else { "\u{25A1}" },
                    0x333333,
                ))
                .child(control(WindowControlArea::Close, "\u{2715}", 0xc42b1c)),
        )
}

impl Render for Root {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A turn ended since the last frame: if the window is behind, blink its button.
        if std::mem::take(&mut self.turn_done) {
            if let Some(what) = self.unseen.turn_ended(window.is_window_active()) {
                attention::flash(window, what);
            }
        }
        self.text_blocks.borrow_mut().clear();
        let body = div()
            .flex()
            .flex_1()
            .min_h_0()
            .w_full()
            .child(self.sidebar(cx))
            .child(if self.settings.is_some() {
                self.settings_view(cx)
            } else {
                let mut pane = div()
                    .id("chat-pane")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .h_full();
                if let Some(bar) = self.session_bar(cx) {
                    pane = pane.child(bar);
                }
                pane = pane.child(self.messages(cx));
                if let Some(menu) = self.model_menu_view(cx) {
                    pane = pane.child(menu);
                }
                if let Some(menu) = self.effort_menu_view(cx) {
                    pane = pane.child(menu);
                }
                pane.child(self.input_bar(cx))
            });
        let row_menu = self.row_menu_view(cx);
        let context_menu = self.context_menu_view(cx);
        let selection_mouse = {
            let down = self.weak_self.clone();
            let moving = self.weak_self.clone();
            let up = self.weak_self.clone();
            gpui::canvas(
                |_, _, _| {},
                move |_, _, window, _cx| {
                    let down = down.clone();
                    window.on_mouse_event(
                        move |event: &gpui::MouseDownEvent, phase, window, cx| {
                            if phase == gpui::DispatchPhase::Bubble
                                && event.button == gpui::MouseButton::Left
                            {
                                let _ = down.update(cx, |this, cx| {
                                    this.text_mouse_down(event.position, window, cx)
                                });
                            }
                        },
                    );
                    let moving = moving.clone();
                    window.on_mouse_event(move |event: &gpui::MouseMoveEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Bubble {
                            let _ = moving.update(cx, |this, cx| {
                                this.text_mouse_move(event.position, event.pressed_button, cx)
                            });
                        }
                    });
                    let up = up.clone();
                    window.on_mouse_event(move |event: &gpui::MouseUpEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Bubble
                            && event.button == gpui::MouseButton::Left
                        {
                            let _ = up.update(cx, |this, cx| this.text_mouse_up(cx));
                        }
                    });
                },
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full()
        };
        div()
            .key_context("Root")
            .track_focus(&self.chat_focus)
            .on_action(cx.listener(|this, _: &NewSession, _, cx| {
                this.settings = None;
                if let Some(folder) = this.current_folder() {
                    this.new_session(folder, false, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                this.settings = None;
                window.focus(&this.search_input.read(cx).focus_handle_clone(), cx);
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &OpenAccounts, _, cx| {
                this.open_settings(cx);
            }))
            .on_action(cx.listener(|this, _: &StopTurn, _, cx| {
                this.dismiss(cx);
            }))
            .on_action(cx.listener(|this, _: &CopySelection, _, cx| {
                this.copy_selection(cx);
            }))
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x1e1e1e))
            .text_color(rgb(0xffffff))
            .child(selection_mouse)
            .child(title_bar(window.is_maximized()))
            .child(body)
            .children(row_menu)
            .children(context_menu)
    }
}

/// The bounds to open with: where the window was last, if that is still on a screen,
/// otherwise centred as on a first start.
fn start_bounds(cx: &App) -> WindowBounds {
    let centred = Bounds::centered(None, size(px(1100.0), px(720.0)), cx);
    let screens: Vec<winstate::Area> = cx
        .displays()
        .iter()
        .map(|d| {
            let b = d.bounds();
            winstate::Area {
                x: b.origin.x.as_f32(),
                y: b.origin.y.as_f32(),
                w: b.size.width.as_f32(),
                h: b.size.height.as_f32(),
            }
        })
        .collect();
    let Some(saved) = winstate::load().and_then(|s| winstate::fit(s, &screens)) else {
        return WindowBounds::Windowed(centred);
    };
    let bounds = Bounds::new(
        gpui::point(px(saved.x), px(saved.y)),
        size(px(saved.w), px(saved.h)),
    );
    if saved.maximized {
        WindowBounds::Maximized(bounds)
    } else {
        WindowBounds::Windowed(bounds)
    }
}

fn main() {
    if std::env::args().any(|arg| arg == "--stop-server") {
        std::process::exit(if Backend::shutdown_saved() { 0 } else { 1 });
    }
    application().run(|cx: &mut App| {
        input::bind_keys(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-n", NewSession, Some("Root")),
            KeyBinding::new("ctrl-k", FocusSearch, Some("Root")),
            KeyBinding::new("ctrl-,", OpenAccounts, Some("Root")),
            KeyBinding::new("ctrl-c", CopySelection, Some("Root")),
            KeyBinding::new("escape", StopTurn, Some("Root")),
        ]);
        let bounds = start_bounds(cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(bounds),
                window_min_size: Some(size(px(winstate::MIN_W), px(winstate::MIN_H))),
                titlebar: Some(gpui::TitlebarOptions {
                    title: Some("freehand".into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| Root::new(window, cx)),
        )
        .detach_and_log_err(cx);
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::{
        base64_encode, clamp_offset, picture_matches, safe_picture_name, selection_range_for,
        BlockPos, TextSelection,
    };

    #[test]
    fn picture_names_must_be_plain_file_names() {
        assert!(safe_picture_name("0001.png"));
        assert!(safe_picture_name("sent-1-0"));
        assert!(!safe_picture_name(""));
        assert!(!safe_picture_name(".hidden"));
        assert!(!safe_picture_name("../0001.png"));
        assert!(!safe_picture_name("a/b.png"));
        assert!(!safe_picture_name("a\\b.png"));
    }

    #[test]
    fn picture_bytes_must_match_the_extension() {
        assert!(picture_matches("png", b"\x89PNG\r\n\x1a\nrest"));
        assert!(picture_matches("jpg", &[0xff, 0xd8, 0xff, 0xe0]));
        assert!(picture_matches("jpeg", &[0xff, 0xd8, 0xff]));
        assert!(picture_matches("gif", b"GIF89a..."));
        assert!(picture_matches("webp", b"RIFF\0\0\0\0WEBPrest"));
        assert!(!picture_matches("png", b"not an image"));
        assert!(!picture_matches("jpg", b"\x89PNG\r\n\x1a\n"));
        assert!(!picture_matches("webp", b"RIFF\0\0\0\0AVI "));
        assert!(!picture_matches("bmp", b"BM"));
    }

    #[test]
    fn base64_matches_the_standard_alphabet() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(&[0, 255, 128]), "AP+A");
    }

    #[test]
    fn offsets_snap_to_char_boundaries() {
        let text = "aé中";
        assert_eq!(clamp_offset(text, 0), 0);
        assert_eq!(clamp_offset(text, 1), 1);
        assert_eq!(clamp_offset(text, 2), 1);
        assert_eq!(clamp_offset(text, 3), 3);
        assert_eq!(clamp_offset(text, 4), 3);
        assert_eq!(clamp_offset(text, 5), 3);
        assert_eq!(clamp_offset(text, 6), 6);
        assert_eq!(clamp_offset(text, 99), text.len());
    }

    fn pos(entry: usize, block: usize, offset: usize) -> BlockPos {
        BlockPos {
            entry,
            block,
            offset,
        }
    }

    #[test]
    fn selection_spans_blocks_and_orders_backwards_drags() {
        let selection = TextSelection {
            anchor: pos(2, 0, 2),
            focus: pos(0, 1, 1),
        };
        assert_eq!(selection_range_for(Some(&selection), 0, 0, "hello"), None);
        assert_eq!(
            selection_range_for(Some(&selection), 0, 1, "world"),
            Some(1..5)
        );
        assert_eq!(
            selection_range_for(Some(&selection), 1, 0, "middle"),
            Some(0..6)
        );
        assert_eq!(
            selection_range_for(Some(&selection), 2, 0, "tail"),
            Some(0..2)
        );
        assert_eq!(selection_range_for(Some(&selection), 3, 0, "after"), None);
    }

    #[test]
    fn an_empty_selection_covers_nothing() {
        let selection = TextSelection {
            anchor: pos(0, 0, 3),
            focus: pos(0, 0, 3),
        };
        assert_eq!(selection_range_for(Some(&selection), 0, 0, "hello"), None);
    }
}
