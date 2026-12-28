//! Transaction control the user drives: the auto-commit switch, Commit,
//! Roll back, and savepoint undo.
//!
//! Statements run directly in the background on the profile's own session
//! (DBeaver-style) without modifying any SQL editor buffer, opening a Query
//! tab, or touching the active tab's results. Each statement still passes
//! `sql::classify` / `gate_run` and is written to the query history.

use super::*;
use crate::session::{AutoCommitPrompt, TxHistoryFilter, TxHistoryOrder};

#[derive(Clone, Copy)]
enum TxControl {
    Begin {
        preserve_notice: bool,
    },
    End {
        lone: bool,
        reopens: bool,
        since: usize,
        auto_after: bool,
        notice: &'static str,
    },
    RollbackToSavepoint {
        entry_id: u64,
    },
}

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
        _: &mut Window,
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
        if open {
            if let Some(profile) = self.profile_mut() {
                profile.auto_commit = false;
            }
            cx.notify();
            return;
        }
        let sent = self.run_tx_background_on(
            None,
            begin.to_string(),
            TxControl::Begin {
                preserve_notice: false,
            },
            cx,
        );
        if !sent {
            self.note(
                format!("The {begin} was not sent, so auto-commit is still on."),
                cx,
            );
            return;
        }
        cx.notify();
    }

    /// Retry starting Manual mode on a Production connection whose previous
    /// `BEGIN` failed.
    pub(crate) fn retry_production_manual(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut() {
            profile.session.production_begin_attempted = false;
        }
        self.toggle_auto_commit(&ToggleAutoCommit, window, cx);
    }

    pub(crate) fn commit_transaction(
        &mut self,
        _: &CommitTransaction,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_transaction("COMMIT", true, false, cx);
    }

    pub(crate) fn rollback_transaction(
        &mut self,
        _: &RollbackTransaction,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.end_transaction("ROLLBACK", true, false, cx);
    }

    /// Automatically open Manual commit mode on a connected Production profile
    /// whose engine supports cross-statement transactions. Called only from
    /// explicit lifecycle events (connect landing, activate, connection type
    /// change, manual end landing), never from `render()`.
    #[cfg(test)]
    pub(crate) fn ensure_production_manual(
        &mut self,
        preserve_notice: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.profile().map(|profile| profile.id.clone()) else {
            return;
        };
        self.ensure_production_manual_for(&id, preserve_notice, cx);
    }

    pub(crate) fn ensure_production_manual_for(
        &mut self,
        id: &str,
        preserve_notice: bool,
        cx: &mut Context<Self>,
    ) {
        let begin = self
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .and_then(|profile| {
                (profile.connection_type.is_production()
                    && profile.auto_commit
                    && !profile.in_transaction
                    && !profile.tx_control_in_flight
                    && !profile.own_session_running()
                    && !profile.session.production_begin_attempted
                    && profile.connection().is_some())
                .then(|| profile.config.engine().begins_transaction())
                .flatten()
            });
        let Some(begin) = begin else {
            return;
        };
        if let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) {
            profile.session.production_begin_attempted = true;
        }
        self.run_tx_background_on(
            Some(id),
            begin.to_string(),
            TxControl::Begin { preserve_notice },
            cx,
        );
    }

    pub(crate) fn toggle_tx_history(&mut self, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut() {
            profile.session.tx_history_open = !profile.session.tx_history_open;
            if !profile.session.tx_history_open {
                profile.session.tx_history_selected = None;
                profile.session.tx_history_error = None;
            }
        }
        cx.notify();
    }

    pub(crate) fn close_tx_history(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.profile_mut().is_some_and(|profile| {
            let was_open = profile.session.tx_history_open;
            profile.session.tx_history_open = false;
            profile.session.tx_history_selected = None;
            profile.session.tx_history_error = None;
            was_open
        });
        if open {
            self.refocus_front();
            cx.notify();
        }
        open
    }

    pub(crate) fn open_tx_history_for(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        let Some(index) = self
            .profiles
            .iter()
            .position(|profile| profile.id == profile_id)
        else {
            return;
        };
        if self.active != Some(index) {
            self.activate(index, cx);
        }
        if let Some(profile) = self.profiles.get_mut(index)
            && profile.in_transaction
        {
            profile.session.tx_history_open = true;
            profile.session.tx_history_error = None;
        }
        cx.notify();
    }

    pub(crate) fn select_tx_history_entry(&mut self, entry_id: u64, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut() {
            profile.session.tx_history_selected =
                (profile.session.tx_history_selected != Some(entry_id)).then_some(entry_id);
            profile.session.tx_history_error = None;
        }
        cx.notify();
    }

    pub(crate) fn set_tx_history_filter(
        &mut self,
        filter: TxHistoryFilter,
        cx: &mut Context<Self>,
    ) {
        if let Some(profile) = self.profile_mut() {
            profile.session.tx_history_filter = filter;
        }
        cx.notify();
    }

    pub(crate) fn set_tx_history_order(&mut self, order: TxHistoryOrder, cx: &mut Context<Self>) {
        if let Some(profile) = self.profile_mut() {
            profile.session.tx_history_order = order;
        }
        cx.notify();
    }

    pub(crate) fn copy_selected_tx_sql(&mut self, cx: &mut Context<Self>) {
        let sql = self.profile().and_then(|profile| {
            let id = profile.session.tx_history_selected?;
            profile
                .transaction_entries
                .iter()
                .find(|entry| entry.id == id)
                .map(|entry| entry.sql.clone())
        });
        if let Some(sql) = sql {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(sql));
            self.note("Copied statement to clipboard.".into(), cx);
        }
    }

    #[cfg(test)]
    pub(crate) fn rollback_to_transaction_entry(
        &mut self,
        index: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entry_id = self.profile().and_then(|profile| {
            profile
                .visible_transaction_entries()
                .nth(index)
                .map(|(_, entry)| entry.id)
        });
        let Some(entry_id) = entry_id else {
            self.note(
                "No savepoint is available for the selected statement.".into(),
                cx,
            );
            return;
        };
        self.rollback_to_transaction_entry_id(entry_id, cx);
    }

    pub(crate) fn rollback_to_transaction_entry_id(
        &mut self,
        entry_id: u64,
        cx: &mut Context<Self>,
    ) {
        let Some((engine, sp_name)) = self.profile().and_then(|profile| {
            let entry = profile
                .transaction_entries
                .iter()
                .find(|entry| entry.id == entry_id)?;
            let sp = entry.savepoint.clone()?;
            Some((profile.config.engine(), sp))
        }) else {
            let message = "No savepoint is available for the selected statement.".to_string();
            if let Some(profile) = self.profile_mut() {
                profile.session.tx_history_error = Some(message.clone());
            }
            self.note(message, cx);
            return;
        };
        let Some(rollback_sql) = engine.rollback_to_savepoint_sql(&sp_name) else {
            let message = format!("{} does not support savepoints.", engine.label());
            if let Some(profile) = self.profile_mut() {
                profile.session.tx_history_error = Some(message.clone());
            }
            self.note(message, cx);
            return;
        };
        if let Some(profile) = self.profile_mut() {
            profile.session.tx_history_error = None;
        }
        // Keep the dialog open while the rollback runs so a failure keeps the
        // user in Transaction History with the exact error visible.
        self.run_tx_background_on(
            None,
            rollback_sql,
            TxControl::RollbackToSavepoint { entry_id },
            cx,
        );
        cx.notify();
    }

    /// Close the open transaction on the front profile, and open the next one
    /// where the user has asked not to autocommit.
    ///
    /// Both go out as one submission so the session is never briefly
    /// autocommitting between them: a statement run in that gap would commit
    /// itself under a switch that reads "off". The Auto dialog's end is the
    /// only one that opens no next transaction (`reopen = false`).
    fn end_transaction(
        &mut self,
        verb: &str,
        reopen: bool,
        auto_after: bool,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let id = self.profile()?.id.clone();
        self.end_transaction_on(&id, verb, reopen, auto_after, cx)
    }

    fn end_transaction_on(
        &mut self,
        id: &str,
        verb: &str,
        reopen: bool,
        auto_after: bool,
        cx: &mut Context<Self>,
    ) -> Option<bool> {
        let (open, auto_commit, engine, failed, busy_session) = self
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .map(|profile| {
                (
                    profile.in_transaction,
                    profile.auto_commit,
                    profile.config.engine(),
                    profile.transaction_failed(),
                    profile.own_session_running(),
                )
            })?;
        if !open {
            self.note_on(id, "No transaction is open on this connection.".into(), cx);
            return None;
        }
        // The server would roll it back and answer as if it had committed.
        if verb == "COMMIT" && failed {
            self.note_on(
                id,
                "A statement failed inside the transaction, so it can only be rolled back.".into(),
                cx,
            );
            return None;
        }
        let begin = (reopen && !auto_commit)
            .then(|| engine.begins_transaction())
            .flatten();
        // Never race with any running statement on the session — whether the
        // end reopens a transaction or closes it for Auto.
        if busy_session {
            self.note_on(
                id,
                format!(
                    "A statement is still running on this connection, so the {verb} was not \
                     sent. Wait for it to finish, or cancel it, then try again."
                ),
                cx,
            );
            return Some(false);
        }
        let since = self
            .profiles
            .iter()
            .find(|profile| profile.id == id)
            .map_or(0, |profile| profile.transaction_entries.len());
        let statement = match begin {
            Some(begin) => format!("{verb};\n\n{begin};"),
            None => verb.to_string(),
        };
        let lone = sql::after_last_end(engine, &statement).is_empty();
        let notice = if verb == "COMMIT" {
            "Committed."
        } else {
            "Rolled back."
        };
        Some(self.run_tx_background_on(
            Some(id),
            statement,
            TxControl::End {
                lone,
                reopens: begin.is_some(),
                since,
                auto_after,
                notice,
            },
            cx,
        ))
    }

    /// Trigger a direct `ROLLBACK` on `profile_id` from the idle transaction
    /// warning banner, without switching tabs or modifying any buffer.
    pub(crate) fn rollback_idle_profile(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        self.end_transaction_on(profile_id, "ROLLBACK", true, false, cx);
    }

    pub(crate) fn commit_idle_profile(&mut self, profile_id: &str, cx: &mut Context<Self>) {
        self.end_transaction_on(profile_id, "COMMIT", true, false, cx);
    }

    fn note_on(&mut self, id: &str, message: String, cx: &mut Context<Self>) {
        if let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) {
            profile.session.notice = Some(message);
        }
        cx.notify();
    }

    /// The Auto dialog's answer: end the open transaction with a plain
    /// `verb` (`COMMIT` or `ROLLBACK`) that opens no next one, then read Auto.
    pub(crate) fn end_transaction_for_auto(
        &mut self,
        verb: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let has_prompt = self
            .profile()
            .is_some_and(|profile| profile.session.auto_commit_prompt.is_some());
        if !has_prompt {
            return;
        }
        match self.end_transaction(verb, false, true, cx) {
            Some(true) => {
                if let Some(profile) = self.profile_mut() {
                    profile.session.auto_commit_prompt = None;
                }
            }
            Some(false) | None => {
                let open = self.profile().is_some_and(|profile| profile.in_transaction);
                if !open {
                    if let Some(profile) = self.profile_mut() {
                        profile.session.auto_commit_prompt = None;
                    }
                } else if let Some(profile) = self.profile_mut() {
                    profile.session.notice = Some(match profile.session.notice.take() {
                        Some(existing) => {
                            format!(
                                "{existing} The {verb} was not sent, so auto-commit is still off."
                            )
                        }
                        None => {
                            format!("The {verb} was not sent, so auto-commit is still off.")
                        }
                    });
                }
            }
        }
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
            .filter(|profile| profile.any_uncommitted_work())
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

    /// Run a transaction control statement directly in the background on
    /// `target_id` (or the front profile when `None`) without editing any SQL
    /// buffer, opening a Query tab, or touching the active tab's results.
    fn run_tx_background_on(
        &mut self,
        target_id: Option<&str>,
        sql: String,
        kind: TxControl,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((id, generation, engine, connection, active_tab)) = (match target_id {
            Some(target) => self.profiles.iter().find(|profile| profile.id == target),
            None => self.profile(),
        })
        .and_then(|profile| {
            Some((
                profile.id.clone(),
                profile.generation,
                profile.config.engine(),
                profile.connection()?.clone(),
                profile.session.active,
            ))
        }) else {
            self.note("The connection is not open.".into(), cx);
            return false;
        };
        let (tx_busy, session_busy) = self
            .issued_to(&id, generation)
            .map_or((false, false), |profile| {
                (profile.tx_control_in_flight, profile.own_session_running())
            });
        if tx_busy {
            self.note_on(
                &id,
                "A transaction control statement is already running.".into(),
                cx,
            );
            return false;
        }
        if session_busy {
            self.note_on(
                &id,
                "A statement is still running on this connection. Wait for it to finish, \
                 or cancel it, then try again."
                    .into(),
                cx,
            );
            return false;
        }
        let verdict = sql::classify(engine, &sql);
        let blocked = self
            .profiles
            .iter()
            .find(|profile| profile.id == id && profile.generation == generation)
            .and_then(|profile| self.gate_run(profile, active_tab, &verdict, false))
            .is_some();
        if blocked {
            self.note_on(
                &id,
                "Transaction control was blocked by the connection's access mode.".into(),
                cx,
            );
            return false;
        }
        let history_entry = self.issued_to(&id, generation).map(|profile| {
            let entry = store::HistoryEntry::started(&sql);
            let _ = store::append_history(&profile.id, &entry);
            remember_statement(&mut profile.session.history, entry.clone());
            entry
        });
        self.mark_activity(&id, cx);
        if let Some(profile) = self.issued_to(&id, generation) {
            profile.tx_control_in_flight = true;
            if matches!(kind, TxControl::Begin { .. }) {
                profile.auto_commit = false;
            }
        }
        let sent_at = self
            .issued_to(&id, generation)
            .map(|profile| profile.transaction_sent());
        let cancel = CancelToken::default();
        let started = std::time::Instant::now();
        let run_sql = sql.clone();
        let work_connection = connection.clone();
        let job = spawn_blocking(cx.background_executor(), move || {
            let result = work_connection.query(&run_sql, &cancel, crate::db::Fetch::default());
            let lost = result.is_err() && work_connection.is_lost();
            (result, lost)
        });
        cx.notify();
        cx.spawn(async move |workspace, cx| {
            let (result, lost) = job.await;
            _ = workspace.update(cx, |workspace, cx| {
                let mut lost_conn = false;
                let mut finished_history = None;
                let mut rearm_tx_idle = false;
                if let Some(profile) = workspace.issued_to(&id, generation) {
                    profile.tx_control_in_flight = false;
                    if let Some(entry) = &history_entry {
                        let finished = match &result {
                            Ok(ran) => entry.succeeded(ran),
                            Err(err) => entry.failed(err, started.elapsed(), false),
                        };
                        let _ = store::append_history(&profile.id, &finished);
                        finished_history = Some(finished);
                    }
                    if lost {
                        lost_conn = true;
                        profile.drop_sessions();
                        profile.state = ProfileState::Failed(format!(
                            "Connection to {} was lost.",
                            profile.config.endpoint()
                        ));
                    }
                    let error = result.as_ref().err();
                    match kind {
                        TxControl::Begin { preserve_notice } => match error {
                            None => {
                                profile.record_sent(&sql, Some(true));
                                profile.transaction_aborted = false;
                                profile.in_transaction = true;
                                profile.auto_commit = false;
                                profile.tx_idle_warning = None;
                                if !preserve_notice {
                                    profile.session.notice =
                                        Some("Transaction started (Manual).".into());
                                }
                            }
                            Some(err) => {
                                if sent_at.is_some_and(|at| !profile.superseded(at)) {
                                    profile.reset_transaction_state();
                                    // Never show Manual as active while the
                                    // server is still autocommitting.
                                    profile.auto_commit = true;
                                }
                                if !preserve_notice || profile.session.notice.is_none() {
                                    profile.session.notice = Some(err.message.clone());
                                }
                            }
                        },
                        TxControl::End {
                            lone,
                            reopens,
                            since,
                            auto_after,
                            notice,
                        } => {
                            let commit_rolled_back = error.is_none()
                                && profile.transaction_failed()
                                && sql::last_end_commits(engine, &sql);
                            let outlived_end =
                                result.as_ref().is_ok_and(crate::db::transaction_still_open);
                            let left_manual = match reopens {
                                true => profile.reopen_landed(&sql, since, lost, error),
                                false => profile.end_landed(&sql, lone, lost, error),
                            };
                            if auto_after && error.is_none() && !outlived_end {
                                profile.auto_commit = true;
                            }
                            if reopens && error.is_none() && profile.has_uncommitted_entries() {
                                rearm_tx_idle = true;
                            }
                            if left_manual && profile.connection_type.is_production() {
                                profile.session.production_begin_attempted = false;
                            }
                            profile.session.notice = Some(match (error, commit_rolled_back) {
                                (Some(err), _) if left_manual => format!(
                                    "{} The transaction ended, so auto-commit is on again.",
                                    err.message
                                ),
                                (Some(err), _) => err.message.clone(),
                                (None, true) => {
                                    "The transaction had failed, so the server rolled it back."
                                        .into()
                                }
                                (None, false) => notice.into(),
                            });
                        }
                        TxControl::RollbackToSavepoint { entry_id } => match error {
                            None => {
                                let label = profile.truncate_from_tx_entry(entry_id).map_or_else(
                                    || "Undid selected statement.".to_string(),
                                    |number| format!("Undid from #{number}."),
                                );
                                if engine.failure_aborts_transaction() {
                                    profile.transaction_aborted = false;
                                }
                                profile.tx_idle_warning = None;
                                profile.session.tx_history_open = false;
                                profile.session.notice = Some(label);
                                rearm_tx_idle = profile.has_uncommitted_entries();
                            }
                            Some(err) => {
                                // Keep the dialog open so the user sees the
                                // failure right next to the statement list.
                                profile.session.tx_history_error = Some(err.message.clone());
                                profile.session.notice = Some(err.message.clone());
                            }
                        },
                    }
                }
                if let Some(finished) = finished_history {
                    workspace.remember_run(&id, finished);
                }
                if rearm_tx_idle {
                    workspace.mark_tx_activity(&id, cx);
                }
                if lost_conn {
                    workspace.refresh_explorer(&id, cx);
                }
                cx.notify();
            });
        })
        .detach();
        true
    }
}
