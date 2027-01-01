//! `Engine`: an account's filters (`nimbra_core::filters`): what to do with new mail that
//! matches a search. New mail goes through them in `check_for_changes`, before it is told
//! about.

use nimbra_core::filters::{self, Filter};
use nimbra_core::mail::{self, View};
use nimbra_core::query::{Query, What};

use crate::engine::Engine;
use crate::error::Result;

/// The most messages `apply_filter` changes.
const APPLY_AT_MOST: usize = 5000;
/// The most messages `count_filter_matches` counts.
const COUNT_AT_MOST: usize = 500;

/// A filter, with what it does to a new message its search matches.
#[derive(Clone, Debug, Default, PartialEq, Eq, uniffi::Record)]
pub struct MailFilter {
    /// Empty for a new one: `save_filter` gives it its id.
    pub id: String,
    /// The search, as typed in the search field.
    pub query: String,
    /// Skip the inbox.
    #[uniffi(default = false)]
    pub archive: bool,
    #[uniffi(default = false)]
    pub mark_read: bool,
    #[uniffi(default = false)]
    pub star: bool,
    /// The labels to add, by id, where a message can have several (Gmail, JMAP).
    #[uniffi(default = [])]
    pub label_ids: Vec<String>,
    /// The folder to move to, by id, on an account whose mail is in one folder at a time
    /// (IMAP). It leaves the inbox.
    #[uniffi(default = None)]
    pub move_to: Option<String>,
    #[uniffi(default = false)]
    pub trash: bool,
    /// When it was made (ms since the epoch): mail from before is left as it is. Kept by
    /// the engine, whatever is given here.
    #[uniffi(default = 0)]
    pub made_ms: i64,
}

impl From<Filter> for MailFilter {
    fn from(filter: Filter) -> Self {
        MailFilter {
            id: filter.id,
            query: filter.query,
            archive: filter.archive,
            mark_read: filter.read,
            star: filter.star,
            label_ids: filter.labels,
            move_to: filter.move_to,
            trash: filter.trash,
            made_ms: filter.made_ms,
        }
    }
}

impl From<MailFilter> for Filter {
    fn from(filter: MailFilter) -> Self {
        Filter {
            id: filter.id,
            query: filter.query,
            archive: filter.archive,
            read: filter.mark_read,
            star: filter.star,
            labels: filter.label_ids,
            move_to: filter.move_to,
            trash: filter.trash,
            made_ms: filter.made_ms,
        }
    }
}

/// Why a filter cannot be saved (`Engine::filter_problem`), for the app to say in its
/// language.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum FilterProblem {
    /// Its words are no search (none, too long, or not understood).
    NotASearch,
    /// It has a word only Gmail's own search knows, which cannot be judged on this device.
    OnlyGmailKnows,
    /// Nothing in it tells some new mail from the rest: every message would match.
    MatchesEverything,
    /// It does nothing.
    NoAction,
    /// The account has as many filters as it keeps (200).
    TooMany,
}

fn problem_of(filter: &Filter) -> Option<FilterProblem> {
    let Ok(query) = Query::parse(&filter.query) else {
        return Some(FilterProblem::NotASearch);
    };
    if query.terms().any(|t| matches!(t.what, What::Gmail(_))) {
        return Some(FilterProblem::OnlyGmailKnows);
    }
    if filter.search().is_err() {
        return Some(FilterProblem::MatchesEverything);
    }
    (!filter.acts()).then_some(FilterProblem::NoAction)
}

/// The messages a search finds now, each its own row, at most `limit`: none the user wrote,
/// as with new mail. Blocking (network).
fn matching(client: &mail::Client, search: &str, limit: usize) -> anyhow::Result<Vec<String>> {
    let mut ids = Vec::new();
    let mut page: Option<String> = None;
    while ids.len() < limit {
        let (messages, next) =
            client.messages_page(View::Search, Some(search), 100, page.as_deref())?;
        ids.extend(
            messages
                .into_iter()
                .filter(|m| !m.labels.iter().any(|l| l == "SENT" || l == "DRAFT"))
                .map(|m| m.id)
                .filter(|id| mail::is_message_row(id)),
        );
        page = next;
        if page.is_none() {
            break;
        }
    }
    ids.truncate(limit);
    Ok(ids)
}

#[uniffi::export]
impl Engine {
    /// The account's filters, in order. Each device has its own: no server keeps them, and
    /// a settings backup carries them. Disk.
    pub fn filters(&self, account_id: String) -> Result<Vec<MailFilter>> {
        let open = self.connect(&account_id)?;
        let kept = filters::list(&open.store);
        Ok(kept.into_iter().map(Into::into).collect())
    }

