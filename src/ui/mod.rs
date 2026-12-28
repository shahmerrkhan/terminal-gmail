//! What the user sees.
//!
//! The inbox screen (step 9) runs on the main thread. Sync runs on its own
//! thread (`sync::runner`) with its own database connection; this screen
//! reads through a second one, which only writes the queue of changes. Keyboard, mouse and sync messages
//! all arrive on one channel, so the screen sleeps until something happens.

pub mod actions;
pub mod app;
pub mod attention;
pub mod compose;
pub mod edit;
pub mod filepick;
pub mod focus;
pub mod focus_rules;
pub mod held_index;
pub mod labels;
pub mod list;
pub mod loading;
pub mod onboarding;
pub mod outbox;
pub mod passes;
pub mod reader;
pub mod search;
pub mod settings;
pub mod setup;
pub mod sidebar;
pub mod status;
pub mod tabs;
pub mod terminal;
pub mod text;
pub mod trash;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event};
use ratatui::layout::Rect;

use crate::attachments::{TempCopies, content_matches, safe_ending};
use crate::secrets::AppPassword;
use crate::store::Store;
use crate::sync::attachments::{Event as FileEvent, Request};
use crate::sync::runner::{Control, SyncMsg, SyncStatus};
use crate::sync::trash::{Event as TrashEvent, Request as TrashRequest};
use app::{Action, App, Input, StoreSource};
use trash::TrashSource;

/// Everything the screen waits for.
pub enum Msg {
    Input(Event),
    Sync(SyncMsg),
    /// News from the attachment downloads.
    Attachment(FileEvent),
    /// News from the Trash thread.
    Trash(TrashEvent),
    /// The program was asked to end (SIGTERM, SIGHUP).
    Quit,
}

/// Sync messages are read at most this often, so a fast first download does
/// not redraw on every batch.
const REFRESH_EVERY: Duration = Duration::from_millis(100);
/// How often the database is looked at while changes wait to be sent.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// How often the background download's files are looked at.
const ATTENTION_EVERY: Duration = Duration::from_secs(5);
/// How often a running index build is looked at.
const INDEX_LOOK_EVERY: Duration = Duration::from_millis(250);
/// How often the focus list is looked at while it is being worked out.
const FOCUS_LOOK_EVERY: Duration = Duration::from_millis(100);
/// The screen wakes up once a minute anyway, so dates stay right.
const IDLE_WAKE: Duration = Duration::from_secs(60);

/// Reads the keyboard and the mouse on its own thread. It ends when the
/// screen is gone (the process exit also ends it, as it may be blocked in a
/// read). If the keyboard can no longer be read, the program ends.
pub fn spawn_input(tx: Sender<Msg>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("input".into())
        .spawn(move || {
            while let Ok(event) = event::read() {
                if tx.send(Msg::Input(event)).is_err() {
                    return;
                }
            }
            log::warn!("ui: the keyboard cannot be read, quitting");
            let _ = tx.send(Msg::Quit);
        })
        .map(|_| ())
}

/// Passes sync messages on to the screen's channel.
pub fn spawn_forwarder(from: Receiver<SyncMsg>, to: Sender<Msg>) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("forward".into())
        .spawn(move || {
            while let Ok(msg) = from.recv() {
                if to.send(Msg::Sync(msg)).is_err() {
                    break;
                }
            }
        })
        .map(|_| ())
}

/// Is this program in the foreground of the terminal on standard input?
/// `true` if that cannot be told.
#[cfg(unix)]
pub fn in_foreground() -> bool {
    // SAFETY: both calls only read numbers from the kernel.
    let (front, own) = unsafe { (libc::tcgetpgrp(libc::STDIN_FILENO), libc::getpgrp()) };
    front < 0 || front == own
}

/// Windows has no foreground process group: always `true`.
#[cfg(not(unix))]
pub fn in_foreground() -> bool {
    true
}

