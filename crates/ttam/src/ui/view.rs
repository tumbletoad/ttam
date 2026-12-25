//! The view model: the grouped tree of rows, their display states and who owns a
//! resource.

use super::{
    QUIET_AFTER_MS,
    plain::lasted,
    table::model_text,
    text::{clean, plural, surface_text, tool_label},
    theme::Role,
    tree::{self, AgentRow},
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
};
use ttam_core::model::{
    Activity, Agent, EndedSession, Liveness, ProcessKey, Provider, ResourceUsage, Snapshot,
    TurnFailure, WaitingFor,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shown {
    Working,
    Waiting,
    Shell,
    Failed,
    Idle,
    Suspended,
    Quiet,
    Unknown,
}

impl From<Activity> for Shown {
    fn from(activity: Activity) -> Self {
        match activity {
            Activity::Working => Self::Working,
            Activity::Waiting => Self::Waiting,
            Activity::Shell => Self::Shell,
            Activity::Failed => Self::Failed,
            Activity::Idle => Self::Idle,
            Activity::Suspended => Self::Suspended,
            Activity::Unknown => Self::Unknown,
        }
    }
}

/// Whether a time is known and long ago.
fn is_long_ago(at: Option<u64>, at_ms: u64) -> bool {
    at.is_some_and(|at| at_ms.saturating_sub(at) >= QUIET_AFTER_MS)
}

/// The newest record of an agent: what it did, or a model call or output that
/// was counted. Unknown where what it did last is.
fn recorded_at(agent: &Agent) -> Option<u64> {
    let (last, usage) = (agent.last_activity_ms?, &agent.usage);
    let counted = usage.observed_at_ms.max(usage.context_observed_at_ms);
    counted.max(Some(last))
}

impl Shown {
    pub(super) fn of(agent: &Agent, at_ms: u64) -> Self {
        match agent.activity {
            // Display only: liveness and counts of verified rows never change.
            Activity::Working | Activity::Unknown
                if agent.liveness == Liveness::Reported
                    && is_long_ago(agent.last_activity_ms, at_ms) =>
            {
                Self::Quiet
            }
            activity => activity.into(),
        }
    }
    /// For an individual session, say what it asks of you where known.
    pub(super) fn label_for(self, agent: &Agent) -> &'static str {
        agent.waiting_for.map_or(self.label(), WaitingFor::label)
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Waiting => "waiting",
            Self::Shell => "shell",
            Self::Failed => "failed",
            Self::Idle => "idle",
            Self::Suspended => "suspended",
            Self::Quiet => "quiet",
            Self::Unknown => "unknown",
        }
    }
    pub(super) fn glyph(self) -> &'static str {
        match self {
            Self::Working => "⠹",
            Self::Waiting => "◆",
            Self::Shell => "❯",
            Self::Failed => "✗",
            Self::Idle => "○",
            Self::Suspended => "‖",
            Self::Quiet => "…",
            Self::Unknown => "?",
        }
    }
    pub(super) fn role(self) -> Role {
        match self {
            Self::Working => Role::Green,
            Self::Waiting => Role::Yellow,
            Self::Shell => Role::Accent,
            Self::Failed => Role::Red,
            Self::Idle => Role::Dim,
            Self::Suspended => Role::Purple,
            Self::Quiet => Role::Orange,
            Self::Unknown => Role::Shade,
        }
    }
    /// What one time in this state and several are called, where the session
    /// stands still in it until someone does something.
    pub(super) fn pause(self) -> Option<[&'static str; 2]> {
        match self {
            Self::Waiting => Some(["wait", "waits"]),
            Self::Failed => Some(["failed period", "failed periods"]),
            Self::Suspended => Some(["stop", "stops"]),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct GroupRow {
    pub(super) provider: Provider,
    pub(super) profile: String,
    pub(super) home_id: String,
    pub(super) sessions: usize,
    pub(super) subagents: usize,
    /// Processes that host several of this group's rows. The group's header
    /// line carries the first one; each further one gets a [`Row::Host`].
    pub(super) hosts: Vec<ProcessKey>,
}

#[derive(Clone, Debug)]
pub(super) enum Row {
    Group(GroupRow),
    /// A group's second or later shared host, on its own line under the
    /// group's header.
    Host(Provider, ProcessKey),
    Agent(AgentRow),
    Gap,
}

impl Row {
    pub(super) fn is_group(&self) -> bool {
        matches!(self, Self::Group(_))
    }
}

/// Where a row's process numbers come from.
#[derive(Clone, Copy)]
pub(super) enum Owned<'a> {
    /// The row alone owns its process.
    Own(Option<&'a ResourceUsage>),
    /// Several rows share one host; its numbers show once, on the group row.
    Hosted(ProcessKey),
    /// An in-process subagent of the row above.
    InParent,
}

/// The measurements and the process-owning rows they cover. A child
/// with its own process counts on that host. One running in its parent
/// adds neither a host nor a thread.
#[derive(Clone, Copy, Default)]
pub(super) struct Host<'a> {
    pub(super) usage: Option<&'a ResourceUsage>,
    pub(super) first: Option<&'a Agent>,
    pub(super) threads: usize,
}

pub(super) struct View<'a> {
    pub(super) s: &'a Snapshot,
    pub(super) rows: Vec<Row>,
    pub(super) shown: Vec<Shown>,
    /// Working, and silent like every agent below it, by agent index.
    pub(super) silent: Vec<bool>,
    parents: Vec<Option<usize>>,
    pub(super) hosts: HashMap<ProcessKey, Host<'a>>,
    surfaces: Vec<Option<Cow<'static, str>>>,
    /// Ancestors kept in the tree only to show where a match belongs.
    pub(super) parents_only: HashSet<usize>,
    words: Words,
    pub(super) agent_rows: usize,
    pub(super) at_ms: u64,
}

