//! What the user sees.
//!
//! The inbox screen (step 9) runs on the main thread. Sync runs on its own
//! thread (`sync::runner`) with its own database connection; this screen
//! reads through a second, read-only one. Keyboard, mouse and sync messages
//! all arrive on one channel, so the screen sleeps until something happens.

pub mod app;
pub mod list;
pub mod reader;
pub mod setup;
pub mod sidebar;
pub mod status;
pub mod tabs;
pub mod terminal;
pub mod text;

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event};

use crate::store::Store;
use crate::sync::runner::{Control, SyncMsg, SyncStatus};
use app::{Action, App, Input, StoreSource};

/// Everything the screen waits for.
pub enum Msg {
    Input(Event),
    Sync(SyncMsg),
    /// The program was asked to end (SIGTERM, SIGHUP).
    Quit,
}

/// Sync messages are read at most this often, so a fast first download does
/// not redraw on every batch.
const REFRESH_EVERY: Duration = Duration::from_millis(100);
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
pub fn in_foreground() -> bool {
    // SAFETY: both calls only read numbers from the kernel.
    let (front, own) = unsafe { (libc::tcgetpgrp(libc::STDIN_FILENO), libc::getpgrp()) };
    front < 0 || front == own
}

/// Has the terminal on `fd` gone away (window closed, connection lost)?
pub fn terminal_hung_up(fd: std::os::fd::RawFd) -> bool {
    let mut poll = libc::pollfd {
        fd,
        events: 0,
        revents: 0,
    };
    // SAFETY: one valid `pollfd`, and no waiting.
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    ready > 0 && poll.revents & libc::POLLHUP != 0
}

/// Turns everything that would end or stop the program into a quit, so the
/// terminal is given back and the lock is freed: SIGTERM, SIGHUP (the window
/// was closed), SIGTSTP and SIGTTIN (suspend: a stopped program would keep the
/// lock), and a terminal that hung up without a signal (the keyboard library
/// would spin on it for ever). SIGTTOU is ignored, so giving the terminal
/// back can never stop the program. SIGSTOP cannot be caught.
///
/// The signals are caught when this returns.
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
                let [term, hup, tstp, ttin] = &mut signals[..] else {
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
                    () = hung_up => {}
                }
            });
            log::info!("ui: asked to end by a signal or a closed terminal");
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
}

/// Shows the inbox until the user quits. Gives the terminal back before it
/// returns, whatever happens.
pub fn run(args: ScreenArgs, rx: &Receiver<Msg>) -> Result<(), String> {
    let ScreenArgs {
        reader,
        account_id,
        address,
        downloaded,
        control,
        status,
        started,
    } = args;
    let src = StoreSource {
        store: &reader,
        account_id,
    };
    let mut app = App::new(&address, downloaded);
    app.set_status(status);
    app.refresh(&src);
    let mut screen =
        terminal::Screen::enter().map_err(|e| format!("Could not use the terminal: {e}"))?;
    let mut size = screen.size().map_err(|e| e.to_string())?;
    app.set_width(size.width);
    app.resize(size.height, &src);

    let mut pending = false;
    let mut last_refresh = Instant::now();
    let mut first_frame = true;
    loop {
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
                list::render(&app, area, frame.buffer_mut(), now, list::Zone::Local);
            })
            .map_err(|e| format!("Could not draw the screen: {e}"))?;
        if first_frame {
            first_frame = false;
            log::info!(
                "ui: first frame, rows={}, {} ms since start",
                app.total(),
                started.elapsed().as_millis()
            );
        }
        let wait = if pending {
            REFRESH_EVERY.saturating_sub(last_refresh.elapsed())
        } else {
            IDLE_WAKE
        };
        let first = match rx.recv_timeout(wait) {
            Ok(msg) => Some(msg),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Everything that is already waiting is handled before the next draw.
        for msg in first
            .into_iter()
            .chain(std::iter::from_fn(|| rx.try_recv().ok()))
        {
            match msg {
                Msg::Quit => {
                    control.quit();
                    return Ok(());
                }
                Msg::Input(Event::Key(key)) => {
                    match app.handle(Input::Key(key), Instant::now(), &src) {
                        Action::Quit => {
                            control.quit();
                            return Ok(());
                        }
                        Action::Retry => {
                            control.retry_now();
                            app.show_retry_hint();
                        }
                        Action::Open(url) => open_in_browser(&mut app, &url),
                        Action::None => {}
                    }
                }
                Msg::Input(Event::Mouse(mouse)) => {
                    if let Action::Open(url) = app.handle(Input::Mouse(mouse), Instant::now(), &src)
                    {
                        open_in_browser(&mut app, &url);
                    }
                }
                Msg::Input(_) => {}
                Msg::Sync(SyncMsg::Status(status)) => app.set_status(status),
                Msg::Sync(SyncMsg::Changed) => pending = true,
                Msg::Sync(SyncMsg::Ended) => {
                    if !control.is_quit() {
                        app.set_status(SyncStatus::Error(
                            "Syncing stopped unexpectedly. Quit and start the app again.".into(),
                        ));
                    }
                }
            }
        }
        if pending && last_refresh.elapsed() >= REFRESH_EVERY {
            app.refresh(&src);
            pending = false;
            last_refresh = Instant::now();
        }
    }
    control.quit();
    Ok(())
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