/// Has the terminal on `fd` gone away (window closed, connection lost)?
#[cfg(unix)]
pub fn terminal_hung_up(fd: std::os::fd::RawFd) -> bool {
    let mut poll = libc::pollfd {
        fd,
        // Ask for something: macOS reports nothing for an empty request, Linux
        // reports a hang-up regardless. Only the hang-up bit is looked at.
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid `pollfd`, and no waiting.
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0 && poll.revents & libc::POLLHUP != 0
}

/// Turns everything that would end or stop the program into a quit, so the
/// terminal is given back, the lock is freed and the copies of attachments
/// are removed: SIGTERM, SIGINT and SIGQUIT (from outside: the keys do not
/// send them on this screen), SIGHUP (the window
/// was closed), SIGTSTP and SIGTTIN (suspend: a stopped program would keep the
/// lock), and a terminal that hung up without a signal (the keyboard library
/// would spin on it for ever). SIGTTOU is ignored, so giving the terminal
/// back can never stop the program. SIGSTOP cannot be caught.
///
/// The signals are caught when this returns.
///
/// On Windows there are no such signals: Ctrl-C (which the screen normally
/// receives as a key) and the console close event end the program the same
/// way.
#[cfg(unix)]
pub fn spawn_signals(control: Control, to: Sender<Msg>) -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let mut signals = {
        let _inside = runtime.enter();
        [
            SignalKind::terminate(),
            SignalKind::hangup(),
            SignalKind::from_raw(libc::SIGTSTP),
            SignalKind::from_raw(libc::SIGTTIN),
            SignalKind::interrupt(),
            SignalKind::quit(),
        ]
        .into_iter()
        .map(signal)
        .collect::<std::io::Result<Vec<_>>>()?
    };
    // SAFETY: setting a signal to "ignore" installs no code of ours.
    unsafe { libc::signal(libc::SIGTTOU, libc::SIG_IGN) };
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            runtime.block_on(async {
                let [term, hup, tstp, ttin, int, quit] = &mut signals[..] else {
                    return;
                };
                let hung_up = async {
                    while !terminal_hung_up(libc::STDIN_FILENO) {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                };
                tokio::select! {
                    _ = term.recv() => {}
                    _ = hup.recv() => {}
                    _ = tstp.recv() => {}
                    _ = ttin.recv() => {}
                    _ = int.recv() => {}
                    _ = quit.recv() => {}
                    () = hung_up => {}
                }
            });
            log::info!("ui: asked to end by a signal or a closed terminal");
            control.quit();
            let _ = to.send(Msg::Quit);
        })
        .map(|_| ())
}

#[cfg(not(unix))]
pub fn spawn_signals(control: Control, to: Sender<Msg>) -> std::io::Result<()> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (mut int, mut brk, mut close, mut logoff, mut shutdown) = {
        let _inside = runtime.enter();
        (
            ctrl_c()?,
            ctrl_break()?,
            ctrl_close()?,
            ctrl_logoff()?,
            ctrl_shutdown()?,
        )
    };
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            runtime.block_on(async {
                tokio::select! {
                    _ = int.recv() => {}
                    _ = brk.recv() => {}
                    _ = close.recv() => {}
                    _ = logoff.recv() => {}
                    _ = shutdown.recv() => {}
                }
            });
            log::info!("ui: asked to end by a console event");
            control.quit();
            let _ = to.send(Msg::Quit);
        })
        .map(|_| ())
}

pub struct ScreenArgs {
    pub reader: Store,
    pub account_id: i64,
    pub address: String,
    /// The first download is finished.
    pub downloaded: bool,
    pub control: Control,
    /// Shown at the start (for example why nothing syncs).
    pub status: SyncStatus,
    pub started: Instant,
    /// Where the download thread takes its requests.
    pub downloads: Sender<Request>,
    /// The plain copies of this run: removed when the screen ends.
    pub copies: TempCopies,
    /// Where the Trash thread takes its requests.
    pub trash: Sender<TrashRequest>,
}

