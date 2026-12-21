//! The search index, held by the screen. Only the screen process holds the
//! index and saves its file. It starts loading (or building) in the
//! background when the inbox shows, then follows the database: when
//! another connection (the background copy, the sync thread) writes, the new
//! mail is added to the index at the next look. Nothing here draws anything or
//! reads keys; the search bar is a later step. Nothing here logs mail text.

use std::path::PathBuf;

use crate::search::build::{self, BuildError, Built, Job, Progress};
use crate::search::file::{self, SearchKey};
use crate::secrets::DbKey;
use crate::store::Store;

/// What the screen needs to hold the index.
#[derive(Clone)]
pub struct Setup {
    /// The database, opened again on the build thread.
    pub db_path: PathBuf,
    pub key: DbKey,
    /// The saved index file (`search.idx`).
    pub file: PathBuf,
}

enum State {
    /// Could not be built; search stays off, nothing else is affected.
    Off,
    Building(Job),
    Ready(Box<Built>),
}

pub struct HeldIndex {
    state: State,
    account_id: i64,
    key: SearchKey,
    file: PathBuf,
    /// The database's change counter when last looked at.
    seen: Option<i64>,
    /// The database changed and the index has not caught up yet.
    changed: bool,
    /// The index has mail the saved file does not.
    unsaved: bool,
    progress: Progress,
}

fn kind(error: &BuildError) -> &'static str {
    match error {
        BuildError::Store(_) => "store",
        BuildError::Cancelled => "cancelled",
        BuildError::Failed => "failed",
    }
}

impl HeldIndex {
    /// Starts loading the saved file, or building once, on a thread of its
    /// own. `rounds` is the passphrase stretch (a small number in tests).
    pub fn start(setup: &Setup, account_id: i64, rounds: u32, reader: &Store) -> Self {
        let (db_path, db_key) = (setup.db_path.clone(), setup.key.clone());
        let job = build::start(
            move || Store::open_reader(&db_path, &db_key),
            account_id,
            Some((setup.file.clone(), SearchKey::derive(&setup.key, rounds))),
        );
        Self {
            state: State::Building(job),
            account_id,
            key: SearchKey::derive(&setup.key, rounds),
            file: setup.file.clone(),
            seen: reader.data_version().ok(),
            changed: false,
            unsaved: false,
            progress: Progress::default(),
        }
    }

    /// The index, once it is ready.
    pub fn built(&self) -> Option<&Built> {
        match &self.state {
            State::Ready(built) => Some(built),
            _ => None,
        }
    }

    /// How far the build has got, in whole percent, while it runs. A build
    /// that has not counted its mail yet is at 0.
    pub fn percent(&self) -> Option<u8> {
        let State::Building(job) = &self.state else {
            return None;
        };
        let (done, total) = job.progress().counts();
        let percent = (done.min(total) * 100)
            .checked_div(total)
            .unwrap_or(0)
            .min(99);
        Some(u8::try_from(percent).unwrap_or(99))
    }

    pub fn is_building(&self) -> bool {
        matches!(self.state, State::Building(_))
    }

    fn land(&mut self, result: Result<Built, BuildError>) {
        match result {
            Ok(built) => self.state = State::Ready(Box::new(built)),
            Err(error) => {
                log::warn!("search index not built: {}", kind(&error));
                self.state = State::Off;
            }
        }
    }

    /// One look, once per turn of the screen's loop: notes a change in the
    /// database, takes the finished build, and adds new mail to the index.
    /// Cheap when nothing changed.
    pub fn tick(&mut self, reader: &Store) {
        if let Ok(now) = reader.data_version()
            && self.seen != Some(now)
        {
            self.seen = Some(now);
            self.changed = true;
        }
        if matches!(&self.state, State::Building(job) if job.is_finished())
            && let State::Building(job) = std::mem::replace(&mut self.state, State::Off)
        {
            // The build saved the file itself when it was done.
            self.land(job.finish());
        }
        if self.changed
            && let State::Ready(built) = &mut self.state
        {
            self.changed = false;
            match build::reconcile(reader, self.account_id, built, &self.progress) {
                Ok(true) => self.unsaved = true,
                Ok(false) => {}
                Err(error) => {
                    // Look again at the next turn.
                    log::warn!("search index not updated: {}", kind(&error));
                    self.changed = true;
                }
            }
        }
    }

