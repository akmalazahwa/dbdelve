//! Transaction control the user drives: the auto-commit switch, Commit and
//! Rollback.
//!
//! Every statement these send is written into the buffer first and runs from
//! there, the way a grid edit's batch does (`sql::appended_statement`). That
//! is the whole design: `AGENTS.md` hard rule 1 leaves no room for a `BEGIN`
//! dbdelve puts on the wire unseen, so the `BEGIN` goes where it can be read,
//! edited and undone, and what runs is what is on screen.

use super::*;
use crate::session::AutoCommitPrompt;

/// How the app goes once it may: what the quit question's Quit carries out.
/// A restart ends every session as a quit does, so it asks the same question.
#[derive(Clone, Debug, Default)]
pub(crate) enum Leaving {
    #[default]
    Quit,
    /// Into this install, or into the running one when `None`.
    Restart(Option<std::path::PathBuf>),
}

impl Leaving {
    /// Through the platform's quit either way, so buffers and profiles are
    /// written on the way out exactly as they are then.
    fn go(self, cx: &mut App) {
        match self {
            Self::Quit => cx.quit(),
            Self::Restart(install) => {
                update::before_restart();
                if let Some(install) = install {
                    cx.set_restart_path(install);
                }
                cx.restart();
            }
        }
    }
}

/// Answer a Quit no window takes, as the app menu sends it with the window
/// minimized or another app in front: the workspace's window comes forward
/// and asks as its own Quit does. Only an app with no workspace quits unasked.
pub(crate) fn answer_quit_from_app(cx: &mut App) {
    cx.on_action(|_: &Quit, cx: &mut App| quit_from_app(cx));
}

/// Deferred: a window being dispatched to cannot be read until its dispatch
/// ends, and would read as no workspace at all.
fn quit_from_app(cx: &mut App) {
    cx.defer(|cx| {
        let found = cx.windows().into_iter().find_map(|handle| {
            let root = handle.downcast::<gpui_component::Root>()?;
            let view = root.read(cx).ok()?.view().clone();
            Some((root, view.downcast::<Workspace>().ok()?))
        });
        let Some((root, workspace)) = found else {
            return cx.quit();
        };
        let asked = root.update(cx, |_, window, cx| {
            window.activate_window();
            workspace.update(cx, |workspace, cx| workspace.leave(Leaving::Quit, cx));
        });
        if asked.is_err() {
            cx.quit();
        }
    });
}

impl Workspace {
    /// Turn each statement committing on its own off or back on.
    ///
    /// Turning it off opens the transaction at once rather than waiting for
    /// the next statement: a switch that reads "off" while the session is
    /// still autocommitting is a lie for exactly as long as it takes to lose
    /// a row.
    ///
    /// Turning it back on while a transaction is open asks first, and sends
    /// nothing until the question is answered.
    pub(crate) fn toggle_auto_commit(
        &mut self,
        _: &ToggleAutoCommit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A prompt whose transaction ended under it draws nothing, and must
        // not come back for the next one.
        if let Some(profile) = self.profile_mut() {
            profile.session.auto_commit_prompt = None;
        }
        let Some((auto_commit, open, engine, is_production)) = self.profile().map(|profile| {
            (
                profile.auto_commit,
                profile.in_transaction,
                profile.config.engine(),
                profile.connection_type.is_production(),
            )
        }) else {
            return;
        };
        let Some(begin) = engine.begins_transaction() else {
            self.note(
                format!("{} has no transaction to hold open.", engine.label()),
                cx,
            );
            return;
        };

        if !auto_commit {
            if is_production {
                self.note(
                    "Production connections are locked to Manual commit.".into(),
                    cx,
                );
                return;
            }
            // Turning it back on has to end an open transaction to mean
            // anything, and dbdelve does not get to pick between committing
            // and discarding the user's work, so it asks. Refusing instead
            // left no way back: in Manual every Commit and Roll back opens
            // the next transaction at once.
            if open {
                if let Some(profile) = self.profile_mut() {
                    profile.session.auto_commit_prompt = Some(AutoCommitPrompt {
                        statements_shown: false,
                    });
                }
                cx.notify();
                return;
            }
            if let Some(profile) = self.profile_mut() {
                profile.auto_commit = true;
            }
            cx.notify();
            return;
        }

        // Manual only once its `BEGIN` is on its way: one refused before it
        // ran opened nothing, and a switch reading Manual over a session
        // still autocommitting would let the next write commit unasked.
        let sent = open || self.run_transaction_control(begin.to_string(), window, cx);
        if !sent {
            self.note(
                format!("The {begin} was not sent, so auto-commit is still on."),
                cx,
            );
            return;
        }
        let Some(profile) = self.profile_mut() else {
            return;
        };
        profile.auto_commit = false;
        if !open {
            profile.session.manual_after_begin = Some(profile.session.active);
        }
        cx.notify();
    }