/// Why a saved attachment was not opened.
#[derive(Debug, PartialEq, Eq)]
pub enum OpenError {
    /// Not saved (or no longer in the list).
    Missing,
    /// A risky type: never written to disk.
    Risky,
    /// The bytes do not fit the name: never written to disk.
    NotAsNamed(String),
    /// The copy could not be written.
    Copy,
    /// The system viewer could not be started.
    Viewer,
}

/// Writes the plain copy of a saved attachment and hands it to `launch`.
/// Gives back where the copy is.
pub fn open_attachment(
    store: &Store,
    account_id: i64,
    copies: &mut TempCopies,
    message: u64,
    section: &str,
    launch: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<PathBuf, OpenError> {
    let read = |error: crate::store::StoreError| {
        log::error!("ui: could not read an attachment: {error}");
        OpenError::Missing
    };
    let list = store.attachments(account_id, message).map_err(read)?;
    let file = list
        .into_iter()
        .find(|a| a.file.section == section)
        .ok_or(OpenError::Missing)?
        .file;
    let ending = safe_ending(&file.name, &file.mime).ok_or(OpenError::Risky)?;
    let data = store
        .attachment_data(account_id, message, section)
        .map_err(read)?
        .ok_or(OpenError::Missing)?;
    if !content_matches(ending, &data) {
        return Err(OpenError::NotAsNamed(file.name));
    }
    let path = copies
        .write(message, section, ending, &data)
        .map_err(|error| {
            log::warn!("ui: could not write a copy: {:?}", error.kind());
            OpenError::Copy
        })?;
    launch(&path).map_err(|error| {
        log::warn!("ui: could not start the viewer: {:?}", error.kind());
        OpenError::Viewer
    })?;
    Ok(path)
}

/// What the loop needs to carry out what the screen asks for.
struct Carry<'a> {
    src: StoreSource<'a>,
    control: Control,
    downloads: Sender<Request>,
    copies: TempCopies,
}

impl Carry<'_> {
    /// `false`: quit.
    fn act(&mut self, app: &mut App, action: Action) -> bool {
        match action {
            Action::Quit => return false,
            Action::Retry => {
                self.control.retry_now();
                app.show_retry_hint();
            }
            Action::Open(url) => open_in_browser(app, &url),
            Action::Download {
                message,
                section,
                cancel,
            } => self.send(
                app,
                Request::Fetch {
                    message,
                    section,
                    cancel,
                },
            ),
            Action::OpenFile { message, section } => self.open(app, message, &section),
            Action::OutboxWake => self.control.wake_outbox(),
            Action::FetchForForward { message, section } => self.send(
                app,
                Request::Fetch {
                    message,
                    section,
                    cancel: crate::sync::attachments::Cancel::default(),
                },
            ),
            Action::None => {}
        }
        true
    }

    fn send(&mut self, app: &mut App, request: Request) {
        if self.downloads.send(request).is_err() {
            app.hint = Some("Downloads stopped. Quit and start the app again.".into());
        }
    }

    fn open(&mut self, app: &mut App, message: u64, section: &str) {
        let done = open_attachment(
            self.src.store,
            self.src.account_id,
            &mut self.copies,
            message,
            section,
            |path| open::that_detached(path),
        );
        app.hint = Some(match done {
            Ok(_) => "Opening...".into(),
            Err(OpenError::NotAsNamed(name)) => {
                app.hint = None;
                app.refuse_file(&name, Instant::now());
                return;
            }
            Err(OpenError::Missing) => "That attachment is not saved.".into(),
            Err(OpenError::Risky) => "This type of file is not opened here.".into(),
            Err(OpenError::Copy) => "Could not write a copy to open.".into(),
            Err(OpenError::Viewer) => "Could not open the file viewer.".into(),
        });
    }
}

