//! Transaction control the user drives: the auto-commit switch, Commit,
//! Roll back, and savepoint undo.
//!
//! Statements run directly in the background on the profile's own session
//! (DBeaver-style) without modifying any SQL editor buffer, opening a Query
//! tab, or touching the active tab's results. Each statement still passes
//! `sql::classify` / `gate_run` and is written to the query history.

use super::*;
use crate::session::AutoCommitPrompt;

#[derive(Clone, Copy)]
enum TxControl {
    Begin,
    End {
        lone: bool,
        reopens: bool,
        since: usize,
        auto_after: bool,
        notice: &'static str,
    },
    RollbackToSavepoint {
        index: usize,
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
        let sent = self.run_tx_background(begin.to_string(), TxControl::Begin, cx);
        if !sent {
            self.note(
                format!("The {begin} was not sent, so auto-commit is still on."),
                cx,
            );
            return;
        }
        cx.notify();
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
        _: &mut Window,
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
        self.run_tx_background(rollback_sql, TxControl::RollbackToSavepoint { index }, cx);
        cx.notify();
    }

    /// Close the open transaction, and open the next one where the user has
    /// asked not to autocommit.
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
        let since = self
            .profile()
            .map_or(0, |profile| profile.transaction_statements.len());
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
        Some(self.run_tx_background(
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

    /// The Auto dialog's answer: end the open transaction with a plain
    /// `verb` (`COMMIT` or `ROLLBACK`) that opens no next one, then read Auto.
    pub(crate) fn end_transaction_for_auto(
        &mut self,
        verb: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let asked = self
            .profile_mut()
            .and_then(|profile| profile.session.auto_commit_prompt.take())
            .is_some();
        if !asked {
            return;
        }
        let Some(sent) = self.end_transaction(verb, false, true, cx) else {
            return;
        };
        if !sent {
            self.note(
                format!("The {verb} was not sent, so auto-commit is still off."),
                cx,
            );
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

    /// Run a transaction control statement directly in the background on the
    /// profile's own connection without editing any SQL buffer, opening a
    /// Query tab, or touching the active tab's query state/results.
    fn run_tx_background(&mut self, sql: String, kind: TxControl, cx: &mut Context<Self>) -> bool {
        let Some((id, generation, engine, connection, active_tab)) =
            self.profile().and_then(|profile| {
                Some((
                    profile.id.clone(),
                    profile.generation,
                    profile.config.engine(),
                    profile.connection()?.clone(),
                    profile.session.active,
                ))
            })
        else {
            self.note("The connection is not open.".into(), cx);
            return false;
        };
        if self
            .profile()
            .is_some_and(|profile| profile.tx_control_in_flight)
        {
            self.note(
                "A transaction control statement is already running.".into(),
                cx,
            );
            return false;
        }
        let verdict = sql::classify(engine, &sql);
        if self
            .profile()
            .and_then(|profile| self.gate_run(profile, active_tab, &verdict, false))
            .is_some()
        {
            self.note(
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
            if matches!(kind, TxControl::Begin) {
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
                if let Some(profile) = workspace.issued_to(&id, generation) {
                    profile.tx_control_in_flight = false;
                    if let Some(entry) = &history_entry {
                        let finished = match &result {
                            Ok(ran) => entry.succeeded(ran),
                            Err(err) => entry.failed(err, started.elapsed(), false),
                        };
                        let _ = store::append_history(&profile.id, &finished);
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
                        TxControl::Begin => match error {
                            None => {
                                profile.record_sent(&sql, Some(true));
                                profile.transaction_aborted = false;
                                profile.in_transaction = true;
                                profile.auto_commit = false;
                                profile.session.notice =
                                    Some("Transaction started (Manual).".into());
                            }
                            Some(err) => {
                                if !profile.connection_type.is_production()
                                    || crate::db::sent_nothing(err)
                                {
                                    profile.auto_commit = true;
                                }
                                if sent_at.is_some_and(|at| !profile.superseded(at)) {
                                    profile.in_transaction = false;
                                    profile.transaction_statements.clear();
                                    profile.transaction_entries.clear();
                                }
                                profile.session.notice = Some(err.message.clone());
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
                            if left_manual && profile.connection_type.is_production() {
                                profile.session.production_begin_attempted = false;
                            }
                            profile.session.notice = Some(match (error, commit_rolled_back) {
                                (Some(err), _) => err.message.clone(),
                                (None, true) => {
                                    "The transaction had failed, so the server rolled it back."
                                        .into()
                                }
                                (None, false) => notice.into(),
                            });
                        }
                        TxControl::RollbackToSavepoint { index } => match error {
                            None => {
                                let offset = profile
                                    .transaction_statements
                                    .len()
                                    .saturating_sub(profile.transaction_entries.len());
                                profile.transaction_entries.truncate(index);
                                profile
                                    .transaction_statements
                                    .truncate(index.saturating_add(offset));
                                if engine.failure_aborts_transaction() {
                                    profile.transaction_aborted = false;
                                }
                                profile.session.notice =
                                    Some(format!("Undid from #{}.", index + 1));
                            }
                            Some(err) => {
                                profile.session.notice = Some(err.message.clone());
                            }
                        },
                    }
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