    /// Waits for the running build (tests wait on this event, not on time).
    #[cfg(test)]
    fn finish_build(&mut self) {
        if let State::Building(job) = std::mem::replace(&mut self.state, State::Off) {
            self.land(job.finish());
        }
    }
}

impl Drop for HeldIndex {
    /// However the screen ends: stop a running build, or save what the file
    /// does not have yet (under the file's lock).
    fn drop(&mut self) {
        match &self.state {
            State::Building(job) => job.progress().cancel(),
            State::Ready(built) if self.unsaved => {
                if let Err(error) = file::save(&self.file, &self.key, self.account_id, built) {
                    log::warn!("search index not saved: {}", error.kind());
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::file::TEST_ROUNDS;
    use crate::secrets::key_from_passphrase;
    use crate::store::messages::{NewMessage, body_state};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct Fixture {
        /// Writes, like the background copy.
        writer: Store,
        /// What the screen reads with.
        reader: Store,
        account: i64,
        setup: Setup,
    }

    fn fixture(name: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "tg-held-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = key_from_passphrase("test").unwrap();
        let db_path = dir.join("mail.db");
        let writer = Store::open(&db_path, &key).unwrap();
        let account = writer.add_account("me@example.test").unwrap();
        let reader = Store::open_reader(&db_path, &key).unwrap();
        Fixture {
            writer,
            reader,
            account,
            setup: Setup {
                db_path,
                key,
                file: dir.join("search.idx"),
            },
        }
    }

    impl Fixture {
        fn put(&self, id: u64, subject: &str) {
            self.writer
                .save_batch(
                    self.account,
                    &[NewMessage {
                        gm_msgid: id,
                        gm_thrid: id,
                        labels: "\\\\Inbox".into(),
                        internal_date: Some(1_600_000_000 + id as i64),
                        subject: subject.into(),
                        body_text: "text".into(),
                        body_state: body_state::COMPLETE,
                        ..NewMessage::default()
                    }],
                )
                .unwrap();
        }

        fn hold(&self) -> HeldIndex {
            HeldIndex::start(&self.setup, self.account, TEST_ROUNDS, &self.reader)
        }
    }

    fn found(held: &HeldIndex, word: &str) -> Vec<u64> {
        held.built().unwrap().index.word(word)
    }

    #[test]
    fn it_starts_building_and_holds_the_index() {
        let f = fixture("start");
        f.put(10, "Zebra");
        let mut held = f.hold();
        held.finish_build();
        assert!(!held.is_building());
        assert_eq!(found(&held, "zebra"), vec![10]);
    }

    #[test]
    fn new_mail_from_the_background_copy_appears_within_one_look() {
        let f = fixture("follow");
        f.put(10, "Zebra");
        let mut held = f.hold();
        held.finish_build();
        assert!(found(&held, "quartz").is_empty());

        f.put(20, "Quartz");
        held.tick(&f.reader);
        assert_eq!(found(&held, "quartz"), vec![20]);
        assert_eq!(found(&held, "zebra"), vec![10]);
    }

    #[test]
    fn mail_that_arrives_during_the_build_is_picked_up_after_it() {
        let f = fixture("during");
        f.put(10, "Zebra");
        let mut held = f.hold();
        f.put(20, "Quartz");
        held.finish_build();
        held.tick(&f.reader);
        assert_eq!(found(&held, "quartz"), vec![20]);
    }

    #[test]
    fn a_quiet_database_leaves_the_index_alone() {
        let f = fixture("quiet");
        f.put(10, "Zebra");
        let mut held = f.hold();
        held.finish_build();
        held.tick(&f.reader);
        assert!(!held.changed && !held.unsaved);
    }

    #[test]
    fn followed_mail_is_saved_when_the_screen_ends() {
        let f = fixture("save");
        f.put(10, "Zebra");
        let mut held = f.hold();
        held.finish_build();
        f.put(20, "Quartz");
        held.tick(&f.reader);
        drop(held);
        let key = SearchKey::derive(&f.setup.key, TEST_ROUNDS);
        let back = file::load(&f.setup.file, &key, f.account).unwrap();
        assert_eq!(back.index.word("quartz"), vec![20]);
    }
}