fn in_parent(agents: &[Agent], parents: &[Option<usize>], index: usize) -> bool {
    parents[index].is_some_and(|p| agents[p].owner == agents[index].owner)
}

impl<'a> View<'a> {
    pub(super) fn build(s: &'a Snapshot, filter: &str, at_ms: u64) -> Self {
        let words = Words::of(filter);
        let shown: Vec<Shown> = s.agents.iter().map(|a| Shown::of(a, at_ms)).collect();
        let parents = tree::parents(&s.agents);
        let recorded = |i: usize| recorded_at(&s.agents[i]);
        let heard = tree::with_ancestors(&parents, |i| !is_long_ago(recorded(i), at_ms));
        let silent = shown
            .iter()
            .zip(heard)
            .map(|(&shown, heard)| shown == Shown::Working && !heard)
            .collect();
        let mut hosts = HashMap::<ProcessKey, Host<'_>>::new();
        for resource in &s.resources {
            hosts.entry(resource.owner).or_default().usage = Some(resource);
        }
        for (index, agent) in s.agents.iter().enumerate() {
            if !in_parent(&s.agents, &parents, index) {
                let host = hosts.entry(agent.owner).or_default();
                host.first.get_or_insert(agent);
                host.threads += 1;
            }
        }
        let surfaces: Vec<_> = s
            .agents
            .iter()
            .map(|agent| surface_text(agent.surface.as_deref()))
            .collect();

        // A group per home, in the order of `homes`, where PLAN lists the
        // accounts. A home that is not listed follows its provider's listed
        // homes, by label.
        let listed: HashMap<&str, usize> = s
            .homes
            .iter()
            .enumerate()
            .map(|(at, home)| (home.id.as_str(), at))
            .collect();
        let mut by_home = HashMap::<&str, Vec<usize>>::new();
        for (index, agent) in s.agents.iter().enumerate() {
            by_home.entry(&agent.home_id).or_default().push(index);
        }
        let mut groups: Vec<Vec<usize>> = by_home.into_values().collect();
        groups.sort_by_cached_key(|members| {
            let agent = &s.agents[members[0]];
            (
                agent.provider.index(),
                listed
                    .get(agent.home_id.as_str())
                    .copied()
                    .unwrap_or(usize::MAX),
                agent.profile.as_str(),
                agent.home_id.as_str(),
            )
        });
        let sort_key = |&index: &usize| {
            (
                s.agents[index].started_at_ms.unwrap_or(u64::MAX),
                s.agents[index].id.as_str(),
            )
        };
        let mut rows = Vec::new();
        let filter = (!words.none()).then_some(|i: usize| {
            matches_filter(&s.agents[i], shown[i], &words, surfaces[i].as_deref())
        });
        let mut ordered = tree::Tree::new(&s.agents, &parents, filter);
        let mut agent_rows = 0;
        for mut members in groups {
            members.sort_by_key(sort_key);
            let tree = ordered.group(&members);
            if tree.is_empty() {
                continue;
            }
            let provider = s.agents[members[0]].provider;
            let profile = s.agents[members[0]].profile.clone();
            let sessions = tree.iter().filter(|a| a.depth == 0).count();
            let mut hosts: Vec<ProcessKey> = tree
                .iter()
                .map(|a| s.agents[a.index].owner)
                .filter(|owner| hosts.get(owner).is_some_and(|host| host.threads >= 2))
                .collect();
            hosts.sort();
            hosts.dedup();
            agent_rows += tree.len();
            let more_hosts: Vec<Row> = hosts
                .iter()
                .skip(1)
                .map(|&host| Row::Host(provider, host))
                .collect();
            rows.push(Row::Group(GroupRow {
                provider,
                profile,
                home_id: s.agents[members[0]].home_id.clone(),
                sessions,
                subagents: tree.len() - sessions,
                hosts,
            }));
            rows.extend(more_hosts);
            rows.extend(tree.into_iter().map(Row::Agent));
        }
        Self {
            s,
            rows,
            shown,
            silent,
            parents,
            hosts,
            surfaces,
            parents_only: ordered.parents_only,
            words,
            agent_rows,
            at_ms,
        }
    }

