//! Deciding when the screen has finished reacting to an action.
//!
//! The decision comes from comparing reads of the tree. An app's own idle
//! notifications aren't used: they report idle through a visible transition.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use crate::diff::{Difference, difference};
use crate::geometry::Fold;
use crate::tree::{ElementRef, Kind, UiTree};

/// How long to wait, and for what.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettlePolicy {
    /// How long the tree must stay the same. A new screen, an alert or
    /// another app is in it at its final place while it still slides in, and
    /// takes no touches until it is there.
    pub quiet: Duration,
    /// Over how many consecutive equal comparisons, since one slow read can
    /// outlast `quiet` by itself.
    pub equal_reads: u32,
    /// The pause between reads.
    pub interval: Duration,
    /// When to give up on a screen that keeps changing.
    pub limit: Duration,
    /// When to give up on a spinner that appeared since the action.
    pub busy_limit: Duration,
    /// How long an answer of the system's own may take to show, such as turning
    /// the device. The tree has nothing of its animation, during which the app
    /// ignores touches.
    pub transition: Duration,
    /// An element that has changed this often is noise, such as a clock.
    pub noisy_after: u32,
}

impl Default for SettlePolicy {
    fn default() -> Self {
        Self {
            quiet: Duration::from_millis(500),
            equal_reads: 3,
            interval: Duration::from_millis(30),
            limit: Duration::from_secs(3),
            busy_limit: Duration::from_secs(5),
            transition: Duration::from_millis(1200),
            noisy_after: 5,
        }
    }
}

/// Why waiting ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StopReason {
    /// The screen stopped changing, apart from any noisy elements.
    Settled,
    /// A spinner that appeared after the action is still there.
    StillBusy,
    /// The screen was still changing at the limit.
    LimitReached,
    /// The app stopped answering reads until the limit, so the last tree may
    /// be out of date.
    Unreadable,
    /// The caller interrupted the action, such as when the user took over.
    Interrupted,
}

/// Watches successive reads of the tree and says when to stop.
#[derive(Debug)]
pub struct Settler {
    policy: SettlePolicy,
    /// Spinners from before the action say nothing about it.
    old_spinners: HashSet<u32>,
    /// The process that was in front, when the system may be about to change
    /// it or turn the screen, and how long that may take.
    transition: Option<(i32, Duration)>,
    /// The fold state we wait to arrive on before settling, when it arrived,
    /// and how long the system ignores touches after switching screens.
    fold: Option<(Fold, Option<Duration>, Duration)>,
    started: Duration,
    same_since: Duration,
    equal: u32,
    last: Option<UiTree>,
    changes: HashMap<u32, u32>,
}

impl Settler {
    /// Starts at `now`, right after acting on the screen that `before` shows.
    pub fn new(policy: SettlePolicy, before: &UiTree, now: Duration) -> Self {
        Self {
            policy,
            old_spinners: spinners(before).map(|e| e.number).collect(),
            transition: None,
            fold: None,
            started: now,
            same_since: now,
            equal: 0,
            last: None,
            changes: HashMap::new(),
        }
    }

    /// Expects an answer of the system's own, which has come when another
    /// process than in `before` is in front, or else after `time`.
    pub fn expect_transition(mut self, before: &UiTree, time: Duration) -> Self {
        self.transition = Some((before.process, time));
        self
    }

    /// Expects the device to move to `target` screen and stay there for `time`
    /// while the system finishes switching.
    pub fn expect_fold(mut self, target: Fold, time: Duration) -> Self {
        self.fold = Some((target, None, time));
        self
    }

