//! A model switch the model asked for (`model__use`), run once the answer that asked for
//! it has ended.
//!
//! A turn takes its model client once, when it starts, so a switch in the middle of a turn
//! would stop the server the rest of that turn talks to. `model__use` only records the
//! request here; the daemon takes it when that session's turn ends (`take_for`), waits
//! until no turn holds the model, and switches through the keeper like `omakai model use`.
//! One request is kept at a time: a newer one replaces an older one that has not started.
//!
//! What happens next depends on where the conversation lives. At the desktop, a switch
//! that worked is followed by one turn in the same session, with the same origin and the
//! same asking, whose message is a note (`Outcome::follow_up_note`); one that failed
//! leaves a note that opens that session's next message. A channel's loop asks for the
//! outcome after its turn ends (`take_for_channel`) and starts the follow-up itself, as
//! a normal turn with the channel's own mode, or tells the chat what failed. A follow-up
//! turn may not ask for another switch (`refuses`), so switches never chain by themselves.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use tokio::sync::watch;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Pending {
    /// The session whose turn asked for it.
    pub session: String,
    pub recipe: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Outcome {
    /// The new model runs. `recipe` is its name as the status shows it.
    Switched { recipe: String },
    /// The switch did not happen or was rolled back; `running` is the model in use now.
    Failed { recipe: String, why: String, running: Option<String> },
}

impl Outcome {
    /// The message of the one follow-up turn, when there is one.
    pub fn follow_up_note(&self) -> Option<String> {
        match self {
            Outcome::Switched { recipe } => Some(format!(
                "[You are now running on {recipe}. Continue the user's request if anything is left; otherwise say in one line that you are now running on {recipe}.]"
            )),
            Outcome::Failed { .. } => None,
        }
    }

    /// What the person is told, in plain words.
    pub fn told(&self) -> String {
        match self {
            Outcome::Switched { recipe } => format!("Now running on {recipe}."),
            Outcome::Failed { recipe, why, running } => {
                let still = running.as_deref().map_or("No model is running now. Start one with: omakai model".to_string(), |r| format!("Still running on {r}."));
                format!("The switch to {recipe} did not work: {why} {still}")
            }
        }
    }
}

#[derive(Default)]
struct State {
    pending: Option<Pending>,
    /// Sessions whose next turn continues after a switch.
    follow_up_next: HashSet<String>,
    /// Sessions running such a turn now.
    in_follow_up: HashSet<String>,
    /// Switches a channel's loop waits on, by session.
    for_channels: HashMap<String, watch::Receiver<Option<Outcome>>>,
    /// What a failed switch left for a desktop session's next message.
    notes: HashMap<String, String>,
}

#[derive(Default)]
pub(crate) struct Switches {
    state: Mutex<State>,
}

impl Switches {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record a switch for when `session`'s turn ends. Returns the request it replaced.
    pub fn request(&self, session: &str, recipe: &str) -> Option<Pending> {
        self.state().pending.replace(Pending { session: session.to_string(), recipe: recipe.to_string() })
    }

    /// Whether `session` is running the turn that follows a switch, which may not ask for another.
    pub fn refuses(&self, session: &str) -> bool {
        self.state().in_follow_up.contains(session)
    }

    /// The switch `session`'s turn asked for, now that the turn has ended.
    pub fn take_for(&self, session: &str) -> Option<Pending> {
        let mut state = self.state();
        state.pending.take_if(|p| p.session == session)
    }

    /// A turn of `session` begins. Returns the note a failed switch left for it.
    pub fn begin_turn(&self, session: &str) -> Option<String> {
        let mut state = self.state();
        if state.follow_up_next.remove(session) {
            state.in_follow_up.insert(session.to_string());
        }
        state.notes.remove(session)
    }

    pub fn end_turn(&self, session: &str) {
        self.state().in_follow_up.remove(session);
    }

    /// The next turn of `session` is the one that follows a switch.
    pub fn expect_follow_up(&self, session: &str) {
        self.state().follow_up_next.insert(session.to_string());
    }

    /// The follow-up did not run: the next turn is an ordinary one.
    pub fn drop_follow_up(&self, session: &str) {
        self.state().follow_up_next.remove(session);
    }

    /// Leave what a failed switch said for `session`'s next message.
    pub fn leave_note(&self, session: &str, note: String) {
        self.state().notes.insert(session.to_string(), note);
    }

    /// A channel's loop will ask for this switch's outcome.
    pub fn wait_in_channel(&self, session: &str, outcome: watch::Receiver<Option<Outcome>>) {
        self.state().for_channels.insert(session.to_string(), outcome);
    }

    /// The switch a channel's turn in `session` asked for, to wait on. Taken once.
    pub fn take_for_channel(&self, session: &str) -> Option<watch::Receiver<Option<Outcome>>> {
        self.state().for_channels.remove(session)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_switch_waits_at_a_time_and_only_for_the_session_that_asked() {
        let s = Switches::default();
        assert_eq!(s.request("a", "small"), None);
        assert_eq!(s.request("b", "big"), Some(Pending { session: "a".into(), recipe: "small".into() }));
        assert_eq!(s.take_for("a"), None, "replaced by the newer request");
        assert_eq!(s.take_for("b"), Some(Pending { session: "b".into(), recipe: "big".into() }));
        assert_eq!(s.take_for("b"), None);
    }

    #[test]
    fn the_turn_after_a_switch_cannot_ask_for_another_and_only_that_one() {
        let s = Switches::default();
        s.expect_follow_up("a");
        assert!(!s.refuses("a"), "not before it begins");
        assert_eq!(s.begin_turn("a"), None);
        assert!(s.refuses("a") && !s.refuses("b"));
        s.end_turn("a");
        assert!(!s.refuses("a"));
        assert_eq!(s.begin_turn("a"), None);
        assert!(!s.refuses("a"), "the next turn is an ordinary one");
    }

    #[test]
    fn a_failed_switch_is_told_once_in_plain_words() {
        let s = Switches::default();
        let failed = Outcome::Failed { recipe: "big".into(), why: "it failed the tool-call check.".into(), running: Some("small".into()) };
        assert_eq!(failed.follow_up_note(), None);
        assert_eq!(failed.told(), "The switch to big did not work: it failed the tool-call check. Still running on small.");
        s.leave_note("a", failed.told());
        assert_eq!(s.begin_turn("a").as_deref(), Some(failed.told().as_str()));
        assert_eq!(s.begin_turn("a"), None);
        let ok = Outcome::Switched { recipe: "big".into() };
        assert!(ok.follow_up_note().unwrap().starts_with("[You are now running on big. Continue the user's request"));
    }
}