/// What the screen is told besides [`ScreenArgs`].
#[derive(Default)]
pub struct Extras {
    /// Start with the loading page, until the newest mail is readable.
    pub loading: bool,
    /// Show the welcome page after the loading page (first run only).
    pub welcome: bool,
    /// The data folder: a small file here remembers that the welcome page
    /// was seen.
    pub data_dir: Option<PathBuf>,
    /// What the Settings page shows. Without it `S` does nothing.
    pub settings: Option<settings::Facts>,
    /// Tests a new app password with Gmail and saves it if it works.
    pub replace_password: Option<ReplaceFn>,
    /// Where the search index is held. Without it there is no index (tests,
    /// and anything that only shows the screen).
    pub search: Option<held_index::Setup>,
}

/// Tests an app password with Gmail and saves it. Runs on a helper thread.
pub type ReplaceFn = std::sync::Arc<dyn Fn(&AppPassword) -> Result<(), String> + Send + Sync>;

/// How the screen ended.
#[derive(Debug)]
pub enum Exit {
    Quit,
    /// The lock is to be changed: the window closes first, because the files
    /// cannot be changed while it has them open.
    Lock(crate::passlock::LockChange),
    /// A new app password was saved: open the window again so that every
    /// part uses it.
    Restart,
    /// `b` on the loading page: the person wants the download to go on in
    /// the background. The caller starts it after the sync thread has ended.
    Background,
}

/// The file that says the welcome page was seen.
pub const WELCOME_SEEN_FILE: &str = "onboarding.done";

/// What is in front: the inbox, or a page before it.
enum Front {
    Inbox,
    Loading(loading::Loading),
    Welcome,
    Settings(Box<settings::Settings>),
    FocusRules(focus_rules::FocusRules),
    Attention(attention::Kind),
}

/// Shows the inbox until the user quits. Gives the terminal back before it
/// returns, whatever happens.
pub fn run(args: ScreenArgs, rx: &Receiver<Msg>) -> Result<(), String> {
    run_with(args, Extras::default(), rx).map(|_| ())
}