    /// Why a filter cannot be saved as it is; `nil` when it can. For the editor, as it
    /// changes. Disk.
    pub fn filter_problem(
        &self,
        account_id: String,
        filter: MailFilter,
    ) -> Result<Option<FilterProblem>> {
        let open = self.connect(&account_id)?;
        let filter = Filter::from(filter);
        Ok(problem_of(&filter).or_else(|| {
            let kept = filters::list(&open.store);
            let new = !kept.iter().any(|f| f.id == filter.id);
            (new && kept.len() >= filters::MAX).then_some(FilterProblem::TooMany)
        }))
    }

    /// Saves a filter: over the one with its id, else as a new one at the end, for mail that
    /// comes from now on (`apply_filter` does it to mail already there). As it was kept: with
    /// its id, and without what does not go together (one that moves to Trash or a folder
    /// needs no Skip the inbox). One with a `filter_problem` is `invalid`. Disk.
    pub fn save_filter(&self, account_id: String, filter: MailFilter) -> Result<MailFilter> {
        let open = self.connect(&account_id)?;
        let saved = filters::save(&open.store, filter.into())
            .map_err(|why| crate::error::NimbraError::invalid(why.to_string()))?;
        Ok(saved.into())
    }

    /// Deletes a filter. What it did stays. Disk.
    pub fn delete_filter(&self, account_id: String, filter_id: String) -> Result<()> {
        let open = self.connect(&account_id)?;
        Ok(filters::delete(&open.store, &filter_id)?)
    }

    /// Moves a filter to `to` in the list (from 0). Every filter that matches applies; when
    /// two move a message, the first one's folder is where it goes. Disk.
    pub fn move_filter(&self, account_id: String, filter_id: String, to: u32) -> Result<()> {
        let open = self.connect(&account_id)?;
        Ok(filters::reorder(&open.store, &filter_id, to as usize)?)
    }

    /// How many messages a filter's search matches now, 500 at most (then say "500 or
    /// more"): never the user's own. Network.
    pub fn count_filter_matches(&self, account_id: String, query: String) -> Result<u32> {
        let open = self.connect(&account_id)?;
        let found = matching(&*open.client, query.trim(), COUNT_AT_MOST)?;
        Ok(found.len() as u32)
    }

    /// Does a saved filter to the messages that match it now ("also to mail already
    /// there"), the newest 5,000 at most, each message alone and never the rest of its
    /// conversation. How many it changed; an error when it matches some and none could be
    /// (offline, or its folder is gone). Network, and long for many messages: list the
    /// mailbox shown again after.
    pub fn apply_filter(&self, account_id: String, filter: MailFilter) -> Result<u32> {
        let open = self.connect(&account_id)?;
        let filter = filters::checked(filter.into())
            .map_err(|why| crate::error::NimbraError::invalid(why.to_string()))?;
        let ids = matching(&*open.client, &filter.query, APPLY_AT_MOST)?;
        let done = filters::apply_to(&*open.client, &open.store, &filter, &ids);
        if done == 0 && !ids.is_empty() {
            return Err(crate::error::NimbraError::Failed {
                message: "The filter could not be applied.".into(),
            });
        }
        if done > 0 {
            self.recount_inbox(&account_id, &open);
        }
        Ok(u32::try_from(done).unwrap_or(u32::MAX))
    }