    /// Takes in a tree read at `now`. `Some` says to stop.
    pub fn observe(&mut self, tree: UiTree, now: Duration) -> Option<StopReason> {
        let same = match self.last.take() {
            // Time counts from the first read, however long it took.
            None => {
                self.same_since = now;
                true
            }
            Some(last) => {
                let same = self.compare(&last, &tree);
                self.equal = if same { self.equal + 1 } else { 0 };
                same
            }
        };
        if !same {
            self.same_since = now;
        }
        let busy = spinners(&tree).any(|e| !self.old_spinners.contains(&e.number));
        let elapsed = now - self.started;
        let waiting_fold = if let Some((target, switched_at, time)) = &mut self.fold {
            if tree.screen.fold == Some(*target) {
                let since = *switched_at.get_or_insert(now);
                now - since < *time
            } else {
                *switched_at = None;
                self.equal = 0;
                self.same_since = now;
                true
            }
        } else {
            false
        };
        let in_transition = waiting_fold
            || self
                .transition
                .is_some_and(|(process, time)| process == tree.process && elapsed < time);
        let closing = tree.closing;
        self.last = Some(tree);

        let quiet =
            now - self.same_since >= self.policy.quiet && self.equal >= self.policy.equal_reads;
        if busy {
            return (elapsed >= self.policy.busy_limit).then_some(StopReason::StillBusy);
        }
        if quiet && !in_transition && !closing {
            return Some(StopReason::Settled);
        }
        (elapsed >= self.policy.limit).then_some(StopReason::LimitReached)
    }

    /// Takes in a read that failed at `now`, as they do briefly while an app
    /// launches. `Some` says to stop.
    pub fn observe_failure(&mut self, now: Duration) -> Option<StopReason> {
        self.equal = 0;
        self.same_since = now;
        (now - self.started >= self.policy.limit).then_some(StopReason::Unreadable)
    }

    /// The last tree read, the elements in it that were ignored as noise and
    /// the spinners that appeared since the action.
    pub fn finish(self) -> Option<Settled> {
        let tree = self.last?;
        let pick = |keep: &dyn Fn(u32) -> bool| {
            tree.nodes
                .iter()
                .map(|n| n.element)
                .filter(|e| keep(e.number))
                .collect()
        };
        let noisy = pick(&|n| self.changes.get(&n) >= Some(&self.policy.noisy_after));
        let busy = spinners(&tree)
            .filter(|e| !self.old_spinners.contains(&e.number))
            .collect();
        Some(Settled { noisy, busy, tree })
    }

    /// Whether `tree` equals `last` apart from noise, counting changes.
    fn compare(&mut self, last: &UiTree, tree: &UiTree) -> bool {
        if last.process != tree.process || last.screen != tree.screen {
            return false;
        }
        let old: HashMap<u32, _> = last.nodes.iter().map(|n| (n.element.number, n)).collect();
        let new: HashSet<u32> = tree.nodes.iter().map(|n| n.element.number).collect();
        let arrived_or_changed = tree.nodes.iter().filter(|n| {
            old.get(&n.element.number)
                .is_none_or(|o| difference(o, n) != Difference::None)
        });
        let gone = last
            .nodes
            .iter()
            .filter(|n| !new.contains(&n.element.number));
        let mut same = true;
        for node in arrived_or_changed.chain(gone) {
            let count = self.changes.entry(node.element.number).or_default();
            *count += 1;
            same &= *count >= self.policy.noisy_after;
        }
        same
    }
}

/// How waiting ended.
#[derive(Clone, Debug)]
pub struct Settled {
    pub tree: UiTree,
    pub noisy: Vec<ElementRef>,
    pub busy: Vec<ElementRef>,
}

