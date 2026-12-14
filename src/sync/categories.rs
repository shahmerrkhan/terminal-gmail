//! The inbox tabs (step 10), filled from Gmail's own search.
//!
//! `X-GM-RAW "in:inbox category:..."` returns UIDs only. Primary is whatever
//! the other four do not claim: Gmail's Primary search is not the same thing,
//! so it is not used. Read-only: nothing is written to Gmail.

use std::collections::{HashMap, HashSet};

use async_imap::Session;
use async_imap::imap_proto::{MailboxDatum, Response, Status};

use crate::imap::connect::Secure;
use crate::store::Store;
use crate::store::labels::Category;

use super::initial::SyncError;

/// A mail in more than one category goes to the first of these that has it.
/// This is the one place the order is set.
pub const PRIORITY: [Category; 4] = [
    Category::Promotions,
    Category::Social,
    Category::Updates,
    Category::Forums,
];

/// The word Gmail's search uses.
fn search_word(category: Category) -> &'static str {
    match category {
        Category::Primary => "primary",
        Category::Promotions => "promotions",
        Category::Social => "social",
        Category::Updates => "updates",
        Category::Forums => "forums",
    }
}

/// The tab of every UID that some search named.
fn assign(found: &HashMap<Category, Vec<u32>>) -> HashMap<u32, Category> {
    let mut out = HashMap::new();
    for category in PRIORITY {
        for uid in found.get(&category).into_iter().flatten() {
            out.entry(*uid).or_insert(category);
        }
    }
    out
}

/// One search. `None` if Gmail refused it, which is not the same as finding
/// nothing (the library's own search call cannot tell them apart). Sets
/// `pushed` if Gmail said something else in between: a change not to lose.
async fn search<S: Secure>(
    session: &mut Session<S>,
    category: Category,
    pushed: &mut bool,
) -> Result<Option<Vec<u32>>, SyncError> {
    let command = format!(
        "UID SEARCH X-GM-RAW \"in:inbox category:{}\"",
        search_word(category)
    );
    let id = session
        .run_command(&command)
        .await
        .map_err(|_| SyncError::Connection)?;
    let mut found = HashSet::new();
    loop {
        let Ok(Some(response)) = session.read_response().await else {
            return Err(SyncError::Connection);
        };
        match response.parsed() {
            Response::Done { tag, status, .. } if *tag == id => {
                return Ok(matches!(status, Status::Ok).then(|| found.into_iter().collect()));
            }
            Response::MailboxData(MailboxDatum::Search(uids)) => {
                found.extend(uids.iter().copied());
            }
            Response::MailboxData(MailboxDatum::Exists(_))
            | Response::Expunge(_)
            | Response::Fetch(..) => *pushed = true,
            _ => {}
        }
    }
}

/// Asks for all four categories and writes the tabs, only if every search
/// worked. All Mail must be the selected folder. Returns how many messages
/// moved, or `None` if a search was refused (the old tabs stay).
pub async fn refresh<S: Secure>(
    session: &mut Session<S>,
    store: &Store,
    account_id: i64,
    pushed: &mut bool,
) -> Result<Option<u32>, SyncError> {
    let mut found = HashMap::new();
    for category in PRIORITY {
        let Some(uids) = search(session, category, pushed).await? else {
            log::warn!("sync: a category search was refused; the tabs stay as they were");
            return Ok(None);
        };
        found.insert(category, uids);
    }
    let moved = store.save_categories(account_id, &assign(&found))?;
    log::info!("sync: tabs read, {moved} messages moved");
    Ok(Some(moved))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn categories_priority_picks_one_tab_for_a_mail_in_several() {
        let found = HashMap::from([
            (Category::Forums, vec![1, 2, 3, 4]),
            (Category::Updates, vec![1, 2, 3]),
            (Category::Social, vec![1, 2]),
            (Category::Promotions, vec![1]),
        ]);
        let tabs = assign(&found);
        assert_eq!(tabs[&1], Category::Promotions);
        assert_eq!(tabs[&2], Category::Social);
        assert_eq!(tabs[&3], Category::Updates);
        assert_eq!(tabs[&4], Category::Forums);
        assert_eq!(tabs.len(), 4);
    }
}
