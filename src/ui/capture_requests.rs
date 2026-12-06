// Copyright 2025 Asher Buk
//
// SPDX-License-Identifier: Apache-2.0
//
// https://github.com/AshBuk/Shaya

//! Screenshots for agents: `shaya mcp` asks on the capture socket.
//!
//! The first request of a project asks the user in a small window above the
//! others: allow once, until Shaya restarts, or always for the project. An
//! allowed capture shows a short notice instead, so the screen is never taken
//! unnoticed. A request from another user is closed unanswered. When the client
//! goes away, as a cancelled call does, its question closes.

use super::layer_shell;
use super::store::Store;
use crate::core::capture::socket::{self, Reply, Request};
use crate::core::capture::{self, Screenshot};
use anyhow::{Result, anyhow, bail};
use futures_channel::oneshot;
use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Button, Label, Orientation, gio, glib};
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;
use std::time::Duration;

/// Longest side of the image an agent gets, in pixels
const LONG_EDGE: i32 = 1920;

/// How long the notice of a capture stays
const NOTICE_TIME: Duration = Duration::from_millis(2500);

/// Time for the compositor to take the question off the screen before the capture
const HIDE_DELAY: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy)]
enum Answer {
    Once,
    UntilRestart,
    Always,
    Deny,
    Timeout,
}

struct Requests {
    store: Store,
    /// Projects allowed until Shaya restarts
    allowed: RefCell<HashSet<i64>>,
    /// A question is on screen
    asking: Cell<bool>,
}

/// Serve the capture socket while `window` exists. Called after the
/// single-instance lock is taken, so a socket file left behind is stale.
pub fn serve(window: &impl IsA<gtk4::Widget>, store: Store) {
    let service = match listen() {
        Ok(service) => service,
        Err(e) => {
            tracing::error!("Agents cannot take screenshots: {e:#}");
            return;
        }
    };
    let requests = Rc::new(Requests {
        store,
        allowed: RefCell::default(),
        asking: Cell::new(false),
    });
    service.connect_incoming(move |_, connection, _| {
        let (requests, connection) = (requests.clone(), connection.clone());
        glib::spawn_future_local(async move {
            if let Err(e) = handle(&requests, &connection).await {
                tracing::warn!("Screenshot request failed: {e:#}");
            }
            let _ = connection.close_future(glib::Priority::DEFAULT).await;
        });
        true
    });
    service.start();
    window.connect_destroy(move |_| service.stop());
}

fn listen() -> Result<gio::SocketService> {
    let path = socket::path()?;
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let service = gio::SocketService::new();
    service.add_address(
        &gio::UnixSocketAddress::new(&path),
        gio::SocketType::Stream,
        gio::SocketProtocol::Default,
        None::<&glib::Object>,
    )?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    Ok(service)
}

async fn handle(requests: &Rc<Requests>, connection: &gio::SocketConnection) -> Result<()> {
    let user = connection.socket().credentials()?.unix_user()?;
    if user != nix::unistd::getuid().as_raw() {
        bail!("Refused a request from user {user}");
    }
    let input = connection.input_stream();
    let Some(line) = read_line(&input).await? else {
        return Ok(());
    };
    let reply = match serde_json::from_str::<Request>(&line) {
        Err(e) => Reply::Failed {
            error: format!("Unreadable request: {e}"),
        },
        Ok(request) if request.version != socket::VERSION => Reply::Failed {
            error: format!(
                "Shaya speaks capture protocol {}, the request {}. Restart the MCP client after updating Shaya.",
                socket::VERSION,
                request.version
            ),
        },
        Ok(request) => match unless_gone(&input, screenshot_for(requests.clone(), request)).await {
            Some(reply) => reply,
            None => return Ok(()),
        },
    };
    let mut line = serde_json::to_vec(&reply)?;
    line.push(b'\n');
    connection
        .output_stream()
        .write_all_future(line, glib::Priority::DEFAULT)
        .await
        .map_err(|(_, e)| e)?;
    Ok(())
}

/// One line without its end, `None` when the client closed first
async fn read_line(input: &gio::InputStream) -> Result<Option<String>> {
    let mut line = Vec::new();
    loop {
        let (buffer, read) = input
            .read_future(vec![0; 1024], glib::Priority::DEFAULT)
            .await
            .map_err(|(_, e)| e)?;
        if read == 0 {
            return Ok(None);
        }
        line.extend_from_slice(&buffer[..read]);
        if let Some(end) = line.iter().position(|&b| b == b'\n') {
            line.truncate(end);
            return Ok(Some(String::from_utf8(line)?));
        }
        if line.len() > socket::MAX_REQUEST {
            bail!("The request is longer than {} bytes", socket::MAX_REQUEST);
        }
    }
}

/// Run `work` until it ends or the client closes the connection, which is how
/// a cancelled call ends. `None` when the client went first; `work` is then
/// dropped, which closes its question or the desktop's screenshot dialog.
async fn unless_gone<T: 'static>(
    input: &gio::InputStream,
    work: impl Future<Output = T> + 'static,
) -> Option<T> {
    let (sender, receiver) = oneshot::channel();
    let sender = Rc::new(RefCell::new(Some(sender)));
    let finish = move |result: Option<T>| {
        if let Some(sender) = sender.borrow_mut().take() {
            let _ = sender.send(result);
        }
    };
    let work = glib::spawn_future_local({
        let finish = finish.clone();
        async move { finish(Some(work.await)) }
    });
    // The client sends nothing more; the read ends when it closes.
    let gone = glib::spawn_future_local({
        let input = input.clone();
        async move {
            let _ = input.read_future(vec![0; 1], glib::Priority::DEFAULT).await;
            finish(None);
        }
    });
    let result = receiver.await.ok().flatten();
    work.abort();
    gone.abort();
    result
}