fn spinners(tree: &UiTree) -> impl Iterator<Item = ElementRef> {
    tree.nodes
        .iter()
        .filter(|n| n.kind == Kind::Spinner)
        .map(|n| n.element)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{node, tree};
    use crate::tree::Node;

    const STEP: Duration = Duration::from_millis(40);

    /// Reads what `script` gives for each time until told to stop.
    fn run(
        before: UiTree,
        script: impl Fn(u64) -> Option<UiTree>,
    ) -> (StopReason, u64, Option<Settled>) {
        let mut settler = Settler::new(SettlePolicy::default(), &before, Duration::ZERO);
        let mut now = Duration::ZERO;
        loop {
            now += STEP;
            let ms = now.as_millis() as u64;
            assert!(ms < 20_000, "never stopped");
            let stop = match script(ms) {
                Some(tree) => settler.observe(tree, now),
                None => settler.observe_failure(now),
            };
            if let Some(reason) = stop {
                return (reason, ms, settler.finish());
            }
        }
    }

    fn label(text: &str) -> Node {
        node(1, Kind::Text, text)
    }

    #[test]
    fn a_transition_restarts_the_quiet_time() {
        let (reason, ms, end) = run(tree([label("a")]), |ms| {
            let mut n = label("a");
            n.frame.as_mut().unwrap().x = ms.min(160) as f64;
            Some(tree([n]))
        });
        assert_eq!((reason, ms), (StopReason::Settled, 680));
        assert!(end.unwrap().noisy.is_empty());
    }

    #[test]
    fn slow_reads_do_not_settle_by_themselves() {
        let before = tree([label("a")]);
        let mut settler = Settler::new(SettlePolicy::default(), &before, Duration::ZERO);
        let second = Duration::from_millis(500);
        assert_eq!(settler.observe(before.clone(), second), None);
        assert_eq!(settler.observe(before.clone(), second * 2), None);
        assert_eq!(settler.observe(before.clone(), second * 3), None);
        assert_eq!(
            settler.observe(before, second * 4),
            Some(StopReason::Settled)
        );
    }

    #[test]
    fn a_spinner_from_before_does_not_hold_it_up() {
        let all = || tree([label("a"), node(9, Kind::Spinner, "spinner")]);
        assert_eq!(run(all(), |_| Some(all())).0, StopReason::Settled);
    }

    #[test]
    fn a_ticking_element_is_ignored_and_listed() {
        let ticking = |ms: u64| tree([label("still"), node(2, Kind::Text, &format!("tick {ms}"))]);
        let (reason, ms, end) = run(ticking(0), |ms| Some(ticking(ms)));
        assert_eq!((reason, ms), (StopReason::Settled, 720));
        let noisy: Vec<u32> = end.unwrap().noisy.iter().map(|e| e.number).collect();
        assert_eq!(noisy, [2]);
    }

    #[test]
    fn a_screen_that_never_stops_changing_reaches_the_limit() {
        let (reason, ms, _) = run(tree([]), |ms| {
            Some(tree([node(ms as u32, Kind::Text, "new")]))
        });
        assert_eq!((reason, ms), (StopReason::LimitReached, 3000));
    }

    #[test]
    fn failed_reads_are_waited_out_and_then_reported() {
        let (reason, ms, _) = run(tree([]), |ms| (ms > 400).then(|| tree([label("up")])));
        assert_eq!((reason, ms), (StopReason::Settled, 960));
        let (reason, ms, end) = run(tree([]), |_| None);
        assert_eq!((reason, ms), (StopReason::Unreadable, 3000));
        assert!(end.is_none());
    }

    #[test]
    fn fold_waits_for_the_other_screen_and_its_transition() {
        let mut closed = tree([label("a")]);
        closed.screen.fold = Some(Fold::Closed);
        let mut open = tree([label("a")]);
        open.screen.fold = Some(Fold::Open);

        let mut settler = Settler::new(SettlePolicy::default(), &closed, Duration::ZERO)
            .expect_fold(Fold::Open, Duration::from_millis(1200));
        let mut now = Duration::ZERO;
        let stop = loop {
            now += STEP;
            let next = if now.as_millis() < 600 {
                closed.clone()
            } else {
                open.clone()
            };
            if let Some(reason) = settler.observe(next, now) {
                break reason;
            }
        };
        assert_eq!(stop, StopReason::Settled);
        assert!(now >= Duration::from_millis(1800), "{now:?}");

        let mut settler = Settler::new(SettlePolicy::default(), &closed, Duration::ZERO)
            .expect_fold(Fold::Open, Duration::from_millis(1200));
        let mut now = Duration::ZERO;
        let stop = loop {
            now += STEP;
            if let Some(reason) = settler.observe(closed.clone(), now) {
                break reason;
            }
        };
        assert_eq!(stop, StopReason::LimitReached);
    }
}