    pub(crate) fn commit_transaction(
        &mut self,
        _: &CommitTransaction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_transaction("COMMIT", true, window, cx);
    }

    pub(crate) fn rollback_transaction(
        &mut self,
        _: &RollbackTransaction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_transaction("ROLLBACK", true, window, cx);
    }

    /// Automatically open Manual commit mode on a connected Production profile
    /// whose engine supports cross-statement transactions.
    pub(crate) fn ensure_production_manual(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let should_begin = self.profile().is_some_and(|profile| {
            profile.connection_type.is_production()
                && profile.auto_commit
                && !profile.in_transaction
                && !profile.session.production_begin_attempted
                && profile.connection().is_some()
                && profile.config.engine().begins_transaction().is_some()
        });
        if !should_begin {
            return;
        }
        if let Some(profile) = self.profile_mut() {
            profile.session.production_begin_attempted = true;
        }
        self.toggle_auto_commit(&ToggleAutoCommit, window, cx);
    }

    pub(crate) fn toggle_tx_history(&mut self, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut() {
            profile.session.tx_history_open = !profile.session.tx_history_open;
            if !profile.session.tx_history_open {
                profile.session.tx_history_selected = None;
            }
        }
        cx.notify();
    }

    pub(crate) fn select_tx_history_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut() {
            profile.session.tx_history_selected =
                (profile.session.tx_history_selected != Some(index)).then_some(index);
        }
        cx.notify();
    }

    pub(crate) fn rollback_to_transaction_entry(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((engine, sp_name)) = self.profile().and_then(|profile| {
            let entry = profile.transaction_entries.get(index)?;
            let sp = entry.savepoint.clone()?;
            Some((profile.config.engine(), sp))
        }) else {
            self.note(
                "No savepoint is available for the selected statement.".into(),
                cx,
            );
            return;
        };
        let Some(rollback_sql) = engine.rollback_to_savepoint_sql(&sp_name) else {
            self.note(
                format!("{} does not support savepoints.", engine.label()),
                cx,
            );
            return;
        };
        if let Some(profile) = self.profile_mut() {
            profile.session.tx_history_open = false;
            profile.session.tx_history_selected = None;
        }
        let sent = self.run_transaction_control(rollback_sql, window, cx);
        if sent
            && let Some(profile) = self.profile_mut()
            && let Some(tab) = profile.session.active_query_tab()
        {
            profile.session.pending_rollback_to = Some((Tab::Query(tab.id), index));
        }
        cx.notify();
    }

    /// Close the open transaction, and open the next one where the user has
    /// asked not to autocommit.
    ///
    /// Both go out as one submission so the session is never briefly
    /// autocommitting between them: a statement run in that gap would commit
    /// itself under a switch that reads "off". `sql::leaves` reads the pair
    /// and lands on the `BEGIN`, so `in_transaction` stays true across it. The
    /// Auto dialog's end is the only one that opens no next transaction, which
    /// is what `reopen` being false is for: it is the one end that leaves
    /// Manual.
    ///
    /// Whether the statement went to the run ([`Self::run_in_buffer`]), `None`
    /// where no transaction was open to end, which is said here.
    fn end_transaction(
        &mut self,
        verb: &str,
        reopen: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let (open, auto_commit, engine) = self.profile().map(|profile| {
            (
                profile.in_transaction,
                profile.auto_commit,
                profile.config.engine(),
            )
        })?;
        if !open {
            self.note("No transaction is open on this connection.".into(), cx);
            return None;
        }
        // The server would roll it back and answer as if it had committed.
        if verb == "COMMIT"
            && self
                .profile()
                .is_some_and(crate::session::Profile::transaction_failed)
        {
            self.note(
                "A statement failed inside the transaction, so it can only be rolled back.".into(),
                cx,
            );
            return None;
        }
        let begin = (reopen && !auto_commit)
            .then(|| engine.begins_transaction())
            .flatten();
        // A statement still out on the session may run after the pair, in
        // the transaction it opens: the pair waits for it, so the record of
        // that transaction is what ran in it.
        if begin.is_some() && self.profile().is_some_and(Profile::own_session_running) {
            self.note(
                format!(
                    "A statement is still running on this connection, so the {verb} was not \
                     sent. Wait for it to finish, or cancel it, then try again."
                ),
                cx,
            );
            return Some(false);
        }
        let statement = match begin {
            Some(begin) => format!("{verb};\n\n{begin};"),
            None => verb.to_string(),
        };
        Some(self.run_transaction_control(statement, window, cx))
    }

    /// The Auto dialog's answer: end the open transaction with a plain
    /// `verb` (`COMMIT` or `ROLLBACK`) that opens no next one, then read Auto.
    ///
    /// The switch flips last, and only once the statement has succeeded: the
    /// run's completion does it (`Session::auto_after_end`). A switch reading
    /// Auto over a transaction that is still open is wrong for as long as it
    /// takes to lose a row, the mirror of the reason Manual opens its `BEGIN`
    /// at once, and a `COMMIT` can fail and leave the transaction open.
    /// The end is read off the tab: running now and not before means the
    /// statement went to the run. `in_transaction` is marked only once it
    /// lands (`Profile::end_landed`), since a Cancel can still drop it unsent.
    pub(crate) fn end_transaction_for_auto(
        &mut self,
        verb: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let asked = self
            .profile_mut()
            .and_then(|profile| profile.session.auto_commit_prompt.take())
            .is_some();
        if !asked {
            return;
        }
        // Not `in_transaction` alone: it is also false when the transaction
        // ended between the dialog being drawn and the click, and arming
        // `auto_after_end` then would turn Auto on at the tab's next success.
        // A refusal there has said why already.
        let Some(sent) = self.end_transaction(verb, false, window, cx) else {
            return;
        };
        let Some(profile) = self.profile_mut() else {
            return;
        };
        if !sent {
            self.note(
                format!("The {verb} was not sent, so auto-commit is still off."),
                cx,
            );
            return;
        }
        profile.session.auto_after_end = Some(profile.session.active);
        cx.notify();
    }

    /// Close the Auto dialog and change nothing.
    pub(crate) fn cancel_auto_commit_prompt(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = self
            .profile_mut()
            .and_then(|profile| profile.session.auto_commit_prompt.take())
            .is_some();
        if cancelled {
            self.refocus_front();
            cx.notify();
        }
        cancelled
    }

    pub(crate) fn toggle_auto_commit_statements(&mut self, cx: &mut Context<Self>) {
        if let Some(prompt) = self
            .profile_mut()
            .and_then(|profile| profile.session.auto_commit_prompt.as_mut())
        {
            prompt.statements_shown = !prompt.statements_shown;
        }
        cx.notify();
    }

    /// Quit, unless a transaction is open that quitting would roll back: then
    /// ask first. Quit again, or its button, quits whatever is open.
    pub(crate) fn quit(&mut self, _: &Quit, _: &mut Window, cx: &mut Context<Self>) {
        self.leave(Leaving::Quit, cx);
    }

    /// Quit or restart, asking first as Quit does.
    pub(crate) fn leave(&mut self, leaving: Leaving, cx: &mut Context<Self>) {
        if self.may_quit(cx) {
            self.leaving = Leaving::Quit;
            leaving.go(cx);
        } else {
            self.leaving = leaving;
        }
    }

    /// Whether the app may go now: nothing a quit would roll back is open, or
    /// the user was asked and asked again. Otherwise the question goes up.
    pub(crate) fn may_quit(&mut self, cx: &mut Context<Self>) -> bool {
        if self.open_transactions().is_empty() {
            self.quit_prompt = false;
            return true;
        }
        if self.quit_prompt {
            return true;
        }
        self.quit_prompt = true;
        cx.notify();
        false
    }

    /// The connections a transaction of the user's is open on, by name.
    pub(crate) fn open_transactions(&self) -> Vec<&str> {
        self.profiles
            .iter()
            .filter(|profile| profile.any_transaction_open())
            .map(|profile| profile.name.as_str())
            .collect()
    }

    /// The quit question's Quit.
    pub(crate) fn confirm_quit(&mut self, cx: &mut Context<Self>) {
        self.quit_prompt = true;
        std::mem::take(&mut self.leaving).go(cx);
    }

    /// Close the quit question and keep going.
    pub(crate) fn cancel_quit(&mut self, cx: &mut Context<Self>) -> bool {
        let asked = std::mem::take(&mut self.quit_prompt);
        self.leaving = Leaving::Quit;
        if asked {
            self.refocus_front();
            cx.notify();
        }
        asked
    }

    /// Run transaction control directly on `Production` connections without
    /// appending SQL text to the editor buffer (`AGENTS.md` hard rule 1
    /// exception); elsewhere append it to the buffer first and run from there.
    fn run_transaction_control(
        &mut self,
        statement: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .profile()
            .is_some_and(|profile| profile.connection_type.is_production())
        {
            self.run_directly(statement, window, cx)
        } else {
            self.run_in_buffer(statement, window, cx)
        }
    }

    /// Execute a transaction control statement directly through
    /// `execute_and_then` without modifying the SQL editor buffer.
    fn run_directly(
        &mut self,
        statement: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .profile()
            .and_then(|profile| profile.session.active_query_tab())
            .is_none_or(|tab| tab.binding.is_some())
        {
            self.new_query(&NewQuery, window, cx);
        }
        let Some(tab) = self
            .profile()
            .and_then(|profile| profile.session.active_query_tab())
        else {
            return false;
        };
        let id = tab.id;
        let running = |workspace: &Self| {
            workspace
                .profile()
                .is_some_and(|profile| profile.session.running(Tab::Query(id)))
        };
        let was_running = running(self);
        self.execute_and_then(statement, Tab::Query(id), None, true, None, cx);
        !was_running && running(self)
    }

    /// Append `statement` to the buffer in front and run it from there.
    ///
    /// `recall_statement`'s shape, for its reasons: appended rather than
    /// swapped in, the cursor left on it because that is what `cmd+enter`
    /// reads, and a new buffer rather than whichever one happens to be behind
    /// an object tab. `keep_rows` because transaction control returns no rows
    /// and clearing the grid under it would look like the data went away.
    /// Never a tab bound to another database: it runs on that database's
    /// session, and the transaction these control is the profile's own.
    ///
    /// Whether `statement` went to the run: the tab it was put in running now
    /// and not before means it did, where a refusal has already said why it
    /// did not.
    fn run_in_buffer(
        &mut self,
        statement: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self
            .profile()
            .and_then(|profile| profile.session.active_query_tab())
            .is_none_or(|tab| tab.binding.is_some())
        {
            self.new_query(&NewQuery, window, cx);
        }
        let Some(tab) = self
            .profile()
            .and_then(|profile| profile.session.active_query_tab())
        else {
            return false;
        };
        let (id, editor) = (tab.id, tab.editor.clone());
        let running = |workspace: &Self| {
            workspace
                .profile()
                .is_some_and(|profile| profile.session.running(Tab::Query(id)))
        };
        let was_running = running(self);
        let text = editor.read(cx).value().to_string();
        let appended = appended_statement(self.engine(), &text, &statement);
        let line = appended
            .lines()
            .count()
            .saturating_sub(statement.lines().count()) as u32;
        editor.update(cx, |editor, cx| {
            queries::rewrite(editor, &appended, window, cx);
            editor.set_cursor_position(Position::new(line, 0), window, cx);
        });
        self.activate_tab(Tab::Query(id), window, cx);
        self.execute_and_then(statement, Tab::Query(id), None, true, None, cx);
        !was_running && running(self)
    }
}