    /// Filters what came while the app was closed and `check_for_changes` did not name: call
    /// it once for each account after the app opens, and after `let_sender_in`, whose mail
    /// was not filtered while it waited. How many conversations it changed: over 0, list the
    /// mailbox shown again. It also stars what came from starred senders. Network (nothing for an
    /// account without filters while no sender is starred).
    pub fn sweep_filters(&self, account_id: String) -> Result<u32> {
        let open = self.connect(&account_id)?;
        let changed = filters::sweep(&*open.client, &open.store);
        if changed > 0 {
            self.recount_inbox(&account_id, &open);
        }
        Ok(u32::try_from(changed).unwrap_or(u32::MAX))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::now_ms;
    use crate::engine::tests::{engine, fake_account};

    fn filter(query: &str) -> MailFilter {
        MailFilter {
            query: query.into(),
            star: true,
            ..Default::default()
        }
    }

    #[test]
    fn filters_are_kept_in_order_for_each_account() {
        // The backup's test counts every account's filters, and one is deleted here.
        let _held = crate::engine::locked(&crate::engine::tests::PREFERENCES);
        let engine = engine();
        let (id, _) = fake_account(&engine, "filters@example.org");
        let (other, _) = fake_account(&engine, "nofilters@example.org");
        let first = engine
            .save_filter(id.clone(), filter(" from:ana@example.com  invoice "))
            .unwrap();
        assert_eq!(first.query, "from:ana@example.com invoice");
        assert!(!first.id.is_empty() && first.made_ms > 0);
        let second = engine
            .save_filter(
                id.clone(),
                MailFilter {
                    archive: true,
                    trash: true,
                    ..filter("from:ads@example.com")
                },
            )
            .unwrap();
        assert!(second.trash && !second.archive, "Trash is enough");
        engine
            .move_filter(id.clone(), second.id.clone(), 0)
            .unwrap();
        assert_eq!(
            engine.filters(id.clone()).unwrap(),
            [second.clone(), first.clone()]
        );
        let changed = MailFilter {
            mark_read: true,
            ..first.clone()
        };
        assert_eq!(
            engine.save_filter(id.clone(), changed.clone()).unwrap(),
            changed
        );
        engine.delete_filter(id.clone(), second.id).unwrap();
        assert_eq!(engine.filters(id).unwrap(), [changed]);
        assert!(engine.filters(other).unwrap().is_empty());
    }

    #[test]
    fn a_filter_that_cannot_be_saved_says_why() {
        let engine = engine();
        let (id, _) = fake_account(&engine, "refuses@example.org");
        let why = |filter: MailFilter| engine.filter_problem(id.clone(), filter).unwrap();
        for (refused, problem) in [
            (filter(""), FilterProblem::NotASearch),
            (filter("category:social"), FilterProblem::OnlyGmailKnows),
            (filter("is:unread"), FilterProblem::MatchesEverything),
            (
                MailFilter {
                    star: false,
                    ..filter("from:ana@example.com")
                },
                FilterProblem::NoAction,
            ),
        ] {
            assert_eq!(why(refused.clone()), Some(problem), "{}", refused.query);
            assert!(engine.save_filter(id.clone(), refused).is_err());
        }
        assert_eq!(why(filter("from:ana@example.com")), None);
        assert_eq!(why(filter("list:news.example.com larger:5M")), None);
        let mut last = None;
        for n in 0..filters::MAX {
            let kept = engine.save_filter(id.clone(), filter(&format!("from:a{n}@example.com")));
            last = Some(kept.unwrap());
        }
        assert_eq!(
            why(filter("from:ana@example.com")),
            Some(FilterProblem::TooMany)
        );
        assert_eq!(why(last.unwrap()), None, "one kept can still change");
    }

    #[test]
    fn new_mail_is_filtered_and_what_was_there_only_when_asked() {
        let engine = engine();
        let (id, fake) = fake_account(&engine, "sorts@example.org");
        let at = now_ms();
        fake.add_message("before", "ana", &["INBOX", "UNREAD"], at - 86_400_000);
        let first = engine.check_for_changes(id.clone(), None).unwrap();
        let saved = engine
            .save_filter(
                id.clone(),
                MailFilter {
                    archive: true,
                    ..filter("from:ana@example.com")
                },
            )
            .unwrap();
        fake.add_message("after", "ana", &["INBOX", "UNREAD"], at + 60_000);
        *fake.changes.lock().unwrap() = nimbra_core::mail::Changes {
            latest: "9".into(),
            threads: vec!["after".into()],
            new_unread_inbox: vec!["after".into()],
            ..Default::default()
        };
        let news = engine
            .check_for_changes(id.clone(), Some(first.cursor))
            .unwrap();
        assert!(news.new_unread_inbox.is_empty(), "it skipped the inbox");
        let inbox = |thread: &str| fake.labels_of(thread).iter().any(|l| l == "INBOX");
        assert!(!inbox("after"));
        assert_eq!(engine.sweep_filters(id.clone()).unwrap(), 0);
        assert!(inbox("before"), "from before the filter");
        assert!(engine.apply_filter(id.clone(), saved).unwrap() > 0);
        assert!(!inbox("before"));
        assert!(engine.apply_filter(id, filter("is:unread")).is_err());
    }
    #[test]
    fn a_backup_carries_the_filters_and_adds_each_only_once() {
        // The settings are the shared engine's.
        let _held = crate::engine::locked(&crate::engine::tests::PREFERENCES);
        let engine = engine();
        let (id, _) = fake_account(&engine, "carries@example.org");
        let trash = MailFilter {
            trash: true,
            ..filter("from:ads@example.com")
        };
        for kept in [trash, filter("from:ana@example.com")] {
            engine.save_filter(id.clone(), kept).unwrap();
        }
        let file = engine.export_settings().unwrap();
        let first = engine.filters(id.clone()).unwrap().remove(0);
        engine.delete_filter(id.clone(), first.id).unwrap();
        let said = engine.review_settings_backup(file.clone()).unwrap();
        assert_eq!((said.filters, said.trash_filters), (1, 1));
        assert_eq!(engine.filters(id.clone()).unwrap().len(), 1, "only said");
        let done = engine.import_settings_backup(file.clone()).unwrap();
        assert_eq!((done.filters, done.filters_left_out), (1, 0));
        assert_eq!(engine.filters(id.clone()).unwrap().len(), 2);
        assert_eq!(engine.import_settings_backup(file).unwrap().filters, 0);
        assert_eq!(engine.filters(id).unwrap().len(), 2);
    }
}