    pub(super) fn is_root(&self, index: usize) -> bool {
        self.parents[index].is_none()
    }

    pub(super) fn surface(&self, index: usize) -> Option<&str> {
        self.surfaces[index].as_deref()
    }

    /// The table and --once omit a repeated tag. DETAILS and filtering still
    /// use the child's own label, even when its parent is in another home.
    pub(super) fn row_surface(&self, index: usize) -> Option<&str> {
        let own = self.surface(index)?;
        let parent = self.parents[index].and_then(|p| self.surface(p));
        (parent != Some(own)).then_some(own)
    }

    /// Ended sessions have no current row, PID, branch or model to search.
    pub(super) fn matches_ended(&self, session: &EndedSession) -> bool {
        self.words.all_in(&[
            &session.name,
            session.provider.label(),
            session.project.as_deref().unwrap_or_default(),
            session.worktree_of.as_deref().unwrap_or_default(),
            "▼ ended",
        ])
    }

    /// Only direct matches are selectable. A visible ancestor may own
    /// other work and can be selected again after clearing the filter.
    pub(super) fn selectable_agents(&self) -> impl DoubleEndedIterator<Item = (usize, &AgentRow)> {
        self.rows
            .iter()
            .enumerate()
            .filter_map(|(pos, row)| match row {
                Row::Agent(a) if !self.parents_only.contains(&a.index) => Some((pos, a)),
                _ => None,
            })
    }

    pub(super) fn selectable(&self) -> impl DoubleEndedIterator<Item = (usize, &'a str)> {
        self.selectable_agents()
            .map(|(pos, a)| (pos, self.s.agents[a.index].id.as_str()))
    }

    pub(super) fn match_count(&self) -> usize {
        self.agent_rows - self.parents_only.len()
    }

    /// The state whose rows `w` goes to: those that wait for you, or where
    /// none does, those that failed.
    pub(super) fn calling(&self) -> Option<Shown> {
        [Shown::Waiting, Shown::Failed]
            .into_iter()
            .find(|&shown| self.shown_as(shown).next().is_some())
    }

    /// The selectable rows shown as `shown`, in the table's order.
    pub(super) fn shown_as(&self, shown: Shown) -> impl Iterator<Item = (usize, &'a str)> {
        self.selectable_agents()
            .filter(move |(_, a)| self.shown[a.index] == shown)
            .map(|(pos, a)| (pos, self.s.agents[a.index].id.as_str()))
    }

    // Abbreviate the count first. A shorter prefix can buy a little
    // more room for the parent count before we have to drop it.
    pub(super) fn filter_count(&self, preferred: usize, available: usize) -> String {
        let parents = self.parents_only.len();
        let hits = self.match_count();
        let total = self.s.agents.len();
        let extra = if parents > 0 {
            format!(" + {}", plural(parents, "parent", "parents"))
        } else {
            String::new()
        };
        let full = format!("{hits} of {total}{extra}");
        if full.len() <= preferred {
            return full;
        }
        let short = format!("{hits}/{total}");
        if short.len() + extra.len() <= available {
            format!("{short}{extra}")
        } else {
            short
        }
    }

    #[cfg(test)]
    pub(super) fn selected_row(&self, id: Option<&String>) -> Option<usize> {
        let id = id?;
        self.rows
            .iter()
            .position(|row| matches!(row, Row::Agent(a) if &self.s.agents[a.index].id == id))
    }

    pub(super) fn groups(&self) -> usize {
        self.rows.iter().filter(|row| row.is_group()).count()
    }