/// Clears the question flag also when the request is dropped while it waits
struct Asking(Rc<Requests>);

impl Drop for Asking {
    fn drop(&mut self) {
        self.0.asking.set(false);
    }
}

async fn screenshot_for(requests: Rc<Requests>, request: Request) -> Reply {
    let project = match requests.store.projects() {
        Ok(projects) => projects.into_iter().find(|p| p.id == request.project),
        Err(e) => {
            return Reply::Failed {
                error: format!("{e:#}"),
            };
        }
    };
    let Some(project) = project else {
        return Reply::Failed {
            error: "The project no longer exists".to_owned(),
        };
    };
    let allowed = project.capture_access || requests.allowed.borrow().contains(&project.id);
    if !allowed {
        if requests.asking.get() {
            return Reply::Busy;
        }
        requests.asking.set(true);
        let asking = Asking(requests.clone());
        let answer = ask(&request.client, &project.name).await;
        drop(asking);
        match answer {
            Answer::Deny => return Reply::Denied,
            Answer::Timeout => return Reply::Timeout,
            Answer::Once => {}
            Answer::UntilRestart => {
                requests.allowed.borrow_mut().insert(project.id);
            }
            Answer::Always => {
                if let Err(e) = requests.store.allow_capture(project.id) {
                    tracing::error!("Failed to keep the screenshot permission: {e:#}");
                }
            }
        }
        glib::timeout_future(HIDE_DELAY).await;
    }
    match take().await {
        Ok(Some(screenshot)) => {
            if allowed {
                notice(&format!("Screenshot taken for {}", request.client));
            }
            Reply::Image {
                mime_type: screenshot.mime_type,
                data: screenshot.base64_data,
            }
        }
        Ok(None) => Reply::Denied,
        Err(e) => Reply::Failed {
            error: format!("{e:#}"),
        },
    }
}

/// The whole screen, scaled down, with no area to pick: the user has already
/// allowed it. `None` when the desktop's own permission dialog was declined.
/// That dialog comes only on the first capture, and a cancelled request does
/// not close it: xdg-desktop-portal 1.20 holds the lock its Close needs.
async fn take() -> Result<Option<Screenshot>> {
    let screenshot = if capture::requires_async_portal() {
        capture::take_screenshot_async(false).await?
    } else {
        Some(
            gio::spawn_blocking(capture::take_screenshot)
                .await
                .map_err(|_| anyhow!("The capture task failed"))??,
        )
    };
    let Some(screenshot) = screenshot else {
        return Ok(None);
    };
    gio::spawn_blocking(move || capture::shrink(screenshot, LONG_EDGE))
        .await
        .map_err(|_| anyhow!("The scaling task failed"))?
        .map(Some)
}

/// Ask the user until they answer or the time runs out
async fn ask(client: &str, project: &str) -> Answer {
    let (sender, receiver) = oneshot::channel();
    let sender = Rc::new(RefCell::new(Some(sender)));
    let answer = move |answer: Answer| {
        if let Some(sender) = sender.borrow_mut().take() {
            let _ = sender.send(answer);
        }
    };
    let _window = Closing(question(client, project, answer));
    match glib::future_with_timeout(socket::ANSWER_TIMEOUT, receiver).await {
        Ok(answer) => answer.unwrap_or(Answer::Deny),
        Err(_) => Answer::Timeout,
    }
}

/// Closes the question when it is answered or the request is dropped
struct Closing(gtk4::Window);

impl Drop for Closing {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// The question window. Closing it denies.
fn question(
    client: &str,
    project: &str,
    answer: impl Fn(Answer) + Clone + 'static,
) -> gtk4::Window {
    let content = GtkBox::new(Orientation::Vertical, 8);
    let title = Label::new(Some(&format!("Screenshot for {client}")));
    title.add_css_class("title-4");
    content.append(&title);
    let text = Label::new(Some(&format!(
        "{client} asks for a screenshot of your whole screen for the project {project}."
    )));
    text.set_wrap(true);
    text.set_max_width_chars(40);
    content.append(&text);

    let always = format!("Always Allow for {project}");
    let choices = [
        ("Allow Once", Answer::Once),
        ("Allow Until Shaya Restarts", Answer::UntilRestart),
        (always.as_str(), Answer::Always),
        ("Deny", Answer::Deny),
    ];
    for (label, choice) in choices {
        let button = Button::with_label(label);
        if matches!(choice, Answer::Once) {
            button.add_css_class("suggested-action");
        }
        let answer = answer.clone();
        button.connect_clicked(move |_| answer(choice));
        content.append(&button);
    }

    let window = popup(&content, true);
    window.connect_close_request(move |_| {
        answer(Answer::Deny);
        glib::Propagation::Proceed
    });
    window.present();
    window
}

/// A line at the top of the screen that takes no focus and goes away by itself
fn notice(text: &str) {
    let content = GtkBox::new(Orientation::Vertical, 0);
    content.append(&Label::new(Some(text)));
    let window = popup(&content, false);
    window.present();
    glib::timeout_add_local_once(NOTICE_TIME, move || window.close());
}

fn popup(content: &GtkBox, focus: bool) -> gtk4::Window {
    for class in ["shaya-surface", "floating", "shaya-popup"] {
        content.add_css_class(class);
    }
    let window = gtk4::Window::builder()
        .title("Shaya")
        .resizable(false)
        .css_classes(["shaya"])
        .child(content)
        .build();
    if layer_shell::init_popup(&window, focus) {
        window.add_css_class("overlay");
    }
    window
}