/// [`run`] with the pages that come before the inbox on the first start.
pub fn run_with(args: ScreenArgs, extras: Extras, rx: &Receiver<Msg>) -> Result<Exit, String> {
    let ScreenArgs {
        reader,
        account_id,
        address,
        downloaded,
        control,
        status,
        started,
        downloads,
        copies,
        trash,
    } = args;
    // Dropped however this function ends, also by a panic: that removes the
    // copies.
    let mut carry = Carry {
        src: StoreSource {
            store: &reader,
            account_id,
        },
        control: control.clone(),
        downloads,
        copies,
    };
    let mut app = App::new(&address, downloaded);
    let welcome_file = extras.data_dir.as_ref().map(|d| d.join(WELCOME_SEEN_FILE));
    let show_welcome =
        extras.loading && extras.welcome && welcome_file.as_ref().is_some_and(|f| !f.exists());
    let mut front = if extras.loading {
        let mut page = loading::Loading::new();
        page.on_status(status.clone());
        Front::Loading(page)
    } else {
        Front::Inbox
    };
    let base = StoreSource {
        store: &reader,
        account_id,
    };
    // The search index: started once the inbox shows, then kept in step with
    // the database.
    let held: std::cell::RefCell<Option<held_index::HeldIndex>> = std::cell::RefCell::new(None);
    // Runs a search on the index. The query text goes nowhere but the
    // parser and the runner.
    let find = |text: &str, skip: usize, limit: usize| -> search::Reply {
        let held = held.borrow();
        let Some(held) = held.as_ref() else {
            return search::Reply::Off;
        };
        let Some(built) = held.built() else {
            return match held.percent() {
                Some(percent) => search::Reply::Building(percent),
                None => search::Reply::Off,
            };
        };
        let Ok(query) = crate::search::query::parse(text) else {
            return search::Reply::Unreadable;
        };
        let started = Instant::now();
        let now = chrono::Local::now().timestamp();
        match crate::search::run::run(&built.index, &reader, account_id, &query, now, skip, limit) {
            Ok(rows) => search::Reply::Rows {
                rows,
                took_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                unavailable: query.unavailable.first().map(|u| u.name()),
            },
            Err(error) => {
                log::error!("ui: could not search: {error}");
                search::Reply::Failed
            }
        }
    };
    // Answers for the Trash list, the search results and the focus list, and
    // for the database otherwise.
    let src = TrashSource::new(&base, app.trash())
        .with_search(app.results(), &find)
        .with_focus(app.focus());
    // Works out the focus list; started with the search index.
    let mut _focus_worker: Option<focus::Worker> = None;
    app.set_status(status);
    app.refresh(&src);
    let mut screen =
        terminal::Screen::enter().map_err(|e| format!("Could not use the terminal: {e}"))?;
    let mut size = screen.size().map_err(|e| e.to_string())?;
    app.set_width(size.width);
    app.resize(size.height, &src);

    let (replaced_tx, replaced_rx) = mpsc::channel::<Result<(), String>>();
    let data_dir = extras.data_dir.clone().unwrap_or_default();
    let mut banner: Option<attention::Kind> = None;
    let mut last_look: Option<Instant> = None;
    let mut pending = false;
    let mut last_refresh = Instant::now();
    let mut first_frame = true;
    let version = |store: &Store| store.data_version().unwrap_or_default();
    let mut seen_version = version(&reader);
    let mut was_waiting = false;
    let mut held_started = false;
    loop {
        if !held_started && matches!(front, Front::Inbox) {
            held_started = true;
            *held.borrow_mut() = extras.search.as_ref().map(|setup| {
                held_index::HeldIndex::start(
                    setup,
                    account_id,
                    crate::search::file::STRETCH_ROUNDS,
                    &reader,
                )
            });
            _focus_worker = extras.search.as_ref().map(|setup| {
                let (path, key) = (setup.db_path.clone(), setup.key.clone());
                focus::Worker::start(&app.focus(), account_id, move || {
                    Store::open_reader(&path, &key)
                })
            });
        }
        // The background download's files, now and then. The lock is the
        // truth; the file only tells what went wrong.
        if extras.data_dir.is_some()
            && matches!(front, Front::Inbox)
            && last_look.is_none_or(|at| at.elapsed() >= ATTENTION_EVERY)
        {
            banner = attention::look(&data_dir);
            last_look = Some(Instant::now());
        }
        let now_size = screen.size().map_err(|e| e.to_string())?;
        if now_size != size {
            size = now_size;
            app.set_width(size.width);
            app.resize(size.height, &src);
        }
        let now = chrono::Local::now().timestamp();
        screen
            .draw(|frame| {
                let area = frame.area();
                match &front {
                    Front::Inbox => match banner {
                        Some(kind) if area.height > 3 => {
                            let (top, rest) = (
                                Rect::new(area.x, area.y, area.width, 1),
                                Rect::new(area.x, area.y + 1, area.width, area.height - 1),
                            );
                            attention::render_banner(kind, top, frame.buffer_mut());
                            list::render(&app, rest, frame.buffer_mut(), now, list::Zone::Local);
                        }
                        _ => list::render(&app, area, frame.buffer_mut(), now, list::Zone::Local),
                    },
                    Front::Loading(page) => page.render(area, frame.buffer_mut()),
                    Front::Welcome => loading::render_welcome(area, frame.buffer_mut()),
                    Front::Settings(page) => page.render(area, frame.buffer_mut()),
                    Front::FocusRules(page) => page.render(area, frame.buffer_mut()),
                    Front::Attention(kind) => {
                        attention::render_dialog(*kind, area, frame.buffer_mut());
                    }
                }
            })
            .map_err(|e| format!("Could not draw the screen: {e}"))?;
        // What is looked at and passed over, for the focus view's habits.
        let drawn = matches!(front, Front::Inbox).then(|| {
            let line = u16::from(banner.is_some() && size.height > 3);
            size.height - line
        });
        app.tick_habits(Instant::now(), drawn, &src);
        if first_frame {
            first_frame = false;
            log::info!(
                "ui: first frame, rows={}, {} ms since start",
                app.total(),
                started.elapsed().as_millis()
            );
        }
        // While changes wait, another window may send them: look every
        // second.
        let waiting = reader
            .waiting_changes(account_id)
            .is_ok_and(|(count, _)| count > 0)
            || reader.outbox_counts(account_id).is_ok_and(|c| c.unsent > 0);
        let wait = if matches!(front, Front::Loading(_)) {
            REFRESH_EVERY
        } else if matches!(front, Front::Settings(_)) {
            Duration::from_millis(250)
        } else if pending {
            REFRESH_EVERY.saturating_sub(last_refresh.elapsed())
        } else if waiting {
            LOOK_EVERY
        } else {
            IDLE_WAKE
        };
        let wait = if extras.data_dir.is_some() {
            wait.min(ATTENTION_EVERY)
        } else {
            wait
        };
        // A running index build is looked at often enough to be noticed.
        let wait = if held
            .borrow()
            .as_ref()
            .is_some_and(held_index::HeldIndex::is_building)
        {
            wait.min(INDEX_LOOK_EVERY)
        } else {
            wait
        };
        let wait = if app.focus().is_busy() {
            wait.min(FOCUS_LOOK_EVERY)
        } else {
            wait
        };
        let wait = app
            .habits_wait(Instant::now())
            .map_or(wait, |habits| wait.min(habits));
        let first = match rx.recv_timeout(wait) {
            Ok(msg) => Some(msg),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if waiting || was_waiting {
            let now = version(&reader);
            pending |= now != seen_version;
            seen_version = now;
        }
        was_waiting = waiting;
        if let Some(held) = held.borrow_mut().as_mut() {
            held.tick(&reader);
        }
        app.tick_search(&src);
        app.tick_focus(&src);
        app.set_can_send(control.has_writer() && !control.is_refused());
        // Everything that is already waiting is handled before the next draw.
        for msg in first
            .into_iter()
            .chain(std::iter::from_fn(|| rx.try_recv().ok()))
        {
            match msg {
                Msg::Quit => {
                    app.save_passes(Instant::now(), &src);
                    control.quit();
                    return Ok(Exit::Quit);
                }
                Msg::Input(Event::Key(key)) if !matches!(front, Front::Inbox) => {
                    let ctrl = key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL);
                    let code = key.code;
                    if key.kind == crossterm::event::KeyEventKind::Release {
                        continue;
                    }
                    if ctrl && matches!(code, crossterm::event::KeyCode::Char('c' | 'd')) {
                        control.quit();
                        return Ok(Exit::Quit);
                    }
                    match &mut front {
                        Front::Loading(page) => {
                            if let crossterm::event::KeyCode::Char(c) = code {
                                match page.key(c) {
                                    loading::LoadKey::Background => {
                                        control.quit();
                                        return Ok(Exit::Background);
                                    }
                                    loading::LoadKey::Quit => {
                                        control.quit();
                                        return Ok(Exit::Quit);
                                    }
                                    loading::LoadKey::Retry => {
                                        let action =
                                            app.handle(Input::Key(key), Instant::now(), &src);
                                        carry.act(&mut app, action);
                                    }
                                    loading::LoadKey::None => {}
                                }
                            }
                        }
                        Front::Welcome => {
                            if code == crossterm::event::KeyCode::Enter {
                                if let Some(file) = &welcome_file {
                                    let _ = crate::background::write_private(file, b"seen");
                                }
                                front = Front::Inbox;
                            }
                        }
                        Front::Settings(page) => match page.handle_key(key, Instant::now()) {
                            settings::Effect::None => {}
                            settings::Effect::Close => {
                                front = Front::Inbox;
                            }
                            settings::Effect::Quit => {
                                control.quit();
                                return Ok(Exit::Quit);
                            }
                            settings::Effect::Lock(change) => {
                                control.quit();
                                return Ok(Exit::Lock(change));
                            }
                            settings::Effect::StartBackground => {
                                control.quit();
                                return Ok(Exit::Background);
                            }
                            settings::Effect::FocusRules => {
                                match focus_rules::FocusRules::open(&reader, account_id) {
                                    Ok(page) => front = Front::FocusRules(page),
                                    Err(error) => {
                                        log::error!("ui: could not read the rules: {error}");
                                        app.hint = Some("Could not read the focus rules.".into());
                                        front = Front::Inbox;
                                    }
                                }
                            }
                            settings::Effect::StopBackground => {
                                let line = crate::background::stop(
                                    &data_dir,
                                    crate::background::default_stop_wait(),
                                )
                                .unwrap_or_else(|e| e);
                                page.set_background_line(line);
                            }
                            settings::Effect::Replace(password) => match &extras.replace_password {
                                Some(replace) => {
                                    let replace = std::sync::Arc::clone(replace);
                                    let done = replaced_tx.clone();
                                    let started = std::thread::Builder::new()
                                        .name("replace-password".into())
                                        .spawn(move || {
                                            let _ = done.send(replace(&password));
                                        });
                                    if started.is_err() {
                                        page.on_replaced(Err("Could not start the test.".into()));
                                    }
                                }
                                None => page.on_replaced(Err(
                                    "A new app password cannot be set here.".into(),
                                )),
                            },
                        },
                        Front::FocusRules(page) => {
                            match page.handle_key(key, &reader, account_id) {
                                focus_rules::Outcome::Nothing => {}
                                // The focus list is worked out again.
                                focus_rules::Outcome::Changed => app.refresh(&src),
                                focus_rules::Outcome::Close => {
                                    front = match extras.settings.clone() {
                                        Some(facts) => {
                                            let line = crate::background::status(&data_dir);
                                            let page = settings::Settings::new(facts, line);
                                            Front::Settings(Box::new(page))
                                        }
                                        None => Front::Inbox,
                                    };
                                }
                            }
                        }
                        Front::Attention(kind) => match code {
                            crossterm::event::KeyCode::Char('p') if kind.offers_new_password() => {
                                if let Some(facts) = extras.settings.clone() {
                                    let line = crate::background::status(&data_dir);
                                    front = Front::Settings(Box::new(
                                        settings::Settings::replace_password_first(facts, line),
                                    ));
                                }
                            }
                            crossterm::event::KeyCode::Char('r') if kind.offers_restart() => {
                                control.quit();
                                return Ok(Exit::Background);
                            }
                            crossterm::event::KeyCode::Esc
                            | crossterm::event::KeyCode::Char('q') => {
                                front = Front::Inbox;
                                last_look = None;
                            }
                            _ => {}
                        },
                        Front::Inbox => {}
                    }
                }
                Msg::Input(Event::Key(key))
                    if key.code == crossterm::event::KeyCode::Char('A')
                        && !key
                            .modifiers
                            .contains(crossterm::event::KeyModifiers::CONTROL)
                        && key.kind != crossterm::event::KeyEventKind::Release
                        && app.is_plain_list()
                        && banner.is_some() =>
                {
                    if let Some(kind) = banner {
                        front = Front::Attention(kind);
                    }
                }
                Msg::Input(Event::Key(key))
                    if key.code == crossterm::event::KeyCode::Char('S')
                        && !key
                            .modifiers
                            .contains(crossterm::event::KeyModifiers::CONTROL)
                        && key.kind != crossterm::event::KeyEventKind::Release
                        && app.is_plain_list()
                        && extras.settings.is_some() =>
                {
                    if let Some(facts) = extras.settings.clone() {
                        let line = crate::background::status(&data_dir);
                        front = Front::Settings(Box::new(settings::Settings::new(facts, line)));
                    }
                }
                Msg::Input(Event::Key(key)) => {
                    let action = app.handle(Input::Key(key), Instant::now(), &src);
                    if !carry.act(&mut app, action) {
                        control.quit();
                        return Ok(Exit::Quit);
                    }
                }
                Msg::Input(Event::Mouse(mouse)) if !matches!(front, Front::Inbox) => {
                    let _ = mouse;
                }
                Msg::Input(Event::Mouse(mouse)) => {
                    let action = app.handle(Input::Mouse(mouse), Instant::now(), &src);
                    if !carry.act(&mut app, action) {
                        control.quit();
                        return Ok(Exit::Quit);
                    }
                }
                Msg::Attachment(event) => {
                    let now = chrono::Local::now().timestamp();
                    let action = app.on_attachment(event, now, &src);
                    carry.act(&mut app, action);
                }
                Msg::Trash(event) => app.on_trash(event, &src),
                Msg::Input(_) => {}
                Msg::Sync(SyncMsg::Status(status)) => {
                    if let Front::Loading(page) = &mut front {
                        page.on_status(status.clone());
                    }
                    app.set_status(status);
                }
                Msg::Sync(SyncMsg::Changed) => pending = true,
                Msg::Sync(SyncMsg::Restored(msgid)) => app.on_restored(msgid, &src),
                Msg::Sync(SyncMsg::Ended) => {
                    if !control.is_quit() {
                        app.set_status(SyncStatus::Error(
                            "Syncing stopped unexpectedly. Quit and start the app again.".into(),
                        ));
                    }
                }
            }
        }
        // The Settings page: hide a shown secret in time, and take the answer
        // of the app password test.
        if let Front::Settings(page) = &mut front {
            page.tick(Instant::now());
            if let Ok(result) = replaced_rx.try_recv() {
                let ok = result.is_ok();
                page.on_replaced(result);
                if ok {
                    control.quit();
                    return Ok(if page.then_background {
                        Exit::Background
                    } else {
                        Exit::Restart
                    });
                }
            }
        }
        // The loading page asks the database the inbox's own question. When
        // enough comes back, the page is done.
        if let Front::Loading(page) = &mut front {
            if (pending || !page.is_ready()) && last_refresh.elapsed() >= REFRESH_EVERY {
                page.on_inbox_count(reader.inbox_count(account_id).unwrap_or(0));
            }
            if page.is_ready() {
                app.refresh(&src);
                pending = false;
                last_refresh = Instant::now();
                front = if show_welcome {
                    Front::Welcome
                } else {
                    Front::Inbox
                };
            }
        }
        if pending && last_refresh.elapsed() >= REFRESH_EVERY {
            app.refresh(&src);
            pending = false;
            last_refresh = Instant::now();
        }
        for (message, section) in app.take_forward_downloads() {
            carry.act(&mut app, Action::FetchForForward { message, section });
        }
        for message in app.take_wanted_lists() {
            carry.send(&mut app, Request::List { message });
        }
        for request in app.take_trash_requests() {
            if trash.send(request).is_err() {
                app.hint = Some("Trash stopped. Quit and start the app again.".into());
            }
        }
    }
    app.save_passes(Instant::now(), &src);
    control.quit();
    Ok(Exit::Quit)
}

/// Hands an address to the system's browser (or mail program). The address
/// is never logged: it can name a person or carry a private token.
fn open_in_browser(app: &mut App, url: &str) {
    app.hint = Some(match open::that_detached(url) {
        Ok(()) => "Opening in your browser...".into(),
        Err(error) => {
            log::warn!("ui: could not open the browser: {:?}", error.kind());
            "Could not open the browser.".into()
        }
    });
}

/// The channel the screen listens on.
pub fn channel() -> (Sender<Msg>, Receiver<Msg>) {
    mpsc::channel()
}