    pub(super) fn host(&self, key: ProcessKey) -> Host<'a> {
        self.hosts.get(&key).copied().unwrap_or_default()
    }

    /// How long the row has been in a state that STATE dates: a turn, a wait
    /// for you or a command. LAST ACTIVITY dates the others.
    pub(super) fn state_age(&self, index: usize) -> Option<u64> {
        matches!(
            self.shown[index],
            Shown::Working | Shown::Waiting | Shown::Shell
        )
        .then(|| lasted(self.s, &self.s.agents[index], self.at_ms))
        .flatten()
    }

    pub(super) fn owned(&self, index: usize) -> Owned<'a> {
        let agent = &self.s.agents[index];
        let host = self.host(agent.owner);
        if in_parent(&self.s.agents, &self.parents, index) {
            Owned::InParent
        } else if host.threads >= 2 {
            Owned::Hosted(agent.owner)
        } else {
            Owned::Own(host.usage)
        }
    }

    pub(super) fn counts(&self) -> Counts {
        let mut counts = Counts::default();
        for (index, agent) in self.s.agents.iter().enumerate() {
            if self.is_root(index) {
                counts.agents += 1;
            } else {
                counts.subagents += 1;
            }
            if agent.liveness == Liveness::Reported {
                counts.reported += 1;
            }
            match self.shown[index] {
                Shown::Working => counts.working += 1,
                Shown::Waiting => counts.waiting += 1,
                Shown::Shell => counts.shell += 1,
                Shown::Failed => counts.failed += 1,
                Shown::Idle => counts.idle += 1,
                Shown::Suspended => counts.suspended += 1,
                Shown::Quiet => counts.quiet += 1,
                Shown::Unknown => counts.unknown += 1,
            }
        }
        counts
    }
}

#[derive(Default, Debug)]
pub(super) struct Counts {
    pub(super) agents: usize,
    pub(super) subagents: usize,
    pub(super) reported: usize,
    pub(super) working: usize,
    pub(super) waiting: usize,
    pub(super) shell: usize,
    pub(super) failed: usize,
    pub(super) idle: usize,
    pub(super) suspended: usize,
    pub(super) quiet: usize,
    pub(super) unknown: usize,
}

/// A selection can outlive a session or a time-dependent match.
pub(super) fn matching_agent<'a>(
    snapshot: &'a Snapshot,
    id: &str,
    filter: &str,
    at_ms: u64,
) -> Option<&'a Agent> {
    let agent = snapshot.agents.iter().find(|a| a.id == id)?;
    let words = Words::of(filter);
    if words.none() {
        return Some(agent);
    }
    let surface = surface_text(agent.surface.as_deref());
    matches_filter(agent, Shown::of(agent, at_ms), &words, surface.as_deref()).then_some(agent)
}

/// Every term must belong to this agent. Keep both the recorded strings and
/// the labels a user can copy from SURFACE, MODEL and LAST ACTIVITY.
fn matches_filter(agent: &Agent, shown: Shown, words: &Words, surface: Option<&str>) -> bool {
    let labels = [
        agent.name.as_str(),
        agent.provider.label(),
        &agent.profile,
        &agent.conversation.session_id,
        agent.project.as_deref().unwrap_or_default(),
        agent.branch.as_deref().unwrap_or_default(),
        agent.worktree_of.as_deref().unwrap_or_default(),
        agent.model.as_deref().unwrap_or_default(),
        agent.effort.as_deref().unwrap_or_default(),
        agent.agent_type.as_deref().unwrap_or_default(),
        agent.surface.as_deref().unwrap_or_default(),
        agent.last_tool.as_deref().unwrap_or_default(),
        shown.label(),
        if agent.liveness == Liveness::Reported {
            "reported"
        } else {
            "verified"
        },
        &agent.owner.pid.to_string(),
        surface.unwrap_or_default(),
        &agent
            .model
            .as_deref()
            .map(|m| model_text(agent, m))
            .unwrap_or_default(),
        &agent
            .last_tool
            .as_deref()
            .map(tool_label)
            .unwrap_or_default(),
        agent.failure.map(TurnFailure::label).unwrap_or_default(),
        agent.waiting_for.map(WaitingFor::label).unwrap_or_default(),
    ];
    words.all_in(&labels)
}

/// The words of a filter. They and what they are looked for in are compared as
/// a line shows them, in lower case.
struct Words(Vec<String>);

impl Words {
    fn of(filter: &str) -> Self {
        let filter = clean(filter).to_lowercase();
        Self(filter.split_whitespace().map(str::to_owned).collect())
    }

    fn none(&self) -> bool {
        self.0.is_empty()
    }

    fn all_in(&self, labels: &[&str]) -> bool {
        let text = clean(&labels.join(" ")).to_lowercase();
        self.0.iter().all(|word| text.contains(word))
    }
}
